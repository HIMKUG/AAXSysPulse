//! Sampling and render supervision for the main executable.

use std::thread::{self, JoinHandle};
use std::time::Duration;

use aaxsyspulse_core::cadence::{
    ACTIVE_CPU_PCT, ACTIVE_NET_BPS, DELTA_ENTER, DELTA_EXIT, EXIT_TICKS, IDLE_MAX_MS,
    REFRESH_FLOOR_MS,
};
use aaxsyspulse_core::sampler::SamplerId;
use aaxsyspulse_core::scheduler::{Scheduler, Source};
use aaxsyspulse_core::snapshot::Snapshot;
use aaxsyspulse_win::gdi::{self, WatchdogAction};
use aaxsyspulse_win::sampler::{SamplingConfig, SystemSampler};
use aaxsyspulse_win::{mem_tune, msr, perf, probe, proc_gpu, proc_net, render_thread, window};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

const DISK_INTERVAL_MS: u64 = 1_000;
const SUSPEND_RECOVERY_MS: u64 = 60_000;
// I/O changes have their own scale: 3 steps is 48 KiB/s, 1 step is 16 KiB/s.
const IO_DELTA_STEP_BPS: f32 = 16_384.0;

pub struct Workers {
    sampler: Option<JoinHandle<()>>,
    watchdog: Option<JoinHandle<()>>,
}

impl Workers {
    pub fn start(hwnd: HWND) -> Self {
        let hwnd_addr = hwnd.0 as isize;
        Self {
            sampler: spawn("overlay-sampler", move || sample_loop(hwnd_addr)),
            watchdog: spawn("render-watchdog", move || supervise_render(hwnd_addr)),
        }
    }

    pub fn stop(self) {
        window::stop_sampler();
        for worker in [self.sampler, self.watchdog].into_iter().flatten() {
            // A native API call may be stalled. Closing the app must still be possible.
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> Option<JoinHandle<()>> {
    match thread::Builder::new().name(name.into()).spawn(run) {
        Ok(worker) => Some(worker),
        Err(error) => {
            probe::degrade(&format!("{name}: failed to start: {error}"));
            None
        }
    }
}

fn ticks() -> u64 {
    unsafe { GetTickCount64() }
}

fn sample_loop(hwnd_addr: isize) {
    let hwnd = HWND(hwnd_addr as *mut _);
    probe::log_startup();
    proc_net::init_net_notify();
    msr::pin_sampling_thread();
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }

    let initial = window::sampler_control();
    let mut runtime = SamplingRuntime::new(initial.config, ticks());
    let mut resume_generation = initial.resume_generation;
    let mut suspend_since = None;
    let mut expected_wake: Option<u64> = None;

    loop {
        let control = window::sampler_control();
        if control.stopped {
            break;
        }

        let now = ticks();
        if window::sampler_suspended() {
            let since = *suspend_since.get_or_insert(now);
            if now.saturating_sub(since) < SUSPEND_RECOVERY_MS {
                window::wait_sampler_change(control.generation, Duration::from_secs(1));
                continue;
            }
            window::force_clear_sampler_suspended();
            probe::log("sampler: suspend flag did not clear, resuming");
        }
        let was_suspended = suspend_since.take().is_some();
        if !unsafe { IsWindowVisible(hwnd).as_bool() } {
            window::wait_sampler_change(control.generation, Duration::from_secs(1));
            continue;
        }

        let resumed = resume_generation != control.resume_generation
            || was_suspended
            || expected_wake.is_some_and(|due| now > due.saturating_add(3 * REFRESH_FLOOR_MS));
        resume_generation = control.resume_generation;

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if resumed {
                runtime.resume(now);
            }
            runtime.update_config(control.config, now);
            mem_tune::tick_idle_check();
            runtime.step(hwnd, now)
        }));
        let wait_ms = match result {
            Ok(delay) => delay,
            Err(_) => {
                probe::degrade("sampler: panic caught, rebuilding sampler state");
                runtime = SamplingRuntime::new(control.config, ticks());
                500
            }
        };

        let wait_ms = if window::session_locked() {
            wait_ms.max(5_000)
        } else if window::in_remote_session() {
            wait_ms * 2
        } else {
            wait_ms
        };
        expected_wake = Some(ticks().saturating_add(wait_ms));
        window::wait_sampler_change(control.generation, Duration::from_millis(wait_ms));
    }

    proc_net::shutdown_net_notify();
}

fn supervise_render(hwnd_addr: isize) {
    let hwnd = HWND(hwnd_addr as *mut _);
    loop {
        let control = window::sampler_control();
        if control.stopped {
            return;
        }
        if !window::sampler_suspended() && unsafe { IsWindowVisible(hwnd).as_bool() } {
            match gdi::render_watchdog_tick(ticks()) {
                WatchdogAction::None => {}
                WatchdogAction::Respawn => {
                    if render_thread::respawn() {
                        gdi::request_render(hwnd);
                    }
                }
                WatchdogAction::DisableD2d => {
                    gdi::disable_d2d_for_session();
                    if render_thread::respawn() {
                        gdi::request_render(hwnd);
                    }
                }
            }
        }
        window::wait_sampler_change(control.generation, Duration::from_secs(1));
    }
}

struct SamplingRuntime {
    config: SamplingConfig,
    sampler: SystemSampler,
    scheduler: Scheduler,
    pending: Snapshot,
    pending_publish: bool,
    force_publish: bool,
    next_disk_ms: u64,
    refresh: RefreshGate,
}

impl SamplingRuntime {
    fn new(config: SamplingConfig, now: u64) -> Self {
        let mut scheduler = Scheduler::new(config.interval_ms, config.auto);
        scheduler.set_power_interval(config.power_interval_ms);
        scheduler.set_net_low_freq(config.net_low_freq);
        proc_gpu::set_gpu_scope(config.gpu_primary_only, config.gpu_3d_only);
        Self {
            config,
            sampler: SystemSampler::new(config.exclude_virtual),
            scheduler,
            pending: Snapshot::placeholder(now),
            pending_publish: true,
            force_publish: true,
            next_disk_ms: now,
            refresh: RefreshGate::new(now),
        }
    }

    fn resume(&mut self, now: u64) {
        self.sampler.reset_backoff();
        self.scheduler.has_sampled.fill(false);
        self.next_disk_ms = now;
        self.force_publish = true;
    }

    fn update_config(&mut self, next: SamplingConfig, now: u64) {
        let prev = self.config;
        if next == prev {
            return;
        }

        self.sampler.on_schedule_change(&prev.enabled, &next.enabled);
        if next.exclude_virtual != prev.exclude_virtual {
            self.sampler.reset_network(next.exclude_virtual);
        }
        if next.gpu_primary_only != prev.gpu_primary_only || next.gpu_3d_only != prev.gpu_3d_only {
            proc_gpu::set_gpu_scope(next.gpu_primary_only, next.gpu_3d_only);
        }
        self.scheduler.set_user(next.interval_ms, next.auto);
        self.scheduler.set_power_interval(next.power_interval_ms);
        self.scheduler.set_net_low_freq(next.net_low_freq);
        self.scheduler.has_sampled.fill(false);
        self.sampler.reset_util_smoothing();
        self.next_disk_ms = now;
        self.force_publish = true;
        self.config = next;
    }

    fn step(&mut self, hwnd: HWND, now: u64) -> u64 {
        let plan = self.scheduler.plan(now, &self.config.enabled);
        let disk_due = self.config.disk && now >= self.next_disk_ms;
        if plan.any() || disk_due || self.force_publish {
            if disk_due {
                self.next_disk_ms = now.saturating_add(DISK_INTERVAL_MS);
            }
            self.pending = self.sampler.sample(&plan, Some(&self.pending), now, &self.config, disk_due);
            self.update_ema();
            window::update_shared_diag(&self.sampler.diag);
            self.pending_publish = true;
        }

        let after = ticks();
        if self.pending_publish {
            let signals = self.signals();
            if let Some(delta) = self.refresh.commit(after, signals, self.force_publish) {
                if !window::sampler_control().stopped {
                    let seq = window::get_shared_seq().fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    self.pending.seq = seq;
                    aaxsyspulse_win::history::push(&self.pending);
                    window::snap_store(self.pending.clone());
                    perf::note_barrier_commit(seq, delta, u32::from(self.refresh.active));
                    gdi::request_render(hwnd);
                }
                self.pending_publish = false;
                self.force_publish = false;
            }
        }

        let mut due = self.scheduler.next_wake_ms(after, &self.config.enabled);
        if self.config.disk {
            due = due.min(self.next_disk_ms);
        }
        if self.pending_publish {
            due = due.min(self.refresh.next_check(after));
        }
        let delay = due.saturating_sub(after).clamp(1, 30_000);
        perf::note_cycle(after.saturating_sub(now).min(u32::MAX as u64) as u32, delay);
        delay
    }

    fn update_ema(&mut self) {
        for (sampler, source, value) in [
            (SamplerId::Cpu, Source::Cpu, self.pending.cpu.value()),
            (SamplerId::Memory, Source::Mem, Some(self.pending.memory.load_pct)),
            (SamplerId::Gpu, Source::Gpu, self.pending.gpu.value()),
            (SamplerId::Net, Source::Net, Some(self.pending.net.rx_bps.saturating_add(self.pending.net.tx_bps) as f32)),
        ] {
            if self.sampler.sampled(sampler) {
                if let Some(value) = value {
                    self.scheduler.update_ema(source, value);
                }
            }
        }
    }

    fn signals(&self) -> Signals {
        let ema = |source: Source| {
            if self.config.enabled[source.idx()] { self.scheduler.ema(source) } else { 0.0 }
        };
        let disk = if self.config.disk {
            self.pending.disk.read_bps.value().unwrap_or(0.0)
                + self.pending.disk.write_bps.value().unwrap_or(0.0)
        } else {
            0.0
        };
        Signals {
            cpu: ema(Source::Cpu),
            memory: ema(Source::Mem),
            gpu: ema(Source::Gpu),
            network: ema(Source::Net),
            disk: disk as f32,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Signals {
    cpu: f32,
    memory: f32,
    gpu: f32,
    network: f32,
    disk: f32,
}

impl Signals {
    fn change_from(self, prev: Self) -> f32 {
        (self.cpu - prev.cpu).abs()
            .max((self.memory - prev.memory).abs())
            .max((self.gpu - prev.gpu).abs())
            .max((self.network - prev.network).abs() / IO_DELTA_STEP_BPS)
            .max((self.disk - prev.disk).abs() / IO_DELTA_STEP_BPS)
    }

    fn busy(self) -> bool {
        self.cpu >= ACTIVE_CPU_PCT || self.network >= ACTIVE_NET_BPS || self.disk >= ACTIVE_NET_BPS
    }
}

struct RefreshGate {
    last_publish: u64,
    published: Signals,
    active: bool,
    quiet_ticks: u32,
}

impl RefreshGate {
    fn new(now: u64) -> Self {
        Self { last_publish: now, published: Signals::default(), active: false, quiet_ticks: 0 }
    }

    fn commit(&mut self, now: u64, current: Signals, force: bool) -> Option<f32> {
        let elapsed = now.saturating_sub(self.last_publish);
        if !force && elapsed < REFRESH_FLOOR_MS {
            return None;
        }
        let change = current.change_from(self.published);
        if self.active {
            if change < DELTA_EXIT && !current.busy() {
                self.quiet_ticks += 1;
                if self.quiet_ticks >= EXIT_TICKS {
                    self.active = false;
                    self.quiet_ticks = 0;
                }
            } else {
                self.quiet_ticks = 0;
            }
        } else {
            self.active = change >= DELTA_ENTER || current.busy();
        }
        if force || self.active || elapsed >= IDLE_MAX_MS {
            self.last_publish = now;
            self.published = current;
            Some(change)
        } else {
            None
        }
    }

    fn next_check(&self, now: u64) -> u64 {
        let floor = self.last_publish.saturating_add(REFRESH_FLOOR_MS);
        if now < floor { floor } else { self.last_publish.saturating_add(IDLE_MAX_MS) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_io_changes_keep_the_idle_cadence() {
        let mut gate = RefreshGate::new(0);
        assert!(gate.commit(0, Signals::default(), true).is_some());
        let minor = Signals { network: 2_048.0, ..Signals::default() };
        assert!(gate.commit(REFRESH_FLOOR_MS, minor, false).is_none());
        assert!(!gate.active);
        assert!(gate.commit(IDLE_MAX_MS, minor, false).is_some());
    }

    #[test]
    fn meaningful_io_changes_enter_active_mode_at_the_refresh_floor() {
        let mut gate = RefreshGate::new(0);
        let busy = Signals { disk: 64.0 * 1_024.0, ..Signals::default() };
        assert!(gate.commit(REFRESH_FLOOR_MS - 1, busy, false).is_none());
        assert!(gate.commit(REFRESH_FLOOR_MS, busy, false).is_some());
        assert!(gate.active);
    }
}

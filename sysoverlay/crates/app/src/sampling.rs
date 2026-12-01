//! Sampling and render supervision for the main executable.

use std::thread::{self, JoinHandle};
use std::time::Duration;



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

const SUSPEND_RECOVERY_MS: u64 = 60_000;
const MISSED_WAKE_MS: u64 = 4_500;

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
            || expected_wake.is_some_and(|due| now > due.saturating_add(MISSED_WAKE_MS));
        resume_generation = control.resume_generation;

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if resumed {
                runtime.resume(now);
            }
            runtime.update_config(control.config);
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
    config_changed: bool,
}

impl SamplingRuntime {
    fn new(config: SamplingConfig, now: u64) -> Self {
        let mut scheduler = Scheduler::new(now, config.interval_ms, config.auto);
        scheduler.set_power_interval(config.power_interval_ms);
        scheduler.set_net_low_freq(config.net_low_freq);
        proc_gpu::set_gpu_scope(config.gpu_primary_only, config.gpu_3d_only);
        Self {
            config,
            sampler: SystemSampler::new(config.exclude_virtual),
            scheduler,
            pending: Snapshot::placeholder(now),
            config_changed: true,
        }
    }

    fn resume(&mut self, now: u64) {
        self.sampler.reset_after_gap();
        self.scheduler.reset(now);
        self.pending = Snapshot::placeholder(now);
        self.config_changed = true;
    }

    fn update_config(&mut self, next: SamplingConfig) {
        let prev = self.config;
        if next == prev {
            return;
        }

        self.sampler.on_schedule_change(&prev.enabled, &next.enabled);
        for source in Source::ALL {
            if prev.enabled[source.idx()] != next.enabled[source.idx()] {
                self.scheduler.reset_source(source);
            }
        }
        if next.exclude_virtual != prev.exclude_virtual {
            self.sampler.reset_network(next.exclude_virtual);
            self.scheduler.reset_source(Source::Net);
            self.pending.net = Default::default();
        }
        if next.gpu_primary_only != prev.gpu_primary_only || next.gpu_3d_only != prev.gpu_3d_only {
            proc_gpu::set_gpu_scope(next.gpu_primary_only, next.gpu_3d_only);
            self.scheduler.reset_source(Source::Gpu);
            self.pending.gpu = Default::default();
        }
        self.scheduler.set_user(next.interval_ms, next.auto);
        self.scheduler.set_power_interval(next.power_interval_ms);
        self.scheduler.set_net_low_freq(next.net_low_freq);
        self.config_changed = true;
        self.config = next;
    }

    fn step(&mut self, hwnd: HWND, now: u64) -> u64 {
        let plan = self.scheduler.plan(now, &self.config.enabled);
        if plan.any() || self.config_changed {
            self.pending = self.sampler.sample(&plan, Some(&self.pending), now, &self.config);
            self.config_changed = false;
            if !window::sampler_control().stopped {
                let seq = window::get_shared_seq().fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                self.pending.seq = seq;
                aaxsyspulse_win::history::push(&self.pending);
                window::update_shared_diag(&self.sampler.diag);
                window::snap_store(self.pending.clone());
                probe::log_lazy(|| format!("publish seq={seq} sources={plan:?} util={:?}", self.pending.util));
                gdi::request_render(hwnd);
            }
        }

        let after = ticks();
        let delay = self.scheduler.next_wake_ms(after, &self.config.enabled)
            .map_or(30_000, |due| due.saturating_sub(after).clamp(1, 30_000));
        perf::note_cycle(after.saturating_sub(now).min(u32::MAX as u64) as u32, delay);
        delay
    }
}

//! Shared-phase scheduling for interval averages. Manual cadence and the
//! independently configured power period retain their own deadlines.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Source {
    Cpu,
    Mem,
    Gpu,
    Net,
    Power,
    Disk,
}

pub const SRC_COUNT: usize = 6;
pub type EnabledMask = [bool; SRC_COUNT];

impl Source {
    pub const ALL: [Self; SRC_COUNT] = [
        Self::Cpu, Self::Mem, Self::Gpu, Self::Net, Self::Power, Self::Disk,
    ];

    pub const fn idx(self) -> usize {
        self as usize
    }

    const fn minimum_ms(self) -> u32 {
        match self {
            Self::Cpu | Self::Mem => 500,
            Self::Net => 1_500,
            Self::Gpu => 2_000,
            Self::Disk => 1_000,
            Self::Power => crate::config::POWER_INTERVAL_MS_MIN,
        }
    }

    const fn needs_baseline(self) -> bool {
        matches!(self, Self::Cpu | Self::Gpu | Self::Net | Self::Disk)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SamplePlan {
    pub cpu: bool,
    pub mem: bool,
    pub gpu: bool,
    pub net: bool,
    pub power: bool,
    pub disk: bool,
}

impl SamplePlan {
    pub fn any(&self) -> bool {
        self.cpu || self.mem || self.gpu || self.net || self.power || self.disk
    }

    fn set(&mut self, source: Source) {
        match source {
            Source::Cpu => self.cpu = true,
            Source::Mem => self.mem = true,
            Source::Gpu => self.gpu = true,
            Source::Net => self.net = true,
            Source::Power => self.power = true,
            Source::Disk => self.disk = true,
        }
    }
}

pub const USER_MS_MIN: u32 = 100;
pub const USER_MS_MAX: u32 = 5_000;
const AUTO_WINDOW_MS: u32 = 8_000;
const AUTO_WARMUP_MS: u32 = 2_000;
const FAST_NETWORK_MS: u32 = 2_000;

#[derive(Clone, Copy, Debug)]
struct SampleSlot {
    started_at: u64,
    needs_second_read: bool,
}

#[derive(Debug)]
pub struct Scheduler {
    origin_ms: u64,
    interval_ms: u32,
    auto: bool,
    power_interval_ms: u32,
    net_low_freq: bool,
    slots: [Option<SampleSlot>; SRC_COUNT],
}

impl Scheduler {
    pub fn new(now: u64, interval_ms: u32, auto: bool) -> Self {
        Self {
            origin_ms: now,
            interval_ms: interval_ms.clamp(USER_MS_MIN, USER_MS_MAX),
            auto,
            power_interval_ms: 3_000,
            net_low_freq: true,
            slots: [None; SRC_COUNT],
        }
    }

    pub fn set_user(&mut self, interval_ms: u32, auto: bool) {
        self.interval_ms = interval_ms.clamp(USER_MS_MIN, USER_MS_MAX);
        self.auto = auto;
    }

    pub fn set_power_interval(&mut self, interval_ms: u32) {
        self.power_interval_ms = interval_ms.clamp(
            crate::config::POWER_INTERVAL_MS_MIN,
            crate::config::POWER_INTERVAL_MS_MAX,
        );
    }

    pub fn set_net_low_freq(&mut self, enabled: bool) {
        self.net_low_freq = enabled;
    }

    pub fn reset(&mut self, now: u64) {
        self.origin_ms = now;
        self.slots.fill(None);
    }

    pub fn reset_source(&mut self, source: Source) {
        self.slots[source.idx()] = None;
    }

    fn interval(&self, source: Source) -> u32 {
        if source == Source::Power {
            return self.power_interval_ms;
        }
        if self.auto {
            return if source == Source::Net && !self.net_low_freq {
                FAST_NETWORK_MS
            } else {
                AUTO_WINDOW_MS
            };
        }
        let minimum = if source == Source::Net && self.net_low_freq {
            FAST_NETWORK_MS
        } else {
            source.minimum_ms()
        };
        self.interval_ms.max(minimum)
    }

    fn deadline(&self, source: Source, now: u64) -> u64 {
        let Some(slot) = self.slots[source.idx()] else {
            return now;
        };
        let period = u64::from(self.interval(source));
        if !self.auto || source == Source::Power {
            return slot.started_at.saturating_add(period);
        }
        if slot.needs_second_read {
            return slot.started_at.saturating_add(u64::from(AUTO_WARMUP_MS));
        }

        let minimum = slot.started_at.saturating_add(u64::from(source.minimum_ms()));
        let offset = minimum.saturating_sub(self.origin_ms);
        self.origin_ms.saturating_add(offset.div_ceil(period).saturating_mul(period))
    }

    pub fn plan(&mut self, now: u64, enabled: &EnabledMask) -> SamplePlan {
        let mut plan = SamplePlan::default();
        for source in Source::ALL {
            let index = source.idx();
            if enabled[index] && self.deadline(source, now) <= now {
                self.slots[index] = Some(SampleSlot {
                    started_at: now,
                    needs_second_read: self.slots[index].is_none() && source.needs_baseline(),
                });
                plan.set(source);
            }
        }
        plan
    }

    pub fn next_wake_ms(&self, now: u64, enabled: &EnabledMask) -> Option<u64> {
        Source::ALL
            .into_iter()
            .filter(|source| enabled[source.idx()])
            .map(|source| self.deadline(source, now))
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_start_promptly_and_share_the_steady_phase() {
        let mut schedule = Scheduler::new(1_000, 1_000, true);
        let enabled = [true, true, true, true, false, true];
        let first = schedule.plan(1_000, &enabled);
        assert!(first.cpu && first.mem && first.gpu && first.net && first.disk);
        assert_eq!(schedule.next_wake_ms(1_000, &enabled), Some(3_000));
        let warm = schedule.plan(3_015, &enabled);
        assert!(warm.cpu && !warm.mem && warm.gpu && warm.net && warm.disk);
        assert_eq!(schedule.next_wake_ms(3_015, &enabled), Some(9_000));
        let steady = schedule.plan(9_030, &enabled);
        assert!(steady.cpu && steady.mem && steady.gpu && steady.net && steady.disk);
        assert_eq!(schedule.next_wake_ms(9_030, &enabled), Some(17_000));
    }

    #[test]
    fn fast_network_shares_every_fourth_automatic_tick() {
        let mut schedule = Scheduler::new(0, 1_000, true);
        schedule.set_net_low_freq(false);
        let enabled = [true, false, false, true, false, false];
        schedule.plan(0, &enabled);
        schedule.plan(2_000, &enabled);
        assert_eq!(schedule.next_wake_ms(2_000, &enabled), Some(4_000));
        let next = schedule.plan(4_000, &enabled);
        assert!(next.net && !next.cpu);
        schedule.plan(6_000, &enabled);
        let shared = schedule.plan(8_000, &enabled);
        assert!(shared.net && shared.cpu);
    }

    #[test]
    fn manual_reading_does_not_inherit_the_gpu_interval() {
        let mut schedule = Scheduler::new(0, 1_000, false);
        let enabled = [true, false, true, false, false, true];
        schedule.plan(0, &enabled);
        let plan = schedule.plan(1_000, &enabled);
        assert!(plan.cpu && plan.disk && !plan.gpu);
    }

    #[test]
    fn power_interval_and_disabled_sources_are_independent() {
        let mut schedule = Scheduler::new(0, 1_000, true);
        let enabled = [false, false, false, false, true, false];
        schedule.set_power_interval(3_000);
        assert!(schedule.plan(0, &enabled).power);
        assert!(!schedule.plan(2_999, &enabled).any());
        assert!(schedule.plan(3_000, &enabled).power);
        assert_eq!(schedule.next_wake_ms(3_000, &[false; SRC_COUNT]), None);
    }

    #[test]
    fn resetting_one_source_does_not_move_other_deadlines() {
        let mut schedule = Scheduler::new(0, 1_000, true);
        let enabled = [true, false, false, true, false, false];
        schedule.plan(0, &enabled);
        schedule.plan(2_000, &enabled);
        schedule.reset_source(Source::Net);
        let plan = schedule.plan(4_000, &enabled);
        assert!(plan.net && !plan.cpu);
        assert_eq!(schedule.next_wake_ms(4_000, &enabled), Some(6_000));
    }
}

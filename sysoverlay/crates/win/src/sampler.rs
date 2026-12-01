//! Composite sampler: orchestrates CPU + Memory + GPU + Network sampling.
//!
//! Replaces the old `MockSampler` stub. Each subsampler implements the
//! [`Sampler`] trait independently. This layer handles:
//! - Assembling individual `sample()` calls into one `Snapshot`
//! - Stale propagation (if a subsampler returns Ok but holds the previous
//!   value because this is the first call, mark the stale metrics accordingly)
//! - Exponential back-off on consecutive failures

use crate::proc_cpu::CpuSampler;
use crate::proc_gpu::GpuSampler;
use crate::proc_mem::MemSampler;
use crate::proc_net::NetSampler;
use crate::gpu_vendor;
use crate::power_system::SystemPower;
use aaxsyspulse_core::composite::sustained_load;
use aaxsyspulse_core::sampler::{Backoff, SampleOutcome, Sampler, SamplerDiag, SamplerId};
use aaxsyspulse_core::scheduler::{EnabledMask, SamplePlan, Source};
use aaxsyspulse_core::snapshot::{Metric, Snapshot};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SamplingConfig {
    pub interval_ms: u32,
    pub auto: bool,
    pub enabled: EnabledMask,
    pub power_interval_ms: u32,
    pub net_low_freq: bool,
    pub exclude_virtual: bool,
    pub gpu_primary_only: bool,
    pub gpu_3d_only: bool,
    pub show_gpu: bool,
    pub util: bool,
}

impl From<&aaxsyspulse_core::config::Config> for SamplingConfig {
    fn from(cfg: &aaxsyspulse_core::config::Config) -> Self {
        Self {
            interval_ms: cfg.interval_ms,
            auto: cfg.refresh_auto,
            enabled: [
                cfg.show_cpu || cfg.show_util,
                cfg.show_mem || cfg.show_util,
                cfg.show_gpu || cfg.show_util,
                cfg.show_net,
                cfg.power_enabled && cfg.power_query,
                cfg.show_disk_read || cfg.show_disk_write,
            ],
            power_interval_ms: cfg.power_interval_ms,
            net_low_freq: cfg.net_low_freq,
            exclude_virtual: cfg.exclude_virtual_nic,
            gpu_primary_only: cfg.gpu_primary_only,
            gpu_3d_only: cfg.gpu_3d_only,
            show_gpu: cfg.show_gpu,
            util: cfg.show_util,
        }
    }
}

/// Composite sampler that drives all metric collectors.
pub struct SystemSampler {

    cpu: CpuSampler,
    mem: MemSampler,
    gpu: GpuSampler,
    net: NetSampler,
    /// 整机功耗（用户拍板公式：CPU实测+GPU实测+内存+主板+硬盘）。
    syspower: SystemPower,

    memory_valid: bool,
    gpu_average_valid: bool,

    /// Diagnostic ring buffer (64 entries, no heap, survives crashes).
    pub diag: SamplerDiag,

    /// Exponential back-off state per sampler（含 Power，共 5 个）。
    /// 审查 592：容量由 `SamplerId::ALL.len()` 派生 —— 新增采样器变体时
    /// 这里自动跟随，`id as usize` 不再有越界风险。
    backoff: [Backoff; SamplerId::ALL.len()],

    /// Sequence number for the next snapshot.
    seq: u64,


    /// Disk I/O 采样器（按需创建，用户开启磁盘监控时才实例化）。
    disk: Option<crate::proc_disk::DiskState>,
}



impl SystemSampler {
    /// `exclude_virtual` controls whether loopback/Hyper-V/WSL2 nics are counted.
    ///
    /// Power 的分频已上收至调度器（`Source::Power` + 用户配置的独立间隔），
    /// 采样器只按 `plan.power` 执行。
    pub fn new(exclude_virtual: bool) -> Self {
        Self {

            cpu: CpuSampler::new(),
            mem: MemSampler::new(),
            gpu: GpuSampler::new(),
            net: NetSampler::new(exclude_virtual),
            syspower: SystemPower::new(),
            memory_valid: false,
            gpu_average_valid: false,
            diag: SamplerDiag::new(),
            backoff: [Backoff::default(); SamplerId::ALL.len()],
            seq: 0,

            disk: None,
        }
    }



    /// 监控项启停转换钩子（v3「关闭即完全停止」的执行端）。
    ///
    /// 禁用 → 释放该源的后端资源（句柄/内核服务/厂商库/拓扑缓存）；
    /// 启用 → 重置采样基线，避免跨大间隔的陈旧 delta 造成数值毛刺。
    /// 由采样线程在检测到 `schedule_cfg()` 掩码变化时调用（单线程所有权，无锁）。
    pub fn on_schedule_change(&mut self, prev: &EnabledMask, cur: &EnabledMask) {
        // Power 行关：关闭 MSR 设备句柄并停止内核驱动服务（真正的服务级停止）。
        // 重开本会话不热恢复（teardown 一次性）→ 采样返回 None → 行显示 `--`；
        // 设置页在关闭瞬间已弹原生提示框告知「重启应用恢复」。
        if prev[SamplerId::Power as usize] && !cur[SamplerId::Power as usize] {
            crate::msr::teardown();
            self.backoff[SamplerId::Power as usize].reset();
            self.diag.push(aaxsyspulse_core::sampler::DiagEntry {
                sampler: SamplerId::Power,
                outcome: SampleOutcome::Skipped,
                code: 0,
                seq: self.seq as u32,
            });
            // GPU 行也关着 → 厂商库已无使用者（它只为功耗行的瓦数而继续留存），一并卸载。
            if !cur[SamplerId::Gpu as usize] {
                crate::gpu_vendor::teardown();
                self.syspower.set_gpu_watts(None);
            }
        }
        // GPU 行关：失效 D3DKMT 拓扑缓存；厂商库（NVML/ADL）**只在功耗行也关时**卸载
        // —— 功耗行仍需要 GPU 实测瓦数（整机功耗 = CPU + GPU + …），
        //    "不显示占用率"不等于"不测显卡功耗"。
        // 重开：D3DKMT 查询无状态、拓扑缓存自动重建；厂商库被卸载后本会话不热恢复（走 D3DKMT 兜底）。
        if prev[SamplerId::Gpu as usize] && !cur[SamplerId::Gpu as usize] {
            if !cur[SamplerId::Power as usize] {
                crate::gpu_vendor::teardown();
                // 厂商瓦数随后端卸载而失效：清掉陈旧读数，避免整机功耗冻结在旧值上。
                self.syspower.set_gpu_watts(None);
            }
            crate::proc_gpu::invalidate_topology();
        }
        // Net 重开：重置字节基线（速率 = Δbytes/Δt，跨大间隔必毛刺）。
        if !prev[3] && cur[3] {
            self.net.reset_baselines();
        }
        // CPU 重开：重置 GetSystemTimes 前值。
        if !prev[0] && cur[0] {
            self.cpu.reset_baseline();
        }
    }

    /// Perform one sampling cycle — **按调度计划分频执行**。
    ///
    /// 只有 [`SamplePlan`] 中为 true 的源会真正调用子采样器；
    /// 其余源沿用 `prev` 快照里的值（诊断记 `Skipped`，不计退避）。
    /// 这是调度器「GPU/Net 独立降频」的执行端：计划外的源零开销。
    ///
    /// `prev` 是上一份完整快照（通常来自线程本地缓存），未到期源从中复制。
    ///
    /// `util_enabled` = 综合占用行开关（`show_util`）。开启时每周期用快照里的
    /// CPU/内存/GPU 占用率算排队论闭式解（缺源重归一化）并经非对称 EMA 平滑。
    pub fn reset_network(&mut self, exclude_virtual: bool) {
        self.net = NetSampler::new(exclude_virtual);
        self.backoff[SamplerId::Net as usize].reset();
    }



    pub fn sample(
        &mut self,
        plan: &SamplePlan,
        prev: Option<&Snapshot>,
        now_ms: u64,
        settings: &SamplingConfig,
    ) -> Snapshot {
        // 从上一份快照出发：未到期源直接保留旧值，失败源也不再丢数据。
        let mut snap = prev.cloned().unwrap_or_else(|| Snapshot::placeholder(now_ms));
        snap.seq = self.seq;
        snap.timestamp_ms = now_ms;
        snap.uptime_ms = now_ms;

        // CPU（退避中则跳过本轮：指数退避此前只被记录、从未被消费）
        if plan.cpu && self.backoff[SamplerId::Cpu as usize].is_backing_off(now_ms) {
            self.push_diag(SamplerId::Cpu, SampleOutcome::Skipped, 0, now_ms);
        } else if plan.cpu {
            let t = crate::perf::begin();
            let cpu_out = self.cpu.sample(prev, now_ms, &mut snap);
            if cpu_out.is_failure() {
                snap.cpu = Metric::Unavailable;
            }
            crate::perf::note_section("sample_cpu", t);
            self.push_diag(SamplerId::Cpu, cpu_out, 0, now_ms);
        } else {
            self.push_diag(SamplerId::Cpu, SampleOutcome::Skipped, 0, now_ms);
        }

        // Memory（退避门同上）
        if plan.mem && self.backoff[SamplerId::Memory as usize].is_backing_off(now_ms) {
            self.push_diag(SamplerId::Memory, SampleOutcome::Skipped, 0, now_ms);
        } else if plan.mem {
            let t = crate::perf::begin();
            let mem_out = self.mem.sample(prev, now_ms, &mut snap);
            self.memory_valid = matches!(mem_out, SampleOutcome::Ok);
            crate::perf::note_section("sample_mem", t);
            self.push_diag(SamplerId::Memory, mem_out, 0, now_ms);
        } else {
            self.push_diag(SamplerId::Memory, SampleOutcome::Skipped, 0, now_ms);
        }

        // Network rates use the counter delta and the elapsed interval.
        // 速率 = Δbytes/Δms（真实间隔），拉长间隔只降粒度不失真。
        // 内部已改为「拓扑缓存 + GetIfEntry2 增量查询」，每周期仅查缓存的活跃 NIC
        // （本机实测 5 个，含 Hyper-V 虚拟交换机，<0.5ms），仅首次/全部掉线/60s 兜底间隔
        // 才跑一次 GetIfTable2（~28ms）（审查 067：原注释误写 10s）。

        if plan.net && self.backoff[SamplerId::Net as usize].is_backing_off(now_ms) {
            self.push_diag(SamplerId::Net, SampleOutcome::Skipped, 0, now_ms);
        } else if plan.net {

            let t = crate::perf::begin();
            let net_out = self.net.sample(prev, now_ms, &mut snap);
            crate::perf::note_section("sample_net", t);
            self.push_diag(SamplerId::Net, net_out, 0, now_ms);
        } else {
            self.push_diag(SamplerId::Net, SampleOutcome::Skipped, 0, now_ms);
        }

        // Disk I/O（PDH）：由调度器控制区间。用户开启磁盘监控后（通过 metric_order 包含 DiskRead/DiskWrite）
        // 才创建 DiskState 并采样。关闭时销毁 PDH 查询（None）。
        if plan.disk {
            if self.disk.is_none() {
                self.disk = Some(crate::proc_disk::DiskState::new());
            }
            if let Some(ref mut d) = self.disk {
                let (read, write) = d.sample(now_ms);
                // 审查 087：分侧保留 Metric —— 单侧读不到显示 `--`，
                // 不再把"读不到"伪装成 0 B/s（ready 仍表示任一侧有值）。
                snap.disk.ready = read.value().is_some() || write.value().is_some();
                snap.disk.read_bps = read;
                snap.disk.write_bps = write;
            }
        } else if !settings.enabled[Source::Disk.idx()] {
            // 磁盘监控关闭：销毁 PDH 查询，下次开启时重建。
            self.disk = None;
            snap.disk = Default::default();
        }

        let power_due = plan.power && !self.backoff[SamplerId::Power as usize].is_backing_off(now_ms);
        let mut vendor = None;
        if plan.gpu && !self.backoff[SamplerId::Gpu as usize].is_backing_off(now_ms) {
            let start = crate::perf::begin();
            // D3DKMT counts execution time over the interval. A vendor
            // snapshot can still drive the GPU row if counters are unavailable.
            let mut outcome = self.gpu.sample(prev, now_ms, &mut snap);
            self.gpu_average_valid = snap.gpu.value().is_some();
            if settings.show_gpu && (outcome.is_failure() || !self.gpu.supports_counters()) {
                let (util, _) = *vendor.get_or_insert_with(gpu_vendor::sample);
                if let Some(util) = util.filter(|value| value.is_finite()) {
                    snap.gpu = Metric::Value(util.clamp(0.0, 100.0));
                    outcome = SampleOutcome::Ok;
                }
            }
            crate::perf::note_section("sample_gpu", start);
            self.push_diag(SamplerId::Gpu, outcome, 0, now_ms);
        } else if plan.gpu {
            snap.gpu = Metric::Unavailable;
            self.gpu_average_valid = false;
        }
        if power_due {
            let (_, watts) = vendor.unwrap_or_else(gpu_vendor::sample);
            self.syspower.set_gpu_watts(watts);
        }

        // Power：整机功耗（用户拍板公式），分频由调度器 `Source::Power` 驱动；
        // CPU 实测不可用（无管理员/无驱动）→ 整行关闭（Unavailable = 不显示不计算）
        if plan.power && self.backoff[SamplerId::Power as usize].is_backing_off(now_ms) {
            // 退避中不重复走 MSR 打开流程（SCM + 服务查询 + 设备打开，代价最高）
            self.push_diag(SamplerId::Power, SampleOutcome::Skipped, 0, now_ms);
        } else if plan.power {
            let t = crate::perf::begin();
            // 等待上限（审查项 2.2.3 / P1-15）：MSR 的实际读取在专用线程上，
            // 这里最多阻塞 min(功耗间隔, 3s)。取 3s 上限的理由：正常 RAPL 读取是
            // 微秒级，只有首轮惰性开服务（SCM + StartService + CreateFile）会慢，
            // 3s 足够；超过 3s 的读取本身已经没有意义（下一帧就要来了）。
            let power_interval_ms = settings.power_interval_ms.max(1000);
            let timeout_ms = power_interval_ms.min(3000) as u64;
            match self.syspower.sample(now_ms, u64::from(settings.power_interval_ms), timeout_ms) {
                Some(w) => {
                    snap.power = Metric::Value(w);
                    self.push_diag(SamplerId::Power, SampleOutcome::Ok, 0, now_ms);
                }
                None => {
                    snap.power = Metric::Unavailable;
                    // 审查 089：None = 采样失败，记 Transient —— 退避只对
                    // is_failure() 生效，记 Skipped 会让 Power 永不退避、
                    // 每轮都重走昂贵的 MSR 打开流程。
                    self.push_diag(SamplerId::Power, SampleOutcome::Transient, 0, now_ms);
                }
            }
            crate::perf::note_section("sample_power", t);
            // 审查 590/594：CPU 实测功率的跨线程发布链（store_cpu_watts 等）
            // 全仓零读取方，已删除；失败帧也不再对外发布任何陈旧读数。
        } else if !settings.enabled[SamplerId::Power as usize] {
            // 查询被禁用（行开关关 / 性能页 power_query 关 / teardown 后重开）：
            // 显式置 Unavailable，覆盖 prev 带来的旧值 → 功耗行显示 `--` 而非冻结的旧瓦数。
            snap.power = Metric::Unavailable;
        }

        let score = if settings.util {
            sustained_load([
                snap.cpu.value(),
                self.memory_valid.then_some(snap.memory.load_pct),
                if self.gpu_average_valid { snap.gpu.value() } else { None },
            ])
        } else {
            None
        };
        if let Some((pct, partial)) = score {
            snap.util = Metric::Value(pct);
            snap.util_partial = partial;
        } else {
            snap.util = Metric::Unavailable;
            snap.util_partial = false;
        }

        self.seq += 1;
        snap
    }

    fn push_diag(&mut self, id: SamplerId, outcome: SampleOutcome, code: u16, now_ms: u64) {
        // Update back-off.
        // ⚠️ 只有**真正成功**才清零退避。旧实现 `else { reset() }` 会让 Skipped
        // （未到期 / 被退避门挡下）也清零 → 退避永远被自己重置，失败源每轮重试，
        // Backoff 形同虚设（2026-09-15 审计）。
        let idx = id as usize;

        if outcome.is_failure() {
            // 传 now_ms：退避门据此刻画「下次允许尝试的时刻」，到点即放行。
            self.backoff[idx].next_delay_ms(now_ms);
        } else if matches!(outcome, SampleOutcome::Ok) {
            self.backoff[idx].reset();
        }

        self.diag.push(aaxsyspulse_core::sampler::DiagEntry {
            sampler: id,
            outcome,
            code,
            seq: self.seq as u32,
        });
    }

    /// Number of consecutive failures for a given sampler.
    pub fn failures(&self, id: SamplerId) -> u32 {
        self.backoff[id as usize].failures()
    }

    /// Back-off state for UI to display（`now_ms` 须与采样时钟同源）。
    pub fn backing_off(&self, id: SamplerId, now_ms: u64) -> bool {
        self.backoff[id as usize].is_backing_off(now_ms)
    }

    /// Returns how long to wait before retrying (milliseconds)；0 = 已可重试。
    ///
    /// 旧实现恒返回硬编码 `1000`（自称 placeholder），调用方拿到的等待时长是假的；
    /// 现按 `Backoff` 的实际到期时刻计算（2026-09-15 审计）。
    pub fn retry_delay_ms(&self, id: SamplerId, now_ms: u64) -> u32 {
        self.backoff[id as usize].remaining_delay_ms(now_ms)
    }
}

impl SystemSampler {
    /// Resets all per-sampler backoff state (called after system resume).
    pub fn reset_after_gap(&mut self) {
        self.cpu.reset_baseline();
        self.net.reset_baselines();
        self.gpu.reset_baseline();
        self.disk = None;
        self.memory_valid = false;
        self.gpu_average_valid = false;
        for b in &mut self.backoff {
            b.reset();
        }
    }
}

impl Default for SystemSampler {
    fn default() -> Self {
        Self::new(true)
    }
}

#[cfg(test)]
mod util_probe {
    use super::*;
    use aaxsyspulse_core::scheduler::SamplePlan;

    /// 临时诊断：用本机真实传感器连跑 6 个周期，打印 Util 计算管线各环节。
    /// 运行：cargo test -p aaxsyspulse-win --lib util_live_probe -- --nocapture --ignored
    #[test]
    #[ignore]
    fn util_live_probe() {
        let mut s = SystemSampler::new(true);
        let plan = SamplePlan { cpu: true, mem: true, gpu: true, ..SamplePlan::default() };
        let mut prev = Snapshot::placeholder(0);
        let mut t: u64 = 1_000;
        for i in 0..6 {
            let snap = s.sample(&plan, Some(&prev), t, &super::SamplingConfig::from(&aaxsyspulse_core::config::Config { show_util: true, ..Default::default() }));
            println!(
                "i={i} cpu={:?} mem={} gpu={:?} -> util={:?} partial={}",
                snap.cpu, snap.memory.load_pct, snap.gpu, snap.util, snap.util_partial
            );
            prev = snap;
            t += 2_000;
        }
    }
}

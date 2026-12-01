//! 异步任务托管：配置防抖落盘。
//!
//! # 为什么要有这个模块
//!
//! 旧实现把「防抖判断」散在 `commit_change` 里（`LAST_SAVE: LazyLock<Mutex<Instant>>`
//! 全局静态），**窗口关闭时没有任何东西保证最后一次改动落盘**——用户改完设置
//! 立刻关窗、500ms 未到，改动就丢了。
//!
//! 新模型：[`DebouncedSave`] 是纯逻辑（合成时钟，可单测）；归属 `SettingsWindow`，
//! **flush 由窗口生命周期事件显式驱动**（WM_CLOSE / WM_DESTROY 里 `has_pending()`
//! → `flush_config`，审查 199：原注释"Drop 时强制 flush"与实现不符 ——
//! 本结构没有 `impl Drop`，实际 flush 点在 settings/mod.rs 的关窗/销毁分支）。

/// 防抖窗口（毫秒）：高频操作期间跳过磁盘写入。
pub const SAVE_DEBOUNCE_MS: u64 = 500;

/// 防抖保存状态机（纯逻辑，时钟由调用方注入）。
///
/// `now_ms` 为任意单调毫秒时钟（进程内用 GetTickCount64 / Instant 均可）。
#[derive(Debug, Default)]
pub struct DebouncedSave {
    /// 上次提交保存的时刻，用于在失败时也限制重试频率。
    last_attempt_ms: Option<u64>,
    /// 防抖期内是否有未落盘的改动。
    pending: bool,
    receipt: Option<std::sync::mpsc::Receiver<bool>>,
}

impl DebouncedSave {
    /// 配置变更时调用：标记 pending，返回「本次是否应当立即写盘」。
    pub fn on_change(&mut self, now_ms: u64) -> bool {
        self.pending = true;
        self.is_due(now_ms)
    }

    pub fn on_submitted(&mut self, now_ms: u64, receipt: Option<std::sync::mpsc::Receiver<bool>>) {
        self.last_attempt_ms = Some(now_ms);
        self.pending = receipt.is_none();
        self.receipt = receipt;
    }

    pub fn poll_receipt(&mut self) {
        use std::sync::mpsc::TryRecvError::Empty;

        if let Some(receipt) = &self.receipt {
            match receipt.try_recv() {
                Ok(true) => self.receipt = None,
                Err(Empty) => {}
                _ => {
                    self.receipt = None;
                    self.pending = true;
                }
            }
        }
    }

    /// Called after a synchronous save of the current settings.
    pub fn on_saved(&mut self, now_ms: u64) {
        self.last_attempt_ms = Some(now_ms);
        self.pending = false;
        self.receipt = None;
    }

    pub fn has_pending(&self) -> bool {
        self.pending || self.receipt.is_some()
    }

    /// 防抖窗是否已到点（审查 200：模块本身没有"到点补写"机制 ——
    /// 由调用方（定时器/帧循环）周期性查询本方法驱动补写；
    /// 返回 true 时调用方应读 overlay 当前配置并 `save_config_async`）。
    pub fn is_due(&self, now_ms: u64) -> bool {
        self.pending
            && self.receipt.is_none()
            && self
                .last_attempt_ms
                .is_none_or(|t| now_ms.saturating_sub(t) >= SAVE_DEBOUNCE_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_change_saves_immediately() {
        let mut d = DebouncedSave::default();
        assert!(d.on_change(1000), "首次改动必须立即落盘");
        d.on_saved(1000);
        assert!(!d.has_pending());
    }

    #[test]
    fn change_within_window_is_skipped_and_marked_pending() {
        let mut d = DebouncedSave::default();
        d.on_change(1000);
        d.on_saved(1000);
        assert!(!d.on_change(1200), "500ms 内的改动应跳过写盘");
        assert!(d.has_pending(), "但必须标记 pending，供关窗 flush");
    }

    #[test]
    fn change_after_window_saves_again() {
        let mut d = DebouncedSave::default();
        d.on_change(1000);
        d.on_saved(1000);
        assert!(d.on_change(1000 + SAVE_DEBOUNCE_MS), "超窗后恢复写盘");
    }

    #[test]
    fn pending_survives_multiple_skipped_changes() {
        let mut d = DebouncedSave::default();
        d.on_change(0);
        d.on_saved(0);
        for t in [100, 200, 300, 400] {
            assert!(!d.on_change(t));
        }
        assert!(d.has_pending(), "连续防抖跳过后仍须 pending");
    }

    #[test]
    fn failed_save_keeps_pending() {
        // 只调 on_change 不调 on_saved：pending 保持，关窗时会补写。
        let mut d = DebouncedSave::default();
        assert!(d.on_change(0));
        assert!(d.has_pending());
    }

    /// 审查 200：防抖窗内漏写的改动必须可由 is_due 驱动补写。
    #[test]
    fn pending_change_becomes_due_after_window() {
        let mut d = DebouncedSave::default();
        assert!(d.on_change(1000));
        d.on_saved(1000);
        // 防抖窗内：pending 但未到期（不重复写盘）。
        assert!(!d.on_change(1200), "窗内跳过");
        assert!(d.has_pending());
        assert!(!d.is_due(1200), "窗内未到期");
        // 超窗后：is_due 置位，调用方补写成功后 on_saved 清 pending。
        assert!(d.is_due(1000 + SAVE_DEBOUNCE_MS), "到点必须可补写");
        d.on_saved(1000 + SAVE_DEBOUNCE_MS);
        assert!(!d.has_pending() && !d.is_due(1000 + SAVE_DEBOUNCE_MS + 1));
    }

    #[test]
    fn write_failure_keeps_the_configuration_pending() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut save = DebouncedSave::default();
        assert!(save.on_change(0));
        save.on_submitted(0, Some(rx));
        tx.send(false).unwrap();
        save.poll_receipt();
        assert!(save.has_pending());
        assert!(!save.is_due(SAVE_DEBOUNCE_MS - 1));
        assert!(save.is_due(SAVE_DEBOUNCE_MS));
    }

    #[test]
    fn completed_write_does_not_clear_a_newer_edit() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut save = DebouncedSave::default();
        assert!(save.on_change(0));
        save.on_submitted(0, Some(rx));
        assert!(!save.on_change(1));
        tx.send(true).unwrap();
        save.poll_receipt();
        assert!(save.is_due(SAVE_DEBOUNCE_MS));
    }
}

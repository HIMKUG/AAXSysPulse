//! One-slot render queue. The renderer always reads the latest configuration and snapshot.

use std::sync::{mpsc, Mutex};

use aaxsyspulse_core::config::Config;
use windows::Win32::Foundation::HWND;

struct RenderWorker {
    sender: Option<mpsc::SyncSender<isize>>,
    stopped: bool,
}

static WORKER: Mutex<RenderWorker> = Mutex::new(RenderWorker {
    sender: None,
    stopped: false,
});

static RENDER_CFG: Mutex<Option<Config>> = Mutex::new(None);

pub fn start() -> bool {
    let mut worker = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if worker.stopped {
        return false;
    }

    let (sender, receiver) = mpsc::sync_channel(1);
    let generation = crate::gdi::begin_render_generation();
    worker.sender = None;
    let spawned = std::thread::Builder::new()
        .name("overlay-render".into())
        .spawn(move || run(receiver, generation));
    match spawned {
        Ok(_) => {
            worker.sender = Some(sender);
            true
        }
        Err(error) => {
            crate::probe::degrade(&format!("overlay-render: failed to start: {error}"));
            false
        }
    }
}

fn run(receiver: mpsc::Receiver<isize>, generation: u64) {
    crate::gdi::set_worker_generation(generation);
    let _ = std::panic::catch_unwind(crate::render_d2d::warmup_if_cfg);
    for hwnd_addr in receiver {
        if generation != crate::gdi::render_generation() {
            break;
        }
        let epoch = crate::gdi::requested_epoch();
        let Some(config) = cfg_snapshot() else {
            continue;
        };
        let hwnd = HWND(hwnd_addr as *mut _);
        let snapshot = crate::window::snap_get();
        crate::gdi::render_frame_begin(generation);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::gdi::render(hwnd, &snapshot, &config, epoch);
        }));
        crate::gdi::render_frame_end(generation, result.is_ok().then_some(epoch));
        if result.is_err() && generation == crate::gdi::render_generation() {
            crate::probe::degrade("overlay-render: panic caught, invalidating frame");
            crate::gdi::invalidate_dib_cache();
        }
    }
}

pub fn publish_cfg(cfg: &Config) {
    *RENDER_CFG.lock().unwrap_or_else(|e| e.into_inner()) = Some(*cfg);
}

pub(crate) fn cfg_snapshot() -> Option<Config> {
    *RENDER_CFG.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn respawn() -> bool {
    start()
}

pub fn stop() {
    let mut worker = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if !worker.stopped {
        worker.stopped = true;
        worker.sender = None;
        crate::gdi::begin_render_generation();
    }
}

pub fn request(hwnd: HWND, cfg: &Config) {
    publish_cfg(cfg);
    let worker = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if worker.stopped {
        return;
    }
    crate::gdi::note_render_request();
    if let Some(sender) = &worker.sender {
        // A pending wake will read the latest published configuration.
        let _ = sender.try_send(hwnd.0 as isize);
    }
}

// src/runtime.rs — Strict UI/background separation via dedicated Tokio worker pools
use std::sync::Arc;
use std::time::Duration;

use tokio::runtime::{Builder, Handle, Runtime};

use crate::fs::mounts::MountMonitor;
use crate::fs::ops::FileOpsManager;
use crate::fs::thumbnail::{ThumbnailConfig, ThumbnailEngine};

/// Central handle owning all background execution pools and shared I/O engines.
/// The GTK main thread NEVER runs blocking filesystem, MIME, archive, or image work;
/// it exclusively dispatches tasks onto `RuntimeHub` and receives results via `async_channel`.
#[derive(Clone)]
pub struct RuntimeHub {
    rt: Arc<Runtime>,
    pub ops: Arc<FileOpsManager>,
    pub thumbs: Arc<ThumbnailEngine>,
    pub mounts: Arc<MountMonitor>,
    pub remote_timeout: Duration,
}

impl RuntimeHub {
    pub fn new(thumb_cfg: ThumbnailConfig, remote_timeout_ms: u64) -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let io_workers = cpus.clamp(2, 8);

        let rt = Builder::new_multi_thread()
            .worker_threads(io_workers)
            // File jobs, listings and stuck network mounts each hold a thread, so this must be
            // well above the number of jobs that run at once. Idle threads go away by themselves.
            .max_blocking_threads(128)
            .thread_name("thunder-io")
            .enable_all()
            .build()
            .expect("Failed to initialize Tokio I/O runtime");

        let handle = rt.handle().clone();
        let ops = Arc::new(FileOpsManager::new(handle.clone()));
        let thumbs = Arc::new(ThumbnailEngine::new(thumb_cfg));
        let mounts = Arc::new(MountMonitor::new(handle));
        rt.spawn_blocking(crate::fs::thumbnail::load_thumbnailers);

        Self {
            rt: Arc::new(rt),
            ops,
            thumbs,
            mounts,
            remote_timeout: Duration::from_millis(remote_timeout_ms.max(500)),
        }
    }

    pub fn handle(&self) -> Handle {
        self.rt.handle().clone()
    }

    pub fn spawn<F>(&self, future: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.rt.spawn(future)
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> tokio::task::JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.rt.spawn_blocking(f)
    }
}

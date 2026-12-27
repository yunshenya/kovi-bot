// SPDX-License-Identifier: GPL-3.0-only
//! 一个状态目录的两份快照共用有界 FIFO。写线程不接触业务锁，也不要求 Tokio 运行时存活。
use super::*;
use std::sync::{Mutex as StdMutex, atomic::AtomicU64, mpsc as channel};
use std::time::Instant;
use yunxi_runtime::continuous::latency::LatencyHistogram;

type Job = Box<dyn FnOnce(&Path) + Send>;

#[derive(Default)]
struct Stats {
    writes: LatencyHistogram,
    errors: u64,
    last_bytes: usize,
}

pub(in crate::jarvis::server) struct Writer {
    tx: channel::SyncSender<Option<Job>>,
    worker: Option<std::thread::JoinHandle<()>>,
    // 异步调用在取副本前串行；有严格耐久性要求的写入可紧跟在后台副本之后。
    pub(super) background: Arc<Mutex<()>>,
    revision: AtomicU64,
    stats: Arc<StdMutex<Stats>>,
}

impl Writer {
    pub(in crate::jarvis::server) fn start(dir: PathBuf) -> io::Result<Arc<Self>> {
        let (tx, rx) = channel::sync_channel::<Option<Job>>(1);
        let worker = std::thread::Builder::new()
            .name("jarvis-checkpoint".into())
            .spawn(move || {
                while let Ok(Some(job)) = rx.recv() {
                    job(&dir);
                }
            })?;
        Ok(Arc::new(Self {
            tx,
            worker: Some(worker),
            background: Arc::default(),
            revision: AtomicU64::new(0),
            stats: Arc::default(),
        }))
    }

    // 只在业务锁内分配序号和提交，不能让旧副本在新副本之后才进队。
    pub(in crate::jarvis::server) fn advance(&self) -> u64 {
        self.revision
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
    }

    pub(super) fn current(&self, revision: u64) -> bool {
        self.revision.load(Ordering::Relaxed) == revision
    }

    fn send(&self, job: Job) -> io::Result<()> {
        self.tx.send(Some(job)).map_err(|_| stopped())
    }

    pub(super) fn submit(
        &self,
        snapshot: Box<Checkpoint>,
        done: impl FnOnce(io::Result<()>) + Send + 'static,
    ) -> io::Result<()> {
        let stats = Arc::clone(&self.stats);
        self.send(Box::new(move |dir| {
            let started = Instant::now();
            let result = snapshot.save(dir);
            {
                let mut stats = stats.lock().unwrap_or_else(|e| e.into_inner());
                stats.writes.record_us(started.elapsed().as_micros() as u64);
                match &result {
                    Ok(bytes) => stats.last_bytes = *bytes,
                    Err(err) => {
                        stats.errors = stats.errors.saturating_add(1);
                        eprintln!("[yunxi-jarvis] 快照未完成，保留旧文件或待恢复提交: {err}");
                    }
                }
            }
            done(result.map(|_| ()));
        }))
    }

    /// 仅用于发布前必须等待落盘的提交点。收件方不依赖持锁的调用者唤醒。
    pub(super) fn barrier(&self, snapshot: Box<Checkpoint>) -> io::Result<()> {
        let (tx, rx) = channel::sync_channel(1);
        self.submit(snapshot, move |result| {
            let _ = tx.send(result);
        })?;
        rx.recv().map_err(|_| stopped())?
    }

    pub(in crate::jarvis::server) fn save_candidate(
        &self,
        candidate: SocialCandidate,
    ) -> io::Result<()> {
        let (tx, rx) = channel::sync_channel(1);
        self.send(Box::new(move |dir| {
            let _ = tx.send(storage::save_json(
                &dir.join("jepa-candidate.json"),
                &candidate,
            ));
        }))?;
        rx.recv().map_err(|_| stopped())?
    }

    pub(in crate::jarvis::server) fn load(&self) -> Value {
        let stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "latency": stats.writes.summary(),
            "errors": stats.errors,
            "last_bytes": stats.last_bytes,
            "queue_capacity": 1
        })
    }

    #[cfg(test)]
    pub(in crate::jarvis::server) async fn hold(&self) -> channel::Sender<()> {
        let (release, rx) = channel::channel();
        let (tx, started) = tokio::sync::oneshot::channel();
        self.send(Box::new(move |_| {
            let _ = tx.send(());
            let _ = rx.recv_timeout(Duration::from_secs(10));
        }))
        .unwrap();
        started.await.unwrap();
        release
    }
}

pub(super) fn stopped() -> io::Error {
    io::Error::other("快照写入线程已退出")
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.tx.send(None);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("[yunxi-jarvis] 快照写入线程异常退出");
        }
    }
}

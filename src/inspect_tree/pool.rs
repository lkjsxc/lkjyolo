//! Dedicated threads isolate blocking filesystem calls from both Tokio pools.
use super::*;
use std::sync::mpsc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

pub(super) const SLOTS: usize = 6;
type Job = Box<dyn FnOnce() + Send>;

pub(super) struct Pool {
    slots: Arc<Semaphore>,
    jobs: mpsc::SyncSender<Job>,
}

impl Pool {
    pub fn new() -> anyhow::Result<Self> {
        let (jobs, queue) = mpsc::sync_channel::<Job>(SLOTS);
        let queue = Arc::new(Mutex::new(queue));
        for _ in 0..SLOTS {
            let queue = queue.clone();
            std::thread::Builder::new()
                .name("git-inspector".into())
                .spawn(move || {
                    loop {
                        let next = queue.lock().unwrap().recv();
                        let Ok(job) = next else { break };
                        // A panicking job drops its sender and permit.
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                })?;
        }
        Ok(Self {
            slots: Arc::new(Semaphore::new(SLOTS)),
            jobs,
        })
    }

    pub fn reserve(&self) -> Result<OwnedSemaphorePermit> {
        self.slots.clone().try_acquire_owned().map_err(|_| Limit)
    }

    pub fn dispatch(
        &self,
        permit: OwnedSemaphorePermit,
        run: impl FnOnce() -> Result<Value> + Send + 'static,
    ) -> Result<oneshot::Receiver<Result<Value>>> {
        let (tx, rx) = oneshot::channel();
        self.jobs
            .try_send(Box::new(move || {
                let result = run();
                // A dropped receiver must never return capacity early.
                drop(permit);
                let _ = tx.send(result);
            }))
            .map_err(|_| Unavailable)?;
        Ok(rx)
    }
}

pub(super) struct Grants {
    owner: String,
    workspace: String,
    repos: BTreeMap<String, PathBuf>,
    common: BTreeMap<String, PathBuf>,
}

impl Grants {
    pub fn copy(access: &Access<'_>) -> Result<Self> {
        if [access.owner_id, access.workspace_id]
            .iter()
            .any(|s| s.is_empty() || s.len() > 256)
        {
            return Err(Unavailable);
        }
        Ok(Self {
            owner: access.owner_id.into(),
            workspace: access.workspace_id.into(),
            repos: access.repos.clone(),
            common: access.common_dirs.clone(),
        })
    }

    pub fn access(&self) -> Access<'_> {
        Access {
            owner_id: &self.owner,
            workspace_id: &self.workspace,
            repos: &self.repos,
            common_dirs: &self.common,
        }
    }
}

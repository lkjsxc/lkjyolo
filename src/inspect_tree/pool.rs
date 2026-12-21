//! Dedicated threads isolate blocking filesystem calls from both Tokio pools.
use super::*;
use std::sync::mpsc;
use tokio::sync::oneshot;

pub(super) const SLOTS: usize = 6;
type Job = Box<dyn FnOnce() + Send>;

pub(super) struct Pool {
    slots: Arc<Mutex<Vec<String>>>,
    jobs: mpsc::SyncSender<Job>,
}

pub(super) struct Permit {
    slots: Arc<Mutex<Vec<String>>>,
    owner: String,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut slots = self.slots.lock().unwrap();
        let i = slots.iter().position(|o| o == &self.owner).unwrap();
        slots.swap_remove(i);
    }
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
            slots: Arc::default(),
            jobs,
        })
    }

    pub fn reserve(&self, owner: &str) -> Result<Permit> {
        let mut slots = self.slots.lock().unwrap();
        if slots.len() == SLOTS || slots.iter().filter(|o| *o == owner).count() >= 2 {
            return Err(Limit);
        }
        slots.push(owner.into());
        Ok(Permit {
            slots: self.slots.clone(),
            owner: owner.into(),
        })
    }

    pub fn dispatch(
        &self,
        permit: Permit,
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
    generation: u64,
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
            generation: access.grant_generation,
            repos: access.repos.clone(),
            common: access.common_dirs.clone(),
        })
    }

    pub fn access(&self) -> Access<'_> {
        Access {
            owner_id: &self.owner,
            workspace_id: &self.workspace,
            grant_generation: self.generation,
            repos: &self.repos,
            common_dirs: &self.common,
        }
    }
}

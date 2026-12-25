use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

pub fn absolute(path: &Path) -> Result<PathBuf> {
    let path = if path == Path::new("~") {
        home()?
    } else if let Ok(relative) = path.strip_prefix("~/") {
        home()?.join(relative)
    } else {
        path.to_path_buf()
    };
    Ok(if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    })
}

pub fn private_dir(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(
            !meta.file_type().is_symlink(),
            "State directory must not be a symlink: {}",
            path.display()
        );
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let meta = fs::metadata(path)?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() },
        "State directory is not owned by this user: {}",
        path.display()
    );
    ensure!(
        meta.mode() & 0o077 == 0,
        "State directory must have mode 0700: {}",
        path.display()
    );
    Ok(())
}

pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    let parent = path.parent().context("Missing parent directory")?;
    let temporary = parent.join(format!(".lkjyolo-{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut data = serde_json::to_vec_pretty(value)?;
    data.push(b'\n');
    atomic_write(path, &data, 0o600)
}

/// Closing the descriptor releases flock, including on early return or panic.
pub fn lock(path: &Path) -> Result<File> {
    let file = lock_file(path)?;
    file.lock_exclusive()?;
    Ok(file)
}

/// A competing worker already owns this request; do not wait for its command.
pub fn try_lock(path: &Path) -> Result<Option<File>> {
    let file = lock_file(path)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// A lock named after one request or session. Its file goes with it, or every
/// call would leave one behind. Only the holder removes it, and only while it
/// holds the lock.
#[derive(Debug)]
pub struct KeyLock {
    file: File,
    path: PathBuf,
    /// Set to false to leave the file in place on release.
    pub remove: bool,
}

impl KeyLock {
    pub fn wait(path: &Path) -> Result<Self> {
        loop {
            let held = Self {
                file: lock(path)?,
                path: path.to_owned(),
                remove: true,
            };
            if held.current()? {
                return Ok(held);
            }
        }
    }

    /// None while another holder has it.
    pub fn attempt(path: &Path) -> Result<Option<Self>> {
        loop {
            let Some(file) = try_lock(path)? else {
                return Ok(None);
            };
            let held = Self {
                file,
                path: path.to_owned(),
                remove: true,
            };
            if held.current()? {
                return Ok(Some(held));
            }
        }
    }

    /// The previous holder may have removed the file between open and flock.
    /// A lock on a removed file excludes nobody: open the new one instead.
    fn current(&self) -> Result<bool> {
        let ours = self.file.metadata()?;
        match fs::symlink_metadata(&self.path) {
            Ok(there) => Ok((there.dev(), there.ino()) == (ours.dev(), ours.ino())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

impl Drop for KeyLock {
    fn drop(&mut self) {
        // The lock is still held here; the descriptor closes afterwards.
        if self.remove && self.current().unwrap_or(false) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Remove lock files whose holder was killed, a few per call, so that a large
/// backlog costs no request much and still shrinks with each one.
/// `unused` gets the file name without ".lock".
pub fn sweep_locks(dir: &Path, unused: impl Fn(&str) -> bool) -> Result<()> {
    const ENTRIES: usize = 4096;
    const REMOVALS: usize = 64;
    const AGE: Duration = Duration::from_secs(3600);
    let mut removed = 0;
    for entry in fs::read_dir(dir)?.take(ENTRIES) {
        if removed == REMOVALS {
            break;
        }
        let entry = entry?;
        let name = entry.file_name();
        let Some(key) = name.to_str().and_then(|n| n.strip_suffix(".lock")) else {
            continue;
        };
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > AGE));
        if old && unused(key) {
            removed += usize::from(KeyLock::attempt(&entry.path())?.is_some());
        }
    }
    Ok(())
}

fn lock_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn file_sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let count = file.read(&mut buf)?;
        if count == 0 {
            break;
        }
        digest.update(&buf[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub fn fingerprint(pid: u32) -> Option<String> {
    let raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<_> = raw.get(raw.rfind(')')? + 2..)?.split_whitespace().collect();
    if *fields.first()? == "Z" {
        return None;
    }
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(format!("{}:{}", boot.trim(), fields.get(19)?))
}

pub fn detached(command: &mut Command) -> &mut Command {
    // Only an async-signal-safe syscall runs between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

pub fn wait_child(child: &mut Child, seconds: u64) -> Result<std::process::ExitStatus> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Process timed out after {seconds} seconds");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn append_log(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    #[test]
    fn key_locks_exclude_each_other_and_leave_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.lock");
        let (held, turns) = (AtomicBool::new(false), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for n in 0..8 {
                let (path, held, turns) = (&path, &held, &turns);
                scope.spawn(move || {
                    for _ in 0..400 {
                        let guard = if n % 2 == 0 {
                            KeyLock::wait(path).unwrap()
                        } else {
                            match KeyLock::attempt(path).unwrap() {
                                Some(guard) => guard,
                                None => continue,
                            }
                        };
                        assert!(!held.swap(true, SeqCst), "two holders at once");
                        std::thread::yield_now();
                        held.store(false, SeqCst);
                        turns.fetch_add(1, SeqCst);
                        drop(guard);
                    }
                });
            }
        });
        assert!(turns.load(SeqCst) >= 1600);
        assert!(!path.exists());
    }

    #[test]
    fn sweep_takes_only_old_unused_and_free_locks() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(format!("{name}.lock"));
        // More files that must stay than one call may remove.
        let waiting: Vec<_> = (0..100).map(|n| format!("queued-{n}")).collect();
        let named = ["queued", "held", "fresh", "stale"];
        for name in waiting.iter().map(String::as_str).chain(named) {
            let file = lock_file(&path(name)).unwrap();
            if name != "fresh" {
                file.set_modified(SystemTime::now() - Duration::from_secs(7200))
                    .unwrap();
            }
        }
        let held = lock(&path("held")).unwrap();
        sweep_locks(dir.path(), |key| !key.starts_with("queued")).unwrap();
        assert!(!path("stale").exists());
        for name in waiting
            .iter()
            .map(String::as_str)
            .chain(["queued", "held", "fresh"])
        {
            assert!(path(name).exists(), "{name}");
        }
        drop(held);
    }
}

//! Files use ordinary OS permissions. Hash guards prevent accidental stale edits;
//! they are not a sandbox and do not serialize unrelated editors.
use crate::util::*;
use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    pub path: PathBuf,
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "read_limit")]
    pub limit: u64,
}
fn read_limit() -> u64 {
    32768
}

/// JSON cannot carry a non-UTF-8 path. Report the name that the caller used,
/// which came from JSON and still leads to the same file.
fn shown<'a>(real: &'a Path, requested: &'a Path) -> &'a Path {
    if real.to_str().is_some() {
        real
    } else {
        requested
    }
}

const EDITABLE_LIMIT: u64 = 16 * 1024 * 1024;

// Hash and copy from the same stream so a concurrent write between passes
// cannot give us a page from a different read than its digest.
fn read_editable(
    file: impl Read,
    args: &ReadArgs,
    size_hint: u64,
    bytes: &mut Vec<u8>,
) -> Result<(u64, String)> {
    const CHUNK: usize = 64 * 1024;
    let mut reader = file.take(EDITABLE_LIMIT + 1);
    // procfs reports length 0. An integer sysctl gives its value only to the first
    // read, so that read must have room for all of it.
    let first = if size_hint == 0 {
        CHUNK
    } else {
        size_hint.min(CHUNK as u64) as usize
    };
    let mut buf = vec![0; first];
    let mut digest = Sha256::new();
    let mut size = 0;
    bytes.reserve_exact(args.limit.min(size_hint.saturating_sub(args.offset)) as usize);
    loop {
        let count = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        let start = args.offset.saturating_sub(size).min(count as u64) as usize;
        size += count as u64;
        ensure!(size <= EDITABLE_LIMIT, "File grew during read; retry");
        let len = (count - start).min(args.limit as usize - bytes.len());
        bytes.extend_from_slice(&buf[start..start + len]);
        digest.update(&buf[..count]);
        // A small metadata length need not mean a small stream.
        if size > size_hint && buf.len() < CHUNK {
            buf.resize(CHUNK, 0);
        }
    }
    Ok((size, format!("{:x}", digest.finalize())))
}

pub fn read(args: ReadArgs) -> Result<Value> {
    ensure!(args.path.is_absolute(), "path must be absolute");
    ensure!(
        (1..=262144).contains(&args.limit),
        "limit must be 1..262144 bytes"
    );
    let path = args.path.canonicalize()?;
    let metadata = fs::metadata(&path)?;
    let shown = shown(&path, &args.path);
    if metadata.is_dir() {
        let mut entries = Vec::new();
        // Bound each response even for very large directories.
        for entry in fs::read_dir(&path)?.skip(args.offset as usize).take(501) {
            let entry = entry?;
            let kind = entry.file_type()?;
            entries.push(json!({"name":entry.file_name().to_string_lossy(),"kind":if kind.is_dir(){"directory"}else if kind.is_symlink(){"symlink"}else{"file"}}));
        }
        let truncated = entries.len() > 500;
        entries.truncate(500);
        return Ok(
            json!({"path":shown,"kind":"directory","entries":entries,"next_offset":args.offset+entries.len() as u64,"truncated":truncated,"note":"Directory offsets are entry counts; concurrent changes may reorder entries."}),
        );
    }
    ensure!(
        metadata.is_file(),
        "Only regular files and directories can be read"
    );
    let mut file = File::open(&path)?;
    let mut bytes = Vec::new();
    let mut hash = None;
    let size;
    if metadata.len() <= EDITABLE_LIMIT {
        let (actual_size, digest) = read_editable(file, &args, metadata.len(), &mut bytes)?;
        size = actual_size;
        hash = Some(digest);
    } else {
        size = metadata.len();
        file.seek(SeekFrom::Start(args.offset))?;
        file.take(args.limit).read_to_end(&mut bytes)?;
    }
    // A page of text can end inside a character. Leave that character for the
    // next page instead of returning the whole page as base64.
    if args.offset.saturating_add(bytes.len() as u64) < size
        && let Err(e) = std::str::from_utf8(&bytes)
        && e.error_len().is_none()
        && e.valid_up_to() > 0
    {
        bytes.truncate(e.valid_up_to());
    }
    let next = args
        .offset
        .checked_add(bytes.len() as u64)
        .context("offset overflow")?;
    let mut value = json!({"path":shown,"kind":"file","offset":args.offset,"next_offset":next,"size_bytes":size,"eof":next>=size});
    match String::from_utf8(bytes) {
        Ok(text) => value["text"] = json!(text),
        Err(error) => {
            value["base64"] =
                json!(base64::engine::general_purpose::STANDARD.encode(error.as_bytes()))
        }
    }
    // A full hash is available for editable files. Large log reads stay cheap.
    if let Some(hash) = hash {
        value["sha256"] = json!(hash);
    }
    Ok(value)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub path: PathBuf,
    pub before_sha256: String,
    pub content: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchArgs {
    pub changes: Vec<Change>,
}

pub fn validate_patch(args: &PatchArgs) -> Result<()> {
    ensure!(
        !args.changes.is_empty() && args.changes.len() <= 64,
        "Use 1..64 changes"
    );
    let mut total = 0;
    for c in &args.changes {
        ensure!(c.path.is_absolute(), "path must be absolute");
        ensure!(
            c.before_sha256 == "absent"
                || (c.before_sha256.len() == 64
                    && c.before_sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())),
            "before_sha256 must be absent or a lowercase SHA-256"
        );
        ensure!(
            c.content.is_some() || c.before_sha256 != "absent",
            "Cannot delete an absent file"
        );
        total += c.content.as_ref().map_or(0, String::len);
    }
    ensure!(total <= 1024 * 1024, "Patch content exceeds 1 MiB");
    Ok(())
}

fn check(path: &Path, expected: &str) -> Result<u32> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "Target must be a regular non-symlink file"
            );
            ensure!(
                expected != "absent" && file_sha256(path)? == expected,
                "Hash conflict: {}",
                path.display()
            );
            Ok(meta.permissions().mode() & 0o777)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure!(expected == "absent", "File disappeared: {}", path.display());
            Ok(0o644)
        }
        Err(e) => Err(e.into()),
    }
}

pub fn apply(state: &Path, value: &Value, dispatched: &mut bool) -> Result<Value> {
    let args: PatchArgs = serde_json::from_value(value.clone())?;
    validate_patch(&args)?;
    let _lock = lock(&state.join("files.lock"))?;
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    for c in &args.changes {
        let parent = c.path.parent().context("Missing parent")?.canonicalize()?;
        let path = parent.join(c.path.file_name().context("Missing file name")?);
        ensure!(seen.insert(path.clone()), "Duplicate target");
        let mode = check(&path, &c.before_sha256)?;
        targets.push((path, mode));
    }
    let mut changed = Vec::new();
    for (c, (path, mode)) in args.changes.iter().zip(targets) {
        check(&path, &c.before_sha256)?;
        // From this point a crash can leave a partial batch: the journal records
        // unknown, never retries it. Each individual replacement is atomic.
        *dispatched = true;
        let shown = shown(&path, &c.path);
        if let Some(content) = &c.content {
            if let Err(e) = atomic_write(&path, content.as_bytes(), mode) {
                // The first target still matches, so nothing was applied.
                *dispatched = !changed.is_empty() || check(&path, &c.before_sha256).is_err();
                return Err(e);
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
            changed.push(json!({"path":shown,"sha256":sha256(content.as_bytes())}));
        } else {
            if let Err(e) = fs::remove_file(&path) {
                *dispatched = !changed.is_empty() || check(&path, &c.before_sha256).is_err();
                return Err(e.into());
            }
            File::open(path.parent().unwrap())?.sync_all()?;
            changed.push(json!({"path":shown,"deleted":true}));
        }
    }
    Ok(json!({"changed":changed}))
}

#[cfg(test)]
mod read_tests {
    use super::*;
    use std::io;

    struct ShortReads<'a> {
        data: &'a [u8],
        interrupted: bool,
    }

    impl Read for ShortReads<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(buf.len() <= 65536);
            if !self.interrupted {
                self.interrupted = true;
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = buf.len().min(1009);
            self.data.read(&mut buf[..n])
        }
    }

    #[test]
    fn page_crosses_short_reads_and_hash_covers_the_whole_stream() -> Result<()> {
        let data: Vec<_> = (0..70000).map(|i| (i % 251) as u8).collect();
        let args = ReadArgs {
            path: PathBuf::new(),
            offset: 64000,
            limit: 4096,
        };
        let mut page = Vec::new();
        let (size, hash) = read_editable(
            ShortReads {
                data: &data,
                interrupted: false,
            },
            &args,
            EDITABLE_LIMIT,
            &mut page,
        )?;
        assert_eq!(size, data.len() as u64);
        assert_eq!(hash, sha256(&data));
        assert_eq!(page, data[64000..68096]);
        Ok(())
    }

    // procfs reports length 0, and an integer sysctl answers only at position 0.
    #[cfg(target_os = "linux")]
    #[test]
    fn integer_sysctl_is_read_whole() -> Result<()> {
        let path = Path::new("/proc/sys/kernel/pid_max");
        let value = read(ReadArgs {
            path: path.to_owned(),
            offset: 0,
            limit: 32768,
        })?;
        assert_eq!(value["text"], json!(fs::read_to_string(path)?));
        assert_eq!(value["sha256"], json!(file_sha256(path)?));
        Ok(())
    }

    #[test]
    fn growth_stops_at_the_first_byte_over_the_cap() {
        let mut file = io::repeat(0).take(EDITABLE_LIMIT + 2);
        let args = ReadArgs {
            path: PathBuf::new(),
            offset: u64::MAX,
            limit: 4096,
        };
        let err = read_editable(&mut file, &args, 1, &mut Vec::new()).unwrap_err();
        assert_eq!(err.to_string(), "File grew during read; retry");
        assert_eq!(file.limit(), 1);
    }
}

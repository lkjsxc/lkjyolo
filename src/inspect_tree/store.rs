//! Read only the operator's Git directory. No repository discovery, Git
//! configuration, replace refs, alternates, filters or working tree access.
mod pack;
use super::{Error::*, MAX_BLOB, Result, valid_oid};
use flate2::bufread::ZlibDecoder;
use ring::digest;
use rustix::fs::{Mode, OFlags, openat};
use std::{
    collections::HashSet,
    fs::File,
    io::{BufReader, Read},
    os::unix::fs::MetadataExt,
    path::Path,
};

pub(super) struct Store {
    dir: File,
    packs: Vec<String>,
    budget: usize,
}

const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

fn child(dir: &File, name: &str, flags: OFlags) -> Result<File> {
    openat(dir, name, READ | flags, Mode::empty())
        .map(File::from)
        .map_err(|e| {
            if e == rustix::io::Errno::NOENT {
                Missing
            } else {
                Unavailable
            }
        })
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(out, "{b:02x}").unwrap();
    }
    out
}

struct Object {
    kind: &'static str,
    bytes: Vec<u8>,
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        let root = File::open(root).map_err(|_| Unavailable)?;
        let dir = match child(&root, ".git", OFlags::DIRECTORY) {
            Err(Missing) => root, // Explicit bare repository
            other => other?,
        };
        let objects = child(&dir, "objects", OFlags::DIRECTORY)?;
        let mut packs = Vec::new();
        if let Ok(pack) = child(&objects, "pack", OFlags::DIRECTORY) {
            for entry in rustix::fs::Dir::new(pack).map_err(|_| Unavailable)? {
                let entry = entry.map_err(|_| Unavailable)?;
                let Some(id) = entry
                    .file_name()
                    .to_str()
                    .ok()
                    .and_then(|n| n.strip_prefix("pack-"))
                    .and_then(|s| s.strip_suffix(".idx"))
                else {
                    continue;
                };
                if valid_oid(id) {
                    if packs.len() == 256 {
                        return Err(Limit);
                    }
                    packs.push(id.to_owned());
                }
            }
        }
        Ok(Self {
            dir,
            packs,
            budget: 256 * 1024 * 1024,
        })
    }

    pub fn identity(&self) -> Result<(u64, u64)> {
        let meta = self.dir.metadata().map_err(|_| Unavailable)?;
        Ok((meta.dev(), meta.ino()))
    }

    fn file(&self, path: &str) -> Result<File> {
        let mut dir = &self.dir;
        let mut opened;
        let mut parts = path.split('/').peekable();
        while let Some(name) = parts.next() {
            if matches!(name, "" | "." | "..") {
                return Err(Unavailable);
            }
            if parts.peek().is_none() {
                let file = child(dir, name, OFlags::empty())?;
                return if file.metadata().map_err(|_| Unavailable)?.is_file() {
                    Ok(file)
                } else {
                    Err(Unavailable)
                };
            }
            opened = child(dir, name, OFlags::DIRECTORY)?;
            dir = &opened;
        }
        Err(Unavailable)
    }

    fn text(&self, path: &str, limit: usize) -> Result<String> {
        let mut text = String::new();
        self.file(path)?
            .take(limit as u64 + 1)
            .read_to_string(&mut text)
            .map_err(|_| Unavailable)?;
        if text.len() > limit {
            return Err(Limit);
        }
        Ok(text)
    }

    // Resolve once. Only a regular local branch or detached HEAD is permitted.
    fn head(&self) -> Result<String> {
        let head = self.text("HEAD", 1024)?;
        let head = head.trim_end();
        let oid = if let Some(name) = head.strip_prefix("ref: refs/heads/") {
            let name = format!("refs/heads/{name}");
            match self.text(&name, 128) {
                Ok(text) => text.trim_end().to_owned(),
                Err(Missing) => self
                    .text("packed-refs", MAX_BLOB)?
                    .lines()
                    .find_map(|line| {
                        let (oid, r) = line.split_once(' ')?;
                        (r == name).then(|| oid.to_owned())
                    })
                    .ok_or(Missing)?,
                Err(e) => return Err(e),
            }
        } else {
            head.to_owned()
        };
        if !valid_oid(&oid) {
            return Err(Unavailable);
        }
        Ok(oid)
    }

    pub fn resolve(&mut self, revision: &str) -> Result<(String, String)> {
        let head = self.head()?;
        if revision != "HEAD" && (!valid_oid(revision) || revision.len() != head.len()) {
            return Err(Invalid);
        }
        let mut queue = std::collections::VecDeque::from([head]);
        let mut seen = HashSet::new();
        while let Some(oid) = queue.pop_front() {
            if !seen.insert(oid.clone()) {
                continue;
            }
            let (tree, parents) = self.commit(&oid)?;
            if revision == "HEAD" || revision == oid {
                return Ok((oid, tree));
            }
            if seen.len() + queue.len() + parents.len() > 16384 {
                return Err(Limit);
            }
            queue.extend(parents);
        }
        Err(Unavailable)
    }

    pub fn commit(&mut self, oid: &str) -> Result<(String, Vec<String>)> {
        let bytes = self.read(oid, "commit", MAX_BLOB)?;
        let mut lines = bytes.split(|&b| b == b'\n');
        let parse = |b: &[u8]| {
            let s = std::str::from_utf8(b).map_err(|_| Unavailable)?;
            if !valid_oid(s) || s.len() != oid.len() {
                return Err(Unavailable);
            }
            Ok(s.to_owned())
        };
        let tree = parse(
            lines
                .next()
                .and_then(|l| l.strip_prefix(b"tree "))
                .ok_or(Unavailable)?,
        )?;
        let mut parents = Vec::new();
        for line in lines {
            let Some(parent) = line.strip_prefix(b"parent ") else {
                break;
            };
            if parents.len() == 16384 {
                return Err(Limit);
            }
            parents.push(parse(parent)?);
        }
        Ok((tree, parents))
    }

    pub fn lookup(&mut self, tree: &str, path: &str) -> Result<String> {
        let mut oid = tree.to_owned();
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            let data = self.read(&oid, "tree", MAX_BLOB)?;
            let mut rest = data.as_slice();
            loop {
                if rest.is_empty() {
                    return Err(Missing);
                }
                let end = rest.iter().position(|b| *b == 0).ok_or(Unavailable)?;
                let entry = &rest[..end];
                let sep = entry.iter().position(|b| *b == b' ').ok_or(Unavailable)?;
                let (id, tail) = rest[end + 1..]
                    .split_at_checked(tree.len() / 2)
                    .ok_or(Unavailable)?;
                if &entry[sep + 1..] == part.as_bytes() {
                    match (&entry[..sep], parts.peek()) {
                        (b"40000", Some(_)) | (b"100644" | b"100755", None) => {}
                        _ => return Err(Invalid),
                    }
                    oid = hex(id);
                    break;
                }
                rest = tail;
            }
        }
        Ok(oid)
    }

    pub fn blob(&mut self, oid: &str, remaining: usize) -> Result<Vec<u8>> {
        self.read(oid, "blob", remaining.min(MAX_BLOB))
    }

    fn read(&mut self, oid: &str, kind: &str, limit: usize) -> Result<Vec<u8>> {
        let object = self.object(oid, limit, 0)?;
        if object.kind != kind {
            return Err(Unavailable);
        }
        Ok(object.bytes)
    }

    fn object(&mut self, oid: &str, limit: usize, depth: u8) -> Result<Object> {
        if depth > 64 {
            return Err(Limit);
        }
        let object = match self.file(&format!("objects/{}/{}", &oid[..2], &oid[2..])) {
            Ok(file) => {
                let mut input = ZlibDecoder::new(BufReader::new(file.take(2 * MAX_BLOB as u64)));
                let mut header = [0; 32];
                let n = read_header(&mut input, &mut header)?;
                let (kind, size) = std::str::from_utf8(&header[..n])
                    .map_err(|_| Unavailable)?
                    .split_once(' ')
                    .ok_or(Unavailable)?;
                let kind = match kind {
                    "blob" => "blob",
                    "tree" => "tree",
                    "commit" => "commit",
                    _ => return Err(Unavailable),
                };
                let size = size.parse().map_err(|_| Limit)?;
                let bytes = self.inflate(&mut input, size, limit)?;
                Object { kind, bytes }
            }
            Err(Missing) => self.packed(oid, limit, depth)?,
            Err(e) => return Err(e),
        };
        let algorithm = if oid.len() == 40 {
            &digest::SHA1_FOR_LEGACY_USE_ONLY
        } else {
            &digest::SHA256
        };
        let mut hash = digest::Context::new(algorithm);
        hash.update(format!("{} {}\0", object.kind, object.bytes.len()).as_bytes());
        hash.update(&object.bytes);
        if hex(hash.finish().as_ref()) != oid {
            return Err(Unavailable);
        }
        Ok(object)
    }

    fn charge(&mut self, size: usize, limit: usize) -> Result<()> {
        if size > limit {
            return Err(Limit);
        }
        self.budget = self.budget.checked_sub(size + 64).ok_or(Limit)?;
        Ok(())
    }

    fn inflate(&mut self, input: &mut impl Read, size: usize, limit: usize) -> Result<Vec<u8>> {
        self.charge(size, limit)?;
        let mut bytes = vec![0; size];
        input.read_exact(&mut bytes).map_err(|_| Unavailable)?;
        if input.read(&mut [0]).map_err(|_| Unavailable)? != 0 {
            return Err(Unavailable);
        }
        Ok(bytes)
    }
}

fn read_header(input: &mut impl Read, header: &mut [u8]) -> Result<usize> {
    for (n, b) in header.iter_mut().enumerate() {
        input
            .read_exact(std::slice::from_mut(b))
            .map_err(|_| Unavailable)?;
        if *b == 0 {
            return Ok(n);
        }
    }
    Err(Limit)
}

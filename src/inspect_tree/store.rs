//! Read only the operator's Git directory. No repository discovery, Git
//! configuration, replace refs, alternates, filters or working tree access.
mod dirs;
mod pack;
#[cfg(test)]
mod tests;
use super::{Error::*, MAX_BLOB, Result, valid_oid};
use dirs::{Dirs, child, contents, regular, text};
use flate2::bufread::ZlibDecoder;
use ring::digest;
use rustix::fs::{Mode, OFlags, openat};
use std::{
    collections::HashSet,
    fs::File,
    io::{BufReader, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, Instant},
};

pub(super) struct Store {
    dirs: Dirs,
    packs: Vec<(String, Option<pack::Index>)>,
    open_packs: std::collections::BTreeMap<String, std::sync::Arc<File>>,
    refreshed: bool,
    packed_refs: String,
    budget: usize,
    lookups: usize,
    deadline: Instant,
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
    pub fn open(root: &Path, common: Option<&Path>) -> Result<Self> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut store = Self {
            dirs: Dirs::open(root, common)?,
            packs: Default::default(),
            open_packs: Default::default(),
            refreshed: false,
            packed_refs: String::new(),
            budget: 256 << 20,
            lookups: 65536,
            deadline,
        };
        for path in ["objects/info/alternates", "objects/info/http-alternates"] {
            if store.open_path(path, OFlags::empty())?.is_some() {
                return Err(Unavailable);
            }
        }
        if let Some(dir) = store.open_path("refs/replace", OFlags::DIRECTORY)? {
            for entry in rustix::fs::Dir::new(dir).map_err(|_| Unavailable)? {
                if !matches!(
                    entry.map_err(|_| Unavailable)?.file_name().to_bytes(),
                    b"." | b".."
                ) {
                    return Err(Unavailable);
                }
            }
        }
        if let Some(file) = store.file("packed-refs")? {
            // Ref names are bytes. HEAD must be UTF-8, so it can never name
            // a ref on a line that is not. Skip only those lines.
            store.packed_refs = contents(file, MAX_BLOB)?
                .split(|&b| b == b'\n')
                .filter_map(|line| std::str::from_utf8(line).ok())
                .collect::<Vec<_>>()
                .join("\n");
            if store
                .packed_refs
                .lines()
                .any(|l| l.contains(" refs/replace/"))
            {
                return Err(Unavailable);
            }
        }
        store.list_packs()?;
        store.check_time()?;
        Ok(store)
    }

    pub fn identity(&self) -> [(u64, u64); 3] {
        self.dirs.identity
    }

    fn open_path(&self, path: &str, flags: OFlags) -> Result<Option<File>> {
        let mut dir = &self.dirs.common;
        let mut opened;
        let mut parts = path.split('/').peekable();
        while let Some(name) = parts.next() {
            if parts.peek().is_none() {
                return child(dir, name, flags);
            }
            let Some(next) = child(dir, name, OFlags::DIRECTORY)? else {
                return Ok(None);
            };
            opened = next;
            dir = &opened;
        }
        Err(Unavailable)
    }

    fn file(&self, path: &str) -> Result<Option<File>> {
        self.open_path(path, OFlags::empty())?
            .map(regular)
            .transpose()
    }

    // Resolve once. HEAD is private to a worktree, local branches are shared.
    fn head(&self) -> Result<String> {
        let head = text(
            child(&self.dirs.git, "HEAD", OFlags::empty())?.ok_or(Unavailable)?,
            1024,
        )?;
        let head = head.trim_end();
        let oid = if let Some(name) = head.strip_prefix("ref: refs/heads/") {
            let name = format!("refs/heads/{name}");
            match self.file(&name)? {
                Some(file) => text(file, 128)?.trim_end().to_owned(),
                None => self
                    .packed_refs
                    .lines()
                    .find_map(|line| {
                        let (oid, r) = line.split_once(' ')?;
                        (r == name).then(|| oid.to_owned())
                    })
                    .ok_or(Unavailable)?,
            }
        } else {
            head.to_owned()
        };
        if !valid_oid(&oid) {
            return Err(Unavailable);
        }
        Ok(oid)
    }

    fn check_time(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(Limit);
        }
        Ok(())
    }

    fn tick(&mut self) -> Result<()> {
        self.check_time()?;
        self.lookups = self.lookups.checked_sub(1).ok_or(Limit)?;
        Ok(())
    }

    pub fn resolve(&mut self, revision: &str) -> Result<(String, String)> {
        self.check_time()?;
        let head = self.head()?;
        if revision != "HEAD" && (!valid_oid(revision) || revision.len() != head.len()) {
            return Err(Invalid);
        }
        let mut queue = std::collections::VecDeque::from([head]);
        let mut seen = HashSet::new();
        while let Some(oid) = queue.pop_front() {
            self.tick()?;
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
        self.check_time()?;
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
                    self.check_time()?;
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
        self.check_time()?;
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
        self.tick()?;
        let object = match self.file(&format!("objects/{}/{}", &oid[..2], &oid[2..]))? {
            Some(file) => {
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
            None => self.packed(oid, limit, depth)?,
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
        self.check_time()?;
        Ok(object)
    }

    fn charge(&mut self, size: usize, limit: usize) -> Result<()> {
        self.check_time()?;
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

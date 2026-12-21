//! Offline immutable reads. The embedding operator supplies the authenticated
//! identity and current grants separately from untrusted JSON lines.
pub mod dag;
mod pool;
mod store;

use crate::{journal::validate_id, util::sha256};
use Error::*;
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ring::{
    aead::{self, Aad, LessSafeKey, Nonce},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{BufRead, Read, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use store::Store;

const MAX_BLOB: usize = 4 << 20;
const MAX_EXPANSION: usize = 16 << 20;
const OWNER: usize = 32 << 20;
const GLOBAL: usize = 128 << 20;
const TTL: Duration = Duration::from_secs(300);
pub(crate) const INPUT: usize = 64 << 10;

#[derive(Debug)]
enum Error {
    Invalid,
    Conflict,
    Missing,
    Unavailable,
    Retry,
    Limit,
    Expired,
    Changed(Vec<String>),
}
type Result<T> = std::result::Result<T, Error>;

impl Error {
    fn response(self) -> Value {
        let code = match self {
            Conflict => "conflict",
            Invalid => "invalid",
            Missing => "missing",
            Retry => return json!({"status":"error","code":"storage_busy","retryable":true}),
            Unavailable => "unavailable",
            Limit => "limit",
            Expired => "expired",
            Changed(paths) => return json!({"status":"error","code":"changed","paths":paths}),
        };
        json!({"status":"error","code":code})
    }
}

fn valid_oid(id: &str) -> bool {
    matches!(id.len(), 40 | 64)
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_path(path: &str) -> bool {
    path.len() <= 256
        && !path.contains('\0')
        && path.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Request {
    Manifest {
        request_id: String,
        repo: String,
        revision: String,
        paths: Vec<String>,
    },
    Bundle {
        request_id: String,
        snapshot: String,
        tree: String,
        ranges: Vec<MapObject<Range>>,
    },
    Page {
        request_id: String,
        cursor: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    path: String,
    oid: String,
    offset: u64,
    length: u64,
}

// Derived struct deserializers also accept positional sequences. Require
// an object while retaining duplicate-key checks in the derived visitor.
#[derive(Serialize)]
pub(crate) struct MapObject<T>(pub(crate) T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for MapObject<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Object<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
            type Value = MapObject<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(MapObject)
            }
        }
        d.deserialize_map(Object(std::marker::PhantomData))
    }
}

#[derive(Serialize)]
struct Entry {
    path: String,
    oid: String,
    sha256: String,
    size: usize,
}

struct Snapshot {
    handle: String,
    owner: String,
    workspace: String,
    generation: u64,
    repo: String,
    directory: [(u64, u64); 3],
    commit: String,
    tree: String,
    files: Vec<Entry>,
    digest: String,
    created: Instant,
    charge: usize,
}

/// Rebuild these grants from the authenticated context on every call.
/// A repo name maps to a trusted absolute worktree or bare repository root.
pub struct Access<'a> {
    pub owner_id: &'a str,
    pub workspace_id: &'a str,
    pub grant_generation: u64,
    pub repos: &'a BTreeMap<String, PathBuf>,
    /// Optional exact Git common directory for each linked repository alias.
    pub common_dirs: &'a BTreeMap<String, PathBuf>,
}

impl Access<'_> {
    fn open(&self, name: &str) -> Result<Store> {
        let path = self
            .repos
            .get(name)
            .filter(|p| p.is_absolute())
            .ok_or(Unavailable)?;
        Store::open(path, self.common_dirs.get(name).map(PathBuf::as_path))
    }
}

#[derive(Default)]
struct Cache(VecDeque<Arc<Snapshot>>);

impl Cache {
    fn insert(&mut self, s: Arc<Snapshot>) -> Result<()> {
        self.0.retain(|v| v.created.elapsed() < TTL);
        let mut bytes = s.charge;
        let mut owner_bytes = s.charge;
        let mut reclaimable = 0;
        let mut count = 1;
        for v in &self.0 {
            bytes += v.charge;
            if v.owner == s.owner {
                owner_bytes += v.charge;
                if v.workspace == s.workspace {
                    count += 1;
                    reclaimable += v.charge;
                }
            }
        }
        // Check admission before evicting anything. Only this owner may
        // surrender capacity, even when another owner's entry is older.
        if owner_bytes - reclaimable > OWNER || bytes - reclaimable > GLOBAL {
            return Err(Limit);
        }
        self.0.retain(|v| {
            if v.owner == s.owner
                && v.workspace == s.workspace
                && (count > 16 || owner_bytes > OWNER || bytes > GLOBAL)
            {
                owner_bytes -= v.charge;
                bytes -= v.charge;
                count -= 1;
                false
            } else {
                true
            }
        });
        self.0.push_back(s);
        Ok(())
    }
}

/// Share one instance across readers. Only admission and lookup hold the lock.
pub struct Inspector {
    pool: pool::Pool,
    core: Arc<Core>,
}

struct Core {
    cache: Mutex<Cache>,
    key: LessSafeKey,
    counter: AtomicU64,
}

impl Inspector {
    pub fn new() -> anyhow::Result<Self> {
        let mut bytes = [0; 32];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| anyhow::anyhow!("Random source unavailable"))?;
        let key = aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &bytes)
            .map_err(|_| anyhow::anyhow!("Cursor key unavailable"))?;
        Ok(Self {
            pool: pool::Pool::new()?,
            core: Arc::new(Core {
                cache: Mutex::default(),
                key: LessSafeKey::new(key),
                counter: AtomicU64::new(0),
            }),
        })
    }

    fn start(
        &self,
        access: &Access<'_>,
        line: &[u8],
    ) -> Result<tokio::sync::oneshot::Receiver<Result<Value>>> {
        if line.len() > INPUT {
            return Err(Limit);
        }
        let permit = self.pool.reserve(access.owner_id)?;
        let grants = pool::Grants::copy(access)?;
        let core = self.core.clone();
        let line = line.to_owned();
        self.pool
            .dispatch(permit, move || core.run(&grants.access(), &line))
    }

    /// Blocking entry point for synchronous callers outside Tokio.
    pub fn request(&self, access: &Access<'_>, line: &[u8]) -> Value {
        self.start(access, line)
            .and_then(|rx| rx.blocking_recv().unwrap_or(Err(Unavailable)))
            .unwrap_or_else(Error::response)
    }

    pub async fn request_async(&self, access: &Access<'_>, line: &[u8]) -> Value {
        match self.start(access, line) {
            Ok(rx) => rx
                .await
                .unwrap_or(Err(Unavailable))
                .unwrap_or_else(Error::response),
            Err(e) => e.response(),
        }
    }
}

impl Core {
    fn run(&self, access: &Access<'_>, line: &[u8]) -> Result<Value> {
        let MapObject(request): MapObject<Request> =
            serde_json::from_slice(line).map_err(|_| Invalid)?;
        let id = match &request {
            Request::Manifest { request_id, .. }
            | Request::Bundle { request_id, .. }
            | Request::Page { request_id, .. } => request_id,
        };
        validate_id(id).map_err(|_| Invalid)?;
        match request {
            Request::Manifest {
                request_id,
                repo,
                revision,
                paths,
            } => self.manifest(access, request_id, repo, revision, paths),
            Request::Bundle {
                request_id,
                snapshot,
                tree,
                ranges,
            } => {
                let (s, store) = self.get(access, &snapshot)?;
                if ranges.is_empty() {
                    return Err(Invalid);
                }
                if ranges.len() > 16 {
                    return Err(Limit);
                }
                if !valid_oid(&tree) || tree.len() != s.tree.len() {
                    return Err(Invalid);
                }
                let mut plan = Vec::new();
                let mut changed = Vec::new();
                for MapObject(r) in ranges {
                    if !valid_path(&r.path)
                        || !valid_oid(&r.oid)
                        || r.oid.len() != tree.len()
                        || r.length == 0
                    {
                        return Err(Invalid);
                    }
                    if r.length > 65536 {
                        return Err(Limit);
                    }
                    let i = s
                        .files
                        .binary_search_by(|f| f.path.cmp(&r.path))
                        .map_err(|_| Invalid)?;
                    let file = &s.files[i];
                    if tree != s.tree || r.oid != file.oid {
                        if !changed.contains(&r.path) {
                            changed.push(r.path);
                        }
                        continue;
                    }
                    if r.offset > file.size as u64 {
                        return Err(Invalid);
                    }
                    let end = r
                        .offset
                        .checked_add(r.length)
                        .ok_or(Invalid)?
                        .min(file.size as u64);
                    plan.push(Span(i, r.offset as usize, end as usize));
                }
                if !changed.is_empty() {
                    return Err(Changed(changed));
                }
                let (page, rest) = split_page(&plan);
                let next = self.continuation(&s, &request_id, rest)?;
                Self::render(&s, store, &request_id, page, next)
            }
            Request::Page { request_id, cursor } => {
                let mut data = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| Unavailable)?;
                let (nonce, body) = data.split_at_mut_checked(12).ok_or(Unavailable)?;
                let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| Unavailable)?;
                let body = self
                    .key
                    .open_in_place(nonce, Aad::from(request_id.as_bytes()), body)
                    .map_err(|_| Unavailable)?;
                let page: Continuation = serde_json::from_slice(body).map_err(|_| Unavailable)?;
                let (s, store) = self.get(access, &page.handle)?;
                if s.digest != page.digest {
                    return Err(Unavailable);
                }
                Self::render(&s, store, &request_id, &page.plan, page.next)
            }
        }
    }

    fn manifest(
        &self,
        access: &Access<'_>,
        id: String,
        repo: String,
        revision: String,
        paths: Vec<String>,
    ) -> Result<Value> {
        let s = Self::snapshot(access, repo, revision, paths)?;
        let response = json!({"status":"done","request_id":id,"snapshot":s.handle,"tree":s.tree,"commit":s.commit,
            "ttl_seconds":TTL.as_secs(),"files":s.files});
        self.cache.lock().map_err(|_| Unavailable)?.insert(s)?;
        Ok(response)
    }

    fn validate_manifest(repo: &str, revision: &str, paths: &mut [String]) -> Result<()> {
        if paths.len() > 64 {
            return Err(Limit);
        }
        paths.sort_unstable();
        if paths.is_empty()
            || paths.windows(2).any(|p| p[0] == p[1])
            || paths.iter().any(|p| !valid_path(p))
            || repo.is_empty()
            || repo.len() > 256
        {
            return Err(Invalid);
        }
        if revision != "HEAD" && !valid_oid(revision) {
            return Err(Invalid);
        }
        Ok(())
    }

    fn snapshot(
        access: &Access<'_>,
        repo: String,
        revision: String,
        mut paths: Vec<String>,
    ) -> Result<Arc<Snapshot>> {
        Self::validate_manifest(&repo, &revision, &mut paths)?;
        let mut store = access.open(&repo)?;
        let (commit, tree) = store.resolve(&revision)?;
        let mut total = 0;
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let oid = store.lookup(&tree, &path)?;
            let bytes = store.blob(&oid, MAX_EXPANSION - total)?;
            let size = bytes.len();
            total += size;
            files.push(Entry {
                path,
                oid,
                sha256: sha256(&bytes),
                size,
            });
        }
        let normalized = serde_json::to_vec(&(&commit, &tree, &files)).map_err(|_| Unavailable)?;
        let mut token = [0; 32];
        SystemRandom::new()
            .fill(&mut token)
            .map_err(|_| Unavailable)?;
        // Count retained allocations, including spare string capacity.
        // Reserve 4 KiB for fixed fields, identity strings and allocator overhead.
        let charge = 4096
            + files.capacity() * size_of::<Entry>()
            + files
                .iter()
                .map(|f| f.path.capacity() + f.oid.capacity() + f.sha256.capacity())
                .sum::<usize>();
        let s = Arc::new(Snapshot {
            handle: URL_SAFE_NO_PAD.encode(token),
            owner: access.owner_id.into(),
            workspace: access.workspace_id.into(),
            generation: access.grant_generation,
            repo,
            directory: store.identity(),
            commit,
            tree,
            files,
            digest: sha256(&normalized),
            created: Instant::now(),
            charge,
        });
        Ok(s)
    }

    fn get(&self, access: &Access<'_>, handle: &str) -> Result<(Arc<Snapshot>, Store)> {
        let s = self
            .cache
            .lock()
            .map_err(|_| Unavailable)?
            .0
            .iter()
            .find(|s| {
                s.handle == handle
                    && s.owner == access.owner_id
                    && s.workspace == access.workspace_id
                    && s.generation == access.grant_generation
            })
            .cloned()
            .ok_or(Unavailable)?;
        let store = access.open(&s.repo)?;
        if store.identity() != s.directory {
            return Err(Unavailable);
        }
        if s.created.elapsed() >= TTL {
            return Err(Expired);
        }
        Ok((s, store))
    }

    // Seal from the last page backwards. At most five small continuations
    // nest inside the first, so replay never allocates a new handle or needs
    // mutable pagination state. The counter is unique per process-random key.
    fn continuation(&self, s: &Snapshot, id: &str, plan: &[Span]) -> Result<Option<String>> {
        if plan.is_empty() {
            return Ok(None);
        }
        let (page, rest) = split_page(plan);
        let next = self.continuation(s, id, rest)?;
        let mut body = serde_json::to_vec(&Continuation {
            handle: s.handle.clone(),
            digest: s.digest.clone(),
            plan: page.to_vec(),
            next,
        })
        .map_err(|_| Unavailable)?;
        let mut n = self.counter.load(Ordering::Relaxed);
        loop {
            let next_n = n.checked_add(1).ok_or(Limit)?;
            match self.counter.compare_exchange_weak(
                n,
                next_n,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(cur) => n = cur,
            }
        }
        let mut bytes = [0; 12];
        bytes[4..].copy_from_slice(&n.to_be_bytes());
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(bytes),
                Aad::from(id.as_bytes()),
                &mut body,
            )
            .map_err(|_| Unavailable)?;
        Ok(Some(
            URL_SAFE_NO_PAD.encode([bytes.as_slice(), &body].concat()),
        ))
    }

    fn render(
        s: &Snapshot,
        mut store: Store,
        id: &str,
        plan: &[Span],
        next: Option<String>,
    ) -> Result<Value> {
        if store.commit(&s.commit)?.0 != s.tree {
            return Err(Unavailable);
        }
        // Gather all slices for one blob before loading the next. Preserve
        // caller order, including interleaved and repeated ranges.
        let mut items = vec![Value::Null; plan.len()];
        for (i, file) in s.files.iter().enumerate() {
            if !plan.iter().any(|span| span.0 == i) {
                continue;
            }
            if store.lookup(&s.tree, &file.path)? != file.oid {
                return Err(Unavailable);
            }
            let bytes = store.blob(&file.oid, file.size)?;
            if bytes.len() != file.size || sha256(&bytes) != file.sha256 {
                return Err(Unavailable);
            }
            for (slot, &Span(index, start, end)) in items.iter_mut().zip(plan) {
                if index == i {
                    *slot = json!({"path":file.path,"oid":file.oid,"offset":start,"end_offset":end,"size":file.size,
                        "base64":STANDARD.encode(&bytes[start..end]),"eof":end==file.size});
                }
            }
        }
        // 192 KiB becomes 256 KiB in base64. Even 16 maximally escaped
        // 256-byte paths, metadata and the compact cursor fit below 512 KiB.
        let response =
            json!({"status":"done","request_id":id,"tree":s.tree,"items":items,"next_cursor":next});
        if serde_json::to_vec(&response)
            .map_err(|_| Unavailable)?
            .len()
            > 512 << 10
        {
            return Err(Limit);
        }
        Ok(response)
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Span(usize, usize, usize);

#[derive(Serialize, Deserialize)]
struct Continuation {
    handle: String,
    digest: String,
    plan: Vec<Span>,
    next: Option<String>,
}

fn split_page(plan: &[Span]) -> (&[Span], &[Span]) {
    let mut raw = 0;
    for (i, &Span(_, start, end)) in plan.iter().enumerate() {
        raw += end - start;
        if raw > 192 << 10 {
            return plan.split_at(i);
        }
    }
    (plan, &[])
}

pub(crate) fn parse_mappings(mappings: &[String]) -> anyhow::Result<BTreeMap<String, PathBuf>> {
    let mut repos = BTreeMap::new();
    for mapping in mappings {
        let (name, root) = mapping
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("Expected NAME=/absolute/path"))?;
        let root = PathBuf::from(root);
        anyhow::ensure!(
            !name.is_empty() && root.is_absolute() && repos.insert(name.to_owned(), root).is_none(),
            "Invalid repository mapping"
        );
    }
    Ok(repos)
}

pub fn serve(
    owner: &str,
    workspace: &str,
    mappings: &[String],
    common: &[String],
) -> anyhow::Result<()> {
    let repos = parse_mappings(mappings)?;
    let common_dirs = parse_mappings(common)?;
    anyhow::ensure!(
        common_dirs.keys().all(|k| repos.contains_key(k)),
        "Unknown common directory alias"
    );
    let access = Access {
        common_dirs: &common_dirs,
        owner_id: owner,
        workspace_id: workspace,
        grant_generation: 0,
        repos: &repos,
    };
    let inspector = Inspector::new()?;
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        if input
            .by_ref()
            .take(INPUT as u64 + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        } else if line.len() > INPUT {
            input.skip_until(b'\n')?;
        }
        writeln!(output, "{}", inspector.request(&access, &line))?;
        output.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

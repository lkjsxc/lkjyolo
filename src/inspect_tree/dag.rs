//! Typed inspection graphs. A single lease covers one sequential topological
//! traversal. Only the creating transaction can dispatch work.
mod receipts;
mod service;
use super::*;
use receipts::Journal;
pub use service::InspectionConfig;
pub(crate) use service::{Action, Service};
use std::{collections::BTreeSet, path::Path};
use tokio::sync::oneshot;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Graph {
    submission_id: String,
    #[serde(deserialize_with = "object_nodes")]
    nodes: Vec<Node>,
}

fn object_nodes<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<Node>, D::Error> {
    Ok(Vec::<MapObject<Node>>::deserialize(d)?
        .into_iter()
        .map(|n| n.0)
        .collect())
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Node {
    Manifest {
        id: String,
        depends_on: Vec<String>,
        repo: String,
        revision: String,
        paths: Vec<String>,
    },
    Bundle {
        id: String,
        depends_on: Vec<String>,
        manifest: String,
        ranges: Vec<MapObject<Slice>>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Slice {
    path: String,
    offset: u64,
    length: u64,
}

impl Node {
    fn id(&self) -> &str {
        match self {
            Self::Manifest { id, .. } | Self::Bundle { id, .. } => id,
        }
    }
    fn parents(&self) -> &[String] {
        match self {
            Self::Manifest { depends_on, .. } | Self::Bundle { depends_on, .. } => depends_on,
        }
    }
    fn read(
        &self,
        access: &Access<'_>,
        snapshots: &mut BTreeMap<String, Arc<Snapshot>>,
    ) -> Result<Value> {
        match self {
            Self::Manifest {
                id,
                repo,
                revision,
                paths,
                ..
            } => {
                let s = Core::snapshot(access, repo.clone(), revision.clone(), paths.clone())?;
                let result =
                    json!({"status":"done","commit":s.commit,"tree":s.tree,"files":s.files});
                snapshots.insert(id.clone(), s);
                Ok(result)
            }
            Self::Bundle {
                id,
                manifest,
                ranges,
                ..
            } => {
                let s = snapshots.get(manifest).ok_or(Unavailable)?;
                let store = access.open(&s.repo)?;
                if store.identity() != s.directory {
                    return Err(Unavailable);
                }
                let mut plan = Vec::new();
                for MapObject(r) in ranges {
                    let i = s
                        .files
                        .binary_search_by(|f| f.path.cmp(&r.path))
                        .map_err(|_| Invalid)?;
                    let size = s.files[i].size as u64;
                    if r.offset > size {
                        return Err(Invalid);
                    }
                    plan.push(Span(
                        i,
                        r.offset as usize,
                        (r.offset + r.length).min(size) as usize,
                    ));
                }
                Core::render(s, store, id, &plan, None)
            }
        }
    }
}

impl Graph {
    fn validate(&mut self) -> Result<Vec<usize>> {
        if self.nodes.is_empty() {
            return Err(Invalid);
        }
        if self.nodes.len() > 6 {
            return Err(Limit);
        }
        let mut ids = BTreeSet::new();
        for node in &mut self.nodes {
            validate_id(node.id()).map_err(|_| Invalid)?;
            if !ids.insert(node.id().to_owned())
                || node.parents().iter().collect::<BTreeSet<_>>().len() != node.parents().len()
            {
                return Err(Invalid);
            }
            if let Node::Manifest {
                repo,
                revision,
                paths,
                ..
            } = node
            {
                validate_id(repo).map_err(|_| Invalid)?;
                Core::validate_manifest(repo, revision, paths)?;
            }
        }
        for node in &self.nodes {
            if let Node::Bundle {
                manifest,
                ranges,
                depends_on,
                ..
            } = node
            {
                if !depends_on.contains(manifest) || ranges.is_empty() {
                    return Err(Invalid);
                }
                if ranges.len() > 16 {
                    return Err(Limit);
                }
                let Some(Node::Manifest { paths, .. }) =
                    self.nodes.iter().find(|n| n.id() == manifest)
                else {
                    return Err(Invalid);
                };
                let mut raw = 0;
                for MapObject(r) in ranges {
                    if r.length == 0 || !paths.contains(&r.path) {
                        return Err(Invalid);
                    }
                    if r.length > 65536 || r.offset > MAX_BLOB as u64 {
                        return Err(Limit);
                    }
                    raw += r.length;
                }
                if raw > 192 << 10 {
                    return Err(Limit);
                }
            }
        }
        // Missing parents and cycles both leave nodes with no ready order.
        let mut order = Vec::new();
        let mut ready = BTreeSet::new();
        while order.len() < self.nodes.len() {
            let (i, node) = self
                .nodes
                .iter()
                .enumerate()
                .find(|(_, n)| {
                    !ready.contains(n.id())
                        && n.parents().iter().all(|p| ready.contains(p.as_str()))
                })
                .ok_or(Invalid)?;
            order.push(i);
            ready.insert(node.id());
        }
        Ok(order)
    }

    fn aliases(&self) -> BTreeSet<&str> {
        self.nodes
            .iter()
            .filter_map(|n| match n {
                Node::Manifest { repo, .. } => Some(repo.as_str()),
                _ => None,
            })
            .collect()
    }

    fn run(&self, access: &Access<'_>, order: Vec<usize>, db: Journal) -> Result<Value> {
        let mut snapshots = BTreeMap::new();
        let mut done = BTreeSet::new();
        for i in order {
            let node = &self.nodes[i];
            let skip = node.parents().iter().any(|p| !done.contains(p.as_str()));
            if !db.claim(node.id(), skip)? {
                break;
            }
            if skip {
                continue;
            }
            let result = node.read(access, &mut snapshots);
            if result.is_ok() {
                done.insert(node.id());
            }
            if !db.complete(node.id(), result)? {
                break;
            }
        }
        db.page(&self.submission_id, None)
    }
}

// Only configuration is consulted here. Status, cancellation and receipt
// retrieval must remain usable while the repository filesystem is blocked.
fn binding(access: &Access<'_>, aliases: &BTreeSet<&str>) -> Result<String> {
    let mut roots = Vec::new();
    for &name in aliases {
        let root = access.repos.get(name).ok_or(Unavailable)?;
        let common = access.common_dirs.get(name);
        for p in std::iter::once(root).chain(common) {
            if !p.is_absolute()
                || p.components().any(|c| c == std::path::Component::ParentDir)
                || p.components().collect::<PathBuf>().as_os_str() != p.as_os_str()
            {
                return Err(Unavailable);
            }
        }
        roots.push((name, root, common));
    }
    Ok(sha256(
        &serde_json::to_vec(&(access.workspace_id, access.grant_generation, roots))
            .map_err(|_| Unavailable)?,
    ))
}

/// Wait outside Tokio with `wait`, or await `receive`. Dropping this handle
/// detaches the submitter. The lease stays with the worker until it returns.
pub struct Submission(oneshot::Receiver<Result<Value>>);
impl Submission {
    pub fn wait(self) -> Value {
        self.0
            .blocking_recv()
            .unwrap_or(Err(Unavailable))
            .unwrap_or_else(Error::response)
    }
    pub async fn receive(self) -> Value {
        self.0
            .await
            .unwrap_or(Err(Unavailable))
            .unwrap_or_else(Error::response)
    }
}

impl Inspector {
    /// Synchronous, short SQLite admission. Replays and refusals return an
    /// immediate receipt without reserving an inspector thread.
    pub fn submit(&self, state: &Path, access: &Access<'_>, input: &[u8]) -> Submission {
        let graph = if input.len() > INPUT {
            Err(Limit)
        } else {
            serde_json::from_slice::<MapObject<Graph>>(input)
                .map(|g| g.0)
                .map_err(|_| Invalid)
        };
        match graph.and_then(|g| self.admit(state, access, g, ())) {
            Ok((_, Some(handle))) => handle,
            immediate => {
                let (tx, rx) = oneshot::channel();
                let _ = tx.send(immediate.map(|(page, _)| page));
                Submission(rx)
            }
        }
    }

    fn admit(
        &self,
        state: &Path,
        access: &Access<'_>,
        mut graph: Graph,
        capacity: impl Send + 'static,
    ) -> Result<(Value, Option<Submission>)> {
        let grants = pool::Grants::copy(access)?;
        let digest = sha256(&serde_json::to_vec(&graph).map_err(|_| Invalid)?);
        let mut db = Journal::open(state, access, &graph.submission_id, true)?;
        if db.existing(access, Some(&digest))? {
            let page = db.page(&graph.submission_id, None)?;
            db.commit()?;
            return Ok((page, None));
        }
        let order = graph.validate()?;
        let permit = self.pool.reserve(access.owner_id)?;
        let lease = db.insert(state, access, &graph, &digest)?;
        let page = db.page(&graph.submission_id, None)?;
        let rx = self.pool.dispatch(permit, move || {
            // Hold the gateway slot across all sequential nodes, including
            // after cancellation or an HTTP disconnect.
            let _capacity = capacity;
            let _lease = lease;
            graph.run(&grants.access(), order, db)
        })?;
        Ok((page, Some(Submission(rx))))
    }
}

pub fn status(state: &Path, access: &Access<'_>, id: &str, cursor: Option<&str>) -> Value {
    control(state, access, id, cursor, false).unwrap_or_else(Error::response)
}

pub fn cancel(state: &Path, access: &Access<'_>, id: &str) -> Value {
    control(state, access, id, None, true).unwrap_or_else(Error::response)
}

fn control(
    state: &Path,
    access: &Access<'_>,
    id: &str,
    cursor: Option<&str>,
    cancel: bool,
) -> Result<Value> {
    let mut db = Journal::open(state, access, id, cancel)?;
    if !db.existing(access, None)? {
        return Err(Unavailable);
    }
    if cancel {
        db.cancel()?;
    } else if db.orphan(state)? {
        db.commit()?;
        db = Journal::open(state, access, id, true)?;
        if !db.existing(access, None)? {
            return Err(Unavailable);
        }
    }
    let page = db.page(id, cursor)?;
    db.commit()?;
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_worker_preserves_committed_nodes_and_never_requeues() {
        let tmp = crate::inspect_tree::tests::grant_tempdir();
        let state = tmp.path().join("state");
        let repos = BTreeMap::from([("demo".into(), tmp.path().to_owned())]);
        let auth = Access {
            owner_id: "owner",
            workspace_id: "ws",
            grant_generation: 0,
            repos: &repos,
            common_dirs: &BTreeMap::new(),
        };
        let nodes:Vec<_>=(0..3).map(|i|json!({"op":"manifest","id":i.to_string(),"depends_on":[],"repo":"demo","revision":"HEAD","paths":["file"]})).collect();
        let mut graph: Graph =
            serde_json::from_value(json!({"submission_id":"g","nodes":nodes})).unwrap();
        let input = serde_json::to_vec(&graph).unwrap();
        graph.validate().unwrap();
        {
            let mut db = Journal::open(&state, &auth, "g", true).unwrap();
            let _lease = db.insert(&state, &auth, &graph, &sha256(&input)).unwrap();
            assert!(db.claim("0", false).unwrap());
            assert!(db.complete("0", Ok(json!({"status":"done"}))).unwrap());
            assert!(db.claim("1", false).unwrap());
            assert_eq!(status(&state, &auth, "g", None)["status"], "running");
            // Simulate process loss. Both the DB connection and lock vanish.
        }
        let replay = Inspector::new()
            .unwrap()
            .submit(&state, &auth, &input)
            .wait();
        assert_eq!(replay["status"], "unknown");
        assert_eq!(replay["nodes"][0]["status"], "done");
        assert_eq!(replay["nodes"][1]["status"], "unknown");
        assert_eq!(replay["nodes"][2]["status"], "skipped");
        assert_eq!(cancel(&state, &auth, "g"), replay);
    }
}

//! Gateway-only authority. Reconciliation completes before the listener opens.
use super::*;
use anyhow::{Context, ensure};
use std::fs::File;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectionConfig {
    state: PathBuf,
    owners: BTreeMap<String, Grant>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    workspace_id: String,
    grant_generation: u64,
    repos: BTreeMap<String, PathBuf>,
    #[serde(default)]
    common_dirs: BTreeMap<String, PathBuf>,
}

impl Grant {
    fn access<'a>(&'a self, owner: &'a str) -> Access<'a> {
        Access {
            owner_id: owner,
            workspace_id: &self.workspace_id,
            grant_generation: self.grant_generation,
            repos: &self.repos,
            common_dirs: &self.common_dirs,
        }
    }
}

// Strict clients require every advertised property. Distinguish omission from
// null so only complete four-field requests can use null placeholders.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    op: String,
    submission_id: String,
    #[serde(default)]
    nodes: Field<Vec<MapObject<Node>>>,
    #[serde(default)]
    cursor: Field<String>,
}

#[derive(Default, Deserialize)]
#[serde(from = "Option<T>")]
enum Field<T> {
    #[default]
    Absent,
    Null,
    Set(T),
}

impl<T> From<Option<T>> for Field<T> {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Self::Set)
    }
}

enum Operation {
    Submit(Graph),
    Status {
        submission_id: String,
        cursor: Option<String>,
    },
    Cancel {
        submission_id: String,
    },
}

#[derive(Deserialize)]
#[serde(try_from = "MapObject<Arguments>")]
pub(crate) struct Action(Operation);

impl TryFrom<MapObject<Arguments>> for Action {
    type Error = &'static str;

    fn try_from(MapObject(args): MapObject<Arguments>) -> std::result::Result<Self, Self::Error> {
        use Field::{Absent, Null, Set};
        let submission_id = args.submission_id;
        Ok(Self(match (args.op.as_str(), args.nodes, args.cursor) {
            ("submit", Set(nodes), Absent | Null) => Operation::Submit(Graph {
                submission_id,
                nodes: nodes.into_iter().map(|n| n.0).collect(),
            }),
            ("status", Absent, Absent) | ("status", Null, Null) => Operation::Status {
                submission_id,
                cursor: None,
            },
            ("status", Absent | Null, Set(cursor)) => Operation::Status {
                submission_id,
                cursor: Some(cursor),
            },
            ("cancel", Absent, Absent) | ("cancel", Null, Null) => {
                Operation::Cancel { submission_id }
            }
            _ => return Err("Invalid fields for inspection operation"),
        }))
    }
}

impl Action {
    pub(crate) fn validate(args: &Value) -> anyhow::Result<()> {
        let Action(op) =
            serde_json::from_value(args.clone()).context("Invalid inspect_dag arguments")?;
        let id = match op {
            Operation::Submit(mut g) => {
                g.validate()
                    .map_err(|_| anyhow::anyhow!("Invalid inspection graph"))?;
                g.submission_id
            }
            Operation::Status {
                submission_id,
                cursor,
            } => {
                ensure!(
                    cursor.is_none_or(|s| s.len() == 36),
                    "Invalid result cursor"
                );
                submission_id
            }
            Operation::Cancel { submission_id } => submission_id,
        };
        validate_id(&id)
    }

    pub(crate) fn control(&self) -> bool {
        !matches!(self.0, Operation::Submit(_))
    }
}

struct GatewayLock(File);

impl Drop for GatewayLock {
    fn drop(&mut self) {
        // A concurrent fork can keep a duplicate open until exec. Release
        // the flock when the last gateway or worker reference goes away.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

pub(crate) struct Service {
    config: InspectionConfig,
    inspector: Inspector,
    // Detached workers retain this lock, so an old process cannot write
    // after a replacement has reconciled its grants.
    lifetime: Arc<GatewayLock>,
}

impl Service {
    pub(crate) fn new(config: InspectionConfig, local: bool) -> anyhow::Result<Self> {
        ensure!(
            config.state.is_absolute(),
            "Inspection state must be absolute"
        );
        for (owner, g) in &config.owners {
            ensure!(
                !owner.is_empty()
                    && owner.len() <= 256
                    && !g.workspace_id.is_empty()
                    && g.workspace_id.len() <= 256
                    && g.grant_generation > 0
                    && g.common_dirs.keys().all(|k| g.repos.contains_key(k))
                    && g.repos.keys().all(|k| validate_id(k).is_ok()),
                "Invalid inspection grant"
            );
            if local {
                ensure!(owner == "local", "Local inspection owner must be local");
            } else {
                uuid::Uuid::parse_str(&g.workspace_id).context("Expected Coder workspace UUID")?;
            }
            let aliases = g.repos.keys().map(String::as_str).collect();
            binding(&g.access(owner), &aliases)
                .map_err(|_| anyhow::anyhow!("Invalid inspection paths"))?;
            for path in g.repos.values().chain(g.common_dirs.values()) {
                ensure!(
                    path.is_dir() && path.canonicalize()?.as_os_str() == path.as_os_str(),
                    "Inspection grants require canonical directory paths"
                );
            }
        }
        crate::util::private_dir(&config.state)?;
        let lifetime = Arc::new(GatewayLock(
            crate::util::try_lock(&config.state.join("gateway.lock"))?
                .context("Inspection state already in use")?,
        ));
        receipts::reconcile(&config.state, |owner, workspace, aliases, scope| {
            let Some(g) = config.owners.get(owner) else {
                return false;
            };
            let Ok(names) = serde_json::from_str(aliases) else {
                return false;
            };
            g.workspace_id == workspace
                && binding(&g.access(owner), &names).is_ok_and(|s| s == scope)
        })
        .map_err(|e| {
            anyhow::anyhow!("Cannot reconcile inspection receipts (expected schema 1): {e:?}")
        })?;
        Ok(Self {
            config,
            inspector: Inspector::new()?,
            lifetime,
        })
    }

    pub(crate) fn workspace(&self, owner: &str) -> Option<&str> {
        self.config
            .owners
            .get(owner)
            .map(|g| g.workspace_id.as_str())
    }

    pub(crate) fn call(&self, owner: &str, action: Action, capacity: impl Send + 'static) -> Value {
        let Some(g) = self.config.owners.get(owner) else {
            return Unavailable.response();
        };
        let auth = g.access(owner);
        let state = &self.config.state;
        match action.0 {
            Operation::Submit(graph) => self
                .inspector
                // Tuple fields drop in order. Release the worker's lock
                // reference before the gateway reports its permit as free.
                .admit(state, &auth, graph, (self.lifetime.clone(), capacity))
                .map(|(page, _)| page)
                .unwrap_or_else(Error::response),
            Operation::Status {
                submission_id,
                cursor,
            } => status(state, &auth, &submission_id, cursor.as_deref()),
            Operation::Cancel { submission_id } => cancel(state, &auth, &submission_id),
        }
    }
}

#[test]
fn gateway_lock_tracks_workers_even_with_an_inherited_descriptor() {
    let dir = crate::inspect_tree::tests::grant_tempdir();
    let open = || {
        Service::new(
            InspectionConfig {
                state: dir.path().join("inspection"),
                owners: BTreeMap::new(),
            },
            true,
        )
    };
    let service = open().unwrap();
    // Like a parallel Git process between fork and exec, keep another
    // descriptor for the same open file description.
    let inherited = service.lifetime.0.try_clone().unwrap();
    let worker = service.lifetime.clone();
    drop(service);
    assert!(open().is_err());
    drop(worker);
    let replacement = open().unwrap();
    drop(inherited);
    assert!(open().is_err());
    drop(replacement);
}

//! One private WAL database per state directory. BEGIN IMMEDIATE covers
//! deduplication and lease allocation, never a repository read.
use super::*;
use crate::util::{lock, private_dir, try_lock};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    fs::{self, File},
    os::unix::fs::PermissionsExt,
};

impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Unavailable
    }
}

pub(super) struct Journal {
    db: Connection,
    key: i64,
    existing: Option<Stored>,
}

struct Stored {
    digest: String,
    aliases: String,
    scope: String,
}

fn slot_file(state: &Path, slot: usize) -> Result<Option<File>> {
    try_lock(&state.join(format!("dag-{slot}.lock"))).map_err(|_| Unavailable)
}

impl Journal {
    pub fn open(state: &Path, access: &Access<'_>, id: &str) -> Result<Self> {
        validate_id(id).map_err(|_| Invalid)?;
        if [access.owner_id, access.workspace_id]
            .iter()
            .any(|s| s.is_empty() || s.len() > 256)
        {
            return Err(Unavailable);
        }
        private_dir(state).map_err(|_| Unavailable)?;
        let _guard = lock(&state.join("dag-init.lock")).map_err(|_| Unavailable)?;
        let path = state.join("dag.sqlite3");
        let db = Connection::open(&path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| Unavailable)?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS graphs(
                id INTEGER PRIMARY KEY, owner TEXT NOT NULL, submission TEXT NOT NULL,
                digest TEXT NOT NULL, aliases TEXT NOT NULL, scope TEXT NOT NULL,
                slot INTEGER, UNIQUE(owner, submission));
            CREATE UNIQUE INDEX IF NOT EXISTS active_graphs ON graphs(slot) WHERE slot IS NOT NULL;
            CREATE TABLE IF NOT EXISTS nodes(
                graph INTEGER NOT NULL, name TEXT NOT NULL, position INTEGER NOT NULL,
                status TEXT NOT NULL, cursor TEXT, result TEXT, PRIMARY KEY(graph,name));
            BEGIN IMMEDIATE;",
        )?;
        // File locks die with the process, even if it died between committing
        // the graph and starting its worker. Never restart an orphan.
        let active = db
            .prepare("SELECT id,slot FROM graphs WHERE slot IS NOT NULL")?
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, usize>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (graph, slot) in active {
            if let Some(_free) = slot_file(state, slot)? {
                db.execute("UPDATE nodes SET status=CASE status WHEN 'running' THEN 'unknown' ELSE 'skipped' END
                    WHERE graph=? AND status IN ('running','pending')",[graph])?;
                db.execute("UPDATE graphs SET slot=NULL WHERE id=?", [graph])?;
            }
        }
        let (key, existing) = db
            .query_row(
                "SELECT id,digest,aliases,scope FROM graphs WHERE owner=? AND submission=?",
                [access.owner_id, id],
                |r| {
                    Ok((
                        r.get(0)?,
                        Some(Stored {
                            digest: r.get(1)?,
                            aliases: r.get(2)?,
                            scope: r.get(3)?,
                        }),
                    ))
                },
            )
            .optional()?
            .unwrap_or_default();
        Ok(Self { key, existing, db })
    }

    pub fn existing(&self, access: &Access<'_>, digest: Option<&str>) -> Result<bool> {
        let Some(stored) = &self.existing else {
            return Ok(false);
        };
        let aliases: BTreeSet<&str> =
            serde_json::from_str(&stored.aliases).map_err(|_| Unavailable)?;
        if stored.scope != binding(access, &aliases)? {
            return Err(Unavailable);
        }
        if digest.is_some_and(|d| d != stored.digest) {
            return Err(Conflict);
        }
        Ok(true)
    }

    pub fn commit(&self) -> Result<()> {
        self.db.execute_batch("COMMIT")?;
        Ok(())
    }

    pub fn insert(
        &mut self,
        state: &Path,
        access: &Access<'_>,
        graph: &Graph,
        digest: &str,
    ) -> Result<File> {
        let aliases = graph.aliases();
        let scope = binding(access, &aliases)?;
        let aliases = serde_json::to_string(&aliases).map_err(|_| Unavailable)?;
        // Always scan the at-most-six active rows, even for an owner with
        // a long receipt history and no current SQLite statistics.
        let count: usize = self.db.query_row(
            "SELECT count(*) FROM graphs INDEXED BY active_graphs WHERE slot IS NOT NULL AND owner=?",
            [access.owner_id],
            |r| r.get(0),
        )?;
        if count >= 2 {
            return Err(Limit);
        }
        for slot in 0..pool::SLOTS {
            // A worker might finish just after the recovery scan. Its
            // recorded slot is unavailable until the next scan.
            if self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM graphs WHERE slot=?)",
                [slot],
                |r| r.get::<_, bool>(0),
            )? {
                continue;
            }
            let Some(lease) = slot_file(state, slot)? else {
                continue;
            };
            self.db.execute("INSERT INTO graphs(owner,submission,digest,aliases,scope,slot) VALUES(?,?,?,?,?,?)",
                params![access.owner_id,graph.submission_id,digest,aliases,scope,slot])?;
            self.key = self.db.last_insert_rowid();
            for (i, node) in graph.nodes.iter().enumerate() {
                self.db.execute(
                    "INSERT INTO nodes(graph,name,position,status) VALUES(?,?,?,'pending')",
                    params![self.key, node.id(), i],
                )?;
            }
            self.commit()?;
            return Ok(lease);
        }
        Err(Limit)
    }

    pub fn claim(&self, id: &str, skip: bool) -> Result<bool> {
        let status = if skip { "skipped" } else { "running" };
        Ok(self.db.execute(
            "UPDATE nodes SET status=? WHERE graph=? AND name=? AND status='pending'",
            params![status, self.key, id],
        )? == 1)
    }

    pub fn complete(&self, id: &str, result: Result<Value>) -> Result<bool> {
        let status = if result.is_ok() { "done" } else { "error" };
        let result = result.unwrap_or_else(Error::response).to_string();
        let cursor = uuid::Uuid::new_v4().to_string();
        Ok(self.db.execute("UPDATE nodes SET status=?,cursor=?,result=? WHERE graph=? AND name=? AND status='running'",
            params![status,cursor,result,self.key,id])?==1)
    }

    pub fn cancel(&self) -> Result<()> {
        // Don't free the slot. A cancelled read may still be in the kernel.
        self.db.execute(
            "UPDATE nodes SET status='cancelled' WHERE graph=? AND status IN ('pending','running')",
            [self.key],
        )?;
        Ok(())
    }

    pub fn page(&self, id: &str, cursor: Option<&str>) -> Result<Value> {
        if let Some(cursor) = cursor {
            if cursor.len() != 36 {
                return Err(Unavailable);
            }
            let (node, data): (String, String) = self.db.query_row(
                "SELECT name,result FROM nodes WHERE graph=? AND cursor=?",
                params![self.key, cursor],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let result: Value = serde_json::from_str(&data).map_err(|_| Unavailable)?;
            return Ok(json!({"status":"done","submission_id":id,"node_id":node,"result":result}));
        }
        let nodes = self
            .db
            .prepare("SELECT name,status,cursor FROM nodes WHERE graph=? ORDER BY position")?
            .query_map([self.key], |r| {
                Ok(
                    json!({"id":r.get::<_,String>(0)?,"status":r.get::<_,String>(1)?,
                "cursor":r.get::<_,Option<String>>(2)?}),
                )
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let status = [
            "running",
            "pending",
            "cancelled",
            "unknown",
            "error",
            "skipped",
        ]
        .into_iter()
        .find(|s| nodes.iter().any(|n| n["status"] == *s))
        .unwrap_or("done");
        let status = match status {
            "pending" => "running",
            "skipped" => "unknown",
            other => other,
        };
        Ok(json!({"submission_id":id,"status":status,"nodes":nodes}))
    }
}

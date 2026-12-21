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
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode::*;
        match error.sqlite_error_code() {
            Some(DatabaseBusy | DatabaseLocked | SystemIoFailure | CannotOpen) => Retry,
            _ => Unavailable,
        }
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
    expired: bool,
    slot: Option<usize>,
}

const NODE_BYTES: usize = 512 << 10;
const QUOTA: usize = 8 << 20;
const RETENTION: i64 = 7 * 86400;
const BATCH: usize = 32;

fn slot_file(state: &Path, slot: usize) -> Result<Option<File>> {
    try_lock(&state.join(format!("dag-{slot}.lock"))).map_err(|_| Retry)
}

fn connect(state: &Path) -> Result<Connection> {
    private_dir(state).map_err(|_| Retry)?;
    let path = state.join("dag.sqlite3");
    let db = Connection::open(&path)?;
    db.busy_timeout(Duration::from_millis(750))?;
    let version = || db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
    if version()? == 0 {
        // Serialize first creation only. Never infer workspace from the old
        // pilot's opaque binding, or silently open an unversioned layout.
        let _guard = lock(&state.join("dag-init.lock")).map_err(|_| Retry)?;
        if version()? == 0 {
            if db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
                r.get::<_, bool>(0)
            })? {
                return Err(Unavailable);
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| Retry)?;
            db.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
                BEGIN IMMEDIATE;
                CREATE TABLE graphs(
                    id INTEGER PRIMARY KEY, owner TEXT NOT NULL, workspace TEXT NOT NULL,
                    submission TEXT NOT NULL, digest TEXT NOT NULL, aliases TEXT NOT NULL,
                    scope TEXT NOT NULL, slot INTEGER, created_at INTEGER NOT NULL,
                    stored_bytes INTEGER NOT NULL DEFAULT 0, reserved_bytes INTEGER NOT NULL,
                    purged INTEGER NOT NULL DEFAULT 0, UNIQUE(owner,workspace,submission));
                CREATE UNIQUE INDEX active_graphs ON graphs(slot) WHERE slot IS NOT NULL;
                CREATE INDEX retention ON graphs(created_at) WHERE purged=0 AND slot IS NULL;
                CREATE INDEX live_graphs ON graphs(id) WHERE purged=0;
                CREATE INDEX usage ON graphs(owner,stored_bytes,reserved_bytes) WHERE purged=0;
                CREATE TABLE nodes(
                    graph INTEGER NOT NULL, name TEXT NOT NULL, position INTEGER NOT NULL,
                    status TEXT NOT NULL, cursor TEXT, result TEXT, PRIMARY KEY(graph,name));
                PRAGMA user_version=1;
                COMMIT;",
            )?;
        }
    }
    if version()? != 1
        || db.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))? != "wal"
    {
        return Err(Unavailable);
    }
    db.execute_batch("PRAGMA synchronous=FULL; PRAGMA secure_delete=ON;")?;
    Ok(db)
}

// Recheck the lock under the writer transaction. A caller's earlier read
// snapshot may have raced a worker exit and even reassignment of its slot.
fn recover(db: &Connection, state: &Path) -> Result<()> {
    let active = db
        .prepare("SELECT id,slot FROM graphs WHERE slot IS NOT NULL")?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, usize>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (graph, slot) in active {
        if let Some(_free) = slot_file(state, slot)? {
            db.execute("UPDATE nodes SET status=CASE status WHEN 'running' THEN 'unknown' ELSE 'skipped' END
                WHERE graph=? AND status IN ('running','pending')",[graph])?;
            db.execute(
                "UPDATE graphs SET slot=NULL,reserved_bytes=0 WHERE id=?",
                [graph],
            )?;
        }
    }
    Ok(())
}

fn purge(db: &Connection, key: i64) -> Result<()> {
    db.execute("DELETE FROM nodes WHERE graph=?", [key])?;
    db.execute(
        "UPDATE graphs SET purged=1,stored_bytes=0,reserved_bytes=0 WHERE id=?",
        [key],
    )?;
    Ok(())
}

fn prune(db: &Connection) -> Result<()> {
    let expired = db
        .prepare(
            "SELECT id FROM graphs WHERE purged=0 AND slot IS NULL
        AND created_at<=unixepoch()-? ORDER BY created_at LIMIT ?",
        )?
        .query_map(params![RETENTION, BATCH], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in expired {
        purge(db, id)?;
    }
    Ok(())
}

// Called under the gateway lifetime lock before accepting requests. Walk
// only live receipts in bounded transactions, including removed owners.
pub(super) fn reconcile(
    state: &Path,
    access: impl Fn(&str, &str, &str, &str) -> bool,
) -> Result<()> {
    let mut db = connect(state)?;
    let mut last = 0;
    loop {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        recover(&tx, state)?;
        let rows = tx
            .prepare(
                "SELECT id,owner,workspace,aliases,scope,created_at<=unixepoch()-?
            FROM graphs INDEXED BY live_graphs WHERE purged=0 AND id>? ORDER BY id LIMIT ?",
            )?
            .query_map(params![RETENTION, last, BATCH], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, bool>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let count = rows.len();
        for (id, owner, workspace, aliases, scope, expired) in rows {
            last = id;
            if expired || !access(&owner, &workspace, &aliases, &scope) {
                purge(&tx, id)?;
            }
        }
        tx.commit()?;
        if count < BATCH {
            return Ok(());
        }
    }
}

impl Journal {
    pub fn open(state: &Path, access: &Access<'_>, id: &str, write: bool) -> Result<Self> {
        validate_id(id).map_err(|_| Invalid)?;
        if [access.owner_id, access.workspace_id]
            .iter()
            .any(|s| s.is_empty() || s.len() > 256)
        {
            return Err(Unavailable);
        }
        let db = connect(state)?;
        if write {
            db.execute_batch("BEGIN IMMEDIATE")?;
            recover(&db, state)?;
        } else {
            db.execute_batch("BEGIN")?;
        }
        let (key, existing) = db.query_row(
            "SELECT id,digest,aliases,scope,purged OR created_at<=unixepoch()-?,slot FROM graphs
             WHERE owner=? AND workspace=? AND submission=?",
            params![RETENTION,access.owner_id,access.workspace_id,id],
            |r| Ok((r.get(0)?,Some(Stored {
                digest:r.get(1)?,aliases:r.get(2)?,scope:r.get(3)?,expired:r.get(4)?,slot:r.get(5)?,
            }))),
        ).optional()?.unwrap_or_default();
        Ok(Self { key, existing, db })
    }

    pub fn orphan(&self, state: &Path) -> Result<bool> {
        let Some(slot) = self.existing.as_ref().and_then(|e| e.slot) else {
            return Ok(false);
        };
        let unfinished: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM nodes WHERE graph=? AND status IN ('pending','running'))",
            [self.key],
            |r| r.get(0),
        )?;
        Ok(unfinished && slot_file(state, slot)?.is_some())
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
        if stored.expired {
            return Err(Expired);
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
        prune(&self.db)?;
        // Reserve the maximum before dispatch. Completion exchanges each
        // reservation for its exact serialized size in the same transaction.
        let reserved = NODE_BYTES * graph.nodes.len();
        let used: usize = self.db.query_row(
            "SELECT coalesce(sum(stored_bytes+reserved_bytes),0)
            FROM graphs INDEXED BY usage WHERE owner=? AND purged=0",
            [access.owner_id],
            |r| r.get(0),
        )?;
        if used + reserved > QUOTA {
            self.commit()?; // Preserve pruning progress even when over quota.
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
            self.db.execute("INSERT INTO graphs(owner,workspace,submission,digest,aliases,scope,slot,created_at,reserved_bytes) VALUES(?,?,?,?,?,?,?,unixepoch(),?)",
                params![access.owner_id,access.workspace_id,graph.submission_id,digest,aliases,scope,slot,reserved])?;
            self.key = self.db.last_insert_rowid();
            for (i, node) in graph.nodes.iter().enumerate() {
                self.db.execute(
                    "INSERT INTO nodes(graph,name,position,status) VALUES(?,?,?,'pending')",
                    params![self.key, node.id(), i],
                )?;
            }
            self.commit()?;
            // Workers can wait through transient writer contention. No read
            // transaction is held while upgrading to a write lock.
            self.db.busy_timeout(Duration::from_secs(10))?;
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
        if result.len() > NODE_BYTES {
            return Err(Limit);
        }
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        let changed = self.db.execute("UPDATE nodes SET status=?,cursor=?,result=? WHERE graph=? AND name=? AND status='running'",
            params![status,cursor,result,self.key,id])? == 1;
        if changed {
            self.db.execute("UPDATE graphs SET stored_bytes=stored_bytes+?,reserved_bytes=reserved_bytes-? WHERE id=?",
                params![result.len(),NODE_BYTES,self.key])?;
        }
        self.commit()?;
        Ok(changed)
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

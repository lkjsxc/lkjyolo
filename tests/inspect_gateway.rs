//! Disposable loopback transport, real Git objects and WAL receipts.
use lkjyolo::{
    gateway::{self, Config, Server},
    inspect_tree::{Access, Inspector, dag},
    mcp, util,
};
use reqwest::blocking::Client;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    process::Command,
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

const TOKEN: &str = "offline-inspection-test-only-000000000000";

struct Fixture {
    dir: tempfile::TempDir,
    state: PathBuf,
    repos: BTreeMap<String, PathBuf>,
    common: BTreeMap<String, PathBuf>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let root = dir.path();
        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .current_dir(&repo)
                    .args([
                        "-c",
                        "user.name=test",
                        "-c",
                        "user.email=test@example.invalid"
                    ])
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            )
        };
        git(&["init", "-q", "-b", "main"]);
        fs::write(repo.join("small"), "hello").unwrap();
        fs::write(repo.join("payload"), vec![1; 192 << 10]).unwrap();
        fs::write(repo.join("large"), vec![2; 4 << 20]).unwrap();
        for alias in ["large2", "large3", "large4"] {
            fs::hard_link(repo.join("large"), repo.join(alias)).unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write(repo.join("small"), "dirty").unwrap();
        util::atomic_write(&root.join("token"), TOKEN.as_bytes(), 0o600).unwrap();
        Self {
            state: root.join("inspection"),
            dir,
            repos: BTreeMap::from([("demo".into(), repo)]),
            common: BTreeMap::new(),
        }
    }

    fn access(&self) -> Access<'_> {
        Access {
            owner_id: "local",
            workspace_id: "ws",
            grant_generation: 1,
            repos: &self.repos,
            common_dirs: &self.common,
        }
    }

    fn config(&self, addr: SocketAddr, generation: u64, limit: usize) -> Config {
        let owners = if generation == 0 {
            json!({})
        } else {
            json!({"local":{"workspace_id":"ws","grant_generation":generation,"repos":self.repos}})
        };
        serde_json::from_value(json!({"listen":addr,"public_origin":format!("http://{addr}"),
            "backend":"local","token_file":self.dir.path().join("token"),"state":self.dir.path().join("other"),
            "permit_limit":limit,"inspection":{"state":self.state,"owners":owners}})).unwrap()
    }

    fn start(&self, generation: u64, limit: usize) -> Http {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        socket.set_nonblocking(true).unwrap();
        let server = Arc::new(Server::new(self.config(addr, generation, limit)).unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(socket).unwrap();
                    axum::serve(listener, gateway::router(server))
                        .with_graceful_shutdown(async {
                            let _ = rx.await;
                        })
                        .await
                        .unwrap();
                });
        });
        Http {
            addr,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
            stop: Some(tx),
            task: Some(task),
        }
    }

    fn db(&self) -> Connection {
        Connection::open(self.state.join("dag.sqlite3")).unwrap()
    }
}

struct Http {
    addr: SocketAddr,
    client: Client,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<thread::JoinHandle<()>>,
}

impl Drop for Http {
    fn drop(&mut self) {
        self.stop.take().unwrap().send(()).unwrap();
        self.task.take().unwrap().join().unwrap();
    }
}

fn rpc(args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"inspect_dag","arguments":args}})
}
fn graph(id: &str, path: &str) -> Value {
    json!({"op":"submit","submission_id":id,"nodes":[
        {"op":"manifest","id":"m","depends_on":[],"repo":"demo","revision":"HEAD","paths":[path]},
        {"op":"bundle","id":"b","depends_on":["m"],"manifest":"m","ranges":[{"path":path,"offset":0,"length":5}]}
    ]})
}
fn status(id: &str) -> Value {
    json!({"op":"status","submission_id":id})
}

impl Http {
    fn post(&self, token: &str, body: String) -> reqwest::blocking::Response {
        self.client
            .post(format!("http://{}/lkjyolo/mcp", self.addr))
            .bearer_auth(token)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(body)
            .send()
            .unwrap()
    }
    fn call(&self, args: Value) -> Value {
        let reply: Value = self
            .post(TOKEN, rpc(args).to_string())
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert!(reply["result"]["structuredContent"].is_object(), "{reply}");
        reply["result"]["structuredContent"].clone()
    }
    fn permits(&self) -> u64 {
        self.client
            .get(format!("http://{}/lkjyolo/healthz", self.addr))
            .send()
            .unwrap()
            .json::<Value>()
            .unwrap()["global_permits_in_use"]
            .as_u64()
            .unwrap()
    }
    fn wait(&self, id: &str) -> Value {
        let start = Instant::now();
        loop {
            let value = self.call(status(id));
            if value["status"] != "running" && value["retryable"] != true && self.permits() == 0 {
                return value;
            }
            assert!(start.elapsed() < Duration::from_secs(15), "{value}");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn authenticated_replay_rotation_and_revocation_purge() {
    let f = Fixture::new();
    let h = f.start(1, 8);
    let q = graph("run", "small");
    assert_eq!(h.post("wrong", rpc(q.clone()).to_string()).status(), 401);
    for key in [
        "owner_id",
        "workspace_id",
        "grant_generation",
        "repos",
        "common_dirs",
    ] {
        let mut invalid = q.clone();
        invalid[key] = json!("injected");
        assert!(mcp::validate("inspect_dag", &invalid).is_err());
    }
    for args in [
        json!(["status", "run"]),
        json!({"op":"cancel","submission_id":"run","cursor":"x"}),
        json!({"op":"status","submission_id":"run","cursor":null}),
        json!({"op":"submit","submission_id":"run","nodes":[["manifest","m",[],"demo","HEAD",["small"]]]}),
    ] {
        assert!(mcp::validate("inspect_dag", &args).is_err());
    }
    let dup = rpc(q.clone())
        .to_string()
        .replace("\"repo\":", "\"repo\":\"other\",\"repo\":");
    assert_eq!(
        h.post(TOKEN, dup).json::<Value>().unwrap()["error"]["code"],
        -32602
    );
    assert_eq!(h.call(status("run"))["code"], "unavailable");
    assert_eq!(h.call(q.clone())["status"], "running");
    let page = h.wait("run");
    assert_eq!(page["status"], "done", "{page}");
    let cursor = json!({"op":"status","submission_id":"run","cursor":page["nodes"][1]["cursor"]});
    let bytes = h.call(cursor.clone());
    assert_eq!(bytes["result"]["items"][0]["base64"], "aGVsbG8=");
    assert_eq!(h.call(q.clone()), page);
    assert_eq!(h.call(cursor.clone()), bytes);
    assert_eq!(h.call(json!({"op":"cancel","submission_id":"run"})), page);
    assert!(Server::new(f.config(h.addr, 2, 8)).is_err());
    drop(h);
    let h = f.start(1, 8);
    assert_eq!(h.call(cursor.clone()), bytes);
    drop(h);
    let h = f.start(2, 8);
    assert_eq!(h.call(cursor)["code"], "unavailable");
    assert_eq!(h.call(q.clone())["code"], "unavailable");
    assert_eq!(
        f.db()
            .query_row("SELECT count(*) FROM nodes", [], |r| r.get::<_, usize>(0))
            .unwrap(),
        0
    );
    h.call(graph("next", "small"));
    assert_eq!(h.wait("next")["status"], "done");
    drop(h);
    let h = f.start(0, 8);
    assert_eq!(h.call(status("next"))["code"], "unavailable");
    drop(h);
    let h = f.start(1, 8);
    assert_eq!(h.call(q)["code"], "expired");
    assert_eq!(f.db().query_row("SELECT count(*) FROM graphs WHERE purged=1 AND stored_bytes=0 AND length(digest)=64",[],|r|r.get::<_,usize>(0)).unwrap(),2);
    assert!(!f.dir.path().join("other").exists());
}

#[test]
fn inspection_authentication_precedes_json_tree_parsing() {
    let f = Fixture::new();
    let h = f.start(1, 2);
    // Valid JSON beyond Value's recursion limit. Admission can skip the
    // nested field, but building a request tree would return a parse error.
    let nested = format!("{}0{}", "[".repeat(256), "]".repeat(256));
    let body =
        rpc(status("unknown"))
            .to_string()
            .replacen('{', &format!(r#"{{"extra":{nested},"#), 1);
    assert_eq!(h.post("wrong", body.clone()).status(), 401);
    let response = h.post(TOKEN, body);
    assert_eq!(response.status(), 400);
    assert_eq!(response.json::<Value>().unwrap()["error"]["code"], -32700);
}

#[test]
fn disconnected_dag_holds_capacity_but_controls_stay_available() {
    let f = Fixture::new();
    let h = f.start(1, 2);
    let mut q = graph("detached", "large");
    q["nodes"]=json!((0..6).map(|i|json!({"op":"manifest","id":i.to_string(),"depends_on":[],"repo":"demo","revision":"HEAD","paths":["large"]})).collect::<Vec<_>>());
    let wire = rpc(q.clone()).to_string();
    let mut socket = TcpStream::connect(h.addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(socket,"POST /lkjyolo/mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n{wire}",h.addr,wire.len()).unwrap();
    // Admission completed. Drop the socket without consuming the receipt.
    socket.read_exact(&mut [0]).unwrap();
    drop(socket);
    assert_eq!(h.permits(), 1);
    // Positional arrays cannot claim the reserved control permit.
    assert_eq!(
        h.post(TOKEN, rpc(json!(["status"])).to_string()).status(),
        429
    );
    assert_eq!(
        h.post(TOKEN, rpc(graph("overflow", "small")).to_string())
            .status(),
        429
    );
    assert_eq!(h.call(status("detached"))["status"], "running");
    let cancelled = h.call(json!({"op":"cancel","submission_id":"detached"}));
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(h.wait("detached"), cancelled);
    assert_eq!(h.call(q), cancelled);
    assert_eq!(h.call(status("overflow"))["code"], "unavailable");
}

#[test]
fn owner_quota_retention_and_deduplication_tombstones() {
    let f = Fixture::new();
    let h = f.start(1, 8);
    let full = |i: usize| {
        let mut q = graph(&format!("g{i}"), "payload");
        let mut nodes = vec![q["nodes"][0].clone()];
        for n in 0..5 {
            nodes.push(
                json!({"op":"bundle","id":n.to_string(),"depends_on":["m"],"manifest":"m",
                "ranges":vec![json!({"path":"payload","offset":0,"length":65536});3]}),
            );
        }
        q["nodes"] = json!(nodes);
        q
    };
    for i in 0..4 {
        assert_eq!(h.call(full(i))["status"], "running");
        assert_eq!(h.wait(&format!("g{i}"))["status"], "done");
    }
    assert_eq!(h.call(full(4))["code"], "limit");
    assert_eq!(h.call(status("g4"))["code"], "unavailable");
    let db = f.db();
    let used: usize = db
        .query_row("SELECT sum(stored_bytes) FROM graphs", [], |r| r.get(0))
        .unwrap();
    assert!(used > 5 << 20 && used <= 8 << 20);
    assert_eq!(
        used,
        db.query_row(
            "SELECT sum(length(cast(result AS BLOB))) FROM nodes",
            [],
            |r| r.get::<_, usize>(0)
        )
        .unwrap()
    );
    let inspector = Inspector::new().unwrap();
    let mut offline = full(4);
    offline.as_object_mut().unwrap().remove("op");
    for (owner, expected) in [("local", "limit"), ("other", "done")] {
        let auth = Access {
            owner_id: owner,
            workspace_id: "other",
            ..f.access()
        };
        let reply = inspector
            .submit(&f.state, &auth, offline.to_string().as_bytes())
            .wait();
        assert!(
            reply["code"] == expected || reply["status"] == expected,
            "{reply}"
        );
    }
    db.execute("UPDATE graphs SET created_at=0 WHERE submission='g0'", [])
        .unwrap();
    assert_eq!(h.call(status("g0"))["code"], "expired");
    assert_eq!(h.call(full(4))["status"], "running");
    assert_eq!(h.wait("g4")["status"], "done");
    assert_eq!(h.call(full(0))["code"], "expired");
    assert_eq!(h.call(graph("g0", "small"))["code"], "conflict");
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM nodes JOIN graphs ON graph=graphs.id WHERE submission='g0'",
            [],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn heavy_status_polling_during_worker_commits() {
    let f = Fixture::new();
    let inspector = Inspector::new().unwrap();
    let mut q = graph("poll", "large");
    q["nodes"][0]["paths"] = json!(["large", "large2", "large3", "large4"]);
    q.as_object_mut().unwrap().remove("op");
    for n in 2..6 {
        q["nodes"].as_array_mut().unwrap().push(json!({"op":"manifest","id":n.to_string(),"depends_on":[],"repo":"demo","revision":"HEAD","paths":["small"]}));
    }
    let handle = inspector.submit(&f.state, &f.access(), q.to_string().as_bytes());
    let read = || dag::status(&f.state, &f.access(), "poll", None);
    let start = Instant::now();
    while read()["nodes"][0]["status"] != "running" {
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::yield_now();
    }
    let db = f.db();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(read()["status"], "running");
    let gate = Barrier::new(9);
    let total = thread::scope(|scope| {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    gate.wait();
                    let mut count = 0;
                    loop {
                        let page = read();
                        count += 1;
                        if page["status"] != "running" {
                            assert_eq!(page["status"], "done", "{page}");
                            return count;
                        }
                        assert!(start.elapsed() < Duration::from_secs(20));
                        thread::sleep(Duration::from_millis(2));
                    }
                })
            })
            .collect();
        gate.wait();
        // Hold a real competing writer past the old 2s busy timeout while
        // readers continuously take snapshots, then let all six nodes finish.
        thread::sleep(Duration::from_millis(2700));
        db.execute_batch("COMMIT").unwrap();
        assert_eq!(handle.wait()["status"], "done");
        threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .sum::<usize>()
    });
    eprintln!(
        "status readers=8 calls={total} elapsed={:?}",
        start.elapsed()
    );
    assert!(total > 100);
    let page = read();
    assert!(
        page["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n["status"] == "done" && n["cursor"].is_string())
    );
}

#[test]
fn standalone_reads_share_owner_limit_across_workspaces() {
    use std::task::{Context, Waker};
    let f = Fixture::new();
    let inspector = Inspector::new().unwrap();
    let a = f.access();
    let other = Access {
        workspace_id: "other",
        ..f.access()
    };
    let b = Access {
        owner_id: "bob",
        ..f.access()
    };
    let read = |path| {
        json!({"op":"manifest","request_id":"read","repo":"demo","revision":"HEAD","paths":[path]})
            .to_string()
    };
    let large = json!({"op":"manifest","request_id":"read","repo":"demo","revision":"HEAD","paths":["large","large2","large3","large4"]}).to_string();
    let small = read("small");
    // Poll each once, dispatching without waiting for the four 4 MiB hashes.
    let mut cx = Context::from_waker(Waker::noop());
    for access in [&a, &other] {
        let mut call = Box::pin(inspector.request_async(access, large.as_bytes()));
        assert!(call.as_mut().poll(&mut cx).is_pending());
        drop(call);
    }
    assert_eq!(inspector.request(&a, small.as_bytes())["code"], "limit");
    assert_eq!(inspector.request(&b, small.as_bytes())["status"], "done");
    let start = Instant::now();
    while inspector.request(&a, small.as_bytes())["code"] == "limit" {
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn old_layout_unknown_versions_and_invalid_grants_fail_before_serving() {
    let f = Fixture::new();
    let addr = "127.0.0.1:1234".parse().unwrap();
    assert!(Server::new(f.config(addr, 1, 1)).is_err());
    let link = f.dir.path().join("link");
    std::os::unix::fs::symlink(&f.repos["demo"], &link).unwrap();
    for path in [link, f.dir.path().join("repo/../repo")] {
        let mut bad = f.config(addr, 1, 2);
        bad.inspection = Some(
            serde_json::from_value(json!({"state":f.state,"owners":{"local":{
        "workspace_id":"ws","grant_generation":1,"repos":{"demo":path}}}}))
            .unwrap(),
        );
        assert!(Server::new(bad).is_err());
    }
    util::private_dir(&f.state).unwrap();
    let db = f.db();
    db.execute_batch("CREATE TABLE graphs(owner TEXT,submission TEXT)")
        .unwrap();
    assert!(Server::new(f.config(addr, 1, 2)).is_err());
    db.execute_batch("PRAGMA user_version=99").unwrap();
    assert!(Server::new(f.config(addr, 1, 2)).is_err());
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, usize>(0))
            .unwrap(),
        99
    );
}

#[test]
fn blocked_control_calls_time_out_without_releasing_slots_early() {
    let f = Fixture::new();
    let h = f.start(1, 12);
    // Simulate first-open flock contention on a disposable empty database.
    let init = util::lock(&f.state.join("dag-init.lock")).unwrap();
    fs::remove_file(f.state.join("dag.sqlite3")).unwrap();
    let start = Instant::now();
    thread::scope(|scope| {
        let tasks: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| h.call(status("unknown"))))
            .collect();
        while h.permits() < 4 {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(h.call(status("extra"))["code"], "limit");
        for task in tasks {
            let reply = task.join().unwrap();
            assert_eq!(reply["code"], "storage_busy");
            assert_eq!(reply["retryable"], true);
        }
        assert_eq!(h.permits(), 4);
        drop(init);
    });
    assert!(start.elapsed() < Duration::from_secs(6));
    assert_eq!(h.wait("unknown")["code"], "unavailable");
}

#[test]
fn enabled_discovery_and_capabilities_match_the_full_contract() {
    let f = Fixture::new();
    let h = f.start(1, 8);
    let request = |method: &str, params: Value| {
        h.post(
            TOKEN,
            json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string(),
        )
        .json::<Value>()
        .unwrap()["result"]
            .clone()
    };
    let mut tools = request("tools/list", json!({}))["tools"].clone();
    assert_eq!(tools, mcp::tools());
    let fingerprint = &mcp::contract(&tools)["fingerprint"];
    let probe = request(
        "tools/call",
        json!({"name":"get_result","arguments":{"mode":"capabilities","expected_fingerprint":fingerprint}}),
    );
    assert_eq!(probe["structuredContent"]["compatibility"], "match");
    assert_eq!(probe["structuredContent"]["fingerprint"], *fingerprint);

    let dag = tools
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|tool| tool["name"] == "inspect_dag")
        .unwrap();
    let schema = &mut dag["inputSchema"];
    assert!(schema.get("oneOf").is_none() && schema.get("anyOf").is_none());
    let item = &mut schema["properties"]["nodes"]["items"];
    assert!(item.get("oneOf").is_none());
    let bundle = &mut item["anyOf"][1];
    assert_eq!(bundle["additionalProperties"], false);
    bundle["properties"]["ranges"]["items"]["properties"]["length"]["maximum"] = json!(32768);
    assert_ne!(mcp::contract(&tools)["fingerprint"], *fingerprint);
}

#[test]
fn strict_calls_share_compact_receipts_and_reject_invalid_variants() {
    let f = Fixture::new();
    let h = f.start(1, 8);
    let compact = graph("run", "small");
    let mut submit = compact.clone();
    submit["cursor"] = Value::Null;
    let mut status = json!({"op":"status","submission_id":"run","nodes":null,"cursor":null});
    let cancel = json!({"op":"cancel","submission_id":"run","nodes":null,"cursor":null});
    let reject = |body: String| {
        let response = h.post(TOKEN, body.clone()).json::<Value>().unwrap();
        assert_eq!(response["error"]["code"], -32602, "{body}: {response}");
    };
    let nodes = &submit["nodes"];
    let cursor = "a".repeat(36);
    for invalid in [
        json!({"op":"unknown","submission_id":"run"}),
        json!({"op":{"status":null},"submission_id":"run"}),
        json!({"op":"submit","submission_id":"run"}),
        json!({"op":"submit","submission_id":"run","nodes":null,"cursor":null}),
        json!({"op":"submit","submission_id":"run","nodes":nodes,"cursor":cursor}),
        json!({"op":"status","submission_id":"run","nodes":nodes}),
        json!({"op":"status","submission_id":"run","nodes":null}),
        json!({"op":"status","submission_id":"run","cursor":"short"}),
        json!({"op":"cancel","submission_id":"run","nodes":nodes}),
        json!({"op":"cancel","submission_id":"run","nodes":null,"cursor":cursor}),
    ] {
        reject(rpc(invalid).to_string());
    }
    for valid in [&submit, &status, &cancel] {
        let mut bad = valid.clone();
        bad.as_object_mut().unwrap().remove("submission_id");
        reject(rpc(bad).to_string());
        let mut bad = valid.clone();
        bad["extra"] = Value::Null;
        reject(rpc(bad).to_string());
        reject(
            rpc(valid.clone())
                .to_string()
                .replace(r#""cursor":"#, r#""cursor":null,"cursor":"#),
        );
    }
    for (i, missing, foreign) in [(0, "repo", "ranges"), (1, "manifest", "paths")] {
        let mut bad = submit.clone();
        bad["nodes"][i].as_object_mut().unwrap().remove(missing);
        reject(rpc(bad).to_string());
        let mut bad = submit.clone();
        bad["nodes"][i][foreign] = nodes[1 - i][foreign].clone();
        reject(rpc(bad).to_string());
        let field = format!(r#""{missing}":"#);
        reject(
            rpc(submit.clone())
                .to_string()
                .replace(&field, &format!(r#"{field}"other",{field}"#)),
        );
    }
    assert_eq!(h.call(submit)["status"], "running");
    let page = h.wait("run");
    assert_eq!(page["status"], "done");
    assert_eq!(h.call(compact), page);
    assert_eq!(h.call(status.clone()), page);
    status["cursor"] = page["nodes"][1]["cursor"].clone();
    assert_eq!(h.call(status)["result"]["items"][0]["base64"], "aGVsbG8=");
    assert_eq!(h.call(cancel), page);
}

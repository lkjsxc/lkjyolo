use super::*;
use crate::inspect_tree::dag::{cancel, status};

fn graph(id: &str) -> Value {
    json!({"submission_id":id,"nodes":[
        {"id":"read","depends_on":["list"],"op":"bundle","manifest":"list",
         "ranges":[{"path":"d/a","offset":1,"length":4}]},
        {"id":"list","depends_on":[],"op":"manifest","repo":"repo","revision":"HEAD","paths":["d/a"]}
    ]})
}

fn submit(r: &Repo, state: &Path, q: &Value) -> Value {
    r.reader
        .submit(state, &r.access(), q.to_string().as_bytes())
        .wait()
}

#[test]
fn reject_entire_graph_before_execution() {
    let r = Repo::new("sha1");
    let tmp = grant_tempdir();
    let state = &tmp.path().join("state");
    for (path, val) in [
        ("/nodes", json!([])),
        (
            "/nodes/1",
            json!(["manifest", "list", [], "repo", "HEAD", ["d/a"]]),
        ),
        ("/nodes", json!(vec![graph("g")["nodes"][1].clone(); 7])),
        ("/nodes/0/id", json!("list")),
        ("/nodes/1/depends_on", json!(["read"])),
        ("/nodes/1/depends_on", json!(["other"])),
        ("/nodes/0/depends_on", json!([])),
        ("/nodes/0/depends_on", json!(["list", "list"])),
        ("/nodes/0/manifest", json!("unknown")),
        ("/nodes/1/repo", json!("other")),
        ("/nodes/1/repo", json!("/tmp")),
        ("/nodes/1/revision", json!("main")),
        ("/nodes/1/op", json!("exec")),
        ("/nodes/1/paths", json!(["../etc"])),
        ("/nodes/0/ranges/0/path", json!("b")),
        ("/nodes/0/ranges/0/length", json!(65537)),
        ("/nodes/0/ranges/0/offset", json!(u64::MAX)),
        (
            "/nodes/0/ranges",
            json!(vec![json!({"path":"d/a","offset":0,"length":65536}); 4]),
        ),
        ("/nodes/0/ranges/0", json!(["d/a", 1, 1])),
    ] {
        let mut q = graph("g");
        *q.pointer_mut(path).unwrap() = val;
        let reply = submit(&r, state, &q);
        assert_eq!(reply["status"], "error", "{path}: {reply}");
        assert_eq!(status(state, &r.access(), "g", None)["code"], "unavailable");
    }
    for key in ["owner", "common_dir", "root", "workspace"] {
        let mut q = graph("g");
        q["nodes"][1][key] = json!("untrusted");
        assert_eq!(submit(&r, state, &q)["code"], "invalid");
    }
    assert_eq!(
        r.reader
            .submit(state, &r.access(), &vec![0; INPUT + 1])
            .wait()["code"],
        "limit"
    );
    assert_eq!(submit(&r, state, &graph("g"))["status"], "done");
}

#[test]
fn disconnected_replay_conflict_and_grant_isolation() {
    let r = Repo::new("sha1");
    let tmp = grant_tempdir();
    let state = &tmp.path().join("state");
    let mut q = graph("g");
    drop(
        r.reader
            .submit(state, &r.access(), q.to_string().as_bytes()),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let page = loop {
        let p = status(state, &r.access(), "g", None);
        if p["status"] != "running" {
            break p;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(page["status"], "done", "{page}");
    let cursor = page["nodes"][0]["cursor"].as_str().unwrap();
    let result = status(state, &r.access(), "g", Some(cursor));
    assert_eq!(
        result["result"]["items"][0]["base64"],
        STANDARD.encode([255, 231, 140, 171])
    );
    let empty = BTreeMap::new();
    let other = Repo::new("sha1");
    for access in [
        Access {
            owner_id: "eve",
            ..r.access()
        },
        Access {
            workspace_id: "ws2",
            ..r.access()
        },
        Access {
            repos: &empty,
            ..r.access()
        },
        Access {
            common_dirs: &other.repos,
            ..r.access()
        },
        other.access(),
    ] {
        assert_eq!(
            status(state, &access, "g", Some(cursor))["code"],
            "unavailable"
        );
        assert_eq!(cancel(state, &access, "g")["code"], "unavailable");
        if access.owner_id == "alice" && access.workspace_id == "ws" {
            assert_eq!(
                r.reader
                    .submit(state, &access, q.to_string().as_bytes())
                    .wait()["code"],
                "unavailable"
            );
        }
    }
    let second = Access {
        workspace_id: "ws2",
        ..r.access()
    };
    assert_eq!(
        r.reader
            .submit(state, &second, q.to_string().as_bytes())
            .wait()["status"],
        "done"
    );
    assert_eq!(
        status(state, &second, "g", Some(cursor))["code"],
        "unavailable"
    );
    let eve = Access {
        owner_id: "eve",
        ..r.access()
    };
    let fresh = r
        .reader
        .submit(state, &eve, q.to_string().as_bytes())
        .wait();
    assert_eq!(fresh["status"], "done");
    assert_ne!(fresh, page);
    assert_eq!(
        status(state, &eve, "g", Some(cursor))["code"],
        "unavailable"
    );
    fs::remove_file(r.dir.path().join(".git/HEAD")).unwrap();
    let restart = Inspector::new().unwrap();
    assert_eq!(
        restart
            .submit(state, &r.access(), &serde_json::to_vec_pretty(&q).unwrap())
            .wait(),
        page
    );
    assert_eq!(status(state, &r.access(), "g", Some(cursor)), result);
    assert_eq!(cancel(state, &r.access(), "g"), page);
    q["nodes"][0]["ranges"][0]["length"] = json!(3);
    assert_eq!(submit(&r, state, &q)["code"], "conflict");
    assert_eq!(status(state, &r.access(), "g", None), page);
}

#[test]
fn failed_parent_skips_dependents_only() {
    let r = Repo::new("sha1");
    let tmp = grant_tempdir();
    let state = &tmp.path().join("state");
    let mut q = graph("g");
    q["nodes"][1]["paths"] = json!(["dirty", "d/a"]);
    q["nodes"].as_array_mut().unwrap().push(json!({"op":"manifest","id":"ok","depends_on":[],"repo":"repo","revision":"HEAD","paths":["b"]}));
    let page = submit(&r, state, &q);
    assert_eq!(page["status"], "error");
    assert_eq!(page["nodes"][0]["status"], "skipped");
    assert_eq!(page["nodes"][2]["status"], "done");
    assert_eq!(
        status(state, &r.access(), "g", page["nodes"][1]["cursor"].as_str())["result"]["code"],
        "missing"
    );
    assert_eq!(submit(&r, state, &q), page);
}

// Hold real descriptors at the recursive pack limit. Only the synthetic
// repository registered here may pause, even with parallel test execution.
use std::sync::mpsc;
type Pause = mpsc::Sender<(usize, usize, mpsc::Sender<()>)>;
static GATE: Mutex<Option<((u64, u64), Pause)>> = Mutex::new(None);

pub(in crate::inspect_tree) fn pause_read(root: (u64, u64), indexes: usize, packs: usize) {
    let gate = GATE.lock().unwrap().clone();
    if let Some((target, events)) = gate
        && root == target
    {
        let (release, wait) = mpsc::channel();
        events.send((indexes, packs, release)).unwrap();
        wait.recv_timeout(Duration::from_secs(15)).unwrap();
    }
}

#[cfg(target_os = "linux")]
fn descriptors() -> usize {
    fs::read_dir("/proc/self/fd").unwrap().count()
}

#[test]
fn hostile_dag_saturation() {
    let tmp = grant_tempdir();
    let state = &tmp.path().join("state");
    let bad = Repo::new("sha1");
    let good = Repo::new("sha1");
    let root = bad.dir.path().join(".git");
    let packs = root.join("objects/pack");
    let target = [0xff; 20];
    fs::write(root.join("HEAD"), store::hex(&target)).unwrap();
    for i in 0..256 {
        let stem = packs.join(format!("pack-{i:040x}"));
        let id = if i >= 243 { [i as u8; 20] } else { [0; 20] };
        fs::write(stem.with_extension("idx"), packs::index(&id, 12)).unwrap();
        if i >= 243 {
            let mut pack = packs::header(1);
            packs::append(&mut pack, 7, &[i as u8 - 1; 20], &[0, 1, 1, 0]);
            fs::write(stem.with_extension("pack"), pack).unwrap();
        }
    }
    let (send, events) = mpsc::channel();
    *GATE.lock().unwrap() = Some((bad.access().open("repo").unwrap().identity()[0], send));
    let reader = &bad.reader;
    let healthy = Access {
        owner_id: "healthy",
        ..good.access()
    };
    // Use the same deterministic descriptor barrier to hold two standalone
    // calls. A third standalone or graph for that owner cannot take a slot.
    let input = manifest(&["b"]).to_string();
    let mut standalone = Vec::new();
    for workspace_id in ["first", "second"] {
        let auth = Access {
            workspace_id,
            ..bad.access()
        };
        let job = reader.start(&auth, input.as_bytes()).unwrap();
        let (_, _, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        standalone.push((job, release));
    }
    assert_eq!(
        reader.request(&bad.access(), input.as_bytes())["code"],
        "limit"
    );
    assert_eq!(
        reader
            .submit(state, &bad.access(), graph("capped").to_string().as_bytes())
            .wait()["code"],
        "limit"
    );
    let first = reader.request(&healthy, input.as_bytes());
    assert_eq!(first["status"], "done");
    for (job, release) in standalone {
        release.send(()).unwrap();
        assert!(matches!(job.blocking_recv(), Ok(Err(Limit))));
    }
    let read = bundle(&first, &[(0, 5)]).to_string();
    let saved = reader
        .submit(state, &healthy, graph("saved").to_string().as_bytes())
        .wait();
    assert_eq!(saved["status"], "done");
    #[cfg(target_os = "linux")]
    let before = descriptors();
    let mut workers = vec![];
    let mut releases = vec![];
    let owners = ["a", "a", "b", "b", "c", "c"];
    for (i, owner) in owners.iter().enumerate() {
        let access = Access {
            owner_id: owner,
            ..bad.access()
        };
        workers.push(reader.submit(state, &access, graph(&i.to_string()).to_string().as_bytes()));
        let (indexes, packs, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!((indexes, packs), (8, 12));
        releases.push(release);
        if i == 1 {
            // A fresh inspector still shares the same database lease limits.
            assert_eq!(
                good.reader
                    .submit(state, &access, graph("excess").to_string().as_bytes())
                    .wait()["code"],
                "limit"
            );
            assert_eq!(reader.request(&healthy, read.as_bytes())["status"], "done");
            assert_eq!(
                reader
                    .submit(state, &healthy, graph("fair").to_string().as_bytes())
                    .wait()["status"],
                "done"
            );
        }
    }
    #[cfg(target_os = "linux")]
    {
        let held = descriptors();
        eprintln!("process descriptors before={before} saturated={held}");
        assert!(held < 512);
    }
    assert_eq!(
        good.reader
            .submit(state, &healthy, graph("overflow").to_string().as_bytes())
            .wait()["code"],
        "limit"
    );
    assert_eq!(reader.request(&healthy, read.as_bytes())["code"], "limit");
    assert_eq!(
        reader
            .submit(state, &healthy, graph("saved").to_string().as_bytes())
            .wait(),
        saved
    );
    assert_eq!(
        status(
            state,
            &healthy,
            "saved",
            saved["nodes"][0]["cursor"].as_str()
        )["status"],
        "done"
    );
    let mut times = vec![];
    for i in 0..60 {
        let access = Access {
            owner_id: owners[i % 6],
            ..bad.access()
        };
        let start = Instant::now();
        let reply = status(state, &access, &(i % 6).to_string(), None);
        times.push(start.elapsed().as_micros());
        assert_eq!(reply["nodes"][1]["status"], "running");
        assert_eq!(reply["nodes"][0]["status"], "pending");
    }
    let mut cancels = vec![];
    for (i, owner) in owners.iter().enumerate() {
        let access = Access {
            owner_id: owner,
            ..bad.access()
        };
        let id = i.to_string();
        assert_eq!(cancel(state, &healthy, &id)["code"], "unavailable");
        let now = Instant::now();
        let receipt = cancel(state, &access, &id);
        cancels.push(now.elapsed().as_micros());
        assert_eq!(receipt["status"], "cancelled");
        assert_eq!(
            reader
                .submit(state, &access, graph(&id).to_string().as_bytes())
                .wait(),
            receipt
        );
    }
    times.sort();
    cancels.sort();
    eprintln!(
        "status n=60 p50={} p95={} max={} us, cancel n=6 p50={} max={} us",
        times[29], times[56], times[59], cancels[2], cancels[5]
    );
    assert!(times[59] < 1_000_000 && cancels[5] < 1_000_000);
    assert_eq!(reader.request(&healthy, read.as_bytes())["code"], "limit");
    assert_eq!(
        good.reader
            .submit(state, &healthy, graph("overflow").to_string().as_bytes())
            .wait()["code"],
        "limit"
    );
    *GATE.lock().unwrap() = None;
    for release in releases {
        release.send(()).unwrap();
    }
    for worker in workers {
        let receipt = worker.wait();
        assert!(
            receipt["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|n| n["status"] == "cancelled" && n["cursor"].is_null())
        );
    }
    assert_eq!(reader.request(&healthy, read.as_bytes())["status"], "done");
    assert_eq!(
        reader
            .submit(state, &healthy, graph("overflow").to_string().as_bytes())
            .wait()["status"],
        "done"
    );
}

#[test]
fn six_nodes_return_small_states_and_detached_bounded_results() {
    let r = Repo::new("sha1");
    let tmp = grant_tempdir();
    let state = &tmp.path().join("state");
    let mut nodes = vec![
        json!({"id":"list","depends_on":[],"op":"manifest","repo":"repo","revision":"HEAD","paths":["b"]}),
    ];
    for i in 0..5 {
        nodes.push(
            json!({"id":i.to_string(),"depends_on":["list"],"op":"bundle","manifest":"list",
         "ranges":vec![json!({"path":"b","offset":0,"length":65536});3]}),
        );
    }
    let request = json!({"submission_id":"six","nodes":nodes});
    let page = submit(&r, state, &request);
    assert_eq!(page["status"], "done", "{page}");
    assert!(page.to_string().len() < 2048);
    let states = page["nodes"].as_array().unwrap();
    assert_eq!(states.len(), 6);
    for n in &states[1..] {
        let cursor = n["cursor"].as_str().unwrap();
        let reply = status(state, &r.access(), "six", Some(cursor));
        assert_eq!(reply["node_id"], n["id"]);
        assert_eq!(reply["result"]["items"].as_array().unwrap().len(), 3);
        assert!(reply.to_string().len() < 512 << 10);
    }
    assert_eq!(
        status(state, &r.access(), "six", Some("bad"))["code"],
        "unavailable"
    );
    assert_eq!(submit(&r, state, &request), page);
}

#[test]
fn sqlite_contention_is_retryable_and_distinct_from_missing_receipts() {
    let r = Repo::new("sha1");
    let tmp = grant_tempdir();
    let state = tmp.path().join("state");
    assert_eq!(submit(&r, &state, &graph("pending"))["status"], "done");
    let writer = rusqlite::Connection::open(state.join("dag.sqlite3")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(
        status(&state, &r.access(), "pending", None)["status"],
        "done"
    );
    assert_eq!(
        status(&state, &r.access(), "other", None)["code"],
        "unavailable"
    );
    let busy = cancel(&state, &r.access(), "pending");
    assert_eq!(
        busy,
        json!({"status":"error","code":"storage_busy","retryable":true})
    );
    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(cancel(&state, &r.access(), "pending")["status"], "done");
}

use super::*;
use std::{fs, os::unix::fs::symlink, path::Path, process::Command, sync::Barrier, thread};

pub(super) fn grant_tempdir() -> tempfile::TempDir {
    // Grants reject symlink components, including macOS's /var in TMPDIR.
    tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap()
}

struct Repo {
    dir: tempfile::TempDir,
    repos: BTreeMap<String, PathBuf>,
    common_dirs: BTreeMap<String, PathBuf>,
    reader: Inspector,
}

fn git(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git_bytes(dir, args))
        .unwrap()
        .trim()
        .into()
}

fn git_bytes(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

impl Repo {
    fn new(format: &str) -> Self {
        let dir = grant_tempdir();
        let root = dir.path();
        git(
            root,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={format}"),
            ],
        );
        fs::create_dir(root.join("d")).unwrap();
        fs::write(root.join("d/a"), [0, 0xff, 0xe7, 0x8c, 0xab]).unwrap();
        fs::write(
            root.join("b"),
            (0u8..=255).cycle().take(70000).collect::<Vec<_>>(),
        )
        .unwrap();
        symlink("d/a", root.join("link")).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "base"]);
        fs::write(root.join("dirty"), b"untracked").unwrap();
        let repos = BTreeMap::from([("repo".into(), root.to_owned())]);
        Self {
            dir,
            repos,
            common_dirs: BTreeMap::new(),
            reader: Inspector::new().unwrap(),
        }
    }
    fn access(&self) -> Access<'_> {
        Access {
            owner_id: "alice",
            workspace_id: "ws",
            grant_generation: 0,
            repos: &self.repos,
            common_dirs: &self.common_dirs,
        }
    }
    fn call(&self, r: &Value) -> Value {
        self.reader
            .request(&self.access(), &serde_json::to_vec(r).unwrap())
    }
    fn map(&self, paths: &[&str]) -> Value {
        let m = self.call(&manifest(paths));
        assert_eq!(m["status"], "done", "{m}");
        m
    }
    fn git(&self, args: &[&str]) -> String {
        git(self.dir.path(), args)
    }
    fn object(&self, oid: &str) -> PathBuf {
        self.dir
            .path()
            .join(format!(".git/objects/{}/{}", &oid[..2], &oid[2..]))
    }
}

fn manifest(paths: &[&str]) -> Value {
    json!({"op":"manifest","request_id":"map","repo":"repo","revision":"HEAD","paths":paths})
}

fn bundle(m: &Value, spans: &[(u64, u64)]) -> Value {
    let f = &m["files"][0];
    let ranges: Vec<_> = spans.iter().map(|(offset,length)| {
        json!({"path":f["path"],"oid":f["oid"],"offset":offset,"length":length})
    }).collect();
    json!({"op":"bundle","request_id":"read","snapshot":m["snapshot"],"tree":m["tree"],"ranges":ranges})
}

#[test]
fn normalized_paths_modes_and_schema() {
    let r = Repo::new("sha1");
    let commit = r.git(&["rev-parse", "HEAD"]);
    r.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{commit},sub"),
    ]);
    r.git(&["commit", "-qm", "gitlink"]);
    let m = r.map(&["d/a", "b"]);
    let sorted = r.map(&["b", "d/a"]);
    assert_eq!(m["files"], sorted["files"]);
    {
        let snapshots = r.reader.core.cache.lock().unwrap();
        assert_eq!(snapshots.0[0].digest, snapshots.0[1].digest);
    }
    assert_ne!(m["snapshot"], sorted["snapshot"]);
    assert_eq!(m["files"][0]["path"], "b");
    assert_eq!(m["files"][1]["sha256"], sha256(&[0, 255, 231, 140, 171]));
    assert_eq!(m["ttl_seconds"], 300);
    assert_eq!(m["tree"], r.git(&["rev-parse", "HEAD^{tree}"]));
    for p in [
        "",
        "/b",
        "d//a",
        "d/./a",
        "d/../b",
        "../b",
        "b/",
        "b\0",
        "link",
        "link/path",
        "sub",
        "d",
        &"é".repeat(129),
    ] {
        assert_eq!(r.call(&manifest(&[p]))["code"], "invalid", "{p}");
    }
    for p in [&[][..], &["b", "b"]] {
        assert_eq!(r.call(&manifest(p))["code"], "invalid");
    }
    assert_eq!(r.call(&manifest(&["dirty"]))["code"], "missing");
    assert_eq!(r.call(&manifest(&["b"; 65]))["code"], "limit");
    for mut req in [
        manifest(&["b"]),
        bundle(&m, &[(0, 1)]),
        json!({"op":"page","request_id":"read","cursor":"x"}),
    ] {
        req["extra"] = json!(1);
        assert_eq!(r.call(&req)["code"], "invalid");
    }
    let mut req = bundle(&m, &[(0, 1)]);
    let mut array = req.clone();
    array["ranges"][0] = json!(["b", m["files"][0]["oid"], 0, 1]);
    assert_eq!(r.call(&array)["code"], "invalid");
    req["ranges"][0]["extra"] = json!(1);
    assert_eq!(r.call(&req)["code"], "invalid");
    assert_eq!(
        r.reader.request(&r.access(), &vec![0; INPUT + 1])["code"],
        "limit"
    );
}

#[test]
fn split_bytes_bounds_and_changed() {
    let r = Repo::new("sha1");
    let m = r.map(&["d/a"]);
    fs::write(r.dir.path().join("d/a"), b"new").unwrap();
    let req = bundle(&m, &[(3, 1), (0, 2), (4, 65536), (5, 1)]);
    let reply = r.call(&req);
    for (item, data) in
        reply["items"]
            .as_array()
            .unwrap()
            .iter()
            .zip([&[140][..], &[0, 255], &[171], &[]])
    {
        assert_eq!(item["base64"], STANDARD.encode(data));
    }
    assert_eq!(reply["items"][2]["end_offset"], 5);
    assert_eq!(reply["items"][3]["eof"], true);
    for ranges in [&[][..], &[(6, 1)], &[(0, 0)], &[(u64::MAX, 2)]] {
        assert_eq!(r.call(&bundle(&m, ranges))["code"], "invalid");
    }
    for ranges in [&[(0, 65537)][..], &[(0, 1); 17]] {
        assert_eq!(r.call(&bundle(&m, ranges))["code"], "limit");
    }
    for field in ["/tree", "/ranges/0/oid"] {
        let mut q = req.clone();
        *q.pointer_mut(field).unwrap() = json!("0".repeat(40));
        assert_eq!(
            r.call(&q),
            json!({"status":"error","code":"changed","paths":["d/a"]})
        );
        *q.pointer_mut(field).unwrap() = json!("A".repeat(40));
        assert_eq!(r.call(&q)["code"], "invalid");
    }
    let mut outside = req;
    outside["ranges"][0]["path"] = json!("b");
    assert_eq!(r.call(&outside)["code"], "invalid");
}

#[test]
fn pages_replay_scopes_and_expiry() {
    let r = Repo::new("sha1");
    let other = Repo::new("sha1");
    let m = r.map(&["b"]);
    let spans: Vec<_> = (0..16).map(|i| (i, 65536)).collect();
    let req = bundle(&m, &spans);
    let first = r.call(&req);
    let page = json!({"op":"page","request_id":"read","cursor":first["next_cursor"]});
    let unavailable = json!({"status":"error","code":"unavailable"});
    let empty = BTreeMap::new();
    for access in [
        Access {
            owner_id: "bob",
            ..r.access()
        },
        Access {
            workspace_id: "other",
            ..r.access()
        },
        Access {
            grant_generation: 1,
            ..r.access()
        },
        Access {
            repos: &empty,
            ..r.access()
        },
        other.access(),
    ] {
        for q in [&req, &page] {
            assert_eq!(
                r.reader.request(&access, q.to_string().as_bytes()),
                unavailable
            );
        }
    }
    let mut bad = page.clone();
    bad["request_id"] = json!("other");
    assert_eq!(r.call(&bad), unavailable);
    bad = page.clone();
    let sealed = URL_SAFE_NO_PAD
        .decode(page["cursor"].as_str().unwrap())
        .unwrap();
    assert!(sealed.len() > 12 + aead::CHACHA20_POLY1305.tag_len());
    for i in [12, sealed.len() - 1] {
        let mut bytes = sealed.clone();
        bytes[i] ^= 1;
        bad["cursor"] = json!(URL_SAFE_NO_PAD.encode(bytes));
        assert_eq!(r.call(&bad), unavailable);
    }
    bad["cursor"] = json!(URL_SAFE_NO_PAD.encode(&sealed[..11]));
    assert_eq!(r.call(&bad), unavailable);
    let mut result = first;
    let mut count = 0;
    loop {
        assert!(result.to_string().len() <= 512 << 10);
        let items = result["items"].as_array().unwrap();
        assert_eq!(items.len(), 3.min(16 - count));
        for item in items {
            assert_eq!(item["offset"], count);
            assert_eq!(
                STANDARD
                    .decode(item["base64"].as_str().unwrap())
                    .unwrap()
                    .len(),
                65536
            );
            count += 1;
        }
        if result["next_cursor"].is_null() {
            break;
        }
        let q = json!({"op":"page","request_id":"read","cursor":result["next_cursor"]});
        result = r.call(&q);
        assert_eq!(r.call(&q).to_string(), result.to_string());
    }
    assert_eq!(count, 16);
    Arc::get_mut(&mut r.reader.core.cache.lock().unwrap().0[0])
        .unwrap()
        .created -= TTL;
    for q in [req, page] {
        assert_eq!(r.call(&q)["code"], "expired");
    }
}

#[test]
fn pruned_and_redirected_objects_never_fall_back() {
    let r = Repo::new("sha1");
    let m = r.map(&["d/a"]);
    let req = bundle(&m, &[(0, 5)]);
    let oid = m["files"][0]["oid"].as_str().unwrap();
    let alternate = Repo::new("sha1");
    let other = alternate.dir.path().join(".git/objects");
    fs::write(
        r.dir.path().join(".git/objects/info/alternates"),
        other.to_str().unwrap(),
    )
    .unwrap();
    assert_eq!(r.call(&req)["code"], "unavailable");
    fs::remove_file(r.dir.path().join(".git/objects/info/alternates")).unwrap();
    r.git(&["replace", oid, &r.git(&["rev-parse", "HEAD:b"])]);
    assert_eq!(r.call(&req)["code"], "unavailable");
    r.git(&["pack-refs", "--all"]);
    let replace = r.dir.path().join(".git/refs/replace");
    if replace.exists() {
        fs::remove_dir(replace).unwrap();
    }
    assert_eq!(r.call(&req)["code"], "unavailable");
    r.git(&["replace", "-d", oid]);
    assert_eq!(r.call(&req)["items"][0]["size"], 5);
    fs::remove_file(r.object(oid)).unwrap();
    assert_eq!(r.call(&req)["code"], "unavailable");
    assert_eq!(r.call(&manifest(&["d/a"]))["code"], "unavailable");
    symlink(alternate.object(oid), r.object(oid)).unwrap();
    assert_eq!(r.call(&req)["code"], "unavailable");
    fs::remove_file(r.object(oid)).unwrap();
    fs::copy(r.object(&r.git(&["rev-parse", "HEAD:b"])), r.object(oid)).unwrap();
    assert_eq!(r.call(&manifest(&["d/a"]))["code"], "unavailable");
}

// macOS file systems refuse names that are not UTF-8.
#[cfg(target_os = "linux")]
#[test]
fn unrelated_non_utf8_packed_ref_does_not_block_reads() {
    use std::os::unix::ffi::OsStrExt;
    let r = Repo::new("sha1");
    // Git allows any bytes from 0x80 in branch names, here "é" in Latin-1.
    let status = Command::new("git")
        .current_dir(r.dir.path())
        .arg("branch")
        .arg(std::ffi::OsStr::from_bytes(b"caf\xe9"))
        .status()
        .unwrap();
    assert!(status.success());
    r.map(&["d/a"]);
    r.git(&["pack-refs", "--all"]);
    let m = r.map(&["d/a"]);
    assert_eq!(m["commit"], r.git(&["rev-parse", "HEAD"]));
}

#[test]
fn packed_ancestors_sha1_and_sha256() {
    for format in ["sha1", "sha256"] {
        let r = Repo::new(format);
        let old = r.map(&["b"]);
        let mut bytes = fs::read(r.dir.path().join("b")).unwrap();
        bytes[123] = 0;
        fs::write(r.dir.path().join("b"), bytes).unwrap();
        r.git(&["commit", "-qam", "next"]);
        let new = r.map(&["b"]);
        let head = new["commit"].as_str().unwrap();
        let parent = old["commit"].as_str().unwrap();
        r.git(&["gc", "--prune=now"]);
        let mut store = r.access().open("repo").unwrap();
        for version in [&old, &new] {
            let oid = version["files"][0]["oid"].as_str().unwrap();
            assert!(!r.object(oid).exists());
            assert_eq!(
                store.blob(oid, MAX_BLOB).unwrap(),
                git_bytes(r.dir.path(), &["cat-file", "blob", oid])
            );
        }
        assert_eq!(r.map(&["b"])["files"], new["files"]);
        let mut req = manifest(&["b"]);
        req["revision"] = json!(parent);
        assert_eq!(r.call(&req)["files"], old["files"]);
        assert_eq!(
            r.call(&bundle(&old, &[(123, 1)]))["items"][0]["base64"],
            "ew=="
        );
        r.git(&["update-ref", "refs/heads/main", parent]);
        req["revision"] = json!(head);
        assert_eq!(r.call(&req)["code"], "unavailable");
        for rev in [
            "main",
            "HEAD~1",
            "--help",
            &parent[..8],
            &parent.to_uppercase(),
        ] {
            req["revision"] = json!(rev);
            assert_eq!(r.call(&req)["code"], "invalid");
        }
    }
}

#[test]
fn object_and_expansion_caps() {
    let r = Repo::new("sha1");
    let data = vec![1; MAX_BLOB + 1];
    fs::write(r.dir.path().join("over"), &data).unwrap();
    let paths = ["a1", "a2", "a3", "a4", "a5"];
    for name in paths {
        fs::write(r.dir.path().join(name), &data[..MAX_BLOB]).unwrap();
    }
    r.git(&["add", "."]);
    r.git(&["commit", "-qm", "large"]);
    assert_eq!(r.call(&manifest(&["over"]))["code"], "limit");
    assert_eq!(r.call(&manifest(&paths))["code"], "limit");
    assert_eq!(r.map(&paths[..4])["files"][0]["size"], MAX_BLOB);
}

#[test]
fn owner_count_bytes_and_global_isolation() {
    let r = Repo::new("sha1");
    let first = r.map(&["b"]);
    for _ in 1..16 {
        r.map(&["b"]);
    }
    let q = bundle(&first, &[(0, 1)]);
    assert_eq!(r.call(&q)["status"], "done");
    r.map(&["b"]);
    assert_eq!(r.call(&q)["code"], "unavailable");
    let mut cache = r.reader.core.cache.lock().unwrap();
    let mut fixture = cache.0.pop_back().unwrap();
    cache.0.clear();
    // Simulate maximum-sized cache charges without allocating 128 MiB.
    Arc::get_mut(&mut fixture).unwrap().charge = 16 << 20;
    for _ in 0..3 {
        cache.insert(fixture.clone()).unwrap();
    }
    assert_eq!(cache.0.len(), 2);
    for n in 0..6 {
        let entry = Snapshot {
            generation: 0,
            owner: n.to_string(),
            handle: n.to_string(),
            workspace: "ws".into(),
            repo: "repo".into(),
            directory: [(0, 0); 3],
            commit: String::new(),
            tree: String::new(),
            files: vec![],
            digest: String::new(),
            created: Instant::now(),
            charge: 16 << 20,
        };
        cache.insert(Arc::new(entry)).unwrap();
    }
    assert_eq!(cache.0.len(), 8);
    let handle = cache.0[0].handle.clone();
    drop(cache);
    let bob = Access {
        owner_id: "bob",
        ..r.access()
    };
    assert_eq!(
        r.reader
            .request(&bob, manifest(&["b"]).to_string().as_bytes())["code"],
        "limit"
    );
    let mut retained = q;
    retained["snapshot"] = json!(handle);
    assert_eq!(r.call(&retained)["status"], "done");
    r.map(&["b"]);
    let cache = r.reader.core.cache.lock().unwrap();
    assert_eq!(cache.0.iter().filter(|s| s.owner != "alice").count(), 6);
}

#[test]
fn six_readers_while_head_moves() {
    let r = Repo::new("sha1");
    let m = r.map(&["d/a"]);
    let q = bundle(&m, &[(0, 5)]);
    let expected = r.call(&q);
    assert_eq!(expected["status"], "done");
    fs::write(r.dir.path().join("d/a"), b"changed").unwrap();
    r.git(&["commit", "-qam", "changed"]);
    let next = r.git(&["rev-parse", "HEAD"]);
    let old = m["commit"].as_str().unwrap();
    let barrier = Barrier::new(7);
    thread::scope(|scope| {
        for owner in ["alice", "bob", "carol"] {
            let access = Access {
                owner_id: owner,
                ..r.access()
            };
            let call = |v: &Value| r.reader.request(&access, v.to_string().as_bytes());
            let pinned = call(
                &json!({"op":"manifest","request_id":"pinned","repo":"repo","revision":old,"paths":["d/a"]}),
            );
            let input = bundle(&pinned, &[(0, 5)]).to_string();
            for _ in 0..2 {
                let (r, barrier, expected, input) = (&r, &barrier, &expected, input.clone());
                scope.spawn(move || {
                    let auth = Access {
                        owner_id: owner,
                        ..r.access()
                    };
                    barrier.wait();
                    for _ in 0..100 {
                        let actual = r.reader.request(&auth, input.as_bytes());
                        assert_eq!(&actual, expected);
                    }
                });
            }
        }
        barrier.wait();
        for oid in [old, &next].into_iter().cycle().take(10) {
            r.git(&["update-ref", "refs/heads/main", oid]);
        }
    });
    assert_ne!(r.map(&["d/a"])["tree"], m["tree"]);
    assert_eq!(r.call(&q), expected);
}

#[test]
fn oversized_header_and_wrong_object_type() {
    use flate2::{Compression, write::ZlibEncoder};
    let r = Repo::new("sha1");
    let m = r.map(&["b"]);
    let path = r.object(m["files"][0]["oid"].as_str().unwrap());
    fs::remove_file(&path).unwrap();
    for (header, code) in [
        (&b"blob 9999999999999999999\0"[..], "limit"),
        (b"blob 1\0ab", "unavailable"),
        (b"tree 1\0x", "unavailable"),
    ] {
        let mut writer = ZlibEncoder::new(fs::File::create(&path).unwrap(), Compression::fast());
        writer.write_all(header).unwrap();
        writer.finish().unwrap();
        assert_eq!(r.call(&manifest(&["b"]))["code"], code);
    }
}

#[test]
fn linked_worktree_requires_scoped_grants_and_rechecks_pointers() {
    let mut r = Repo::new("sha1");
    let temp = grant_tempdir();
    let linked = temp.path().join("linked");
    r.git(&["worktree", "add", "-qb", "side", linked.to_str().unwrap()]);
    fs::write(linked.join("b"), b"side").unwrap();
    git(&linked, &["commit", "-qam", "side"]);
    let common = r.dir.path().join(".git");
    let private = common.join("worktrees/linked");
    r.repos.insert("repo".into(), linked.clone());
    let req = manifest(&["b"]);
    let denied = json!({"status":"error","code":"unavailable"});
    assert_eq!(r.call(&req), denied);
    r.common_dirs.insert("different".into(), common.clone());
    assert_eq!(r.call(&req), denied);
    r.common_dirs.insert("repo".into(), common.clone());
    let m = r.map(&["b"]);
    assert_eq!(m["commit"], git(&linked, &["rev-parse", "HEAD"]));
    assert_ne!(m["commit"], r.git(&["rev-parse", "HEAD"]));
    let q = bundle(&m, &[(0, 4)]);
    r.git(&["gc", "--prune=now"]);
    assert_eq!(r.call(&q)["items"][0]["base64"], STANDARD.encode(b"side"));
    r.common_dirs.remove("repo");
    assert_eq!(r.call(&q), denied);
    r.common_dirs.insert("repo".into(), common.clone());
    let pointer = linked.join(".git");
    let original = fs::read(&pointer).unwrap();
    for path in [
        common.join("../.git/worktrees/linked"),
        temp.path().join("other/worktrees/linked"),
    ] {
        fs::write(&pointer, format!("gitdir: {}\n", path.display())).unwrap();
        assert_eq!(r.call(&q), denied);
    }
    fs::write(&pointer, original).unwrap();
    for bad in ["../../..", "/", "../..\nextra", "../../../.git"] {
        fs::write(private.join("commondir"), bad).unwrap();
        assert_eq!(r.call(&q), denied);
    }
    fs::write(private.join("commondir"), common.to_str().unwrap()).unwrap();
    assert_eq!(r.call(&q)["status"], "done");
    for path in [
        pointer,
        private.join("commondir"),
        private.join("HEAD"),
        common.join("worktrees"),
        common.clone(),
        linked.clone(),
    ] {
        let saved = path.with_extension("saved");
        fs::rename(&path, &saved).unwrap();
        symlink(&saved, &path).unwrap();
        assert_eq!(r.call(&req), denied, "{}", path.display());
        fs::remove_file(&path).unwrap();
        fs::rename(saved, path).unwrap();
    }
    fs::write(private.join("gitdir"), "/elsewhere/.git").unwrap();
    assert_eq!(r.call(&req), denied);
}

#[test]
fn linked_within_grant_and_bare_repository() {
    let mut r = Repo::new("sha1");
    let common = r.dir.path().join(".git");
    r.repos.insert("repo".into(), common.clone());
    let commit = r.map(&["b"])["commit"].clone();
    let temp = grant_tempdir();
    let root = temp.path();
    let private = common.join("worktrees/inner");
    fs::create_dir_all(&private).unwrap();
    fs::write(private.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(private.join("commondir"), "../..\n").unwrap();
    fs::write(private.join("gitdir"), root.join(".git").to_str().unwrap()).unwrap();
    fs::rename(common, root.join("db")).unwrap();
    fs::write(root.join(".git"), "gitdir: db/worktrees/inner\n").unwrap();
    r.repos.insert("repo".into(), root.to_owned());
    assert_eq!(r.map(&["b"])["commit"], commit);
}

#[test]
fn interleaved_ranges_keep_request_order() {
    let r = Repo::new("sha1");
    let m = r.map(&["b", "d/a"]);
    let mut q = bundle(&m, &[(1, 1), (1, 1), (2, 1)]);
    q["ranges"][1]["path"] = json!("d/a");
    q["ranges"][1]["oid"] = m["files"][1]["oid"].clone();
    let reply = r.call(&q);
    for (i, byte) in [1, 255, 2].into_iter().enumerate() {
        assert_eq!(reply["items"][i]["base64"], STANDARD.encode([byte]));
    }
}

mod packs;

#[test]
fn cursor_counter_never_wraps() {
    let r = Repo::new("sha1");
    let q = bundle(&r.map(&["b"]), &[(0, 65536); 4]);
    let counter = &r.reader.core.counter;
    counter.store(u64::MAX - 1, Ordering::Relaxed);
    assert!(r.call(&q)["next_cursor"].is_string());
    assert_eq!(r.call(&q)["code"], "limit");
    assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
}

#[test]
fn workspace_eviction_and_retained_bytes() {
    let r = Repo::new("sha1");
    let m = r.map(&["b"]);
    let other = Access {
        workspace_id: "other",
        ..r.access()
    };
    let request = manifest(&["b"]).to_string();
    for _ in 0..20 {
        assert_eq!(
            r.reader.request(&other, request.as_bytes())["status"],
            "done"
        );
    }
    assert_eq!(r.call(&bundle(&m, &[(0, 1)]))["status"], "done");
    let cache = r.reader.core.cache.lock().unwrap();
    assert_eq!(cache.0.len(), 17);
    assert!(cache.0.iter().all(|s| s.charge < 8192));
}

#[test]
fn git_multibyte_ofs_delta_matches_cat_file() {
    let r = Repo::new("sha1");
    let mut data = (0..2048)
        .map(|i| sha256(format!("line {i}").as_bytes()))
        .collect::<String>()
        .into_bytes();
    for i in 0..4 {
        data[i] ^= 1;
        fs::write(r.dir.path().join("b"), &data).unwrap();
        r.git(&["commit", "-qam", "edit"]);
    }
    r.git(&[
        "-c",
        "repack.useDeltaBaseOffset=true",
        "repack",
        "-adf",
        "--threads=1",
    ]);
    let idx = fs::read_dir(r.dir.path().join(".git/objects/pack"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "idx"))
        .unwrap();
    let pack = fs::read(idx.with_extension("pack")).unwrap();
    let mut store = r.access().open("repo").unwrap();
    let mut checked = 0;
    for line in r.git(&["verify-pack", "-v", idx.to_str().unwrap()]).lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() != 7 || fields[1] != "blob" {
            continue;
        }
        let mut pos: usize = fields[4].parse().unwrap();
        if (pack[pos] >> 4) & 7 != 6 {
            continue;
        }
        while pack[pos] & 128 != 0 {
            pos += 1;
        }
        if pack[pos + 1] & 128 == 0 {
            continue;
        }
        let oid = fields[0];
        assert!(!r.object(oid).exists());
        assert_eq!(
            store.blob(oid, MAX_BLOB).unwrap(),
            git_bytes(r.dir.path(), &["cat-file", "blob", oid])
        );
        checked += 1;
    }
    assert!(checked > 0, "no multi-byte OFS_DELTA in Git fixture");
}

pub(super) mod graphs;

#[test]
fn standalone_rejects_positional_request() {
    let r = Repo::new("sha1");
    assert_eq!(
        r.call(&json!(["manifest", "m", "repo", "HEAD", ["b"]]))["code"],
        "invalid"
    );
}

use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn cli_drains_long_frames_and_never_initializes_state() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("unused");
    let mut child = Command::new(env!("CARGO_BIN_EXE_lkjyolo"))
        .env_clear()
        .arg("--state")
        .arg(&state)
        .args([
            "inspect-tree",
            "--owner",
            "alice",
            "--workspace",
            "ws",
            "--repo",
            "demo=/unused",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(&vec![b'a'; 100000]).unwrap();
    input.write_all(b"\n\xff\n{}\n").unwrap();
    input.write_all(br#"{"op":"manifest","request_id":"map","repo":"other","revision":"HEAD","paths":["b"]}"#).unwrap();
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|v| serde_json::from_str(v).unwrap())
        .collect();
    assert_eq!(
        replies,
        ["limit", "invalid", "invalid", "unavailable"]
            .map(|code| json!({"status":"error","code":code}))
    );
    assert!(!state.exists());
}

#[test]
fn cli_binds_common_directory_to_linked_repo() {
    let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let main = dir.path().join("main");
    let linked = dir.path().join("linked");
    std::fs::create_dir(&main).unwrap();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .current_dir(&main)
                .args([
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@example.invalid"
                ])
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(main.join("a"), b"hello").unwrap();
    git(&["add", "a"]);
    git(&["commit", "-qm", "base"]);
    git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        linked.to_str().unwrap(),
    ]);
    for granted in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lkjyolo"));
        cmd.env_clear()
            .args([
                "inspect-tree",
                "--owner",
                "alice",
                "--workspace",
                "ws",
                "--repo",
            ])
            .arg(format!("demo={}", linked.display()));
        if granted {
            cmd.arg("--common-dir")
                .arg(format!("demo={}/.git", main.display()));
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(br#"{"op":"manifest","request_id":"map","repo":"demo","revision":"HEAD","paths":["a"]}"#).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        if granted {
            assert_eq!(reply["files"][0]["size"], 5);
        } else {
            assert_eq!(reply, json!({"status":"error","code":"unavailable"}));
        }
    }
}

#[test]
fn dag_cli_replays_across_processes_and_keeps_journal_separate() {
    let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let root = dir.path();
    let state = root.join("state");
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(root)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=git@example.invalid"
                ])
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(root.join("file"), b"hello").unwrap();
    git(&["add", "file"]);
    git(&["commit", "-qm", "base"]);
    let run = |owner: &str, args: &[&str], q: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_lkjyolo"))
            .env_clear()
            .arg("--state")
            .arg(&state)
            .args([
                "inspect-dag",
                "--owner",
                owner,
                "--workspace",
                "ws",
                "--repo",
            ])
            .arg(format!("demo={}", root.display()))
            .args(args)
            .stdout(Stdio::piped())
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(q.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            out.status.success(),
            v["status"] == "done" || v["status"] == "running",
            "{v}"
        );
        v
    };
    let q=json!({"submission_id":"request1","nodes":[
        {"op":"manifest","id":"list","depends_on":[],"repo":"demo","revision":"HEAD","paths":["file"]},
        {"op":"bundle","id":"read","depends_on":["list"],"manifest":"list","ranges":[{"path":"file","offset":0,"length":5}]}
    ]}).to_string();
    let replies = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6)
            .map(|_| scope.spawn(|| run("alice", &["submit"], &q)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    let receipt = run("alice", &["status", "request1"], "");
    assert_eq!(receipt["status"], "done", "{receipt}");
    assert!(replies.contains(&receipt));
    for r in replies {
        for i in 0..2 {
            if !r["nodes"][i]["cursor"].is_null() {
                assert_eq!(r["nodes"][i], receipt["nodes"][i]);
            }
        }
    }
    std::fs::remove_file(root.join(".git/HEAD")).unwrap();
    assert_eq!(run("alice", &["submit"], &q), receipt);
    assert_eq!(run("alice", &["cancel", "request1"], ""), receipt);
    assert_eq!(
        run("bob", &["cancel", "request1"], "")["code"],
        "unavailable"
    );
    let cursor = receipt["nodes"][1]["cursor"].as_str().unwrap();
    let page = run("alice", &["status", "request1", "--cursor", cursor], "");
    assert_eq!(page["result"]["items"][0]["base64"], "aGVsbG8=");
    assert_eq!(
        run("alice", &["submit"], &q.replace("file", "other"))["code"],
        "conflict"
    );
    assert!(state.join("dag.sqlite3").is_file());
    assert!(!state.join("requests.sqlite3").exists());
}

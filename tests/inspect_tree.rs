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

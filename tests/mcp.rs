use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode},
};
use lkjyolo::{
    files,
    gateway::{self, BackendConfig, Config, Server},
    mcp, util,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    sync::Arc,
};
use tower::ServiceExt;

const TOKEN: &str = "integration-test-only-token-0123456789012345";
fn server(dir: &tempfile::TempDir) -> Arc<Server> {
    let token = dir.path().join("token");
    fs::write(&token, TOKEN).unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    Arc::new(
        Server::new(Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            public_origin: "http://localhost".into(),
            permit_limit: 16,
            inspection: None,
            backend: BackendConfig::Local {
                state: dir.path().join("state"),
                token_file: token,
            },
        })
        .unwrap(),
    )
}
fn request(value: Value, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/lkjyolo/mcp")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    builder.body(Body::from(value.to_string())).unwrap()
}
fn rpc(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
}
async fn decode(response: axum::response::Response) -> Value {
    serde_json::from_slice(
        &to_bytes(response.into_body(), 3 * 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap()
}

#[test]
fn http_auth_origin_protocol_and_no_notification_execution() {
    let dir = tempfile::tempdir().unwrap();
    let app = gateway::router(server(&dir));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for token in [None,Some("wrong")] {
            let response=app.clone().oneshot(request(rpc("tools/list",json!({})),token)).await.unwrap();
            assert_eq!(response.status(),StatusCode::UNAUTHORIZED);
            assert!(response.headers().contains_key("www-authenticate"));
        }
        let mut req=request(rpc("tools/list",json!({})),Some(TOKEN));
        req.headers_mut().insert("origin","https://evil.example".parse().unwrap());
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(),StatusCode::FORBIDDEN);
        let response=app.clone().oneshot(request(rpc("initialize",json!({"protocolVersion":"2025-06-18"})),Some(TOKEN))).await.unwrap();
        let value=decode(response).await;
        assert_eq!(value["result"]["protocolVersion"],"2025-06-18");
        let response=app.clone().oneshot(request(rpc("tools/list",json!({})),Some(TOKEN))).await.unwrap();
        let value=decode(response).await;
        let tools=value["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(),6);
        assert!(tools.iter().all(|tool| tool["name"] != "inspect_dag"));
        assert_eq!(tools[0]["annotations"]["readOnlyHint"],false);
        let mutation=json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"exec_command","arguments":{"request_id":"should-not-run","cmd":"touch /tmp/should-not-run"}}});
        assert_eq!(app.clone().oneshot(request(mutation,Some(TOKEN))).await.unwrap().status(),StatusCode::BAD_REQUEST);
        assert!(!dir.path().join("state").exists());
        let mut req=request(rpc("tools/list",json!({})),Some(TOKEN));
        req.headers_mut().insert("mcp-protocol-version","2099-01-01".parse().unwrap());
        let response=app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(),StatusCode::BAD_REQUEST);
        assert_eq!(decode(response).await["error"]["code"],-32022);
        let response=app.oneshot(Request::builder().uri("/lkjyolo/mcp").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(),StatusCode::METHOD_NOT_ALLOWED);
    });
}

#[test]
fn modern_headers_are_bound_to_request_body() {
    let mut headers = HeaderMap::new();
    headers.insert("mcp-protocol-version", "2026-07-28".parse().unwrap());
    headers.insert("mcp-method", "tools/call".parse().unwrap());
    headers.insert("mcp-name", "read_file".parse().unwrap());
    let mut request = rpc(
        "tools/call",
        json!({"name":"read_file","_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"test","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}}),
    );
    assert_eq!(
        gateway::validate_protocol(&headers, &request).unwrap(),
        "2026-07-28"
    );
    request["params"]["name"] = json!("exec_command");
    assert!(gateway::validate_protocol(&headers, &request).is_err());
    headers.remove("mcp-protocol-version");
    assert!(gateway::validate_protocol(&headers, &request).is_err());
}

#[test]
fn strict_arguments_and_bounded_shell_payload() {
    assert!(mcp::validate("coder_delete_workspace", &json!({})).is_err());
    assert!(
        mcp::validate(
            "exec_command",
            &json!({"request_id":"valid","cmd":"true","extra":true})
        )
        .is_err()
    );
    assert!(mcp::validate("exec_command", &json!({"request_id":"../bad","cmd":"true"})).is_err());
    assert!(
        mcp::validate(
            "exec_command",
            &json!({"request_id":"valid","cmd":"x".repeat(65536)})
        )
        .is_err()
    );
    assert!(
        mcp::validate(
            "write_stdin",
            &json!({"request_id":"valid","session_id":"coral-newt","chars":"x","wait_seconds":15})
        )
        .is_err()
    );
    assert!(mcp::validate("apply_patch",&json!({"request_id":"valid","changes":[{"path":"/tmp/x","before_sha256":"a".repeat(64)}]})).is_err());
    assert!(
        mcp::validate(
            "exec_command",
            &json!({"request_id":"valid","cmd":"printf '%s' \"$(date)\"","workdir":"/tmp"})
        )
        .is_ok()
    );
}

#[test]
fn guarded_edits_preflight_batch_and_reject_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    fs::write(&a, "old").unwrap();
    fs::set_permissions(&a, fs::Permissions::from_mode(0o755)).unwrap();
    let change = |path: &std::path::Path, hash: &str, content: Value| json!({"path":path,"before_sha256":hash,"content":content});
    let mut dispatched = false;
    let wrong = json!({"changes":[change(&a,&util::sha256(b"old"),json!("new")),change(&b,&"a".repeat(64),json!("new"))]});
    assert!(files::apply(dir.path(), &wrong, &mut dispatched).is_err());
    assert!(!dispatched);
    assert_eq!(fs::read_to_string(&a).unwrap(), "old");
    let valid = json!({"changes":[change(&a,&util::sha256(b"old"),json!("new")),change(&b,"absent",json!("created"))]});
    files::apply(dir.path(), &valid, &mut dispatched).unwrap();
    assert!(dispatched);
    assert_eq!(fs::read_to_string(&a).unwrap(), "new");
    assert_eq!(
        fs::metadata(&a).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(files::apply(dir.path(), &valid, &mut false).is_err());
    let link = dir.path().join("link");
    symlink(&a, &link).unwrap();
    assert!(
        files::apply(
            dir.path(),
            &json!({"changes":[change(&link,&util::sha256(b"new"),json!("oops"))]}),
            &mut false
        )
        .is_err()
    );
    files::apply(
        dir.path(),
        &json!({"changes":[change(&b,&util::sha256(b"created"),Value::Null)]}),
        &mut false,
    )
    .unwrap();
    assert!(!b.exists());
}

#[test]
fn file_reads_ranges_binary_hash_and_directory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, b"abc\xffdef").unwrap();
    let read = files::read(files::ReadArgs {
        path: path.clone(),
        offset: 2,
        limit: 3,
    })
    .unwrap();
    assert_eq!(read["base64"], "Y/9k");
    assert_eq!(read["next_offset"], 5);
    assert_eq!(read["sha256"], util::sha256(b"abc\xffdef"));
    let directory = files::read(files::ReadArgs {
        path: dir.path().to_path_buf(),
        offset: 0,
        limit: 100,
    })
    .unwrap();
    assert_eq!(directory["entries"].as_array().unwrap().len(), 1);
}

// macOS file systems refuse names that are not UTF-8.
#[cfg(target_os = "linux")]
#[test]
fn files_behind_a_link_to_a_non_utf8_directory_are_readable_and_editable() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    let link = dir.path().join("link");
    std::fs::create_dir(&real).unwrap();
    symlink(&real, &link).unwrap();
    let file = link.join("a.txt");
    let change = |before: String, content: Value| json!({"changes":[{"path":file,"before_sha256":before,"content":content}]});
    let edit = |value: Value| files::apply(dir.path(), &value, &mut false).unwrap();
    let read = |path: &std::path::Path| {
        files::read(files::ReadArgs {
            path: path.into(),
            offset: 0,
            limit: 100,
        })
        .unwrap()
    };
    let made = edit(change("absent".into(), json!("new")));
    assert_eq!(made["changed"][0]["path"], json!(file));
    let page = read(&file);
    assert_eq!(page["text"], "new");
    assert_eq!(page["path"], json!(file));
    assert_eq!(read(&link)["path"], json!(link));
    let hash = page["sha256"].as_str().unwrap().to_owned();
    let gone = edit(change(hash, Value::Null));
    assert_eq!(gone["changed"][0]["path"], json!(file));
    assert!(!real.join("a.txt").exists());
}

#[test]
fn text_pages_do_not_split_characters_or_lose_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ja.txt");
    let text = format!("a{}", "あ".repeat(12000));
    fs::write(&path, &text).unwrap();
    let (mut offset, mut joined) = (0, String::new());
    loop {
        let page = mcp::call(
            dir.path(),
            "read_file",
            json!({"path":path,"offset":offset}),
        )
        .unwrap();
        joined.push_str(page["text"].as_str().expect("UTF-8 file returned as text"));
        offset = page["next_offset"].as_u64().unwrap();
        if page["eof"] == true {
            break;
        }
    }
    assert_eq!(joined, text);
    // A page smaller than one character must still make progress.
    let page = mcp::call(
        dir.path(),
        "read_file",
        json!({"path":path,"offset":1,"limit":2}),
    )
    .unwrap();
    assert_eq!(page["base64"], "44E=");
    assert_eq!(page["next_offset"], 3);
}

#[cfg(target_os = "linux")]
#[test]
fn operations_that_never_started_are_errors_not_unknown() {
    use lkjyolo::{engine::Settings, journal::Journal, runtime};
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    util::write_json(
        &dir.path().join("settings.json"),
        &Settings {
            version: 1,
            engine: "/no-engine-needed".into(),
            engine_sha256: String::new(),
            workspace: dir.path().to_owned(),
            environment: [("PATH".into(), "/usr/bin:/bin".into())].into(),
        },
    )
    .unwrap();
    let journal = Journal::new(dir.path()).unwrap();
    let ok = dir.path().join("ok");
    let new = |path: &std::path::Path| json!({"path":path,"before_sha256":"absent","content":"x"});
    // /proc refuses new files and a NUL refuses exec, even when run as root.
    let refused = new(std::path::Path::new("/proc/self/lkjyolo-new"));
    for (id, tool, args, status) in [
        (
            "patch",
            "apply_patch",
            json!({"changes":[refused]}),
            "error",
        ),
        ("exec", "exec_command", json!({"cmd":"true \0"}), "error"),
        // One applied change keeps the batch uncertain.
        (
            "partial",
            "apply_patch",
            json!({"changes":[new(&ok),refused]}),
            "unknown",
        ),
    ] {
        journal.prepare(id, tool, &args).unwrap();
        runtime::run_worker(dir.path(), id).unwrap();
        let receipt = journal.get(id).unwrap().receipt().unwrap();
        assert_eq!(receipt["status"], status, "{receipt}");
        assert_eq!(
            receipt["result"]["execution_may_have_started"],
            status == "unknown"
        );
    }
    assert!(ok.exists());
}

#[test]
fn config_json_decodes_coder_backend() {
    let config:Config=serde_json::from_value(json!({"listen":"127.0.0.1:8787","public_origin":"https://coder.example.com","backend":"coder","owner_id":"owner-id","workspace":"owner/workspace"})).unwrap();
    assert!(Server::new(config).is_ok());
}

#[tokio::test]
async fn missing_accept_header_explains_itself_instead_of_an_empty_406() {
    let dir = tempfile::tempdir().unwrap();
    let app = gateway::router(server(&dir));
    let mut req = request(rpc("ping", json!({})), Some(TOKEN));
    req.headers_mut().remove("accept");
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
    let body = decode(response).await;
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("text/event-stream")
    );
}

#[test]
fn write_stdin_wait_schema_matches_validation_and_cli() {
    use clap::Parser;
    use lkjyolo::cli::Cli;
    let inventory = mcp::contract(&mcp::tools());
    let props = &inventory["inventory"]["tools"]["write_stdin"]["properties"];
    assert!(props.get("yield_time_ms").is_none());
    assert_eq!(props["wait_seconds"]["default"], 0);
    let waits = props["wait_seconds"]["enum"].as_array().unwrap();
    for seconds in 0..=41 {
        let expected = seconds == 0 || (15..=35).contains(&seconds);
        assert_eq!(waits.contains(&json!(seconds)), expected);
        for chars in ["", "x"] {
            let args = json!({"session_id":"red-fox","chars":chars,"wait_seconds":seconds});
            assert_eq!(
                mcp::validate("write_stdin", &args).is_ok(),
                expected && (seconds == 0 || chars.is_empty())
            );
        }
        assert_eq!(
            Cli::try_parse_from([
                "lkjyolo",
                "wait",
                "--seconds",
                &seconds.to_string(),
                "red-fox"
            ])
            .is_ok(),
            expected
        );
    }
    assert!(Cli::try_parse_from(["lkjyolo", "poll", "red-fox"]).is_ok());
}

#[test]
fn capability_mode_cannot_fall_through_to_history() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("unused");
    for invalid in [
        json!({"mode":null}),
        json!({"mode":"other"}),
        json!({"mode":"capabilities","limit":20}),
        json!({"mode":"capabilities","request_id":"private"}),
        json!({"mode":"capabilities","expected_fingerprint":null}),
        json!({"mode":"capabilities","expected_fingerprint":"A".repeat(64)}),
        json!({"expected_fingerprint":"0".repeat(64)}),
    ] {
        assert!(mcp::call(&state, "get_result", invalid).is_err());
    }
    let probe = mcp::call(&state, "get_result", json!({"mode":"capabilities"})).unwrap();
    assert_eq!(probe["compatibility"], "unchecked");
    assert!(!state.exists());
}

#[test]
fn authenticated_discovery_distinguishes_filtered_and_stale_offers() {
    let dir = tempfile::tempdir().unwrap();
    let app = gateway::router(server(&dir));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let health = || async {
            decode(
                app.clone()
                    .oneshot(
                        Request::builder()
                            .uri("/lkjyolo/healthz")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap(),
            )
            .await
        };
        let call = |method, params| {
            app.clone()
                .oneshot(request(rpc(method, params), Some(TOKEN)))
        };
        let before = health().await;
        assert!(before["process_started_unix"].as_u64().unwrap() > 0);
        assert_eq!(before["stages"]["auth_ok"], 0);
        let probe = json!({"name":"get_result","arguments":{"mode":"capabilities"}});
        let denied = app
            .clone()
            .oneshot(request(rpc("tools/call", probe.clone()), Some("wrong")))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(health().await["stages"]["dispatch"], 0);

        call("server/discover", json!({})).await.unwrap();
        let list = decode(call("tools/list", json!({})).await.unwrap()).await;
        let tools = &list["result"]["tools"];
        let current = mcp::contract(tools);
        assert_eq!(
            current["inventory"]["protocol_versions"],
            json!(mcp::VERSIONS)
        );
        let full = mcp::tools();
        assert_eq!(tools.as_array().unwrap(), &full.as_array().unwrap()[..6]);
        assert_ne!(mcp::contract(&full)["fingerprint"], current["fingerprint"]);
        let mut reordered = tools.clone();
        reordered[0]["inputSchema"]["properties"]["cmd"]["description"] = json!("new wording");
        reordered.as_array_mut().unwrap().reverse();
        assert_eq!(mcp::contract(&reordered), current);
        let mut filtered = tools.clone();
        filtered
            .as_array_mut()
            .unwrap()
            .retain(|t| t["name"] != "list_sessions");
        let mut stale = tools.clone();
        stale[0]["inputSchema"]["required"] = json!(["cmd", "request_id"]);
        let mut obsolete_wait = tools.clone();
        obsolete_wait[1]["inputSchema"]["properties"]["wait_seconds"] =
            json!({"type":"integer","minimum":0,"maximum":35});
        for (offered, expected) in [
            (tools, "match"),
            (&filtered, "mismatch"),
            (&stale, "mismatch"),
            (&obsolete_wait, "mismatch"),
        ] {
            let mut params = probe.clone();
            params["arguments"]["expected_fingerprint"] =
                mcp::contract(offered)["fingerprint"].clone();
            let result = decode(call("tools/call", params).await.unwrap()).await;
            assert_eq!(
                result["result"]["structuredContent"],
                json!({
                    "fingerprint":current["fingerprint"],"compatibility":expected,
                    "server_version":lkjyolo::VERSION,"workspace_version":lkjyolo::VERSION
                })
            );
        }
        assert!(!dir.path().join("state").exists());
        let after = health().await;
        assert_eq!(
            after["process_started_unix"],
            before["process_started_unix"]
        );
        assert_eq!(
            after["stages"],
            json!({"auth_ok":6,"auth_denied":1,"auth_error":0,"coder_posts":0,"coder_429":0,
            "discovery":1,"list_tools":1,"dispatch":4,"receipt_success":4})
        );
        assert!(!after.to_string().contains(TOKEN));
    });
}

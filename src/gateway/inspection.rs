//! Gateway-local reads from explicit mounts. This path never constructs a
//! workspace command, starts an agent, bootstraps a CLI or opens its journal.
use super::*;
use crate::inspect_tree::dag::{Action, InspectionConfig, Service};
use tokio::sync::Semaphore;

pub(super) struct Inspection {
    service: Service,
    pub(super) ingress: Semaphore,
    submit: Arc<Semaphore>,
    controls: Arc<Semaphore>,
}

fn required_fds(limit: usize) -> libc::rlim_t {
    // Six readers with up to 25 descriptors each, SQLite, control and lease
    // descriptors, runtime headroom and two sockets per authenticated call.
    (512 + 2 * limit) as libc::rlim_t
}

fn headroom(limit: usize) -> Result<()> {
    let needed = required_fds(limit);
    let mut r = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: r is valid for the duration of both syscalls.
    ensure!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) } == 0,
        "Cannot read RLIMIT_NOFILE"
    );
    if r.rlim_cur < needed {
        let old = r.rlim_cur;
        r.rlim_cur = needed;
        ensure!(
            needed <= r.rlim_max && unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &r) } == 0,
            "Inspection needs RLIMIT_NOFILE >= {needed} (soft limit {old})"
        );
        eprintln!("lkjyolo: raised soft RLIMIT_NOFILE from {old} to {needed} for inspection");
    }
    Ok(())
}

impl Inspection {
    pub(super) fn new(config: InspectionConfig, limit: usize, local: bool) -> Result<Self> {
        ensure!(limit >= 2, "Inspection needs at least two gateway permits");
        headroom(limit)?;
        Ok(Self {
            service: Service::new(config, local)?,
            ingress: Semaphore::new(limit),
            submit: Arc::new(Semaphore::new(2)),
            controls: Arc::new(Semaphore::new(4)),
        })
    }
}

// Admission only. Borrow unescaped strings and skip unrelated fields (including
// entire node arrays) without constructing a JSON tree before authentication.
pub(super) fn is_control(bytes: &[u8]) -> bool {
    use crate::inspect_tree::MapObject;
    use std::borrow::Cow;

    #[derive(Deserialize)]
    struct Probe<'a> {
        #[serde(borrow)]
        method: Cow<'a, str>,
        #[serde(borrow)]
        params: MapObject<Params<'a>>,
    }
    #[derive(Deserialize)]
    struct Params<'a> {
        #[serde(borrow)]
        name: Cow<'a, str>,
        #[serde(borrow)]
        arguments: MapObject<Arguments<'a>>,
    }
    #[derive(Deserialize)]
    struct Arguments<'a> {
        #[serde(borrow)]
        op: Cow<'a, str>,
    }

    let Ok(MapObject(req)) = serde_json::from_slice::<MapObject<Probe>>(bytes) else {
        return false;
    };
    let MapObject(params) = req.params;
    let MapObject(args) = params.arguments;
    req.method == "tools/call"
        && params.name == "inspect_dag"
        && matches!(args.op.as_ref(), "status" | "cancel")
}

// Parse the original wire document again with typed visitors. Value alone
// would silently discard duplicate keys before computing the graph digest.
#[derive(Deserialize)]
struct Envelope {
    params: Parameters,
}
#[derive(Deserialize)]
struct Parameters {
    arguments: Action,
}

pub(super) fn parse(bytes: &[u8]) -> Option<Action> {
    serde_json::from_slice::<Envelope>(bytes)
        .ok()
        .map(|e| e.params.arguments)
}

impl Server {
    fn verify_inspection(&self, bearer: &str, identity: &Identity, workspace: &str) -> Result<()> {
        if let Backend::Coder {
            client,
            upstream,
            routing,
            ..
        } = &self.backend
        {
            if let Routing::Owned(_) = routing {
                let selected = owned_workspace(client, upstream, bearer, identity, routing)?;
                ensure!(workspace == selected, "Inspection workspace mismatch");
            } else if let Routing::Single {
                workspace: route,
                owner_id,
            } = routing
            {
                ensure!(identity.id == *owner_id, "Owner mismatch");
                let body = checked_workspace(client, upstream, bearer, identity, workspace)?;
                ensure!(
                    body["name"].as_str() == route.split_once('/').map(|(_, name)| name),
                    "Inspection route mismatch"
                );
            }
        }
        Ok(())
    }

    pub(super) async fn inspect(
        self: &Arc<Self>,
        bearer: String,
        identity: Identity,
        action: Action,
        permit: Permit,
    ) -> Value {
        let unavailable = || json!({"status":"error","code":"unavailable"});
        let Some(inspection) = &self.inspection else {
            return unavailable();
        };
        let pool = if action.control() {
            &inspection.controls
        } else {
            &inspection.submit
        };
        // No unbounded queue of blocking tasks. The task owns both charges
        // through a timeout, and passes the global charge to a new worker.
        let Ok(slot) = pool.clone().try_acquire_owned() else {
            return json!({"status":"error","code":"limit","retryable":true});
        };
        let server = self.clone();
        let job = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let stages = &server.admission.stages;
            stages.dispatch.fetch_add(1, Relaxed);
            let service = &server.inspection.as_ref().unwrap().service;
            let Some(workspace) = service.workspace(&identity.id) else {
                return unavailable();
            };
            if server
                .verify_inspection(&bearer, &identity, workspace)
                .is_err()
            {
                return unavailable();
            }
            let value = service.call(&identity.id, action, permit);
            if matches!(value["status"].as_str(), Some("done" | "cancelled")) {
                stages.receipt_success.fetch_add(1, Relaxed);
            }
            value
        });
        match tokio::time::timeout(Duration::from_secs(2), job).await {
            Ok(Ok(reply)) => reply,
            _ => json!({"status":"error","code":"storage_busy","retryable":true}),
        }
    }
}

#[cfg(test)]
#[test]
fn descriptor_budget_leaves_headroom_at_maximum_admission() {
    assert!(required_fds(2) > 256);
    assert_eq!(required_fds(MAX_PERMIT_LIMIT), 1024);
}

#[test]
fn control_probe_skips_deep_fields_and_requires_objects() {
    let extra = format!("{}0{}", "[".repeat(256), "]".repeat(256));
    let status = format!(
        r#"{{"method":"tools/call","params":{{"name":"inspect_dag","arguments":{{"extra":{extra},"op":"status","submission_id":"s"}}}}}}"#
    );
    assert!(serde_json::from_str::<Value>(&status).is_err());
    assert!(is_control(status.as_bytes()));

    for positional in [
        r#"["tools/call",{"name":"inspect_dag","arguments":{"op":"status"}}]"#,
        r#"{"method":"tools/call","params":["inspect_dag",{"op":"status"}]}"#,
        r#"{"method":"tools/call","params":{"name":"inspect_dag","arguments":["status"]}}"#,
    ] {
        assert!(!is_control(positional.as_bytes()), "{positional}");
    }
}

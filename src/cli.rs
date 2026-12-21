use crate::{engine, journal::Journal, package, runtime, util::*};
use anyhow::{Result, ensure};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Persistent native execution through authenticated Coder"
)]
pub struct Cli {
    #[arg(long, env = "LKJYOLO_STATE", global = true)]
    pub state: Option<PathBuf>,
    #[command(subcommand)]
    pub action: Action,
}

#[derive(Args, Debug)]
pub struct RequestOptions {
    #[arg(long)]
    pub request_id: Option<String>,
    #[arg(long, default_value_t=45, value_parser=clap::value_parser!(u64).range(0..=45))]
    pub client_wait: u64,
    /// Native pipes share four raw bytes per token, reserving half each and lending unused bytes
    #[arg(long, default_value_t=4000, value_parser=clap::value_parser!(u32).range(1..=32768))]
    pub max_output_tokens: u32,
}

#[derive(Args, Debug)]
pub struct SessionOptions {
    #[command(flatten)]
    pub request: RequestOptions,
    pub session_id: String,
}

#[derive(Args, Debug)]
pub struct InspectOptions {
    #[arg(long)]
    owner: String,
    #[arg(long)]
    workspace: String,
    #[arg(long, required = true, value_name = "NAME=/absolute/path")]
    repo: Vec<String>,
    /// Exact shared Git directory granted to a linked worktree.
    #[arg(long, value_name = "NAME=/absolute/path")]
    common_dir: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum DagCommand {
    /// Read one JSON graph from stdin.
    Submit,
    Status {
        submission_id: String,
        #[arg(long)]
        cursor: Option<String>,
    },
    Cancel {
        submission_id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum Action {
    /// Offline JSONL reads of committed Git objects. Uncommitted edits are excluded.
    InspectTree(InspectOptions),
    /// Offline, durable read-only inspection graphs.
    InspectDag {
        #[command(flatten)]
        access: InspectOptions,
        #[command(subcommand)]
        command: DagCommand,
    },
    /// Serve the authenticated Streamable HTTP MCP
    Serve {
        #[arg(long)]
        config: PathBuf,
    },
    /// Workspace-side JSON transport for the authenticated gateway
    McpCall {
        #[arg(long)]
        json_base64: String,
    },
    /// Configure the pinned engine without interrupting active work
    Setup {
        #[arg(long)]
        engine: PathBuf,
        #[arg(long)]
        workspace: PathBuf,
        #[arg(long)]
        sha256: Option<String>,
    },
    /// Install this native binary and the pinned engine in ~/.local
    Install {
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Build the lkjyolo plugin ZIP without Python
    PackagePlugin {
        #[arg(long, default_value = "plugins/lkjyolo")]
        source: PathBuf,
        #[arg(long, default_value = "dist")]
        output: PathBuf,
        /// Omit private App bindings for distribution to other accounts
        #[arg(long)]
        portable: bool,
        /// Set another deployment's HTTPS MCP URL in the portable package
        #[arg(long, requires = "portable")]
        endpoint: Option<String>,
    },
    Doctor,
    Tools,
    Exec {
        #[command(flatten)]
        request: RequestOptions,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        tty: bool,
        #[arg(long, default_value_t=1000, value_parser=clap::value_parser!(u64).range(10..=10000))]
        yield_ms: u64,
        /// Native command deadline in milliseconds; omitted means no deadline
        #[arg(long, conflicts_with = "tty", value_parser=clap::value_parser!(u64).range(1..=604800000))]
        timeout_ms: Option<u64>,
        command: String,
    },
    Start {
        #[command(flatten)]
        request: RequestOptions,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        pipe: bool,
        command: Option<String>,
    },
    Input {
        #[command(flatten)]
        session: SessionOptions,
        chars: String,
    },
    Poll(SessionOptions),
    Interrupt(SessionOptions),
    /// Wait 15..35 seconds with no input, or use 0 to poll immediately.
    Wait {
        #[command(flatten)]
        session: SessionOptions,
        #[arg(long,default_value_t=35,value_parser=parse_wait)]
        seconds: u64,
    },
    Call {
        tool: String,
        #[arg(long)]
        json: String,
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long,default_value_t=45,value_parser=clap::value_parser!(u64).range(0..=45))]
        client_wait: u64,
    },
    Result {
        request_id: String,
        #[arg(long,default_value_t=0,value_parser=clap::value_parser!(u64).range(0..=45))]
        wait: u64,
    },
    Requests {
        #[arg(long,default_value_t=30,value_parser=clap::value_parser!(u32).range(1..=1000))]
        limit: u32,
    },
    Sessions,
    Log {
        path: PathBuf,
        #[arg(long,default_value_t=0,value_parser=clap::value_parser!(u64).range(0..=i64::MAX as u64))]
        offset: u64,
        #[arg(long,default_value_t=16384,value_parser=clap::value_parser!(u64).range(1..=1048576))]
        limit: u64,
    },
    #[command(name = "_worker", hide = true)]
    Worker {
        request_id: String,
    },
}

fn parse_wait(value: &str) -> Result<u64, &'static str> {
    match value.parse::<u64>() {
        Ok(seconds @ (0 | 15..=35)) => Ok(seconds),
        _ => Err("expected 0 or 15..35 seconds"),
    }
}

pub fn decode_json(argument: &str) -> Result<Value> {
    let data = if argument == "-" {
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input)?;
        input
    } else if let Some(path) = argument.strip_prefix('@') {
        fs::read_to_string(path)?
    } else {
        argument.to_owned()
    };
    let value: Value = serde_json::from_str(&data)?;
    ensure!(value.is_object(), "Arguments must be a JSON object");
    Ok(value)
}

fn request(state: &Path, tool: &str, mut value: Value, options: &RequestOptions) -> Result<Value> {
    value["max_output_tokens"] = json!(options.max_output_tokens);
    runtime::submit(
        state,
        tool,
        &value,
        options.request_id.as_deref(),
        options.client_wait,
    )
}

pub fn dispatch(cli: Cli) -> Result<Option<Value>> {
    if let Action::Serve { config } = &cli.action {
        crate::gateway::serve(serde_json::from_slice(&fs::read(config)?)?)?;
        return Ok(None);
    }
    if let Action::InspectTree(options) = &cli.action {
        crate::inspect_tree::serve(
            &options.owner,
            &options.workspace,
            &options.repo,
            &options.common_dir,
        )?;
        return Ok(None);
    }
    let state = match cli.state {
        Some(path) => absolute(&path)?,
        None => home()?.join(".local/state/lkjyolo"),
    };
    let value = match cli.action {
        Action::Serve { .. } | Action::InspectTree(_) => unreachable!(),
        Action::InspectDag { access, command } => {
            use crate::inspect_tree::{Access, INPUT, Inspector, dag, parse_mappings};
            let repos = parse_mappings(&access.repo)?;
            let common_dirs = parse_mappings(&access.common_dir)?;
            ensure!(
                common_dirs.keys().all(|k| repos.contains_key(k)),
                "Unknown common directory alias"
            );
            let auth = Access {
                owner_id: &access.owner,
                workspace_id: &access.workspace,
                grant_generation: 0,
                repos: &repos,
                common_dirs: &common_dirs,
            };
            match command {
                DagCommand::Submit => {
                    let mut input = Vec::new();
                    std::io::stdin()
                        .take(INPUT as u64 + 1)
                        .read_to_end(&mut input)?;
                    Inspector::new()?.submit(&state, &auth, &input).wait()
                }
                DagCommand::Status {
                    submission_id,
                    cursor,
                } => dag::status(&state, &auth, &submission_id, cursor.as_deref()),
                DagCommand::Cancel { submission_id } => dag::cancel(&state, &auth, &submission_id),
            }
        }
        Action::McpCall { json_base64 } => {
            use base64::Engine as _;
            ensure!(json_base64.len() <= 3 * 1024 * 1024, "Payload too large");
            let bytes = base64::engine::general_purpose::STANDARD.decode(json_base64)?;
            let value: Value = serde_json::from_slice(&bytes)?;
            let name = value["name"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Tool name required"))?;
            let mut response = crate::mcp::call(
                &state,
                name,
                value.get("arguments").cloned().unwrap_or(json!({})),
            )?;
            // Transport metadata is opt-in so older gateways see unchanged results.
            if value["include_version"] == true {
                response["_workspace_version"] = json!(crate::VERSION);
            }
            response
        }
        Action::Setup {
            engine,
            workspace,
            sha256,
        } => engine::setup(&state, &engine, &workspace, sha256.as_deref())?,
        Action::Install { workspace } => {
            package::install(&state, &workspace.unwrap_or(home()?.join("workspace")))?
        }
        Action::PackagePlugin {
            source,
            output,
            portable,
            endpoint,
        } => package::plugin_zip_options(&source, &output, portable, endpoint.as_deref())?,
        Action::Doctor => runtime::doctor(&state)?,
        Action::Tools => {
            let tools = crate::mcp::tools();
            json!({"tools":tools, "contract":crate::mcp::contract(&tools)})
        }
        Action::Exec {
            request: options,
            cwd,
            tty,
            yield_ms,
            timeout_ms,
            command,
        } => {
            let mut value = json!({"cmd":command,"tty":tty,"yield_time_ms":yield_ms});
            if let Some(cwd) = cwd {
                value["workdir"] = json!(cwd);
            }
            if let Some(ms) = timeout_ms {
                value["timeout_ms"] = json!(ms);
            }
            request(&state, "exec_command", value, &options)?
        }
        Action::Start {
            request: options,
            cwd,
            pipe,
            command,
        } => {
            let mut value = json!({"tty":!pipe});
            if let Some(cwd) = cwd {
                value["workdir"] = json!(cwd);
            }
            if let Some(command) = command {
                value["cmd"] = json!(command);
            }
            request(&state, "start_session", value, &options)?
        }
        Action::Input { session, chars } => request(
            &state,
            "write_stdin",
            json!({"session_id":session.session_id,"chars":chars}),
            &session.request,
        )?,
        Action::Poll(session)
        | Action::Wait {
            session,
            seconds: 0,
        } => request(
            &state,
            "write_stdin",
            json!({"session_id":session.session_id,"chars":""}),
            &session.request,
        )?,
        Action::Interrupt(session) => request(
            &state,
            "write_stdin",
            json!({"session_id":session.session_id,"chars":"\u{3}"}),
            &session.request,
        )?,
        Action::Wait { session, seconds } => request(
            &state,
            "wait_for_exit",
            json!({"session_id":session.session_id,"wait_seconds":seconds}),
            &session.request,
        )?,
        Action::Call {
            tool,
            json,
            request_id,
            client_wait,
        } => {
            let mut args = decode_json(&json)?;
            // Convert explicit waits to the same engine methods used by the
            // dedicated poll and wait commands, including on PTYs.
            let method = if matches!(tool.as_str(), "wait_for_exit" | "write_stdin")
                && let Some(wait) = args.get("wait_seconds")
            {
                match wait.as_u64() {
                    Some(0) => {
                        args.as_object_mut().unwrap().remove("wait_seconds");
                        args.as_object_mut()
                            .unwrap()
                            .entry("chars")
                            .or_insert(json!(""));
                        "write_stdin"
                    }
                    Some(15..=35) if args.get("chars").is_none_or(|c| c == "") => {
                        args.as_object_mut().unwrap().remove("chars");
                        "wait_for_exit"
                    }
                    _ => anyhow::bail!("wait_seconds must be 0, or 15..35 with empty chars"),
                }
            } else {
                &tool
            };
            runtime::submit(&state, method, &args, request_id.as_deref(), client_wait)?
        }
        Action::Result { request_id, wait } => runtime::collect(&state, &request_id, wait)?,
        Action::Requests { limit } => {
            let journal = Journal::new(&state)?;
            let mut results = Vec::new();
            for row in journal.rows(limit as usize)? {
                let mut value = journal.reconcile(row)?.receipt()?;
                value.as_object_mut().unwrap().remove("result");
                results.push(value);
            }
            json!({"requests":results})
        }
        Action::Sessions => runtime::sessions(&state)?,
        Action::Log {
            path,
            offset,
            limit,
        } => runtime::read_log(&state, &path, offset, limit)?,
        Action::Worker { request_id } => {
            runtime::run_worker(&state, &request_id)?;
            return Ok(None);
        }
    };
    Ok(Some(value))
}

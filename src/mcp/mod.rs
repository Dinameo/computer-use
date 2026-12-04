//! Stdio MCP server. Every leaf CLI command is one tool, and every call runs that command through the CLI.

mod call;
mod calls;
mod catalog;
mod phase1_tools;

use clap::{ArgAction, ArgMatches, Command, CommandFactory, parser::ValueSource};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;

use crate::cli::Cli;

const MODERN_VERSION: &str = "2026-07-28";
const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const PROTOCOL_VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
const SERVER_INFO_META: &str = "io.modelcontextprotocol/serverInfo";
const TOOLS_TTL_MS: u64 = 86_400_000;
const MAX_CONCURRENT_CALLS: usize = 8;
const MAX_QUEUED_CALLS: usize = 64;
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const INSTRUCTIONS: &str = "\
agent-desktop reads native accessibility trees and operates desktop apps. Each tool runs the \
agent-desktop CLI command of the same name and returns its JSON envelope: ok with data, or ok \
false with error; a call rejected before the command runs returns plain text. desktop_sandbox_exec \
is the exception: its text is the guest command's own stdout, empty included, and isError follows \
the guest's exit status. Read \
desktop_skills_get with name \"desktop\" first for the observe-act loop, and with name \
\"platform\" for what differs on this OS. The skills use CLI syntax: `agent-desktop snapshot \
--app Finder` is desktop_snapshot with {\"app\": \"Finder\"}, and the input schema replaces \
--help. Global flags (--session, --agent-id, --headed, --wait-for, --trace) are fixed \
by how this server was started and cannot be passed per call; desktop_sandbox_exec gets none of \
them, so put the guest command's flags in its args. Refs such as @s8f3k2p9:e1 come from \
desktop_snapshot and go stale when the UI changes: on STALE_REF or AMBIGUOUS_TARGET, snapshot \
again. Repeat an action only when its disposition.retry is \"safe\".";

/// The `mcp` subcommand; it lives outside `Commands` because it serves commands rather than being one.
pub(crate) fn command() -> Command {
    Command::new("mcp").about(
        "Serve every command as an MCP tool over stdio; global flags given here apply to every call",
    )
}

/// Serves MCP over stdin and stdout until stdin closes, then finishes all queued and running tool calls.
/// Up to `MAX_CONCURRENT_CALLS` calls run concurrently on persistent worker threads (keeping thread-local UIA/COM
/// state warm), and up to `MAX_QUEUED_CALLS` wait in a FIFO queue; a message longer than `MAX_MESSAGE_BYTES` is refused unread.
pub(crate) fn serve(matches: &ArgMatches) -> ExitCode {
    phase1_tools::ensure_windows_runtime();
    let server = Arc::new(Server {
        tools: catalog::tools(),
        globals: forwarded_globals(matches),
        calls: calls::Calls::default(),
        phase1: phase1_tools::Phase1State::new(),
    });
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let pool = McpWorkerPool::new(Arc::clone(&server), Arc::clone(&out));
    let mut input = std::io::stdin().lock();
    while let Some(line) = read_message(&mut input) {
        let message = match line.map(|line| serde_json::from_slice::<Value>(&line)) {
            Ok(Ok(message)) if message.is_object() => message,
            Ok(Ok(_)) => {
                let error = RpcError::new(-32600, "Invalid Request: expected one JSON-RPC object");
                write_line(&out, &error.response(Value::Null));
                continue;
            }
            Ok(Err(error)) => {
                let error = RpcError::new(-32700, format!("Parse error: {error}"));
                write_line(&out, &error.response(Value::Null));
                continue;
            }
            Err(error) => {
                write_line(&out, &error.response(Value::Null));
                continue;
            }
        };
        if message["method"] != "tools/call" {
            server.respond(&out, &message);
            continue;
        }
        let call_id = message.get("id").cloned();
        match pool.submit(&server, message) {
            SubmitOutcome::Enqueued => {}
            SubmitOutcome::Busy => {
                server.respond_busy(&out, call_id);
            }
            SubmitOutcome::DuplicateId => {
                if let Some(id) = call_id {
                    let error =
                        RpcError::new(-32600, "Invalid Request: a call with this id is running");
                    write_line(&out, &error.response(id));
                }
            }
        }
    }
    pool.shutdown();
    ExitCode::SUCCESS
}

struct PoolQueue {
    pending: VecDeque<Value>,
    in_flight: usize,
    closed: bool,
}

enum SubmitOutcome {
    Enqueued,
    DuplicateId,
    Busy,
}

struct InFlightGuard<'a> {
    shared: &'a (Mutex<PoolQueue>, Condvar),
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        queue.in_flight = queue.in_flight.saturating_sub(1);
        if queue.closed && queue.pending.is_empty() && queue.in_flight == 0 {
            self.shared.1.notify_all();
        }
    }
}

/// Persistent worker pool executing `tools/call` requests on warm MTA threads.
struct McpWorkerPool {
    shared: Arc<(Mutex<PoolQueue>, Condvar)>,
    workers: Vec<JoinHandle<()>>,
}

impl McpWorkerPool {
    fn new(server: Arc<Server>, out: Arc<Mutex<std::io::Stdout>>) -> Self {
        phase1_tools::ensure_windows_runtime();
        let shared = Arc::new((
            Mutex::new(PoolQueue {
                pending: VecDeque::new(),
                in_flight: 0,
                closed: false,
            }),
            Condvar::new(),
        ));
        let mut workers = Vec::with_capacity(MAX_CONCURRENT_CALLS);
        for worker_idx in 0..MAX_CONCURRENT_CALLS {
            let shared_worker = Arc::clone(&shared);
            let server_worker = Arc::clone(&server);
            let out_worker = Arc::clone(&out);
            let builder = std::thread::Builder::new().name(format!("mcp-worker-{worker_idx}"));
            let run_loop = move || loop {
                let message = {
                    let mut queue = shared_worker.0.lock().unwrap_or_else(PoisonError::into_inner);
                    while queue.pending.is_empty() && !queue.closed {
                        queue = shared_worker
                            .1
                            .wait(queue)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    let Some(msg) = queue.pending.pop_front() else {
                        break;
                    };
                    queue.in_flight = queue.in_flight.saturating_add(1);
                    msg
                };

                let _in_flight = InFlightGuard {
                    shared: &shared_worker,
                };
                if let Some(id) = message.get("id") {
                    if server_worker.calls.is_cancelled(id) {
                        let _ = server_worker.calls.finish(id);
                        continue;
                    }
                }
                server_worker.respond(&out_worker, &message);
            };
            let handle = builder
                .spawn(run_loop)
                .unwrap_or_else(|_| std::thread::spawn(|| {}));
            workers.push(handle);
        }
        Self { shared, workers }
    }

    fn submit(&self, server: &Server, message: Value) -> SubmitOutcome {
        let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        let queue_full = (queue.in_flight >= MAX_CONCURRENT_CALLS
            && queue.pending.len() >= MAX_QUEUED_CALLS)
            || queue.in_flight.saturating_add(queue.pending.len())
                >= MAX_CONCURRENT_CALLS + MAX_QUEUED_CALLS;
        if queue_full {
            return SubmitOutcome::Busy;
        }
        if let Some(id) = message.get("id") {
            if !server.calls.admit(id) {
                return SubmitOutcome::DuplicateId;
            }
        }
        queue.pending.push_back(message);
        drop(queue);
        self.shared.1.notify_one();
        SubmitOutcome::Enqueued
    }

    fn shutdown(self) {
        {
            let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
            queue.closed = true;
            self.shared.1.notify_all();
        }
        for worker in self.workers {
            let _ = worker.join();
        }
    }
}

fn read_message(input: &mut impl BufRead) -> Option<Result<Vec<u8>, RpcError>> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let limit = u64::try_from(MAX_MESSAGE_BYTES).unwrap_or(u64::MAX) + 1;
        let read = std::io::Read::take(&mut *input, limit)
            .read_until(b'\n', &mut line)
            .ok()?;
        if read == 0 {
            return None;
        }
        if line.len() > MAX_MESSAGE_BYTES && line.last() != Some(&b'\n') {
            input.skip_until(b'\n').ok()?;
            return Some(Err(RpcError::new(
                -32600,
                format!("Invalid Request: message exceeds {MAX_MESSAGE_BYTES} bytes"),
            )));
        }
        if !line.trim_ascii().is_empty() {
            return Some(Ok(line));
        }
    }
}

struct Server {
    tools: Vec<catalog::Tool>,
    globals: Vec<String>,
    calls: calls::Calls,
    phase1: phase1_tools::Phase1State,
}

impl Server {
    fn respond(&self, out: &Mutex<std::io::Stdout>, message: &Value) {
        if message["method"] == "notifications/cancelled" {
            if let Some(id) = message["params"].get("requestId") {
                self.calls.cancel(id);
            }
            return;
        }
        let Some(id) = message.get("id").cloned() else {
            return;
        };
        let method = message["method"].as_str().unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        let result = self.handle(&id, method, &params);
        if method == "tools/call" && !self.calls.finish(&id) {
            return;
        }
        let response = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => error.response(id),
        };
        write_line(out, &response);
    }

    fn respond_busy(&self, out: &Mutex<std::io::Stdout>, id: Option<Value>) {
        let Some(id) = id else {
            return;
        };
        let text = format!(
            "{MAX_CONCURRENT_CALLS} tool calls are already running and {MAX_QUEUED_CALLS} are queued; retry when one finishes"
        );
        let result = json!({
            "content": [{ "type": "text", "text": text }],
            "isError": true,
            "resultType": "complete",
        });
        write_line(
            out,
            &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        );
    }

    fn handle(&self, id: &Value, method: &str, params: &Value) -> Result<Value, RpcError> {
        if let Some(requested) = params["_meta"][PROTOCOL_VERSION_META].as_str() {
            if requested != MODERN_VERSION {
                return Err(
                    RpcError::new(-32022, "Unsupported protocol version").with_data(
                        json!({ "supported": supported_versions(), "requested": requested }),
                    ),
                );
            }
        }
        let mut result = match method {
            "initialize" => initialize(params),
            "server/discover" => json!({
                "supportedVersions": supported_versions(),
                "capabilities": { "tools": {} },
                "instructions": INSTRUCTIONS,
                "ttlMs": TOOLS_TTL_MS,
                "cacheScope": "public",
            }),
            "ping" => json!({}),
            "tools/list" => {
                let mut tools = self
                    .tools
                    .iter()
                    .map(catalog::Tool::definition)
                    .collect::<Vec<_>>();
                tools.extend(phase1_tools::definitions());
                json!({
                    "tools": tools,
                    "ttlMs": TOOLS_TTL_MS,
                    "cacheScope": "public",
                })
            }
            "tools/call" => self.call(id, params)?,
            other => return Err(RpcError::new(-32601, format!("Method not found: {other}"))),
        };
        result["resultType"] = Value::from("complete");
        result["_meta"] = json!({ SERVER_INFO_META: server_info() });
        Ok(result)
    }

    fn call(&self, id: &Value, params: &Value) -> Result<Value, RpcError> {
        let name = params["name"]
            .as_str()
            .ok_or_else(|| RpcError::new(-32602, "tools/call requires a tool name"))?;
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => return Err(RpcError::new(-32602, "Tool arguments must be an object")),
        };
        if phase1_tools::is_phase1_tool(name) {
            return Ok(self.phase1.call(name, &arguments));
        }
        let tool = self
            .tools
            .iter()
            .find(|tool| tool.name == name)
            .ok_or_else(|| RpcError::new(-32602, format!("Unknown tool: {name}")))?;
        Ok(call::call(tool, &arguments, &self.globals, &self.calls, id))
    }
}

fn initialize(params: &Value) -> Value {
    let version = params["protocolVersion"]
        .as_str()
        .and_then(|requested| LEGACY_VERSIONS.iter().find(|known| **known == requested))
        .unwrap_or(&LEGACY_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": server_info(),
        "instructions": INSTRUCTIONS,
    })
}

fn supported_versions() -> Vec<&'static str> {
    std::iter::once(MODERN_VERSION)
        .chain(LEGACY_VERSIONS.iter().copied())
        .collect()
}

fn server_info() -> Value {
    json!({ "name": "agent-desktop", "version": env!("CARGO_PKG_VERSION") })
}

fn forwarded_globals(matches: &ArgMatches) -> Vec<String> {
    let root = Cli::command();
    let mut globals = Vec::new();
    for arg in root.get_arguments().filter(|arg| arg.is_global_set()) {
        let id = arg.get_id().as_str();
        let Some(long) = arg.get_long() else { continue };
        if matches.value_source(id) != Some(ValueSource::CommandLine) {
            continue;
        }
        if matches!(arg.get_action(), ArgAction::SetTrue) {
            globals.push(format!("--{long}"));
        } else if let Some(values) = matches.get_raw(id) {
            globals.extend(values.map(|value| format!("--{long}={}", value.to_string_lossy())));
        }
    }
    globals
}

fn write_line(out: &Mutex<std::io::Stdout>, message: &Value) {
    let Ok(mut line) = serde_json::to_vec(message) else {
        eprintln!("agent-desktop mcp: failed to serialize response");
        return;
    };
    line.push(b'\n');
    let Ok(mut out) = out.lock() else { return };
    if out
        .write_all(&line)
        .and_then(|()| out.flush())
        .is_err()
    {
        eprintln!("agent-desktop mcp: failed to write to stdout");
    }
}

struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    fn response(&self, id: Value) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        json!({ "jsonrpc": "2.0", "id": id, "error": error })
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;

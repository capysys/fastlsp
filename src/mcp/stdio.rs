use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Semaphore;
use tokio::task::{spawn_blocking, AbortHandle, Id, JoinSet};
use tokio::time::timeout;

use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::error::Result;
use crate::lsp::verdict::CheckStatus;
use crate::stats::{detect_client, record_for_client};
use crate::tools::check::{
    execute_check_on, failed_check, format_check_text, resolve_check_target,
};
use crate::tools::context::{execute_context, format_context_text};
use crate::tools::impact::{execute_impact, format_impact_text, ImpactOptions};
use crate::tools::outline::{execute_outline, format_outline_text};
use crate::tools::path_filter::split_patterns;
use crate::tools::ToolBackend;

/// Default MCP protocol version echoed when the client does not specify one.
pub const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Hard character cap on the serialized 4-tool MCP `tools/list` schema payload.
pub const MAX_MCP_SCHEMA_CHARS: usize = 1_600;

/// Hard estimated token cap on the serialized 4-tool MCP `tools/list` schema payload.
pub const MAX_MCP_SCHEMA_TOKENS: usize = 400;

/// Tool calls that run at the same time.
const MAX_CONCURRENT_CALLS: usize = 16;

/// How long tool calls may continue after the client closed its end. Longer than any call
/// takes with default settings, so that input from a pipe is always answered.
const DRAIN_LIMIT: Duration = Duration::from_secs(120);

/// Exact metrics of the serialized 4-tool MCP `tools/list` schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpSchemaStats {
    pub tool_count: usize,
    pub chars: usize,
    pub estimated_tokens: usize,
}

/// Returns the canonical 4-tool MCP `tools/list` payload.
///
/// Every agent pays for this text on each request, so it is kept ultra-lean (`<1,600` chars /
/// `<400` tokens) and spends its words on when a tool beats text search or a shell build.
pub fn mcp_tools_list_result() -> Value {
    let string = json!({ "type": "string" });
    let integer = json!({ "type": "integer" });
    json!({
        "tools": [
            {
                "name": "check",
                "description": "Diagnostics of a file or directory from its language server. The last line states the status: only complete covers the stated scope; for partial, stale or unavailable, retry or run the compiler.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File or dir (default: cwd)" }
                    }
                }
            },
            {
                "name": "impact",
                "description": "Full cross-file blast radius of a symbol: reference counts per file, production code first, then call sites. Use before a rename, refactor or signature change; unlike grep it skips same-named symbols, comments and strings.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": string,
                        "symbol": string,
                        "line_hint": integer,
                        "summary_only": { "type": "boolean" },
                        "path_filter": { "type": "string", "description": "Comma-separated globs or prefixes" },
                        "exclude": string,
                        "limit": integer,
                        "offset": integer
                    },
                    "required": ["file", "symbol"]
                }
            },
            {
                "name": "context",
                "description": "Resolved type signature and definition of a symbol. Use for overloaded, shadowed, inherited or imported names, where grep is ambiguous.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": string,
                        "symbol": string,
                        "line_hint": integer
                    },
                    "required": ["file", "symbol"]
                }
            },
            {
                "name": "outline",
                "description": "Symbols of a file with line ranges. Use before reading a large file, then read only the lines you need.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "file": string },
                    "required": ["file"]
                }
            }
        ]
    })
}

/// Computes exact character length and conservative token estimate (`ceil(chars / 4)`)
/// of the serialized `tools/list` schema payload.
pub fn mcp_tools_schema_stats() -> McpSchemaStats {
    let payload = mcp_tools_list_result();
    let serialized = serde_json::to_string(&payload).unwrap_or_default();
    let chars = serialized.chars().count();
    let tool_count = payload
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    McpSchemaStats {
        tool_count,
        chars,
        estimated_tokens: chars.div_ceil(4),
    }
}

/// Runs the MCP JSON-RPC 2.0 stdio server (`fastlsp mcp`).
///
/// Strictly avoids writing to `stderr` so Windows anonymous pipes never fill or deadlock.
/// All diagnostics and warnings are routed exclusively to the rotating file logger.
pub async fn run_mcp_stdio() -> Result<()> {
    let logger = FileLogger::new(default_log_dir());
    logger.info(
        "mcp:stdio",
        &format!("starting fastlsp mcp v{}", crate::BINARY_VERSION),
    );

    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    let backend = Arc::new(ToolBackend::persistent(logger.clone()));

    let run_res = serve_mcp_loop(stdin, stdout, &backend, &logger).await;
    backend.shutdown().await;

    if let Err(err) = run_res {
        logger.error(
            "mcp:stdio",
            &format!("stdio loop terminated with error: {err}"),
        );
        // Never bubble an error to main() where it would print to stderr. Returning is no option
        // either: the runtime would wait for the pending read of stdin, which ends only when the
        // client closes it.
        std::process::exit(0);
    }
    logger.info("mcp:stdio", "fastlsp mcp exited cleanly");
    Ok(())
}

/// Core newline-delimited JSON-RPC 2.0 loop, parameterized over async I/O streams
/// so unit tests can exercise protocol behavior directly in memory.
///
/// Tool calls run as tasks, so a slow one does not delay the messages after it. Everything else
/// is answered right away and in order. Only this loop writes to `writer`, one complete line at
/// a time. At the end of the input, it waits for the remaining calls up to [`DRAIN_LIMIT`].
pub async fn serve_mcp_loop<R, W>(
    mut reader: R,
    mut writer: W,
    backend: &Arc<ToolBackend>,
    logger: &FileLogger,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut client = String::new();
    let mut calls = ToolCalls::new(Arc::clone(backend), logger.clone());
    let mut line = Vec::new();
    loop {
        tokio::select! {
            // When a call finishes first, the next turn reads the rest of the line into `line`.
            read = reader.read_until(b'\n', &mut line) => {
                read?;
                let at_end = line.last() != Some(&b'\n');
                if let Some(response) = handle_line(&line, &mut client, &mut calls, logger) {
                    write_message(&mut writer, &response).await?;
                }
                line.clear();
                if at_end {
                    break;
                }
            }
            Some(response) = calls.next(), if !calls.is_empty() => {
                if let Some(response) = response {
                    write_message(&mut writer, &response).await?;
                }
            }
        }
    }

    let drain = async {
        while let Some(response) = calls.next().await {
            if let Some(response) = response {
                write_message(&mut writer, &response).await?;
            }
        }
        Ok(())
    };
    // Dropping the calls cancels the ones that are still running.
    timeout(DRAIN_LIMIT, drain).await.unwrap_or_else(|_| {
        logger.warn("mcp:stdio", "cancelled tool calls after the end of input");
        Ok(())
    })
}

async fn write_message<W: AsyncWrite + Unpin>(writer: &mut W, message: &Value) -> Result<()> {
    let mut serialized = serde_json::to_vec(message)?;
    serialized.push(b'\n');
    writer.write_all(&serialized).await?;
    writer.flush().await?;
    Ok(())
}

/// Tool calls in progress.
struct ToolCalls {
    backend: Arc<ToolBackend>,
    logger: FileLogger,
    /// Limits how many calls run at a time. The others wait for their turn as tasks, so the
    /// loop keeps reading.
    slots: Arc<Semaphore>,
    tasks: JoinSet<Value>,
    /// Request id and cancellation handle of every task.
    requests: HashMap<Id, (Value, AbortHandle)>,
}

impl ToolCalls {
    fn new(backend: Arc<ToolBackend>, logger: FileLogger) -> Self {
        Self {
            backend,
            logger,
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT_CALLS)),
            tasks: JoinSet::new(),
            requests: HashMap::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    fn start(&mut self, req_id: Value, call: ToolCall, client: &str) {
        let backend = Arc::clone(&self.backend);
        let logger = self.logger.clone();
        let slots = Arc::clone(&self.slots);
        let client = client.to_owned();
        let id = req_id.clone();
        let handle = self.tasks.spawn(async move {
            // The semaphore is never closed.
            let _slot = slots.acquire().await;
            run_tool_call(id, call, &backend, &logger, &client).await
        });
        self.requests.insert(handle.id(), (req_id, handle));
    }

    /// Stops the call with the given request id. It gets no response, as MCP demands.
    fn cancel(&self, req_id: &Value) {
        for (id, handle) in self.requests.values() {
            if id == req_id {
                handle.abort();
            }
        }
    }

    /// Waits for the next call to end and returns its response, unless it was cancelled.
    /// Returns `None` when there are no calls.
    async fn next(&mut self) -> Option<Option<Value>> {
        let outcome = self.tasks.join_next_with_id().await?;
        let task = match &outcome {
            Ok((task, _)) => *task,
            Err(err) => err.id(),
        };
        let request = self.requests.remove(&task);
        Some(match outcome {
            Ok((_, response)) => Some(response),
            Err(err) if err.is_cancelled() => None,
            Err(err) => {
                self.logger
                    .error("mcp:tool", &format!("tool call failed: {err}"));
                request.map(|(req_id, _)| jsonrpc_error(req_id, -32603, "Internal error"))
            }
        })
    }
}

/// Handles one line of input and returns the response, if there is one already.
fn handle_line(
    line: &[u8],
    client: &mut String,
    calls: &mut ToolCalls,
    logger: &FileLogger,
) -> Option<Value> {
    let line = line.trim_ascii();
    if line.is_empty() {
        return None;
    }
    let message = match std::str::from_utf8(line) {
        Ok(text) => serde_json::from_str::<Value>(text).map_err(|err| err.to_string()),
        Err(err) => Err(err.to_string()),
    };
    match message {
        Ok(message) => handle_jsonrpc_message(&message, client, calls, logger),
        Err(reason) => {
            logger.warn("mcp:parse", &format!("invalid JSON-RPC line: {reason}"));
            Some(jsonrpc_error(Value::Null, -32700, "Parse error"))
        }
    }
}

fn handle_jsonrpc_message(
    msg: &Value,
    client: &mut String,
    calls: &mut ToolCalls,
    logger: &FileLogger,
) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(jsonrpc_error(Value::Null, -32600, "Invalid Request"));
    };

    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        // Ignore responses or malformed notifications without an id.
        return id.map(|req_id| jsonrpc_error(req_id, -32600, "Invalid Request"));
    };
    let params = obj.get("params").unwrap_or(&Value::Null);

    // Notifications carry no `id` and MUST NOT receive a response.
    let Some(req_id) = id else {
        match method {
            "notifications/initialized" => {}
            "notifications/cancelled" => {
                if let Some(cancelled) = params.get("requestId") {
                    calls.cancel(cancelled);
                }
            }
            other => logger.info("mcp:notify", &format!("ignored notification: {other}")),
        }
        return None;
    };

    let reply = match method {
        // Ultra-fast initialize: never block on daemon or LSP warmup.
        "initialize" => {
            *client = params
                .pointer("/clientInfo/name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let proto = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_MCP_PROTOCOL_VERSION);
            jsonrpc_ok(
                req_id,
                json!({
                    "protocolVersion": proto,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "fastlsp",
                        "version": crate::BINARY_VERSION
                    }
                }),
            )
        }
        "ping" => jsonrpc_ok(req_id, json!({})),
        "resources/list" => jsonrpc_ok(req_id, json!({ "resources": [] })),
        "resources/templates/list" => jsonrpc_ok(req_id, json!({ "resourceTemplates": [] })),
        "prompts/list" => jsonrpc_ok(req_id, json!({ "prompts": [] })),
        "tools/list" => jsonrpc_ok(req_id, mcp_tools_list_result()),
        "tools/call" => match ToolCall::parse(params) {
            Ok(call) => {
                calls.start(req_id, call, client);
                return None;
            }
            Err(message) => jsonrpc_error(req_id, -32602, &message),
        },
        other => {
            logger.warn("mcp:rpc", &format!("unknown method requested: {other}"));
            jsonrpc_error(req_id, -32601, &format!("Method not found: {other}"))
        }
    };

    Some(reply)
}

/// Tool call with valid arguments.
#[derive(Debug, PartialEq)]
enum ToolCall {
    Check {
        path: Option<PathBuf>,
    },
    Impact {
        file: PathBuf,
        symbol: String,
        line_hint: Option<u32>,
        options: ImpactOptions,
    },
    Context {
        file: PathBuf,
        symbol: String,
        line_hint: Option<u32>,
    },
    Outline {
        file: PathBuf,
    },
}

impl ToolCall {
    /// Reads the parameters of `tools/call`. The error is the message for the client.
    fn parse(params: &Value) -> std::result::Result<Self, String> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err("Missing tool name".to_string());
        };
        let args = Arguments::of(params)?;
        let file = || args.required("file").map(PathBuf::from);
        Ok(match name {
            "check" => Self::Check {
                path: args
                    .string("path")?
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from),
            },
            "impact" => Self::Impact {
                file: file()?,
                symbol: args.required("symbol")?,
                line_hint: args.integer("line_hint")?,
                options: impact_options(&args)?,
            },
            "context" => Self::Context {
                file: file()?,
                symbol: args.required("symbol")?,
                line_hint: args.integer("line_hint")?,
            },
            "outline" => Self::Outline { file: file()? },
            unknown => return Err(format!("Unknown tool: {unknown}")),
        })
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Check { .. } => "check",
            Self::Impact { .. } => "impact",
            Self::Context { .. } => "context",
            Self::Outline { .. } => "outline",
        }
    }

    /// Runs the tool. Returns its report and the file to attribute the call to, unless there is
    /// nothing to report.
    async fn run(self, backend: &ToolBackend) -> Result<(String, Option<PathBuf>)> {
        let (text, file) = match self {
            Self::Check { path } => return Self::run_check(path, backend).await,
            Self::Impact {
                file,
                symbol,
                line_hint,
                options,
            } => {
                let summary = execute_impact(backend, &file, &symbol, line_hint, &options).await?;
                (format_impact_text(&summary), file)
            }
            Self::Context {
                file,
                symbol,
                line_hint,
            } => {
                let summary = execute_context(backend, &file, &symbol, line_hint).await?;
                (format_context_text(&summary), file)
            }
            Self::Outline { file } => {
                let summary = execute_outline(backend, &file).await?;
                (format_outline_text(&summary), file)
            }
        };
        Ok((text, Some(file)))
    }

    /// Runs `check`. Failures have a status like every other result.
    async fn run_check(
        path: Option<PathBuf>,
        backend: &ToolBackend,
    ) -> Result<(String, Option<PathBuf>)> {
        let requested = path.clone();
        let checked = async {
            // Searches directories, which must not hold up other requests.
            let target = spawn_blocking(move || resolve_check_target(path.as_deref()))
                .await
                .map_err(std::io::Error::from)??;
            let summary = execute_check_on(backend, &target).await?;
            Ok((summary, target.representative().to_path_buf()))
        };
        let cwd = std::env::current_dir().ok();
        Ok(match checked.await {
            Ok((summary, file)) => {
                let file = (summary.status != CheckStatus::Unavailable).then_some(file);
                (format_check_text(&summary, cwd.as_deref()), file)
            }
            Err(err) => {
                let summary = failed_check(requested.as_deref(), &err);
                (format_check_text(&summary, cwd.as_deref()), None)
            }
        })
    }
}

async fn run_tool_call(
    req_id: Value,
    call: ToolCall,
    backend: &ToolBackend,
    logger: &FileLogger,
    client: &str,
) -> Value {
    let name = call.name();
    let started = Instant::now();
    let (text, is_error) = match call.run(backend).await {
        Ok((text, Some(file))) => {
            record_for_client(
                name,
                Some(&file),
                started.elapsed(),
                text.len() as u64,
                &detect_client(Some(client), "Unknown"),
            );
            (text, false)
        }
        Ok((text, None)) => {
            logger.warn("mcp:tool", &format!("tool '{name}' failed: {text}"));
            (text, true)
        }
        Err(err) => {
            logger.warn("mcp:tool", &format!("tool '{name}' failed: {err}"));
            (format!("error: {}", err.user_message()), true)
        }
    };
    jsonrpc_ok(
        req_id,
        json!({
            "content": [{
                "type": "text",
                "text": text
            }],
            "isError": is_error
        }),
    )
}

/// Arguments of a tool call. Values of the wrong type are errors: ignoring them would answer
/// another question than the one that was asked.
struct Arguments<'a>(Option<&'a Map<String, Value>>);

type ArgumentResult<T> = std::result::Result<T, String>;

impl<'a> Arguments<'a> {
    fn of(params: &'a Value) -> ArgumentResult<Self> {
        match params.get("arguments") {
            None | Some(Value::Null) => Ok(Self(None)),
            Some(Value::Object(args)) => Ok(Self(Some(args))),
            Some(other) => Err(format!(
                "Invalid 'arguments': expected an object, got {}",
                describe(other)
            )),
        }
    }

    /// Converts an argument with `read`, which returns `None` for a value of the wrong type.
    fn read<T>(
        &self,
        name: &str,
        expected: &str,
        read: impl FnOnce(&Value) -> Option<T>,
    ) -> ArgumentResult<Option<T>> {
        // Some clients send null for every optional argument.
        let value = self.0.and_then(|args| args.get(name));
        let Some(value) = value.filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        read(value).map(Some).ok_or_else(|| {
            format!(
                "Invalid argument '{name}': expected {expected}, got {}",
                describe(value)
            )
        })
    }

    fn string(&self, name: &str) -> ArgumentResult<Option<String>> {
        self.read(name, "a string", |value| value.as_str().map(str::to_owned))
    }

    fn required(&self, name: &str) -> ArgumentResult<String> {
        self.string(name)?
            .ok_or_else(|| format!("Missing required argument '{name}'"))
    }

    fn boolean(&self, name: &str) -> ArgumentResult<Option<bool>> {
        self.read(name, "a boolean", Value::as_bool)
    }

    fn integer<T: TryFrom<u64>>(&self, name: &str) -> ArgumentResult<Option<T>> {
        self.read(name, "a non-negative integer", |value| {
            let number = value.as_u64().or_else(|| {
                // JSON does not tell 5.0 from 5, and some clients only have floats.
                let float = value.as_f64()?;
                let is_integer =
                    float.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&float);
                is_integer.then_some(float as u64)
            })?;
            T::try_from(number).ok()
        })
    }

    /// Reads patterns, given as one comma-separated string or as an array of them.
    fn patterns(&self, name: &str) -> ArgumentResult<Vec<String>> {
        let patterns = self.read(name, "a string or an array of strings", |value| {
            Some(match value {
                Value::String(patterns) => split_patterns([patterns]),
                Value::Array(patterns) => split_patterns(
                    patterns
                        .iter()
                        .map(Value::as_str)
                        .collect::<Option<Vec<_>>>()?,
                ),
                _ => return None,
            })
        })?;
        Ok(patterns.unwrap_or_default())
    }
}

/// Describes a value of the wrong type in an error message.
fn describe(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => format!("the boolean {value}"),
        Value::Number(value) => format!("the number {value}"),
        Value::String(_) => "a string".to_string(),
        Value::Array(_) => "an array".to_string(),
        Value::Object(_) => "an object".to_string(),
    }
}

fn impact_options(args: &Arguments<'_>) -> ArgumentResult<ImpactOptions> {
    let defaults = ImpactOptions::default();
    Ok(ImpactOptions {
        limit: args.integer("limit")?.unwrap_or(defaults.limit),
        offset: args.integer("offset")?.unwrap_or(defaults.offset),
        summary_only: args
            .boolean("summary_only")?
            .unwrap_or(defaults.summary_only),
        path_filter: args.patterns("path_filter")?,
        exclude: args.patterns("exclude")?,
    })
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_schema_exposes_exact_4_tools_within_token_budget() {
        let stats = mcp_tools_schema_stats();
        assert_eq!(stats.tool_count, 4);
        assert!(
            stats.chars < MAX_MCP_SCHEMA_CHARS,
            "MCP schema too large: {} chars (limit {})",
            stats.chars,
            MAX_MCP_SCHEMA_CHARS
        );
        assert!(
            stats.estimated_tokens < MAX_MCP_SCHEMA_TOKENS,
            "MCP schema exceeds token budget: {} tokens (limit {})",
            stats.estimated_tokens,
            MAX_MCP_SCHEMA_TOKENS
        );

        let payload = mcp_tools_list_result();
        let names: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["check", "impact", "context", "outline"]);
    }

    #[test]
    fn schema_covers_every_impact_option() {
        let payload = mcp_tools_list_result();
        let properties = payload["tools"][1]["inputSchema"]["properties"]
            .as_object()
            .unwrap();
        let mut names: Vec<&str> = properties.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "exclude",
                "file",
                "limit",
                "line_hint",
                "offset",
                "path_filter",
                "summary_only",
                "symbol"
            ]
        );
    }

    #[test]
    fn impact_options_accept_strings_and_arrays() {
        let parse = |args: Value| impact_options(&Arguments(args.as_object())).unwrap();
        assert_eq!(parse(json!({})), ImpactOptions::default());
        assert_eq!(
            parse(json!({
                "limit": 5,
                "offset": 10,
                "summary_only": true,
                "path_filter": "src/, lib/",
                "exclude": ["tests", "*.md,docs"]
            })),
            ImpactOptions {
                limit: 5,
                offset: 10,
                summary_only: true,
                path_filter: vec!["src/".to_string(), "lib/".to_string()],
                exclude: vec!["tests".to_string(), "*.md".to_string(), "docs".to_string()],
            }
        );
    }

    /// Runs the loop on `input` and returns its responses.
    async fn respond_to(input: &[u8]) -> Vec<Value> {
        let logger = FileLogger::noop();
        let backend = Arc::new(ToolBackend::persistent(logger.clone()));
        let mut output = Vec::new();
        // A tiny buffer splits every line into many reads.
        let reader = BufReader::with_capacity(7, input);
        serve_mcp_loop(reader, &mut output, &backend, &logger)
            .await
            .unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn invalid_input_is_a_parse_error_and_not_the_end() {
        let mut input = Vec::new();
        input.extend_from_slice(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":\"\xff\"}\n",
        );
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\r\n\n");
        input.extend_from_slice(b"{not json}\n");
        // The last line may lack its end.
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}");

        let responses = respond_to(&input).await;
        assert_eq!(responses.len(), 4, "{responses:?}");
        for index in [0, 2] {
            assert_eq!(responses[index]["error"]["code"], -32700);
            assert_eq!(responses[index]["id"], Value::Null);
        }
        assert_eq!(responses[1], jsonrpc_ok(json!(2), json!({})));
        assert_eq!(responses[3], jsonrpc_ok(json!(3), json!({})));
    }

    #[tokio::test]
    async fn arguments_of_the_wrong_type_are_invalid_params() {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "check", "arguments": { "path": 123 } }
        });
        let responses = respond_to(call.to_string().as_bytes()).await;
        assert_eq!(
            responses,
            [jsonrpc_error(
                json!(1),
                -32602,
                "Invalid argument 'path': expected a string, got the number 123"
            )]
        );
    }

    #[test]
    fn tool_arguments_are_checked() {
        let parse = |name: &str, arguments: Value| {
            ToolCall::parse(&json!({ "name": name, "arguments": arguments }))
        };
        for (name, arguments, problem) in [
            ("check", json!([]), "'arguments': expected an object"),
            ("outline", json!({}), "Missing required argument 'file'"),
            ("outline", json!({ "file": null }), "Missing required"),
            ("context", json!({ "file": "a.py" }), "argument 'symbol'"),
            (
                "context",
                json!({ "file": "a.py", "symbol": "f", "line_hint": -1 }),
                "'line_hint': expected a non-negative integer, got the number -1",
            ),
            (
                "impact",
                json!({ "file": "a.py", "symbol": "f", "limit": 2.5 }),
                "'limit': expected",
            ),
            (
                "impact",
                json!({ "file": "a.py", "symbol": "f", "summary_only": "yes" }),
                "'summary_only': expected a boolean, got a string",
            ),
            (
                "impact",
                json!({ "file": "a.py", "symbol": "f", "exclude": ["a", 1] }),
                "'exclude': expected a string or an array of strings, got an array",
            ),
            ("rename", json!({}), "Unknown tool: rename"),
        ] {
            let message = parse(name, arguments).unwrap_err();
            assert!(message.contains(problem), "{message}");
        }

        for arguments in [
            Value::Null,
            json!({}),
            json!({ "path": null }),
            json!({ "path": "" }),
        ] {
            assert_eq!(
                parse("check", arguments),
                Ok(ToolCall::Check { path: None })
            );
        }
        let hint = |line: Value| {
            let arguments = json!({ "file": "a.py", "symbol": "f", "line_hint": line });
            match parse("context", arguments) {
                Ok(ToolCall::Context { line_hint, .. }) => line_hint,
                other => panic!("unexpected {other:?}"),
            }
        };
        assert_eq!(hint(json!(3)), Some(3));
        assert_eq!(hint(json!(3.0)), Some(3));
        assert_eq!(hint(Value::Null), None);
    }

    #[tokio::test]
    async fn mcp_loop_handles_handshake_and_empty_discovery_lists() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"resources/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"resources/templates/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"prompts/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/list\"}\n"
        );
        let reader = BufReader::new(input.as_bytes());
        let mut output: Vec<u8> = Vec::new();
        let logger = FileLogger::noop();
        let backend = Arc::new(ToolBackend::persistent(logger.clone()));

        serve_mcp_loop(reader, &mut output, &backend, &logger)
            .await
            .unwrap();

        let text = String::from_utf8(output).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect();
        // 6 requests -> 6 responses (notification produces 0 responses)
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "fastlsp");
        assert_eq!(lines[1]["result"], json!({}));
        assert_eq!(lines[2]["result"], json!({ "resources": [] }));
        assert_eq!(lines[3]["result"], json!({ "resourceTemplates": [] }));
        assert_eq!(lines[4]["result"], json!({ "prompts": [] }));
        assert_eq!(lines[5]["result"]["tools"].as_array().unwrap().len(), 4);
    }
}

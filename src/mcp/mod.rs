//! Localhost MCP server exposing workspace tools to native Astromesh agents.
//!
//! Streamable HTTP at `http://127.0.0.1:<ephemeral>/mcp`, guarded by a random
//! per-start bearer token. The server owns a tokio runtime on its own thread so the
//! rest of Orrery stays synchronous; dropping [`McpServer`] stops it. Given a
//! [`PaneBridge`], it also serves the pane tools, answered by the event loop.

pub mod panes;
pub mod workspace;

use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Context;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;

pub use panes::PaneBridge;

/// A running MCP server. Dropping it shuts the server down and joins its thread.
pub struct McpServer {
    pub port: u16,
    pub token: String,
    serves_panes: bool,
    shutdown: CancellationToken,
    thread: Option<JoinHandle<()>>,
}

impl McpServer {
    /// Starts the server for workspace `root` on `127.0.0.1` with an ephemeral port. With
    /// `panes`, the pane tools are listed and served too.
    pub fn start(root: PathBuf, panes: Option<PaneBridge>) -> anyhow::Result<McpServer> {
        let root = dunce::canonicalize(&root)
            .with_context(|| format!("workspace root {} is not accessible", root.display()))?;
        let token = new_token()?;
        let listener = StdTcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .context("cannot bind the MCP server on 127.0.0.1")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let shutdown = CancellationToken::new();
        let serves_panes = panes.is_some();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("orrery-mcp")
            .enable_all()
            .build()
            .context("cannot start the MCP server runtime")?;
        let listener = {
            let _guard = runtime.enter();
            tokio::net::TcpListener::from_std(listener)
                .context("cannot register the MCP listener with the runtime")?
        };
        let thread = std::thread::Builder::new()
            .name("orrery-mcp".into())
            .spawn({
                let token = token.clone();
                let shutdown = shutdown.clone();
                move || serve(runtime, listener, root, panes, token, shutdown)
            })
            .context("cannot spawn the MCP server thread")?;

        Ok(McpServer {
            port,
            token,
            serves_panes,
            shutdown,
            thread: Some(thread),
        })
    }

    /// `http://127.0.0.1:<port>/mcp`
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    /// Whether the pane tools are served (the server was started with a [`PaneBridge`]).
    pub fn serves_panes(&self) -> bool {
        self.serves_panes
    }
}

impl Drop for McpServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// 32 random bytes, hex encoded.
fn new_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no OS randomness: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn serve(
    runtime: tokio::runtime::Runtime,
    listener: tokio::net::TcpListener,
    root: PathBuf,
    panes: Option<PaneBridge>,
    token: String,
    shutdown: CancellationToken,
) {
    runtime.block_on(async move {
        let config = StreamableHttpServerConfig::default()
            .with_allowed_hosts(["127.0.0.1", "localhost"])
            .with_cancellation_token(shutdown.child_token());
        let root = Arc::new(root);
        let service = StreamableHttpService::new(
            move || {
                Ok(WorkspaceServer {
                    root: root.clone(),
                    panes: panes.clone(),
                })
            },
            Arc::new(LocalSessionManager::default()),
            config,
        );
        let app = axum::Router::new().nest_service("/mcp", service).layer(
            middleware::from_fn_with_state(Arc::new(token), require_bearer),
        );
        let graceful = axum::serve(listener, app).with_graceful_shutdown({
            let shutdown = shutdown.clone();
            async move { shutdown.cancelled().await }
        });
        // Open streams may outlive the signal; give them a moment, then drop them.
        tokio::select! {
            _ = graceful => {}
            _ = async {
                shutdown.cancelled().await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            } => {}
        }
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
}

/// Rejects with 401 any request without `Authorization: Bearer <token>`.
async fn require_bearer(
    State(token): State<Arc<String>>,
    request: Request,
    next: Next,
) -> Response {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if bool::from(presented.as_bytes().ct_eq(token.as_bytes())) {
        let is_delete = request.method() == Method::DELETE;
        let mut response = next.run(request).await;
        // rmcp answers session DELETE with 202; the Python MCP SDK logs a warning for
        // anything but 200/204 ("Session termination failed: 202") on every call.
        if is_delete && response.status() == StatusCode::ACCEPTED {
            *response.status_mut() = StatusCode::NO_CONTENT;
        }
        response
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "unauthorized",
        )
            .into_response()
    }
}

/// One MCP tool as Orrery exposes it.
pub struct ToolInfo {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    /// Changes the workspace (the agent YAML lists these under `confirm`).
    pub writes: bool,
}

/// The tools Orrery serves. Single source for the server and the agent manifests.
///
/// `with_panes` adds the pane tools, served only when the server has a [`PaneBridge`].
pub fn tool_catalog(with_panes: bool) -> Vec<ToolInfo> {
    let mut tools = workspace_catalog();
    if with_panes {
        tools.extend(panes::catalog());
    }
    tools
}

fn workspace_catalog() -> Vec<ToolInfo> {
    vec![
        ToolInfo {
            name: "read_file",
            description: "Read a UTF-8 text file in the workspace. `offset` skips that many \
                          lines, `limit` caps the lines returned (omit it or 0 for the whole file). Output is \
                          capped at 256 KiB.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace root"},
                    "offset": {"type": "integer", "minimum": 0, "description": "Lines to skip"},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum lines; 0 or omitted: all"}
                },
                "required": ["path"]
            }),
            writes: false,
        },
        ToolInfo {
            name: "write_file",
            description: "Create or overwrite a file in the workspace with `content`; parent \
                          directories are created.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace root"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"]
            }),
            writes: true,
        },
        ToolInfo {
            name: "edit_file",
            description: "Replace `old` with `new` in a workspace file. `old` must occur \
                          exactly once.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace root"},
                    "old": {"type": "string", "description": "Exact text to replace (one occurrence)"},
                    "new": {"type": "string", "description": "Replacement text"}
                },
                "required": ["path", "old", "new"]
            }),
            writes: true,
        },
        ToolInfo {
            name: "list_files",
            description: "List workspace files (respects .gitignore), optionally under `path` \
                          and filtered by `glob`. At most 2000 entries.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Directory relative to the workspace root"},
                    "glob": {"type": "string", "description": "Glob on the relative path, e.g. src/**/*.rs"}
                }
            }),
            writes: false,
        },
        ToolInfo {
            name: "grep",
            description: "Search workspace text files for a regex; returns `path:line: text`. \
                          At most 500 matches; lines over 300 chars are cut.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regular expression"},
                    "path": {"type": "string", "description": "Directory or file relative to the workspace root"},
                    "glob": {"type": "string", "description": "Glob on the relative path"}
                },
                "required": ["pattern"]
            }),
            writes: false,
        },
        ToolInfo {
            name: "run_command",
            description: "Run a shell command (Windows `cmd /c`, otherwise `sh -c`) with cwd in \
                          the workspace. Returns {exit_code, output, timed_out}; output is \
                          capped at 64 KiB. Default timeout 60000 ms.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "cwd": {"type": "string", "description": "Directory relative to the workspace root"},
                    "timeout_ms": {"type": "integer", "minimum": 1}
                },
                "required": ["command"]
            }),
            writes: true,
        },
    ]
}

#[derive(Clone)]
struct WorkspaceServer {
    root: Arc<PathBuf>,
    panes: Option<PaneBridge>,
}

impl ServerHandler for WorkspaceServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("orrery", env!("CARGO_PKG_VERSION")))
            .with_instructions("Workspace tools for the project open in Orrery.")
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = tool_catalog(self.panes.is_some())
            .into_iter()
            .map(|t| {
                let Value::Object(schema) = t.input_schema else {
                    unreachable!("tool schemas are objects");
                };
                Tool::new(t.name, t.description, Arc::new(schema))
            })
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let root = self.root.clone();
        let name = request.name.to_string();
        let args = request.arguments.unwrap_or_default();
        let panes = self.panes.clone();
        // Pane tools block until the event loop answers; workspace tools do file and process I/O.
        let outcome = tokio::task::spawn_blocking(move || match panes {
            Some(bridge) if panes::is_pane_tool(&name) => panes::call(&bridge, &name, &args),
            _ => dispatch(&root, &name, &args),
        })
        .await
        .unwrap_or_else(|e| Err(format!("tool panicked: {e}")));
        let result = match outcome {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(message) => CallToolResult::error(vec![ContentBlock::text(message)]),
        };
        Ok(result.into())
    }
}

/// Runs a tool by name; `Err` becomes an `isError: true` result the model sees.
fn dispatch(root: &Path, name: &str, args: &JsonObject) -> Result<String, String> {
    match name {
        "read_file" => workspace::read_file(
            root,
            req_str(args, "path")?,
            opt_usize(args, "offset")?,
            opt_usize(args, "limit")?,
        ),
        "write_file" => {
            workspace::write_file(root, req_str(args, "path")?, req_str(args, "content")?)
        }
        "edit_file" => workspace::edit_file(
            root,
            req_str(args, "path")?,
            req_str(args, "old")?,
            req_str(args, "new")?,
        ),
        "list_files" => workspace::list_files(root, opt_str(args, "path")?, opt_str(args, "glob")?),
        "grep" => workspace::grep(
            root,
            req_str(args, "pattern")?,
            opt_str(args, "path")?,
            opt_str(args, "glob")?,
        ),
        "run_command" => workspace::run_command(
            root,
            req_str(args, "command")?,
            opt_str(args, "cwd")?,
            opt_u64(args, "timeout_ms")?,
        ),
        other => Err(format!("unknown tool {other}")),
    }
}

fn req_str<'a>(args: &'a JsonObject, key: &str) -> Result<&'a str, String> {
    opt_str(args, key)?.ok_or_else(|| format!("missing required argument `{key}`"))
}

fn opt_str<'a>(args: &'a JsonObject, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("argument `{key}` must be a string")),
    }
}

fn opt_u64(args: &JsonObject, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("argument `{key}` must be a non-negative integer")),
    }
}

fn opt_usize(args: &JsonObject, key: &str) -> Result<Option<usize>, String> {
    Ok(opt_u64(args, key)?.map(|n| usize::try_from(n).unwrap_or(usize::MAX)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_marks_write_tools() {
        let writes: Vec<&str> = tool_catalog(false)
            .iter()
            .filter(|t| t.writes)
            .map(|t| t.name)
            .collect();
        assert_eq!(writes, ["write_file", "edit_file", "run_command"]);
        assert!(
            tool_catalog(false)
                .iter()
                .all(|t| t.input_schema.is_object())
        );
    }

    #[test]
    fn pane_tools_join_the_catalog_only_with_panes() {
        let names = |with| -> Vec<&str> { tool_catalog(with).iter().map(|t| t.name).collect() };
        assert!(names(false).iter().all(|n| !panes::is_pane_tool(n)));
        let all = names(true);
        assert_eq!(all.len(), names(false).len() + 5);
        assert!(all.contains(&"wait_pane"));
        let writes: Vec<&str> = tool_catalog(true)
            .iter()
            .filter(|t| t.writes)
            .map(|t| t.name)
            .collect();
        assert_eq!(
            writes,
            [
                "write_file",
                "edit_file",
                "run_command",
                "send_to_pane",
                "spawn_pane"
            ]
        );
    }

    #[test]
    fn token_is_32_random_bytes_hex() {
        let a = new_token().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, new_token().unwrap());
    }

    #[test]
    fn dispatch_reports_bad_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let args: JsonObject = serde_json::from_value(json!({"path": 3})).unwrap();
        let err = dispatch(dir.path(), "read_file", &args).unwrap_err();
        assert!(err.contains("must be a string"), "{err}");
        assert!(dispatch(dir.path(), "nope", &JsonObject::new()).is_err());
    }
}

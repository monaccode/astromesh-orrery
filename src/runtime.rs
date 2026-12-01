//! Link with the Astromesh runtime: use a running one or start it with `uvx`, and register
//! Orrery's bundled agents (coder, reviewer, supervisor) against Orrery's MCP server.
//!
//! The manifests carry no secret: the MCP server's address and token travel per run, in the
//! `connections` bundle of each message ([`Runtime::connections`]), and are never persisted.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::mcp::workspace::ProcessTree;
use crate::mcp::{McpServer, tool_catalog};
use crate::session::resolve_command_in;

/// Orrery's bundled agents, in picker order.
pub const AGENTS: [&str; 3] = ["orrery-coder", "orrery-reviewer", "orrery-supervisor"];

/// Where a runtime Orrery starts writes its output, under `<project>/.orrery/`.
const LOG_FILE: &str = "astromesh.log";
/// The conversation memory of every bundled agent, under `<project>/.orrery/`. One file: the
/// runtime separates sessions by `session_id`, and every pane opens its own.
const MEMORY_DB: &str = "memory.db";
/// The config tree of a runtime Orrery starts, under `<project>/.orrery/`.
const RUNTIME_CONFIG_DIR: &str = "runtime-config";
/// How long a started runtime has to answer `GET /v1/agents` (the first `uvx` run installs).
const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// Lines of the runtime log quoted in an error.
const LOG_TAIL_LINES: usize = 20;

/// The `[astromesh]` section of `.orrery/session.toml`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct AstromeshConfig {
    /// A running runtime to use instead of starting one (`ASTROMESH_URL` works too).
    pub url: Option<String>,
    /// What `uvx --from` installs: a package spec or a local path, e.g. `D:\astromesh[mcp]`.
    pub core: String,
    /// Provider and model of every bundled agent (`spec.model.primary`).
    pub model_provider: String,
    pub model_name: String,
    /// The model's context window in tokens (`spec.model.primary.context_window`): the core trims
    /// the history to it. With `ollama` it is also the `num_ctx` Ollama loads the model with, since
    /// Ollama's own default (4096) silently truncates longer prompts.
    pub context_window: u32,
}

impl Default for AstromeshConfig {
    fn default() -> Self {
        AstromeshConfig {
            url: None,
            core: "astromesh[mcp,sqlite]==0.76.0".into(),
            model_provider: "ollama".into(),
            model_name: "llama3.1:8b".into(),
            context_window: 16384,
        }
    }
}

/// A runtime Orrery talks to. When Orrery started it, dropping this kills it.
pub struct Runtime {
    pub base_url: String,
    http: ureq::Agent,
    child: Option<Started>,
}

/// The runtime process Orrery started (`uvx` and the Python it runs).
struct Started {
    child: Child,
    tree: ProcessTree,
}

impl Drop for Runtime {
    /// Kills the tree, then reaps. A process `try_wait` already reaped is not group-killed: its
    /// id may belong to someone else by now.
    fn drop(&mut self) {
        if let Some(mut started) = self.child.take() {
            if !matches!(started.child.try_wait(), Ok(Some(_))) {
                started.tree.kill(&mut started.child);
            }
            let _ = started.child.wait();
        }
    }
}

/// Stops a runtime Orrery is still starting, from another thread: armed as soon as the
/// process is spawned, so it can be killed before [`Runtime`] exists to be dropped.
#[derive(Clone, Default)]
pub struct KillSwitch(Arc<Mutex<Switch>>);

#[derive(Default)]
struct Switch {
    /// The process group to kill (Unix; always `None` on Windows).
    group: Option<u32>,
    /// [`KillSwitch::kill`] ran: a runtime started after it is killed at once.
    cancelled: bool,
}

impl KillSwitch {
    /// Kills the started runtime's process tree, if one was spawned, and marks the switch so a
    /// runtime spawned after this is killed as soon as it is armed. Unix: `SIGKILL` to its
    /// process group. Windows: nothing to kill here, the job object (`KILL_ON_JOB_CLOSE`) ends
    /// the tree when Orrery's process exits or the starting thread drops it.
    pub fn kill(&self) {
        let group = {
            let mut s = self.lock();
            s.cancelled = true;
            s.group.take()
        };
        #[cfg(unix)]
        if let Some(pgid) = group {
            crate::mcp::workspace::kill_group(pgid);
        }
        #[cfg(windows)]
        let _ = group;
    }

    /// The process group the switch would kill.
    #[cfg(unix)]
    pub fn armed(&self) -> Option<u32> {
        self.lock().group
    }

    /// Whether [`KillSwitch::kill`] already ran.
    fn cancelled(&self) -> bool {
        self.lock().cancelled
    }

    /// Records the group of a runtime just spawned. `false` when the switch was already
    /// killed: the caller must stop that runtime itself.
    fn arm(&self, group: Option<u32>) -> bool {
        let mut s = self.lock();
        if s.cancelled {
            return false;
        }
        s.group = group;
        true
    }

    /// Forgets the group, before the runtime is dropped (and reaped) by its owner.
    fn disarm(&self) {
        self.lock().group = None;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Switch> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Runtime {
    /// Uses `cfg.url` (or `ASTROMESH_URL`) when set; otherwise starts the runtime with `uvx`.
    pub fn connect(cfg: &AstromeshConfig, project: &Path) -> Result<Runtime> {
        Runtime::connect_watched(cfg, project, &KillSwitch::default())
    }

    /// [`Runtime::connect`], arming `kill` the moment a runtime process is started.
    pub fn connect_watched(
        cfg: &AstromeshConfig,
        project: &Path,
        kill: &KillSwitch,
    ) -> Result<Runtime> {
        let env_url = std::env::var("ASTROMESH_URL").ok();
        let path = std::env::var_os("PATH").unwrap_or_default();
        connect_watched_in(cfg, project, env_url, &path, kill)
    }

    /// Registers and deploys the bundled agents; returns their names. Each manifest is POSTed,
    /// replaced with PUT when the runtime answers 409, then deployed, which is where the
    /// runtime validates it. The supervisor needs the pane tools: without them it is skipped.
    pub fn register_agents(
        &self,
        mcp: &McpServer,
        cfg: &AstromeshConfig,
        project: &Path,
    ) -> Result<Vec<String>> {
        let memory = memory_db(project)?;
        let mut registered = vec![];
        for name in AGENTS {
            if name == "orrery-supervisor" && !mcp.serves_panes() {
                continue;
            }
            let body = manifest(name, cfg, &memory)?;
            let (mut status, mut text) = self.send("POST", "/v1/agents", Some(&body))?;
            if status == 409 {
                (status, text) = self.send("PUT", &format!("/v1/agents/{name}"), Some(&body))?;
            }
            if !(200..300).contains(&status) {
                bail!("the runtime did not register agent {name}: {status} {text}");
            }
            let (status, text) = self.send("POST", &format!("/v1/agents/{name}/deploy"), None)?;
            if !(200..300).contains(&status) {
                bail!("the runtime rejected agent {name}: {status} {text}");
            }
            registered.push(name.to_string());
        }
        Ok(registered)
    }

    /// The `connections` bundle for one run: how the runtime reaches Orrery's MCP server
    /// (connection `orrery`, read by the core's `CredentialResolver`). Never persisted.
    pub fn connections(&self, mcp: &McpServer) -> Value {
        json!({
            "orrery": {
                "base_url": format!("http://127.0.0.1:{}", mcp.port),
                "credential": mcp.token,
            }
        })
    }

    fn send(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, String)> {
        let url = format!("{}{path}", self.base_url);
        let sent = match (method, body) {
            ("PUT", Some(b)) => self.http.put(&url).send_json(b),
            (_, Some(b)) => self.http.post(&url).send_json(b),
            (_, None) => self.http.post(&url).send_empty(),
        };
        let mut response = sent.with_context(|| format!("{method} {url}"))?;
        let status = response.status().as_u16();
        let text = response.body_mut().read_to_string().unwrap_or_default();
        Ok((status, text))
    }
}

fn http_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .proxy(None)
        .timeout_global(Some(timeout))
        .build()
        .into()
}

/// Whether `GET <base>/v1/agents` answers 200.
fn answers(probe: &ureq::Agent, base_url: &str) -> bool {
    probe
        .get(&format!("{base_url}/v1/agents"))
        .call()
        .is_ok_and(|r| r.status().as_u16() == 200)
}

#[cfg(test)]
fn connect_in(
    cfg: &AstromeshConfig,
    project: &Path,
    env_url: Option<String>,
    path: &OsStr,
) -> Result<Runtime> {
    connect_watched_in(cfg, project, env_url, path, &KillSwitch::default())
}

pub(crate) fn connect_watched_in(
    cfg: &AstromeshConfig,
    project: &Path,
    env_url: Option<String>,
    path: &OsStr,
    kill: &KillSwitch,
) -> Result<Runtime> {
    let given = cfg.url.clone().or(env_url).filter(|u| !u.trim().is_empty());
    if let Some(url) = given {
        let base_url = url.trim().trim_end_matches('/').to_string();
        require_loopback(&base_url)?;
        if !answers(&http_agent(Duration::from_secs(5)), &base_url) {
            bail!("no Astromesh runtime answers at {base_url} (GET /v1/agents)");
        }
        return Ok(Runtime {
            base_url,
            http: http_agent(Duration::from_secs(30)),
            child: None,
        });
    }
    start(cfg, project, path, kill)
}

/// Fails unless `url` is `http://` on `127.0.0.1`, `[::1]` or `localhost`. Every run sends the
/// runtime the MCP server's token, and the runtime then drives the project's files and shell:
/// a runtime on another machine would get both over plain HTTP.
fn require_loopback(url: &str) -> Result<()> {
    let why = "Orrery sends the runtime its MCP token and lets it edit the project and run \
               commands, so it only talks to a runtime on this machine (127.0.0.1, ::1 or \
               localhost)";
    let Some(rest) = url.strip_prefix("http://") else {
        bail!("the Astromesh url {url} must start with http://: {why}");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((host, after)) => (host, after.strip_prefix(':').or(Some(after))),
            None => (authority, None),
        },
        None => match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        },
    };
    let port_ok = port.is_none_or(|p| p.is_empty() || p.bytes().all(|b| b.is_ascii_digit()));
    let host_ok = matches!(
        host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "::1" | "localhost"
    );
    if !host_ok || !port_ok || authority.contains('@') {
        bail!("the Astromesh url {url} points at host `{host}`, which is not loopback: {why}");
    }
    Ok(())
}

/// Starts `uvx --from <core> uvicorn astromesh.api.main:app` on a free port and waits for it.
fn start(
    cfg: &AstromeshConfig,
    project: &Path,
    path: &OsStr,
    kill: &KillSwitch,
) -> Result<Runtime> {
    let uvx = resolve_command_in("uvx", path, project).map_err(|_| {
        anyhow!(
            "uvx not found on PATH: Orrery starts the Astromesh runtime with uv \
             (https://docs.astral.sh/uv/). Install uv, or set [astromesh] url in \
             .orrery/session.toml to a running runtime"
        )
    })?;
    let dir = project.join(".orrery");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let port = free_port()?;
    let log_path = dir.join(LOG_FILE);
    File::create(&log_path).with_context(|| format!("creating {}", log_path.display()))?;
    // Append mode, so a warning Orrery adds after the spawn is not overwritten by the runtime.
    let log = fs::OpenOptions::new()
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    let config_dir = runtime_config_tree(&dir)?;

    let mut cmd = Command::new(&uvx);
    cmd.args(["--from", &cfg.core, "uvicorn", "astromesh.api.main:app"])
        .args(["--host", "127.0.0.1", "--port", &port.to_string()])
        // Not the project: a `config/` there is no concern of the runtime's.
        .current_dir(&dir)
        // An empty config tree: the runtime loads no agent but the ones Orrery registers. Without
        // it the core falls back to the config bundled with the package, whose agents would share
        // the process (and the loopback opt-in below) with Orrery's.
        .env("ASTROMESH_CONFIG_DIR", &config_dir)
        .env_remove("ASTROMESH_SKIP_RUNTIME")
        .env("ASTROMESH_MCP_ALLOW_LOOPBACK", "1")
        .env("ASTROMESH_LOG_LEVEL", "WARNING")
        // The agents are registered on every start; persisting them would leave them in the
        // config tree for the next start to load before Orrery registers its current ones.
        .env("ASTROMESH_PERSIST_AGENTS", "0")
        // Plain text in the log, so its tail reads well in an error.
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(log.try_clone().context("opening the runtime log")?)
        .stderr(log);
    detach(&mut cmd);
    if kill.cancelled() {
        bail!("Orrery is quitting: the Astromesh runtime was not started");
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("starting {}", uvx.display()))?;
    let tree = ProcessTree::adopt(&child);
    if !tree.contained() {
        warn_in_log(&log_path, crate::mcp::workspace::UNCONTAINED);
    }
    #[cfg(unix)]
    let group = Some(tree.group());
    #[cfg(windows)]
    let group = None;
    let armed = kill.arm(group);
    let mut runtime = Runtime {
        base_url: format!("http://127.0.0.1:{port}"),
        http: http_agent(Duration::from_secs(30)),
        child: Some(Started { child, tree }),
    };
    if !armed {
        // Killed between the check above and the spawn: nobody else will stop this one.
        drop(runtime);
        bail!("Orrery is quitting: the Astromesh runtime was stopped as it started");
    }

    let probe = http_agent(Duration::from_secs(2));
    let deadline = Instant::now() + READY_TIMEOUT;
    let problem = loop {
        if answers(&probe, &runtime.base_url) {
            return Ok(runtime);
        }
        if let Some(started) = runtime.child.as_mut()
            && let Ok(Some(status)) = started.child.try_wait()
        {
            break format!("exited ({status}) before it was ready");
        }
        if Instant::now() >= deadline {
            break format!(
                "did not answer GET /v1/agents within {} s",
                READY_TIMEOUT.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    // The process may be reaped already: its group id must not stay in the switch.
    kill.disarm();
    drop(runtime);
    bail!(
        "the Astromesh runtime ({}) {problem}; last lines of {}:\n{}",
        cfg.core,
        log_path.display(),
        log_tail(&log_path)
    )
}

/// Recreates `<dir>/runtime-config/`, the config tree of the runtime Orrery starts: an empty
/// `agents/` and nothing else, so the runtime boots with no agent. Models are named inline in each
/// manifest (`spec.model.primary`), so no `providers.yaml` is needed.
fn runtime_config_tree(dir: &Path) -> Result<std::path::PathBuf> {
    let config = dir.join(RUNTIME_CONFIG_DIR);
    if config.exists() {
        fs::remove_dir_all(&config).with_context(|| format!("clearing {}", config.display()))?;
    }
    let agents = config.join("agents");
    fs::create_dir_all(&agents).with_context(|| format!("creating {}", agents.display()))?;
    Ok(config)
}

/// Appends a `orrery: warning:` line to the runtime log (best effort).
fn warn_in_log(log_path: &Path, warning: &str) {
    use std::io::Write;
    if let Ok(mut log) = fs::OpenOptions::new().append(true).open(log_path) {
        let _ = writeln!(log, "orrery: warning: {warning}");
    }
}

/// A port that was free on `127.0.0.1` a moment ago.
fn free_port() -> Result<u16> {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .context("cannot find a free port on 127.0.0.1")?;
    Ok(listener.local_addr()?.port())
}

/// The last lines of the runtime log (read from at most its last 16 KiB).
fn log_tail(path: &Path) -> String {
    const WINDOW: u64 = 16 * 1024;
    let Ok(mut file) = File::open(path) else {
        return "(no log)".into();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = file.seek(SeekFrom::Start(len.saturating_sub(WINDOW)));
    let mut bytes = vec![];
    let _ = file.read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n");
    if tail.trim().is_empty() {
        "(empty log)".into()
    } else {
        tail
    }
}

/// No console window on Windows; its own process group on Unix, so the tree can be killed.
#[cfg(windows)]
fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

fn template(name: &str) -> Option<&'static str> {
    match name {
        "orrery-coder" => Some(include_str!("agents/orrery-coder.agent.yaml")),
        "orrery-reviewer" => Some(include_str!("agents/orrery-reviewer.agent.yaml")),
        "orrery-supervisor" => Some(include_str!("agents/orrery-supervisor.agent.yaml")),
        _ => None,
    }
}

/// `<project>/.orrery/memory.db`, absolute: the runtime runs in another directory.
pub fn memory_db(project: &Path) -> Result<std::path::PathBuf> {
    let project = dunce::canonicalize(project)
        .with_context(|| format!("project {} is not accessible", project.display()))?;
    Ok(project.join(".orrery").join(MEMORY_DB))
}

/// The manifest of bundled agent `name`: its YAML template with the model from `cfg`, the
/// conversation memory in the sqlite file `memory`, and the `orrery` MCP tool entry's `tools[]`
/// (names in the template) expanded from Orrery's tool catalog, every writing tool listed in
/// `confirm`.
///
/// The memory is what makes a confirmation work: the core runs a gated call only when the model
/// re-issues it on the "si" turn, and without the previous turn the model has nothing to repeat.
pub fn manifest(name: &str, cfg: &AstromeshConfig, memory: &Path) -> Result<Value> {
    let text = template(name).ok_or_else(|| anyhow!("unknown Orrery agent `{name}`"))?;
    let mut doc: Value =
        serde_yaml::from_str(text).with_context(|| format!("parsing the {name} template"))?;

    let primary = doc
        .pointer_mut("/spec/model/primary")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow!("{name}: template has no spec.model.primary"))?;
    primary.insert("provider".into(), cfg.model_provider.clone().into());
    primary.insert("model".into(), cfg.model_name.clone().into());
    primary.insert("context_window".into(), cfg.context_window.into());
    if cfg.model_provider == "ollama" {
        let params = primary
            .entry("parameters")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| anyhow!("{name}: spec.model.primary.parameters is not a mapping"))?;
        params.insert("num_ctx".into(), cfg.context_window.into());
    }

    let memory = memory
        .to_str()
        .ok_or_else(|| anyhow!("the memory path {} is not UTF-8", memory.display()))?;
    let spec = doc
        .pointer_mut("/spec")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow!("{name}: template has no spec"))?;
    spec.insert(
        "memory".into(),
        json!({"conversational": {"backend": "sqlite", "connection": {"path": memory}}}),
    );

    let entry = doc
        .pointer_mut("/spec/tools")
        .and_then(Value::as_array_mut)
        .and_then(|tools| {
            tools
                .iter_mut()
                .find(|t| t["type"] == "mcp" && t["name"] == "orrery")
        })
        .ok_or_else(|| anyhow!("{name}: template has no `orrery` mcp tool"))?;
    let catalog = tool_catalog(true);
    let mut tools = vec![];
    let mut confirm = vec![];
    for tool in entry["tools"].as_array().into_iter().flatten() {
        let tool = tool
            .as_str()
            .ok_or_else(|| anyhow!("{name}: tool names in the template must be strings"))?;
        let info = catalog
            .iter()
            .find(|i| i.name == tool)
            .ok_or_else(|| anyhow!("{name}: `{tool}` is not one of Orrery's tools"))?;
        tools.push(json!({
            "name": info.name,
            "description": info.description,
            "input_schema": info.input_schema,
            "writes": info.writes,
        }));
        if info.writes {
            confirm.push(info.name);
        }
    }
    entry["tools"] = tools.into();
    entry["confirm"] = confirm.into();
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{PaneBridge, tool_catalog};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};

    /// A memory file for the manifests of tests that do not look at it.
    fn mem() -> std::path::PathBuf {
        std::env::temp_dir().join("orrery-test-memory.db")
    }

    fn orrery_entry(manifest: &Value) -> &Value {
        manifest["spec"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["type"] == "mcp" && t["name"] == "orrery")
            .expect("an orrery mcp tool entry")
    }

    const WRITE_TOOLS: [&str; 5] = [
        "write_file",
        "edit_file",
        "run_command",
        "send_to_pane",
        "spawn_pane",
    ];

    /// The core runs a gated call only when the model re-issues it, identical, after the human
    /// "si": every bundled agent's prompt says so (a small model does not guess it).
    #[test]
    fn every_prompt_explains_si_and_no() {
        for name in AGENTS {
            let doc = manifest(name, &AstromeshConfig::default(), &mem()).unwrap();
            let system = doc["spec"]["prompts"]["system"].as_str().unwrap();
            for needle in [
                "confirmacion_requerida",
                "\"si\"",
                "\"no\"",
                "exactly the same arguments",
            ] {
                assert!(system.contains(needle), "{name}: no {needle} in\n{system}");
            }
        }
    }

    #[test]
    fn manifest_lists_catalog_tools_and_confirms_all_writes() {
        let expected: [(&str, &[&str]); 3] = [
            (
                "orrery-coder",
                &[
                    "read_file",
                    "write_file",
                    "edit_file",
                    "list_files",
                    "grep",
                    "run_command",
                ],
            ),
            (
                "orrery-reviewer",
                &["read_file", "list_files", "grep", "run_command"],
            ),
            (
                "orrery-supervisor",
                &[
                    "list_panes",
                    "read_pane",
                    "send_to_pane",
                    "spawn_pane",
                    "wait_pane",
                    "read_file",
                    "grep",
                ],
            ),
        ];
        let catalog = tool_catalog(true);
        for (agent, names) in expected {
            let m = manifest(agent, &AstromeshConfig::default(), &mem()).unwrap();
            assert_eq!(m["metadata"]["name"], agent);
            let entry = orrery_entry(&m);
            assert_eq!(entry["connection"], "orrery");
            assert_eq!(entry["path"], "/mcp");
            assert_eq!(entry["auth"], serde_json::json!({"scheme": "bearer"}));
            let tools = entry["tools"].as_array().unwrap();
            let listed: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
            assert_eq!(listed, names, "{agent}");
            for t in tools {
                let info = catalog.iter().find(|i| i.name == t["name"]).unwrap();
                assert_eq!(t["description"], info.description);
                assert_eq!(t["input_schema"], info.input_schema);
                assert_eq!(t["input_schema"]["type"], "object");
                assert_eq!(t["writes"], info.writes);
            }
            let confirm: Vec<&str> = entry["confirm"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c.as_str().unwrap())
                .collect();
            let writes: Vec<&str> = tools
                .iter()
                .filter(|t| t["writes"] == true)
                .map(|t| t["name"].as_str().unwrap())
                .collect();
            assert_eq!(confirm, writes, "{agent}");
            for w in WRITE_TOOLS {
                assert_eq!(listed.contains(&w), confirm.contains(&w), "{agent}: {w}");
            }
        }
    }

    /// Every agent keeps its conversation in the one sqlite file of the project, by absolute path
    /// (the runtime does not run in the project). Injected here, not written in the templates.
    #[test]
    fn manifest_declares_sqlite_memory_in_the_project() {
        let project = tempfile::tempdir().unwrap();
        let db = memory_db(project.path()).unwrap();
        assert!(db.is_absolute(), "{}", db.display());
        assert_eq!(
            db,
            dunce::canonicalize(project.path())
                .unwrap()
                .join(".orrery")
                .join("memory.db")
        );
        for agent in AGENTS {
            assert!(!template(agent).unwrap().contains("memory"), "{agent}");
            let m = manifest(agent, &AstromeshConfig::default(), &db).unwrap();
            assert_eq!(
                m["spec"]["memory"],
                json!({"conversational": {
                    "backend": "sqlite",
                    "connection": {"path": db.to_str().unwrap()},
                }}),
                "{agent}"
            );
        }
        assert!(AstromeshConfig::default().core.contains("[mcp,sqlite]"));
    }

    #[test]
    fn manifest_injects_model() {
        let cfg = AstromeshConfig {
            model_provider: "openai".into(),
            model_name: "gpt-test".into(),
            ..AstromeshConfig::default()
        };
        for agent in AGENTS {
            let m = manifest(agent, &cfg, &mem()).unwrap();
            assert_eq!(m["spec"]["model"]["primary"]["provider"], "openai");
            assert_eq!(m["spec"]["model"]["primary"]["model"], "gpt-test");
        }
        assert!(manifest("nope", &cfg, &mem()).is_err());
    }

    /// The core cannot tell a local model's context window, and Ollama silently truncates a prompt
    /// longer than its `num_ctx` (4096 by default): every manifest declares the window, and with
    /// `ollama` also sends it as `num_ctx`.
    #[test]
    fn manifest_declares_context_window() {
        assert_eq!(AstromeshConfig::default().context_window, 16384);
        let ollama = AstromeshConfig {
            context_window: 32768,
            ..AstromeshConfig::default()
        };
        let openai = AstromeshConfig {
            model_provider: "openai".into(),
            ..ollama.clone()
        };
        for agent in AGENTS {
            let primary = &manifest(agent, &ollama, &mem()).unwrap()["spec"]["model"]["primary"];
            assert_eq!(primary["context_window"], 32768, "{agent}");
            assert_eq!(primary["parameters"]["num_ctx"], 32768, "{agent}");

            let primary = &manifest(agent, &openai, &mem()).unwrap()["spec"]["model"]["primary"];
            assert_eq!(primary["context_window"], 32768, "{agent}");
            assert!(primary.get("parameters").is_none(), "{agent}");
        }
    }

    /// The model sees each tool as `orrery_<name>` (the core's `nombre_de_tool("orrery", name)`),
    /// so a prompt that names a tool must use that name, and only for tools the agent has.
    #[test]
    fn prompts_only_name_tools_the_agent_has() {
        let registered = regex::Regex::new(r"\borrery_\w+").unwrap();
        let catalog = tool_catalog(true);
        for agent in AGENTS {
            let m = manifest(agent, &AstromeshConfig::default(), &mem()).unwrap();
            let prompt = m["spec"]["prompts"]["system"].as_str().unwrap();
            let has: Vec<String> = orrery_entry(&m)["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| format!("orrery_{}", t["name"].as_str().unwrap()))
                .collect();
            for named in registered.find_iter(prompt) {
                assert!(
                    has.iter().any(|h| h == named.as_str()),
                    "{agent}: the prompt names {} but the agent has {has:?}",
                    named.as_str()
                );
            }
            for info in &catalog {
                let bare = regex::Regex::new(&format!(r"\b{}\b", info.name)).unwrap();
                assert!(
                    !bare.is_match(prompt),
                    "{agent}: the prompt names `{}`, not `orrery_{}`",
                    info.name,
                    info.name
                );
            }
        }
        let supervisor =
            manifest("orrery-supervisor", &AstromeshConfig::default(), &mem()).unwrap();
        let prompt = supervisor["spec"]["prompts"]["system"].as_str().unwrap();
        assert!(prompt.contains("orrery_spawn_pane"), "{prompt}");
    }

    /// A request the stub saw: method, URL, body.
    type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

    /// A stub runtime on `127.0.0.1`: answers each request with `answer(method, url)`.
    fn stub(answer: fn(&str, &str) -> u16) -> (String, Seen) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let seen: Seen = Arc::default();
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                let method = request.method().to_string();
                let path = request.url().to_string();
                let status = answer(&method, &path);
                log.lock().unwrap().push((method, path, body));
                let response =
                    tiny_http::Response::from_string("{\"agents\": []}").with_status_code(status);
                let _ = request.respond(response);
            }
        });
        (url, seen)
    }

    fn empty_path() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn url_config_skips_spawn() {
        let (url, seen) = stub(|_, _| 200);
        let project = tempfile::tempdir().unwrap();
        let no_uvx = empty_path();
        let cfg = AstromeshConfig {
            url: Some(format!("{url}/")),
            ..AstromeshConfig::default()
        };
        let runtime = connect_in(&cfg, project.path(), None, no_uvx.path().as_os_str()).unwrap();
        assert_eq!(runtime.base_url, url);
        assert!(!project.path().join(".orrery").join(LOG_FILE).exists());
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0, "GET");
        assert_eq!(seen[0].1, "/v1/agents");

        // ASTROMESH_URL works the same when the config has none.
        let (url, _) = stub(|_, _| 200);
        let runtime = connect_in(
            &AstromeshConfig::default(),
            project.path(),
            Some(url.clone()),
            no_uvx.path().as_os_str(),
        )
        .unwrap();
        assert_eq!(runtime.base_url, url);
    }

    #[test]
    fn url_that_does_not_answer_is_an_error() {
        let (url, _) = stub(|_, _| 503);
        let project = tempfile::tempdir().unwrap();
        let cfg = AstromeshConfig {
            url: Some(url.clone()),
            ..AstromeshConfig::default()
        };
        let Err(e) = connect_in(&cfg, project.path(), None, empty_path().path().as_os_str()) else {
            panic!("a runtime answering 503 is not ready");
        };
        assert!(format!("{e:#}").contains(&url), "{e:#}");
    }

    #[test]
    fn remote_url_rejected() {
        let project = tempfile::tempdir().unwrap();
        for (url, host) in [
            ("http://10.0.0.5:8000", "10.0.0.5"),
            ("http://astromesh.example.com", "astromesh.example.com"),
            ("http://127.0.0.2:8000", "127.0.0.2"),
            ("http://[::2]:8000", "::2"),
            (
                "http://127.0.0.1@evil.example.com",
                "127.0.0.1@evil.example.com",
            ),
            (
                "http://localhost.evil.example.com",
                "localhost.evil.example.com",
            ),
        ] {
            for (cfg_url, env_url) in [(Some(url.to_string()), None), (None, Some(url.to_string()))]
            {
                let cfg = AstromeshConfig {
                    url: cfg_url,
                    ..AstromeshConfig::default()
                };
                let Err(e) = connect_in(
                    &cfg,
                    project.path(),
                    env_url,
                    empty_path().path().as_os_str(),
                ) else {
                    panic!("{url} is not loopback");
                };
                let msg = format!("{e:#}");
                assert!(msg.contains(&format!("`{host}`")), "{msg}");
                assert!(
                    msg.contains("not loopback") && msg.contains("token"),
                    "{msg}"
                );
            }
        }
        let Err(e) = require_loopback("https://127.0.0.1:8000") else {
            panic!("only http:// is accepted");
        };
        assert!(format!("{e:#}").contains("http://"), "{e:#}");
    }

    #[test]
    fn loopback_urls_accepted() {
        for url in [
            "http://127.0.0.1:8000",
            "http://127.0.0.1",
            "http://[::1]:8000",
            "http://localhost:8000",
            "http://LOCALHOST:8000/",
            "http://localhost:8000/prefix",
        ] {
            require_loopback(url).unwrap_or_else(|e| panic!("{url}: {e:#}"));
        }
        // And the whole connect path takes one (the stub listens on 127.0.0.1).
        let (url, _) = stub(|_, _| 200);
        let project = tempfile::tempdir().unwrap();
        let runtime = connect_in(
            &AstromeshConfig::default(),
            project.path(),
            Some(url.replace("127.0.0.1", "localhost")),
            empty_path().path().as_os_str(),
        );
        assert!(runtime.is_ok(), "{:#}", runtime.err().unwrap());
    }

    #[test]
    fn a_killed_switch_refuses_to_arm() {
        let kill = KillSwitch::default();
        assert!(!kill.cancelled());
        assert!(kill.arm(None));
        kill.disarm();
        kill.kill();
        assert!(kill.cancelled());
        assert!(
            !kill.arm(None),
            "a runtime armed after kill() must be stopped by its starter"
        );
    }

    /// A fake `uvx` in a fresh PATH dir that runs `script`.
    #[cfg(unix)]
    fn fake_uvx(script: &str) -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        let uvx = bin.path().join("uvx");
        fs::write(&uvx, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&uvx, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    /// `kill()` before the runtime is spawned (Orrery quit while the MCP server was starting):
    /// the start refuses to spawn it.
    #[cfg(unix)]
    #[test]
    fn killed_before_spawn_starts_nothing() {
        let project = tempfile::tempdir().unwrap();
        let marker = project.path().join("ran");
        let bin = fake_uvx(&format!("touch '{}'\nsleep 300", marker.display()));
        let kill = KillSwitch::default();
        kill.kill();
        let Err(e) = connect_watched_in(
            &AstromeshConfig::default(),
            project.path(),
            None,
            bin.path().as_os_str(),
            &kill,
        ) else {
            panic!("a killed switch must not start a runtime");
        };
        assert!(format!("{e:#}").contains("quitting"), "{e:#}");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!marker.exists(), "the runtime was spawned");
        assert_eq!(kill.armed(), None);
    }

    /// A runtime that exits before it is ready is reaped by `start`; its group id must not stay
    /// in the switch, where a later `kill()` would signal whoever reuses it.
    #[cfg(unix)]
    #[test]
    fn a_runtime_that_exits_is_disarmed() {
        let project = tempfile::tempdir().unwrap();
        let bin = fake_uvx("exit 3");
        let kill = KillSwitch::default();
        let Err(e) = connect_watched_in(
            &AstromeshConfig::default(),
            project.path(),
            None,
            bin.path().as_os_str(),
            &kill,
        ) else {
            panic!("the fake runtime exits");
        };
        assert!(format!("{e:#}").contains("exited"), "{e:#}");
        assert_eq!(kill.armed(), None);
    }

    #[test]
    fn missing_uvx_gives_clear_error() {
        let project = tempfile::tempdir().unwrap();
        let no_uvx = empty_path();
        let Err(e) = connect_in(
            &AstromeshConfig::default(),
            project.path(),
            None,
            no_uvx.path().as_os_str(),
        ) else {
            panic!("connect must fail without uvx");
        };
        let msg = format!("{e:#}");
        assert!(msg.contains("uvx"), "{msg}");
        assert!(msg.contains("[astromesh] url"), "{msg}");
    }

    fn mcp_with_panes(root: &Path) -> McpServer {
        let (tx, _rx) = mpsc::channel();
        McpServer::start(root.to_path_buf(), Some(PaneBridge(tx))).unwrap()
    }

    #[test]
    fn register_put_on_409() {
        // The create answers 409; the replace and the deploys pass.
        let (url, seen) = stub(|method, path| {
            if method == "POST" && path == "/v1/agents" {
                409
            } else {
                200
            }
        });
        let project = tempfile::tempdir().unwrap();
        let mcp = mcp_with_panes(project.path());
        let cfg = AstromeshConfig {
            url: Some(url),
            ..AstromeshConfig::default()
        };
        let runtime =
            connect_in(&cfg, project.path(), None, empty_path().path().as_os_str()).unwrap();
        let names = runtime.register_agents(&mcp, &cfg, project.path()).unwrap();
        assert_eq!(names, AGENTS);
        let seen = seen.lock().unwrap();
        let calls: Vec<(&str, &str)> = seen[1..]
            .iter()
            .map(|(m, p, _)| (m.as_str(), p.as_str()))
            .collect();
        let mut expected = vec![];
        for agent in AGENTS {
            expected.push(("POST", "/v1/agents".to_string()));
            expected.push(("PUT", format!("/v1/agents/{agent}")));
            expected.push(("POST", format!("/v1/agents/{agent}/deploy")));
        }
        let expected: Vec<(&str, &str)> = expected.iter().map(|(m, p)| (*m, p.as_str())).collect();
        assert_eq!(calls, expected);
        // POST and PUT carry the full manifest; the token never appears in it.
        let put: Value = serde_json::from_str(&seen[2].2).unwrap();
        assert_eq!(
            put,
            manifest(AGENTS[0], &cfg, &memory_db(project.path()).unwrap()).unwrap()
        );
        assert!(seen.iter().all(|(_, _, body)| !body.contains(&mcp.token)));
    }

    #[test]
    fn register_reports_a_rejected_manifest() {
        let (url, _) = stub(|method, path| match (method, path.ends_with("/deploy")) {
            ("POST", true) => 400,
            ("POST", false) => 201,
            _ => 200,
        });
        let project = tempfile::tempdir().unwrap();
        let mcp = mcp_with_panes(project.path());
        let cfg = AstromeshConfig {
            url: Some(url),
            ..AstromeshConfig::default()
        };
        let runtime =
            connect_in(&cfg, project.path(), None, empty_path().path().as_os_str()).unwrap();
        let Err(e) = runtime.register_agents(&mcp, &cfg, project.path()) else {
            panic!("a rejected deploy must fail");
        };
        let msg = format!("{e:#}");
        assert!(msg.contains("orrery-coder") && msg.contains("400"), "{msg}");
    }

    #[test]
    fn register_skips_supervisor_without_pane_tools() {
        let (url, _) = stub(|method, _| if method == "POST" { 201 } else { 200 });
        let project = tempfile::tempdir().unwrap();
        let mcp = McpServer::start(project.path().to_path_buf(), None).unwrap();
        let cfg = AstromeshConfig {
            url: Some(url),
            ..AstromeshConfig::default()
        };
        let runtime =
            connect_in(&cfg, project.path(), None, empty_path().path().as_os_str()).unwrap();
        let names = runtime.register_agents(&mcp, &cfg, project.path()).unwrap();
        assert_eq!(names, ["orrery-coder", "orrery-reviewer"]);
    }

    #[test]
    fn connections_point_at_the_mcp_server_with_its_token() {
        let (url, _) = stub(|_, _| 200);
        let project = tempfile::tempdir().unwrap();
        let mcp = mcp_with_panes(project.path());
        let cfg = AstromeshConfig {
            url: Some(url),
            ..AstromeshConfig::default()
        };
        let runtime =
            connect_in(&cfg, project.path(), None, empty_path().path().as_os_str()).unwrap();
        assert_eq!(
            runtime.connections(&mcp),
            serde_json::json!({"orrery": {
                "base_url": format!("http://127.0.0.1:{}", mcp.port),
                "credential": mcp.token,
            }})
        );
    }

    /// Starts the real core with `uvx` and registers the agents. Needs `uv` and a core with
    /// Tasks 1–3: `ORRERY_CORE=D:\monaccode\astromesh` (the `[mcp,sqlite]` extras are added here).
    #[test]
    #[ignore = "needs uv and a local Astromesh core (ORRERY_CORE)"]
    fn registers_on_real_core() {
        let core = std::env::var("ORRERY_CORE").expect("ORRERY_CORE = path to the core");
        let project = tempfile::tempdir().unwrap();
        let cfg = AstromeshConfig {
            core: format!("{core}[mcp,sqlite]"),
            ..AstromeshConfig::default()
        };
        let path = std::env::var_os("PATH").unwrap_or_default();
        let runtime = connect_in(&cfg, project.path(), None, &path).unwrap();
        let mcp = mcp_with_panes(project.path());
        let names = runtime.register_agents(&mcp, &cfg, project.path()).unwrap();
        assert_eq!(names, AGENTS);

        // Only Orrery's agents: not the examples bundled with the core.
        let get = |path: &str| -> Value {
            runtime
                .http
                .get(&format!("{}{path}", runtime.base_url))
                .call()
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        };
        let listed = get("/v1/agents");
        let mut listed: Vec<&str> = listed["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        listed.sort_unstable();
        assert_eq!(listed, AGENTS);
        let reviewer = get("/v1/agents/orrery-reviewer");
        assert_eq!(orrery_entry(&reviewer)["confirm"], json!(["run_command"]));
        let db = memory_db(project.path()).unwrap();
        assert_eq!(
            reviewer["spec"]["memory"]["conversational"]["connection"]["path"],
            json!(db.to_str().unwrap())
        );
        // The core accepted the sqlite backend: it does not degrade it to "no memory".
        let log = fs::read_to_string(project.path().join(".orrery").join(LOG_FILE)).unwrap();
        assert!(!log.contains("SIN memoria"), "{log}");
        // The core reads the declared window: it does not fall back to trimming by turns only.
        assert_eq!(
            reviewer["spec"]["model"]["primary"]["context_window"],
            json!(cfg.context_window)
        );
        assert!(!log.contains("ventana de contexto"), "{log}");
        assert!(!log.contains("will be ignored"), "{log}");
    }

    #[test]
    fn runtime_config_tree_is_empty_of_agents() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join(RUNTIME_CONFIG_DIR).join("agents");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("old.agent.yaml"), "kind: Agent").unwrap();
        let config = runtime_config_tree(dir.path()).unwrap();
        assert_eq!(config, dir.path().join(RUNTIME_CONFIG_DIR));
        let agents: Vec<_> = fs::read_dir(config.join("agents")).unwrap().collect();
        assert!(agents.is_empty(), "{agents:?}");
    }

    /// A core spec uv cannot install fails with uv's reason in the error. Needs uv and network.
    #[test]
    #[ignore = "needs uv and network"]
    fn missing_core_package_shows_log_tail() {
        let project = tempfile::tempdir().unwrap();
        let cfg = AstromeshConfig {
            core: "astromesh[mcp]==0.0.0".into(),
            ..AstromeshConfig::default()
        };
        let path = std::env::var_os("PATH").unwrap_or_default();
        let Err(e) = connect_in(&cfg, project.path(), None, &path) else {
            panic!("astromesh 0.0.0 does not exist");
        };
        let msg = format!("{e:#}");
        assert!(msg.contains("exited") && msg.contains("0.0.0"), "{msg}");
        assert!(msg.contains("No solution found"), "{msg}");
    }
}

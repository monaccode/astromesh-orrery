//! Session model, pane presets and command resolution.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::runtime::AstromeshConfig;

const CURRENT_VERSION: u32 = 1;
const SESSION_FILE: &str = ".orrery/session.toml";

/// What a pane runs.
#[non_exhaustive]
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum PaneKind {
    Claude,
    Codex,
    Shell,
    Command,
    /// A chat with an Astromesh agent (`agent` names it); no process of its own.
    Agent,
}

/// One pane of a tab.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PaneSpec {
    pub kind: PaneKind,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub label: Option<String>,
    /// The Astromesh agent of a `kind = "agent"` pane.
    #[serde(default)]
    pub agent: Option<String>,
}

/// How a tab lays out its panes. `Vertical` is side by side.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Split {
    Vertical,
    Horizontal,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Tab {
    pub name: String,
    pub split: Split,
    pub panes: Vec<PaneSpec>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Session {
    pub version: u32,
    #[serde(default = "default_leader")]
    pub leader: String,
    #[serde(default = "default_idle_ms")]
    pub idle_ms: u64,
    #[serde(default)]
    pub tabs: Vec<Tab>,
    /// How Orrery reaches the Astromesh runtime for native agents.
    #[serde(default)]
    pub astromesh: AstromeshConfig,
}

fn default_leader() -> String {
    "ctrl+space".into()
}

fn default_idle_ms() -> u64 {
    1500
}

impl Session {
    /// A fresh session: one tab `main` with one shell pane.
    pub fn default_for(_project: &Path) -> Session {
        Session {
            version: CURRENT_VERSION,
            leader: default_leader(),
            idle_ms: default_idle_ms(),
            tabs: vec![Tab {
                name: "main".into(),
                split: Split::Vertical,
                panes: vec![PaneSpec {
                    kind: PaneKind::Shell,
                    command: None,
                    args: vec![],
                    cwd: None,
                    label: None,
                    agent: None,
                }],
            }],
            astromesh: AstromeshConfig::default(),
        }
    }

    /// Loads `<project>/.orrery/session.toml`. A missing file yields the default silently; an
    /// unreadable, corrupt or newer-version file is copied to `session.toml.bak` and replaced by
    /// the default, with a warning. A file without tabs gets the default tab, keeping its settings.
    pub fn load(project: &Path) -> (Session, Option<String>) {
        let path = project.join(SESSION_FILE);
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (Session::default_for(project), None);
            }
            Err(e) => {
                let warning = format!("could not read {}: {e}; using defaults", path.display());
                return (Session::default_for(project), Some(warning));
            }
        };
        let problem = match std::str::from_utf8(&bytes) {
            Err(e) => e.to_string(),
            Ok(text) => match toml::from_str::<Session>(text) {
                Ok(mut s) if s.version <= CURRENT_VERSION => {
                    // No tabs would leave nothing to show or type into: start the default tab.
                    if s.tabs.is_empty() {
                        s.tabs = Session::default_for(project).tabs;
                    }
                    return (s, None);
                }
                Ok(s) => format!(
                    "version {} is newer than supported ({CURRENT_VERSION})",
                    s.version
                ),
                Err(e) => e.message().to_string(),
            },
        };
        let bak = path.with_extension("toml.bak");
        let backup_note = match fs::write(&bak, &bytes) {
            Ok(()) => format!("original saved to {}", bak.display()),
            Err(e) => format!("could not back it up: {e}"),
        };
        let warning = format!(
            "{} is invalid ({problem}); {backup_note}; using defaults",
            path.display()
        );
        (Session::default_for(project), Some(warning))
    }

    /// Writes `<project>/.orrery/session.toml`, creating the directory.
    pub fn save(&self, project: &Path) -> Result<()> {
        let path = project.join(SESSION_FILE);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let text = toml::to_string_pretty(self).context("serializing session")?;
        fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
    }
}

/// A fully resolved process to spawn in a pane.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

/// Resolves `name` against the real `PATH` (honoring `PATHEXT` on Windows).
pub fn resolve_command(name: &str) -> Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let cwd = std::env::current_dir().context("reading current directory")?;
    resolve_command_in(name, &path, &cwd)
}

/// Resolves `name` against the given search `path` (a `PATH`-style list).
pub fn resolve_command_in(name: &str, path: &OsStr, cwd: &Path) -> Result<PathBuf> {
    which::which_in(name, Some(path), cwd).map_err(|e| anyhow!("command `{name}` not found: {e}"))
}

/// Wraps Windows script shims so they can be spawned: `.cmd`/`.bat` run through `cmd.exe /c`,
/// `.ps1` through `powershell.exe -NoLogo -File`. Anything else is returned unchanged.
fn wrap_shim(resolved: PathBuf, args: Vec<String>) -> (PathBuf, Vec<String>) {
    let ext = resolved
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    let path = resolved.to_string_lossy().into_owned();
    match ext.as_deref() {
        Some("cmd" | "bat") => {
            let mut full = vec!["/c".to_string(), path];
            full.extend(args);
            (PathBuf::from("cmd.exe"), full)
        }
        Some("ps1") => {
            let mut full = vec!["-NoLogo".to_string(), "-File".to_string(), path];
            full.extend(args);
            (PathBuf::from("powershell.exe"), full)
        }
        _ => (resolved, args),
    }
}

fn shell_program(path: &OsStr, cwd: &Path) -> Result<PathBuf> {
    if cfg!(windows) {
        resolve_command_in("pwsh", path, cwd)
            .or_else(|_| resolve_command_in("powershell.exe", path, cwd))
    } else {
        Ok(std::env::var_os("SHELL")
            .filter(|s| !s.is_empty())
            .map_or_else(|| PathBuf::from("/bin/sh"), PathBuf::from))
    }
}

fn launch_in(spec: &PaneSpec, project: &Path, path: &OsStr) -> Result<Launch> {
    let cwd = match &spec.cwd {
        Some(c) => project.join(c),
        None => project.to_path_buf(),
    };
    let program = match spec.kind {
        PaneKind::Claude => resolve_command_in("claude", path, &cwd)?,
        PaneKind::Codex => resolve_command_in("codex", path, &cwd)?,
        PaneKind::Shell => shell_program(path, &cwd)?,
        PaneKind::Agent => bail!("an agent pane does not run a process"),
        PaneKind::Command => {
            let name = spec
                .command
                .as_deref()
                .ok_or_else(|| anyhow!("pane of kind `command` has no `command`"))?;
            resolve_command_in(name, path, &cwd)?
        }
    };
    let (program, args) = wrap_shim(program, spec.args.clone());
    Ok(Launch { program, args, cwd })
}

/// Builds the process to spawn for a pane, resolving its program on the real `PATH`.
pub fn launch_for(spec: &PaneSpec, project: &Path) -> Result<Launch> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    launch_in(spec, project, &path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn two_tab_session() -> Session {
        let mut s = Session::default_for(Path::new("."));
        s.tabs.push(Tab {
            name: "agents".into(),
            split: Split::Horizontal,
            panes: vec![
                PaneSpec {
                    kind: PaneKind::Claude,
                    command: None,
                    args: vec!["--resume".into()],
                    cwd: Some(PathBuf::from("sub")),
                    label: Some("lead".into()),
                    agent: None,
                },
                PaneSpec {
                    kind: PaneKind::Command,
                    command: Some("echo".into()),
                    args: vec![],
                    cwd: None,
                    label: None,
                    agent: None,
                },
            ],
        });
        s
    }

    #[test]
    fn default_session_has_one_shell_tab() {
        let s = Session::default_for(Path::new("."));
        assert_eq!(s.version, 1);
        assert_eq!(s.leader, "ctrl+space");
        assert_eq!(s.idle_ms, 1500);
        assert_eq!(s.tabs.len(), 1);
        assert_eq!(s.tabs[0].name, "main");
        assert_eq!(s.tabs[0].panes.len(), 1);
        assert_eq!(s.tabs[0].panes[0].kind, PaneKind::Shell);
    }

    #[test]
    fn save_then_load_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let s = two_tab_session();
        s.save(dir.path()).unwrap();
        let (loaded, warning) = Session::load(dir.path());
        assert_eq!(loaded, s);
        assert_eq!(warning, None);
    }

    #[test]
    fn agent_pane_roundtrips_and_needs_no_process() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Session::default_for(dir.path());
        let agent = PaneSpec {
            kind: PaneKind::Agent,
            command: None,
            args: vec![],
            cwd: None,
            label: None,
            agent: Some("orrery-reviewer".into()),
        };
        s.tabs[0].panes.push(agent.clone());
        s.save(dir.path()).unwrap();
        let text = fs::read_to_string(dir.path().join(SESSION_FILE)).unwrap();
        assert!(text.contains("kind = \"agent\""), "{text}");
        assert!(text.contains("agent = \"orrery-reviewer\""), "{text}");
        let (loaded, warning) = Session::load(dir.path());
        assert_eq!((loaded, warning), (s, None));
        assert!(launch_for(&agent, dir.path()).is_err());
    }

    #[test]
    fn missing_file_gives_default_without_warning() {
        let dir = tempfile::tempdir().unwrap();
        let (loaded, warning) = Session::load(dir.path());
        assert_eq!(loaded, Session::default_for(dir.path()));
        assert_eq!(warning, None);
    }

    #[test]
    fn empty_tabs_load_the_default_tab_and_keep_settings() {
        let dir = tempfile::tempdir().unwrap();
        let orrery = dir.path().join(".orrery");
        fs::create_dir_all(&orrery).unwrap();
        let text = "version = 1\nleader = \"ctrl+g\"\nidle_ms = 900\ntabs = []\n";
        fs::write(orrery.join("session.toml"), text).unwrap();
        let (loaded, warning) = Session::load(dir.path());
        assert_eq!(warning, None);
        assert_eq!((loaded.leader.as_str(), loaded.idle_ms), ("ctrl+g", 900));
        assert_eq!(loaded.tabs, Session::default_for(dir.path()).tabs);
    }

    #[test]
    fn corrupt_file_gives_default_warning_and_backup() {
        let dir = tempfile::tempdir().unwrap();
        let orrery = dir.path().join(".orrery");
        fs::create_dir_all(&orrery).unwrap();
        fs::write(orrery.join("session.toml"), b"not = [valid").unwrap();
        let (loaded, warning) = Session::load(dir.path());
        assert_eq!(loaded, Session::default_for(dir.path()));
        assert!(warning.unwrap().contains("session.toml"));
        assert_eq!(
            fs::read(orrery.join("session.toml.bak")).unwrap(),
            b"not = [valid"
        );
    }

    #[test]
    fn newer_version_is_treated_as_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let orrery = dir.path().join(".orrery");
        fs::create_dir_all(&orrery).unwrap();
        fs::write(orrery.join("session.toml"), "version = 99\n").unwrap();
        let (loaded, warning) = Session::load(dir.path());
        assert_eq!(loaded, Session::default_for(dir.path()));
        assert!(warning.is_some());
        assert!(orrery.join("session.toml.bak").exists());
    }

    #[test]
    fn hand_written_file_may_omit_optional_fields() {
        let dir = tempfile::tempdir().unwrap();
        let orrery = dir.path().join(".orrery");
        fs::create_dir_all(&orrery).unwrap();
        fs::write(
            orrery.join("session.toml"),
            "version = 1\n[[tabs]]\nname = \"t\"\nsplit = \"vertical\"\n[[tabs.panes]]\nkind = \"codex\"\n",
        )
        .unwrap();
        let (loaded, warning) = Session::load(dir.path());
        assert_eq!(warning, None);
        assert_eq!(loaded.tabs[0].panes[0].kind, PaneKind::Codex);
        assert_eq!(loaded.leader, "ctrl+space");
    }

    #[test]
    fn astromesh_section_is_optional_and_partial() {
        let dir = tempfile::tempdir().unwrap();
        let orrery = dir.path().join(".orrery");
        fs::create_dir_all(&orrery).unwrap();
        fs::write(orrery.join("session.toml"), "version = 1\n").unwrap();
        let (loaded, _) = Session::load(dir.path());
        assert_eq!(loaded.astromesh, AstromeshConfig::default());
        fs::write(
            orrery.join("session.toml"),
            "version = 1\n[astromesh]\ncore = 'D:\\core[mcp]'\nmodel_name = \"m\"\n",
        )
        .unwrap();
        let (loaded, warning) = Session::load(dir.path());
        assert_eq!(warning, None);
        assert_eq!(loaded.astromesh.core, r"D:\core[mcp]");
        assert_eq!(loaded.astromesh.model_name, "m");
        assert_eq!(loaded.astromesh.model_provider, "ollama");
        assert_eq!(loaded.astromesh.url, None);
    }

    #[test]
    fn command_kind_without_command_is_error() {
        let spec = PaneSpec {
            kind: PaneKind::Command,
            command: None,
            args: vec![],
            cwd: None,
            label: None,
            agent: None,
        };
        assert!(launch_for(&spec, Path::new(".")).is_err());
    }

    #[test]
    fn relative_cwd_resolves_against_project() {
        let dir = tempfile::tempdir().unwrap();
        let spec = PaneSpec {
            kind: PaneKind::Shell,
            command: None,
            args: vec![],
            cwd: Some(PathBuf::from("sub")),
            label: None,
            agent: None,
        };
        let launch = launch_for(&spec, dir.path()).unwrap();
        assert_eq!(launch.cwd, dir.path().join("sub"));
        let none = PaneSpec { cwd: None, ..spec };
        assert_eq!(launch_for(&none, dir.path()).unwrap().cwd, dir.path());
    }

    #[test]
    fn shims_are_wrapped_by_extension() {
        let (p, a) = wrap_shim(PathBuf::from("x.CMD"), vec!["a".into()]);
        assert_eq!(p, PathBuf::from("cmd.exe"));
        assert_eq!(a, vec!["/c", "x.CMD", "a"]);
        let (p, a) = wrap_shim(PathBuf::from("x.ps1"), vec!["a".into()]);
        assert_eq!(p, PathBuf::from("powershell.exe"));
        assert_eq!(a, vec!["-NoLogo", "-File", "x.ps1", "a"]);
        let (p, a) = wrap_shim(PathBuf::from("x.exe"), vec!["a".into()]);
        assert_eq!(p, PathBuf::from("x.exe"));
        assert_eq!(a, vec!["a"]);
    }

    #[cfg(windows)]
    #[test]
    fn cmd_shim_runs_through_cmd_exe() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("fake.cmd"), "@echo off\r\n").unwrap();
        let spec = PaneSpec {
            kind: PaneKind::Command,
            command: Some("fake".into()),
            args: vec![],
            cwd: None,
            label: None,
            agent: None,
        };
        let launch = launch_in(&spec, dir.path(), dir.path().as_os_str()).unwrap();
        assert!(launch.program.ends_with("cmd.exe"));
        assert_eq!(launch.args[0], "/c");
    }
}

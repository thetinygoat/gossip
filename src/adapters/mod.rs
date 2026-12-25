//! What Gossip needs to know about each agent client.
//!
//! Supporting another client means implementing [`Adapter`] and adding it to
//! [`ALL`]. The rest of Gossip does not mention any client by name.

mod claude;
mod codex;
mod command_hooks;
mod opencode;

use anyhow::{Context, Result, bail};
use rmcp::model::JsonObject;
use std::path::{Path, PathBuf};
use std::process::Command;

pub static ALL: &[&dyn Adapter] = &[&claude::Claude, &codex::Codex, &opencode::OpenCode];

pub fn by_id(id: &str) -> Option<&'static dyn Adapter> {
    ALL.iter().copied().find(|a| a.id() == id)
}

pub trait Adapter: Sync {
    /// Used on the command line and in agent names, such as `website-codex`.
    fn id(&self) -> &'static str;

    /// The client's name for people.
    fn label(&self) -> &'static str;

    fn find(&self) -> Found;

    /// The session behind an MCP tool call, from the call's `_meta` if the client
    /// puts it there, or else from the environment it gave the MCP server.
    fn session(&self, meta: &JsonObject) -> Session;

    /// For clients whose idle sessions are woken by running a command.
    fn wake(&self, _session: &str) -> Option<Command> {
        None
    }

    /// Whether [`Adapter::wake`] does anything.
    fn wakes_by_command(&self) -> bool {
        false
    }

    /// What the user can do if tool calls arrive from a session but its hooks never ran.
    fn hooks_help(&self) -> &'static str {
        "restart this session, so that it loads Gossip's hooks"
    }

    /// What `gossip setup` changes. Must be safe to repeat.
    fn install(&self, gossip: &Path, options: &Options) -> Result<Vec<Change>>;

    /// What `gossip setup --remove` changes.
    fn remove(&self) -> Result<Vec<Change>>;
}

pub enum Found {
    Ready,
    Missing,
    /// Installed, but Gossip cannot support it; the reason is for the user.
    Unsupported(String),
}

/// How sure we are about which session a tool call came from.
pub enum Session {
    /// The call itself says so.
    Call(String),
    /// The environment says so, which can be out of date.
    Environment(String),
    Unknown,
}

#[derive(Default)]
pub struct Options {
    /// Let agents use the Gossip tools without asking each time.
    pub allow_tools: bool,
}

pub enum Change {
    Write {
        path: PathBuf,
        contents: String,
        why: &'static str,
    },
    Delete {
        path: PathBuf,
    },
    Run {
        program: PathBuf,
        args: Vec<String>,
        may_fail: bool,
    },
    /// Something the user has to do or know.
    Note(String),
}

impl Change {
    fn run(program: &Path, args: &[&str]) -> Self {
        let args = args.iter().map(|a| a.to_string()).collect();
        Change::Run {
            program: program.into(),
            args,
            may_fail: false,
        }
    }

    /// A command that fails when there is nothing to do.
    fn try_run(program: &Path, args: &[&str]) -> Self {
        let args = args.iter().map(|a| a.to_string()).collect();
        Change::Run {
            program: program.into(),
            args,
            may_fail: true,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Change::Write { path, why, .. } => format!("write {} ({why})", path.display()),
            Change::Delete { path } => format!("delete {}", path.display()),
            Change::Run { program, args, .. } => {
                let name = program.file_name().unwrap_or_default().to_string_lossy();
                format!("run {name} {}", args.join(" "))
            }
            Change::Note(note) => format!("note: {note}"),
        }
    }

    pub fn apply(&self) -> Result<()> {
        match self {
            Change::Write { path, contents, .. } => write_with_backup(path, contents),
            Change::Delete { path } => std::fs::remove_file(path)
                .with_context(|| format!("cannot delete {}", path.display())),
            Change::Run {
                program,
                args,
                may_fail,
            } => {
                let out = Command::new(program)
                    .args(args)
                    .output()
                    .with_context(|| format!("cannot run {}", program.display()))?;
                if !out.status.success() && !may_fail {
                    let error = String::from_utf8_lossy(&out.stderr);
                    bail!("{} failed: {}", self.describe(), error.trim());
                }
                Ok(())
            }
            Change::Note(_) => Ok(()),
        }
    }
}

/// Replaces a file in one step, keeping the previous version next to it.
fn write_with_backup(path: &Path, contents: &str) -> Result<()> {
    // Repeating setup must not replace the backup with a copy of our own work.
    if read_if_present(path)?.as_deref() == Some(contents) {
        return Ok(());
    }
    // Settings are often symlinks into a dotfiles folder; change the real file.
    let path = &path.canonicalize().unwrap_or_else(|_| path.into());
    let sibling = |suffix: &str| {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(suffix);
        path.with_file_name(name)
    };
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temporary = sibling(".gossip-new");
        std::fs::write(&temporary, contents)?;
        if path.exists() {
            std::fs::copy(path, sibling(".gossip-backup"))?;
            std::fs::set_permissions(&temporary, std::fs::metadata(path)?.permissions())?;
        }
        std::fs::rename(&temporary, path)
    };
    write().with_context(|| format!("cannot write {}", path.display()))
}

fn read_if_present(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Finds a program on `PATH`.
fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

/// The first `x.y.z` that `program --version` prints.
fn version(program: &Path) -> Option<(u32, u32, u32)> {
    let out = Command::new(program).arg("--version").output().ok()?;
    parse_version(&String::from_utf8_lossy(&out.stdout))
}

fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    text.split_whitespace().find_map(|word| {
        let word = word.trim_start_matches('v').split(['-', '+']).next()?;
        let mut parts = word.split('.').map(|p| p.parse().ok());
        Some((parts.next()??, parts.next()??, parts.next()??))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("2.1.358 (Claude Code)"), Some((2, 1, 358)));
        assert_eq!(
            parse_version("codex-cli 0.180.0-alpha.5.1"),
            Some((0, 180, 0))
        );
        assert_eq!(parse_version("opencode v2.6.7"), Some((2, 6, 7)));
        assert_eq!(parse_version("unknown"), None);
    }

    #[test]
    fn writing_keeps_a_backup_and_follows_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real.json"), dir.path().join("link.json"));
        std::fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_with_backup(&link, "new").unwrap();
        write_with_backup(&link, "new").unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        let backup = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("real.json.gossip-backup");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), "old");
    }
}

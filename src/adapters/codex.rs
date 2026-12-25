//! Codex, in the terminal and in the ChatGPT desktop app.
//!
//! Hooks deliver mentions. An idle session is woken with `codex queue`, which every
//! running Codex checks; that prompt only announces a mention, and the hook that
//! runs with it delivers the text.

use super::{Adapter, Change, Found, Options, Session, command_hooks, which};
use crate::{config, text};
use anyhow::{Context, Result};
use rmcp::model::JsonObject;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Codex;

/// The copy of Codex inside the ChatGPT app, for people who only have that.
const BUNDLED: &str =
    "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex";

fn program() -> Option<PathBuf> {
    which("codex").or_else(|| Some(PathBuf::from(BUNDLED)).filter(|p| p.is_file()))
}

/// The Codex that started this process, so that the command which wakes a session
/// is the same version as the session.
fn parent_program() -> Option<PathBuf> {
    let parent = std::os::unix::process::parent_id().to_string();
    let out = Command::new("ps")
        .args(["-o", "comm=", "-p", &parent])
        .output()
        .ok()?;
    let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    (path.is_file() && path.file_name()?.to_str()?.starts_with("codex")).then_some(path)
}

fn hooks_path() -> Result<PathBuf> {
    let dir = match std::env::var_os("CODEX_HOME") {
        Some(dir) => dir.into(),
        None => config::home()?.join(".codex"),
    };
    Ok(dir.join("hooks.json"))
}

impl Adapter for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn label(&self) -> &'static str {
        "Codex"
    }

    fn find(&self) -> Found {
        match program() {
            Some(_) => Found::Ready,
            None => Found::Missing,
        }
    }

    fn session(&self, meta: &JsonObject) -> Session {
        match meta.get("threadId").and_then(Value::as_str) {
            Some(id) => Session::Call(id.into()),
            None => Session::Unknown,
        }
    }

    fn wakes_by_command(&self) -> bool {
        true
    }

    fn wake(&self, session: &str) -> Option<Command> {
        let mut command = Command::new(parent_program().or_else(program)?);
        command.args(["queue", "--thread", session, "--message", text::NUDGE]);
        Some(command)
    }

    fn hooks_help(&self) -> &'static str {
        "run `codex` in a terminal, type /hooks and trust the Gossip hooks, then quit and \
         reopen Codex"
    }

    fn install(&self, gossip: &Path, _options: &Options) -> Result<Vec<Change>> {
        let codex = program().context("codex is not installed")?;
        let path = hooks_path()?;
        let mut settings = command_hooks::load(&path)?;
        let command = command_hooks::command(gossip, self.id());
        let hook = |timeout: u32| {
            vec![json!({ "type": "command", "command": command, "timeout": timeout })]
        };
        let hooks = vec![
            ("SessionStart", hook(10)),
            ("UserPromptSubmit", hook(10)),
            ("PostToolUse", hook(10)),
            ("Stop", hook(10)),
            // Codex allows these at most three seconds.
            ("Interrupt", hook(3)),
            ("SessionEnd", hook(3)),
        ];
        command_hooks::add(&mut settings, self.id(), hooks)?;
        let gossip = gossip.to_string_lossy();
        Ok(vec![
            Change::run(
                &codex,
                &[
                    "mcp", "add", "gossip", "--", &gossip, "mcp", "--client", "codex",
                ],
            ),
            Change::Write {
                path,
                contents: command_hooks::render(&settings)?,
                why: "add hooks",
            },
            Change::Note(
                "Codex ignores the new hooks until you trust them: run `codex` and type /hooks."
                    .into(),
            ),
        ])
    }

    fn remove(&self) -> Result<Vec<Change>> {
        let codex = program().context("codex is not installed")?;
        let path = hooks_path()?;
        let mut settings = command_hooks::load(&path)?;
        command_hooks::remove(&mut settings, self.id());
        Ok(vec![
            Change::try_run(&codex, &["mcp", "remove", "gossip"]),
            Change::Write {
                path,
                contents: command_hooks::render(&settings)?,
                why: "remove hooks",
            },
        ])
    }
}

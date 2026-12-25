//! Claude Code, in the terminal and in the desktop app's Code tab.
//!
//! Hooks deliver mentions. The one marked `asyncRewake` runs in the background
//! while Claude is idle, and wakes it by exiting with status 2.

use super::{Adapter, Change, Found, Options, Session, command_hooks, version, which};
use crate::config;
use anyhow::{Context, Result};
use rmcp::model::JsonObject;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub struct Claude;

/// The rule that lets Claude use every Gossip tool without asking.
const ALLOW_RULE: &str = "mcp__gossip";

fn settings_path() -> Result<PathBuf> {
    let dir = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) => dir.into(),
        None => config::home()?.join(".claude"),
    };
    Ok(dir.join("settings.json"))
}

fn program() -> Result<PathBuf> {
    which("claude").context("claude is not on your PATH")
}

impl Adapter for Claude {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn label(&self) -> &'static str {
        "Claude Code"
    }

    fn find(&self) -> Found {
        match which("claude") {
            Some(_) => Found::Ready,
            None => Found::Missing,
        }
    }

    fn session(&self, _meta: &JsonObject) -> Session {
        // Stays the same after `/clear`, which starts a new session.
        match std::env::var("CLAUDE_CODE_SESSION_ID") {
            Ok(id) if !id.is_empty() => Session::Environment(id),
            _ => Session::Unknown,
        }
    }

    fn install(&self, gossip: &Path, options: &Options) -> Result<Vec<Change>> {
        let claude = program()?;
        let path = settings_path()?;
        let mut settings = command_hooks::load(&path)?;
        let command = command_hooks::command(gossip, self.id());
        let hook = json!({ "type": "command", "command": command, "timeout": 10 });
        let waiter = json!({
            "type": "command",
            "command": format!("{command} --wait"),
            "asyncRewake": true,
            "timeout": 86400,
        });
        let mut hooks = vec![
            ("SessionStart", vec![hook.clone()]),
            ("UserPromptSubmit", vec![hook.clone()]),
            ("PostToolUse", vec![hook.clone()]),
            ("Stop", vec![hook.clone(), waiter]),
            ("SessionEnd", vec![hook.clone()]),
        ];
        // Older versions do not know this event.
        if version(&claude).is_some_and(|v| v >= (2, 1, 335)) {
            hooks.push(("Interrupt", vec![hook]));
        }
        command_hooks::add(&mut settings, self.id(), hooks)?;
        if options.allow_tools {
            let permissions = settings.entry("permissions").or_insert_with(|| json!({}));
            let allow = permissions
                .as_object_mut()
                .context("the \"permissions\" setting is not an object")?
                .entry("allow")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .context("the \"allow\" setting is not a list")?;
            if !allow.contains(&ALLOW_RULE.into()) {
                allow.push(ALLOW_RULE.into());
            }
        }

        let gossip = gossip.to_string_lossy();
        let mut changes = vec![
            Change::try_run(&claude, &["mcp", "remove", "-s", "user", "gossip"]),
            Change::run(
                &claude,
                &[
                    "mcp", "add", "-s", "user", "gossip", "--", &gossip, "mcp", "--client",
                    "claude",
                ],
            ),
            Change::Write {
                path,
                contents: command_hooks::render(&settings)?,
                why: "add hooks",
            },
        ];
        if !options.allow_tools {
            changes.push(Change::Note(
                "Claude Code will ask before using Gossip's tools, so a woken session waits for \
                 you. To allow them, run setup with --allow-tools."
                    .into(),
            ));
        }
        Ok(changes)
    }

    fn remove(&self) -> Result<Vec<Change>> {
        let path = settings_path()?;
        let mut settings = command_hooks::load(&path)?;
        command_hooks::remove(&mut settings, self.id());
        if let Some(allow) = settings
            .get_mut("permissions")
            .and_then(|p| p.get_mut("allow"))
            .and_then(Value::as_array_mut)
        {
            allow.retain(|rule| rule != ALLOW_RULE);
        }
        Ok(vec![
            Change::try_run(&program()?, &["mcp", "remove", "-s", "user", "gossip"]),
            Change::Write {
                path,
                contents: command_hooks::render(&settings)?,
                why: "remove hooks",
            },
        ])
    }
}

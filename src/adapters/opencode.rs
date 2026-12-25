//! OpenCode 2 and later.
//!
//! OpenCode has plugins instead of hook commands. The plugin in `opencode.js`
//! talks to the hub itself and both delivers mentions and wakes idle sessions.

use super::{Adapter, Change, Found, Options, Session, version, which};
use crate::config;
use anyhow::{Context, Result};
use rmcp::model::JsonObject;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub struct OpenCode;

const PLUGIN: &str = include_str!("opencode.js");

fn plugin_path() -> Result<PathBuf> {
    let config = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) => dir.into(),
        None => config::home()?.join(".config"),
    };
    Ok(config.join("opencode/plugins/gossip.js"))
}

impl Adapter for OpenCode {
    fn id(&self) -> &'static str {
        "opencode"
    }

    fn label(&self) -> &'static str {
        "OpenCode"
    }

    fn find(&self) -> Found {
        let Some(program) = which("opencode") else {
            return Found::Missing;
        };
        match version(&program) {
            Some(v) if v >= (2, 0, 0) => Found::Ready,
            Some((major, minor, patch)) => Found::Unsupported(format!(
                "Gossip needs OpenCode 2 or later, and you have {major}.{minor}.{patch}"
            )),
            None => Found::Unsupported("could not tell which version of OpenCode this is".into()),
        }
    }

    fn session(&self, meta: &JsonObject) -> Session {
        match meta.get("ai.opencode/sessionID").and_then(Value::as_str) {
            Some(id) => Session::Call(id.into()),
            None => Session::Unknown,
        }
    }

    fn install(&self, gossip: &Path, _options: &Options) -> Result<Vec<Change>> {
        let opencode = which("opencode").context("opencode is not on your PATH")?;
        let gossip = gossip.to_string_lossy();
        Ok(vec![
            Change::run(
                &opencode,
                &[
                    "mcp", "add", "--global", "gossip", "--", &gossip, "mcp", "--client",
                    "opencode",
                ],
            ),
            Change::Write {
                path: plugin_path()?,
                contents: PLUGIN.into(),
                why: "add the plugin",
            },
        ])
    }

    fn remove(&self) -> Result<Vec<Change>> {
        let path = plugin_path()?;
        let mut changes = vec![];
        if path.exists() {
            changes.push(Change::Delete { path });
        }
        changes.push(Change::Note(
            "OpenCode has no command to remove an MCP server. Delete the \"gossip\" entry under \
             \"mcp\" in its opencode.json or opencode.jsonc."
                .into(),
        ));
        Ok(changes)
    }
}

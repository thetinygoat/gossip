//! Hook settings in the JSON format that Claude Code and Codex share.

use super::read_if_present;
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::path::Path;

/// The shell command for a client's hook.
pub fn command(gossip: &Path, client: &str) -> String {
    let path = gossip.to_string_lossy();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+".contains(c);
    if path.chars().all(plain) {
        format!("{path} hook {client}")
    } else {
        format!("'{}' hook {client}", path.replace('\'', r"'\''"))
    }
}

fn is_ours(handler: &Value, client: &str) -> bool {
    handler["command"].as_str().is_some_and(|command| {
        command.contains("gossip") && command.contains(&format!(" hook {client}"))
    })
}

/// Reads a settings file as a JSON object; a missing or empty file is an empty one.
pub fn load(path: &Path) -> Result<Map<String, Value>> {
    let text = read_if_present(path)?.unwrap_or_default();
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_str(&text)
        .with_context(|| format!("{} is not valid JSON, so it was left alone", path.display()))
}

/// Takes out every hook Gossip added, and nothing else.
pub fn remove(settings: &mut Map<String, Value>, client: &str) {
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };
    hooks.retain(|_, groups| {
        let Some(groups) = groups.as_array_mut() else {
            return true;
        };
        let before = groups.len();
        groups.retain_mut(|group| {
            let Some(handlers) = group["hooks"].as_array_mut() else {
                return true;
            };
            let before = handlers.len();
            handlers.retain(|h| !is_ours(h, client));
            handlers.len() == before || !handlers.is_empty()
        });
        groups.len() == before || !groups.is_empty()
    });
    if hooks.is_empty() {
        settings.remove("hooks");
    }
}

/// Adds handlers after the user's own, replacing any from an earlier setup.
pub fn add(
    settings: &mut Map<String, Value>,
    client: &str,
    handlers: Vec<(&str, Vec<Value>)>,
) -> Result<()> {
    remove(settings, client);
    let hooks = settings.entry("hooks").or_insert_with(|| json!({}));
    let Some(hooks) = hooks.as_object_mut() else {
        bail!("the \"hooks\" setting is not an object, so it was left alone");
    };
    for (event, handlers) in handlers {
        let groups = hooks.entry(event).or_insert_with(|| json!([]));
        let Some(groups) = groups.as_array_mut() else {
            bail!("the \"{event}\" hook setting is not a list, so it was left alone");
        };
        groups.push(json!({ "hooks": handlers }));
    }
    Ok(())
}

pub fn render(settings: &Map<String, Value>) -> Result<String> {
    Ok(serde_json::to_string_pretty(settings)? + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn ours() -> Vec<(&'static str, Vec<Value>)> {
        let handler = json!({ "type": "command", "command": "/bin/gossip hook claude" });
        vec![
            ("Stop", vec![handler.clone()]),
            ("SessionEnd", vec![handler]),
        ]
    }

    #[test]
    fn adding_twice_is_the_same_as_once_and_removing_restores_the_original() {
        let original = object(json!({
            "model": "opus",
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "say done" }] }],
                "PreToolUse": [{ "matcher": "Bash", "hooks": [] }],
            },
            "env": { "A": "1" },
        }));
        let mut once = original.clone();
        add(&mut once, "claude", ours()).unwrap();
        assert_eq!(once["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(once["hooks"]["Stop"][0], original["hooks"]["Stop"][0]);
        let mut twice = once.clone();
        add(&mut twice, "claude", ours()).unwrap();
        assert_eq!(twice, once);
        remove(&mut twice, "claude");
        assert_eq!(render(&twice).unwrap(), render(&original).unwrap());
    }

    #[test]
    fn a_group_shared_with_the_user_keeps_their_handler() {
        let mut settings = object(json!({ "hooks": { "Stop": [{ "hooks": [
            { "command": "say done" }, { "command": "/x/gossip hook claude" },
        ] }] } }));
        remove(&mut settings, "claude");
        assert_eq!(
            settings["hooks"]["Stop"][0]["hooks"],
            json!([{ "command": "say done" }])
        );
    }

    #[test]
    fn paths_with_spaces_are_quoted() {
        assert_eq!(
            command(Path::new("/a/gossip"), "codex"),
            "/a/gossip hook codex"
        );
        let quoted = command(Path::new("/my apps/it's/gossip"), "codex");
        assert_eq!(quoted, r"'/my apps/it'\''s/gossip' hook codex");
        assert!(is_ours(&json!({ "command": quoted }), "codex"));
    }
}

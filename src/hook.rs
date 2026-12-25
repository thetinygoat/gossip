//! `gossip hook <client>`: what Claude Code and Codex run at points in a session.
//!
//! Both send the same JSON on stdin and understand the same answers. A hook must
//! never disturb the session, so problems end up on stderr and nowhere else.

use crate::client::Client;
use crate::config::{self, Config};
use crate::hub::Inbox;
use crate::store::{Event, Mode, Registration};
use crate::text;
use anyhow::Result;
use serde::Deserialize;
use serde_json::json;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long a session may be held up when the hub does not answer.
const PATIENCE: Duration = Duration::from_secs(2);
const WAIT_S: u64 = 25;

#[derive(Debug, Deserialize)]
struct Payload {
    session_id: String,
    hook_event_name: String,
    #[serde(default)]
    cwd: String,
    /// How a session started.
    #[serde(default)]
    source: String,
    #[serde(default)]
    prompt: String,
    /// Set when the hook runs inside a subagent.
    agent_id: Option<String>,
}

/// Runs one hook and returns the exit status.
pub async fn run(client_id: &str, input: &str, wait: bool) -> i32 {
    let result = async {
        let payload: Payload = serde_json::from_str(input)?;
        // Subagents share their parent's session, but the parent speaks for them.
        if payload.agent_id.is_some() {
            return Ok(0);
        }
        let client = Client::new(&Config::load()?, PATIENCE)?;
        if wait {
            // Claude Code does not exit while this runs, so only wait in a session that
            // someone has open, and never hold up `claude -p` or a program using the SDK.
            let host = std::env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_default();
            if !matches!(host.as_str(), "cli" | "claude-desktop") {
                return Ok(0);
            }
            return Ok(wait_for_mention(&client, &payload.session_id).await);
        }
        handle(&client, client_id, &payload).await.map(|()| 0)
    };
    result.await.unwrap_or_else(|e: anyhow::Error| {
        eprintln!("gossip: {e:#}");
        0
    })
}

async fn handle(client: &Client, client_id: &str, payload: &Payload) -> Result<()> {
    let session = &payload.session_id;
    let event = payload.hook_event_name.as_str();
    let register = |fresh| {
        let folder = Path::new(&payload.cwd).file_name().unwrap_or_default();
        Registration {
            session: session.clone(),
            client: client_id.into(),
            folder: folder.to_string_lossy().into(),
            machine: config::machine(),
            name: None,
            fresh,
            hooked: true,
        }
    };
    match event {
        "SessionStart" => {
            // Compacting happens in the middle of a session, not at its start.
            let joined = client
                .register(&register(payload.source != "compact"))
                .await?;
            print(&context(event, &joined.intro))
        }
        "UserPromptSubmit" => {
            // Also covers sessions that started while the hub was down.
            let woken = text::is_wake_up(&payload.prompt);
            let nudged = payload.prompt.trim() == text::NUDGE;
            let kind = if woken { Event::Working } else { Event::Prompt };
            let joined = async {
                let joined = client.register(&register(false)).await?;
                client.event(session, kind).await?;
                Ok::<_, anyhow::Error>(joined)
            };
            let joined = match joined.await {
                Ok(joined) => joined,
                Err(e) => {
                    if nudged {
                        print(&context(event, text::NOT_FETCHED))?;
                    }
                    return Err(e);
                }
            };
            let intro = joined.is_new.then_some(joined.intro);
            deliver(client, session, Mode::Turn, |found| {
                let text = match found {
                    Ok(None) if nudged => Some(text::NOTHING_LEFT),
                    Err(_) if nudged => Some(text::NOT_FETCHED),
                    found => found.unwrap_or_default(),
                };
                let parts = intro.iter().map(String::as_str).chain(text);
                let all = parts.collect::<Vec<_>>().join("\n\n");
                (!all.is_empty()).then(|| context(event, &all))
            })
            .await
        }
        "PostToolUse" => {
            deliver(client, session, Mode::Turn, |found| {
                found.ok().flatten().map(|t| context(event, t))
            })
            .await
        }
        "Stop" => {
            let block = |text: &str| json!({ "decision": "block", "reason": text });
            let mut lost = false;
            let result = deliver(client, session, Mode::Stop, |found| {
                lost = found.is_err();
                found.ok().flatten().map(block)
            })
            .await;
            if lost {
                // The hub may think it kept the session going, but it is stopping.
                client.event(session, Event::Idle).await?;
            }
            result
        }
        "Interrupt" => client.event(session, Event::Interrupted).await,
        "SessionEnd" => client.event(session, Event::Closed).await,
        _ => Ok(()),
    }
}

fn context(event: &str, text: &str) -> serde_json::Value {
    json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": text } })
}

fn print(answer: &serde_json::Value) -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{answer}")?;
    Ok(out.flush()?)
}

/// Prints the waiting mentions, then confirms them.
async fn deliver(
    client: &Client,
    session: &str,
    mode: Mode,
    answer: impl FnOnce(Result<Option<&str>, &anyhow::Error>) -> Option<serde_json::Value>,
) -> Result<()> {
    let ask = Inbox {
        sessions: vec![session.into()],
        mode,
        waiter: None,
        max_idle_s: None,
        wait_s: 0,
    };
    // An answer without mentions may still have something to say.
    let found = client.inbox(&ask).await;
    let delivery = found.as_ref().map(|found| found.deliveries.first());
    if let Some(answer) = answer(delivery.map(|d| d.map(|d| d.text.as_str()))) {
        print(&answer)?;
    }
    if let Some(delivery) = found?.deliveries.first() {
        client.ack(session, &delivery.ids).await?;
    }
    Ok(())
}

/// Sits in the background of an idle Claude Code session. Exiting with status 2
/// wakes the session and shows it what was written to stderr.
async fn wait_for_mention(client: &Client, session: &str) -> i32 {
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let waiter = format!("{}-{}", std::process::id(), started.as_nanos());
    let ask = Inbox {
        sessions: vec![session.into()],
        mode: Mode::Wake,
        waiter: Some(waiter.clone()),
        max_idle_s: None,
        wait_s: WAIT_S,
    };
    let parent = std::os::unix::process::parent_id();
    let mut announced = false;
    // Stop once the client is gone: a wake-up would reach nobody.
    while std::os::unix::process::parent_id() == parent {
        let found = async {
            if !announced {
                client.waiter(session, &waiter).await?;
                announced = true;
            }
            client.inbox(&ask).await
        };
        match found.await {
            Ok(found) if found.ended => return 0,
            Ok(found) => {
                if let Some(delivery) = found.deliveries.first() {
                    eprintln!("{}", delivery.text);
                    let _ = client.ack(session, &delivery.ids).await;
                    return 2;
                }
            }
            Err(_) => tokio::time::sleep(Duration::from_secs(10)).await,
        }
    }
    0
}

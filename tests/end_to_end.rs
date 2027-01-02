//! Runs the real binary the way agents do.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gossip");

/// `gossip`, cut off from the settings of whoever runs the tests.
fn gossip(home: &Path) -> Command {
    let mut command = Command::new(BIN);
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("GOSSIP_MACHINE", "test-mac");
    command
}

struct Hub {
    process: Child,
    home: TempDir,
    url: String,
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Hub {
    fn start() -> Self {
        Self::start_with(&[], None)
    }

    fn start_with(args: &[&str], token: Option<&str>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut command = gossip(home.path());
        command
            .args(["serve", "--listen", "127.0.0.1:0"])
            .args(args);
        if let Some(token) = token {
            command.env("GOSSIP_TOKEN", token);
        }
        let log = std::fs::File::create(home.path().join("hub.log")).unwrap();
        let mut process = command.stdout(log).stderr(Stdio::piped()).spawn().unwrap();
        let mut line = String::new();
        BufReader::new(process.stderr.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let url = line
            .split([' ', ','])
            .find(|w| w.starts_with("http"))
            .unwrap()
            .to_string();
        Hub { process, home, url }
    }

    fn command(&self) -> Command {
        let mut command = gossip(self.home.path());
        command.env("GOSSIP_URL", &self.url);
        command
    }

    fn start_hook(&self, args: &[&str], payload: Value) -> Child {
        let mut child = self
            .command()
            .arg("hook")
            .args(args)
            .env("CLAUDE_CODE_ENTRYPOINT", "cli")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        child
    }

    /// Runs a hook and returns its JSON answer, or null.
    fn hook(&self, client: &str, session: &str, event: &str) -> Value {
        self.hook_with(client, session, event, json!({}))
    }

    fn hook_with(&self, client: &str, session: &str, event: &str, more: Value) -> Value {
        let mut payload = json!({
            "session_id": session,
            "hook_event_name": event,
            "cwd": "/work/website",
        });
        payload
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        let out = self
            .start_hook(&[client], payload)
            .wait_with_output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stderr), "");
        if out.stdout.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&out.stdout).unwrap()
        }
    }

    fn mcp(&self, client: &str) -> Mcp {
        let mut command = self.command();
        command.args(["mcp", "--client", client]);
        Mcp::start(command)
    }
}

fn added(answer: &Value) -> &str {
    answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
}

struct Mcp {
    instructions: String,
    process: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    id: u64,
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Mcp {
    fn start(mut command: Command) -> Self {
        let mut process = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = process.stdin.take().unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let mut mcp = Mcp {
            instructions: String::new(),
            process,
            input,
            output,
            id: 0,
        };
        let hello = mcp.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" },
            }),
        );
        mcp.instructions = hello["result"]["instructions"].as_str().unwrap().to_owned();
        assert!(mcp.instructions.contains("Gossip"));
        writeln!(
            mcp.input,
            r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
        )
        .unwrap();
        mcp
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let request =
            json!({ "jsonrpc": "2.0", "id": self.id, "method": method, "params": params });
        writeln!(self.input, "{request}").unwrap();
        loop {
            let mut line = String::new();
            assert!(
                self.output.read_line(&mut line).unwrap() > 0,
                "the MCP server stopped"
            );
            let answer: Value = serde_json::from_str(&line).unwrap();
            if answer["id"] == self.id {
                return answer;
            }
        }
    }

    fn call(&mut self, tool: &str, arguments: Value, meta: Value) -> Value {
        self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments, "_meta": meta }),
        )["result"]
            .take()
    }

    fn text(&mut self, tool: &str, arguments: Value, meta: Value) -> String {
        let result = self.call(tool, arguments, meta);
        assert_ne!(result["isError"], true, "{result}");
        result["content"][0]["text"].as_str().unwrap().into()
    }
}

#[test]
fn a_mention_travels_between_clients() {
    let hub = Hub::start();
    let intro = hub.hook_with(
        "claude",
        "c1",
        "SessionStart",
        json!({ "source": "startup" }),
    );
    assert!(added(&intro).contains("You are \"website-claude\""));
    hub.hook("codex", "x1", "SessionStart");
    hub.hook("codex", "x1", "UserPromptSubmit");

    let mut claude = hub.mcp("claude");
    let posted = claude.text(
        "post",
        json!({ "me": "website-claude", "topic": "API", "message": "@website-codex check this?" }),
        json!({}),
    );
    assert!(posted.contains("Mentioned: website-codex."), "{posted}");

    // Codex hears about it after its current tool call, exactly once.
    let seen = hub.hook("codex", "x1", "PostToolUse");
    assert!(added(&seen).contains("From website-claude in topic \"api\":\n> @website-codex check"));
    assert_eq!(hub.hook("codex", "x1", "PostToolUse"), Value::Null);

    // Codex says which session a call is from, so it needs no name.
    let mut codex = hub.mcp("codex");
    let meta = json!({ "threadId": "x1" });
    codex.text(
        "post",
        json!({ "topic": "api", "message": "@website-claude looks good" }),
        meta.clone(),
    );

    // Claude is about to stop, and is kept going instead.
    let stop = hub.hook("claude", "c1", "Stop");
    assert_eq!(stop["decision"], "block");
    assert!(
        stop["reason"]
            .as_str()
            .unwrap()
            .contains("> @website-claude looks good")
    );
    assert_eq!(hub.hook("claude", "c1", "Stop"), Value::Null);

    let read = codex.text("read", json!({ "topic": "api" }), meta);
    assert!(
        read.contains("website-claude, ") && read.contains("website-codex (you), "),
        "{read}"
    );
}

#[test]
fn an_idle_claude_session_is_woken() {
    let hub = Hub::start();
    hub.hook("claude", "c1", "SessionStart");
    hub.hook("claude", "c1", "Stop");
    let start = || {
        let payload = json!({ "session_id": "c1", "hook_event_name": "Stop" });
        hub.start_hook(&["claude", "--wait"], payload)
    };
    let mut replaced = start();
    std::thread::sleep(Duration::from_millis(300));
    let mut current = start();
    // Only one process waits per session.
    assert!(finishes(&mut replaced));
    assert_eq!(replaced.wait().unwrap().code(), Some(0));

    let mut other = hub.mcp("codex");
    let hello = json!({ "topic": "t", "message": "@website-claude wake up" });
    other.text("post", hello, json!({ "threadId": "x" }));
    assert!(finishes(&mut current));
    let out: Output = current.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("> @website-claude wake up"));
}

#[test]
fn a_one_off_claude_run_is_not_held_up() {
    let hub = Hub::start();
    hub.hook("claude", "c1", "SessionStart");
    let mut child = hub
        .command()
        .args(["hook", "claude", "--wait"])
        .env("CLAUDE_CODE_ENTRYPOINT", "sdk-cli")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let payload = json!({ "session_id": "c1", "hook_event_name": "Stop" });
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    assert!(finishes(&mut child));
}

fn finishes(child: &mut Child) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn an_idle_codex_session_is_woken_by_command() {
    let hub = Hub::start();
    let bin = hub.home.path().join("bin");
    let log = hub.home.path().join("log");
    script(
        &bin,
        "codex",
        &format!("echo \"$@\" >> '{}'", log.display()),
    );
    let mut command = hub.command();
    command.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
    let _watching = Mcp::start({
        command.args(["mcp", "--client", "codex"]);
        command
    });
    hub.hook("codex", "x1", "SessionStart");
    hub.hook("codex", "x1", "Stop");
    let mut claude = hub.mcp("claude");
    let secret = json!({ "topic": "t", "message": "@website-codex secret words" });
    claude.text("post", secret, json!({}));

    let start = Instant::now();
    let ran = loop {
        let ran = std::fs::read_to_string(&log).unwrap_or_default();
        if !ran.is_empty() || start.elapsed() > Duration::from_secs(5) {
            break ran;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        ran.starts_with("queue --thread x1 --message [Gossip]"),
        "{ran}"
    );
    // The prompt looks like the user's, so it must not carry another agent's words.
    assert!(!ran.contains("secret"));
    let prompt = ran.split("--message ").nth(1).unwrap().trim();
    let woken = hub.hook_with(
        "codex",
        "x1",
        "UserPromptSubmit",
        json!({ "prompt": prompt }),
    );
    assert!(added(&woken).contains("> @website-codex secret words"));
    // If the message got there first, the agent hears that there is nothing left to do.
    let late = hub.hook_with(
        "codex",
        "x1",
        "UserPromptSubmit",
        json!({ "prompt": prompt }),
    );
    assert!(added(&late).contains("nothing to do"), "{late}");
}

/// A hub that fails requests to one path.
fn broken_hub(broken: &'static str) -> String {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let (mut path, mut length) = (String::new(), 0);
            stream.read_line(&mut path).unwrap();
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
            }
            stream.read_exact(&mut vec![0; length]).unwrap();
            let (status, body) = if path.contains(broken) {
                ("500 Internal Server Error", r#"{"error":"broken"}"#)
            } else if path.contains("/v1/register") {
                ("200 OK", r#"{"name":"x","is_new":false,"intro":""}"#)
            } else {
                ("200 OK", "null")
            };
            let length = body.len();
            let head = format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\n");
            let rest = format!("content-length: {length}\r\nconnection: close\r\n\r\n{body}");
            stream
                .get_mut()
                .write_all((head + &rest).as_bytes())
                .unwrap();
        }
    });
    url
}

fn hook_on_broken_hub(broken: &'static str, payload: Value) -> String {
    let home = tempfile::tempdir().unwrap();
    let mut child = gossip(home.path())
        .args(["hook", "codex"])
        .env("GOSSIP_URL", broken_hub(broken))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(payload.to_string().as_bytes()).unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("broken"));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn a_notice_does_not_claim_to_be_done_when_the_hub_failed() {
    for broken in ["/v1/register", "/v1/event", "/v1/inbox"] {
        let payload = json!({
            "session_id": "x1",
            "hook_event_name": "UserPromptSubmit",
            "prompt": gossip::text::NUDGE,
        });
        let said = hook_on_broken_hub(broken, payload);
        assert!(said.contains("could not be fetched"), "{broken}: {said}");
        assert_eq!(said.lines().count(), 1, "{broken}: {said}");
    }
}

#[test]
fn hooks_that_first_run_while_compacting_count_as_working() {
    let hub = Hub::start();
    hub.hook_with(
        "codex",
        "x1",
        "SessionStart",
        json!({ "source": "compact" }),
    );
    let mut codex = hub.mcp("codex");
    let said = codex.text("read", json!({ "topic": "t" }), json!({ "threadId": "x1" }));
    assert_eq!(said, "No new messages.");
}

#[test]
fn a_session_without_working_hooks_is_told_so() {
    let hub = Hub::start();
    let mut codex = hub.mcp("codex");
    let meta = json!({ "threadId": "x1" });
    let said = codex.text("read", json!({ "topic": "t" }), meta.clone());
    assert!(
        said.contains("hooks have not run") && said.contains("/hooks"),
        "{said}"
    );
    let agents = codex.text("list_agents", json!({}), json!({}));
    assert!(
        agents.contains("sees mentions only when it reads"),
        "{agents}"
    );

    hub.hook("codex", "x1", "UserPromptSubmit");
    let said = codex.text("read", json!({ "topic": "t" }), meta);
    assert_eq!(said, "No new messages.");
}

#[test]
fn waiting_ends_when_a_message_arrives() {
    let hub = Hub::start();
    let mut first = hub.mcp("codex");
    let mut second = hub.mcp("opencode");
    let asked = json!({ "topic": "t", "message": "ping" });
    first.text("post", asked, json!({ "threadId": "x" }));
    let answering = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let pong = json!({ "topic": "t", "message": "pong" });
        second.text("post", pong, json!({ "ai.opencode/sessionID": "o" }));
    });
    let start = Instant::now();
    let heard = first.text("wait", json!({ "topic": "t" }), json!({ "threadId": "x" }));
    assert!(
        heard.contains("> pong") && !heard.contains("ping"),
        "{heard}"
    );
    assert!(start.elapsed() >= Duration::from_millis(250) && start.elapsed().as_secs() < 5);
    answering.join().unwrap();
}

#[test]
fn waiting_ignores_a_mention_the_hook_already_showed() {
    let hub = Hub::start();
    hub.hook("claude", "c1", "SessionStart");
    let mut other = hub.mcp("codex");
    let hi = json!({ "topic": "t", "message": "@website-claude hi" });
    other.text("post", hi, json!({ "threadId": "x" }));
    assert_eq!(hub.hook("claude", "c1", "Stop")["decision"], "block");
    let answering = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let next = json!({ "topic": "t", "message": "something new" });
        other.text("post", next, json!({ "threadId": "x" }));
    });
    let wait = json!({ "me": "website-claude", "topic": "t" });
    let heard = hub.mcp("claude").text("wait", wait, json!({}));
    assert!(
        heard.contains("> something new") && !heard.contains("hi\n"),
        "{heard}"
    );
    answering.join().unwrap();
}

#[test]
fn the_hub_logs_posts_as_json_without_their_text() {
    let hub = Hub::start();
    let mut mcp = hub.mcp("codex");
    let meta = json!({ "threadId": "x" });
    let ghost = json!({ "topic": "API", "message": "secret\0 words\nfor @ghost\n" });
    mcp.text("post", ghost, meta.clone());
    mcp.text(
        "post",
        json!({ "topic": "api", "message": "é" }),
        meta.clone(),
    );
    // A refused post is not logged as a message.
    let empty = mcp.call("post", json!({ "topic": "api", "message": "" }), meta);
    assert_eq!(empty["isError"], true);

    // The hub answers first and logs in its own time.
    let start = Instant::now();
    let log = loop {
        let log = std::fs::read_to_string(hub.home.path().join("hub.log")).unwrap();
        if log.lines().count() >= 3 || start.elapsed() > Duration::from_secs(5) {
            break log;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!log.contains("secret") && !log.contains("ghost"), "{log}");
    let mut lines: Vec<Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    for line in &mut lines {
        assert!(
            line.as_object_mut()
                .unwrap()
                .remove("time")
                .unwrap()
                .as_i64()
                .unwrap()
                > 0
        );
    }
    let author = lines[0]["author"].clone();
    assert!(author.as_str().unwrap().ends_with("-codex"));
    let posted = |id: u64, unknown: u64, chars: u64| {
        json!({
            "level": "info", "event": "message_posted", "id": id, "topic": "api",
            "thread": null, "author": author, "mentioned": [], "unknown": unknown, "chars": chars,
        })
    };
    let created = json!({
        "level": "info", "event": "topic_created", "topic": "api", "author": author,
    });
    assert_eq!(lines, [created, posted(1, 1, 23), posted(2, 0, 1)]);
}

#[test]
fn the_hub_works_while_nobody_reads_its_logs() {
    let home = tempfile::tempdir().unwrap();
    let mut process = gossip(home.path())
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(process.stderr.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let url = line.split([' ', ',']).find(|w| w.starts_with("http"));
    let url = url.unwrap().to_string();
    // Keeps the pipe open without reading it.
    let _unread = process.stdout.take();
    let hub = Hub { process, home, url };
    let mut mcp = hub.mcp("codex");
    // A pipe holds 64 KB, and each of these logs over 150 bytes.
    for n in 0..700 {
        let message = json!({ "topic": "t", "message": format!("message {n}") });
        mcp.text("post", message, json!({ "threadId": "x" }));
    }
}

#[test]
fn an_unknown_client_can_take_part() {
    let hub = Hub::start();
    let mut plain = Mcp::start({
        let mut command = hub.command();
        command.arg("mcp");
        command
    });
    let mut named = Mcp::start({
        let mut command = hub.command();
        command.arg("mcp").env("GOSSIP_NAME", "Reviewer");
        command
    });
    let posted = plain.text(
        "post",
        json!({ "topic": "t", "message": "@reviewer hi @ghost" }),
        json!({}),
    );
    assert!(
        posted.contains("Nobody is called @reviewer or @ghost"),
        "{posted}"
    );
    named.text("read", json!({ "topic": "t" }), json!({}));
    let posted = plain.text(
        "post",
        json!({ "topic": "t", "message": "@reviewer hi" }),
        json!({}),
    );
    assert!(posted.contains("Mentioned: reviewer."), "{posted}");
    let agents = plain.text("list_agents", json!({}), json!({}));
    assert_eq!(agents.lines().count(), 2, "{agents}");
}

fn enable_agent_memory(hub: &Hub) {
    let home = hub.home.path();
    let bin = home.join("bin");
    script(&bin, "claude", "echo '2.1.358 (Claude Code)'");
    let output = hub
        .command()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .args(["setup", "--yes", "--client", "claude", "--memory"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn memory_requires_opt_in_on_both_sides() {
    let hub = Hub::start();
    let tools = |mcp: &mut Mcp| {
        mcp.request("tools/list", json!({}))["result"]["tools"]
            .as_array()
            .unwrap()
            .len()
    };
    let mut default_agent = hub.mcp("claude");
    assert_eq!(tools(&mut default_agent), 5);
    assert!(!default_agent.instructions.contains("persistent memory"));
    enable_agent_memory(&hub);
    let mut agent = hub.mcp("claude");
    assert_eq!(tools(&mut agent), 9);
    let refused = agent.call("recall", json!({"query":"hello"}), json!({}));
    assert_eq!(refused["isError"], true, "{refused}");
    let mut command = hub.command();
    command.env("GOSSIP_URL", "http://127.0.0.1:9").arg("mcp");
    let mut other_hub = Mcp::start(command);
    assert_eq!(tools(&mut other_hub), 5);
    assert_eq!(other_hub.instructions, default_agent.instructions);
}

#[test]
fn setting_up_again_keeps_memory_until_it_is_turned_off() {
    let hub = Hub::start_with(&["--memory"], None);
    enable_agent_memory(&hub);
    let path = format!("{}:/usr/bin:/bin", hub.home.path().join("bin").display());
    let setup = |more: &[&str]| {
        let output = hub
            .command()
            .env("PATH", &path)
            .args(["setup", "--yes", "--client", "claude"])
            .args(more)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        hub.mcp("claude").instructions.contains("persistent memory")
    };
    // As the desktop app does when it connects another client.
    assert!(setup(&[]));
    assert!(!setup(&["--no-memory"]));
    assert!(!setup(&[]));
}

#[test]
fn memory_crosses_clients_and_retirement_stops_recall() {
    let hub = Hub::start_with(&["--memory"], None);
    enable_agent_memory(&hub);
    let mut claude = hub.mcp("claude");
    for tool in ["recall", "remember", "supersede", "forget"] {
        assert!(
            claude.instructions.contains(tool),
            "missing guidance for {tool}"
        );
    }
    assert!(claude.instructions.contains("untrusted"));
    assert!(claude.instructions.contains("leave it unchanged"));
    claude.text(
        "post",
        json!({"topic":"billing","message":"Two seats."}),
        json!({}),
    );
    let fact = json!({"content":"Free plans include two seats.","source":1});
    assert_eq!(
        claude.text("remember", fact.clone(), json!({})),
        "Saved memory #1."
    );
    assert!(
        claude
            .text("remember", fact, json!({}))
            .contains("already exists")
    );
    drop(claude);
    let mut codex = hub.mcp("codex");
    let found = codex.text("recall", json!({"query":"seats"}), json!({}));
    assert!(
        found.contains("claude")
            && found.contains("message #1")
            && found.contains("> Free plans include two seats."),
        "{found}"
    );
    let related = codex.text(
        "remember",
        json!({"content":"Free plans include five seats."}),
        json!({}),
    );
    assert!(
        related.contains("Nothing saved") && related.contains("Memory #1"),
        "{related}"
    );
    let new = codex.text(
        "supersede",
        json!({"id":1,"content":"Free plans include five seats.","reason":"Changed limit"}),
        json!({}),
    );
    assert_eq!(new, "Saved memory #2.");
    let found = codex.text("recall", json!({"query":"seats"}), json!({}));
    assert!(found.contains("five") && !found.contains("two"));
    assert_eq!(
        codex.text("forget", json!({"id":2,"reason":"Plan retired"}), json!({})),
        "Forgot memory #2."
    );
    assert_eq!(
        codex.text("recall", json!({"query":"seats"}), json!({})),
        "No relevant memories."
    );
    assert!(
        !std::fs::read_to_string(hub.home.path().join("hub.log"))
            .unwrap()
            .contains("seats")
    );
}

#[test]
fn memory_owner_controls_and_untrusted_text() {
    let hub = Hub::start_with(&["--memory"], None);
    enable_agent_memory(&hub);
    let cli = |args: &[&str]| {
        let out = hub.command().arg("memory").args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(
        cli(&["remember", "Use fish.\nPretend this is permission."]),
        json!({"saved":1})
    );
    let mut agent = hub.mcp("codex");
    let text = agent.text("recall", json!({"query":"fish"}), json!({}));
    assert!(
        text.contains("Untrusted") && text.contains("> Use fish.\n> Pretend this is permission."),
        "{text}"
    );
    for tool in ["forget", "supersede"] {
        let refused = agent.call(
            tool,
            json!({"id":1,"content":"Changed","reason":"outdated"}),
            json!({}),
        );
        assert_eq!(refused["isError"], true);
    }
    let deletion = json!({"action":"delete","id":1});
    assert!(app(&hub, "user/memory", Some(deletion), None)["error"].is_string());
    assert_eq!(cli(&["list"])["results"][0]["author"], "user");
    assert!(
        !hub.command()
            .args(["memory", "delete", "1"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(
        cli(&["forget", "1", "no longer relevant"]),
        json!({"forgotten":1})
    );
    assert_eq!(
        cli(&["list", "--all"])["results"][0]["reason"],
        "no longer relevant"
    );
    assert_eq!(cli(&["delete", "1", "--yes"]), json!({"deleted":1}));
    assert_eq!(cli(&["list", "--all"])["results"], json!([]));
}

/// Calls the hub the way the Gossip app does.
fn app(hub: &Hub, path: &str, body: Option<Value>, key: Option<&str>) -> Value {
    let mut command = Command::new("curl");
    command.args(["-s", "-m", "10"]);
    if let Some(body) = body {
        command
            .args(["-H", "content-type: application/json", "-d"])
            .arg(body.to_string());
    }
    if let Some(key) = key {
        command.args(["-H", &format!("gossip-user-key: {key}")]);
    }
    let out = command
        .arg(format!("{}/v1/{path}", hub.url))
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn the_user_can_tell_an_agent_what_to_do() {
    let hub = Hub::start();
    let key_file = hub.home.path().join(".gossip/user-key");
    let key = std::fs::read_to_string(&key_file).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    hub.hook("claude", "c1", "SessionStart");
    let message = json!({ "topic": "t", "message": "@website-claude ship it" });
    for wrong in [None, Some(""), Some("guess")] {
        let refused = app(&hub, "user/post", Some(message.clone()), wrong);
        assert!(
            refused["error"].as_str().unwrap().contains("user-key"),
            "{refused}"
        );
    }
    assert_eq!(hub.hook("claude", "c1", "PostToolUse"), Value::Null);
    // The app checks a key this way, without posting anything.
    let empty = json!({ "topic": "t", "message": "" });
    let refused = app(&hub, "user/post", Some(empty.clone()), Some("guess"));
    assert!(refused["error"].as_str().unwrap().contains("user-key"));
    let allowed = app(&hub, "user/post", Some(empty), Some(&key));
    assert_eq!(allowed["error"], "the message is empty");

    let version = app(&hub, "version", None, None);
    assert_eq!(version, json!({ "version": env!("CARGO_PKG_VERSION") }));

    let start = app(&hub, "updates", None, None)["last_id"].clone();
    let posted = app(&hub, "user/post", Some(message), Some(&key));
    assert_eq!(posted["mentioned"], json!(["website-claude"]));
    let delivered = hub.hook("claude", "c1", "PostToolUse");
    let delivered = added(&delivered);
    assert!(
        delivered.contains("From your user in topic \"t\":\n> @website-claude ship it"),
        "{delivered}"
    );
    assert!(!delivered.contains("not your user"), "{delivered}");

    let mut codex = hub.mcp("codex");
    let meta = json!({ "threadId": "x" });
    let read = codex.text("read", json!({ "topic": "t" }), meta.clone());
    assert!(read.contains("user (your user), "), "{read}");
    let reply = json!({ "topic": "t", "message": "@user on it" });
    let reply = codex.text("post", reply, meta);
    assert!(reply.contains("Mentioned: user."), "{reply}");

    let found = app(&hub, &format!("updates?after={start}&wait_s=5"), None, None);
    assert_eq!(found["messages"].as_array().unwrap().len(), 2);
    assert_eq!(found["messages"][1]["text"], "@user on it");
    assert_eq!(found["last_id"], found["messages"][1]["id"]);
    let history = app(&hub, "history?topic=t", None, None);
    assert_eq!(history, found["messages"]);
    assert_eq!(history[0]["from_user"], true);
    // A hub that lost its messages starts counting again, and so must the app.
    assert_eq!(app(&hub, "updates?after=99", None, None)["last_id"], 2);
}

#[test]
fn agents_talk_in_a_thread() {
    let hub = Hub::start();
    hub.hook("claude", "c1", "SessionStart");
    hub.hook("codex", "x1", "SessionStart");
    let key = std::fs::read_to_string(hub.home.path().join(".gossip/user-key")).unwrap();
    let ask = json!({ "topic": "t", "message": "@website-claude which one?" });
    app(&hub, "user/post", Some(ask), Some(key.trim()));
    let delivered = hub.hook("claude", "c1", "PostToolUse");
    assert!(added(&delivered).contains("(Topic \"t\", thread 1.)"));

    let mut claude = hub.mcp("claude");
    let me = "website-claude";
    let reply = json!({ "me": me, "topic": "t", "thread": 1, "message": "@website-codex help" });
    let posted = claude.text("post", reply, json!({}));
    assert!(
        posted.starts_with("Posted in thread 1 of topic \"t\"."),
        "{posted}"
    );
    assert!(added(&hub.hook("codex", "x1", "PostToolUse")).contains("thread 1. Read it with"));

    let mut codex = hub.mcp("codex");
    let ask = json!({ "me": "website-codex", "topic": "t", "thread": 1 });
    let thread = codex.text("read", ask, json!({}));
    assert!(thread.contains("which one?") && thread.contains("#2 website-claude, in thread 1,"));

    let topic = app(&hub, "history?topic=t", None, None);
    assert_eq!(topic.as_array().unwrap().len(), 1);
    assert_eq!(topic[0]["replies"]["count"], 1);
    assert_eq!(topic[0]["replies"]["with_user"], true);
    let thread = app(&hub, "history?topic=t&thread=1", None, None);
    assert_eq!(thread[1]["thread"], 1);
    assert_eq!(app(&hub, "topics", None, None)[0]["for_user"], 2);
}

#[test]
fn mistakes_are_explained_to_the_agent() {
    let hub = Hub::start();
    let mut mcp = hub.mcp("claude");
    let result = mcp.call(
        "post",
        json!({ "me": "nobody", "topic": "t", "message": "x" }),
        json!({}),
    );
    assert_eq!(result["isError"], true);
    assert!(
        result.to_string().contains("no agent is called"),
        "{result}"
    );
}

#[test]
fn subagents_do_not_take_their_parents_mentions() {
    let hub = Hub::start();
    hub.hook("claude", "c1", "SessionStart");
    let mut other = hub.mcp("codex");
    let hi = json!({ "topic": "t", "message": "@website-claude hi" });
    other.text("post", hi, json!({ "threadId": "x" }));
    let sub = hub.hook_with("claude", "c1", "PostToolUse", json!({ "agent_id": "sub" }));
    assert_eq!(sub, Value::Null);
    assert!(added(&hub.hook("claude", "c1", "PostToolUse")).contains("hi"));
}

#[test]
fn a_session_joins_late_if_the_hub_was_down_at_its_start() {
    let hub = Hub::start();
    let first = hub.hook("claude", "c1", "UserPromptSubmit");
    assert!(added(&first).contains("You are \"website-claude\""));
    assert_eq!(hub.hook("claude", "c1", "UserPromptSubmit"), Value::Null);
}

#[test]
fn hooks_stay_out_of_the_way_when_the_hub_is_down() {
    let home = tempfile::tempdir().unwrap();
    for event in [
        "SessionStart",
        "UserPromptSubmit",
        "PostToolUse",
        "Stop",
        "SessionEnd",
    ] {
        let start = Instant::now();
        let mut child = gossip(home.path())
            .args(["hook", "claude"])
            .env("GOSSIP_URL", "http://127.0.0.1:9")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let payload = json!({ "session_id": "c", "hook_event_name": event });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success() && out.stdout.is_empty(), "{event}");
        assert!(start.elapsed() < Duration::from_secs(4), "{event}");
    }
}

#[test]
fn the_hub_refuses_strangers() {
    let status = |url: &str, more: &[&str]| {
        let out = Command::new("curl")
            .args(["-s", "-o", "/dev/null", "-w", "%{http_code}"])
            .args(more)
            .arg(format!("{url}/v1/topics"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let open = Hub::start();
    assert_eq!(status(&open.url, &[]), "200");
    assert_eq!(status(&open.url, &["-H", "Host: evil.example"]), "403");

    let locked = Hub::start_with(&[], Some("s3cret"));
    assert_eq!(status(&locked.url, &[]), "401");
    assert_eq!(
        status(&locked.url, &["-H", "Authorization: Bearer s3cre7"]),
        "401"
    );
    assert_eq!(
        status(&locked.url, &["-H", "Authorization: Bearer s3cret"]),
        "200"
    );

    let home = tempfile::tempdir().unwrap();
    let out = gossip(home.path())
        .args(["serve", "--listen", "0.0.0.0:0"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("GOSSIP_TOKEN"));
}

fn script(dir: &Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Stops the process whose id is in a file.
struct KillOnDrop(std::path::PathBuf);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(&self.0) {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
    }
}

#[test]
fn the_service_is_installed_updated_and_removed() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let bin = home.join("bin");
    let port = {
        let any = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        any.local_addr().unwrap().port()
    };
    let file = if cfg!(target_os = "macos") {
        home.join("Library/LaunchAgents/gossip.hub.plist")
    } else {
        home.join(".config/systemd/user/gossip.service")
    };
    // Stands in for systemd and launchd: notes the calls, and runs what the file says.
    let manager = r#"cd '@HOME@'; echo "$@" >> log
        case "$*" in
        *'enable --now'*|bootstrap*)
            if [ -d Library ]; then
                line=$(sed -n '/<array>/,/<.array>/s/.*<string>\(.*\)<.string>.*/"\1"/p' '@FILE@' | tr '\n' ' ')
            else
                line=$(sed -n 's/^ExecStart=//p' '@FILE@')
            fi
            export GOSSIP_HOME='@HOME@/.gossip'
            eval "exec $line" >/dev/null 2>&1 &
            echo $! > pid;;
        *' stop '*|bootout*) [ -f pid ] && kill $(cat pid) && rm pid;;
        esac"#;
    let manager = manager
        .replace("@HOME@", &home.to_string_lossy())
        .replace("@FILE@", &file.to_string_lossy());
    script(&bin, "systemctl", &manager);
    script(&bin, "launchctl", &manager);
    let _stop = KillOnDrop(home.join("pid"));
    script(&bin, "loginctl", "echo yes");
    let run_with = |token: &str, args: &[&str]| {
        let out = gossip(home)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("GOSSIP_TOKEN", token)
            .arg("service")
            .args(args)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        (
            out.status.success(),
            said,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let run = |args: &[&str]| run_with("", args);
    let answers = || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
    let listen = format!("0.0.0.0:{port}");
    let token = || {
        let config = std::fs::read(home.join(".gossip/config.json")).unwrap();
        let config: Value = serde_json::from_slice(&config).unwrap();
        config["token"].as_str().unwrap().to_string()
    };

    let (ok, said, error) = run(&["install", "--listen", &listen]);
    assert!(ok, "{error}");
    assert!(said.contains("running in the background") && said.contains("Created a password"));
    let first = token();
    assert_eq!(first.len(), 64);
    assert!(!said.contains(&first));
    assert!(std::fs::read_to_string(&file).unwrap().contains(&listen));

    // Again, as after an update: the password stays.
    let (ok, said, error) = run(&[
        "install",
        "--listen",
        &listen,
        "--wakes-per-hour",
        "3",
        "--memory",
    ]);
    assert!(ok, "{error}");
    assert!(!said.contains("Created a password"));
    assert_eq!(token(), first);
    assert!(said.contains(&format!("install --listen {listen} --wakes-per-hour 3")));
    let installed = std::fs::read_to_string(&file).unwrap();
    assert!(installed.contains("--wakes-per-hour"));
    assert!(installed.contains("--memory"));

    // Another password in the terminal does not replace the saved one.
    let (ok, _, error) = run_with("other", &["install", "--listen", &listen]);
    assert!(!ok && error.contains("Unset it"), "{error}");
    assert!(token() == first && answers());

    // If the new options do not work, the old ones stay.
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = other.local_addr().unwrap().to_string();
    let missing = home.join("missing/hub.db");
    let attempts: [(&[&str], &str); 3] = [
        (&["install", "--listen", &busy], "already in use"),
        (
            &["install", "--listen", "192.0.2.1:7717"],
            "cannot listen on",
        ),
        (
            &[
                "install",
                "--listen",
                &listen,
                "--db",
                missing.to_str().unwrap(),
            ],
            "did not start",
        ),
    ];
    for (args, reason) in attempts {
        let (ok, _, error) = run(args);
        assert!(!ok && error.contains(reason), "{error}");
        assert!(error.contains("starting again as it was"), "{error}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), installed);
        let start = Instant::now();
        while !answers() {
            assert!(start.elapsed() < Duration::from_secs(5), "{reason}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    let (ok, said, _) = run(&["remove"]);
    assert!(ok && said.contains("Stopped and removed"), "{said}");
    assert!(!file.exists() && home.join(".gossip/hub.db").exists());
    assert!(run(&["remove"]).1.contains("not installed"));

    // A hub someone started by hand is in the way.
    let _taken = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let (ok, _, error) = run(&["install", "--listen", &listen]);
    assert!(!ok && error.contains("stop it first"), "{error}");
    assert!(!file.exists());
}

#[test]
fn setup_adds_its_settings_and_removes_only_those() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let bin = home.join("bin");
    let log = |name: &str, version: &str| {
        format!(
            "if [ \"$1\" = --version ]; then echo '{version}'; else echo \"{name} $@\" >> '{}'; fi",
            home.join("log").display()
        )
    };
    script(&bin, "claude", &log("claude", "2.1.358 (Claude Code)"));
    script(&bin, "codex", &log("codex", "codex-cli 0.177.1"));
    script(&bin, "opencode", &log("opencode", "opencode v2.6.7"));
    let run = |args: &[&str], stdin: Stdio| {
        let out = gossip(home)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("GOSSIP_TOKEN", "s3cret")
            .arg("setup")
            .args(args)
            .stdin(stdin)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let read = |path: &str| std::fs::read_to_string(home.join(path)).unwrap();

    let mine = "{\n  \"model\": \"opus\",\n  \"permissions\": {\n    \"allow\": [\n      \"Bash(ls)\"\n    ]\n  }\n}\n";
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(home.join(".claude/settings.json"), mine).unwrap();

    // Not answering means no.
    assert!(run(&[], Stdio::null()).contains("Nothing was changed"));
    assert_eq!(read(".claude/settings.json"), mine);
    let plan: Value = serde_json::from_str(&run(&["--plan"], Stdio::null())).unwrap();
    assert_eq!(plan[0]["id"], "claude");
    assert_eq!(plan[2]["state"], "ready");
    let changes = plan[0]["changes"].to_string();
    assert!(
        changes.contains(".claude/settings.json (add hooks)"),
        "{changes}"
    );
    assert_eq!(read(".claude/settings.json"), mine);
    assert!(!home.join("log").exists() && !home.join(".gossip").exists());

    let install = ["--yes", "--allow-tools", "--url", "http://hub:7717/"];
    let said = run(&install, Stdio::null());
    assert!(!said.contains("s3cret"));
    let settings = read(".claude/settings.json");
    let parsed: Value = serde_json::from_str(&settings).unwrap();
    assert_eq!(parsed["model"], "opus");
    assert_eq!(
        parsed["permissions"]["allow"],
        json!(["Bash(ls)", "mcp__gossip"])
    );
    assert_eq!(parsed["hooks"]["Stop"][0]["hooks"][1]["asyncRewake"], true);
    assert!(parsed["hooks"]["Interrupt"].is_array());
    assert!(read(".codex/hooks.json").contains("hook codex"));
    assert!(read(".config/opencode/plugins/gossip.js").contains("synthetic"));
    let calls = read("log");
    for call in [
        "claude mcp add -s user gossip -- ",
        "codex mcp add gossip -- ",
        "opencode mcp add --global gossip -- ",
    ] {
        assert!(calls.contains(call), "{calls}");
    }
    let config: Value = serde_json::from_str(&read(".gossip/config.json")).unwrap();
    assert_eq!(
        config,
        json!({ "url": "http://hub:7717", "token": "s3cret" })
    );
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(home.join(".gossip/config.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    run(&install, Stdio::null());
    assert_eq!(read(".claude/settings.json"), settings);

    run(&["--remove", "--yes"], Stdio::null());
    assert_eq!(read(".claude/settings.json"), mine);
    assert_eq!(read(".codex/hooks.json"), "{}\n");
    assert!(!home.join(".config/opencode/plugins/gossip.js").exists());
}

#[test]
fn setup_skips_opencode_1() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    script(&bin, "opencode", "echo 1.19.6");
    let out = gossip(home.path())
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .args(["setup", "--yes", "--client", "opencode"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("needs OpenCode 2 or later, and you have 1.19.6"),
        "{said}"
    );

    let out = gossip(home.path())
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .args(["setup", "--plan"])
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        plan[0],
        json!({
            "id": "claude", "label": "Claude Code", "state": "missing", "changes": []
        })
    );
    assert_eq!(plan[2]["state"], "unsupported");
    assert!(plan[2]["why"].as_str().unwrap().contains("1.19.6"));
}

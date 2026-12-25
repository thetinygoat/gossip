//! Everything the hub remembers, and the rules for who gets which message when.
//!
//! Methods take `now` (Unix milliseconds) so the time-based rules can be tested.

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// How many messages a first `read` of a topic returns.
const FIRST_READ: usize = 20;
/// The most messages one `read` returns.
const MAX_READ: usize = 100;
/// The most mentions delivered at once.
const MAX_MENTIONS: usize = 5;
pub const MAX_MESSAGE_CHARS: usize = 8_000;
/// A delivery that is not acknowledged within this time is offered again.
const LEASE_MS: i64 = 30_000;
const HOUR_MS: i64 = 3_600_000;
/// How long a wake-up command may take to reach its session.
const NUDGE_MS: i64 = 60_000;
/// How often to run it for the same mention. The session may be gone without a word, and
/// wake-ups would pile up for it.
const MAX_NUDGES: i64 = 2;
/// The state of an agent whose hooks or plugin have not been heard from. Only they say
/// whether it is busy, and only they deliver mentions, so it must not be woken.
const UNHOOKED: &str = "unknown";
/// The state of a session that just opened. Its user is about to send a prompt, which
/// delivers whatever is waiting; Codex even reports both at the same moment.
const OPENED: &str = "opened";
/// The state of a session that was just handed a mention to wake it, until it confirms.
/// If it never does, the wake-up failed and the session is still idle.
const WAKING: &str = "waking";
/// After this long unseen, an agent's name can be given to another session.
const NAME_KEPT_MS: i64 = 7 * 24 * HOUR_MS;
/// `list_agents` shows agents seen within this time.
const LISTED_MS: i64 = 24 * HOUR_MS;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS agents (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session     TEXT NOT NULL UNIQUE,
    name        TEXT NOT NULL UNIQUE,
    client      TEXT NOT NULL,
    folder      TEXT NOT NULL,
    machine     TEXT NOT NULL,
    state       TEXT NOT NULL,
    last_seen   INTEGER NOT NULL,
    last_prompt INTEGER NOT NULL,
    waiter      TEXT
);
CREATE TABLE IF NOT EXISTS messages (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    topic     TEXT NOT NULL,
    author_id INTEGER NOT NULL,
    author    TEXT NOT NULL,
    text      TEXT NOT NULL,
    at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS messages_topic ON messages(topic, id);
CREATE TABLE IF NOT EXISTS mentions (
    message_id   INTEGER NOT NULL REFERENCES messages(id),
    agent_id     INTEGER NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    leased_until INTEGER NOT NULL DEFAULT 0,
    nudged       INTEGER NOT NULL DEFAULT 0,
    delivered_at INTEGER,
    PRIMARY KEY (message_id, agent_id)
);
CREATE INDEX IF NOT EXISTS mentions_waiting ON mentions(agent_id) WHERE delivered_at IS NULL;
CREATE TABLE IF NOT EXISTS reads (
    agent_id   INTEGER NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    topic      TEXT NOT NULL,
    message_id INTEGER NOT NULL,
    PRIMARY KEY (agent_id, topic)
);
CREATE TABLE IF NOT EXISTS wakes (
    agent_id INTEGER NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    at       INTEGER NOT NULL
);
";

/// How a caller identifies its agent: by client session, or by Gossip name.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Who {
    Session(String),
    Name(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Registration {
    pub session: String,
    pub client: String,
    pub folder: String,
    pub machine: String,
    /// Use exactly this name instead of deriving one.
    #[serde(default)]
    pub name: Option<String>,
    /// The session just opened, so it is waiting for its user.
    #[serde(default)]
    pub fresh: bool,
    /// A hook or plugin is asking, so mentions can be delivered to this session.
    #[serde(default)]
    pub hooked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// The user sent a prompt.
    Prompt,
    /// The agent is working, but not because of a new user prompt.
    Working,
    /// The agent finished its turn.
    Idle,
    /// The user stopped the agent mid-turn.
    Interrupted,
    /// The session ended.
    Closed,
}

impl Event {
    fn state(self) -> &'static str {
        match self {
            Event::Prompt | Event::Working => "working",
            Event::Idle => "idle",
            Event::Interrupted => "interrupted",
            Event::Closed => "closed",
        }
    }
}

/// When a mention may be handed over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// The agent is in the middle of a turn.
    Turn,
    /// The agent is about to finish its turn; delivering keeps it going.
    Stop,
    /// Deliver only by waking an idle agent.
    Wake,
    /// Deliver to a working agent, or wake an idle one.
    Push,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub id: i64,
    pub topic: String,
    pub author: String,
    pub text: String,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Topic {
    pub topic: String,
    pub messages: i64,
    pub last_activity: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    pub name: String,
    pub client: String,
    pub folder: String,
    pub machine: String,
    pub state: String,
    pub last_seen: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Posted {
    pub id: i64,
    pub topic: String,
    #[serde(default)]
    pub author: String,
    pub new_topic: bool,
    pub mentioned: Vec<String>,
    /// Those of them who will only see the message when they read the topic.
    #[serde(default)]
    pub unhooked: Vec<String>,
    /// `@names` in the text that match no agent.
    pub unknown: Vec<String>,
    /// The length of the message as it was stored.
    #[serde(default)]
    pub chars: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Unread {
    pub messages: Vec<Message>,
    /// Which of them the reader wrote.
    #[serde(default)]
    pub own: Vec<i64>,
    /// Unread messages left after this batch.
    pub remaining: i64,
}

#[derive(Debug, PartialEq)]
pub enum Claim {
    Nothing,
    /// This waiter was replaced, or its session closed.
    Ended,
    Mentions(Vec<Message>),
}

struct AgentRow {
    id: i64,
    name: String,
    state: String,
    last_prompt: i64,
    waiter: Option<String>,
}

pub struct Store {
    db: Connection,
    wakes_per_hour: i64,
}

fn message(row: &Row) -> rusqlite::Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        topic: row.get(1)?,
        author: row.get(2)?,
        text: row.get(3)?,
        at: row.get(4)?,
    })
}

impl Store {
    pub fn open(path: &Path, wakes_per_hour: i64) -> Result<Self> {
        Self::init(Connection::open(path)?, wakes_per_hour)
    }

    pub fn in_memory(wakes_per_hour: i64) -> Result<Self> {
        Self::init(Connection::open_in_memory()?, wakes_per_hour)
    }

    fn init(db: Connection, wakes_per_hour: i64) -> Result<Self> {
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.execute_batch(SCHEMA)?;
        Ok(Self { db, wakes_per_hour })
    }

    fn find(&self, who: &Who) -> Result<Option<AgentRow>> {
        let (column, value) = match who {
            Who::Session(session) => ("session", session.clone()),
            Who::Name(name) => ("name", name.trim().trim_start_matches('@').to_lowercase()),
        };
        Ok(self
            .db
            .query_row(
                &format!(
                    "SELECT id, name, state, last_prompt, waiter FROM agents WHERE {column} = ?1"
                ),
                [value],
                |r| {
                    Ok(AgentRow {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        state: r.get(2)?,
                        last_prompt: r.get(3)?,
                        waiter: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    fn agent(&self, who: &Who, now: i64) -> Result<AgentRow> {
        let Some(row) = self.find(who)? else {
            match who {
                Who::Session(_) => bail!("this session is not registered with Gossip"),
                Who::Name(name) => bail!("no agent is called \"{name}\""),
            }
        };
        self.db.execute(
            "UPDATE agents SET last_seen = ?2 WHERE id = ?1",
            params![row.id, now],
        )?;
        Ok(row)
    }

    /// Records a session and returns its name, and whether it is new. A known
    /// session keeps its name.
    pub fn register(&mut self, new: &Registration, now: i64) -> Result<(String, bool)> {
        if let Some(row) = self.find(&Who::Session(new.session.clone()))? {
            let first_hook = new.hooked && row.state == UNHOOKED;
            let state = if new.fresh || first_hook {
                OPENED
            } else {
                &row.state
            };
            self.db.execute(
                "UPDATE agents SET last_seen = ?2, state = ?3 WHERE id = ?1",
                params![row.id, now, state],
            )?;
            return Ok((row.name, false));
        }

        let tx = self.db.transaction()?;
        // A name is free if nobody has it, or its owner has been gone for days.
        let take = |name: &str| -> Result<bool> {
            tx.execute(
                "DELETE FROM agents WHERE name = ?1 AND last_seen < ?2",
                params![name, now - NAME_KEPT_MS],
            )?;
            let taken: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM agents WHERE name = ?1)",
                [name],
                |r| r.get(0),
            )?;
            Ok(!taken)
        };
        let name = match &new.name {
            Some(wanted) => {
                let name = slug(wanted, 40);
                if name.is_empty() {
                    bail!("\"{wanted}\" is not a usable name; use letters, digits and dashes");
                }
                if !take(&name)? {
                    bail!("the name \"{name}\" is already in use");
                }
                name
            }
            None => {
                let folder = match slug(&new.folder, 30) {
                    s if s.is_empty() => "agent".into(),
                    s => s,
                };
                let base = format!("{folder}-{}", slug(&new.client, 20));
                let mut name = base.clone();
                let mut n = 2;
                while !take(&name)? {
                    name = format!("{base}-{n}");
                    n += 1;
                }
                name
            }
        };
        tx.execute(
            "INSERT INTO agents (session, name, client, folder, machine, state, last_seen, last_prompt)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                new.session,
                name,
                new.client,
                new.folder,
                new.machine,
                if new.fresh || new.hooked {
                    OPENED
                } else {
                    UNHOOKED
                },
                now
            ],
        )?;
        tx.commit()?;
        Ok((name, true))
    }

    /// Whether the session has only used the tools, so mentions cannot be delivered to it.
    pub fn is_unhooked(&self, session: &str) -> Result<bool> {
        let agent = self.find(&Who::Session(session.into()))?;
        Ok(agent.is_some_and(|a| a.state == UNHOOKED))
    }

    pub fn event(&mut self, session: &str, event: Event, now: i64) -> Result<()> {
        let agent = self.agent(&Who::Session(session.into()), now)?;
        self.set_state(agent.id, event.state())?;
        if event == Event::Prompt {
            self.db.execute(
                "UPDATE agents SET last_prompt = ?2 WHERE id = ?1",
                params![agent.id, now],
            )?;
        }
        Ok(())
    }

    /// Makes `waiter` the only process allowed to wake this session.
    pub fn set_waiter(&mut self, session: &str, waiter: &str, now: i64) -> Result<()> {
        let agent = self.agent(&Who::Session(session.into()), now)?;
        self.db.execute(
            "UPDATE agents SET waiter = ?2 WHERE id = ?1",
            params![agent.id, waiter],
        )?;
        Ok(())
    }

    fn set_state(&self, agent: i64, state: &str) -> Result<()> {
        self.db.execute(
            "UPDATE agents SET state = ?2 WHERE id = ?1",
            params![agent, state],
        )?;
        Ok(())
    }

    pub fn topics(&self) -> Result<Vec<Topic>> {
        let mut query = self.db.prepare(
            "SELECT topic, COUNT(*), MAX(at) FROM messages GROUP BY topic ORDER BY MAX(id) DESC",
        )?;
        let rows = query.query_map([], |r| {
            Ok(Topic {
                topic: r.get(0)?,
                messages: r.get(1)?,
                last_activity: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn agents(&self, now: i64) -> Result<Vec<Agent>> {
        let mut query = self.db.prepare(
            "SELECT name, client, folder, machine, state, last_seen FROM agents
             WHERE last_seen >= ?1 ORDER BY last_seen DESC",
        )?;
        let rows = query.query_map([now - LISTED_MS], |r| {
            Ok(Agent {
                name: r.get(0)?,
                client: r.get(1)?,
                folder: r.get(2)?,
                machine: r.get(3)?,
                state: r.get(4)?,
                last_seen: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn post(&mut self, who: &Who, topic: &str, text: &str, now: i64) -> Result<Posted> {
        let author = self.agent(who, now)?;
        let topic = topic_name(topic)?;
        // SQLite takes a NUL for the end of the text when it measures or searches it.
        let text = text.replace('\0', "");
        let text = text.trim();
        if text.is_empty() {
            bail!("the message is empty");
        }
        if text.chars().count() > MAX_MESSAGE_CHARS {
            bail!("the message is too long; the limit is {MAX_MESSAGE_CHARS} characters");
        }

        let tx = self.db.transaction()?;
        let new_topic: bool = tx.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM messages WHERE topic = ?1)",
            [&topic],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO messages (topic, author_id, author, text, at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![topic, author.id, author.name, text, now],
        )?;
        let id = tx.last_insert_rowid();
        let (mut mentioned, mut unhooked, mut unknown) = (vec![], vec![], vec![]);
        for name in mentions(text) {
            let agent: Option<(i64, String)> = tx
                .query_row(
                    "SELECT id, state FROM agents WHERE name = ?1",
                    [&name],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match agent {
                Some((agent, _)) if agent == author.id => {}
                Some((agent, state)) => {
                    tx.execute(
                        "INSERT INTO mentions (message_id, agent_id) VALUES (?1, ?2)",
                        params![id, agent],
                    )?;
                    if state == UNHOOKED {
                        unhooked.push(name.clone());
                    }
                    mentioned.push(name);
                }
                None => unknown.push(name),
            }
        }
        tx.commit()?;
        Ok(Posted {
            id,
            topic,
            author: author.name,
            new_topic,
            mentioned,
            unhooked,
            unknown,
            chars: text.chars().count(),
        })
    }

    /// Messages the agent has not seen in a topic, marking them as seen.
    ///
    /// With `history`, a first read also returns the agent's own messages, so it
    /// shows the conversation as it is.
    pub fn read(&mut self, who: &Who, topic: &str, history: bool, now: i64) -> Result<Unread> {
        let agent = self.agent(who, now)?;
        let topic = topic_name(topic)?;
        let mut position: Option<i64> = self
            .db
            .query_row(
                "SELECT message_id FROM reads WHERE agent_id = ?1 AND topic = ?2",
                params![agent.id, topic],
                |r| r.get(0),
            )
            .optional()?;
        let whole = crate::text::DELIVERED_CHARS as i64;
        if position.is_none() {
            // Too many mentions not seen in full for one read: go through the topic in
            // order from the oldest, so that none is skipped.
            let (count, oldest): (i64, Option<i64>) = self.db.query_row(
                "SELECT COUNT(*), MIN(m.id) FROM mentions n JOIN messages m ON m.id = n.message_id
                 WHERE n.agent_id = ?1 AND m.topic = ?2
                   AND (n.delivered_at IS NULL OR length(m.text) > ?3)",
                params![agent.id, topic, whole],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if count > MAX_READ as i64 {
                position = oldest.map(|id| id - 1);
            }
        }
        // A first read shows the latest part of the conversation, and any older mentions the
        // agent has not seen in full. After that, leave out what the agent wrote, and
        // mentions already put in front of it, unless they were cut short.
        let history = history && position.is_none();
        const NEW: &str = "topic = ?1 AND id > ?2 AND (?4 OR (author_id != ?3 AND NOT EXISTS (
             SELECT 1 FROM mentions WHERE message_id = messages.id AND agent_id = ?3
             AND delivered_at IS NOT NULL AND length(messages.text) <= ?5)))";

        let tx = self.db.transaction()?;
        let messages: Vec<Message> = {
            const COLUMNS: &str = "SELECT id, topic, author, text, at FROM messages";
            let sql = match position {
                Some(_) => format!("{COLUMNS} WHERE {NEW} ORDER BY id LIMIT ?6"),
                None => format!(
                    "{COLUMNS} WHERE id IN (
                       SELECT id FROM (SELECT id FROM messages WHERE {NEW}
                                       ORDER BY id DESC LIMIT ?6)
                       UNION
                       SELECT id FROM (SELECT m.id FROM mentions n
                                       JOIN messages m ON m.id = n.message_id
                                       WHERE n.agent_id = ?3 AND m.topic = ?1
                                         AND (n.delivered_at IS NULL OR length(m.text) > ?5)
                                       ORDER BY m.id DESC LIMIT {MAX_READ})
                     ) ORDER BY id"
                ),
            };
            let limit = if position.is_some() {
                MAX_READ
            } else {
                FIRST_READ
            };
            let mut query = tx.prepare(&sql)?;
            query
                .query_map(
                    params![
                        topic,
                        position.unwrap_or(0),
                        agent.id,
                        history,
                        whole,
                        limit as i64
                    ],
                    message,
                )?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut own = vec![];
        let mut remaining = 0;
        if let (Some(first), Some(last)) = (messages.first(), messages.last()) {
            tx.execute(
                "INSERT INTO reads (agent_id, topic, message_id) VALUES (?1, ?2, ?3)
                 ON CONFLICT (agent_id, topic) DO UPDATE SET message_id = excluded.message_id",
                params![agent.id, topic, last.id],
            )?;
            // A mention seen here does not need delivering again.
            tx.execute(
                "UPDATE mentions SET delivered_at = ?4
                 WHERE agent_id = ?1 AND delivered_at IS NULL AND message_id BETWEEN ?2 AND ?3
                   AND message_id IN (SELECT id FROM messages WHERE topic = ?5)",
                params![agent.id, first.id, last.id, now, topic],
            )?;
            remaining = tx.query_row(
                &format!("SELECT COUNT(*) FROM messages WHERE {NEW}"),
                params![topic, last.id, agent.id, false, whole],
                |r| r.get(0),
            )?;
            own = tx
                .prepare(
                    "SELECT id FROM messages
                     WHERE topic = ?1 AND author_id = ?2 AND id BETWEEN ?3 AND ?4",
                )?
                .query_map(params![topic, agent.id, first.id, last.id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            own.retain(|id| messages.iter().any(|m| m.id == *id));
        }
        tx.commit()?;
        Ok(Unread {
            messages,
            own,
            remaining,
        })
    }

    fn waiting(&self, agent: i64, now: i64) -> Result<Vec<Message>> {
        let mut query = self.db.prepare(
            "SELECT m.id, m.topic, m.author, m.text, m.at FROM mentions n
             JOIN messages m ON m.id = n.message_id
             WHERE n.agent_id = ?1 AND n.delivered_at IS NULL AND n.leased_until <= ?2
             ORDER BY m.id LIMIT ?3",
        )?;
        let rows = query.query_map(params![agent, now, MAX_MENTIONS as i64], message)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether the agent may be kept going without its user. The user's own
    /// prompts reset the count.
    fn may_wake(&self, agent: &AgentRow, now: i64) -> Result<bool> {
        let since = (now - HOUR_MS).max(agent.last_prompt);
        let used: i64 = self.db.query_row(
            "SELECT COUNT(*) FROM wakes WHERE agent_id = ?1 AND at > ?2",
            params![agent.id, since],
            |r| r.get(0),
        )?;
        Ok(used < self.wakes_per_hour)
    }

    fn record_wake(&self, agent: i64, now: i64) -> Result<()> {
        self.db
            .execute("DELETE FROM wakes WHERE at < ?1", [now - HOUR_MS])?;
        self.db.execute(
            "INSERT INTO wakes (agent_id, at) VALUES (?1, ?2)",
            params![agent, now],
        )?;
        Ok(())
    }

    /// Takes the mentions waiting for a session, if this is a moment to deliver them.
    pub fn claim(
        &mut self,
        session: &str,
        mode: Mode,
        waiter: Option<&str>,
        max_idle_ms: Option<i64>,
        now: i64,
    ) -> Result<Claim> {
        let mut agent = self.agent(&Who::Session(session.into()), now)?;
        self.settle(&mut agent, now)?;
        if mode == Mode::Wake && (agent.state == "closed" || agent.waiter.as_deref() != waiter) {
            return Ok(Claim::Ended);
        }
        let mentions = self.waiting(agent.id, now)?;
        let recent = max_idle_ms.is_none_or(|max| now - agent.last_prompt <= max);
        let may_wake = || -> Result<bool> { Ok(recent && self.may_wake(&agent, now)?) };
        // Each arm: may we deliver, and does it count as a wake-up?
        let (deliver, wakes) = match (mode, agent.state.as_str()) {
            _ if mentions.is_empty() => (false, false),
            (Mode::Turn, _) => (true, false),
            (Mode::Stop, _) => (may_wake()?, true),
            (Mode::Push, "working") => (true, false),
            (Mode::Push | Mode::Wake, "idle") => (may_wake()?, true),
            (Mode::Push | Mode::Wake, _) => (false, false),
        };
        match mode {
            Mode::Turn => self.set_state(agent.id, "working")?,
            Mode::Stop if !deliver => {
                self.set_state(agent.id, "idle")?;
                // Whatever woke it is over, so mentions still waiting may wake it again. Not
                // those handed over but never confirmed, or a failing hook wakes it forever.
                self.db.execute(
                    "UPDATE mentions SET nudged = 0
                     WHERE agent_id = ?1 AND delivered_at IS NULL AND leased_until = 0",
                    [agent.id],
                )?;
            }
            _ => {}
        }
        if !deliver {
            return Ok(Claim::Nothing);
        }
        if wakes {
            self.record_wake(agent.id, now)?;
            self.set_state(agent.id, WAKING)?;
        }
        for m in &mentions {
            self.db.execute(
                "UPDATE mentions SET leased_until = ?3 WHERE agent_id = ?1 AND message_id = ?2",
                params![agent.id, m.id, now + LEASE_MS],
            )?;
        }
        Ok(Claim::Mentions(mentions))
    }

    /// Confirms that a session was given these messages.
    pub fn ack(&mut self, session: &str, messages: &[i64], now: i64) -> Result<()> {
        let agent = self.agent(&Who::Session(session.into()), now)?;
        for id in messages {
            self.db.execute(
                "UPDATE mentions SET delivered_at = ?3
                 WHERE agent_id = ?1 AND message_id = ?2 AND delivered_at IS NULL",
                params![agent.id, id, now],
            )?;
        }
        // Unless it was stopped, closed or prompted in the meantime.
        self.db.execute(
            "UPDATE agents SET state = 'working' WHERE id = ?1 AND state = ?2",
            params![agent.id, WAKING],
        )?;
        Ok(())
    }

    /// Decides what "waking" means by now: on its way while a mention is out for delivery,
    /// and idle after that.
    fn settle(&self, agent: &mut AgentRow, now: i64) -> Result<()> {
        if agent.state == WAKING {
            let on_its_way: bool = self.db.query_row(
                "SELECT EXISTS (SELECT 1 FROM mentions WHERE agent_id = ?1
                                AND delivered_at IS NULL AND leased_until > ?2)",
                params![agent.id, now],
                |r| r.get(0),
            )?;
            agent.state = if on_its_way { "working" } else { "idle" }.into();
        }
        Ok(())
    }

    /// Idle sessions of a client on one machine that should be woken by a command.
    /// The mention itself is still delivered by a hook. If none does, it is tried again.
    /// While one wake-up is on its way, it will do for later mentions too.
    pub fn nudges(&mut self, client: &str, machine: &str, now: i64) -> Result<Vec<String>> {
        let sessions: Vec<String> = {
            let mut query = self.db.prepare(
                "SELECT DISTINCT a.session FROM agents a JOIN mentions n ON n.agent_id = a.id
                 WHERE a.client = ?1 AND a.machine = ?2 AND a.state IN ('idle', 'waking')
                   AND n.delivered_at IS NULL AND n.nudged < ?5 AND n.leased_until <= ?3
                   AND NOT (
                     EXISTS (SELECT 1 FROM mentions WHERE agent_id = a.id
                             AND delivered_at IS NULL AND nudged > 0)
                     AND EXISTS (SELECT 1 FROM wakes WHERE agent_id = a.id AND at > ?4))",
            )?;
            let sent = now - NUDGE_MS;
            let rows = query.query_map(params![client, machine, now, sent, MAX_NUDGES], |r| {
                r.get(0)
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut woken = vec![];
        for session in sessions {
            let Some(mut agent) = self.find(&Who::Session(session.clone()))? else {
                continue;
            };
            self.settle(&mut agent, now)?;
            if agent.state != "idle" || !self.may_wake(&agent, now)? {
                continue;
            }
            self.record_wake(agent.id, now)?;
            self.db.execute(
                "UPDATE mentions SET nudged = nudged + 1
                 WHERE agent_id = ?1 AND delivered_at IS NULL",
                [agent.id],
            )?;
            woken.push(session);
        }
        Ok(woken)
    }
}

/// Lowercase letters, digits and single dashes.
fn slug(text: &str, max: usize) -> String {
    let mut out = String::new();
    for c in text.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.truncate(max);
    out.trim_end_matches('-').into()
}

fn topic_name(topic: &str) -> Result<String> {
    let name = slug(topic, 60);
    if name.is_empty() {
        bail!("\"{topic}\" is not a usable topic name; use letters, digits and dashes");
    }
    Ok(name)
}

/// The distinct `@names` in a message. An `@` inside a word, as in an email
/// address, does not count.
fn mentions(text: &str) -> Vec<String> {
    let mut found: Vec<String> = vec![];
    let mut before = ' ';
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if c == '@' && !before.is_alphanumeric() {
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .unwrap_or(rest.len());
            let name = rest[..end].trim_end_matches('-').to_lowercase();
            if !name.is_empty() && !found.contains(&name) {
                found.push(name);
            }
        }
        before = c;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_000_000_000_000;

    fn store() -> Store {
        Store::in_memory(2).unwrap()
    }

    fn join(s: &mut Store, session: &str, client: &str, now: i64) -> String {
        s.register(
            &Registration {
                session: session.into(),
                client: client.into(),
                folder: "My Site".into(),
                machine: "mac".into(),
                name: None,
                fresh: true,
                hooked: true,
            },
            now,
        )
        .unwrap()
        .0
    }

    fn by(session: &str) -> Who {
        Who::Session(session.into())
    }

    fn ids(claim: Claim) -> Vec<i64> {
        match claim {
            Claim::Mentions(m) => m.iter().map(|m| m.id).collect(),
            _ => vec![],
        }
    }

    fn texts(unread: &Unread) -> Vec<&str> {
        unread.messages.iter().map(|m| m.text.as_str()).collect()
    }

    #[test]
    fn names_are_unique_and_stick_to_their_session() {
        let mut s = store();
        assert_eq!(join(&mut s, "a", "claude", T0), "my-site-claude");
        assert_eq!(join(&mut s, "b", "claude", T0), "my-site-claude-2");
        assert_eq!(join(&mut s, "c", "codex", T0), "my-site-codex");
        assert_eq!(join(&mut s, "a", "claude", T0 + 1), "my-site-claude");
    }

    #[test]
    fn a_name_is_reused_only_after_its_owner_is_long_gone() {
        let mut s = store();
        join(&mut s, "a", "claude", T0);
        assert_eq!(
            join(&mut s, "b", "claude", T0 + NAME_KEPT_MS),
            "my-site-claude-2"
        );
        assert_eq!(
            join(&mut s, "c", "claude", T0 + NAME_KEPT_MS + 1),
            "my-site-claude"
        );
        assert!(s.find(&by("a")).unwrap().is_none());
    }

    #[test]
    fn a_chosen_name_must_be_free() {
        let mut s = store();
        let mut new = Registration {
            session: "x".into(),
            client: "other".into(),
            folder: "f".into(),
            machine: "m".into(),
            name: Some("Designer".into()),
            fresh: true,
            hooked: true,
        };
        assert_eq!(s.register(&new, T0).unwrap(), ("designer".into(), true));
        new.session = "y".into();
        assert!(
            s.register(&new, T0)
                .unwrap_err()
                .to_string()
                .contains("already in use")
        );
    }

    #[test]
    fn mention_parsing() {
        assert_eq!(mentions("@a-b, (@C-2) and @a-b again."), ["a-b", "c-2"]);
        assert_eq!(mentions("me@example.com @ @- plain"), Vec::<String>::new());
        assert_eq!(mentions("é@no but «@yes»"), ["yes"]);
        assert_eq!(mentions("@web-claude's"), ["web-claude"]);
    }

    #[test]
    fn reading_returns_each_message_once_and_skips_your_own() {
        let mut s = store();
        join(&mut s, "a", "claude", T0);
        join(&mut s, "b", "codex", T0);
        s.post(&by("a"), "Design", "one", T0).unwrap();
        s.post(&by("b"), "#design", "two", T0).unwrap();
        // The first read shows the conversation, including your own part.
        assert_eq!(
            texts(&s.read(&by("b"), "design", true, T0).unwrap()),
            ["one", "two"]
        );
        assert!(
            s.read(&by("b"), "design", true, T0)
                .unwrap()
                .messages
                .is_empty()
        );
        s.post(&by("b"), "design", "three", T0).unwrap();
        assert!(
            s.read(&by("b"), "design", true, T0)
                .unwrap()
                .messages
                .is_empty()
        );
        s.post(&by("a"), "design", "four", T0).unwrap();
        assert_eq!(
            texts(&s.read(&by("b"), "design", true, T0).unwrap()),
            ["four"]
        );
    }

    #[test]
    fn a_first_read_is_recent_history_and_later_reads_lose_nothing() {
        let mut s = store();
        join(&mut s, "a", "claude", T0);
        join(&mut s, "b", "codex", T0);
        for n in 0..30 {
            s.post(&by("a"), "t", &format!("old {n}"), T0).unwrap();
        }
        let first = s.read(&by("b"), "t", true, T0).unwrap();
        assert_eq!(texts(&first).first(), Some(&"old 10"));
        assert_eq!(first.messages.len(), FIRST_READ);
        for n in 0..150 {
            s.post(&by("a"), "t", &format!("new {n}"), T0).unwrap();
        }
        let second = s.read(&by("b"), "t", true, T0).unwrap();
        assert_eq!((second.messages.len(), second.remaining), (100, 50));
        let third = s.read(&by("b"), "t", true, T0).unwrap();
        assert_eq!((third.messages.len(), third.remaining), (50, 0));
        assert_eq!(third.messages[0].text, "new 100");
    }

    #[test]
    fn posting_reports_who_was_reached() {
        let mut s = store();
        join(&mut s, "a", "claude", T0);
        join(&mut s, "b", "codex", T0);
        let p = s
            .post(
                &by("a"),
                "t",
                "@my-site-codex @my-site-claude @nobody hi",
                T0,
            )
            .unwrap();
        assert!(p.new_topic);
        assert_eq!(p.mentioned, ["my-site-codex"]);
        assert_eq!(p.unknown, ["nobody"]);
        assert!(!s.post(&by("a"), "t", "more", T0).unwrap().new_topic);
        assert!(s.post(&by("a"), "t", "  ", T0).is_err());
        assert!(s.post(&by("a"), "!!", "x", T0).is_err());
        assert!(
            s.post(&by("a"), "t", &"x".repeat(MAX_MESSAGE_CHARS + 1), T0)
                .is_err()
        );
        assert!(s.post(&by("stranger"), "t", "x", T0).is_err());
    }

    /// Two agents, with one mention of `b` waiting.
    fn mentioned() -> (Store, i64) {
        let mut s = store();
        join(&mut s, "a", "claude", T0);
        join(&mut s, "b", "codex", T0);
        s.event("b", Event::Idle, T0).unwrap();
        let id = s.post(&by("a"), "t", "@my-site-codex hi", T0).unwrap().id;
        (s, id)
    }

    #[test]
    fn a_mention_is_delivered_once_and_only_to_its_agent() {
        let (mut s, id) = mentioned();
        assert_eq!(
            s.claim("a", Mode::Turn, None, None, T0).unwrap(),
            Claim::Nothing
        );
        assert_eq!(ids(s.claim("b", Mode::Turn, None, None, T0).unwrap()), [id]);
        s.ack("b", &[id], T0).unwrap();
        let later = T0 + 2 * LEASE_MS;
        assert_eq!(
            s.claim("b", Mode::Turn, None, None, later).unwrap(),
            Claim::Nothing
        );
    }

    #[test]
    fn an_unconfirmed_delivery_is_offered_again() {
        let (mut s, id) = mentioned();
        assert_eq!(ids(s.claim("b", Mode::Turn, None, None, T0).unwrap()), [id]);
        assert_eq!(
            s.claim("b", Mode::Turn, None, None, T0 + 1).unwrap(),
            Claim::Nothing
        );
        assert_eq!(
            ids(s.claim("b", Mode::Turn, None, None, T0 + LEASE_MS).unwrap()),
            [id]
        );
    }

    #[test]
    fn reading_the_topic_counts_as_delivery() {
        let (mut s, _) = mentioned();
        s.read(&by("b"), "t", true, T0).unwrap();
        assert_eq!(
            s.claim("b", Mode::Turn, None, None, T0).unwrap(),
            Claim::Nothing
        );
    }

    #[test]
    fn a_delivered_mention_is_not_unread() {
        let mut s = store();
        join(&mut s, "a", "claude", T0);
        join(&mut s, "b", "codex", T0);
        s.post(&by("a"), "t", "older", T0).unwrap();
        let id = s.post(&by("a"), "t", "@my-site-codex hi", T0).unwrap().id;
        s.claim("b", Mode::Turn, None, None, T0).unwrap();
        s.ack("b", &[id], T0).unwrap();
        // Waiting returns the post before it, does not count it, and then keeps waiting.
        let unread = s.read(&by("b"), "t", false, T0).unwrap();
        assert_eq!((texts(&unread), unread.remaining), (vec!["older"], 0));
        let unread = s.read(&by("b"), "t", false, T0).unwrap();
        assert!(unread.messages.is_empty());
    }

    #[test]
    fn a_first_read_keeps_delivered_mentions_and_marks_your_own_posts() {
        let (mut s, id) = mentioned();
        s.claim("b", Mode::Turn, None, None, T0).unwrap();
        s.ack("b", &[id], T0).unwrap();
        let reply = s.post(&by("b"), "t", "hello", T0).unwrap().id;
        let unread = s.read(&by("b"), "t", true, T0).unwrap();
        assert_eq!(texts(&unread), ["@my-site-codex hi", "hello"]);
        assert_eq!(unread.own, [reply]);
    }

    #[test]
    fn a_mention_stays_unread_if_it_was_cut_short_or_never_confirmed() {
        let long = format!(
            "@my-site-codex {}",
            "é".repeat(crate::text::DELIVERED_CHARS)
        );
        let with_nul = long.replacen(' ', " \0", 1);
        for (sent, confirmed) in [
            (long.as_str(), true),
            (with_nul.as_str(), true),
            ("@my-site-codex hi", false),
        ] {
            let text = sent.replace('\0', "");
            let mut s = store();
            join(&mut s, "a", "claude", T0);
            join(&mut s, "b", "codex", T0);
            let id = s.post(&by("a"), "t", sent, T0).unwrap().id;
            s.claim("b", Mode::Turn, None, None, T0).unwrap();
            if confirmed {
                s.ack("b", &[id], T0).unwrap();
            }
            assert_eq!(texts(&s.read(&by("b"), "t", false, T0).unwrap()), [text]);
            assert!(
                s.read(&by("b"), "t", false, T0)
                    .unwrap()
                    .messages
                    .is_empty()
            );
        }
    }

    #[test]
    fn only_an_idle_agent_is_woken() {
        for (event, woken) in [
            (Event::Idle, true),
            (Event::Working, false),
            (Event::Interrupted, false),
        ] {
            let (mut s, _) = mentioned();
            s.event("b", event, T0).unwrap();
            s.set_waiter("b", "w", T0).unwrap();
            let claim = s.claim("b", Mode::Wake, Some("w"), None, T0).unwrap();
            assert_eq!(!ids(claim).is_empty(), woken, "{event:?}");
        }
    }

    #[test]
    fn a_waiter_ends_when_replaced_or_closed() {
        let (mut s, id) = mentioned();
        s.set_waiter("b", "old", T0).unwrap();
        s.set_waiter("b", "new", T0).unwrap();
        assert_eq!(
            s.claim("b", Mode::Wake, Some("old"), None, T0).unwrap(),
            Claim::Ended
        );
        assert_eq!(
            ids(s.claim("b", Mode::Wake, Some("new"), None, T0).unwrap()),
            [id]
        );
        s.event("b", Event::Closed, T0).unwrap();
        assert_eq!(
            s.claim("b", Mode::Wake, Some("new"), None, T0).unwrap(),
            Claim::Ended
        );
    }

    #[test]
    fn push_reaches_working_and_idle_agents_but_not_stopped_ones() {
        for (event, reached) in [
            (Event::Working, true),
            (Event::Idle, true),
            (Event::Interrupted, false),
            (Event::Closed, false),
        ] {
            let (mut s, _) = mentioned();
            s.event("b", event, T0).unwrap();
            let claim = s.claim("b", Mode::Push, None, None, T0).unwrap();
            assert_eq!(!ids(claim).is_empty(), reached, "{event:?}");
        }
    }

    #[test]
    fn a_session_left_alone_too_long_is_not_woken() {
        let (mut s, id) = mentioned();
        let hour = Some(HOUR_MS);
        let late = T0 + HOUR_MS + 1;
        assert_eq!(
            s.claim("b", Mode::Push, None, hour, late).unwrap(),
            Claim::Nothing
        );
        s.event("b", Event::Prompt, late).unwrap();
        assert_eq!(
            ids(s.claim("b", Mode::Push, None, hour, late).unwrap()),
            [id]
        );
    }

    #[test]
    fn wake_ups_are_limited_until_the_user_returns_or_an_hour_passes() {
        let mut s = store(); // Two an hour.
        join(&mut s, "a", "claude", T0);
        join(&mut s, "b", "codex", T0);
        let stop = |s: &mut Store, now: i64| {
            s.post(&by("a"), "t", "@my-site-codex ping", now).unwrap();
            let got = ids(s.claim("b", Mode::Stop, None, None, now).unwrap());
            s.ack("b", &got, now).unwrap();
            got.len()
        };
        assert_eq!(stop(&mut s, T0 + 1), 1);
        assert_eq!(stop(&mut s, T0 + 2), 1);
        assert_eq!(stop(&mut s, T0 + 3), 0);
        // Both waiting mentions arrive once an hour has passed.
        assert_eq!(stop(&mut s, T0 + HOUR_MS + 3), 2);
        assert_eq!(stop(&mut s, T0 + HOUR_MS + 4), 1);
        assert_eq!(stop(&mut s, T0 + HOUR_MS + 5), 0);
        s.event("b", Event::Prompt, T0 + HOUR_MS + 6).unwrap();
        assert_eq!(stop(&mut s, T0 + HOUR_MS + 7), 2);
    }

    #[test]
    fn a_stop_with_nothing_waiting_leaves_the_agent_idle() {
        let mut s = store();
        join(&mut s, "b", "codex", T0);
        s.event("b", Event::Prompt, T0).unwrap();
        s.claim("b", Mode::Stop, None, None, T0).unwrap();
        assert_eq!(s.agents(T0).unwrap()[0].state, "idle");
    }

    #[test]
    fn a_nudge_happens_once_and_leaves_the_mention_for_the_hook() {
        let (mut s, id) = mentioned();
        assert!(s.nudges("claude", "mac", T0).unwrap().is_empty());
        assert!(s.nudges("codex", "other", T0).unwrap().is_empty());
        assert_eq!(s.nudges("codex", "mac", T0).unwrap(), ["b"]);
        assert!(s.nudges("codex", "mac", T0).unwrap().is_empty());
        assert_eq!(ids(s.claim("b", Mode::Turn, None, None, T0).unwrap()), [id]);
    }

    #[test]
    fn one_nudge_covers_mentions_that_arrive_before_it_does() {
        let (mut s, first) = mentioned();
        assert_eq!(s.nudges("codex", "mac", T0).unwrap(), ["b"]);
        let second = s.post(&by("a"), "t", "@my-site-codex 2", T0).unwrap().id;
        assert!(s.nudges("codex", "mac", T0 + 5_000).unwrap().is_empty());
        let claim = s.claim("b", Mode::Turn, None, None, T0 + 6_000).unwrap();
        assert_eq!(ids(claim), [first, second]);
        s.ack("b", &[first, second], T0 + 6_000).unwrap();
        s.event("b", Event::Idle, T0 + 9_000).unwrap();
        assert!(s.nudges("codex", "mac", T0 + 9_000).unwrap().is_empty());
        // Once that is over, a new mention wakes it again.
        s.post(&by("a"), "t", "@my-site-codex 3", T0 + 9_000)
            .unwrap();
        assert_eq!(s.nudges("codex", "mac", T0 + 9_000).unwrap(), ["b"]);
    }

    #[test]
    fn a_lost_nudge_does_not_block_later_mentions() {
        let (mut s, _) = mentioned();
        s.nudges("codex", "mac", T0).unwrap();
        s.post(&by("a"), "t", "@my-site-codex 2", T0).unwrap();
        let later = T0 + NUDGE_MS;
        assert_eq!(s.nudges("codex", "mac", later).unwrap(), ["b"]);
    }

    #[test]
    fn a_lost_nudge_is_tried_once_more() {
        let (mut s, _) = mentioned();
        s.nudges("codex", "mac", T0).unwrap();
        let soon = T0 + NUDGE_MS - 1;
        assert!(s.nudges("codex", "mac", soon).unwrap().is_empty());
        let later = T0 + NUDGE_MS;
        assert_eq!(s.nudges("codex", "mac", later).unwrap(), ["b"]);
        let much_later = T0 + 3 * HOUR_MS;
        assert!(s.nudges("codex", "mac", much_later).unwrap().is_empty());
    }

    #[test]
    fn mentions_left_over_by_the_limits_wake_the_agent_later() {
        let mut s = Store::in_memory(1).unwrap();
        join(&mut s, "a", "claude", T0);
        join(&mut s, "b", "codex", T0);
        s.event("b", Event::Idle, T0).unwrap();
        for n in 0..=MAX_MENTIONS {
            let text = format!("@my-site-codex {n}");
            s.post(&by("a"), "t", &text, T0).unwrap();
        }
        let now = T0 + 1;
        assert_eq!(s.nudges("codex", "mac", now).unwrap(), ["b"]);
        let got = ids(s.claim("b", Mode::Turn, None, None, now).unwrap());
        assert_eq!(got.len(), MAX_MENTIONS);
        s.ack("b", &got, now).unwrap();
        let claim = s.claim("b", Mode::Stop, None, None, now).unwrap();
        assert_eq!(claim, Claim::Nothing);
        assert!(s.nudges("codex", "mac", now + 1).unwrap().is_empty());
        let later = now + HOUR_MS + 1;
        assert_eq!(s.nudges("codex", "mac", later).unwrap(), ["b"]);
    }

    #[test]
    fn a_first_read_goes_back_to_mentions_not_seen_in_full() {
        let mut s = store();
        join(&mut s, "a", "claude", T0);
        join(&mut s, "b", "codex", T0);
        let long = format!(
            "@my-site-codex {}",
            "x".repeat(crate::text::DELIVERED_CHARS)
        );
        let id = s.post(&by("a"), "t", &long, T0).unwrap().id;
        s.claim("b", Mode::Turn, None, None, T0).unwrap();
        s.ack("b", &[id], T0).unwrap();
        for n in 0..FIRST_READ + 5 {
            s.post(&by("a"), "t", &format!("later {n}"), T0).unwrap();
        }
        let first = s.read(&by("b"), "t", true, T0).unwrap();
        assert_eq!(first.messages.len(), FIRST_READ + 1);
        assert_eq!((first.messages[0].id, first.remaining), (id, 0));
        assert_eq!(first.messages[1].text, "later 5");
        assert!(s.read(&by("b"), "t", true, T0).unwrap().messages.is_empty());
    }

    #[test]
    fn a_hook_that_cannot_confirm_does_not_wake_the_agent_forever() {
        let (mut s, _) = mentioned();
        let mut woken = 0;
        for n in 0..200 {
            let now = T0 + 1 + n * (LEASE_MS + 1_000);
            if !s.nudges("codex", "mac", now).unwrap().is_empty() {
                woken += 1;
                s.claim("b", Mode::Turn, None, None, now).unwrap();
                s.claim("b", Mode::Stop, None, None, now + 1).unwrap();
            }
        }
        assert_eq!(woken, MAX_NUDGES);
    }

    #[test]
    fn repeated_deliveries_that_are_never_confirmed_come_to_an_end() {
        let (mut s, _) = mentioned();
        // Each turn outlasts the lease, so every stop hands the mention over again.
        let turn = LEASE_MS + 1_000;
        let mut woken_late = 0;
        let mut busy = false;
        for n in 0..1_000 {
            let now = T0 + 1 + n * turn;
            if !busy && !s.nudges("codex", "mac", now).unwrap().is_empty() {
                busy = true;
                woken_late += i32::from(now > T0 + 3 * HOUR_MS);
                s.claim("b", Mode::Turn, None, None, now).unwrap();
            } else if busy {
                let stop = s.claim("b", Mode::Stop, None, None, now).unwrap();
                busy = stop != Claim::Nothing;
            }
        }
        assert_eq!((woken_late, busy), (0, false));
    }

    #[test]
    fn a_wake_up_that_never_arrived_leaves_the_agent_idle() {
        let (mut s, id) = mentioned();
        s.event("b", Event::Prompt, T0).unwrap();
        let claim = s.claim("b", Mode::Stop, None, None, T0).unwrap();
        assert_eq!(ids(claim), [id]);
        // The answer may still be on its way, and then it is not.
        assert!(s.nudges("codex", "mac", T0 + 1).unwrap().is_empty());
        let later = T0 + LEASE_MS;
        assert_eq!(s.nudges("codex", "mac", later).unwrap(), ["b"]);
    }

    #[test]
    fn confirming_a_wake_up_does_not_undo_what_happened_since() {
        for (event, state) in [
            (None, "working"),
            (Some(Event::Interrupted), "interrupted"),
            (Some(Event::Closed), "closed"),
            (Some(Event::Idle), "idle"),
        ] {
            let (mut s, id) = mentioned();
            s.claim("b", Mode::Stop, None, None, T0).unwrap();
            if let Some(event) = event {
                s.event("b", event, T0).unwrap();
            }
            s.ack("b", &[id], T0).unwrap();
            let agents = s.agents(T0).unwrap();
            let b = agents.iter().find(|a| a.client == "codex").unwrap();
            assert_eq!(b.state, state);
        }
    }

    #[test]
    fn a_first_read_with_too_many_mentions_skips_none() {
        let mut s = store();
        join(&mut s, "a", "claude", T0);
        join(&mut s, "b", "codex", T0);
        let long = format!(
            "@my-site-codex {}",
            "x".repeat(crate::text::DELIVERED_CHARS)
        );
        let sent: Vec<i64> = (0..=MAX_READ)
            .map(|_| s.post(&by("a"), "t", &long, T0).unwrap().id)
            .collect();
        s.ack("b", &sent, T0).unwrap();
        let mut seen = vec![];
        for _ in 0..3 {
            let unread = s.read(&by("b"), "t", true, T0).unwrap();
            seen.extend(unread.messages.iter().map(|m| m.id));
        }
        assert_eq!(seen, sent);
    }

    #[test]
    fn only_returned_messages_are_marked_as_your_own() {
        let (mut s, _) = mentioned();
        s.post(&by("b"), "t", "reply", T0).unwrap();
        for _ in 0..FIRST_READ {
            s.post(&by("a"), "t", "later", T0).unwrap();
        }
        let unread = s.read(&by("b"), "t", true, T0).unwrap();
        assert_eq!(unread.messages.len(), FIRST_READ + 1);
        assert!(unread.own.is_empty());
    }

    #[test]
    fn opening_a_session_leaves_waiting_mentions_to_the_first_prompt() {
        let (mut s, id) = mentioned();
        s.event("b", Event::Closed, T0).unwrap();
        join(&mut s, "b", "codex", T0);
        assert!(s.nudges("codex", "mac", T0).unwrap().is_empty());
        s.event("b", Event::Prompt, T0).unwrap();
        assert_eq!(ids(s.claim("b", Mode::Turn, None, None, T0).unwrap()), [id]);
    }

    #[test]
    fn a_session_is_not_woken_until_its_hooks_have_run() {
        let mut s = store();
        join(&mut s, "a", "claude", T0);
        // This is how a tool call joins, when no hook did so before it.
        let tool_call = Registration {
            session: "b".into(),
            client: "codex".into(),
            folder: "My Site".into(),
            machine: "mac".into(),
            name: None,
            fresh: false,
            hooked: false,
        };
        s.register(&tool_call, T0).unwrap();
        assert!(s.is_unhooked("b").unwrap());
        let posted = s.post(&by("a"), "t", "@my-site-codex hi", T0).unwrap();
        assert_eq!(posted.unhooked, ["my-site-codex"]);
        assert!(s.nudges("codex", "mac", T0).unwrap().is_empty());

        s.event("b", Event::Idle, T0).unwrap();
        s.register(&tool_call, T0).unwrap();
        assert!(!s.is_unhooked("b").unwrap());
        assert_eq!(s.nudges("codex", "mac", T0).unwrap(), ["b"]);
    }

    #[test]
    fn everything_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let mut s = Store::open(&path, 6).unwrap();
        join(&mut s, "a", "claude", T0);
        join(&mut s, "b", "codex", T0);
        s.post(&by("a"), "t", "@my-site-codex hi", T0).unwrap();
        drop(s);
        let mut s = Store::open(&path, 6).unwrap();
        assert_eq!(s.topics().unwrap()[0].messages, 1);
        assert_eq!(
            ids(s.claim("b", Mode::Turn, None, None, T0).unwrap()).len(),
            1
        );
    }
}

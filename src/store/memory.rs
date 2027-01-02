//! Hub-wide facts. Content is immutable: an edit retires one row and creates another.
//! The author is a snapshot, since agent names may eventually be reused.
mod search;
#[cfg(test)]
mod tests;

use super::{Store, USER_NAME, Who};
use anyhow::{Result, bail, ensure};
use rusqlite::{OptionalExtension, Row, params};
pub use search::Encoder;
use serde::{Deserialize, Serialize};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memories (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    content TEXT NOT NULL,
    author TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    source INTEGER REFERENCES messages(id),
    expires_at INTEGER,
    retired_at INTEGER,
    retired_by TEXT,
    reason TEXT,
    superseded_by INTEGER,
    embedding BLOB,
    model TEXT
);
CREATE INDEX IF NOT EXISTS memory_duplicates ON memories(content COLLATE NOCASE)
    WHERE retired_at IS NULL;
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(content);
CREATE TRIGGER IF NOT EXISTS memory_added AFTER INSERT ON memories BEGIN
    INSERT INTO memory_fts(rowid, content) VALUES (new.id, new.content);
END;
CREATE TRIGGER IF NOT EXISTS memory_retired AFTER UPDATE OF retired_at ON memories BEGIN
    DELETE FROM memory_fts WHERE rowid = old.id;
END;
CREATE TRIGGER IF NOT EXISTS memory_deleted AFTER DELETE ON memories BEGIN
    DELETE FROM memory_fts WHERE rowid = old.id;
END;
";

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Remember {
        content: String,
        source: Option<i64>,
        ttl_days: Option<u32>,
        #[serde(default)]
        distinct_from: Vec<i64>,
    },
    Recall {
        query: String,
    },
    Supersede {
        id: i64,
        content: String,
        reason: String,
        source: Option<i64>,
        ttl_days: Option<u32>,
    },
    Forget {
        id: i64,
        reason: String,
    },
    // Owner only.
    List {
        #[serde(default)]
        all: bool,
        before: Option<i64>,
    },
    Delete {
        id: i64,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Memory {
    pub id: i64,
    pub content: String,
    pub author: String,
    pub created_at: i64,
    pub source: Option<i64>,
    pub expires_at: Option<i64>,
    pub retired_at: Option<i64>,
    pub retired_by: Option<String>,
    pub reason: Option<String>,
    pub superseded_by: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Saved(i64),
    Exists(i64),
    /// The replacement was already saved under this ID, so only the old memory was retired.
    Merged(i64),
    Related(Vec<Memory>),
    Results(Vec<Memory>),
    Forgotten(i64),
    Deleted(i64),
}

const FIELDS: &str =
    "id,content,author,created_at,source,expires_at,retired_at,retired_by,reason,superseded_by";
const ACTIVE: &str = "retired_at IS NULL AND (expires_at IS NULL OR expires_at > ?1)";

fn row(r: &Row) -> rusqlite::Result<Memory> {
    Ok(Memory {
        id: r.get(0)?,
        content: r.get(1)?,
        author: r.get(2)?,
        created_at: r.get(3)?,
        source: r.get(4)?,
        expires_at: r.get(5)?,
        retired_at: r.get(6)?,
        retired_by: r.get(7)?,
        reason: r.get(8)?,
        superseded_by: r.get(9)?,
    })
}

fn checked(text: &str) -> Result<&str> {
    let text = text.trim();
    ensure!(
        !text.is_empty() && text.chars().count() <= 500 && !text.contains('\0'),
        "memory content, queries and reasons must each have 1–500 characters"
    );
    Ok(text)
}

impl Action {
    pub fn input(&self) -> Result<Option<&str>> {
        match self {
            Self::Recall { query } => Ok(Some(checked(query)?)),
            Self::Remember { content, .. } | Self::Supersede { content, .. } => {
                Ok(Some(checked(content)?))
            }
            _ => Ok(None),
        }
    }
}

impl Store {
    pub fn enable_memory(&self) -> Result<()> {
        self.db.execute_batch(SCHEMA)?;
        Ok(())
    }

    /// Only the hub's authenticated user handler may pass None.
    pub fn memory(
        &mut self,
        who: Option<&Who>,
        action: Action,
        vector: Option<Vec<f32>>,
        now: i64,
    ) -> Result<Outcome> {
        use Action::*;
        let author = match who {
            None => USER_NAME.to_owned(),
            Some(who) => self.agent(who, now)?.name,
        };
        let tx = self.db.transaction()?;
        let active = |id| -> Result<Memory> {
            let item = tx
                .query_row(
                    &format!("SELECT {FIELDS} FROM memories WHERE {ACTIVE} AND id=?2"),
                    params![now, id],
                    row,
                )
                .optional()?
                .ok_or_else(|| anyhow::anyhow!("no active memory #{id}"))?;
            ensure!(
                who.is_none() || item.author != USER_NAME,
                "only the user can change a user memory"
            );
            Ok(item)
        };
        let retire = |id, reason: &str, next: Option<i64>| -> Result<()> {
            tx.execute(
                "UPDATE memories SET retired_at=?1, retired_by=?2, reason=?3,
                superseded_by=?4, embedding=NULL, model=NULL WHERE id=?5",
                params![now, author, checked(reason)?, next, id],
            )?;
            Ok(())
        };
        let result = match &action {
            Recall { query } => Outcome::Results(search::find(
                &tx,
                checked(query)?,
                vector.as_deref(),
                now,
                false,
            )?),
            List { all, before } if who.is_none() => {
                let mut statement = tx.prepare(&format!(
                    "SELECT {FIELDS} FROM memories
                    WHERE ({ACTIVE} OR ?2) AND (?3 IS NULL OR id < ?3) ORDER BY id DESC LIMIT 100"
                ))?;
                Outcome::Results(
                    statement
                        .query_map(params![now, all, before], row)?
                        .collect::<rusqlite::Result<_>>()?,
                )
            }
            Delete { id } if who.is_none() => {
                ensure!(
                    tx.execute("DELETE FROM memories WHERE id=?1", [id])? == 1,
                    "no memory #{id}"
                );
                Outcome::Deleted(*id)
            }
            Delete { .. } | List { .. } => {
                bail!("only the user can inspect history or delete memories")
            }
            Forget { id, reason } => {
                active(*id)?;
                retire(*id, reason, None)?;
                Outcome::Forgotten(*id)
            }
            Remember {
                content,
                source,
                ttl_days,
                ..
            }
            | Supersede {
                content,
                source,
                ttl_days,
                ..
            } => {
                let content = checked(content)?;
                if let Some(source) = source {
                    ensure!(
                        tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM messages WHERE id=?1)",
                            [source],
                            |r| r.get::<_, bool>(0)
                        )?,
                        "unknown source message"
                    );
                }
                let previous = match &action {
                    Supersede { id, .. } => Some(active(*id)?),
                    _ => None,
                };
                let expires = match ttl_days {
                    Some(0) => bail!("ttl_days must be positive"),
                    Some(days) => Some(now + i64::from(*days) * 86_400_000),
                    None => previous.as_ref().and_then(|m| m.expires_at),
                };
                let duplicate: Option<i64> = tx
                    .query_row(
                        &format!(
                            "SELECT id FROM memories WHERE {ACTIVE} AND content=?2 COLLATE NOCASE
                            AND id IS NOT ?3"
                        ),
                        params![now, content, previous.as_ref().map(|m| m.id)],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(id) = duplicate {
                    let Supersede {
                        id: old, reason, ..
                    } = &action
                    else {
                        return Ok(Outcome::Exists(id));
                    };
                    retire(*old, reason, Some(id))?;
                    tx.commit()?;
                    return Ok(Outcome::Merged(id));
                }
                if let Remember { distinct_from, .. } = &action {
                    let related = search::find(&tx, content, vector.as_deref(), now, true)?;
                    if related.iter().any(|m| !distinct_from.contains(&m.id)) {
                        return Ok(Outcome::Related(related));
                    }
                }
                let blob = vector.as_deref().map(search::encode);
                let model = blob.as_ref().map(|_| search::MODEL);
                tx.execute(
                    "INSERT INTO memories(content,author,created_at,source,expires_at,embedding,model)
                     VALUES (?1,?2,?3,?4,?5,?6,?7)",
                    params![content, author, now, source, expires, blob, model],
                )?;
                let id = tx.last_insert_rowid();
                if let Supersede {
                    id: old, reason, ..
                } = &action
                {
                    retire(*old, reason, Some(id))?;
                }
                Outcome::Saved(id)
            }
        };
        tx.commit()?;
        Ok(result)
    }

    pub fn unindexed(&self, after: i64, now: i64) -> Result<Option<(i64, String)>> {
        Ok(self
            .db
            .query_row(
                &format!(
                    "SELECT id,content FROM memories WHERE {ACTIVE} AND id>?2
            AND model IS NOT ?3 ORDER BY id LIMIT 1"
                ),
                params![now, after, search::MODEL],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn index_memory(&self, id: i64, vector: &[f32], now: i64) -> Result<()> {
        self.db.execute(
            &format!("UPDATE memories SET embedding=?3,model=?4 WHERE {ACTIVE} AND id=?2"),
            params![now, id, search::encode(vector), search::MODEL],
        )?;
        Ok(())
    }
}

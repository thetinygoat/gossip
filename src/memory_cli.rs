//! Local owner commands. The user key is never shared with an agent's MCP client.
use anyhow::Result;
use gossip::{client::Client, config::Config, memory::Action};
use std::time::Duration;

#[derive(clap::Subcommand)]
pub enum Command {
    /// Show up to 100 memories, newest first
    List {
        /// Include expired, forgotten and replaced memories
        #[arg(long)]
        all: bool,
        /// Only IDs below this one
        #[arg(long)]
        before: Option<i64>,
    },
    /// Search active memories
    Recall { query: String },
    /// Add a user-owned memory
    Remember {
        content: String,
        #[arg(long)]
        ttl_days: Option<u32>,
        /// IDs of related memories that should coexist with this one
        #[arg(long, value_delimiter = ',')]
        distinct_from: Vec<i64>,
    },
    /// Replace a memory and keep its history
    Supersede {
        id: i64,
        content: String,
        reason: String,
    },
    /// Remove a memory from recall and keep its history
    Forget { id: i64, reason: String },
    /// Permanently delete one memory and its search data
    Delete {
        id: i64,
        #[arg(long, required = true)]
        yes: bool,
    },
}

pub async fn run(command: Command) -> Result<()> {
    let client = Client::new(&Config::load()?, Duration::from_secs(15))?;
    let action = match command {
        Command::List { all, before } => Action::List { all, before },
        Command::Recall { query } => Action::Recall { query },
        Command::Remember {
            content,
            ttl_days,
            distinct_from,
        } => Action::Remember {
            content,
            source: None,
            ttl_days,
            distinct_from,
        },
        Command::Supersede {
            id,
            content,
            reason,
        } => Action::Supersede {
            id,
            content,
            reason,
            source: None,
            ttl_days: None,
        },
        Command::Forget { id, reason } => Action::Forget { id, reason },
        Command::Delete { id, .. } => Action::Delete { id },
    };
    let result = client.user_memory(&action).await?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

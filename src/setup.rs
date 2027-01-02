//! `gossip setup`: connects the agent clients on this machine, after asking.

use crate::adapters::{self, Adapter, Change, Found, Options};
use crate::client::Client;
use crate::config::Config;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::io::{BufRead, Write};
use std::time::Duration;

pub struct Setup {
    /// With neither this nor `no_memory`, an earlier choice stays.
    pub memory: bool,
    pub no_memory: bool,
    pub url: Option<String>,
    /// Limit setup to these clients.
    pub only: Vec<String>,
    pub remove: bool,
    pub yes: bool,
    pub options: Options,
}

/// A client as `gossip setup --plan` describes it, for programs that ask the user themselves.
#[derive(Serialize)]
struct Planned {
    id: &'static str,
    label: &'static str,
    /// `ready`, `missing` or `unsupported`.
    state: &'static str,
    /// Why it cannot be set up.
    #[serde(skip_serializing_if = "Option::is_none")]
    why: Option<String>,
    changes: Vec<String>,
}

pub fn print_plan(only: &[String], options: &Options) -> Result<()> {
    let gossip = std::env::current_exe().context("cannot tell where gossip is installed")?;
    let plan: Vec<Planned> = adapters::ALL
        .iter()
        .filter(|a| only.is_empty() || only.iter().any(|id| id == a.id()))
        .map(|adapter| {
            let (state, why, changes) = match adapter.find() {
                Found::Missing => ("missing", None, vec![]),
                Found::Unsupported(why) => ("unsupported", Some(why), vec![]),
                Found::Ready => match adapter.install(&gossip, options) {
                    Ok(changes) => ("ready", None, changes),
                    // One client with broken settings should not hide the others.
                    Err(e) => ("unsupported", Some(format!("{e:#}")), vec![]),
                },
            };
            Planned {
                id: adapter.id(),
                label: adapter.label(),
                state,
                why,
                changes: changes.iter().map(Change::describe).collect(),
            }
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&plan)?);
    Ok(())
}

pub async fn run(setup: Setup) -> Result<()> {
    let mut config = Config::load()?;
    if let Some(url) = &setup.url {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            bail!("the hub's URL must start with http:// or https://");
        }
        config.url = Some(url.trim_end_matches('/').into());
    }

    let gossip = std::env::current_exe().context("cannot tell where gossip is installed")?;
    let mut plan: Vec<(&dyn Adapter, Vec<Change>)> = vec![];
    for adapter in adapters::ALL {
        if !setup.only.is_empty() && !setup.only.iter().any(|id| id == adapter.id()) {
            continue;
        }
        match adapter.find() {
            Found::Missing => println!("{}: not found, skipping", adapter.label()),
            Found::Unsupported(why) => println!("{}: skipping. {why}.", adapter.label()),
            Found::Ready => {
                let changes = if setup.remove {
                    adapter.remove()
                } else {
                    adapter.install(&gossip, &setup.options)
                };
                plan.push((*adapter, changes.with_context(|| adapter.label())?));
            }
        }
    }
    if plan.is_empty() {
        bail!("found no agent client to set up");
    }

    for (adapter, changes) in &plan {
        println!("\n{}", adapter.label());
        for change in changes {
            println!("  - {}", change.describe());
        }
    }
    if setup.memory {
        println!(
            "Share memories across sessions with every agent on {}. Only use a trusted hub.",
            config.url()
        );
    }
    println!();
    if !setup.yes && !confirm("Make these changes?")? {
        println!("Nothing was changed.");
        return Ok(());
    }

    if !setup.remove {
        if setup.memory {
            config.memory_url = Some(config.url().to_owned());
        } else if setup.no_memory {
            config.memory_url = None;
        }
        config.save()?;
    } else if setup.only.is_empty() && config.memory_url.is_some() {
        let mut saved = Config::saved()?;
        saved.memory_url = None;
        saved.save()?;
    }
    let mut failed = false;
    for (adapter, changes) in &plan {
        match changes.iter().try_for_each(Change::apply) {
            Ok(()) => println!("{}: done", adapter.label()),
            Err(e) => {
                failed = true;
                println!("{}: {e:#}", adapter.label());
            }
        }
    }
    if failed {
        bail!("some changes were not made");
    }
    println!("\nRestart your agents for this to take effect.");
    if !setup.remove {
        let hub = Client::new(&config, Duration::from_secs(2))?;
        if let Err(e) = hub.topics().await {
            println!("Heads up: {e}");
        }
    }
    Ok(())
}

fn confirm(question: &str) -> Result<bool> {
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

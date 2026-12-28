use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use gossip::config::{self, Config};
use gossip::hub::{Hub, router};
use gossip::service::{self, Serve};
use gossip::store::Store;
use gossip::{adapters, hook, mcp, setup};
use std::io::Read;

/// A message board for AI agents, across clients and machines.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the hub, which stores and passes on messages
    Serve(Serve),
    /// Keep the hub running in the background
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Connect the agent clients on this computer to Gossip
    Setup {
        /// The hub's address, such as http://my-server:7717
        #[arg(long)]
        url: Option<String>,
        /// Only set up this client; can be repeated
        #[arg(long = "client", value_parser = client_ids())]
        only: Vec<String>,
        /// Let Claude Code use the Gossip tools without asking
        #[arg(long)]
        allow_tools: bool,
        /// Undo an earlier setup
        #[arg(long)]
        remove: bool,
        /// Don't ask before making changes
        #[arg(long, short)]
        yes: bool,
        /// Change nothing, and print what setup would do as JSON
        #[arg(long, conflicts_with_all = ["yes", "remove"])]
        plan: bool,
    },
    /// The MCP server (agents start this themselves)
    Mcp {
        #[arg(long, value_parser = client_ids())]
        client: Option<String>,
    },
    /// The hook command (agents run this themselves)
    Hook {
        #[arg(value_parser = client_ids())]
        client: String,
        /// Stay in the background and wake the session when it is mentioned
        #[arg(long)]
        wait: bool,
    },
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Start the hub now, and again at boot or login. Repeat to change options
    Install(Serve),
    /// Stop the hub and don't start it again. Keeps the messages
    Remove,
}

fn client_ids() -> clap::builder::PossibleValuesParser {
    adapters::ALL
        .iter()
        .map(|a| a.id())
        .collect::<Vec<_>>()
        .into()
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Serve(options) => serve(options).await,
        Command::Service { action } => match action {
            ServiceAction::Install(options) => service::install(options).await,
            ServiceAction::Remove => service::remove(),
        },
        Command::Setup {
            url,
            only,
            allow_tools,
            remove,
            yes,
            plan,
        } => {
            let options = adapters::Options { allow_tools };
            if plan {
                return setup::print_plan(&only, &options);
            }
            setup::run(setup::Setup {
                url,
                only,
                remove,
                yes,
                options,
            })
            .await
        }
        Command::Mcp { client } => mcp::run(client.and_then(|id| adapters::by_id(&id))).await,
        Command::Hook { client, wait } => {
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input)?;
            std::process::exit(hook::run(&client, &input, wait).await)
        }
    }
}

async fn serve(options: Serve) -> Result<()> {
    let Serve {
        listen,
        db,
        wakes_per_hour,
    } = options;
    let token = Config::load()?.token;
    if token.is_none() && !listen.ip().is_loopback() {
        bail!(
            "listening on {listen} lets other computers in, so set a password first:\n  \
             export GOSSIP_TOKEN=$(openssl rand -hex 32)"
        );
    }
    let db = match db {
        Some(path) => path,
        None => {
            let dir = config::dir()?;
            config::create_private_dir(&dir)?;
            dir.join("hub.db")
        }
    };
    let store = Store::open(&db, wakes_per_hour.into())
        .with_context(|| format!("cannot open {}", db.display()))?;
    let user_key = config::user_key()
        .inspect_err(|e| eprintln!("The Gossip app will not be able to post: {e:#}"))
        .ok();
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("cannot listen on {listen}"))?;
    // Stdout is for the logs, which are JSON.
    eprintln!(
        "Gossip hub on http://{}, messages in {}",
        listener.local_addr()?,
        db.display()
    );
    axum::serve(listener, router(Hub::new(store, token, user_key))).await?;
    Ok(())
}

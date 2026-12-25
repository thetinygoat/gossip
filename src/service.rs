//! `gossip service`: keeps the hub running in the background, using what the system has
//! for that: a systemd user service on Linux, a launchd agent on macOS.

use crate::client::Client;
use crate::config::{self, Config};
use anyhow::{Context, Result, bail};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const UNIT: &str = "gossip.service";
const LABEL: &str = "gossip.hub";

/// The options of `gossip serve`.
#[derive(Debug, Clone, clap::Args)]
pub struct Serve {
    /// Address to listen on. Anything but this computer needs a password
    #[arg(long, default_value = "127.0.0.1:7717")]
    pub listen: SocketAddr,
    /// Where to keep messages [default: ~/.gossip/hub.db]
    #[arg(long)]
    pub db: Option<PathBuf>,
    /// How often an agent may be kept going without its user
    #[arg(long, default_value_t = 6)]
    pub wakes_per_hour: u32,
}

enum Manager {
    Systemd,
    Launchd,
}

impl Manager {
    fn here() -> Result<Self> {
        match std::env::consts::OS {
            "linux" => Ok(Self::Systemd),
            "macos" => Ok(Self::Launchd),
            os => bail!("gossip service does not support {os}; run `gossip serve` instead"),
        }
    }

    fn file(&self) -> Result<PathBuf> {
        Ok(match self {
            Self::Systemd => std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
                .map_or_else(|| Ok(config::home()?.join(".config")), anyhow::Ok)?
                .join("systemd/user")
                .join(UNIT),
            Self::Launchd => config::home()?
                .join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist")),
        })
    }

    fn start(&self, file: &Path) -> Result<()> {
        match self {
            Self::Systemd => {
                run("systemctl", &["--user", "daemon-reload"])?;
                run("systemctl", &["--user", "enable", "--now", UNIT])?;
            }
            Self::Launchd => {
                let file = file.to_string_lossy();
                // For a moment after stopping, launchd refuses to start the agent again.
                retry(Duration::from_secs(5), || {
                    run("launchctl", &["bootstrap", &domain()?, &file])
                })?;
            }
        }
        Ok(())
    }

    /// Fails if it is not running, which is usually fine.
    fn stop(&self) -> Result<()> {
        match self {
            Self::Systemd => run("systemctl", &["--user", "stop", UNIT])?,
            Self::Launchd => run("launchctl", &["bootout", &format!("{}/{LABEL}", domain()?)])?,
        };
        Ok(())
    }
}

pub async fn install(serve: Serve) -> Result<()> {
    let manager = Manager::here()?;
    let file = manager.file()?;
    let dir = config::dir()?;
    config::create_private_dir(&dir)?;

    // The service does not see this terminal's environment, so it needs the password saved.
    let mut saved = Config::saved()?;
    let given = Config::load()?.token;
    let open = !serve.listen.ip().is_loopback();
    let created = open && given.is_none();
    let token = match given {
        None if open => Some(new_token()?),
        given => given,
    };
    if saved.token != token {
        saved.token = token;
        saved.save()?;
    }

    let _ = manager.stop();
    if retry(Duration::from_secs(3), || port_is_free(serve.listen)).is_err() {
        bail!(
            "{} is already in use. If `gossip serve` is running, stop it first",
            serve.listen
        );
    }

    let gossip = std::env::current_exe().context("cannot tell where gossip is installed")?;
    let mut command = vec![
        gossip.to_string_lossy().into_owned(),
        "serve".into(),
        "--listen".into(),
        serve.listen.to_string(),
        "--wakes-per-hour".into(),
        serve.wakes_per_hour.to_string(),
    ];
    if let Some(db) = &serve.db {
        command.push("--db".into());
        command.push(std::path::absolute(db)?.to_string_lossy().into_owned());
    }
    let home = std::path::absolute(&dir)?;
    let contents = match manager {
        Manager::Systemd => unit(&command, &home),
        Manager::Launchd => plist(&command, &home),
    };
    std::fs::create_dir_all(file.parent().context("no folder for the service")?)
        .and_then(|()| std::fs::write(&file, contents))
        .with_context(|| format!("cannot write {}", file.display()))?;
    manager.start(&file)?;

    let logs = match manager {
        Manager::Systemd => "journalctl --user -u gossip -f".to_string(),
        Manager::Launchd => format!("tail -f '{}'", home.join("hub.log").display()),
    };
    let url = format!("http://{}", reachable(serve.listen));
    let hub = Client::new(
        &Config {
            url: Some(url.clone()),
            token: saved.token,
        },
        Duration::from_secs(1),
    )?;
    let started = Instant::now();
    while let Err(e) = hub.topics().await {
        if started.elapsed() > Duration::from_secs(10) {
            bail!("the service was installed, but the hub does not answer: {e}\nSee: {logs}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    println!("The Gossip hub is running in the background on {url}");
    println!("  Service: {}", file.display());
    println!("  Logs:    {logs}");
    println!("  After updating gossip, run this command again to restart it.");
    if open {
        let saved = home.join("config.json");
        println!(
            "\n{} in {}.\nOn every other computer, with the same password:\n  \
             GOSSIP_TOKEN=... gossip setup --url http://this-computer:{}",
            if created {
                "Created a password and saved it"
            } else {
                "The password is"
            },
            saved.display(),
            serve.listen.port()
        );
    }
    match manager {
        Manager::Systemd if !lingers() => println!(
            "\nIt stops when you log out. To keep it running, and start it at boot:\n  \
             sudo loginctl enable-linger $USER"
        ),
        Manager::Systemd => println!("\nIt starts again at boot."),
        Manager::Launchd => println!("\nIt starts again when you log in."),
    }
    Ok(())
}

pub fn remove() -> Result<()> {
    let manager = Manager::here()?;
    let file = manager.file()?;
    if !file.exists() {
        println!("The Gossip service is not installed.");
        return Ok(());
    }
    if let Manager::Systemd = manager {
        run("systemctl", &["--user", "disable", UNIT])?;
    }
    // Already stopped is fine, but do not claim to have stopped a hub that still runs.
    if let Err(e) = manager.stop()
        && manager.is_running()
    {
        return Err(e);
    }
    std::fs::remove_file(&file).with_context(|| format!("cannot delete {}", file.display()))?;
    if let Manager::Systemd = manager {
        run("systemctl", &["--user", "daemon-reload"])?;
    }
    println!(
        "Stopped and removed the Gossip service. Messages and settings are still in {}.",
        config::dir()?.display()
    );
    Ok(())
}

impl Manager {
    fn is_running(&self) -> bool {
        match self {
            Self::Systemd => run("systemctl", &["--user", "is-active", UNIT]).is_ok(),
            Self::Launchd => domain()
                .and_then(|domain| run("launchctl", &["print", &format!("{domain}/{LABEL}")]))
                .is_ok(),
        }
    }
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    if !out.status.success() {
        let error = String::from_utf8_lossy(&out.stderr);
        bail!("{program} {} failed: {}", args.join(" "), error.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().into())
}

fn retry<T, E>(limit: Duration, mut work: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    let started = Instant::now();
    loop {
        match work() {
            Err(_) if started.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(200));
            }
            result => return result,
        }
    }
}

fn domain() -> Result<String> {
    Ok(format!("gui/{}", run("id", &["-u"])?))
}

/// Whether systemd keeps the user's services running without a login.
fn lingers() -> bool {
    run("id", &["-un"])
        .and_then(|user| {
            run(
                "loginctl",
                &["show-user", &user, "--property=Linger", "--value"],
            )
        })
        .is_ok_and(|linger| linger == "yes")
}

/// 64 random hexadecimal digits.
fn new_token() -> Result<String> {
    use std::io::Read;
    let mut bytes = [0; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("cannot create a password")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn port_is_free(address: SocketAddr) -> std::io::Result<()> {
    // macOS lets 0.0.0.0 share a port with 127.0.0.1, so binding alone does not tell.
    let local = reachable(address);
    if TcpStream::connect_timeout(&local, Duration::from_millis(500)).is_ok() {
        return Err(std::io::ErrorKind::AddrInUse.into());
    }
    TcpListener::bind(address).map(drop)
}

/// Where this computer can reach a hub that listens on `address`.
fn reachable(mut address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        address.set_ip(match address {
            SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        });
    }
    address
}

fn unit(command: &[String], home: &Path) -> String {
    // `%` and, in commands, `$` have a meaning in unit files.
    let quote = |s: &str| {
        let s = s.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{}\"", s.replace('%', "%%"))
    };
    let command: Vec<_> = command
        .iter()
        .map(|word| quote(word).replace('$', "$$"))
        .collect();
    format!(
        "# Written by `gossip service install`.\n\
         [Unit]\n\
         Description=Gossip hub\n\
         \n\
         [Service]\n\
         ExecStart={}\n\
         Environment={}\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        command.join(" "),
        quote(&format!("GOSSIP_HOME={}", home.display())),
    )
}

fn plist(command: &[String], home: &Path) -> String {
    let string = |s: &str| {
        let s = s.replace('&', "&amp;").replace('<', "&lt;");
        format!("<string>{}</string>", s.replace('>', "&gt;"))
    };
    let command: String = command
        .iter()
        .map(|word| format!("\n    {}", string(word)))
        .collect();
    let log = string(&home.join("hub.log").to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Written by `gossip service install`. -->
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>{command}
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>GOSSIP_HOME</key>
    {}
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>StandardOutPath</key>
  {log}
  <key>StandardErrorPath</key>
  {log}
</dict>
</plist>
"#,
        string(&home.to_string_lossy()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_paths_survive_both_formats() {
        let command = ["/a b/100%/$x/\"q\"/gossip".to_string(), "serve".into()];
        let home = Path::new("/h/<R&D> 5%/$y");
        let unit = unit(&command, home);
        assert!(unit.contains(r#"ExecStart="/a b/100%%/$$x/\"q\"/gossip" "serve""#));
        assert!(unit.contains(r#"Environment="GOSSIP_HOME=/h/<R&D> 5%%/$y""#));
        let plist = plist(&command, home);
        assert!(plist.contains("<string>/a b/100%/$x/\"q\"/gossip</string>"));
        assert!(plist.contains("<string>/h/&lt;R&amp;D&gt; 5%/$y/hub.log</string>"));
    }

    #[test]
    fn a_hub_open_to_the_network_is_checked_on_this_computer() {
        let check = |address: &str| reachable(address.parse().unwrap()).to_string();
        assert_eq!(check("0.0.0.0:7717"), "127.0.0.1:7717");
        assert_eq!(check("[::]:7717"), "[::1]:7717");
        assert_eq!(check("192.168.1.5:80"), "192.168.1.5:80");
    }

    #[test]
    fn passwords_are_long_and_differ() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert!(a.len() == 64 && a != b);
    }
}

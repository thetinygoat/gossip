//! `gossip service`: keeps the hub running in the background, using what the system has
//! for that: a systemd user service on Linux, a launchd agent on macOS.

use crate::client::Client;
use crate::config::{self, Config};
use anyhow::{Context, Result, anyhow, bail};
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
    /// Share persistent memories with all agents that have hub access
    #[arg(long)]
    pub memory: bool,
    /// Download and run BGE locally for semantic memory search
    #[arg(long, requires = "memory")]
    pub semantic: bool,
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
                })
                .context("launchd refused. You need to be logged in at the Mac's own screen")?;
            }
        }
        Ok(())
    }

    /// Fails if it is not running, which is usually fine.
    fn stop(&self) -> Result<()> {
        match self {
            Self::Systemd => {
                let stopped = run("systemctl", &["--user", "stop", UNIT]);
                // A failed one made by systemd-run would stay in the way.
                let _ = run("systemctl", &["--user", "reset-failed", UNIT]);
                stopped?
            }
            Self::Launchd => run("launchctl", &["bootout", &format!("{}/{LABEL}", domain()?)])?,
        };
        Ok(())
    }
}

pub async fn install(serve: Serve) -> Result<()> {
    let manager = Manager::here()?;
    let file = manager.file()?;
    let dir = std::path::absolute(config::dir()?)?;
    config::create_private_dir(&dir)?;
    let settings = dir.join("config.json");

    // The service does not see this terminal's environment, so it needs the password saved.
    let mut saved = Config::saved()?;
    let given = Config::load()?.token;
    if saved.token.is_some() && saved.token != given {
        bail!(
            "GOSSIP_TOKEN is not the password saved in {}. Unset it to keep the saved one, \
             or change the one in the file",
            settings.display()
        );
    }
    let open = !serve.listen.ip().is_loopback();
    let created = open && given.is_none();
    let token = if created { Some(new_token()?) } else { given };
    let save = saved.token != token;
    saved.token = token;

    let mut options = vec![
        "--listen".to_string(),
        serve.listen.to_string(),
        "--wakes-per-hour".into(),
        serve.wakes_per_hour.to_string(),
    ];
    if serve.memory {
        options.push("--memory".into());
    }
    if serve.semantic {
        options.push("--semantic".into());
    }
    if let Some(db) = &serve.db {
        options.push("--db".into());
        options.push(std::path::absolute(db)?.to_string_lossy().into_owned());
    }
    let gossip = std::env::current_exe().context("cannot tell where gossip is installed")?;
    let mut command = vec![gossip.to_string_lossy().into_owned(), "serve".into()];
    command.extend(options.iter().cloned());
    let contents = match manager {
        Manager::Systemd => unit(&command, &dir),
        Manager::Launchd => plist(&command, &dir),
    };
    let logs = match manager {
        Manager::Systemd => "journalctl --user -u gossip -f".to_string(),
        Manager::Launchd => format!("tail -f '{}'", dir.join("hub.log").display()),
    };
    let url = format!("http://{}", reachable(serve.listen));

    let previous = std::fs::read(&file).ok();
    let _ = manager.stop();
    let started = async {
        retry(Duration::from_secs(3), || port_is_free(serve.listen)).map_err(|e| {
            match e.kind() {
                std::io::ErrorKind::AddrInUse => anyhow!(
                    "{} is already in use. If `gossip serve` is running, stop it first",
                    serve.listen
                ),
                _ => anyhow!("cannot listen on {}: {e}", serve.listen),
            }
        })?;
        if save {
            saved.save()?;
        }
        write(&file, contents.as_bytes())?;
        manager.start(&file)?;
        wait_for_hub(&url, saved.token.clone())
            .await
            .with_context(|| format!("the hub did not start. Its logs: {logs}"))
    };
    if let Err(e) = started.await {
        // Leave things as they were.
        let _ = manager.stop();
        let Some(previous) = previous else {
            let _ = manager.delete(&file);
            return Err(e);
        };
        return Err(
            match write(&file, &previous).and_then(|()| manager.start(&file)) {
                Ok(()) => e.context("nothing was changed, and the hub is starting again as it was"),
                Err(again) => e.context(format!("the hub is now stopped ({again:#})")),
            },
        );
    }

    println!("The Gossip hub is running in the background on {url}");
    println!("  Service: {}", file.display());
    println!("  Logs:    {logs}");
    println!("\nAfter updating gossip, restart the hub with:");
    println!("  gossip service install {}", shell_words(&options));
    if open {
        println!(
            "\n{} in {}.\nOn every other computer, use the same password:\n  \
             GOSSIP_TOKEN=... gossip setup --url http://this-computer:{}",
            if created {
                "Created a password and saved it"
            } else {
                "The password is"
            },
            settings.display(),
            serve.listen.port()
        );
    }
    if save {
        println!("Agents already open on this computer need a restart to use the password.");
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

async fn wait_for_hub(url: &str, token: Option<String>) -> Result<()> {
    let config = Config {
        url: Some(url.into()),
        token,
        ..Config::default()
    };
    let hub = Client::new(&config, Duration::from_secs(1))?;
    let started = Instant::now();
    while let Err(e) = hub.topics().await {
        if started.elapsed() > Duration::from_secs(10) {
            return Err(e);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

fn write(file: &Path, contents: &[u8]) -> Result<()> {
    std::fs::create_dir_all(file.parent().context("no folder for the service")?)
        .and_then(|()| std::fs::write(file, contents))
        .with_context(|| format!("cannot write {}", file.display()))
}

/// Words as they can be typed in a shell.
fn shell_words(words: &[String]) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:".contains(c);
    let words = words.iter().map(|word| {
        // Such as [::]:7717, which some shells take for a pattern.
        if word.chars().all(plain) {
            word.clone()
        } else {
            format!("'{}'", word.replace('\'', r"'\''"))
        }
    });
    words.collect::<Vec<_>>().join(" ")
}

pub fn remove() -> Result<()> {
    let manager = Manager::here()?;
    let file = manager.file()?;
    if !file.exists() {
        println!("The Gossip service is not installed.");
        return Ok(());
    }
    // Already stopped is fine, but do not claim to have stopped a hub that still runs.
    if let Err(e) = manager.stop()
        && manager.is_running()
    {
        return Err(e);
    }
    manager.delete(&file)?;
    println!(
        "Stopped and removed the Gossip service. Messages and settings are still in {}.",
        config::dir()?.display()
    );
    Ok(())
}

impl Manager {
    /// Removes a stopped service.
    fn delete(&self, file: &Path) -> Result<()> {
        if let Self::Systemd = self {
            run("systemctl", &["--user", "disable", UNIT])?;
        }
        std::fs::remove_file(file).with_context(|| format!("cannot delete {}", file.display()))?;
        if let Self::Systemd = self {
            run("systemctl", &["--user", "daemon-reload"])?;
        }
        Ok(())
    }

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
pub(crate) fn new_token() -> Result<String> {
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
    // `%` has a meaning in unit files, and so has `$` in the arguments of a command.
    let quote = |s: &str| {
        let s = s.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{}\"", s.replace('%', "%%"))
    };
    let command: Vec<_> = command
        .iter()
        .enumerate()
        .map(|(n, word)| match n {
            0 => quote(word),
            _ => quote(word).replace('$', "$$"),
        })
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
  <key>ThrottleInterval</key>
  <integer>2</integer>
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
        let command = ["/a b/5%/$x/gossip", "--db", "/100%/$x/\"q\".db"].map(String::from);
        let home = Path::new("/h/<R&D> 5%/$y");
        let unit = unit(&command, home);
        assert!(unit.contains(r#"ExecStart="/a b/5%%/$x/gossip" "--db" "/100%%/$$x/\"q\".db""#));
        assert!(unit.contains(r#"Environment="GOSSIP_HOME=/h/<R&D> 5%%/$y""#));
        let plist = plist(&command, home);
        assert!(plist.contains("<string>/a b/5%/$x/gossip</string>"));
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
    fn options_can_be_typed_again() {
        let words = ["--listen", "[::]:7717", "--db", "/it's here/x.db"].map(String::from);
        let typed = shell_words(&words);
        assert_eq!(typed, r"--listen '[::]:7717' --db '/it'\''s here/x.db'");
    }

    #[test]
    fn passwords_are_long_and_differ() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert!(a.len() == 64 && a != b);
    }
}

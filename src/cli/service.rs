//! `up --detach` and `up --keep-alive`: serving without a terminal. `--detach` starts a server that lasts
//! until it is stopped or the machine restarts. `--keep-alive` hands the server to the OS service manager, launchd on
//! macOS and systemd on Linux, which starts it at login or boot and restarts it whenever it exits. `proxi down`
//! undoes either. A server without a terminal has nowhere to print, so the request log, which `proxi logs` shows, is
//! its only log, and it records there why it stopped.

use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use proxi::observability::{Database, LogFilter};
use serde_json::Value;

/// The launchd label and systemd unit name. One per user: installing again replaces it, even from another home.
const NAME: &str = "proxi";

/// How long to wait for a new server to listen. It reads model lists and usage before it binds.
const STARTUP: Duration = Duration::from_secs(60);

/// What the detached server runs with: the home it serves, as an absolute path, and the address to wait on.
pub struct Launch {
    pub home: PathBuf,
    pub address: SocketAddr,
    /// `--listen`, passed on so the server uses it rather than the settings.
    pub listen: Option<SocketAddr>,
}

impl Launch {
    /// The command line of the server: this executable's `up`, without `--detach` or `--keep-alive`.
    fn program(&self) -> Result<Vec<String>> {
        let exe = std::env::current_exe().context("finding the proxi executable")?;
        let mut program = vec![exe.display().to_string(), "up".into()];
        if let Some(listen) = self.listen {
            program.extend(["--listen".into(), listen.to_string()]);
        }
        Ok(program)
    }
}

/// `up --detach`: starts the server in a process group of its own, so closing the terminal or pressing Ctrl+C
/// there leaves it running, and returns once it listens.
pub fn detach(launch: &Launch) -> Result<()> {
    free(launch.address, Duration::ZERO)?;
    let program = launch.program()?;
    let mut command = Command::new(&program[0]);
    command
        .args(&program[1..])
        .env("PROXI_HOME", &launch.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let start = now();
    let mut child = command.spawn().context("starting the server")?;
    let ready = wait(launch, start, || child.try_wait().ok().flatten().is_some())?;
    report(launch, ready, "in the background");
    Ok(())
}

/// `up --keep-alive`: installs the server as a launchd agent or systemd user service, replacing one installed
/// before, and starts it.
pub fn keep_alive(launch: &Launch) -> Result<()> {
    if cfg!(target_os = "macos") {
        launchd(launch)
    } else if cfg!(target_os = "linux") {
        systemd(launch)
    } else {
        bail!("--keep-alive supports launchd on macOS and systemd on Linux")
    }
}

fn launchd(launch: &Launch) -> Result<()> {
    let domain = launchd_domain()?;
    let plist = launch_agent()?;
    // A loaded agent is unloaded first, which stops its server and frees the port for the new one.
    unload(&domain);
    free(launch.address, Duration::from_secs(10))?;
    std::fs::create_dir_all(plist.parent().expect("a file in a folder"))?;
    std::fs::write(&plist, property_list(&launch.program()?, &launch.home))?;
    let start = now();
    run(Command::new("launchctl").args(["bootstrap", &domain]).arg(&plist))?;
    let ready = wait(launch, start, || false).inspect_err(|_| {
        unload(&domain);
    })?;
    report(launch, ready, "and starts again at every login");
    Ok(())
}

fn systemd(launch: &Launch) -> Result<()> {
    let unit = user_unit()?;
    let systemctl = |args: &[&str]| run(Command::new("systemctl").arg("--user").args(args));
    // Stopping waits for the running server to exit, so the port is free for the new one.
    let _ = Command::new("systemctl").args(["--user", "stop", NAME]).output();
    free(launch.address, Duration::from_secs(10))?;
    std::fs::create_dir_all(unit.parent().expect("a file in a folder"))?;
    std::fs::write(&unit, unit_file(&launch.program()?, &launch.home))?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", NAME])?;
    let start = now();
    systemctl(&["restart", NAME])?;
    let ready = wait(launch, start, || false).inspect_err(|_| {
        let _ = Command::new("systemctl").args(["--user", "disable", "--now", NAME]).output();
    })?;
    // User services start with the first login unless the user lingers, which starts them at boot.
    let user = std::env::var("USER").ok().filter(|user| !user.is_empty());
    let lingers = user.as_deref().is_some_and(|user| Path::new("/var/lib/systemd/linger").join(user).exists())
        || Command::new("loginctl").arg("enable-linger").output().is_ok_and(|output| output.status.success());
    report(launch, ready, if lingers { "and starts again at every boot" } else { "and starts again at every login" });
    if !lingers {
        let user = user.as_deref().unwrap_or("$USER");
        println!("To start it at boot instead, run `sudo loginctl enable-linger {user}`.");
    }
    Ok(())
}

/// `proxi down`: removes the service serving `home`, which stops its server, then stops a server started from
/// `home` with `--detach` or in a terminal. A service for another home is left alone.
pub fn down(home: &Path) -> Result<()> {
    let mut removed = None;
    if cfg!(target_os = "macos") {
        let plist = launch_agent()?;
        let text = std::fs::read_to_string(&plist).unwrap_or_default();
        if text.contains(&format!("<string>{}</string>", escape_xml(&home.display().to_string()))) {
            unload(&launchd_domain()?);
            std::fs::remove_file(&plist)?;
            removed = Some("launchd agent");
        } else if !text.is_empty() {
            println!("{} serves another proxi folder, so it was left alone.", plist.display());
        }
    } else if cfg!(target_os = "linux") {
        let unit = user_unit()?;
        let text = std::fs::read_to_string(&unit).unwrap_or_default();
        if text.contains(&format!("Environment={}", quote_systemd(&format!("PROXI_HOME={}", home.display())))) {
            let _ = Command::new("systemctl").args(["--user", "disable", "--now", NAME]).output();
            std::fs::remove_file(&unit)?;
            let _ = Command::new("systemctl").args(["--user", "daemon-reload"]).output();
            removed = Some("systemd service");
        } else if !text.is_empty() {
            println!("{} serves another proxi folder, so it was left alone.", unit.display());
        }
    }
    let pid = server(home);
    if let Some(pid) = pid {
        terminate(pid)?;
    }
    match (removed, pid) {
        (Some(service), _) => println!("Stopped proxi and removed its {service}."),
        (None, Some(pid)) => println!("Stopped proxi (PID {pid})."),
        (None, None) => println!("proxi is not running from {}.", home.display()),
    }
    Ok(())
}

/// `proxi.pid` in the home, holding the running server's process ID so `proxi down` can find it, and the address it
/// listens on so `proxi doctor` checks that one. Removed when the server exits, unless a later server took it over.
pub struct PidFile(PathBuf);

impl PidFile {
    pub fn create(home: &Path, address: SocketAddr) -> Self {
        let path = home.join(PID_FILE);
        if let Err(error) = std::fs::write(&path, format!("{}\n{address}\n", std::process::id())) {
            tracing::warn!("could not write {}: {error}", path.display());
        }
        Self(path)
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        if read_pid_file(&self.0).is_some_and(|(pid, _)| pid == std::process::id()) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

const PID_FILE: &str = "proxi.pid";

fn read_pid_file(path: &Path) -> Option<(u32, Option<SocketAddr>)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let pid = lines.next()?.trim().parse().ok()?;
    Some((pid, lines.next().and_then(|address| address.trim().parse().ok())))
}

/// The process ID in `proxi.pid`, if that process is still a proxi. A server that was killed leaves the file
/// behind, and its ID may since belong to another program.
pub fn server(home: &Path) -> Option<u32> {
    running(home).map(|(pid, _)| pid)
}

/// The address the running server listens on, which `up --listen` may have set for that run only.
pub fn address(home: &Path) -> Option<SocketAddr> {
    running(home)?.1
}

fn running(home: &Path) -> Option<(u32, Option<SocketAddr>)> {
    let (pid, address) = read_pid_file(&home.join(PID_FILE))?;
    let name = run(Command::new("ps").args(["-p", &pid.to_string(), "-o", "comm="])).ok()?;
    name.trim().ends_with("proxi").then_some((pid, address))
}

/// Asks a server to shut down, as Ctrl+C does, and waits for it to finish writing its request log.
fn terminate(pid: u32) -> Result<()> {
    run(Command::new("kill").args(["-TERM", &pid.to_string()]))?;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Command::new("ps").args(["-p", &pid.to_string()]).output().is_ok_and(|output| output.status.success()) {
        if Instant::now() >= deadline {
            bail!("proxi (PID {pid}) did not stop within 15 seconds");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Unloads the launchd agent and waits until launchd has let go of it. `bootout` can return while the agent is
/// still being removed, and loading it again then fails with an input/output error.
fn unload(domain: &str) {
    let target = format!("{domain}/{NAME}");
    let _ = Command::new("launchctl").args(["bootout", &target]).output();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && Command::new("launchctl").args(["print", &target]).output().is_ok_and(|output| output.status.success())
    {
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn launchd_domain() -> Result<String> {
    Ok(format!("gui/{}", run(Command::new("id").arg("-u"))?.trim()))
}

fn launch_agent() -> Result<PathBuf> {
    Ok(home_dir()?.join("Library/LaunchAgents").join(format!("{NAME}.plist")))
}

fn user_unit() -> Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .map_or_else(|| home_dir().map(|home| home.join(".config")), Ok)?;
    Ok(config.join("systemd/user").join(format!("{NAME}.service")))
}

/// A launchd agent that runs `program` at login and again whenever it exits. `Interactive` spares the server the
/// throttling launchd applies to background jobs, which would slow streamed responses.
fn property_list(program: &[String], home: &Path) -> String {
    let string = |text: &str| format!("<string>{}</string>", escape_xml(text));
    let arguments: String = program.iter().map(|argument| format!("\n\t\t{}", string(argument))).collect();
    let home = string(&home.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{NAME}</string>
	<key>ProgramArguments</key>
	<array>{arguments}
	</array>
	<key>EnvironmentVariables</key>
	<dict>
		<key>PROXI_HOME</key>
		{home}
	</dict>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<true/>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
"#
    )
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// A systemd user service that runs `program` and restarts it whenever it exits. What it prints goes to the
/// journal, which keeps its own size in check.
fn unit_file(program: &[String], home: &Path) -> String {
    let command = program.iter().map(|argument| quote_systemd(argument)).collect::<Vec<_>>().join(" ");
    let home = quote_systemd(&format!("PROXI_HOME={}", home.display()));
    format!(
        "[Unit]
Description=proxi API gateway

[Service]
ExecStart={command}
Environment={home}
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
"
    )
}

fn quote_systemd(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%"))
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME").filter(|home| !home.is_empty()).map(PathBuf::from).context("HOME is not set")
}

/// Runs a service-manager command and returns its output, failing with its error message when it fails.
fn run(command: &mut Command) -> Result<String> {
    let line = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let output = command.output().with_context(|| format!("running `{line}`"))?;
    if !output.status.success() {
        bail!("`{line}` failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Fails when something already accepts connections at `address` after `grace`, such as a server started before.
fn free(address: SocketAddr, grace: Duration) -> Result<()> {
    let deadline = Instant::now() + grace;
    while listening(address) {
        if Instant::now() >= deadline {
            bail!("something already listens on {address}; stop it first, or choose another address with --listen");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

fn listening(address: SocketAddr) -> bool {
    TcpStream::connect_timeout(&proxi::diagnostics::local(address), Duration::from_millis(500)).is_ok()
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Waits for the new server to listen. Returns false if it is still starting after [`STARTUP`], and fails once it
/// has exited or logged an error since `start`, in milliseconds, with what it logged.
fn wait(launch: &Launch, start: i64, mut exited: impl FnMut() -> bool) -> Result<bool> {
    let deadline = Instant::now() + STARTUP;
    while Instant::now() < deadline {
        if listening(launch.address) {
            return Ok(true);
        }
        let exited = exited();
        let errors = errors(&launch.home, start);
        if !errors.is_empty() {
            bail!("the server did not start: {}", errors.join("; "));
        }
        if exited {
            bail!("the server stopped while starting; `proxi logs` may show why");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(false)
}

/// The errors the server logged since `start`, such as why it stopped.
fn errors(home: &Path, start: i64) -> Vec<String> {
    let Ok(db) = Database::open(&home.join("logs.sqlite")) else { return vec![] };
    db.log_lines(&LogFilter { limit: 100, ..Default::default() })
        .map(|page| page.lines)
        .unwrap_or_default()
        .into_iter()
        .filter(|line| line.at >= start && line.level == "ERROR")
        .filter_map(|line| line.fields.get("message").and_then(Value::as_str).map(String::from))
        .collect()
}

fn report(launch: &Launch, ready: bool, lasts: &str) {
    let state = if ready { "running" } else { "still starting" };
    println!("proxi is {state} on http://{} {lasts}.", launch.address);
    println!("Follow its log with `proxi logs`, and stop it with `proxi down`.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launchd_agent_runs_up_with_its_home() {
        let program = ["/opt/proxi & co/proxi".into(), "up".into(), "--listen".into(), "127.0.0.1:7770".into()];
        let plist = property_list(&program, Path::new("/Users/me/.proxi"));
        assert!(plist.contains("<string>/opt/proxi &amp; co/proxi</string>\n\t\t<string>up</string>"));
        assert!(plist.contains("<string>--listen</string>\n\t\t<string>127.0.0.1:7770</string>\n\t</array>"));
        assert!(plist.contains("<key>PROXI_HOME</key>\n\t\t<string>/Users/me/.proxi</string>"));
        assert!(plist.contains("<key>KeepAlive</key>\n\t<true/>"));
        assert!(!plist.contains("StandardErrorPath"));
    }

    #[test]
    fn a_systemd_unit_quotes_its_command_and_escapes_specifiers() {
        let program = ["/home/me/my bin/proxi".into(), "up".into()];
        let unit = unit_file(&program, Path::new("/home/me/100%"));
        assert!(unit.contains("ExecStart=\"/home/me/my bin/proxi\" \"up\"\n"));
        assert!(unit.contains("Environment=\"PROXI_HOME=/home/me/100%%\"\n"));
        assert!(unit.contains("Restart=always\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
    }
}

//! PF, `/etc/resolver`, a child process and a Unix socket, all Segue's, and
//! a launch daemon.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use segue_service::mac::{self, MacMachine, ProcessLauncher};
use segue_service::paths::Paths;
use segue_service::pf::KERNEL_PORT;
use segue_service::protocol::status_reply;
use segue_service::release::ServiceControl;
use segue_service::service::{Service, TICK_MS};
use segue_service::status_feed::StatusFeed;

use crate::Args;

/// Not the released app's `utun199`.
pub const TUNNEL: &str = "utun198";
pub const DNS_LISTEN: (&str, u16) = ("127.0.0.1", KERNEL_PORT);
const SOCKET: &str = "/var/run/tono-lite.sock";

const LABEL: &str = "com.raydocs.tono.lite.helper";
const PLIST: &str = "/Library/LaunchDaemons/com.raydocs.tono.lite.helper.plist";
const STATE: &str = "/Library/Application Support/com.raydocs.tono.lite";
const APP: &str = "/Applications/Tono Lite/Tono Lite.app/Contents/MacOS/TonoLite";
/// Segue's Mac helper writes the same resolver files.
const SEGUE_PLIST: &str = "/Library/LaunchDaemons/com.segue.core-helper.plist";
const GRACE: Duration = Duration::from_secs(15);

/// The installed copy: this executable's own folder, and one state folder.
pub fn installed(owner: String) -> io::Result<Args> {
    let exe = std::env::current_exe()?;
    let bin = exe
        .parent()
        .ok_or_else(|| io::Error::other("no program folder"))?;
    let paths = Paths::new(STATE, bin);
    let owner = if owner.is_empty() {
        fs::read_to_string(paths.allowed_sid()).unwrap_or_default()
    } else {
        owner
    };
    Ok(Args {
        core: bin.join("tono-lite-core"),
        paths,
        app: APP.into(),
        owner,
    })
}

pub fn default_owner() -> io::Result<String> {
    Err(io::Error::other("--owner UID is needed"))
}

pub fn other_lock() -> Option<&'static str> {
    Path::new(SEGUE_PLIST).exists().then_some("Segue")
}

pub fn registered() -> bool {
    Path::new(PLIST).exists()
}

pub fn register(args: &Args) -> io::Result<()> {
    let program = std::env::current_exe()?;
    let log = args.paths.daemon_stderr_log("tono-lite-helper");
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{LABEL}</string>
    <key>ProgramArguments</key><array><string>{}</string><string>service</string></array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>ProcessType</key><string>Interactive</string>
    <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        program.display(),
        log.display()
    );
    stop()?;
    fs::write(PLIST, plist)?;
    fs::set_permissions(PLIST, fs::Permissions::from_mode(0o644))?;
    start()
}

fn launchctl(words: &[&str]) -> io::Result<bool> {
    Ok(Command::new("/bin/launchctl")
        .args(words)
        .output()?
        .status
        .success())
}

fn loaded() -> io::Result<bool> {
    launchctl(&["print", &format!("system/{LABEL}")])
}

pub fn start() -> io::Result<()> {
    // launchd may still be putting the previous copy away.
    let started = Instant::now();
    while !launchctl(&["bootstrap", "system", PLIST])? {
        if started.elapsed() > GRACE {
            return Err(io::Error::other("launchd did not take the service"));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// Before an installer replaces the files. The lock stays closed.
pub fn stop() -> io::Result<()> {
    let started = Instant::now();
    while loaded()? {
        launchctl(&["bootout", &format!("system/{LABEL}")])?;
        if started.elapsed() > GRACE {
            return Err(io::Error::other("the service did not stop"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

pub fn unregister() -> io::Result<()> {
    stop()?;
    for file in [PLIST, SOCKET] {
        match fs::remove_file(file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

pub struct Services {
    launcher: ProcessLauncher,
    core: std::path::PathBuf,
}

impl Services {
    pub fn new(args: &Args) -> io::Result<Self> {
        Ok(Self {
            launcher: launcher(args)?,
            core: args.core.clone(),
        })
    }
}

impl ServiceControl for Services {
    fn stop_service(&mut self) -> bool {
        stop().is_ok()
    }
    fn stop_kernel(&mut self) -> bool {
        self.launcher.end_leftover(&self.core);
        true
    }
    /// The caller removes the service, or starts it again after a failure.
    fn start_service(&mut self) {}
}

/// Runs under launchd, which starts it again when it ends.
pub fn service() -> i32 {
    match installed(String::new()).and_then(crate::run) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("tono-lite-helper: {error}");
            1
        }
    }
}

/// Ticks until the process ends. A tick that comes much too late means the
/// machine slept.
pub fn supervise(service: &Mutex<Service<MacMachine>>, feed: &StatusFeed) {
    let started = Instant::now();
    let mut last = SystemTime::now();
    loop {
        let now = SystemTime::now();
        let gap = now.duration_since(last).unwrap_or_default();
        last = now;
        {
            let mut service = crate::lock(service);
            if gap > Duration::from_millis(TICK_MS) + Duration::from_secs(5) {
                service.system_woke();
            }
            let status = service.tick(started.elapsed().as_millis() as u64);
            feed.publish(status_reply(&status));
        }
        std::thread::sleep(Duration::from_millis(TICK_MS));
    }
}

pub fn prepare(args: &Args) -> io::Result<()> {
    fs::create_dir_all(args.paths.logs_dir())?;
    // The document holds node credentials.
    fs::set_permissions(args.paths.state_dir(), fs::Permissions::from_mode(0o700))?;
    fs::write(args.paths.allowed_sid(), &args.owner)
}

pub fn machine() -> io::Result<MacMachine> {
    Ok(MacMachine::new("tono-lite", TUNNEL))
}

pub fn launcher(args: &Args) -> io::Result<ProcessLauncher> {
    Ok(ProcessLauncher::new(
        args.paths.state_dir().join("core.pid"),
    ))
}

pub fn tunnel() -> Option<u64> {
    mac::interface_index(TUNNEL)
}

pub fn listen(
    args: &Args,
    handle: impl Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static,
) -> io::Result<()> {
    let owner = args
        .owner
        .trim()
        .parse()
        .map_err(|_| io::Error::other("the owner is not a uid"))?;
    mac::listen(Path::new(SOCKET), owner, Arc::new(handle))
}

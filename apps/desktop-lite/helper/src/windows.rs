//! WFP, NRPT, a job object, a named pipe and the SCM, all Segue's.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use segue_service::paths::Paths;
use segue_service::protocol::UpdateRun;
use segue_service::release::ServiceControl;
use segue_service::service::Service;
use segue_service::spec::{SEGUE_SERVICE, ServiceSpec};
use segue_service::status_feed::StatusFeed;
use segue_service::win::{
    Handle, host,
    job::{self, JobLauncher},
    machine::{WinMachine, interface_luid},
    scm,
    setup::{self, Setups},
    trust,
};

use crate::Args;

/// Not the released app's "Tono": its updater refuses to run while an
/// adapter of that name exists.
pub const TUNNEL: &str = "Tono Lite";
/// NRPT cannot name a port, so AI names go to 53 on an address of their own.
pub const DNS_LISTEN: (&str, u16) = ("127.83.0.2", 53);
const PIPE: &str = r"\\.\pipe\tono-lite-service";

const SERVICE: ServiceSpec = ServiceSpec {
    name: "TonoLiteService",
    display_name: "Tono Lite",
    description: "Holds Tono Lite's AI lock and runs its connection.",
    binary: "tono-lite-helper.exe",
    dependencies: &["BFE"],
    restart_delays_ms: [5_000, 10_000, 30_000],
    reset_period_s: 86_400,
};
const GRACE: Duration = Duration::from_secs(15);

/// The installed copy: this executable's own folder, and one state folder.
pub fn installed(owner: String) -> io::Result<Args> {
    let exe = std::env::current_exe()?;
    let bin = exe
        .parent()
        .ok_or_else(|| io::Error::other("no program folder"))?;
    let data = std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
    let paths = Paths::new(Path::new(&data).join("Tono Lite"), bin);
    let owner = if owner.is_empty() {
        std::fs::read_to_string(paths.allowed_sid()).unwrap_or_default()
    } else {
        owner
    };
    Ok(Args {
        paths,
        core: bin.join("tono-lite-core.exe"),
        app: bin.join("TonoLite.exe"),
        owner,
    })
}

/// The user who runs the installer.
pub fn default_owner() -> io::Result<String> {
    segue_service::win::pipe::current_user_sid()
}

/// Segue holds its lock under the same firewall and DNS keys.
pub fn other_lock() -> Option<&'static str> {
    matches!(scm::read_image_path(&SEGUE_SERVICE), Ok(Some(_))).then_some("Segue")
}

pub fn registered() -> bool {
    !matches!(scm::read_image_path(&SERVICE), Ok(None))
}

pub fn register(args: &Args) -> io::Result<()> {
    scm::protect_state_dir(args.paths.state_dir())?;
    scm::install(&SERVICE, args.paths.bin_dir(), &["service"])?;
    start()
}

pub fn start() -> io::Result<()> {
    scm::start_spec(&SERVICE)?;
    let started = Instant::now();
    while started.elapsed() < GRACE {
        if scm::is_running(&SERVICE) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(io::Error::other("the service did not start"))
}

/// Before an installer replaces the files. The lock stays closed.
pub fn stop() -> io::Result<()> {
    if scm::stop_spec(&SERVICE, GRACE) {
        Ok(())
    } else {
        Err(io::Error::other("the service did not stop"))
    }
}

pub fn unregister() -> io::Result<()> {
    scm::uninstall(&SERVICE)
}

/// The app's process, whose handle to the installer this takes over.
pub type Caller<'a> = Option<&'a Handle>;

static SETUPS: LazyLock<Setups> = LazyLock::new(Setups::default);

pub fn update(paths: &Paths, caller: Caller<'_>, run: &UpdateRun) -> Vec<u8> {
    let publisher = std::env::current_exe()
        .ok()
        .and_then(|exe| trust::publisher(&exe));
    // The installer runs as the system, so it must be told whose this is.
    let owner = std::fs::read_to_string(paths.allowed_sid()).unwrap_or_default();
    let owner: String = owner
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let args = format!("/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /OWNER={owner}");
    let runner = crate::update::runner(paths, publisher, ("TonoLite-", ".exe"));
    setup::serve_product(&runner, &args, &SETUPS, caller, run)
}

pub struct Services;

impl Services {
    pub fn new(_: &Args) -> io::Result<Self> {
        Ok(Self)
    }
}

impl ServiceControl for Services {
    fn stop_service(&mut self) -> bool {
        stop().is_ok()
    }
    fn stop_kernel(&mut self) -> bool {
        job::terminate_kernel_job()
    }
    /// The caller removes the service, or starts it again after a failure.
    fn start_service(&mut self) {}
}

/// Runs under the SCM.
pub fn service() -> i32 {
    host::run_product_service(SERVICE.name, || {
        let args = installed(String::new())?;
        host::redirect_daemon_stdio(&args.paths, "tono-lite-helper");
        crate::run(args)
    })
}

/// Ticks until the SCM stops the service, and hears a new default route and
/// a wake from sleep.
pub fn supervise(service: &Mutex<Service<WinMachine>>, feed: &StatusFeed) {
    host::supervise(service, feed);
}

pub fn prepare(args: &Args) -> io::Result<()> {
    std::fs::create_dir_all(args.paths.logs_dir())?;
    std::fs::write(args.paths.allowed_sid(), &args.owner)?;
    // Which app may connect; `app_image` reads it for every connection.
    std::fs::write(
        args.paths.current_pointer(),
        args.app.to_string_lossy().as_bytes(),
    )
}

pub fn machine() -> io::Result<WinMachine> {
    WinMachine::open_for_alias(TUNNEL)
}

/// Refuses a core that is not signed by this helper's own publisher.
pub fn launcher(_: &Args) -> io::Result<JobLauncher> {
    JobLauncher::create(host::own_publisher())
}

pub fn tunnel() -> Option<u64> {
    interface_luid(TUNNEL)
}

fn app_image(paths: &Paths) -> Option<PathBuf> {
    std::fs::read_to_string(paths.current_pointer())
        .ok()
        .map(Into::into)
}

pub fn listen(
    args: &Args,
    handle: impl Fn(Caller<'_>, &[u8]) -> Vec<u8> + Send + Sync + 'static,
) -> io::Result<()> {
    let failures = Arc::new(args.paths.failures("tono-lite-helper"));
    host::listen(
        PIPE,
        args.paths.clone(),
        app_image,
        failures,
        false,
        Arc::new(move |_, caller: Option<&Handle>, line: &[u8]| handle(caller, line)),
    );
    Ok(())
}

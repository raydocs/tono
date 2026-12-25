//! WFP, NRPT, a job object and a named pipe, all Segue's.

use std::io;
use std::sync::Arc;

use segue_service::paths::Paths;
use segue_service::win::{
    host,
    job::JobLauncher,
    machine::{WinMachine, interface_luid},
};

use crate::Args;

pub const TUNNEL: &str = "Tono";
/// NRPT cannot name a port, so AI names go to 53 on an address of their own.
pub const DNS_LISTEN: (&str, u16) = ("127.83.0.2", 53);
const PIPE: &str = r"\\.\pipe\tono-lite-service";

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

fn app_image(paths: &Paths) -> Option<std::path::PathBuf> {
    std::fs::read_to_string(paths.current_pointer())
        .ok()
        .map(Into::into)
}

pub fn listen(
    args: &Args,
    handle: impl Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static,
) -> io::Result<()> {
    let failures = Arc::new(args.paths.failures("tono-lite-helper"));
    host::listen(
        PIPE,
        args.paths.clone(),
        app_image,
        failures,
        false,
        Arc::new(move |_, _, line: &[u8]| handle(line)),
    );
    Ok(())
}

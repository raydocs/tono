//! PF, `/etc/resolver`, a child process and a Unix socket, all Segue's.

use std::io;
use std::path::Path;
use std::sync::Arc;

use segue_service::mac::{self, MacMachine, ProcessLauncher};
use segue_service::pf::KERNEL_PORT;

use crate::Args;

pub const TUNNEL: &str = "utun199";
pub const DNS_LISTEN: (&str, u16) = ("127.0.0.1", KERNEL_PORT);
const SOCKET: &str = "/var/run/tono-lite.sock";

pub fn prepare(args: &Args) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(args.paths.logs_dir())?;
    // The document holds node credentials.
    std::fs::set_permissions(
        args.paths.state_dir(),
        std::fs::Permissions::from_mode(0o700),
    )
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
        .parse()
        .map_err(|_| io::Error::other("--owner is not a uid"))?;
    mac::listen(Path::new(SOCKET), owner, Arc::new(handle))
}

//! What an installer asks of the helper once the files are in place: start
//! it with the system, and take everything back.

use std::fs;
use std::io;

use segue_service::release::Restorer;

use crate::platform;

/// Registers the helper as a system service for `owner` and starts it.
/// Installing over an existing copy keeps a lock that is closed.
pub fn install(owner: &str) -> io::Result<()> {
    if let Some(other) = platform::other_lock() {
        return Err(io::Error::other(format!(
            "{other} is installed and uses the same lock; remove it first"
        )));
    }
    let args = platform::installed(owner.to_owned())?;
    let state = args.paths.state_dir();
    if !platform::registered() && state.exists() {
        // Left by nobody we know: any user may create a folder there.
        fs::remove_dir_all(state)?;
    }
    fs::create_dir_all(state)?;
    platform::prepare(&args)?;
    platform::register(&args)?;
    // The last step, so whoever waits for this build finds it running.
    fs::write(mark(&args), tono_lite_release::build().to_string())
}

fn mark(args: &crate::Args) -> std::path::PathBuf {
    args.paths.bin_dir().join(tono_lite_release::INSTALLED)
}

/// Opens the lock, removes the service and deletes its state. When the lock
/// does not open the service stays, so a second try can finish.
pub fn uninstall() -> io::Result<()> {
    let args = platform::installed(String::new())?;
    // A copy that never registered has no lock; one that is there is Segue's.
    if platform::registered() {
        let report = Restorer::new(
            args.paths.clone(),
            platform::machine()?,
            platform::Services::new(&args)?,
        )
        .restore();
        if report.outcome != "restored" {
            let _ = platform::start();
            return Err(io::Error::other(format!(
                "the lock is not open: {}",
                report.failures.join(", ")
            )));
        }
        platform::unregister()?;
    }
    let _ = fs::remove_file(mark(&args));
    match fs::remove_dir_all(args.paths.state_dir()) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

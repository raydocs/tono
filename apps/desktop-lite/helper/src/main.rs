//! The privileged half. Segue's service core holds the lock and supervises
//! the core; this adds the sing-box document check and health probe, and one
//! short platform file each for Windows and macOS.
//!
//! `tono-lite-helper --state DIR --core SING-BOX --app APP --owner USER`
//! runs in the foreground until it is ended. The lock stays when it ends.
//!
//! An installer calls the installed copy instead: `install [--owner USER]`
//! registers it with the SCM or launchd, which then run `service`; `stop`
//! ends it before its files are replaced; `uninstall` takes it all back.

mod control;
mod document;
#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg_attr(not(any(windows, target_os = "macos")), path = "unsupported.rs")]
mod platform;
mod setup;
#[cfg(any(windows, target_os = "macos"))]
mod update;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use segue_helper::AiLockList;
use segue_service::kernel::LaunchRequest;
use segue_service::paths::Paths;
use segue_service::protocol::{Request, decode_request, error_reply};
use segue_service::service::{Product, Service};
use segue_service::status_feed::StatusFeed;
use tono_core::direct_domains::{
    CLAUDE_HOME_DOMAINS, CLAUDE_HOME_IPV4_CIDRS, MOBILE_HOME_AUX_SUFFIXES,
};

pub struct Args {
    paths: Paths,
    core: PathBuf,
    /// The one app that may connect; checked on Windows.
    #[cfg_attr(not(windows), allow(dead_code))]
    app: PathBuf,
    /// The user that may connect: a uid, or a SID on Windows.
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    owner: String,
}

impl Args {
    fn parse(args: impl IntoIterator<Item = std::ffi::OsString>) -> Option<Self> {
        let (mut state, mut core, mut app, mut owner) = (None, None, None, None);
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let value = PathBuf::from(args.next()?);
            let slot = match flag.to_str()? {
                "--state" => &mut state,
                "--core" => &mut core,
                "--app" => &mut app,
                "--owner" => &mut owner,
                _ => return None,
            };
            *slot = Some(value);
        }
        let core = core.filter(|p: &PathBuf| p.is_absolute())?;
        Some(Self {
            paths: Paths::new(state.filter(|p| p.is_absolute())?, core.parent()?),
            core,
            app: app?,
            owner: owner?.to_str()?.to_owned(),
        })
    }
}

/// The names and addresses `tono-core` sends to the residential gateway.
fn ai_list() -> AiLockList {
    let suffixes: Vec<String> = CLAUDE_HOME_DOMAINS
        .iter()
        .chain(MOBILE_HOME_AUX_SUFFIXES.iter())
        .map(|s| (*s).to_owned())
        .collect();
    let cidrs: Vec<String> = CLAUDE_HOME_IPV4_CIDRS
        .iter()
        .map(|c| (*c).to_owned())
        .collect();
    AiLockList::default()
        .merging(&suffixes, &cidrs)
        .expect("tono-core's list is well formed")
}

fn product(args: &Args) -> Product {
    let log = |name: &str| args.paths.logs_dir().join(name);
    Product {
        launch: LaunchRequest {
            program: args.core.clone(),
            args: ["run", "-c"]
                .into_iter()
                .map(Into::into)
                .chain([args.paths.kernel_config().into_os_string()])
                .collect(),
            stdout: log("sing-box.stdout.log"),
            stderr: log("sing-box.stderr.log"),
        },
        install: document::install,
        ai_list: Some(ai_list()),
    }
}

fn run(args: Args) -> std::io::Result<()> {
    platform::prepare(&args)?;
    let health = Arc::new(control::Health::default());
    let service = Arc::new(Mutex::new(Service::start_product(
        args.paths.clone(),
        product(&args),
        platform::machine()?,
        Box::new(control::FreshStart::new(
            platform::launcher(&args)?,
            &health,
        )),
        Box::new(control::SingBox::new(&args.paths, health, platform::tunnel)),
        false,
    )));
    let feed = Arc::new(StatusFeed::default());
    let handler = {
        let (service, feed) = (Arc::clone(&service), Arc::clone(&feed));
        let paths = args.paths.clone();
        move |caller: platform::Caller<'_>, line: &[u8]| match decode_request(line) {
            // Without the service lock: it reads a large file, and what it
            // starts will stop this service.
            Ok(Request::UpdateRun(run)) => platform::update(&paths, caller, &run),
            // Held without the service lock; the loop below publishes.
            Ok(Request::StatusWait(wait)) => feed
                .wait(&wait.since, wait.timeout_ms)
                .unwrap_or_else(|| lock(&service).handle(Request::StatusRead)),
            Ok(request) => lock(&service).handle(request),
            Err(code) => error_reply(code, "request refused"),
        }
    };
    platform::listen(&args, handler)?;
    eprintln!("tono-lite-helper is listening");
    platform::supervise(&service, &feed);
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let words: Vec<_> = args.iter().filter_map(|a| a.to_str()).collect();
    let done = match words[..] {
        ["service"] => std::process::exit(platform::service()),
        ["install"] => platform::default_owner().and_then(|owner| setup::install(&owner)),
        ["install", "--owner", owner] => setup::install(owner),
        ["stop"] => platform::stop(),
        ["uninstall"] => setup::uninstall(),
        _ => match Args::parse(args) {
            Some(args) => run(args),
            None => {
                eprintln!(
                    "usage: tono-lite-helper install [--owner USER] | stop | uninstall\n       \
                     tono-lite-helper --state DIR --core SING-BOX --app APP --owner USER"
                );
                std::process::exit(2);
            }
        },
    };
    if let Err(error) = done {
        eprintln!("tono-lite-helper: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_lock_covers_the_assistant_and_not_the_country() {
        let list = super::ai_list();
        for name in ["claude.ai", "anthropic.com", "openai.com"] {
            assert!(list.suffixes().iter().any(|s| s == name), "{name}");
        }
        assert!(!list.suffixes().iter().any(|s| s == "baidu.com"));
        assert_eq!(list.cidrs().len(), 1);
    }
}

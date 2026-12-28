//! Updates: `segue-app-core`'s updater reads the signed feed and downloads
//! ahead; the helper checks everything again and runs the installer.
//!
//! The installer ends this app to replace it. A copy of the app outside its
//! folder waits for that to finish and opens the new one.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use segue_app_core::pipe::SERVICE_PIPE;
use segue_app_core::update::{RunError, System, Updater};
use segue_client::{ApiRequest, ApiResponse, HttpTransport, TransportError};
use serde_json::{Value, json};
use tono_lite_release as release;

use crate::session::transport;

/// The helper checks who signed the installer; to `Updater` it is enough that
/// the signed release names these bytes.
const PUBLISHER: &str = "the signed release";
const FEED_FILE: &str = if cfg!(target_os = "macos") {
    "macos.json"
} else {
    "windows.json"
};
/// Longer than any installation should take.
const INSTALLING: Duration = Duration::from_secs(180);
const HELPER_FOLDER: &str = "/Library/PrivilegedHelperTools/com.raydocs.tono.lite";

/// A debug build may take its feed from this machine, as its account server.
fn feed() -> Option<String> {
    cfg!(debug_assertions)
        .then(|| std::env::var("TONO_LITE_FEED").ok())
        .flatten()
        .or_else(|| release::feed().map(str::to_owned))
}

/// `None` for a build that has no feed or no key.
pub fn open(folder: &Path) -> Option<Updater> {
    let keys = release::keys();
    let feed = feed().filter(|_| !keys.is_empty())?;
    let updater = Updater::new(
        release::build(),
        PUBLISHER.to_owned(),
        // Unused: this app has one folder, and `relaunch` opens it.
        PathBuf::new(),
        folder.join("updates"),
        Box::new(Feed(format!("{}/{FEED_FILE}", feed.trim_end_matches('/')))),
        keys,
        Box::new(Installer {
            folder: folder.to_owned(),
        }),
    );
    Some(match cfg!(debug_assertions) {
        true => updater.with_entries(vec![feed]),
        false => updater,
    })
}

struct Feed(String);

impl HttpTransport for Feed {
    fn send(&self, _: &ApiRequest) -> Result<ApiResponse, TransportError> {
        let get = async {
            let client = reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(Duration::from_secs(6))
                .timeout(Duration::from_secs(20))
                .build()?;
            let reply = client.get(&self.0).send().await?;
            let status = reply.status().as_u16();
            let body = reply.bytes().await?.to_vec();
            Ok::<_, reqwest::Error>(ApiResponse { status, body })
        };
        // `Updater` is called on a thread that may block.
        tokio::runtime::Handle::current()
            .block_on(get)
            .map_err(|_| TransportError::Unavailable)
    }
}

struct Installer {
    folder: PathBuf,
}

impl System for Installer {
    fn publisher(&self, _: &Path) -> Option<String> {
        Some(PUBLISHER.to_owned())
    }

    /// Does not return when all goes well: the installer ends this process.
    fn run_setup(&self, path: &Path, file: &File, release: &str) -> Result<u32, RunError> {
        let mut waiting = self.wait_outside().ok_or(RunError::Failed)?;
        let answer = tokio::runtime::Handle::current().block_on(ask(path, file, release));
        if answer.is_ok() {
            std::thread::sleep(INSTALLING);
        }
        let _ = waiting.kill();
        let _ = waiting.wait();
        Err(answer.err().unwrap_or(RunError::Failed))
    }

    fn current_build(&self) -> Option<u64> {
        None
    }

    fn launch(&self, _: &Path) -> bool {
        false
    }
}

impl Installer {
    fn wait_outside(&self) -> Option<std::process::Child> {
        let app = std::env::current_exe().ok()?;
        let copy = self.folder.join(format!(
            "tono-lite-relaunch{}",
            std::env::consts::EXE_SUFFIX
        ));
        std::fs::copy(&app, &copy).ok()?;
        Command::new(copy)
            .arg("relaunch")
            .arg(release::build().to_string())
            .arg(app)
            .spawn()
            .ok()
    }
}

async fn ask(path: &Path, file: &File, release: &str) -> Result<(), RunError> {
    let mut body = json!({"schemaVersion": 1, "release": release});
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        body["setup_handle"] = json!(file.as_raw_handle() as usize as u64);
    }
    #[cfg(not(windows))]
    {
        let _ = file;
        body["setup_path"] = json!(path);
    }
    let _ = path;
    let mut line = json!({"version": 1, "kind": "update_run", "update_run": body}).to_string();
    line.push('\n');
    let reply = transport()
        .transact(SERVICE_PIPE, line.as_bytes())
        .await
        .map_err(|_| RunError::Failed)?;
    let reply: Value = serde_json::from_slice(&reply).map_err(|_| RunError::Failed)?;
    match (reply["kind"].as_str(), reply["error"]["code"].as_str()) {
        (Some("update_started"), _) => Ok(()),
        (_, Some("setup_rejected")) => Err(RunError::Rejected),
        _ => Err(RunError::Failed),
    }
}

/// The copy's whole job: `app` was build `old`; once a newer one is in place,
/// or it is clear that none comes, open what is there.
pub fn relaunch(old: u64, app: &Path) -> bool {
    let helper = if cfg!(target_os = "macos") {
        Path::new(HELPER_FOLDER)
    } else {
        app.parent().unwrap_or(app)
    };
    let mark = helper.join(release::INSTALLED);
    let newer = || {
        std::fs::read_to_string(&mark)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .is_some_and(|build| build > old)
    };
    for _ in 0..INSTALLING.as_secs() {
        if newer() {
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    // Contents/MacOS/TonoLite: the bundle is what macOS opens.
    let bundle = app.ancestors().nth(3).filter(|_| cfg!(target_os = "macos"));
    match bundle {
        Some(bundle) => Command::new("/usr/bin/open").arg(bundle).spawn(),
        None => Command::new(app).spawn(),
    }
    .is_ok()
}

//! The session on a runtime of its own, so nothing here runs on NSH's engine
//! thread.

use std::future::Future;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

use tokio::runtime::Runtime;
use tono_lite_core::Session;

pub fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("tono-core")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

pub fn session() -> Arc<Session> {
    static SESSION: OnceLock<Arc<Session>> = OnceLock::new();
    Arc::clone(SESSION.get_or_init(|| Arc::new(Session::open(folder()).expect("HTTPS"))))
}

/// This user's folder for the app's settings.
fn folder() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
    };
    base.unwrap_or_default().join("Tono Lite")
}

/// Runs `work` off the engine thread; `done` gets its result back on it.
pub fn run<T, Fut>(work: Fut, done: impl FnOnce(T) + 'static)
where
    T: Send + 'static,
    Fut: Future<Output = T> + Send + 'static,
{
    let handle = runtime().spawn(work);
    nsh_core::prelude::spawn(async move {
        if let Ok(value) = handle.await {
            done(value);
        }
    });
}

/// Follows the helper and the account; `changes` hears of anything new.
pub fn watch(changes: tokio::sync::mpsc::UnboundedSender<()>) {
    let told = changes.clone();
    runtime().spawn(async move { session().watch(|| told.send(()).is_ok()).await });
    let told = changes.clone();
    runtime().spawn(async move { session().look_for_updates(|| told.send(()).is_ok()).await });
    runtime().spawn(async move { session().keep_fresh(|| changes.send(()).is_ok()).await });
}

/// `TonoLite connect|disconnect|status|sign-out|forget FILE`, `choose ROUTE FILE`:
/// what the window does, for scripts. The answer goes to FILE, because a
/// windowed Windows program has no standard output. Debug builds also take
/// `sign-in EMAIL CODE FILE`, for a test server whose code is known.
/// `diagnostics` answers with the file it saved, `update` looks for a new
/// version and installs it. `relaunch BUILD APP` is the updater's own.
pub fn command() -> Option<ExitCode> {
    let args: Vec<String> = std::env::args().collect();
    let [_, words @ .., file] = args.as_slice() else {
        return None;
    };
    if words.is_empty() {
        return None;
    }
    if let [word, old] = words
        && word == "relaunch"
    {
        let opened = tono_lite_core::relaunch(old.parse().ok()?, file.as_ref());
        return Some(if opened {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    let words: Vec<String> = words.to_vec();
    let result = runtime().block_on(async move {
        let session = session();
        session.refresh().await;
        let account = session.account();
        match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["connect"] => return session.connect().await.map(answer),
            ["disconnect"] => return Ok(answer(session.disconnect().await)),
            ["status"] => {}
            ["sign-out"] => session.sign_out().await?,
            ["forget"] => session.forget().await?,
            ["diagnostics"] => {
                let saved = session.export_diagnostics().await?;
                return Ok(serde_json::json!({ "saved": saved }).to_string());
            }
            ["update"] => {
                session.check_update().await;
                session.install_update().await?;
            }
            ["choose", route] => {
                account.refresh().await?;
                session.choose(route).await?;
            }
            ["sign-in", email, code] if cfg!(debug_assertions) => {
                account.send_code(email).await?;
                account.sign_in(code).await?;
                account.refresh().await?;
            }
            _ => return Err("unknown command".to_owned()),
        }
        Ok(answer(session.view()))
    });
    let (code, answer) = match result {
        Ok(answer) => (ExitCode::SUCCESS, answer),
        Err(error) => (
            ExitCode::FAILURE,
            serde_json::json!({ "error": error }).to_string(),
        ),
    };
    match std::fs::write(file, answer) {
        Ok(()) => Some(code),
        Err(_) => Some(ExitCode::FAILURE),
    }
}

fn answer(view: impl serde::Serialize) -> String {
    let session = session();
    let mut answer = serde_json::to_value(view).unwrap_or_default();
    answer["account"] = serde_json::to_value(session.account().view()).unwrap_or_default();
    answer["update"] = serde_json::to_value(session.update()).unwrap_or_default();
    answer.to_string()
}

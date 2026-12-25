//! The session on a runtime of its own, so nothing here runs on NSH's engine
//! thread.

use std::future::Future;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::runtime::Runtime;
use tono_lite_core::{Phase, Session, default_path};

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
    Arc::clone(SESSION.get_or_init(|| Arc::new(Session::new(default_path()))))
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

/// The helper pushes: one status read stays open and `changes` hears when it
/// ends. While the helper is away this tries again every two seconds.
pub fn watch(changes: tokio::sync::mpsc::UnboundedSender<()>) {
    runtime().spawn(async move {
        let mut since = String::new();
        loop {
            let (_, digest) = session().wait(&since).await;
            if changes.send(()).is_err() {
                return;
            }
            let next = digest.unwrap_or_default();
            if next.is_empty() || next == since {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            since = next;
        }
    });
}

/// `TonoLite connect|disconnect|status FILE`: what the buttons do, for
/// scripts. The answer goes to FILE, because a windowed Windows program has
/// no standard output.
pub fn command() -> Option<ExitCode> {
    let args: Vec<String> = std::env::args().collect();
    let [_, verb, file] = args.as_slice() else {
        return None;
    };
    let verb = verb.clone();
    let result = runtime().block_on(async move {
        let session = session();
        session.refresh().await;
        match verb.as_str() {
            "connect" => session.connect().await,
            "disconnect" => Ok(session.disconnect().await),
            "status" => Ok(session.view()),
            _ => Err("unknown command".to_owned()),
        }
    });
    let (code, answer) = match result {
        Ok(view) if view.phase == Phase::Failed => (ExitCode::FAILURE, view_json(&view)),
        Ok(view) => (ExitCode::SUCCESS, view_json(&view)),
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

fn view_json(view: &impl serde::Serialize) -> String {
    serde_json::to_string(view).unwrap_or_default()
}

//! Connect, disconnect and status against the helper.

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use segue_app_core::app::{App, AppProduct};
use segue_app_core::diagnostics;
use segue_app_core::loopback_proxy;
use segue_app_core::model::View;
use segue_app_core::pipe::{SERVICE_PIPE, Transport};
use segue_app_core::protocol::{Envelope, InstallBundle, Kind};
use segue_app_core::update::UpdateView;
use segue_client::{Core, Phase};
use tono_core::config::RuntimePorts;
use tono_segue_core::{Mode, SingBoxCore, SingBoxInput};

use crate::account::Route;
use crate::redial::Redial;
use crate::{Account, RELEASED_TUNNEL, TUNNEL};

/// Where the helper listens.
pub const SERVICE: &str = if cfg!(windows) {
    r"\\.\pipe\tono-lite-service"
} else {
    "/var/run/tono-lite.sock"
};

pub fn transport() -> Transport {
    Transport::Endpoints {
        service: SERVICE.to_owned(),
        // This prototype has no separate release service.
        release: format!("{SERVICE}-release"),
    }
}

/// How often an open window's route list is fetched again.
const REFRESH: Duration = Duration::from_secs(15 * 60);
/// Before asking again a helper that did not answer.
const AWAY: Duration = Duration::from_secs(2);

/// How often the release feed is read.
const LOOK: Duration = Duration::from_secs(6 * 3600);

pub struct Session {
    app: Arc<App>,
    account: Account,
    /// The physical interface of the last connect. While the tunnel is up
    /// the default route is the tunnel's.
    interface: Mutex<Option<String>>,
    redial: Mutex<Redial>,
    /// This build has a feed to look at.
    updates: bool,
    /// One request that changes the connection at a time.
    turn: tokio::sync::Mutex<()>,
}

impl Session {
    /// `None` only when this system cannot set up HTTPS.
    pub fn open(folder: PathBuf) -> Option<Self> {
        let updater = crate::update::open(&folder);
        let mut session = Self::with(Account::open(folder).ok()?);
        session.updates = updater.is_some();
        session.app.set_updater(updater);
        Some(session)
    }

    fn with(account: Account) -> Self {
        Self {
            app: Arc::new(
                App::with_env(
                    transport(),
                    loopback_proxy::from_env(),
                    // Segue's account, which this product does not have.
                    segue_app_core::account::Account::unconfigured(),
                )
                .with_product(AppProduct {
                    slug: "tono-lite",
                    version: env!("CARGO_PKG_VERSION"),
                }),
            ),
            account,
            interface: Mutex::new(None),
            redial: Mutex::default(),
            updates: false,
            turn: tokio::sync::Mutex::default(),
        }
    }

    pub fn account(&self) -> &Account {
        &self.account
    }

    pub fn view(&self) -> View {
        self.app.view()
    }

    pub async fn refresh(&self) -> View {
        self.app.refresh().await
    }

    fn redial(&self) -> MutexGuard<'_, Redial> {
        self.redial.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Follows the helper for as long as `changed` says it is wanted, and
    /// dials again when the connection stopped. One status read stays open and
    /// ends when something changed.
    pub async fn watch(&self, changed: impl Fn() -> bool) {
        let mut since = String::new();
        loop {
            let due = self.redial().due;
            let pause = async move {
                match due {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                (view, digest) = self.app.wait_status(&since) => {
                    self.observe(&view);
                    if !changed() {
                        return;
                    }
                    let next = digest.unwrap_or_default();
                    if next.is_empty() || next == since {
                        tokio::time::sleep(AWAY).await;
                    }
                    since = next;
                }
                () = pause => {
                    self.dial_again().await;
                    since.clear();
                }
            }
        }
    }

    /// Fetches the routes again and again, and tells `changed`.
    pub async fn keep_fresh(&self, changed: impl Fn() -> bool) {
        loop {
            tokio::time::sleep(REFRESH).await;
            if self.account.signed_in() {
                let _ = self.account.refresh().await;
            }
            if !changed() {
                return;
            }
        }
    }

    /// Looks for a new version now and then, and downloads it ahead.
    pub async fn look_for_updates(&self, changed: impl Fn() -> bool) {
        while self.updates() {
            self.app.check_update().await;
            if !changed() {
                return;
            }
            tokio::time::sleep(LOOK).await;
        }
    }

    pub fn updates(&self) -> bool {
        self.updates
    }

    pub fn update(&self) -> Option<UpdateView> {
        self.app.screen(self.view()).update
    }

    pub async fn check_update(&self) {
        self.app.check_update().await;
    }

    /// Ends this process when it works; the new version opens by itself.
    pub async fn install_update(&self) -> Result<(), String> {
        self.app.install_update().await;
        let error = self.update().and_then(|u| u.error);
        Err(error.unwrap_or_else(|| "没有可以安装的更新".to_owned()))
    }

    /// Writes a file for support to the user's Downloads folder, without
    /// the email, or an address or credential of a node or gateway.
    pub async fn export_diagnostics(&self) -> Result<PathBuf, String> {
        let home = diagnostics::current_home();
        let secrets = self.account.secrets();
        let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
        self.app
            .export_diagnostics_with(
                &diagnostics::default_export_dir(home.as_deref()),
                None,
                home.as_deref(),
                diagnostics::unix_now_secs(),
                &secrets,
            )
            .await
            .ok_or_else(|| "诊断文件没有保存成功".to_owned())
    }

    fn observe(&self, view: &View) {
        if self.redial().dialing {
            return;
        }
        if view.phase == Phase::Connected {
            let done = self.redial().connected();
            if let Some(attempt) = done {
                self.account.note(&attempt, true);
            }
        } else if view.kernel_stopped && view.switch_on {
            let failed = self.redial().stopped();
            if let Some(attempt) = failed.filter(|_| online()) {
                self.account.note(&attempt, false);
            }
            let counting = self.account.counting();
            self.redial().plan(Instant::now(), counting);
        } else {
            // Off, or the helper started the core again by itself.
            self.redial().due = None;
        }
    }

    async fn dial_again(&self) {
        let turn = {
            let mut redial = self.redial();
            redial.due = None;
            redial.turn
        };
        if !self.account.signed_in() {
            return;
        }
        self.account.refresh_after_failure().await;
        if self.dial(turn).await.is_err() {
            let mut redial = self.redial();
            if redial.turn == turn {
                redial.plan(Instant::now(), false);
            }
        }
    }

    /// Installs a fresh plan, then arms. A refused plan arms nothing.
    pub async fn connect(&self) -> Result<View, String> {
        let turn = self.redial().pressed();
        self.dial(turn).await
    }

    async fn dial(&self, turn: u64) -> Result<View, String> {
        self.redial().dialing = true;
        let answer = self.dial_now(turn).await;
        let mut redial = self.redial();
        if redial.turn == turn {
            redial.dialing = false;
        }
        answer
    }

    async fn dial_now(&self, turn: u64) -> Result<View, String> {
        if netdev::get_interfaces()
            .into_iter()
            .any(|card| card.is_up() && name(card) == RELEASED_TUNNEL)
        {
            return Err("旧版 Tono 还连着，请先在旧版里断开".to_owned());
        }
        let route = self.account.route().await?;
        let attempt = route.attempt.clone();
        let document = self.plan(route)?;
        let request = Envelope::install_bundle(&InstallBundle {
            schema_version: 1,
            kernel_config_json: document,
            // Segue's signed policy and ticket. The helper checks the
            // document against tono-core's compiled contract instead.
            policy_bundle_json: String::new(),
            device_ticket: String::new(),
            ai_lock_extra_text: String::new(),
        });
        let _one = self.turn.lock().await;
        if self.redial().turn != turn {
            // The user pressed something else meanwhile.
            return Ok(self.view());
        }
        let reply = transport()
            .transact(SERVICE_PIPE, &request.encode())
            .await
            .map_err(|_| "后台服务没有回应".to_owned())?;
        let reply = Envelope::decode(&reply).map_err(|_| "后台服务回应无效".to_owned())?;
        if reply.kind != Kind::Status {
            let code = reply.error.map(|e| e.code).unwrap_or_default();
            return Err(format!("后台服务拒绝了配置（{code}）"));
        }
        let view = self.app.connect().await;
        self.redial().pending = Some(attempt);
        Ok(view)
    }

    pub async fn disconnect(&self) -> View {
        let stopped = {
            let mut redial = self.redial();
            let stopped = redial.pending.take();
            redial.pressed();
            stopped
        };
        if let Some(attempt) = stopped {
            self.account.note_stopped(&attempt);
        }
        let _one = self.turn.lock().await;
        self.app.disconnect().await
    }

    /// Uses another route from now on. A connection moves to it: the helper
    /// restarts the core on the new plan and the lock stays closed meanwhile.
    pub async fn choose(&self, route: &str) -> Result<(), String> {
        self.account.choose(route)?;
        if self.view().switch_on {
            self.connect().await?;
        }
        Ok(())
    }

    /// Disconnects, then forgets the account.
    pub async fn sign_out(&self) -> Result<(), String> {
        if self.view().switch_on && self.disconnect().await.switch_on {
            return Err("还没有断开，请重试".to_owned());
        }
        self.account.sign_out().await
    }

    /// Before the app is removed: signs out and deletes its settings. The
    /// installation id stays in the system's vault, so that installing again
    /// does not count as a new device and sign another one out.
    pub async fn forget(&self) -> Result<(), String> {
        let signed_out = self.sign_out().await;
        self.account.delete_settings();
        signed_out
    }

    fn plan(&self, route: Route) -> Result<String, String> {
        let interface = self.physical_interface()?;
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|_| "系统随机数不可用".to_owned())?;
        let input = SingBoxInput {
            mode: Mode::AiHome { interface },
            nodes: route.nodes,
            selected: route.attempt.dialed,
            routing: route.routing,
            controller_secret: STANDARD.encode(secret),
            platform: if cfg!(target_os = "macos") {
                "macos-arm64"
            } else {
                "windows-amd64-v2"
            },
            ports: RuntimePorts {
                mixed_port: 0,
                controller_port: free_port().map_err(|_| "没有可用端口".to_owned())?,
            },
            fake_ip_slot: 0,
        };
        SingBoxCore
            .plan(&input)
            .map(|plan| plan.config_json)
            .map_err(|_| "配置无法生成线路".to_owned())
    }

    fn physical_interface(&self) -> Result<String, String> {
        let mut last = self.interface.lock().unwrap_or_else(|p| p.into_inner());
        let current = netdev::get_default_interface().ok().map(name);
        if let Some(name) = current.filter(|name| name != TUNNEL) {
            *last = Some(name);
        } else {
            // The tunnel has the default route. The card that carries it
            // still has its router; after a move that may be another card.
            let cards: Vec<String> = netdev::get_interfaces()
                .into_iter()
                .filter(|card| card.is_up() && card.gateway.is_some())
                .map(name)
                .filter(|name| name != TUNNEL)
                .collect();
            if !last.as_ref().is_some_and(|name| cards.contains(name)) {
                *last = cards.into_iter().next().or(last.take());
            }
        }
        last.clone().ok_or_else(|| "没有找到可用的网络".to_owned())
    }
}

/// Some network is there, so a failure is the route's.
fn online() -> bool {
    netdev::get_interfaces()
        .into_iter()
        .any(|card| card.is_up() && card.gateway.is_some() && name(card) != TUNNEL)
}

/// sing-box binds by the connection name on Windows, by the BSD name on
/// macOS.
fn name(interface: netdev::Interface) -> String {
    match interface.friendly_name {
        Some(name) if cfg!(windows) => name,
        _ => interface.name,
    }
}

/// A port that was free a moment ago. If something takes it first the core
/// fails to start and the lock holds.
fn free_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port())
}

/// The window's two lines for a phase.
pub fn copy(phase: Phase) -> (&'static str, &'static str) {
    match phase {
        Phase::Off => ("未连接", "所有流量直连"),
        Phase::Connected => ("已连接", "AI 走专线，其他流量直连"),
        Phase::ProtectedOffline => ("连接断了", "AI 已拦住，其他流量直连"),
        Phase::Failed => ("没有连上", "请重试，或先断开"),
        Phase::Disarming => ("正在断开", ""),
        _ => ("正在连接", "连上之前 AI 保持拦住"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::tests::{account, catalog, one_account};
    use serde_json::Value;

    #[tokio::test]
    async fn the_chosen_route_compiles_to_the_admitted_ai_home_document() {
        let served = Arc::new(Mutex::new((200, catalog(1, true))));
        let session = Session::with(account("plan", &one_account(served)));
        // A CI sandbox may have no default route.
        *session.interface.lock().unwrap() = Some("Ethernet 7".to_owned());
        let account = session.account();
        account.send_code("user@tono.example").await.unwrap();
        account.sign_in("123456").await.unwrap();
        account.refresh().await.unwrap();
        account.choose("Fixture Beta").unwrap();

        let mut secrets = Vec::new();
        for _ in 0..2 {
            let route = account.route().await.ok().unwrap();
            let plan: Value = serde_json::from_str(&session.plan(route).unwrap()).unwrap();
            assert_eq!(
                tono_core::three_tier::admit_ai_home_runtime(&plan),
                Ok(true)
            );
            secrets.push(plan["experimental"]["clash_api"]["secret"].clone());
        }
        assert_ne!(secrets[0], secrets[1], "a secret is never reused");
    }
}

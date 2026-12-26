//! Sign-in, sign-out and the routes this account may use.
//!
//! `tono-core` owns the account protocol: token rotation, retries, and the
//! checks a catalog must pass. The catalog holds credentials, so it goes to
//! disk only sealed (`saved`); the settings file has the email, the chosen
//! route, and which nodes last worked over Hysteria 2 alone.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tono_core::auth::{ApiClient, ApiError, new_installation_id};
use tono_core::credentials::{CredentialError, CredentialKey, CredentialStore};
use tono_core::hy2_switch::{Hy2AutoSwitch, PersistedHy2Choices};
use tono_core::node::ValidatedNode;
use tono_core::{
    CatalogRouting, CatalogTracker, ExitCatalogResponse, InstallOutcome, sanitize_routing,
};

use crate::cloud::{self, Cloud};
use crate::redial::Attempt;
use crate::saved;
use crate::vault::Vault;

const DEVICE_NAME: &str = if cfg!(target_os = "macos") {
    "Tono Lite (Mac)"
} else {
    "Tono Lite (Windows)"
};
/// Connect uses a list this recent as it is; the window keeps it fresher.
const USABLE: Duration = Duration::from_secs(24 * 3600);
/// After a failed connect a list older than this is fetched again: the node
/// or its credentials may have changed.
const FRESH: Duration = Duration::from_secs(120);
/// What `tono-core` counts as the node's TCP route failing.
const UNREACHABLE: &str = "CORE_EXIT_UNREACHABLE";

/// How long a sign-out waits for the server before it goes ahead alone.
const FAREWELL: Duration = Duration::from_secs(8);

/// `ApiClient` wants a sized store.
struct Store(Box<dyn Vault>);

impl CredentialStore for Store {
    fn get(&self, key: CredentialKey) -> Result<Option<String>, CredentialError> {
        self.0.get(key)
    }
    fn set(&self, key: CredentialKey, value: &str) -> Result<(), CredentialError> {
        self.0.set(key, value)
    }
    fn delete(&self, key: CredentialKey) -> Result<(), CredentialError> {
        self.0.delete(key)
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Settings {
    /// Present while signed in.
    email: Option<String>,
    route: Option<String>,
    #[serde(default)]
    hy2: PersistedHy2Choices,
    /// Starts as a tray icon only. This computer's, not the account's.
    #[serde(default)]
    quiet: bool,
}

#[derive(Default)]
struct State {
    settings: Settings,
    challenge: Option<String>,
    tracker: CatalogTracker,
    nodes: Vec<ValidatedNode>,
    routing: CatalogRouting,
    fetched: Option<Instant>,
    /// The sealed copy was looked for.
    restored: bool,
    hy2: Hy2AutoSwitch,
    /// Counts sign-ins and sign-outs, so a late answer never lands in the
    /// next account.
    owner: u64,
}

/// What the window shows about the account.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AccountView {
    pub email: Option<String>,
    pub awaiting_code: bool,
    pub routes: Vec<String>,
    pub route: Option<String>,
}

/// One route and what it needs. Holds credentials, so it has no `Debug`.
pub struct Route {
    pub nodes: Vec<ValidatedNode>,
    pub attempt: Attempt,
    pub routing: CatalogRouting,
}

pub struct Account {
    api: ApiClient<Cloud, Store>,
    vault: Arc<Store>,
    settings_file: PathBuf,
    state: Mutex<State>,
}

impl Account {
    /// Reads the settings only; the vault is first asked by a request.
    pub fn open(folder: PathBuf) -> Result<Self, ApiError> {
        Self::with(folder, &cloud::base_url(), crate::vault::open())
    }

    fn with(folder: PathBuf, base_url: &str, vault: Box<dyn Vault>) -> Result<Self, ApiError> {
        let settings_file = folder.join("settings.json");
        let settings: Settings = std::fs::read_to_string(&settings_file)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let mut hy2 = Hy2AutoSwitch::default();
        hy2.restore(settings.hy2.clone(), now_ms());
        let vault = Arc::new(Store(vault));
        Ok(Self {
            api: ApiClient::new(base_url, Cloud::new()?, Arc::clone(&vault))?,
            vault,
            settings_file,
            state: Mutex::new(State {
                settings,
                hy2,
                ..State::default()
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn view(&self) -> AccountView {
        let state = self.state();
        AccountView {
            email: state.settings.email.clone(),
            awaiting_code: state.challenge.is_some(),
            routes: state.nodes.iter().map(|node| node.name.clone()).collect(),
            route: chosen(&state),
        }
    }

    pub fn quiet(&self) -> bool {
        self.state().settings.quiet
    }

    pub fn set_quiet(&self, quiet: bool) -> Result<(), String> {
        let mut state = self.state();
        state.settings.quiet = quiet;
        self.save(&state)
    }

    /// What a diagnostics file must not hold.
    pub fn secrets(&self) -> Vec<String> {
        let state = self.state();
        let home = state.routing.home_socks5.iter();
        let home = home.flat_map(|h| [h.host.clone(), h.username.clone(), h.password.clone()]);
        state
            .nodes
            .iter()
            .flat_map(|n| [n.server.to_string(), n.uuid.clone()])
            .chain(home)
            .chain(state.settings.email.clone())
            .collect()
    }

    pub fn signed_in(&self) -> bool {
        self.state().settings.email.is_some()
    }

    /// Asks for a code by email.
    pub async fn send_code(&self, email: &str) -> Result<(), String> {
        let installation = self.installation_id().map_err(|e| copy(&e))?;
        let challenge = self
            .api
            .start_email_sign_in(email, DEVICE_NAME, &installation)
            .await
            .map_err(|e| copy(&e))?;
        self.state().challenge = Some(challenge.challenge_id);
        Ok(())
    }

    /// Back to the email field.
    pub fn forget_code(&self) {
        self.state().challenge = None;
    }

    pub async fn sign_in(&self, code: &str) -> Result<(), String> {
        let Some(challenge) = self.state().challenge.clone() else {
            return Err("请先获取验证码".to_owned());
        };
        let auth = self
            .api
            .verify_email_sign_in(&challenge, code.trim())
            .await
            .map_err(|e| copy(&e))?;
        self.api.adopt(&auth).await.map_err(|e| copy(&e))?;
        self.replace(Some(auth.user.email))
    }

    /// Forgets this account here, and at the server when it answers.
    pub async fn sign_out(&self) -> Result<(), String> {
        let told = tokio::time::timeout(FAREWELL, self.api.logout()).await;
        let forgotten = match told {
            Ok(answer) => answer,
            Err(_) => self.vault.delete_refresh_token().map_err(Into::into),
        };
        forgotten.map_err(|e| copy(&e))?;
        self.replace(None)
    }

    pub fn delete_settings(&self) {
        if let Some(folder) = self.settings_file.parent() {
            let _ = std::fs::remove_dir_all(folder);
        }
    }

    fn replace(&self, email: Option<String>) -> Result<(), String> {
        let mut state = self.state();
        let route = state.settings.route.take();
        let quiet = state.settings.quiet;
        *state = State {
            settings: Settings {
                // The next account may not have this route; `chosen` checks.
                route: route.filter(|_| email.is_some()),
                email,
                quiet,
                ..Settings::default()
            },
            // Nothing on disk belongs to this account.
            restored: true,
            owner: state.owner + 1,
            ..State::default()
        };
        saved::forget(&self.saved_file(), &*self.vault.0);
        self.save(&state)
    }

    pub fn choose(&self, route: &str) -> Result<(), String> {
        let mut state = self.state();
        if !state.nodes.iter().any(|node| node.name == route) {
            return Err("这条线路已经不在列表里".to_owned());
        }
        state.settings.route = Some(route.to_owned());
        // Chosen by hand: earlier trials of this node no longer count.
        state.hy2.forget_node(route);
        self.save(&state)
    }

    fn saved_file(&self) -> PathBuf {
        self.settings_file.with_file_name(saved::FILE)
    }

    /// Takes the routes of the last start from disk, once. True if it did.
    pub fn restore(&self) -> bool {
        let mut state = self.state();
        let Some(email) = state.settings.email.clone().filter(|_| !state.restored) else {
            return false;
        };
        state.restored = true;
        let Some((catalog, age)) = saved::load(&self.saved_file(), &*self.vault.0, &email) else {
            return false;
        };
        if state.install(&catalog).is_err() {
            return false;
        }
        state.fetched = Instant::now().checked_sub(age);
        true
    }

    /// Fetches the catalog.
    pub async fn refresh(&self) -> Result<(), String> {
        self.restore();
        let owner = self.state().owner;
        let answer = self.api.exit_catalog().await;
        if self.state().owner != owner {
            return Ok(());
        }
        let catalog = match answer {
            Ok(catalog) => catalog,
            Err(ApiError::Unauthorized) => {
                // The server ended this session; its token is of no use.
                let _ = self.vault.delete_refresh_token();
                self.replace(None)?;
                return Err(copy(&ApiError::Unauthorized));
            }
            Err(error) => return Err(copy(&error)),
        };
        let mut state = self.state();
        if state.owner != owner {
            return Ok(());
        }
        state.install(&catalog)?;
        state.fetched = Some(Instant::now());
        let nodes = state.nodes.clone();
        // Only the server's own answer allows this, never the copy on disk.
        if state.hy2.on_catalog(catalog.hy2_auto_switch, &nodes) {
            self.save(&state)?;
        }
        if let Some(email) = &state.settings.email {
            saved::store(&self.saved_file(), &*self.vault.0, email, &catalog);
        }
        Ok(())
    }

    fn older_than(&self, age: Duration) -> bool {
        self.state().fetched.is_none_or(|at| at.elapsed() >= age)
    }

    /// Before another try at a route that failed. The copy at hand is used
    /// when the server cannot be reached.
    pub async fn refresh_after_failure(&self) {
        if self.signed_in() && self.older_than(FRESH) {
            let _ = self.refresh().await;
        }
    }

    /// The end of a dial.
    pub fn note(&self, attempt: &Attempt, connected: bool) {
        self.record(|hy2| match connected {
            true => hy2.note_connected(&attempt.chosen, &attempt.dialed, now_ms()),
            false => hy2.note_failure(&attempt.chosen, &attempt.dialed, UNREACHABLE, now_ms()),
        });
    }

    /// The user ended a dial before it connected.
    pub fn note_stopped(&self, attempt: &Attempt) {
        self.record(|hy2| hy2.note_stopped(&attempt.chosen, &attempt.dialed));
    }

    fn record(&self, change: impl FnOnce(&mut Hy2AutoSwitch) -> bool) {
        let mut state = self.state();
        if change(&mut state.hy2) {
            let _ = self.save(&state);
        }
    }

    /// The server allows a change to this node's Hysteria 2 route, and it is
    /// worth another try before a longer pause.
    pub fn counting(&self) -> bool {
        let state = self.state();
        chosen(&state).is_some_and(|name| state.hy2.holds(&name, &state.nodes, now_ms()))
    }

    /// The chosen route, from the list at hand. Only one a day old is fetched
    /// first, and even that one serves when the server cannot be reached.
    pub async fn route(&self) -> Result<Route, String> {
        if !self.signed_in() {
            return Err("请先登录".to_owned());
        }
        self.restore();
        if self.older_than(USABLE) {
            let answer = self.refresh().await;
            if !self.signed_in() || self.state().nodes.is_empty() {
                answer?;
            }
        }
        let state = self.state();
        let selected = chosen(&state).ok_or_else(|| "这个账号还没有可用线路".to_owned())?;
        if state.routing.home_socks5.is_none() {
            return Err("这个账号还没有开通家宽专线".to_owned());
        }
        let dialed = state
            .hy2
            .dial(&selected, &state.nodes, now_ms())
            .unwrap_or_else(|| selected.clone());
        Ok(Route {
            nodes: state.nodes.clone(),
            attempt: Attempt {
                chosen: selected,
                dialed,
            },
            routing: state.routing.clone(),
        })
    }

    fn installation_id(&self) -> Result<String, ApiError> {
        if let Some(id) = self.vault.installation_id()? {
            return Ok(id);
        }
        let id = new_installation_id();
        self.vault.set_installation_id(&id)?;
        Ok(id)
    }

    fn save(&self, state: &State) -> Result<(), String> {
        let settings = Settings {
            hy2: state.hy2.snapshot(),
            ..state.settings.clone()
        };
        let text = serde_json::to_vec(&settings).expect("plain strings");
        saved::write(&self.settings_file, &text).map_err(|_| "设置没有保存成功".to_owned())
    }
}

impl State {
    fn install(&mut self, catalog: &ExitCatalogResponse) -> Result<(), String> {
        let InstallOutcome::Installed(mut nodes) = self
            .tracker
            .install(catalog)
            .map_err(|_| "线路列表没有通过检查".to_owned())?
        else {
            return Ok(());
        };
        self.routing = catalog
            .routing
            .as_ref()
            .and_then(|routing| sanitize_routing(routing, &nodes).0)
            .unwrap_or_default();
        // sing-box checks a Hysteria 2 node by its key's hash. Without one
        // the route could be shown but never dialed.
        nodes.retain(|node| !node.is_hysteria2() || node.certificate_public_key_sha256.is_some());
        self.nodes = nodes;
        Ok(())
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// The user's route while it is offered, else the server's default, else the
/// first.
fn chosen(state: &State) -> Option<String> {
    let offered = |name: &&String| state.nodes.iter().any(|node| node.name == **name);
    state
        .settings
        .route
        .as_ref()
        .filter(offered)
        .or(state.routing.default_proxy.as_ref().filter(offered))
        .or(state.nodes.first().map(|node| &node.name))
        .cloned()
}

fn copy(error: &ApiError) -> String {
    match error {
        ApiError::Transport { .. } => "连不上 Tono 服务器，请检查网络".to_owned(),
        ApiError::InvalidInput(_) => "请输入正确的邮箱地址".to_owned(),
        ApiError::InvalidOrExpiredCode => "验证码不对或已过期".to_owned(),
        ApiError::Unauthorized => "登录已过期，请重新登录".to_owned(),
        ApiError::PlanInactive(_) => "套餐没有开通或已到期".to_owned(),
        ApiError::DeviceLimit => "登录的设备已满，请先移除一台".to_owned(),
        ApiError::RateLimited { .. } => "操作太频繁，请稍后再试".to_owned(),
        ApiError::ExitIdentityPropagating => "线路正在准备，请一分钟后再试".to_owned(),
        ApiError::Credentials(_) => "系统的密码存储打不开".to_owned(),
        _ => "Tono 服务器暂时有问题，请稍后再试".to_owned(),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::vault::memory::Memory;
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    /// A catalog of the reference nodes, as the account server words it.
    pub fn catalog(revision: i64, home: bool) -> Value {
        let reference: Value = serde_json::from_str(include_str!(
            "../../../../docs/reports/sing-box-evaluation/migration-m0/reference.json"
        ))
        .unwrap();
        let yaml =
            serde_yaml_ng::to_string(&json!({"proxies": reference["input"]["nodes"]})).unwrap();
        let mut catalog = json!({
            "revision": revision,
            "sha256": tono_core::catalog::catalog_digest(&yaml),
            "yaml": yaml,
        });
        if home {
            catalog["routing"] = json!({"homeSocks5": {
                "host": "203.0.113.60", "port": 11080,
                "username": "fixture-user", "password": "fixture-password"}});
        }
        catalog
    }

    /// Answers each request with what `reply` makes of its path and body.
    pub fn server(reply: impl Fn(&str, &str) -> (u16, Value) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut lines = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() < 3 {
                        break;
                    }
                    lines.push(line.to_ascii_lowercase());
                }
                let length = lines
                    .iter()
                    .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let path = lines[0].split(' ').nth(1).unwrap().to_owned();
                let (status, answer) = reply(&path, &String::from_utf8(body).unwrap());
                let answer = answer.to_string();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
            }
        });
        base
    }

    /// A server with one account, whose catalog is `catalog`.
    pub fn one_account(catalog: Arc<Mutex<(u16, Value)>>) -> String {
        server(move |path, body| match path {
            "/api/v1/auth/email/start" => (
                200,
                json!({"challengeId": "c1", "expiresIn": 600, "message": "sent"}),
            ),
            "/api/v1/auth/email/verify" if body.contains("123456") => (
                200,
                json!({"auth": {"accessToken": "a1", "refreshToken": "r1",
                                "user": {"id": "u1", "email": "user@tono.example"}}}),
            ),
            "/api/v1/auth/email/verify" => (
                401,
                json!({"error": {"code": "INVALID_OR_EXPIRED_CODE", "message": "no"}}),
            ),
            "/api/v1/auth/refresh" if body.contains("r1") => {
                (200, json!({"accessToken": "a2", "refreshToken": "r1"}))
            }
            "/api/v1/auth/logout" => (200, json!({"ok": true})),
            "/api/v1/exit-catalog" => catalog.lock().unwrap().clone(),
            _ => (
                401,
                json!({"error": {"code": "UNAUTHORIZED", "message": "no"}}),
            ),
        })
    }

    pub fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("tono-lite-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder
    }

    pub fn account(name: &str, base: &str) -> Account {
        let vault = Memory::default();
        Account::with(folder(name), base, Box::new(vault)).unwrap()
    }

    #[tokio::test]
    async fn signing_in_brings_the_routes_and_signing_out_takes_them_away() {
        let served = Arc::new(Mutex::new((200, catalog(3, true))));
        let account = account("sign-in", &one_account(served));
        assert_eq!(
            account.send_code("nonsense").await.unwrap_err(),
            "请输入正确的邮箱地址"
        );
        account.send_code(" User@Tono.example ").await.unwrap();
        assert!(account.view().awaiting_code);
        assert_eq!(
            account.sign_in("000000").await.unwrap_err(),
            "验证码不对或已过期"
        );
        assert!(!account.signed_in());
        account.sign_in("123456").await.unwrap();
        account.refresh().await.unwrap();

        let view = account.view();
        assert_eq!(view.email.as_deref(), Some("user@tono.example"));
        assert!(!view.awaiting_code && view.routes.len() > 1);
        assert_eq!(view.route.as_ref(), view.routes.first());
        account.choose(&view.routes[1]).unwrap();
        assert!(account.choose("nowhere").is_err());
        assert_eq!(
            account.route().await.ok().unwrap().attempt.chosen,
            view.routes[1]
        );

        let kept = std::fs::read_to_string(&account.settings_file).unwrap();
        assert!(!kept.contains("r1") && !kept.contains("a1"), "{kept}");

        account.sign_out().await.unwrap();
        assert_eq!(account.view(), AccountView::default());
        assert_eq!(account.vault.refresh_token().unwrap(), None);
        assert_eq!(account.route().await.err().unwrap(), "请先登录");
    }

    #[tokio::test]
    async fn an_outage_keeps_the_routes_and_an_ended_session_does_not() {
        let served = Arc::new(Mutex::new((200, catalog(3, true))));
        let account = account("outage", &one_account(Arc::clone(&served)));
        account.send_code("user@tono.example").await.unwrap();
        account.sign_in("123456").await.unwrap();
        account.refresh().await.unwrap();
        account.state().fetched = None;
        assert!(!account.restore(), "read once");

        *served.lock().unwrap() = (500, json!({}));
        assert!(account.route().await.is_ok());
        // An older copy is refused; the newer one stays.
        *served.lock().unwrap() = (200, catalog(2, true));
        assert!(account.refresh().await.is_err());
        assert!(account.route().await.is_ok());

        *served.lock().unwrap() = (401, json!({}));
        assert_eq!(
            account.route().await.err().unwrap(),
            "登录已过期，请重新登录"
        );
        assert!(!account.signed_in() && account.view().routes.is_empty());
    }

    #[tokio::test]
    async fn an_account_without_a_home_line_is_told_so() {
        let served = Arc::new(Mutex::new((200, catalog(3, false))));
        let account = account("no-home", &one_account(served));
        account.send_code("user@tono.example").await.unwrap();
        account.sign_in("123456").await.unwrap();
        assert_eq!(
            account.route().await.err().unwrap(),
            "这个账号还没有开通家宽专线"
        );
    }

    async fn signed_in(name: &str, base: &str, vault: &Memory) -> Account {
        let account = Account::with(folder(name), base, Box::new(vault.clone())).unwrap();
        account.send_code("user@tono.example").await.unwrap();
        account.sign_in("123456").await.unwrap();
        account.refresh().await.unwrap();
        account
    }

    #[tokio::test]
    async fn the_next_start_has_the_routes_before_the_server_answers() {
        let served = Arc::new(Mutex::new((200, catalog(3, true))));
        let (vault, base) = (Memory::default(), one_account(Arc::clone(&served)));
        let account = signed_in("saved", &base, &vault).await;
        account.choose(&account.view().routes[1]).unwrap();
        *served.lock().unwrap() = (500, json!({}));

        let here = account.settings_file.parent().unwrap().to_owned();
        let again = |vault: &Memory| Account::with(here.clone(), &base, Box::new(vault.clone()));
        let next = again(&vault).unwrap();
        assert!(next.view().routes.is_empty(), "opening reads no routes");
        assert!(next.restore() && !next.restore());
        assert_eq!(next.view(), account.view());
        assert!(next.route().await.is_ok(), "no answer needed to connect");

        // Nothing readable is on disk, and it opens in this vault only.
        let sealed = std::fs::read(here.join(saved::FILE)).unwrap();
        let text = String::from_utf8_lossy(&sealed);
        assert!(!text.contains("fixture-password") && !text.contains("proxies"));
        assert!(!again(&Memory::default()).unwrap().restore());

        // Changed, or another account's: as good as none.
        let mut broken = sealed.clone();
        *broken.last_mut().unwrap() ^= 1;
        std::fs::write(here.join(saved::FILE), &broken).unwrap();
        assert!(!again(&vault).unwrap().restore());
        std::fs::write(here.join(saved::FILE), &sealed).unwrap();
        assert!(saved::load(&here.join(saved::FILE), &vault, "b@tono.example").is_none());

        next.sign_out().await.unwrap();
        assert!(!here.join(saved::FILE).exists());
        assert_eq!(vault.cache_key().unwrap(), None);
    }

    /// One node with both its routes, and a second one whose Hysteria 2 route
    /// has no key hash.
    fn both_routes(allowed: bool) -> Value {
        let mut proxies = Vec::new();
        for (name, server, pin) in [("One", "8.8.8.8", true), ("Two", "9.9.9.9", false)] {
            let uuid = "11111111-1111-4111-8111-111111111111";
            proxies.push(
                json!({"name": name, "type": "vless", "server": server, "port": 443,
                "uuid": uuid, "tls": true, "network": "tcp", "servername": "node.example",
                "client-fingerprint": "chrome", "flow": "xtls-rprx-vision",
                "reality-opts": {"public-key": "A".repeat(43), "short-id": "a1b2"}}),
            );
            let mut hy2 = json!({"name": format!("{name} · hy2"), "type": "hysteria2",
                "server": server, "port": 8443, "password": uuid, "sni": "node.example",
                "fingerprint": "ab".repeat(32)});
            if pin {
                hy2["certificate-public-key-sha256"] = json!(format!("{}=", "A".repeat(43)));
            }
            proxies.push(hy2);
        }
        let yaml = json!({"proxies": proxies}).to_string();
        let mut catalog = catalog(9, true);
        catalog["sha256"] = json!(tono_core::catalog::catalog_digest(&yaml));
        catalog["yaml"] = json!(yaml);
        catalog["hy2AutoSwitch"] = json!(allowed);
        catalog
    }

    #[tokio::test]
    async fn a_node_whose_tcp_route_fails_is_dialed_over_hysteria_when_allowed() {
        let served = Arc::new(Mutex::new((200, both_routes(true))));
        let (vault, base) = (Memory::default(), one_account(Arc::clone(&served)));
        let account = signed_in("hy2", &base, &vault).await;
        // The route that could never be dialed is not offered.
        assert_eq!(account.view().routes, ["One", "One · hy2", "Two"]);

        let dial = async || account.route().await.ok().unwrap().attempt;
        for _ in 0..3 {
            assert!(account.counting());
            let attempt = dial().await;
            assert_eq!(attempt.dialed, "One");
            account.note(&attempt, false);
        }
        let over = dial().await;
        assert_eq!(
            (over.chosen.as_str(), over.dialed.as_str()),
            ("One", "One · hy2")
        );
        account.note(&over, true);

        // Remembered over a restart, but used only once the server says so.
        let here = account.settings_file.parent().unwrap().to_owned();
        let next = Account::with(here, &base, Box::new(vault.clone())).unwrap();
        assert_eq!(next.route().await.ok().unwrap().attempt.dialed, "One");
        next.refresh().await.unwrap();
        assert_eq!(next.route().await.ok().unwrap().attempt.dialed, "One · hy2");
        *served.lock().unwrap() = (200, both_routes(false));
        next.refresh().await.unwrap();
        assert_eq!(next.route().await.ok().unwrap().attempt.dialed, "One");
        assert!(!next.counting());
    }
}

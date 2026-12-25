//! Connect, disconnect and status against the helper.

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::{Engine, engine::general_purpose::STANDARD};
use segue_app_core::account::Account;
use segue_app_core::app::App;
use segue_app_core::loopback_proxy;
use segue_app_core::model::View;
use segue_app_core::pipe::{SERVICE_PIPE, Transport};
use segue_app_core::protocol::{Envelope, InstallBundle, Kind};
use segue_client::{Core, Phase};
use tono_core::config::RuntimePorts;
use tono_segue_core::{Mode, SingBoxCore, SingBoxInput};

use crate::{Profile, TUNNEL};

/// Where the helper listens.
pub const SERVICE: &str = if cfg!(windows) {
    r"\\.\pipe\tono-lite-service"
} else {
    "/var/run/tono-lite.sock"
};

fn transport() -> Transport {
    Transport::Endpoints {
        service: SERVICE.to_owned(),
        // This prototype has no separate release service.
        release: format!("{SERVICE}-release"),
    }
}

pub struct Session {
    app: Arc<App>,
    profile: PathBuf,
    /// The physical interface of the last connect. While the tunnel is up
    /// the default route is the tunnel's.
    interface: Mutex<Option<String>>,
}

impl Session {
    pub fn new(profile: PathBuf) -> Self {
        Self {
            app: Arc::new(App::with_env(
                transport(),
                loopback_proxy::from_env(),
                Account::unconfigured(),
            )),
            profile,
            interface: Mutex::new(None),
        }
    }

    pub fn view(&self) -> View {
        self.app.view()
    }

    pub async fn refresh(&self) -> View {
        self.app.refresh().await
    }

    /// One long status read; see `App::wait_status`.
    pub async fn wait(&self, since: &str) -> (View, Option<String>) {
        self.app.wait_status(since).await
    }

    /// Installs a fresh plan, then arms. A refused plan arms nothing.
    pub async fn connect(&self) -> Result<View, String> {
        let document = self.plan()?;
        let request = Envelope::install_bundle(&InstallBundle {
            schema_version: 1,
            kernel_config_json: document,
            // Segue's signed policy and ticket. The helper checks the
            // document against tono-core's compiled contract instead.
            policy_bundle_json: String::new(),
            device_ticket: String::new(),
            ai_lock_extra_text: String::new(),
        });
        let reply = transport()
            .transact(SERVICE_PIPE, &request.encode())
            .await
            .map_err(|_| "后台服务没有回应".to_owned())?;
        let reply = Envelope::decode(&reply).map_err(|_| "后台服务回应无效".to_owned())?;
        if reply.kind != Kind::Status {
            let code = reply.error.map(|e| e.code).unwrap_or_default();
            return Err(format!("后台服务拒绝了配置（{code}）"));
        }
        Ok(self.app.connect().await)
    }

    pub async fn disconnect(&self) -> View {
        self.app.disconnect().await
    }

    fn plan(&self) -> Result<String, String> {
        let profile = Profile::load(&self.profile).map_err(|e| e.to_string())?;
        let interface = self.physical_interface()?;
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|_| "系统随机数不可用".to_owned())?;
        let input = SingBoxInput {
            mode: Mode::AiHome { interface },
            nodes: profile.nodes,
            selected: profile.selected,
            routing: profile.routing,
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
        let current = netdev::get_default_interface().ok().map(|interface| {
            // sing-box binds by the connection name on Windows, by the BSD
            // name on macOS.
            match interface.friendly_name {
                Some(name) if cfg!(windows) => name,
                _ => interface.name,
            }
        });
        if let Some(name) = current.filter(|name| name != TUNNEL) {
            *last = Some(name);
        }
        last.clone().ok_or_else(|| "没有找到可用的网络".to_owned())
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
    use serde_json::{Value, json};

    fn session(name: &str, text: &str) -> Session {
        let path = std::env::temp_dir().join(format!("tono-lite-{name}-{}", std::process::id()));
        std::fs::write(&path, text).unwrap();
        let session = Session::new(path);
        // A CI sandbox may have no default route.
        *session.interface.lock().unwrap() = Some("Ethernet 7".to_owned());
        session
    }

    fn profile() -> Value {
        let reference: Value = serde_json::from_str(include_str!(
            "../../../../docs/reports/sing-box-evaluation/migration-m0/reference.json"
        ))
        .unwrap();
        json!({
            "nodes": reference["input"]["nodes"],
            "selected": "Fixture Beta",
            "home_socks5": {"host": "203.0.113.60", "port": 11080,
                            "username": "fixture-user", "password": "fixture-password"},
        })
    }

    #[test]
    fn a_profile_compiles_to_the_admitted_ai_home_document() {
        let session = session("good", &profile().to_string());
        let first: Value = serde_json::from_str(&session.plan().unwrap()).unwrap();
        assert_eq!(
            tono_core::three_tier::admit_ai_home_runtime(&first),
            Ok(true)
        );
        let second: Value = serde_json::from_str(&session.plan().unwrap()).unwrap();
        let secret = |v: &Value| v["experimental"]["clash_api"]["secret"].clone();
        assert_ne!(secret(&first), secret(&second), "a secret is never reused");
    }

    #[test]
    fn a_profile_without_a_home_is_refused() {
        let mut bad = profile();
        bad.as_object_mut().unwrap().remove("home_socks5");
        let session = session("bad", &bad.to_string());
        assert_eq!(session.plan().unwrap_err(), "配置文件内容不对");
    }
}

//! sing-box as a core for Segue's shared client.
//!
//! `segue-client` owns the connect state machine and asks a [`Core`] for the
//! config to run. [`SingBoxCore`] answers with the document the existing
//! `tono-core` compiler emits, unchanged. Node admission, the refusal rules
//! and the document digest therefore stay Tono's.
//!
//! This crate proves the two fit. No app, service or installer links it.

#![forbid(unsafe_code)]

use segue_client::{Core, Egress, EgressTransport, KernelPlan, PrepareError};
use tono_core::{
    CatalogRouting,
    config::RuntimePorts,
    node::ValidatedNode,
    sing_box::{
        OwnedSingBoxRuntime, RuntimeInput, SingBoxError, Transport, build_ai_home_runtime,
        build_runtime, build_three_tier_runtime,
    },
};

/// Which of Tono's graphs to compile. The owned graphs bind their DIRECT
/// outbound to a physical interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Stable,
    ThreeTier { interface: String },
    AiHome { interface: String },
}

/// Everything one document depends on. It holds node credentials and the
/// controller secret, so it has no `Debug`.
#[derive(Clone)]
pub struct SingBoxInput {
    pub mode: Mode,
    pub nodes: Vec<ValidatedNode>,
    pub selected: String,
    pub routing: CatalogRouting,
    pub controller_secret: String,
    /// A platform name `tono-core` compiles for, such as `windows-amd64-v2`.
    pub platform: &'static str,
    pub ports: RuntimePorts,
    pub fake_ip_slot: usize,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SingBoxCore;

impl SingBoxCore {
    /// The compiled runtime. A shell needs it beside the plan for the nodes
    /// sing-box cannot run, which the user has to be told about, and for the
    /// DIRECT endpoints, which are not exits.
    pub fn compile(&self, input: &SingBoxInput) -> Result<OwnedSingBoxRuntime, SingBoxError> {
        let runtime = RuntimeInput {
            nodes: &input.nodes,
            selected: &input.selected,
            controller_secret: &input.controller_secret,
            direct_plan: None,
            routing: &input.routing,
            platform: input.platform,
            ports: input.ports,
            required_capabilities: &[],
            home_process_names: &[],
            home_process_path_regexes: &[],
            direct_process_names: &[],
            fake_ip_slot: input.fake_ip_slot,
        };
        match &input.mode {
            Mode::Stable => build_runtime(runtime),
            Mode::ThreeTier { interface } => build_three_tier_runtime(runtime, interface),
            Mode::AiHome { interface } => build_ai_home_runtime(runtime, interface),
        }
    }
}

impl Core for SingBoxCore {
    type Input = SingBoxInput;

    fn plan(&self, input: &SingBoxInput) -> Result<KernelPlan, PrepareError> {
        let runtime = self
            .compile(input)
            .map_err(|error| PrepareError::Core(code(error)))?;
        let egress = runtime
            .dial_endpoints()
            .iter()
            .map(|endpoint| Egress {
                ip: endpoint.host.to_string(),
                port: endpoint.port,
                transport: match endpoint.transport {
                    Transport::Tcp => EgressTransport::Tcp,
                    Transport::Udp => EgressTransport::Udp,
                },
            })
            .collect();
        // sing-box reads one document. Policy, ticket and fake-IP state files
        // belong to segue-kernel.
        Ok(KernelPlan::new(runtime.runtime_json().to_owned(), Vec::new()).with_egress(egress))
    }
}

/// The text `SingBoxError` already displays, as the fixed code a plan error
/// carries.
fn code(error: SingBoxError) -> &'static str {
    match error {
        SingBoxError::UntrustedSnapshot => "TONO_SINGBOX_UNTRUSTED_SNAPSHOT",
        SingBoxError::UnsupportedPolicy => "TONO_SINGBOX_UNSUPPORTED_POLICY",
        SingBoxError::UnsupportedHomeRoute => "TONO_SINGBOX_UNSUPPORTED_HOME_ROUTE",
        SingBoxError::UnsupportedTransport => "TONO_SINGBOX_UNSUPPORTED_TRANSPORT",
        SingBoxError::InvalidNode => "TONO_SINGBOX_INVALID_NODE",
        SingBoxError::UnsupportedFingerprint => "TONO_SINGBOX_UNSUPPORTED_FINGERPRINT",
        SingBoxError::InvalidControl => "TONO_SINGBOX_INVALID_CONTROL",
        SingBoxError::UnsupportedCertificatePin => "TONO_SINGBOX_UNSUPPORTED_CERTIFICATE_PIN",
    }
}

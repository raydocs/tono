//! Compile the sing-box document before StartClash arms WFP.
//!
//! sing-box is the only core. A missing or unauthenticated image, or a Service that cannot
//! run sing-box, refuses the connect with its reason. Nothing else is started instead.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tono_core::{
    CatalogRouting,
    config::{self, RuntimePorts},
    node::ValidatedNode,
    sing_box::{
        CoreAdmission, RuntimeInput, SingBoxBinaryProof, admit_core, build_runtime, prove_sing_box_binary,
        sing_box_pin_from_env_or_file,
    },
};
use tono_service_protocol::ProtocolInfo;

use super::failure::StageFailure;
use crate::tono::state::TonoState;

/// The App's proof of the bundled sing-box image for one start. It only admits the start:
/// the Service hashes the image and checks its signature again inside StartClash.
pub(super) struct SingBoxImage {
    binary: PathBuf,
    proof: SingBoxBinaryProof,
}

/// A whole-file SHA-256 of a ~35 MB image, so it is measured on a blocking thread. A worker
/// that panicked or was cancelled authenticated nothing. The read itself has no deadline of
/// its own, as before; the connect transaction's does apply.
pub(super) async fn prove_sing_box_image(core_path: &Path) -> SingBoxImage {
    let binary = sing_box_binary(core_path);
    let measured = binary.clone();
    let proof = tokio::task::spawn_blocking(move || {
        let pin = sing_box_pin_from_env_or_file(&measured.with_file_name("sing-box-sha256.txt"));
        prove_sing_box_binary(&measured, pin.as_deref())
    })
    .await
    .unwrap_or(SingBoxBinaryProof::AuthenticationFailed);
    SingBoxImage { binary, proof }
}

pub(super) struct PreparedCore {
    pub document: String,
    pub core_path: PathBuf,
}

pub(super) async fn prepare_owned_core(
    state: &Arc<TonoState>,
    nodes: &[ValidatedNode],
    selected: &str,
    routing: Option<&CatalogRouting>,
    secret: &str,
    ports: RuntimePorts,
    core_path: &Path,
    image: Option<SingBoxImage>,
    owned_graph: Option<(tono_core::three_tier::Variant, &str)>,
) -> Result<PreparedCore, StageFailure> {
    // A proof taken ahead of this stage counts only for the image this start will run.
    let SingBoxImage { binary, proof } = match image {
        Some(image) if image.binary == sing_box_binary(core_path) => image,
        _ => prove_sing_box_image(core_path).await,
    };
    let service_probe = probe_service_sing_box().await;
    let service_can_run = matches!(service_probe, ServiceSingBoxProbe::Supported { .. });
    let service_supports_ai_home = matches!(
        service_probe,
        ServiceSingBoxProbe::Supported { ai_home: true, .. }
    );
    let service_supports_unicode_interface = matches!(
        service_probe,
        ServiceSingBoxProbe::Supported { unicode_interface: true, .. }
    );
    match admit_core(proof, service_can_run) {
        CoreAdmission::Run => {}
        CoreAdmission::ImageMissing => return Err(StageFailure::error(IMAGE_MISSING_MESSAGE)),
        CoreAdmission::ImageUnauthenticated => {
            return Err(StageFailure::error(IMAGE_UNAUTHENTICATED_MESSAGE));
        }
        CoreAdmission::ServiceRefusesSingBox => {
            return Err(StageFailure::error(service_refusal_message(&service_probe)));
        }
    }
    if let Some((variant, interface)) = owned_graph {
        let mode_label = match variant {
            tono_core::three_tier::Variant::ThreeTier => "three-tier",
            tono_core::three_tier::Variant::AiHome => "AI Home",
        };
        if matches!(variant, tono_core::three_tier::Variant::AiHome) && !service_supports_ai_home {
            return Err(StageFailure::error(ai_home_service_refusal_message(
                &service_probe,
            )));
        }
        // A revision-24 Service (an update whose Service swap waits for a reboot) still refuses
        // a localized alias as an invalid binding; say so before StartClash arms anything.
        if interface_needs_unicode_service(interface) && !service_supports_unicode_interface {
            return Err(StageFailure::error(unicode_interface_service_refusal_message(
                mode_label,
                &service_probe,
            )));
        }
        let routing = routing.cloned().unwrap_or_default();
        let input = RuntimeInput {
            nodes,
            selected,
            controller_secret: secret,
            direct_plan: None,
            routing: &routing,
            platform: "windows-amd64-v2",
            ports,
            required_capabilities: &[],
            home_process_names: &[],
            home_process_path_regexes: &[],
            direct_process_names: &[],
            fake_ip_slot: next_fake_ip_slot(state),
        };
        let runtime = match variant {
            tono_core::three_tier::Variant::ThreeTier => {
                tono_core::sing_box::build_three_tier_runtime(input, interface)
            }
            tono_core::three_tier::Variant::AiHome => {
                tono_core::sing_box::build_ai_home_runtime(input, interface)
            }
        }
        .map_err(|error| StageFailure::error(error.to_string()))?;
        return Ok(PreparedCore {
            document: runtime.runtime_json().to_owned(),
            core_path: binary,
        });
    }
    compile_sing_box(
        nodes,
        selected,
        routing,
        secret,
        ports,
        None,
        next_fake_ip_slot(state),
        binary,
    )
}

pub(super) fn sing_box_runtime_document(
    nodes: &[ValidatedNode],
    selected: &str,
    routing: &CatalogRouting,
    secret: &str,
    ports: RuntimePorts,
    plan: Option<&tono_core::config::DirectPlan>,
    fake_ip_slot: usize,
) -> Result<String, String> {
    let home_names: Vec<String> = config::HOME_PROCESS_NAMES
        .iter()
        .copied()
        .map(str::to_string)
        .collect();
    let home_paths = config::home_process_path_regexes();
    let direct_names: Vec<String> = config::REVIEWED_DIRECT_PROCESS_NAMES
        .iter()
        .copied()
        .map(str::to_string)
        .collect();
    let input = RuntimeInput {
        nodes,
        selected,
        controller_secret: secret,
        direct_plan: plan,
        routing,
        platform: "windows-amd64-v2",
        ports,
        required_capabilities: &[],
        home_process_names: &home_names,
        home_process_path_regexes: &home_paths,
        direct_process_names: &direct_names,
        fake_ip_slot,
    };
    build_runtime(input)
        .map(|runtime| runtime.runtime_json().to_string())
        .map_err(|error| error.to_string())
}

/// #1258: every document composed for a start takes the next fake-IP slot, so an address an
/// app cached from an earlier sing-box process is refused instead of reaching the name the
/// new process hands it first. The count is the next document's slot, kept in the Tono data
/// directory: a relaunched App carries on from the documents the previous one composed.
pub(super) fn next_fake_ip_slot(state: &TonoState) -> usize {
    advance_fake_ip_slot(&mut state.fake_ip_slot.lock(), &state.fake_ip_slot_file)
}

fn advance_fake_ip_slot(next: &mut Option<usize>, file: &Path) -> usize {
    let clock = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_micros() as usize)
    };
    let slot = next.unwrap_or_else(|| stored_fake_ip_slot(file).unwrap_or_else(clock));
    let saved = std::fs::write(file, slot.wrapping_add(1).to_string()).is_ok();
    // A stored count that cannot be saved would be read back unchanged by every launch, each
    // one starting on the slot the last process may still run on. The clock at least varies.
    let slot = if next.is_none() && !saved { clock() } else { slot };
    *next = Some(slot.wrapping_add(1));
    slot
}

fn stored_fake_ip_slot(file: &Path) -> Option<usize> {
    use std::io::Read as _;
    let mut text = String::new();
    std::fs::File::open(file)
        .ok()?
        .take(32)
        .read_to_string(&mut text)
        .ok()?;
    text.trim().parse().ok()
}

#[allow(clippy::too_many_arguments, reason = "one sing-box document")]
fn compile_sing_box(
    nodes: &[ValidatedNode],
    selected: &str,
    routing: Option<&CatalogRouting>,
    secret: &str,
    ports: RuntimePorts,
    plan: Option<&tono_core::config::DirectPlan>,
    fake_ip_slot: usize,
    binary: PathBuf,
) -> Result<PreparedCore, StageFailure> {
    let routing_owned = routing.cloned().unwrap_or_default();
    let document = sing_box_runtime_document(
        nodes,
        selected,
        &routing_owned,
        secret,
        ports,
        plan,
        fake_ip_slot,
    )
    .map_err(StageFailure::error)?;
    Ok(PreparedCore {
        document,
        core_path: binary,
    })
}

/// No "connect" wording: `stamp_connect_failure` reads that as a TCP failure of the exit.
const IMAGE_MISSING_MESSAGE: &str = "the sing-box program file is missing from the Tono installation; reinstall Tono";
const IMAGE_UNAUTHENTICATED_MESSAGE: &str =
    "the sing-box program file failed its integrity check; reinstall Tono";

/// The bundled image sits beside the path the Service reports for its core directory.
fn sing_box_binary(core_path: &Path) -> PathBuf {
    let extension = if cfg!(windows) { ".exe" } else { "" };
    core_path.with_file_name(format!("sing-box{extension}"))
}

/// What the version probe proved about running sing-box. Only an answered,
/// parsed protocol below the sing-box revision is an old Service; a failed or
/// unparsed probe proves nothing and must not send the user to reinstall.
#[derive(Debug)]
enum ServiceSingBoxProbe {
    Supported { ai_home: bool, unicode_interface: bool },
    TooOld,
    Unconfirmed(String),
}

async fn probe_service_sing_box() -> ServiceSingBoxProbe {
    match tono_service_protocol::get_version().await {
        Ok(response) if response.code == 0 => match response.data.as_ref() {
            Some(info) if info.supports_sing_box_core() => ServiceSingBoxProbe::Supported {
                ai_home: info.supports_ai_home(),
                unicode_interface: info.supports_unicode_physical_interface(),
            },
            Some(_) => ServiceSingBoxProbe::TooOld,
            None => ServiceSingBoxProbe::Unconfirmed("version probe returned no protocol".into()),
        },
        Ok(response) => ServiceSingBoxProbe::Unconfirmed(format!(
            "version probe returned {}: {}",
            response.code, response.message
        )),
        Err(error) => ServiceSingBoxProbe::Unconfirmed(format!("{error:#}")),
    }
}

/// Both refusals fail before StartClash, so neither arms or swaps anything.
fn service_refusal_message(probe: &ServiceSingBoxProbe) -> String {
    match probe {
        ServiceSingBoxProbe::Unconfirmed(detail) => format!(
            "could not confirm that the Tono Service can run sing-box ({detail}); try connecting again"
        ),
        ServiceSingBoxProbe::Supported { .. } | ServiceSingBoxProbe::TooOld => {
            "this Tono Service cannot run sing-box; install the current service before connecting"
                .to_string()
        }
    }
}

fn ai_home_service_refusal_message(probe: &ServiceSingBoxProbe) -> String {
    match probe {
        ServiceSingBoxProbe::Unconfirmed(detail) => format!(
            "could not confirm that the Tono Service supports AI Home ({detail}); try connecting again"
        ),
        ServiceSingBoxProbe::Supported { .. } | ServiceSingBoxProbe::TooOld => {
            "this Tono Service cannot run AI Home; install the current service before connecting"
                .to_string()
        }
    }
}

/// The alias grammar a revision-24 Service still enforces for owned graphs.
fn interface_needs_unicode_service(interface: &str) -> bool {
    interface.len() > 128
        || !interface
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " -_.{}".contains(c))
}

fn unicode_interface_service_refusal_message(mode_label: &str, probe: &ServiceSingBoxProbe) -> String {
    match probe {
        ServiceSingBoxProbe::Unconfirmed(detail) => format!(
            "could not confirm that the Tono Service supports this network adapter name ({detail}); try connecting again"
        ),
        ServiceSingBoxProbe::Supported { .. } | ServiceSingBoxProbe::TooOld => format!(
            "{}: this Tono Service cannot run {mode_label} on this network adapter name; install the current service before connecting",
            super::failure::SERVICE_TOO_OLD_PREFIX
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        IMAGE_MISSING_MESSAGE, IMAGE_UNAUTHENTICATED_MESSAGE, ServiceSingBoxProbe, advance_fake_ip_slot, ai_home_service_refusal_message,
        interface_needs_unicode_service, service_refusal_message,
        unicode_interface_service_refusal_message,
    };

    #[test]
    fn a_failed_version_probe_is_retryable_not_an_old_service() {
        let transient =
            service_refusal_message(&ServiceSingBoxProbe::Unconfirmed("pipe busy".to_string()));
        assert!(transient.contains("try connecting again"));
        assert!(!transient.contains("install the current service"));
        assert!(
            service_refusal_message(&ServiceSingBoxProbe::TooOld)
                .contains("install the current service")
        );
        assert!(
            ai_home_service_refusal_message(&ServiceSingBoxProbe::Unconfirmed(
                "pipe busy".to_string()
            ))
            .contains("try connecting again")
        );
        assert!(
            ai_home_service_refusal_message(&ServiceSingBoxProbe::Supported {
                ai_home: false,
                unicode_interface: false,
            })
            .contains("cannot run AI Home")
        );
    }

    /// A broken installation is not a network fault of the exit, and must not be reported as one.
    #[test]
    fn a_refused_image_is_not_stamped_as_a_network_failure() {
        for message in [IMAGE_MISSING_MESSAGE, IMAGE_UNAUTHENTICATED_MESSAGE] {
            assert_eq!(
                tono_core::customer_failure::classify_connect_text(message),
                tono_core::customer_failure::CustomerFailureCode::UnknownClassified
            );
        }
    }

    /// A revision-24 Service refuses `以太网` as an invalid binding; the App says why first.
    #[test]
    fn a_localized_adapter_needs_a_revision_25_service() {
        assert!(interface_needs_unicode_service("以太网"));
        assert!(interface_needs_unicode_service("Ethernet (Realtek)"));
        assert!(!interface_needs_unicode_service("WLAN"));
        assert!(!interface_needs_unicode_service("Ethernet 7"));
        let old = unicode_interface_service_refusal_message(
            "AI Home",
            &ServiceSingBoxProbe::Supported { ai_home: true, unicode_interface: false },
        );
        assert!(old.starts_with(super::super::failure::SERVICE_TOO_OLD_PREFIX));
        assert!(old.contains("install the current service") && old.contains("AI Home"));
        let stamped = tono_core::stamp_connect_failure(&old);
        assert!(stamped.starts_with(super::super::failure::SERVICE_TOO_OLD_PREFIX));
        assert!(!stamped.contains("TONO_CONNECT_TCP"));
        assert!(
            unicode_interface_service_refusal_message(
                "AI Home",
                &ServiceSingBoxProbe::Unconfirmed("pipe busy".to_string()),
            )
            .contains("try connecting again")
        );
    }

    /// #1258: a relaunched App finds the sing-box process the previous one started. Its first
    /// document must take the slot after that process's, not an unrelated one.
    #[test]
    fn a_relaunched_app_takes_the_fake_ip_slot_after_the_last_one() {
        let file = std::env::temp_dir().join(format!(
            "tono-fake-ip-slot-test-{}",
            std::process::id()
        ));
        std::fs::write(&file, "41").unwrap();
        let before_relaunch = advance_fake_ip_slot(&mut None, &file);
        let after_relaunch = advance_fake_ip_slot(&mut None, &file);
        let _ = std::fs::remove_file(&file);
        assert_eq!((before_relaunch, after_relaunch), (41, 42));
    }

    /// #1258: a count that can be read but not saved would be read back unchanged by every
    /// launch, and each one would start on the slot the last process still runs on.
    #[test]
    fn a_slot_count_that_cannot_be_saved_is_not_used() {
        let file = std::env::temp_dir().join(format!(
            "tono-fake-ip-slot-read-only-test-{}",
            std::process::id()
        ));
        std::fs::write(&file, "41").unwrap();
        let mut permissions = std::fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&file, permissions.clone()).unwrap();
        let slot = advance_fake_ip_slot(&mut None, &file);
        #[allow(clippy::permissions_set_readonly_false, reason = "a temp file the test removes")]
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(&file, permissions);
        let _ = std::fs::remove_file(&file);
        assert_ne!(slot, 41);
    }
}

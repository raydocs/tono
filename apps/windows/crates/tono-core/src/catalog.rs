//! Exit catalog contract.
//!
//! Validation order, all mandatory: revision >= 0 and YAML <= 1 MiB; SHA-256
//! digest matches (base64url, no padding); YAML parses and every node passes
//! admission with at most 200 nodes; an empty catalog is accepted only as
//! the literal `proxies: []`. [`CatalogTracker`] enforces revision
//! monotonicity at install time to defeat concurrent reordering.
//! [`CatalogCache`] persists only fully verified catalogs, writes them
//! atomically, and re-checks file safety before every read.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use thiserror::Error;

use crate::node::{NodeRejection, ValidatedNode, admit_nodes};

/// Maximum accepted catalog YAML size (§3).
pub const MAX_CATALOG_YAML_BYTES: usize = 1024 * 1024;
/// Maximum accepted on-disk cache size (§3).
pub const MAX_CACHE_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Cache file name inside the app data dir (§3).
pub const CACHE_FILE_NAME: &str = "managed-exit-catalog.json";

/// Commit a default selection only when it cannot mislabel an active runtime.
/// Returns the applied name so the caller can persist it after the state change.
pub fn apply_default_selection(
    status: &crate::connection::ConnectionStatus,
    selected: &mut Option<String>,
    requires_choice: &mut bool,
    replacement: String,
) -> Option<String> {
    if status.is_connected || status.is_connecting || status.is_disconnecting {
        return None;
    }
    *selected = Some(replacement.clone());
    *requires_choice = false;
    Some(replacement)
}

/// Wire shape of `GET exit-catalog` (§3). `updatedAt` is optional.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExitCatalogResponse {
    pub revision: i64,
    pub yaml: String,
    pub sha256: String,
    #[serde(rename = "updatedAt", default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    /// Optional split-routing directives; absent for unbound users. Rides the
    /// same cache file and revision monotonicity as the rest of the verified
    /// response, but is NOT covered by the YAML digest — every name is
    /// re-checked against the admitted node set before use
    /// ([`sanitize_routing`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<CatalogRouting>,
    /// Freshness digest of `routing` ([`routing_digest`] / [`routing_digest_v2`]), served only on
    /// the per-account view. A routing-only rotation (rebind, unbind, SOCKS5/homeTunnel
    /// credential change) moves neither `revision` nor `sha256`, so this is the third component
    /// of the install key. When present it must match the served routing.
    #[serde(rename = "routingSha256", default, skip_serializing_if = "Option::is_none")]
    pub routing_sha256: Option<String>,
    /// Version of `routingSha256` (`None` or `Some(1)` = v1 3-field recipe, `Some(2)` = v2
    /// 8-segment RFC §3.4 recipe covering `homeTunnel`).
    #[serde(rename = "routingDigestVersion", default, skip_serializing_if = "Option::is_none")]
    pub routing_digest_version: Option<u8>,
    /// A18 per-account permission for the same-node hy2 auto-switch
    /// ([`crate::hy2_switch`]). Missing is `false`. Outside `sha256` and
    /// `routingSha256`, so it is read from every 200, including an unchanged
    /// install. A cached copy never turns the switch on.
    #[serde(rename = "hy2AutoSwitch", default, skip_serializing_if = "std::ops::Not::not")]
    pub hy2_auto_switch: bool,
}

/// Split-routing directives from `GET exit-catalog`: `homeProxy` names the
/// user's bound home-broadband node (Claude traffic exits there),
/// `defaultProxy` the admin-designated fallback exit, `homeSocks5` the legacy
/// client-dialed residential SOCKS5 upstream, and `homeTunnel` the node-side
/// residential `h:` VLESS directive (`homeTunnel` > `homeSocks5` > `homeProxy`
/// precedence in [`sanitize_routing`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogRouting {
    #[serde(rename = "homeProxy", default, skip_serializing_if = "Option::is_none")]
    pub home_proxy: Option<String>,
    #[serde(rename = "defaultProxy", default, skip_serializing_if = "Option::is_none")]
    pub default_proxy: Option<String>,
    #[serde(rename = "homeSocks5", default, skip_serializing_if = "Option::is_none")]
    pub home_socks5: Option<CatalogHomeSocks5>,
    #[serde(rename = "homeTunnel", default, skip_serializing_if = "Option::is_none")]
    pub home_tunnel: Option<CatalogHomeTunnel>,
}

impl CatalogRouting {
    /// Whether this routing document carries a managed residential home hop (`homeTunnel` or `homeSocks5`).
    pub fn has_residential_home(&self) -> bool {
        self.home_tunnel.is_some() || self.home_socks5.is_some()
    }
}

/// A cloud-assigned residential SOCKS5 upstream. The client dials it through
/// the user's selected VPS node (mihomo `dialer-proxy`), so it never joins
/// the TUN route exclusions or the WFP permit set.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogHomeSocks5 {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

/// A node-side residential egress directive (`X-Tono-Accept: ..., node-home`).
/// Never carries residential SOCKS5 secrets; pairs a device-scoped `h:` VLESS
/// UUID with the acknowledged catalog VLESS exit base names holding that user's
/// residential outbound generation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogHomeTunnel {
    #[serde(rename = "homeExitId")]
    pub home_exit_id: String,
    #[serde(rename = "clientUuid")]
    pub client_uuid: String,
    #[serde(rename = "exitBaseNames")]
    pub exit_base_names: Vec<String>,
}

/// Maximum accepted length (in chars) of a routing proxy name.
pub const MAX_ROUTING_NAME_CHARS: usize = 200;
/// Maximum accepted length (in bytes) of a socks5 host or credential field.
pub const MAX_SOCKS5_FIELD_BYTES: usize = 255;

/// Keep only the routing fields that name an admitted node. A field that is
/// empty, over [`MAX_ROUTING_NAME_CHARS`] chars, or matches no node is
/// dropped and reported in the second return value so the caller can log a
/// warning. This projection is not admission: `validate_catalog` first rejects
/// unusable declared home hops. Returns `None`
/// when nothing survives.
pub fn sanitize_routing(
    routing: &CatalogRouting,
    nodes: &[ValidatedNode],
) -> (Option<CatalogRouting>, Vec<String>) {
    fn keep(name: &Option<String>, nodes: &[ValidatedNode], dropped: &mut Vec<String>) -> Option<String> {
        let name = name.as_ref()?;
        // Node names are trimmed at admission, so an exact match against the
        // admitted set is the whole safety check; anything else is dropped
        // rather than silently normalized into a match.
        if name.is_empty()
            || name.chars().count() > MAX_ROUTING_NAME_CHARS
            || !nodes.iter().any(|node| &node.name == name)
        {
            dropped.push(name.clone());
            return None;
        }
        Some(name.clone())
    }
    let mut dropped = Vec::new();
    let home_tunnel = keep_home_tunnel(&routing.home_tunnel, nodes, &mut dropped);
    // Precedence: `homeTunnel` > `homeSocks5` > `homeProxy` so an ambiguous
    // hand-edited document degrades to a single residential home target.
    let home_socks5 = if home_tunnel.is_some() {
        None
    } else {
        keep_socks5(&routing.home_socks5, &mut dropped)
    };
    let home_proxy = if home_tunnel.is_some() || home_socks5.is_some() {
        None
    } else {
        keep(&routing.home_proxy, nodes, &mut dropped)
    };
    let default_proxy = keep(&routing.default_proxy, nodes, &mut dropped);
    let sanitized = (home_proxy.is_some()
        || default_proxy.is_some()
        || home_socks5.is_some()
        || home_tunnel.is_some())
    .then_some(CatalogRouting {
        home_proxy,
        default_proxy,
        home_socks5,
        home_tunnel,
    });
    (sanitized, dropped)
}

fn keep_home_tunnel(
    tunnel: &Option<CatalogHomeTunnel>,
    nodes: &[ValidatedNode],
    dropped: &mut Vec<String>,
) -> Option<CatalogHomeTunnel> {
    let tunnel = tunnel.as_ref()?;
    let id_ok = !tunnel.home_exit_id.is_empty()
        && tunnel.home_exit_id.len() <= 128
        && !tunnel.home_exit_id.bytes().any(|b| b < 0x20 || b == 0x7F);
    let uuid_bytes = tunnel.client_uuid.as_bytes();
    let uuid_ok = uuid_bytes.len() == 36
        && uuid_bytes[8] == b'-'
        && uuid_bytes[13] == b'-'
        && uuid_bytes[18] == b'-'
        && uuid_bytes[23] == b'-'
        && uuid::Uuid::parse_str(&tunnel.client_uuid).is_ok()
        && !nodes
            .iter()
            .any(|node| !node.is_hysteria2() && node.uuid.eq_ignore_ascii_case(&tunnel.client_uuid));
    let mut unique_bases = Vec::with_capacity(tunnel.exit_base_names.len());
    let mut seen_bases = std::collections::HashSet::with_capacity(tunnel.exit_base_names.len());
    let mut bases_ok = !tunnel.exit_base_names.is_empty();
    for base in &tunnel.exit_base_names {
        let valid_base = !base.is_empty()
            && base.chars().count() <= MAX_ROUTING_NAME_CHARS
            && format!("{}{}", crate::config::HOME_TUNNEL_OUTBOUND_PREFIX, base)
                != crate::config::HOME_SOCKS5_OUTBOUND_NAME
            && !base.bytes().any(|b| b < 0x20 || b == 0x7F || b == b',')
            && nodes
                .iter()
                .any(|node| !node.is_hysteria2() && &node.name == base);
        if !valid_base {
            bases_ok = false;
            break;
        }
        if seen_bases.insert(base.as_str()) {
            unique_bases.push(base.clone());
        }
    }
    if !id_ok || !uuid_ok || !bases_ok {
        let marker = if id_ok {
            tunnel.home_exit_id.clone()
        } else {
            "homeTunnel".to_string()
        };
        dropped.push(marker);
        return None;
    }
    Some(CatalogHomeTunnel {
        home_exit_id: tunnel.home_exit_id.clone(),
        client_uuid: tunnel.client_uuid.clone(),
        exit_base_names: unique_bases,
    })
}

/// The residential upstream is a public address dialed through the tunnel,
/// so the check is deliberately a narrow host grammar (IPv4 literal or
/// hostname characters) plus length bounds — not the public-IP admission a
/// catalog node faces. Credentials are only checked for shape; their content
/// is never logged (the dropped marker carries `host:port` only).
fn keep_socks5(
    socks5: &Option<CatalogHomeSocks5>,
    dropped: &mut Vec<String>,
) -> Option<CatalogHomeSocks5> {
    let socks5 = socks5.as_ref()?;
    let host_ok = !socks5.host.is_empty()
        && socks5.host.len() <= 253
        && !socks5.host.starts_with('.')
        && !socks5.host.ends_with('.')
        && !socks5.host.contains("..")
        && socks5
            .host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-');
    let field_ok = |value: &str| !value.is_empty() && value.len() <= MAX_SOCKS5_FIELD_BYTES;
    if !host_ok
        || socks5.port == 0
        || !field_ok(&socks5.username)
        || !field_ok(&socks5.password)
    {
        dropped.push(format!("{}:{}", socks5.host, socks5.port));
        return None;
    }
    Some(socks5.clone())
}

/// A declared home hop is an egress requirement, unlike a default selection
/// hint. Reject it before cache/tracker mutation rather than accepting the
/// sanitizer's lossy projection as an ordinary cloud-only catalog.
pub(crate) fn validate_residential_routing(
    routing: &CatalogRouting,
    nodes: &[ValidatedNode],
) -> Result<(), CatalogError> {
    if routing.home_tunnel.is_some() {
        if keep_home_tunnel(&routing.home_tunnel, nodes, &mut Vec::new()).is_none() {
            return Err(CatalogError::InvalidResponse);
        }
        if routing.home_socks5.is_some()
            && keep_socks5(&routing.home_socks5, &mut Vec::new()).is_none()
        {
            return Err(CatalogError::InvalidResponse);
        }
    } else if routing.home_socks5.is_some() {
        if keep_socks5(&routing.home_socks5, &mut Vec::new()).is_none() {
            return Err(CatalogError::InvalidResponse);
        }
    } else if let Some(name) = &routing.home_proxy
        && (name.is_empty() || name.chars().count() > MAX_ROUTING_NAME_CHARS
            || !nodes.iter().any(|node| &node.name == name))
        {
            return Err(CatalogError::InvalidResponse);
        }
    Ok(())
}

/// SHA-256 of the YAML's UTF-8 bytes, base64url **without padding** (§3).
pub fn catalog_digest(yaml: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(yaml.as_bytes()))
}

/// Freshness digest of the routing document, the control plane's
/// `routingSha256` v1 recipe: home proxy, default proxy and the home SOCKS5
/// (`host`, `port`, `username`, `password` joined by newlines) joined by
/// newlines, SHA-256, base64url without padding. An absent document hashes
/// as empty material, so an unbind moves the digest too.
pub fn routing_digest(routing: Option<&CatalogRouting>) -> String {
    let socks5 = routing
        .and_then(|routing| routing.home_socks5.as_ref())
        .map(|socks5| {
            format!(
                "{}\n{}\n{}\n{}",
                socks5.host, socks5.port, socks5.username, socks5.password
            )
        })
        .unwrap_or_default();
    let material = format!(
        "{}\n{}\n{}",
        routing.and_then(|routing| routing.home_proxy.as_deref()).unwrap_or(""),
        routing.and_then(|routing| routing.default_proxy.as_deref()).unwrap_or(""),
        socks5
    );
    catalog_digest(&material)
}

fn check_digest_field(value: &str, forbid_comma: bool) -> Result<(), CatalogError> {
    if value.contains('\n') || value.contains('\u{001f}') || (forbid_comma && value.contains(',')) {
        return Err(CatalogError::InvalidResponse);
    }
    Ok(())
}

/// Canonical 8-segment `\n`-joined `routingSha256` v2 preimage specified in RFC §3.4.
pub fn routing_digest_v2_preimage(routing: Option<&CatalogRouting>) -> Result<String, CatalogError> {
    let home_proxy = routing.and_then(|r| r.home_proxy.as_deref()).unwrap_or("");
    let default_proxy = routing.and_then(|r| r.default_proxy.as_deref()).unwrap_or("");
    check_digest_field(home_proxy, false)?;
    check_digest_field(default_proxy, false)?;

    let (s5_host, s5_port, s5_user, s5_pass) = match routing.and_then(|r| r.home_socks5.as_ref()) {
        Some(s5) => {
            if s5.port == 0 {
                return Err(CatalogError::InvalidResponse);
            }
            check_digest_field(&s5.host, false)?;
            check_digest_field(&s5.username, false)?;
            check_digest_field(&s5.password, false)?;
            (
                s5.host.as_str(),
                s5.port.to_string(),
                s5.username.as_str(),
                s5.password.as_str(),
            )
        }
        None => ("", String::new(), "", ""),
    };

    let home_tunnel_field = match routing.and_then(|r| r.home_tunnel.as_ref()) {
        Some(ht) => {
            check_digest_field(&ht.home_exit_id, false)?;
            check_digest_field(&ht.client_uuid, false)?;
            // `BTreeSet<&str>` deduplicates and sorts by raw UTF-8 bytes, matching `compareUtf8Bytes`.
            let mut unique_bases = std::collections::BTreeSet::new();
            for name in &ht.exit_base_names {
                check_digest_field(name, true)?;
                unique_bases.insert(name.as_str());
            }
            let joined_bases: String = unique_bases.into_iter().collect::<Vec<_>>().join(",");
            format!("{}\u{001f}{}\u{001f}{}", ht.home_exit_id, ht.client_uuid, joined_bases)
        }
        None => String::new(),
    };

    Ok([
        "v2",
        home_proxy,
        default_proxy,
        s5_host,
        &s5_port,
        s5_user,
        s5_pass,
        &home_tunnel_field,
    ]
    .join("\n"))
}

/// SHA-256 base64url (unpadded) of the RFC §3.4 v2 routing digest preimage.
pub fn routing_digest_v2(routing: Option<&CatalogRouting>) -> Result<String, CatalogError> {
    Ok(catalog_digest(&routing_digest_v2_preimage(routing)?))
}

/// Computes the expected `routingSha256` for `version` (`None`/`Some(1)` = v1, `Some(2)` = v2).
/// Fails closed if `homeTunnel` appears under v1 or if `version` is unknown.
pub fn routing_digest_for_version(
    routing: Option<&CatalogRouting>,
    version: Option<u8>,
) -> Result<String, CatalogError> {
    match version {
        None | Some(1) => {
            if routing.is_some_and(|r| r.home_tunnel.is_some()) {
                return Err(CatalogError::InvalidResponse);
            }
            Ok(routing_digest(routing))
        }
        Some(2) => routing_digest_v2(routing),
        Some(_) => Err(CatalogError::InvalidResponse),
    }
}

/// Computes the expected `routingSha256` for an [`ExitCatalogResponse`].
pub fn routing_digest_for_catalog(catalog: &ExitCatalogResponse) -> Result<String, CatalogError> {
    routing_digest_for_version(catalog.routing.as_ref(), catalog.routing_digest_version)
}

/// Why a catalog (or its cache) was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CatalogError {
    /// Any contract violation that maps to the API client's
    /// `invalidResponse` (§1/§3).
    #[error("catalog response is invalid")]
    InvalidResponse,
    /// Revision lower than the installed one. Semantic difference from
    /// macOS (which silently ignores it): callers must treat this as a
    /// benign no-op caused by out-of-order delivery — never count it
    /// toward retries or error reporting (L5).
    #[error("catalog revision regressed")]
    StaleRevision,
    /// A node failed the admission contract (§4).
    #[error("node admission failed: {0}")]
    Node(#[from] NodeRejection),
    #[error("cache I/O failed: {0}")]
    Io(String),
}

/// Steps 1-3 of catalog validation (§3). Pure; revision monotonicity is
/// enforced separately by [`CatalogTracker`].
pub fn validate_catalog(catalog: &ExitCatalogResponse) -> Result<Vec<ValidatedNode>, CatalogError> {
    // 1. revision and size bounds.
    if catalog.revision < 0 || catalog.yaml.len() > MAX_CATALOG_YAML_BYTES {
        return Err(CatalogError::InvalidResponse);
    }
    // 2. Digest must match the YAML's UTF-8 bytes. The digest is not secret,
    // so a plain string compare is sufficient.
    if catalog.sha256 != catalog_digest(&catalog.yaml) {
        return Err(CatalogError::InvalidResponse);
    }
    let expected_routing = routing_digest_for_catalog(catalog)?;
    let requires_served_routing_digest = catalog.routing_digest_version == Some(2)
        || catalog.routing.as_ref().is_some_and(|r| r.home_tunnel.is_some());
    match catalog.routing_sha256.as_deref() {
        Some(served) if served == expected_routing => {}
        Some(_) => return Err(CatalogError::InvalidResponse),
        None if requires_served_routing_digest => return Err(CatalogError::InvalidResponse),
        None => {}
    }
    // 3. Parse and admit every node.
    let document: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&catalog.yaml).map_err(|_| CatalogError::InvalidResponse)?;
    let proxies = document
        .as_mapping()
        .and_then(|mapping| mapping.get(serde_yaml_ng::Value::String("proxies".to_string())));
    let nodes = match proxies {
        Some(serde_yaml_ng::Value::Sequence(entries)) => admit_nodes(entries)?,
        Some(_) => return Err(CatalogError::InvalidResponse),
        None => Vec::new(),
    };
    if nodes.is_empty() {
        // An empty catalog is accepted only as the literal `proxies: []`.
        if catalog.yaml.trim() != "proxies: []" {
            return Err(CatalogError::InvalidResponse);
        }
    }
    if let Some(routing) = &catalog.routing {
        validate_residential_routing(routing, &nodes)?;
    }
    Ok(nodes)
}

/// Result of a [`CatalogTracker::install`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    /// Newer revision, or a different body at the same revision: validated
    /// nodes, ready to swap in.
    Installed(Vec<ValidatedNode>),
    /// Same revision and digest as the installed catalog: idempotent accept.
    Unchanged,
}

/// Enforces catalog revision monotonicity (§3 step 4). The monotonicity
/// check runs inside `install`, after full validation, so concurrently
/// reordered downloads cannot regress the committed catalog.
#[derive(Debug, Clone)]
pub struct CatalogTracker {
    current_revision: i64,
    current_digest: Option<String>,
    current_routing: Option<String>,
}

impl Default for CatalogTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CatalogTracker {
    /// Nothing installed yet: any non-negative revision is newer.
    pub fn new() -> Self {
        Self {
            current_revision: -1,
            current_digest: None,
            current_routing: None,
        }
    }

    /// Seed from a previously verified cache so a download can never roll
    /// back across restarts. Assumes no routing document; use
    /// [`CatalogTracker::from_cached`] when the cached response carries one.
    pub fn from_installed(revision: i64, digest: String) -> Self {
        Self {
            current_revision: revision,
            current_digest: Some(digest),
            current_routing: Some(routing_digest(None)),
        }
    }

    /// Seed from a verified cached response, including its routing digest.
    pub fn from_cached(response: &ExitCatalogResponse) -> Self {
        let routing = routing_digest_for_catalog(response)
            .unwrap_or_else(|_| routing_digest(response.routing.as_ref()));
        Self {
            current_revision: response.revision,
            current_digest: Some(response.sha256.clone()),
            current_routing: Some(routing),
        }
    }

    pub fn current_revision(&self) -> i64 {
        self.current_revision
    }

    pub fn current_digest(&self) -> Option<&str> {
        self.current_digest.as_deref()
    }

    /// [`routing_digest`] of the installed catalog's routing document.
    pub fn current_routing(&self) -> Option<&str> {
        self.current_routing.as_deref()
    }

    /// Validate `catalog` (steps 1-3) and commit it unless its revision is
    /// older. Equal revision with the same digest and routing digest is an
    /// idempotent no-op; a routing-only change at the same revision installs.
    /// Equal revision with a different digest installs: the revision is
    /// fleet-wide while the served body is issued per account (client UUID,
    /// filtered home exits), so it is the next account's or a re-issued
    /// device's own payload, not a conflicting copy. It has already passed
    /// the same full validation as any other install.
    pub fn install(
        &mut self,
        catalog: &ExitCatalogResponse,
    ) -> Result<InstallOutcome, CatalogError> {
        let nodes = validate_catalog(catalog)?;
        if catalog.revision < self.current_revision {
            return Err(CatalogError::StaleRevision);
        }
        let routing = routing_digest_for_catalog(catalog)?;
        if catalog.revision == self.current_revision
            && self.current_digest.as_deref() == Some(catalog.sha256.as_str())
            && self.current_routing.as_deref() == Some(routing.as_str())
        {
            return Ok(InstallOutcome::Unchanged);
        }
        self.current_revision = catalog.revision;
        self.current_digest = Some(catalog.sha256.clone());
        self.current_routing = Some(routing);
        Ok(InstallOutcome::Installed(nodes))
    }
}

/// Pre-read safety policy for the on-disk cache (§3). The unix
/// implementation lives below; a Windows ACL-based implementation plugs in
/// behind this trait without touching [`CatalogCache`].
///
/// WARNING: a Windows implementation that stubs every check with `Ok(())`
/// silently voids the cache safety contract (L9) — an all-pass policy is
/// worse than none because it looks enforced.
pub trait CacheSafetyCheck {
    /// Path-level checks before opening (unix: reject symlinks via lstat).
    fn check_path(&self, path: &Path) -> Result<(), CatalogError>;
    /// Checks on the already-opened file, so the inspected inode is exactly
    /// the one being read (unix: regular file, owner, mode, size).
    fn check_open(&self, file: &fs::File) -> Result<(), CatalogError>;

    /// Hook invoked on the temporary file after its contents are written and
    /// synced, immediately before the atomic rename in [`CatalogCache::store`].
    /// Platforms use it to bring the file's protection up to what
    /// [`CacheSafetyCheck::check_open`] demands — the two must be symmetric or
    /// the cache can never be read back (Windows: a protected DACL naming
    /// exactly the owner, SYSTEM, and Administrators). Unix keeps its 0600
    /// chmod inside `store` instead, so the default here is a no-op.
    fn secure_written_file(&self, path: &Path) -> std::io::Result<()> {
        let _ = path;
        Ok(())
    }
}

/// Unix cache safety: not a symlink, a regular file, owned by the current
/// uid, `mode & 0o077 == 0`, `0 < size <= 2 MiB` (§3).
#[cfg(unix)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UnixCacheSafetyCheck;

#[cfg(unix)]
impl CacheSafetyCheck for UnixCacheSafetyCheck {
    fn check_path(&self, path: &Path) -> Result<(), CatalogError> {
        let metadata =
            fs::symlink_metadata(path).map_err(|err| CatalogError::Io(err.to_string()))?;
        if metadata.file_type().is_symlink() {
            return Err(CatalogError::Io("cache path is a symlink".to_string()));
        }
        Ok(())
    }

    fn check_open(&self, file: &fs::File) -> Result<(), CatalogError> {
        use std::os::unix::fs::MetadataExt;
        let metadata = file
            .metadata()
            .map_err(|err| CatalogError::Io(err.to_string()))?;
        if !metadata.file_type().is_file() {
            return Err(CatalogError::Io("cache is not a regular file".to_string()));
        }
        if metadata.uid() != nix::unistd::getuid().as_raw() {
            return Err(CatalogError::Io(
                "cache is owned by another uid".to_string(),
            ));
        }
        if metadata.mode() & 0o077 != 0 {
            return Err(CatalogError::Io(
                "cache permissions are too open".to_string(),
            ));
        }
        let size = metadata.size();
        if size == 0 || size > MAX_CACHE_FILE_BYTES {
            return Err(CatalogError::Io("cache size out of bounds".to_string()));
        }
        Ok(())
    }
}

/// A cache entry that survived safety checks and full re-validation.
#[derive(Debug, Clone)]
pub struct CachedCatalog {
    pub response: ExitCatalogResponse,
    pub nodes: Vec<ValidatedNode>,
}

/// On-disk catalog cache (`managed-exit-catalog.json`, §3). Only fully
/// verified catalogs are ever written; a failing or invalid download never
/// reaches `store`, and `store` re-validates defensively. Writes are atomic
/// (temp file + rename in the same directory).
pub struct CatalogCache {
    path: PathBuf,
    safety: Box<dyn CacheSafetyCheck>,
}

impl CatalogCache {
    pub fn new(dir: &Path, safety: Box<dyn CacheSafetyCheck>) -> Self {
        Self {
            path: dir.join(CACHE_FILE_NAME),
            safety,
        }
    }

    /// Cache using the platform-default safety policy (unix: owner/mode/type
    /// checks; Windows supplies an ACL implementation behind the same trait).
    #[cfg(unix)]
    pub fn platform(dir: &Path) -> Self {
        Self::new(dir, Box::new(UnixCacheSafetyCheck))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load and fully re-validate the cached catalog. Any safety or
    /// validation failure yields `None` — a corrupt cache is treated as
    /// absent, never as authoritative.
    pub fn load(&self) -> Option<CachedCatalog> {
        self.safety.check_path(&self.path).ok()?;
        let mut file = fs::File::open(&self.path).ok()?;
        self.safety.check_open(&file).ok()?;
        let mut body = String::new();
        std::io::Read::by_ref(&mut file)
            .take(MAX_CACHE_FILE_BYTES + 1)
            .read_to_string(&mut body)
            .ok()?;
        let response: ExitCatalogResponse = serde_json::from_str(&body).ok()?;
        let nodes = validate_catalog(&response).ok()?;
        Some(CachedCatalog { response, nodes })
    }

    /// Atomically persist a catalog. Re-validates before writing so the
    /// "only verified copies reach disk" invariant holds by construction.
    pub fn store(&self, catalog: &ExitCatalogResponse) -> Result<(), CatalogError> {
        validate_catalog(catalog)?;
        let body =
            serde_json::to_string(catalog).map_err(|err| CatalogError::Io(err.to_string()))?;
        // Symmetric with `load`: a body the cache would refuse to read back
        // must never be written (L1).
        if body.len() as u64 > MAX_CACHE_FILE_BYTES {
            return Err(CatalogError::Io(
                "serialized catalog exceeds the 2 MiB cache limit".to_string(),
            ));
        }
        let dir = self
            .path
            .parent()
            .ok_or_else(|| CatalogError::Io("cache path has no parent".to_string()))?;
        fs::create_dir_all(dir).map_err(|err| CatalogError::Io(err.to_string()))?;
        let temp = dir.join(format!(
            ".{CACHE_FILE_NAME}.tmp-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let write_result = (|| -> Result<(), CatalogError> {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(&temp)
                .map_err(|err| CatalogError::Io(err.to_string()))?;
            file.write_all(body.as_bytes())
                .and_then(|()| file.sync_all())
                .map_err(|err| CatalogError::Io(err.to_string()))?;
            #[cfg(unix)]
            {
                // Ensure exactly 0600 even under a restrictive umask or a
                // pre-existing temp inode.
                fs::set_permissions(&temp, std::os::unix::fs::PermissionsExt::from_mode(0o600))
                    .map_err(|err| CatalogError::Io(err.to_string()))?;
            }
            // Give the platform policy the chance to tighten the temp file
            // to exactly what `check_open` will later demand (Windows DACL),
            // before the rename publishes it.
            self.safety
                .secure_written_file(&temp)
                .map_err(|err| CatalogError::Io(err.to_string()))?;
            fs::rename(&temp, &self.path).map_err(|err| CatalogError::Io(err.to_string()))?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        // Best-effort directory fsync so the rename itself is durable.
        #[cfg(unix)]
        if let Ok(dir_handle) = fs::File::open(dir) {
            let _ = dir_handle.sync_all();
        }
        write_result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_catalog_removal_preserves_selection_and_requires_choice() {
        let mut status = crate::connection::ConnectionStatus { is_connected: true, ..Default::default() };
        let mut selected = Some("removed exit".to_owned());
        let mut requires_choice = true;
        assert_eq!(apply_default_selection(&status, &mut selected, &mut requires_choice, "new default".into()), None);
        assert_eq!(selected.as_deref(), Some("removed exit"));
        assert!(requires_choice, "catalog teardown must remain reachable");
        status.is_connected = false;
        status.is_connecting = true;
        assert_eq!(apply_default_selection(&status, &mut selected, &mut requires_choice, "new default".into()), None);
        status.is_connecting = false;
        status.is_disconnecting = true;
        assert_eq!(apply_default_selection(&status, &mut selected, &mut requires_choice, "new default".into()), None);
        status.is_disconnecting = false;
        assert_eq!(apply_default_selection(&status, &mut selected, &mut requires_choice, "new default".into()), Some("new default".into()));
        assert_eq!(selected.as_deref(), Some("new default"));
        assert!(!requires_choice);
    }

    const NODE_YAML: &str = r#"  - name: "US Reality 01"
    type: vless
    server: 8.8.8.8
    port: 443
    uuid: "9e107d9d-372b-4c81-8d2b-3f2d0a1b2c3d"
    tls: true
    sni: "www.microsoft.com"
    flow: xtls-rprx-vision
    network: tcp
    reality-opts:
      public-key: "0123456789abcdef0123456789abcdef0123456789a"
      short-id: "0123456789abcdef"
"#;

    fn catalog_with_yaml(revision: i64, yaml: &str) -> ExitCatalogResponse {
        ExitCatalogResponse {
            revision,
            yaml: yaml.to_string(),
            sha256: catalog_digest(yaml),
            updated_at: None,
            routing: None,
            routing_sha256: None,
            routing_digest_version: None,
            hy2_auto_switch: false,
        }
    }

    fn valid_catalog(revision: i64) -> ExitCatalogResponse {
        catalog_with_yaml(revision, &format!("proxies:\n{NODE_YAML}"))
    }

    /// RAII temp directory for cache tests.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("tono-core-test-{tag}-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // ---- digest ----

    #[test]
    fn digest_is_base64url_without_padding() {
        // SHA-256 of "" is 32 bytes; base64url-no-pad is 43 chars.
        let digest = catalog_digest("");
        assert_eq!(digest.len(), 43);
        assert!(!digest.contains(['=', '+', '/']));
        // Known vector: SHA-256("") base64 standard is
        // 47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=
        assert_eq!(digest, "47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU");
    }

    // ---- validate_catalog ----

    #[test]
    fn accepts_valid_catalog() {
        let nodes = validate_catalog(&valid_catalog(7)).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "US Reality 01");
    }

    #[test]
    fn rejects_negative_revision() {
        let mut catalog = valid_catalog(0);
        catalog.revision = -1;
        assert_eq!(
            validate_catalog(&catalog).unwrap_err(),
            CatalogError::InvalidResponse
        );
    }

    #[test]
    fn rejects_oversized_yaml() {
        let yaml = format!(
            "proxies:\n{NODE_YAML}#{}",
            "x".repeat(MAX_CATALOG_YAML_BYTES)
        );
        let catalog = catalog_with_yaml(0, &yaml);
        assert_eq!(
            validate_catalog(&catalog).unwrap_err(),
            CatalogError::InvalidResponse
        );
    }

    #[test]
    fn rejects_tampered_digest() {
        let mut catalog = valid_catalog(0);
        catalog.yaml = catalog.yaml.replace("8.8.8.8", "1.1.1.1"); // digest now stale
        assert_eq!(
            validate_catalog(&catalog).unwrap_err(),
            CatalogError::InvalidResponse
        );
        // Also: yaml untouched, digest replaced.
        let mut catalog = valid_catalog(0);
        catalog.sha256 = catalog_digest("something else");
        assert_eq!(
            validate_catalog(&catalog).unwrap_err(),
            CatalogError::InvalidResponse
        );
    }

    #[test]
    fn rejects_unparseable_yaml() {
        let catalog = catalog_with_yaml(0, "proxies: [not: valid: yaml: {");
        assert_eq!(
            validate_catalog(&catalog).unwrap_err(),
            CatalogError::InvalidResponse
        );
    }

    #[test]
    fn rejects_catalog_with_failing_node() {
        // A private-IP node mixed into an otherwise fine catalog.
        let yaml = format!(
            "proxies:\n{NODE_YAML}{}",
            NODE_YAML
                .replace("8.8.8.8", "10.0.0.8")
                .replace("US Reality 01", "Evil")
        );
        let catalog = catalog_with_yaml(0, &yaml);
        assert_eq!(
            validate_catalog(&catalog).unwrap_err(),
            CatalogError::Node(NodeRejection::ServerNotPublicIpv4)
        );
    }

    #[test]
    fn rejects_over_200_nodes() {
        let mut yaml = "proxies:\n".to_string();
        for index in 0..=200 {
            yaml.push_str(&NODE_YAML.replace("US Reality 01", &format!("node-{index}")));
        }
        let catalog = catalog_with_yaml(0, &yaml);
        assert_eq!(
            validate_catalog(&catalog).unwrap_err(),
            CatalogError::Node(NodeRejection::TooManyNodes)
        );
    }

    #[test]
    fn accepts_empty_catalog_literal_only() {
        let nodes = validate_catalog(&catalog_with_yaml(0, "proxies: []")).unwrap();
        assert!(nodes.is_empty());
        // Trailing whitespace/newline is tolerated by the trimmed compare.
        let nodes = validate_catalog(&catalog_with_yaml(0, "proxies: []\n")).unwrap();
        assert!(nodes.is_empty());
        for bad in [
            "proxies:",
            "proxies: null",
            "proxies: {}\n",
            "# empty\n",
            "",
        ] {
            assert_eq!(
                validate_catalog(&catalog_with_yaml(0, bad)).unwrap_err(),
                CatalogError::InvalidResponse,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn rejects_non_sequence_proxies() {
        let catalog = catalog_with_yaml(0, "proxies: 42");
        assert_eq!(
            validate_catalog(&catalog).unwrap_err(),
            CatalogError::InvalidResponse
        );
    }

    #[test]
    fn updated_at_roundtrips() {
        let json = r#"{"revision":3,"yaml":"proxies: []","sha256":"x","updatedAt":1700000000}"#;
        let parsed: ExitCatalogResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.updated_at, Some(1_700_000_000));
        let without: ExitCatalogResponse =
            serde_json::from_str(r#"{"revision":3,"yaml":"proxies: []","sha256":"x"}"#).unwrap();
        assert_eq!(without.updated_at, None);
    }

    // ---- routing directives ----

    #[test]
    fn routing_roundtrips_and_defaults_to_absent() {
        let with: ExitCatalogResponse = serde_json::from_str(
            r#"{"revision":3,"yaml":"proxies: []","sha256":"x","routing":{"homeProxy":"Home 01","defaultProxy":"US Reality 01"}}"#,
        )
        .unwrap();
        assert_eq!(
            with.routing,
            Some(CatalogRouting {
                home_proxy: Some("Home 01".to_string()),
                default_proxy: Some("US Reality 01".to_string()),
                home_socks5: None,
                home_tunnel: None,
            })
        );
        // Absent for unbound users; partial objects keep the other field None.
        let without: ExitCatalogResponse =
            serde_json::from_str(r#"{"revision":3,"yaml":"proxies: []","sha256":"x"}"#).unwrap();
        assert_eq!(without.routing, None);
        let partial: ExitCatalogResponse = serde_json::from_str(
            r#"{"revision":3,"yaml":"proxies: []","sha256":"x","routing":{"homeProxy":"Home 01"}}"#,
        )
        .unwrap();
        assert_eq!(
            partial.routing,
            Some(CatalogRouting {
                home_proxy: Some("Home 01".to_string()),
                default_proxy: None,
                home_socks5: None,
                home_tunnel: None,
            })
        );
        // The cached JSON keeps the directives verbatim.
        let body = serde_json::to_string(&with).unwrap();
        assert!(body.contains("\"homeProxy\":\"Home 01\""));
        let bare = serde_json::to_string(&without).unwrap();
        assert!(!bare.contains("routing"), "no routing key may be serialized");
    }

    #[test]
    fn sanitize_keeps_names_present_in_the_admitted_set() {
        let nodes = validate_catalog(&valid_catalog(0)).unwrap();
        let routing = CatalogRouting {
            home_proxy: Some("US Reality 01".to_string()),
            default_proxy: Some("US Reality 01".to_string()),
            home_socks5: None,
            home_tunnel: None,
        };
        let (sanitized, dropped) = sanitize_routing(&routing, &nodes);
        assert_eq!(sanitized, Some(routing));
        assert!(dropped.is_empty());
    }

    #[test]
    fn sanitize_drops_unknown_empty_and_overlong_names_without_failing() {
        let nodes = validate_catalog(&valid_catalog(0)).unwrap();
        let routing = CatalogRouting {
            home_proxy: Some("No Such Node".to_string()),
            default_proxy: Some("US Reality 01".to_string()),
            home_socks5: None,
            home_tunnel: None,
        };
        let (sanitized, dropped) = sanitize_routing(&routing, &nodes);
        assert_eq!(
            sanitized,
            Some(CatalogRouting {
                home_proxy: None,
                default_proxy: Some("US Reality 01".to_string()),
                home_socks5: None,
                home_tunnel: None,
            })
        );
        assert_eq!(dropped, ["No Such Node".to_string()]);

        for bad in [String::new(), "  ".to_string(), "x".repeat(201)] {
            let routing = CatalogRouting {
                home_proxy: Some(bad.clone()),
                default_proxy: None,
                home_socks5: None,
                home_tunnel: None,
            };
            let (sanitized, dropped) = sanitize_routing(&routing, &nodes);
            assert_eq!(sanitized, None, "{bad:?}");
            assert_eq!(dropped, [bad]);
        }
        // A name padded with whitespace matches nothing (names are trimmed at
        // admission), so it is dropped rather than silently trimmed into one.
        let routing = CatalogRouting {
            home_proxy: Some(" US Reality 01 ".to_string()),
            default_proxy: None,
            home_socks5: None,
            home_tunnel: None,
        };
        let (sanitized, dropped) = sanitize_routing(&routing, &nodes);
        assert_eq!(sanitized, None);
        assert_eq!(dropped, [" US Reality 01 ".to_string()]);
    }

    #[test]
    fn catalog_with_bogus_home_routing_is_rejected() {
        let mut catalog = valid_catalog(0);
        catalog.routing = Some(CatalogRouting {
            home_proxy: Some("No Such Node".to_string()),
            default_proxy: None,
            home_socks5: None,
            home_tunnel: None,
        });
        assert_eq!(validate_catalog(&catalog), Err(CatalogError::InvalidResponse));
    }

    #[test]
    fn invalid_preferred_socks_hop_cannot_degrade_to_home_node_or_cloud() {
        let mut catalog = valid_catalog(0);
        let mut upstream = home_socks5();
        upstream.password.clear();
        catalog.routing = Some(CatalogRouting {
            home_proxy: Some("US Reality 01".to_string()),
            default_proxy: None,
            home_socks5: Some(upstream),
            home_tunnel: None,
        });
        assert_eq!(validate_catalog(&catalog), Err(CatalogError::InvalidResponse));
    }

    // ---- homeSocks5 routing directive ----

    fn home_socks5() -> CatalogHomeSocks5 {
        CatalogHomeSocks5 {
            host: "resi-gateway.example.com".to_string(),
            port: 11080,
            username: "resi-user".to_string(),
            password: "resi-secret".to_string(),
        }
    }

    #[test]
    fn home_socks5_roundtrips_in_the_routing_directive() {
        let parsed: ExitCatalogResponse = serde_json::from_str(
            r#"{"revision":3,"yaml":"proxies: []","sha256":"x","routing":{"homeSocks5":{"host":"resi-gateway.example.com","port":11080,"username":"resi-user","password":"resi-secret"}}}"#,
        )
        .unwrap();
        assert_eq!(
            parsed.routing,
            Some(CatalogRouting {
                home_proxy: None,
                default_proxy: None,
                home_socks5: Some(home_socks5()),
                home_tunnel: None,
            })
        );
        let body = serde_json::to_string(&parsed).unwrap();
        assert!(body.contains("\"homeSocks5\":{\"host\":\"resi-gateway.example.com\""));
    }

    #[test]
    fn sanitize_keeps_a_wellformed_home_socks5() {
        let nodes = validate_catalog(&valid_catalog(0)).unwrap();
        let routing = CatalogRouting {
            home_proxy: None,
            default_proxy: None,
            home_socks5: Some(home_socks5()),
            home_tunnel: None,
        };
        let (sanitized, dropped) = sanitize_routing(&routing, &nodes);
        assert_eq!(sanitized, Some(routing));
        assert!(dropped.is_empty());
        // IPv4 literal hosts are equally fine.
        let mut ipv4 = home_socks5();
        ipv4.host = "203.0.113.60".to_string();
        let routing = CatalogRouting {
            home_proxy: None,
            default_proxy: None,
            home_socks5: Some(ipv4.clone()),
            home_tunnel: None,
        };
        let (sanitized, dropped) = sanitize_routing(&routing, &nodes);
        assert_eq!(sanitized.unwrap().home_socks5, Some(ipv4));
        assert!(dropped.is_empty());
    }

    #[test]
    fn sanitize_drops_a_malformed_home_socks5_and_reports_host_port_only() {
        let nodes = validate_catalog(&valid_catalog(0)).unwrap();
        for bad in [
            CatalogHomeSocks5 { host: String::new(), ..home_socks5() },
            CatalogHomeSocks5 { host: "not a host".to_string(), ..home_socks5() },
            CatalogHomeSocks5 { host: ".leading.example.com".to_string(), ..home_socks5() },
            CatalogHomeSocks5 { host: "a..example.com".to_string(), ..home_socks5() },
            CatalogHomeSocks5 { host: "x".repeat(254), ..home_socks5() },
            CatalogHomeSocks5 { port: 0, ..home_socks5() },
            CatalogHomeSocks5 { username: String::new(), ..home_socks5() },
            CatalogHomeSocks5 { password: String::new(), ..home_socks5() },
        ] {
            let routing = CatalogRouting {
                home_proxy: None,
                default_proxy: None,
                home_socks5: Some(bad.clone()),
                home_tunnel: None,
            };
            let (sanitized, dropped) = sanitize_routing(&routing, &nodes);
            assert_eq!(sanitized, None, "{bad:?}");
            // The drop marker is host:port — credentials never reach the log.
            assert_eq!(dropped, [format!("{}:{}", bad.host, bad.port)]);
            if !bad.username.is_empty() {
                assert!(!dropped[0].contains(&bad.username));
            }
            if !bad.password.is_empty() {
                assert!(!dropped[0].contains(&bad.password));
            }
        }
    }

    #[test]
    fn sanitize_prefers_home_socks5_over_home_proxy() {
        let nodes = validate_catalog(&valid_catalog(0)).unwrap();
        let routing = CatalogRouting {
            home_proxy: Some("US Reality 01".to_string()),
            default_proxy: None,
            home_socks5: Some(home_socks5()),
            home_tunnel: None,
        };
        let (sanitized, dropped) = sanitize_routing(&routing, &nodes);
        assert_eq!(
            sanitized,
            Some(CatalogRouting {
                home_proxy: None,
                default_proxy: None,
                home_socks5: Some(home_socks5()),
                home_tunnel: None,
            })
        );
        assert!(dropped.is_empty());
    }

    // ---- CatalogTracker ----

    #[test]
    fn tracker_accepts_newer_revision_and_tracks_digest() {
        let mut tracker = CatalogTracker::new();
        let outcome = tracker.install(&valid_catalog(3)).unwrap();
        assert!(matches!(outcome, InstallOutcome::Installed(ref nodes) if nodes.len() == 1));
        assert_eq!(tracker.current_revision(), 3);
        assert_eq!(
            tracker.current_digest(),
            Some(valid_catalog(3).sha256.as_str())
        );
    }

    #[test]
    fn tracker_rejects_regressed_revision() {
        let mut tracker = CatalogTracker::new();
        tracker.install(&valid_catalog(5)).unwrap();
        assert_eq!(
            tracker.install(&valid_catalog(4)).unwrap_err(),
            CatalogError::StaleRevision
        );
        assert_eq!(tracker.current_revision(), 5);
    }

    #[test]
    fn tracker_same_revision_same_digest_is_idempotent() {
        let mut tracker = CatalogTracker::new();
        tracker.install(&valid_catalog(5)).unwrap();
        assert_eq!(
            tracker.install(&valid_catalog(5)).unwrap(),
            InstallOutcome::Unchanged
        );
    }

    #[test]
    fn tracker_same_revision_different_digest_installs_the_new_body() {
        // The control plane keeps one fleet-wide revision but issues the body
        // per account, so the next account at the same revision is a new
        // install, not tampering.
        let mut tracker = CatalogTracker::new();
        tracker.install(&valid_catalog(5)).unwrap();
        let next_account = catalog_with_yaml(
            5,
            &format!(
                "proxies:\n{}",
                NODE_YAML.replace("US Reality 01", "Other Name")
            ),
        );
        let outcome = tracker.install(&next_account).unwrap();
        assert!(matches!(outcome, InstallOutcome::Installed(ref nodes) if nodes[0].name == "Other Name"));
        assert_eq!(tracker.current_revision(), 5);
        assert_eq!(tracker.current_digest(), Some(next_account.sha256.as_str()));
    }

    #[test]
    fn tracker_survives_concurrent_reordering() {
        // Simulate out-of-order validation completion: a stale download that
        // finishes late must not regress the committed revision, and an
        // invalid catalog must never move the tracker.
        let mut tracker = CatalogTracker::new();
        tracker.install(&valid_catalog(10)).unwrap();
        assert_eq!(
            tracker.install(&valid_catalog(9)).unwrap_err(),
            CatalogError::StaleRevision
        );
        let mut tampered = valid_catalog(11);
        tampered.sha256 = catalog_digest("forged");
        assert!(tracker.install(&tampered).is_err());
        assert_eq!(tracker.current_revision(), 10);
        tracker.install(&valid_catalog(11)).unwrap();
        assert_eq!(tracker.current_revision(), 11);
    }

    #[test]
    fn tracker_seeded_from_cache_keeps_monotonicity_across_restart() {
        let cached = valid_catalog(8);
        let mut tracker = CatalogTracker::from_installed(cached.revision, cached.sha256.clone());
        assert_eq!(
            tracker.install(&valid_catalog(7)).unwrap_err(),
            CatalogError::StaleRevision
        );
        assert_eq!(tracker.install(&cached).unwrap(), InstallOutcome::Unchanged);
    }

    // ---- CatalogCache ----

    #[cfg(unix)]
    #[test]
    fn cache_roundtrips_and_revalidates() {
        let dir = TempDir::new("roundtrip");
        let cache = CatalogCache::platform(dir.path());
        assert!(cache.load().is_none(), "no cache yet");
        let catalog = valid_catalog(12);
        cache.store(&catalog).unwrap();
        let loaded = cache.load().unwrap();
        assert_eq!(loaded.response, catalog);
        assert_eq!(loaded.nodes.len(), 1);
        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name() != CACHE_FILE_NAME)
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn cache_store_refuses_invalid_catalog() {
        let dir = TempDir::new("store-guard");
        let cache = CatalogCache::platform(dir.path());
        let mut bad = valid_catalog(1);
        bad.sha256 = catalog_digest("forged");
        assert!(cache.store(&bad).is_err());
        assert!(
            !cache.path().exists(),
            "invalid download must never reach disk"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cache_write_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("perms");
        let cache = CatalogCache::platform(dir.path());
        cache.store(&valid_catalog(1)).unwrap();
        let mode = fs::metadata(cache.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn cache_load_rejects_loosened_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("chmod");
        let cache = CatalogCache::platform(dir.path());
        cache.store(&valid_catalog(1)).unwrap();
        fs::set_permissions(cache.path(), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(cache.load().is_none(), "0644 cache must be refused");
        fs::set_permissions(cache.path(), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(cache.load().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn cache_load_rejects_symlink() {
        let dir = TempDir::new("symlink");
        let target = dir.path().join("real-cache.json");
        fs::write(&target, serde_json::to_string(&valid_catalog(2)).unwrap()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dir.path().join(CACHE_FILE_NAME)).unwrap();
        let cache = CatalogCache::platform(dir.path());
        assert!(cache.load().is_none(), "symlinked cache must be refused");
    }

    #[cfg(unix)]
    #[test]
    fn cache_load_rejects_empty_and_oversized_files() {
        let dir = TempDir::new("size");
        let cache = CatalogCache::platform(dir.path());
        // Empty.
        fs::write(cache.path(), "").unwrap();
        #[cfg(unix)]
        fs::set_permissions(
            cache.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        assert!(cache.load().is_none());
        // Oversized.
        let big = "x".repeat((MAX_CACHE_FILE_BYTES + 1) as usize);
        fs::write(cache.path(), big).unwrap();
        #[cfg(unix)]
        fs::set_permissions(
            cache.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        assert!(cache.load().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn cache_load_rejects_tampered_content() {
        let dir = TempDir::new("tamper");
        let cache = CatalogCache::platform(dir.path());
        cache.store(&valid_catalog(4)).unwrap();
        // User modifies the cached YAML but keeps the old digest.
        let mut stored: ExitCatalogResponse =
            serde_json::from_str(&fs::read_to_string(cache.path()).unwrap()).unwrap();
        stored.yaml = stored.yaml.replace("8.8.8.8", "1.1.1.1");
        fs::write(cache.path(), serde_json::to_string(&stored).unwrap()).unwrap();
        #[cfg(unix)]
        fs::set_permissions(
            cache.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        assert!(
            cache.load().is_none(),
            "tampered cache must fail revalidation"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cache_load_rejects_malformed_json() {
        let dir = TempDir::new("json");
        let cache = CatalogCache::platform(dir.path());
        fs::write(cache.path(), "{not json").unwrap();
        #[cfg(unix)]
        fs::set_permissions(
            cache.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        assert!(cache.load().is_none());
    }

    #[test]
    fn empty_catalog_literal_form_is_exact() {
        // Locked-in semantics: only the exact trimmed literal passes;
        // lookalikes are rejected (review blind-spot list).
        for bad in ["proxies: [ ]", "proxies: [] # comment"] {
            assert_eq!(
                validate_catalog(&catalog_with_yaml(0, bad)).unwrap_err(),
                CatalogError::InvalidResponse,
                "{bad:?}"
            );
        }
    }

    // ---- CacheSafetyCheck::secure_written_file ----

    /// A safety policy that accepts everything for reads and records the
    /// paths its write hook sees.
    struct HookSpy {
        seen: std::sync::Mutex<Vec<PathBuf>>,
    }

    impl CacheSafetyCheck for HookSpy {
        fn check_path(&self, _path: &Path) -> Result<(), CatalogError> {
            Ok(())
        }
        fn check_open(&self, _file: &fs::File) -> Result<(), CatalogError> {
            Ok(())
        }
        fn secure_written_file(&self, path: &Path) -> std::io::Result<()> {
            // The hook runs while the temp file still exists, before rename.
            assert!(path.exists(), "hook must run before the rename");
            self.seen.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }
    }

    #[test]
    fn secure_written_file_runs_before_rename_on_every_store() {
        let dir = TempDir::new("write-hook");
        let spy = std::sync::Arc::new(HookSpy {
            seen: std::sync::Mutex::new(Vec::new()),
        });
        struct Shared(std::sync::Arc<HookSpy>);
        impl CacheSafetyCheck for Shared {
            fn check_path(&self, _path: &Path) -> Result<(), CatalogError> {
                Ok(())
            }
            fn check_open(&self, _file: &fs::File) -> Result<(), CatalogError> {
                Ok(())
            }
            fn secure_written_file(&self, path: &Path) -> std::io::Result<()> {
                self.0.secure_written_file(path)
            }
        }
        let cache = CatalogCache::new(dir.path(), Box::new(Shared(spy.clone())));
        cache.store(&valid_catalog(1)).unwrap();
        cache.store(&valid_catalog(2)).unwrap();
        let spy_seen = spy.seen.lock().unwrap().clone();
        assert_eq!(spy_seen.len(), 2, "one hook call per store");
        for path in &spy_seen {
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(
                name.starts_with(&format!(".{CACHE_FILE_NAME}.tmp-")),
                "hook must see the temp file, got {name}"
            );
            assert!(!path.exists(), "temp file must be renamed away afterwards");
        }
        assert!(cache.path().exists());
    }

    #[test]
    fn secure_written_file_default_is_noop() {
        struct NoHook;
        impl CacheSafetyCheck for NoHook {
            fn check_path(&self, _path: &Path) -> Result<(), CatalogError> {
                Ok(())
            }
            fn check_open(&self, _file: &fs::File) -> Result<(), CatalogError> {
                Ok(())
            }
        }
        let dir = TempDir::new("write-hook-default");
        let cache = CatalogCache::new(dir.path(), Box::new(NoHook));
        cache
            .store(&valid_catalog(1))
            .expect("the default hook must not fail a store");
        assert!(cache.path().exists());
    }

    #[test]
    fn secure_written_file_failure_aborts_the_store() {
        struct FailingHook;
        impl CacheSafetyCheck for FailingHook {
            fn check_path(&self, _path: &Path) -> Result<(), CatalogError> {
                Ok(())
            }
            fn check_open(&self, _file: &fs::File) -> Result<(), CatalogError> {
                Ok(())
            }
            fn secure_written_file(&self, _path: &Path) -> std::io::Result<()> {
                Err(std::io::Error::other("cannot tighten protection"))
            }
        }
        let dir = TempDir::new("write-hook-fail");
        let cache = CatalogCache::new(dir.path(), Box::new(FailingHook));
        assert!(matches!(
            cache.store(&valid_catalog(1)),
            Err(CatalogError::Io(_))
        ));
        assert!(
            !cache.path().exists(),
            "a failed hook must not publish the cache"
        );
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp file must be cleaned up: {leftovers:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cache_store_refuses_when_serialized_body_exceeds_limit() {
        let dir = TempDir::new("store-size");
        let cache = CatalogCache::platform(dir.path());
        // A contract-valid empty catalog whose JSON form exceeds the 2 MiB
        // cache cap: each padding newline doubles under JSON escaping (L1).
        let padding = "\n".repeat(MAX_CATALOG_YAML_BYTES - "proxies: []".len());
        let catalog = catalog_with_yaml(0, &format!("proxies: []{padding}"));
        validate_catalog(&catalog).unwrap();
        assert!(
            serde_json::to_string(&catalog).unwrap().len() as u64 > MAX_CACHE_FILE_BYTES,
            "fixture must actually exceed the cache cap"
        );
        assert!(
            cache.store(&catalog).is_err(),
            "oversized body must not be written"
        );
        assert!(!cache.path().exists());
        // Just below the cap the same shape stores and loads fine.
        let padding = "\n".repeat(MAX_CATALOG_YAML_BYTES - "proxies: []".len() - 512);
        let catalog = catalog_with_yaml(0, &format!("proxies: []{padding}"));
        cache.store(&catalog).unwrap();
        assert!(cache.load().is_some());
    }

    // ---- routingSha256 v2 shared vectors & homeTunnel contract ----

    #[test]
    fn routing_digest_v2_matches_shared_test_vectors() {
        #[derive(Deserialize)]
        struct VectorFile {
            version: u8,
            vectors: Vec<Vector>,
        }
        #[derive(Deserialize)]
        struct Vector {
            name: String,
            routing: Option<CatalogRouting>,
            preimage: String,
            sha256: String,
        }
        let raw = include_str!("../../../../../tooling/scripts/tests/fixtures/routing-digest-v2-vectors.json");
        let parsed: VectorFile = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.version, 2);
        assert_eq!(parsed.vectors.len(), 7);
        for v in &parsed.vectors {
            let preimage = routing_digest_v2_preimage(v.routing.as_ref()).expect(&v.name);
            assert_eq!(preimage, v.preimage, "preimage mismatch for {}", v.name);
            let digest = routing_digest_v2(v.routing.as_ref()).expect(&v.name);
            assert_eq!(digest, v.sha256, "sha256 mismatch for {}", v.name);
        }
    }

    #[test]
    fn routing_digest_v2_rejects_control_chars_commas_and_unsupported_versions() {
        let valid_tunnel = CatalogHomeTunnel {
            home_exit_id: "he-1".into(),
            client_uuid: "11111111-2222-4333-8444-555555555555".into(),
            exit_base_names: vec!["Los Angeles · Mesa".into()],
        };
        let newline_id = CatalogRouting {
            home_tunnel: Some(CatalogHomeTunnel {
                home_exit_id: "he\n1".into(),
                ..valid_tunnel.clone()
            }),
            ..Default::default()
        };
        assert_eq!(routing_digest_v2(Some(&newline_id)), Err(CatalogError::InvalidResponse));

        let sep_uuid = CatalogRouting {
            home_tunnel: Some(CatalogHomeTunnel {
                client_uuid: "1111\u{001f}2222".into(),
                ..valid_tunnel.clone()
            }),
            ..Default::default()
        };
        assert_eq!(routing_digest_v2(Some(&sep_uuid)), Err(CatalogError::InvalidResponse));

        let comma_base = CatalogRouting {
            home_tunnel: Some(CatalogHomeTunnel {
                exit_base_names: vec!["Los Angeles, Mesa".into()],
                ..valid_tunnel.clone()
            }),
            ..Default::default()
        };
        assert_eq!(routing_digest_v2(Some(&comma_base)), Err(CatalogError::InvalidResponse));

        let tunnel_routing = CatalogRouting {
            home_tunnel: Some(valid_tunnel),
            ..Default::default()
        };
        assert_eq!(
            routing_digest_for_version(Some(&tunnel_routing), Some(1)),
            Err(CatalogError::InvalidResponse)
        );
        assert_eq!(
            routing_digest_for_version(Some(&tunnel_routing), Some(3)),
            Err(CatalogError::InvalidResponse)
        );
    }

    #[test]
    fn home_tunnel_validation_requires_vless_exits_and_valid_v2_digest() {
        let yaml = format!(
            "proxies:\n{}\n{}",
            NODE_YAML,
            NODE_YAML
                .replace("US Reality 01", "US Reality 01 · hy2")
                .replace("type: vless", "type: hysteria2")
                .replace("uuid: \"9e107d9d-372b-4c81-8d2b-3f2d0a1b2c3d\"", "password: \"9e107d9d-372b-4c81-8d2b-3f2d0a1b2c3d\"\n    fingerprint: \"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"")
                .replace("network: tcp", "network: udp")
        );
        let mut catalog = catalog_with_yaml(4, &yaml);
        let valid_routing = CatalogRouting {
            home_tunnel: Some(CatalogHomeTunnel {
                home_exit_id: "he-1".into(),
                client_uuid: "22222222-3333-4444-8555-666666666666".into(),
                exit_base_names: vec!["US Reality 01".into(), "US Reality 01".into()],
            }),
            ..Default::default()
        };
        catalog.routing = Some(valid_routing.clone());
        catalog.routing_digest_version = Some(2);
        catalog.routing_sha256 = Some(routing_digest_v2(Some(&valid_routing)).unwrap());
        let nodes = validate_catalog(&catalog).unwrap();
        let (sanitized, dropped) = sanitize_routing(&valid_routing, &nodes);
        assert!(dropped.is_empty());
        assert_eq!(
            sanitized.unwrap().home_tunnel.unwrap().exit_base_names,
            vec!["US Reality 01".to_string()]
        );

        // Missing v2 version fails closed.
        let mut v1_catalog = catalog.clone();
        v1_catalog.routing_digest_version = None;
        assert_eq!(validate_catalog(&v1_catalog), Err(CatalogError::InvalidResponse));

        // Missing served routingSha256 on v2 (with or without homeTunnel) fails closed.
        let mut missing_v2_sha = catalog.clone();
        missing_v2_sha.routing_sha256 = None;
        assert_eq!(validate_catalog(&missing_v2_sha), Err(CatalogError::InvalidResponse));
        let mut cloud_only_v2 = catalog_with_yaml(4, &yaml);
        cloud_only_v2.routing_digest_version = Some(2);
        cloud_only_v2.routing_sha256 = None;
        assert_eq!(validate_catalog(&cloud_only_v2), Err(CatalogError::InvalidResponse));

        // Reusing any catalog VLESS exit UUID as homeTunnel.client_uuid fails closed before persistence.
        let mut reused_u_uuid = catalog.clone();
        let r_reused = CatalogRouting {
            home_tunnel: Some(CatalogHomeTunnel {
                home_exit_id: "he-1".into(),
                client_uuid: "9E107D9D-372B-4C81-8D2B-3F2D0A1B2C3D".into(),
                exit_base_names: vec!["US Reality 01".into()],
            }),
            ..Default::default()
        };
        reused_u_uuid.routing_sha256 = Some(routing_digest_v2(Some(&r_reused)).unwrap());
        reused_u_uuid.routing = Some(r_reused);
        assert_eq!(validate_catalog(&reused_u_uuid), Err(CatalogError::InvalidResponse));

        // Empty exitBaseNames fails closed.
        let mut empty_bases = catalog.clone();
        let r_empty = CatalogRouting {
            home_tunnel: Some(CatalogHomeTunnel {
                home_exit_id: "he-1".into(),
                client_uuid: "22222222-3333-4444-8555-666666666666".into(),
                exit_base_names: vec![],
            }),
            ..Default::default()
        };
        empty_bases.routing_sha256 = Some(routing_digest_v2(Some(&r_empty)).unwrap());
        empty_bases.routing = Some(r_empty);
        assert_eq!(validate_catalog(&empty_bases), Err(CatalogError::InvalidResponse));

        // Base exit named "Residential" collides with "Tono-Home-Residential" selector tag.
        let res_yaml = format!(
            "proxies:\n{}\n{}",
            NODE_YAML,
            NODE_YAML
                .replace("US Reality 01", "Residential")
                .replace("9e107d9d-372b-4c81-8d2b-3f2d0a1b2c3d", "77777777-7777-4777-8777-777777777777")
        );
        let mut res_collision = catalog_with_yaml(4, &res_yaml);
        let r_res = CatalogRouting {
            home_tunnel: Some(CatalogHomeTunnel {
                home_exit_id: "he-1".into(),
                client_uuid: "22222222-3333-4444-8555-666666666666".into(),
                exit_base_names: vec!["Residential".into()],
            }),
            ..Default::default()
        };
        res_collision.routing_digest_version = Some(2);
        res_collision.routing_sha256 = Some(routing_digest_v2(Some(&r_res)).unwrap());
        res_collision.routing = Some(r_res);
        assert_eq!(validate_catalog(&res_collision), Err(CatalogError::InvalidResponse));

        // Hysteria2-only or unknown exit name fails closed.
        for bad_base in ["US Reality 01 · hy2", "Missing Exit"] {
            let mut bad_catalog = catalog.clone();
            let r_bad = CatalogRouting {
                home_tunnel: Some(CatalogHomeTunnel {
                    home_exit_id: "he-1".into(),
                    client_uuid: "22222222-3333-4444-8555-666666666666".into(),
                    exit_base_names: vec![bad_base.into()],
                }),
                ..Default::default()
            };
            bad_catalog.routing_sha256 = Some(routing_digest_v2(Some(&r_bad)).unwrap());
            bad_catalog.routing = Some(r_bad);
            assert_eq!(validate_catalog(&bad_catalog), Err(CatalogError::InvalidResponse));
        }

        // `homeTunnel` overrides `homeSocks5` / `homeProxy` cleanly in `sanitize_routing`.
        let mixed = CatalogRouting {
            home_proxy: Some("US Reality 01".into()),
            home_socks5: Some(home_socks5()),
            home_tunnel: valid_routing.home_tunnel.clone(),
            ..Default::default()
        };
        let (sanitized_mixed, _) = sanitize_routing(&mixed, &nodes);
        let sanitized_mixed = sanitized_mixed.unwrap();
        assert!(sanitized_mixed.home_tunnel.is_some());
        assert_eq!(sanitized_mixed.home_socks5, None);
        assert_eq!(sanitized_mixed.home_proxy, None);
    }
}

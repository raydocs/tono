//! Tono account API: wire models and client logic.
//!
//! The crate ships no HTTP stack: [`HttpTransport`] abstracts request →
//! response so the Windows app can plug in its own client (which must then
//! enforce §1's transport rules: https/443 only, no redirects, no cookies,
//! 2 MiB response cap, 30 s connect / 45 s total timeouts). Everything
//! above the wire — Bearer handling, 401 → refresh once + retry, refresh
//! coalescing, error-envelope mapping, and the bounded mainland-link
//! transport retry — lives here.

use async_trait::async_trait;
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use uuid::Uuid;

use crate::catalog::ExitCatalogResponse;
use crate::credentials::{CredentialError, CredentialStore};

pub const DEFAULT_BASE_URL: &str = "https://api.afk.ccwu.cc";
pub const API_PREFIX: &str = "api/v1/";
pub const DEFAULT_DEVICE_NAME: &str = "Windows PC";
/// Default device allowance; the server may override per user (§2).
pub const DEFAULT_DEVICE_LIMIT: u32 = 2;

/// Endpoint paths relative to `/api/v1/` (§1).
pub mod endpoints {
    pub const AUTH_METHODS: &str = "auth/methods";
    pub const EMAIL_START: &str = "auth/email/start";
    pub const EMAIL_VERIFY: &str = "auth/email/verify";
    pub const REFRESH: &str = "auth/refresh";
    pub const LOGOUT: &str = "auth/logout";
    pub const ME: &str = "me";
    pub const DEVICES: &str = "devices";
    pub const EXIT_CATALOG: &str = "exit-catalog";
    pub const TRAFFIC_POLICY: &str = "traffic-policy";
    /// User-initiated diagnostics upload (never automatic; see
    /// [`super::DiagnosticsReport`]).
    pub const DIAGNOSTICS_REPORTS: &str = "diagnostics/reports";
    /// Periodic testing timeline windows (client default-on, user-disableable).
    pub const TELEMETRY_WINDOWS: &str = "telemetry/windows";
    /// One classified connect failure, posted the moment it happens. This is
    /// not the 3.5 raw connection log: the body is the same `connectFail`
    /// shape the periodic window already carries (stage, code, node).
    pub const TELEMETRY_FAILURES: &str = "telemetry/failures";
    /// Privacy-safe diagnostics bundle (version, session, chain, DNS, allowlisted
    /// AI routes). Not the raw hostname log. Direct POST on the pinned API client.
    pub const TELEMETRY_DIAGNOSTICS: &str = "telemetry/diagnostics";
    /// Raw audit-log segments for the test programme. Unlike
    /// [`DIAGNOSTICS_REPORTS`] this carries hostnames, process paths and routes,
    /// so it is gated on its own product toggle and its own disclosure.
    pub const DIAGNOSTICS_LOGS: &str = "diagnostics/logs";
    pub fn device(id: &str) -> String {
        format!("devices/{id}")
    }
}

/// Coarse classification of a control-plane transport failure, driving the
/// bounded retry policy (§1). The retryable kinds are exactly the ones
/// where the request provably never reached the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    /// Name resolution failed (provably never delivered).
    Dns,
    /// TCP connect failed. The reqwest classifier maps its `is_connect()`
    /// here, covering DNS resolution *and* TCP connect — no finer split is
    /// available, and in either phase HTTP bytes provably never went out.
    Connect,
    /// TLS handshake/validation failed (bytes may have flowed; never retry).
    Tls,
    /// Any timeout (may have been delivered; POSTs must never retry it).
    Timeout,
    /// Anything else.
    Other,
}

/// The bounded retry policy for the mainland link (§1): one retry per
/// logical request, only when the request provably never reached the
/// server. GET/HEAD retry on any transport kind (idempotent reads); POST
/// and DELETE retry only on Dns/Connect — a timeout or TLS failure may
/// already have delivered the bytes, and codes/tokens must never be sent
/// twice. Status responses (4xx/5xx), parse failures, and InvalidResponse
/// never reach this predicate.
pub fn should_retry_transport(method: HttpMethod, kind: TransportKind) -> bool {
    match method {
        HttpMethod::Get => true,
        HttpMethod::Post | HttpMethod::Delete => {
            matches!(kind, TransportKind::Dns | TransportKind::Connect)
        }
    }
}

/// One control-plane path's part of the combined failure message when no path answered.
///
/// The macOS client's wording (#1464), `label[detail]` joined by `; `, with the time that path
/// took in front of the detail: `pinned[10012ms connect: ...]`. `label` is the path's
/// `X-Tono-Path` value (`system_dns`, `pinned`, `relay`). The sign-in screen lists each path
/// from the label, the elapsed time and the leading classification word only; the rest of the
/// detail (which can carry request URLs) is never shown or copied there.
pub fn path_failure(label: &str, elapsed: Duration, detail: &str) -> String {
    format!("{label}[{}ms {detail}]", elapsed.as_millis())
}

/// Interval between a failed attempt and its single retry (500 ms; there
/// is no `waitsForConnectivity` equivalent — this partially covers it).
pub const TRANSPORT_RETRY_DELAY: Duration = Duration::from_millis(500);
/// Renew an access token this many seconds before its JWT `exp`. A token
/// whose payload cannot be read keeps the 401-after-expiry path instead of
/// guessing a lifetime.
pub const ACCESS_TOKEN_RENEWAL_WINDOW_SECS: i64 = 60;

/// `exp` from a JWT payload, or `None` when the token is not a readable JWT.
pub fn access_token_expiry_unix(token: &str) -> Option<i64> {
    let mut parts = token.split('.');
    let header = parts.next()?;
    let payload = parts.next()?;
    let signature = parts.next()?;
    if header.is_empty() || payload.is_empty() || signature.is_empty() || parts.next().is_some() {
        return None;
    }
    use base64::Engine as _;
    let mut padded = payload.replace('-', "+").replace('_', "/");
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded)
        .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let exp = json.get("exp")?;
    let value = exp
        .as_i64()
        .or_else(|| exp.as_u64().and_then(|n| i64::try_from(n).ok()))?;
    (value > 0).then_some(value)
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Parity with the macOS `TonoAPIClient.APIError`, plus `InvalidInput` for
/// client-side validation and `Credentials` for store failures.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApiError {
    #[error("Tono service is not configured.")]
    InvalidConfiguration,
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("could not reach Tono: {message}")]
    Transport {
        kind: TransportKind,
        message: String,
    },
    #[error("your session has expired; please sign in again")]
    Unauthorized,
    /// `auth/email/verify` refused the code: it is wrong, already used, or
    /// past its validity window. No session is involved, so this must not
    /// read as an expired session (#595).
    #[error("that sign-in code is wrong or expired; request a new one")]
    InvalidOrExpiredCode,
    #[error("this account does not have permission for that action")]
    Forbidden,
    /// HTTP 403 `ACCOUNT_EXPIRED` / `QUOTA_EXCEEDED` (decision 133) or `ENTITLEMENT_REQUIRED`
    /// (an account that has no plan yet): the code was right, but the account has no active
    /// plan. Names the code so the sign-in screen says so instead of "the sign-in service is
    /// unavailable".
    #[error("this Tono plan is not active ({0})")]
    PlanInactive(String),
    #[error("the requested item no longer exists")]
    NotFound,
    #[error("this Tono account has reached its device allowance; revoke another device first")]
    DeviceLimit,
    /// HTTP 429. Distinct from the generic `Server` bucket so a caller can
    /// say "wait and try again" instead of "something broke" — the
    /// diagnostics upload is the first endpoint the server rate-limits.
    #[error("too many requests; please wait and try again")]
    RateLimited { retry_after_secs: Option<u64> },
    #[error("server error {status}: {message}")]
    Server { status: u16, message: String },
    /// HTTP 503 `EXIT_IDENTITY_PROPAGATING`: this device's exit identity is
    /// not yet acknowledged by every served exit. Transient by design, so a
    /// caller retries soon instead of waiting for its normal period.
    #[error("your secure exit identity is still being prepared; Tono will retry shortly")]
    ExitIdentityPropagating,
    #[error("Tono returned an invalid response")]
    InvalidResponse,
    #[error("credential store failed: {0}")]
    Credentials(String),
}

impl From<CredentialError> for ApiError {
    fn from(err: CredentialError) -> Self {
        ApiError::Credentials(err.to_string())
    }
}

// ---- Account rules (§2, parity with TonoAccountRules.swift) ----

/// Trim + lowercase.
pub fn normalize_email(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// Exactly one `@`, non-empty local part, a dot in the domain.
pub fn is_valid_email(raw: &str) -> bool {
    let normalized = normalize_email(raw);
    let parts: Vec<&str> = normalized.split('@').collect();
    parts.len() == 2 && !parts[0].is_empty() && parts[1].contains('.')
}

/// Trim; empty becomes the platform default; capped at 80 chars.
pub fn normalize_device_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = if trimmed.is_empty() {
        DEFAULT_DEVICE_NAME
    } else {
        trimmed
    };
    base.chars().take(80).collect()
}

/// Lowercase canonical UUID. Generated on first run, then persisted (§2).
pub fn new_installation_id() -> String {
    Uuid::new_v4().to_string()
}

/// Validate and canonicalize an installation id (lowercase hyphenated UUID).
pub fn normalize_installation_id(raw: &str) -> Result<String, ApiError> {
    let lowered = raw.trim().to_lowercase();
    Uuid::parse_str(&lowered)
        .map(|uuid| uuid.to_string())
        .map_err(|_| ApiError::InvalidInput("installation id must be a UUID".to_string()))
}

// ---- Wire models (§1/§2; optional fields tolerate additive server changes) ----

/// Display-only timestamp fields arrive as epoch seconds (number or numeric
/// string); ISO strings the core cannot parse without a datetime crate are
/// dropped instead of failing the whole decode.
fn de_opt_epoch<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        serde_json::Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float as i64)),
        serde_json::Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct User {
    pub id: String,
    pub email: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(rename = "deviceLimit", default)]
    pub device_limit: Option<i64>,
    #[serde(rename = "quotaBytes", default)]
    pub quota_bytes: Option<i64>,
    #[serde(rename = "usageBytes", default)]
    pub usage_bytes: Option<i64>,
    #[serde(rename = "expiresAt", default, deserialize_with = "de_opt_epoch")]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub suspended: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
    #[serde(rename = "installationId", default)]
    pub installation_id: Option<String>,
    #[serde(rename = "createdAt", default, deserialize_with = "de_opt_epoch")]
    pub created_at: Option<i64>,
    #[serde(rename = "lastSeenAt", default, deserialize_with = "de_opt_epoch")]
    pub last_seen_at: Option<i64>,
    #[serde(rename = "confirmedAt", default, deserialize_with = "de_opt_epoch")]
    pub confirmed_at: Option<i64>,
    #[serde(default)]
    pub current: Option<bool>,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenResponse {
    #[serde(rename = "accessToken")]
    pub access_token: String,
    #[serde(rename = "refreshToken")]
    pub refresh_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthResponse {
    #[serde(rename = "accessToken")]
    pub access_token: String,
    #[serde(rename = "refreshToken", default)]
    pub refresh_token: Option<String>,
    pub user: User,
    #[serde(default)]
    pub device: Option<Device>,
}

/// The worker may wrap auth payloads as `{auth: ...}`; accept both that
/// envelope and the legacy unwrapped response (parity with
/// `TonoAuthEnvelope`).
pub fn decode_auth_response(body: &[u8]) -> Result<AuthResponse, ApiError> {
    #[derive(Deserialize)]
    struct Envelope {
        auth: Option<AuthResponse>,
    }
    if let Ok(envelope) = serde_json::from_slice::<Envelope>(body)
        && let Some(auth) = envelope.auth {
            return Ok(auth);
        }
    serde_json::from_slice::<AuthResponse>(body).map_err(|_| ApiError::InvalidResponse)
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EmailStartRequest {
    pub email: String,
    #[serde(rename = "deviceName")]
    pub device_name: String,
    #[serde(rename = "installationId")]
    pub installation_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmailChallengeResponse {
    #[serde(rename = "challengeId")]
    pub challenge_id: String,
    #[serde(rename = "expiresIn")]
    pub expires_in: i64,
    pub message: String,
    /// The same global mail state as `auth/methods`, computed after this request. Absent on
    /// older servers (`None`): the caller keeps what it read before. Never about this address.
    #[serde(rename = "publicSignup", default, skip_serializing_if = "Option::is_none")]
    pub public_signup: Option<bool>,
    #[serde(rename = "signupPaused", default, skip_serializing_if = "Option::is_none")]
    pub signup_paused: Option<bool>,
    #[serde(rename = "deliveryDegraded", default, skip_serializing_if = "Option::is_none")]
    pub delivery_degraded: Option<bool>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EmailVerifyRequest {
    #[serde(rename = "challengeId")]
    pub challenge_id: String,
    pub code: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RefreshRequest {
    #[serde(rename = "refreshToken")]
    pub refresh_token: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LogoutRequest {
    // The server treats an explicit JSON `null` as a validation error (400)
    // rather than an omitted field, so None must skip serialization entirely.
    #[serde(rename = "refreshToken", skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MeResponse {
    pub user: User,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DevicesResponse {
    pub devices: Vec<Device>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthMethod {
    pub enabled: bool,
    #[serde(rename = "clientId", default)]
    pub client_id: Option<String>,
    /// `email.publicSignup` (decision 138): whether any address may create an account. A
    /// global setting, never an answer about one address; absent on older servers = false.
    #[serde(rename = "publicSignup", default)]
    pub public_signup: bool,
    /// `email.signupPaused`: open registration is on but today's new-address code budget is
    /// spent. Global, never about one address; absent = false.
    #[serde(rename = "signupPaused", default)]
    pub signup_paused: bool,
    /// `email.deliveryDegraded`: the mail provider failed recently. Provider-side and global,
    /// never about one recipient; absent = false.
    #[serde(rename = "deliveryDegraded", default)]
    pub delivery_degraded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthMethodsResponse {
    pub email: AuthMethod,
    pub apple: AuthMethod,
    pub google: AuthMethod,
}

// ---- Diagnostics upload (user-initiated only) ----
//
// THE ONE PLACE the diagnostics wire contract is spelled. If the server's
// intake disagrees, change it *here* — nothing else declares these names.
//
// `POST /api/v1/diagnostics/reports`, Bearer-authorized (the report is tied
// to the signed-in account; that is stated in the UI before the upload).
//
// Request body:
//
// ```json
// {"report": {
//   "schemaVersion": 1,                       // number
//   "reportedAtMs": 1712345678901,            // number, epoch ms, client clock
//   "appVersion": "0.0.3",                    // string
//   "osVersion": "Windows 11 Pro 23H2",       // string
//   "osArch": "x86_64",                       // string
//   "serviceProtocol": "1.14",                // string "epoch.revision" | null
//   "serviceBuild": "2.6.2",                  // string | null
//   "uiState": "protectedOffline",            // string
//   "accountState": "ready",                  // string
//   "selectedServer": "US West 1",            // string (catalog display name) | null
//   "catalogRevision": 12,                    // number | null
//   "killSwitchMode": "blocked",              // string | null
//   "killSwitchWanted": true,                 // bool | null
//   "killSwitchLive": false,                  // bool | null
//   "killSwitchLastError": "…",               // string | null (redacted)
//   "dnsEnabled": true,                       // bool | null
//   "dnsLastError": "…",                      // string | null (redacted)
//   "failedStage": "securingDNS",             // string | null
//   "error": "…",                             // string | null (redacted)
//   "retryAttempt": 2,                        // number
//   "totalElapsedMs": 4600,                   // number | null
//   "steps": [                                // array
//     {"key": "preparing", "state": "completed", "elapsedMs": 1200}
//   ],
//   "virtualAdapters": ["hyperV", "wsl"],     // array of fixed class strings
//   "auditLogPath": "%USERPROFILE%\\…\\traffic-audit.jsonl",     // string
//   "serviceLogPath": "C:\\ProgramData\\Tono\\logs\\tono-service.log" // string
// }}
// ```
//
// Response body: `{"referenceCode": "TON-4F2K-9QX1", "receivedAt": 1712345678}`
// — `receivedAt` is optional and display-only; `referenceCode` is required
// and non-empty (an empty one is an [`ApiError::InvalidResponse`]).
//
// PRIVACY: every field is enumerated below by hand. The struct is a
// whitelist, never a projection of product state — adding a field here is
// the only way to add a field to the upload, and the app-side builder
// (`tono::diagnostics`) has the tests that prove it.

/// One connect step as uploaded (mirrors the UI's step record minus its
/// localized label, which the server has no use for).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsStep {
    pub key: String,
    /// "pending" | "current" | "completed" | "failed".
    pub state: String,
    pub elapsed_ms: Option<u64>,
}

/// The whitelisted diagnostics payload. See the module comment above for the
/// exact JSON. NOTHING may be added here without also being added to the
/// app-side allow-list test.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsReport {
    pub schema_version: u32,
    pub reported_at_ms: i64,
    pub app_version: String,
    pub os_version: String,
    pub os_arch: String,
    pub service_protocol: Option<String>,
    pub service_build: Option<String>,
    pub ui_state: String,
    pub account_state: String,
    pub selected_server: Option<String>,
    pub catalog_revision: Option<i64>,
    pub kill_switch_mode: Option<String>,
    pub kill_switch_wanted: Option<bool>,
    pub kill_switch_live: Option<bool>,
    pub kill_switch_last_error: Option<String>,
    pub dns_enabled: Option<bool>,
    pub dns_last_error: Option<String>,
    pub failed_stage: Option<String>,
    pub error: Option<String>,
    pub retry_attempt: u32,
    pub total_elapsed_ms: Option<u64>,
    pub steps: Vec<DiagnosticsStep>,
    pub virtual_adapters: Vec<String>,
    pub audit_log_path: String,
    pub service_log_path: String,
}

/// The current [`DiagnosticsReport`] schema. Bump when a field is added or
/// its meaning changes, so the intake can tell payload generations apart.
pub const DIAGNOSTICS_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize)]
struct DiagnosticsReportRequest<'a> {
    report: &'a DiagnosticsReport,
}

/// The intake's answer: a short human-readable code the user reads out to
/// support.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsReceipt {
    pub reference_code: String,
    #[serde(default, deserialize_with = "de_opt_epoch")]
    pub received_at: Option<i64>,
}

// ---- Periodic telemetry window (default-on while testing) ----
//
// Separate from diagnostics_reports: no support reference code, higher
// cadence (~20 minutes), short event slice for ban/network forensics.
// The client must never put emails or secrets in `events`.

/// One audit event line in a telemetry window (already redacted/filtered).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryEvent {
    pub ts: i64,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Enum-safe route outcome for aggregate protected-destination evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// Enum-safe destination category for latest protected-route evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counter: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_pid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_pid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domains: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_domains: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wechat_tcp: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_tcp: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub udp: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_up: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_down: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wanted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
}

/// Bytes attributed to each route over one telemetry window (a delta since the
/// previous successful upload, not a lifetime total). Keys are the only ones
/// the Worker accepts: `cloud`, `residential`, `direct`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BytesByRoute {
    pub cloud: u64,
    pub residential: u64,
    pub direct: u64,
}

/// Coverage of the route counters, independent of the short event lookback.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RouteBytesInterval {
    pub start_ms: i64,
    pub end_ms: i64,
}

/// Whitelisted periodic timeline window body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryWindowReport {
    pub schema_version: u32,
    pub kind: String,
    pub window_start_ms: i64,
    pub window_end_ms: i64,
    pub app_version: String,
    pub os_version: String,
    pub os_arch: String,
    pub ui_state: String,
    pub account_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kill_switch_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kill_switch_wanted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kill_switch_live: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_enabled: Option<bool>,
    /// HTTP generate_204 through the selected exit. Independent of tcp_delay_ms.
    /// Ops must never treat this as ping-to-node; the two numbers are different paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_delay_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_delay_at_ms: Option<i64>,
    /// TCP connect to the selected node's :443.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_delay_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_delay_at_ms: Option<i64>,
    /// Named rather than guessed from `os_version` on the Worker; the guess is
    /// for clients that predate the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// Window delta of bytes by route. Omitted when the client has no ledger
    /// snapshot. The Worker refuses any key other than `cloud`/`residential`/`direct`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_by_route: Option<BytesByRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_bytes_interval: Option<RouteBytesInterval>,
    pub event_count: u32,
    pub events_dropped: u32,
    pub events: Vec<TelemetryEvent>,
}

pub const TELEMETRY_SCHEMA_VERSION: u32 = 1;
pub const TELEMETRY_KIND_PERIODIC_WINDOW: &str = "periodic_window";
/// Fallback `code` when the diagnostic string has no `TONO_*` / `CORE_*`
/// token. Matches macOS `ProtectedFailureCode.unknownClassifiedFailure`.
pub const UNKNOWN_CLASSIFIED_FAILURE: &str = "UNKNOWN_CLASSIFIED_FAILURE";

/// One failed connect attempt, in the shape `telemetry/failures` accepts.
/// Posted the moment it happens so the customer timeline does not wait for
/// the next periodic window. Optionals that were not set stay off the wire.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConnectFailureReport {
    pub ts: i64,
    pub stage: String,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub node: String,
    pub app_version: String,
    pub os_version: String,
    pub os_arch: String,
    pub platform: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub core_errors: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcp_delay_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_delay_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConnectFailureReceipt {
    pub accepted: bool,
}

fn clip_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

impl ConnectFailureReport {
    /// Clip and drop fields the Worker would 400, without inventing keys.
    pub fn for_wire(&self) -> Result<Self, ApiError> {
        let stage = clip_chars(self.stage.trim(), 40);
        let code = clip_chars(self.code.trim(), 80);
        let node = clip_chars(self.node.trim(), 120);
        if stage.is_empty() || code.is_empty() || node.is_empty() {
            return Err(ApiError::InvalidInput(
                "connect failure report needs stage, code, and node".to_string(),
            ));
        }
        let error = self.error.as_ref().and_then(|value| {
            let clipped = clip_chars(value.trim(), 200);
            (!clipped.is_empty()).then_some(clipped)
        });
        let core_errors = self.core_errors.as_ref().and_then(|lines| {
            let clipped: Vec<String> = lines
                .iter()
                .filter(|line| !line.is_empty())
                .take(20)
                .map(|line| clip_chars(line, 200))
                .filter(|line| !line.is_empty())
                .collect();
            (!clipped.is_empty()).then_some(clipped)
        });
        let transport = self.transport.as_deref().and_then(|value| match value {
            "tcp" | "hy2" => Some(value.to_string()),
            _ => None,
        });
        Ok(Self {
            ts: self.ts,
            stage,
            code,
            error,
            node,
            app_version: clip_chars(&self.app_version, 40),
            os_version: clip_chars(&self.os_version, 80),
            os_arch: clip_chars(&self.os_arch, 32),
            platform: clip_chars(&self.platform, 20),
            core_errors,
            tcp_delay_ms: self.tcp_delay_ms,
            exit_delay_ms: self.exit_delay_ms,
            transport,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
struct TelemetryWindowRequest<'a> {
    window: &'a TelemetryWindowReport,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryWindowReceipt {
    pub id: String,
    #[serde(default, deserialize_with = "de_opt_epoch")]
    pub received_at: Option<i64>,
    #[serde(default)]
    pub route_bytes_interval_version: Option<u32>,
}

/// Server error envelope `{error:{message,code}}` (§1).
#[derive(Debug, Clone, Deserialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}

#[derive(Debug, Clone, Deserialize)]
struct ErrorBody {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    code: Option<String>,
}

// ---- Transport abstraction ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Delete,
}

/// Server bound for one gzip segment, matching the column CHECK it is stored
/// under. A client wanting to send more splits into further segments rather than
/// having one truncated.
pub const MAX_DIAGNOSTICS_LOG_SEGMENT_BYTES: usize = 2 * 1024 * 1024;

/// One gzip segment of the local audit log, with the metadata the server needs
/// to place it in a session's sequence.
#[derive(Debug, Clone, Copy)]
pub struct DiagnosticsLogSegment<'a> {
    pub session_id: &'a str,
    pub sequence: u32,
    pub line_count: u32,
    pub client_version: &'a str,
    pub os_version: &'a str,
    pub gzip: &'a [u8],
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsLogReceipt {
    pub segment: DiagnosticsLogReceiptSegment,
    /// Older stored receipts omit this field. An explicit no-store response is
    /// not an acknowledgement, even though its HTTP status is successful.
    pub stored: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsLogReceiptSegment {
    pub id: String,
    pub received_at: i64,
}

/// Trims a header value to printable ASCII within a length bound.
///
/// A Windows build string can carry anything the OS reports; the server rejects
/// a control character outright, so a value is cleaned here rather than turning
/// an unusual OS string into a failed upload.
fn bounded_header(value: &str, max: usize) -> String {
    let cleaned: String = value
        .chars()
        .filter(|c| c.is_ascii() && *c >= ' ' && *c != '\u{7f}')
        .take(max)
        .collect();
    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

/// One control-plane request, fully built (URL = base + `/api/v1/` + path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiRequest {
    pub method: HttpMethod,
    pub url: String,
    pub bearer: Option<String>,
    pub json_body: Option<String>,
    /// Pre-encoded body with its own content type, for the one upload that is
    /// not JSON. Mutually exclusive with `json_body`: a request carrying both
    /// would leave the content type up to whichever branch the transport
    /// happened to check first, so the constructor below never sets both.
    pub binary_body: Option<BinaryBody>,
    /// Extra request headers, already validated by the caller. Bounded and
    /// ASCII-only so a transport can set them without further screening.
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryBody {
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiResponse {
    pub retry_after_secs: Option<u64>,
    pub status: u16,
    pub body: Vec<u8>,
}

/// The platform HTTP stack. Implementations must enforce §1's transport
/// rules (https/443, no redirects, no cookies, 2 MiB cap, timeouts).
#[async_trait]
pub trait HttpTransport: Send + Sync {
    async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiError>;
}

/// Lets an `Arc<T>` serve as the transport so tests can share a mock.
#[async_trait]
impl<T: HttpTransport + ?Sized> HttpTransport for Arc<T> {
    async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiError> {
        (**self).send(request).await
    }
}

// ---- Client ----

enum CurrentToken {
    Use { token: String, epoch: u64 },
    RefreshSoon { token: String, epoch: u64 },
    RefreshExpired { epoch: u64 },
}

#[derive(Debug, Default)]
struct AuthState {
    access_token: Option<String>,
    /// JWT `exp` of `access_token`, when the payload is readable.
    access_token_expiry: Option<i64>,
    /// Bumped on every successful refresh so a waiter can tell a fresh
    /// token from the one its request failed with.
    epoch: u64,
    /// Unlike token refresh, adopt/logout invalidate raw-log ownership. Never
    /// replay the previous account's payload using a replacement account token.
    identity_epoch: u64,
}

/// The server's answer about this session (#582), classified once per
/// exchange that carried it: a bearer request or `auth/refresh`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionVerdict {
    /// 2xx: the server accepted the session.
    Verified,
    /// The server refused the session: `auth/refresh` or a replay with a
    /// freshly refreshed token answered 401, or a session request answered
    /// 403 with an entitlement code. A first attempt's 401 is only a stale access token.
    Refused { code: Option<String> },
    /// Any other 403: this request was not allowed; the session stands.
    Forbidden,
}

/// Where [`ApiClient`] reports [`SessionVerdict`]s. `identity_epoch` is the
/// identity the request was made under; a verdict for a retired identity is
/// never reported. Called on the request path, so it must not block.
pub trait SessionVerdictSink: Send + Sync {
    /// Called with the client's identity lock held: must not block or call
    /// back into the client.
    fn report(&self, identity_epoch: u64, verdict: SessionVerdict);
}

/// 403 codes that refuse the session itself rather than one request (parity with the macOS
/// `TonoAPIClient.entitlementCodes`).
const ENTITLEMENT_CODES: &[&str] = &[
    "ACCOUNT_DISABLED",
    "ACCOUNT_EXPIRED",
    "ACCOUNT_SUSPENDED",
    "ENTITLEMENT_REQUIRED",
    "QUOTA_EXCEEDED",
    "USER_DISABLED",
];

/// How one exchange's answer bears on the session (#582).
#[derive(Debug, Clone, Copy)]
enum SessionUse {
    /// No session: sign-in endpoints.
    None,
    /// A first attempt with the held access token. Its 401 only means the
    /// token is stale; the refresh that follows answers for the session.
    Bearer(u64),
    /// `auth/refresh`, or a replay with a freshly refreshed token: a 401 here
    /// is the server refusing the session.
    Decisive(u64),
}

impl SessionUse {
    fn classify(self, response: &ApiResponse) -> Option<(u64, SessionVerdict)> {
        let (identity, decisive) = match self {
            SessionUse::None => return None,
            SessionUse::Bearer(identity) => (identity, false),
            SessionUse::Decisive(identity) => (identity, true),
        };
        let code = || {
            serde_json::from_slice::<ErrorEnvelope>(&response.body)
                .ok()
                .and_then(|env| env.error.code)
        };
        let verdict = match response.status {
            200..=299 => SessionVerdict::Verified,
            401 if decisive => SessionVerdict::Refused { code: code() },
            403 => match code() {
                Some(code) if ENTITLEMENT_CODES.contains(&code.as_str()) => SessionVerdict::Refused { code: Some(code) },
                _ => SessionVerdict::Forbidden,
            },
            _ => return None,
        };
        Some((identity, verdict))
    }
}

/// Account API client (§1): Bearer injection, one refresh-and-retry on 401,
/// and refresh coalescing — concurrent refreshes share a single in-flight
/// request (parity with the macOS shared `refreshTask`).
pub struct ApiClient<T: HttpTransport, S: CredentialStore> {
    transport: T,
    credentials: Arc<S>,
    base_url: String,
    state: tokio::sync::Mutex<AuthState>,
    refresh_lock: tokio::sync::Mutex<()>,
    verdict_sink: Option<Arc<dyn SessionVerdictSink>>,
}

impl<T: HttpTransport, S: CredentialStore> ApiClient<T, S> {
    pub fn new(base_url: &str, transport: T, credentials: Arc<S>) -> Result<Self, ApiError> {
        Ok(Self {
            transport,
            credentials,
            base_url: validate_base_url(base_url)?,
            state: tokio::sync::Mutex::new(AuthState::default()),
            refresh_lock: tokio::sync::Mutex::new(()),
            verdict_sink: None,
        })
    }

    /// Install the sink that receives every classified server answer.
    pub fn with_verdict_sink(mut self, sink: Arc<dyn SessionVerdictSink>) -> Self {
        self.verdict_sink = Some(sink);
        self
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Install tokens from a completed sign-in (§2). The refresh token, when
    /// present, is persisted; the access token lives in memory only.
    pub async fn adopt(&self, auth: &AuthResponse) -> Result<(), ApiError> {
        // Adoption and logout's conditional wipe share one identity critical section.
        let mut state = self.state.lock().await;
        if let Some(refresh) = &auth.refresh_token {
            self.credentials.set_refresh_token(refresh)?;
        }
        state.access_token = Some(auth.access_token.clone());
        state.access_token_expiry = access_token_expiry_unix(&auth.access_token);
        state.epoch += 1;
        state.identity_epoch = state.identity_epoch.wrapping_add(1);
        Ok(())
    }

    /// The token to send, renewed first when it is about to expire.
    async fn current_access_token(&self, identity: u64) -> Result<(String, u64), ApiError> {
        let decision = {
            let state = self.state.lock().await;
            if state.identity_epoch != identity {
                return Err(ApiError::Unauthorized);
            }
            match &state.access_token {
                Some(token) => match state.access_token_expiry {
                    None => CurrentToken::Use {
                        token: token.clone(),
                        epoch: state.epoch,
                    },
                    Some(expiry) => {
                        let now = unix_now_secs();
                        if expiry <= now {
                            CurrentToken::RefreshExpired { epoch: state.epoch }
                        } else if expiry - now <= ACCESS_TOKEN_RENEWAL_WINDOW_SECS {
                            CurrentToken::RefreshSoon {
                                token: token.clone(),
                                epoch: state.epoch,
                            }
                        } else {
                            CurrentToken::Use {
                                token: token.clone(),
                                epoch: state.epoch,
                            }
                        }
                    }
                },
                None => CurrentToken::RefreshExpired {
                    epoch: state.epoch,
                },
            }
        };
        match decision {
            CurrentToken::Use { token, epoch } => Ok((token, epoch)),
            CurrentToken::RefreshSoon { token, epoch } => {
                match self.refresh_access_token(epoch, identity).await {
                    Ok(renewed) => {
                        let epoch = self.state.lock().await.epoch;
                        Ok((renewed, epoch))
                    }
                    Err(_) => Ok((token, epoch)),
                }
            }
            CurrentToken::RefreshExpired { epoch } => {
                {
                    let mut state = self.state.lock().await;
                    if state.epoch == epoch {
                        state.access_token = None;
                        state.access_token_expiry = None;
                    }
                }
                let token = self.refresh_access_token(epoch, identity).await?;
                let epoch = self.state.lock().await.epoch;
                Ok((token, epoch))
            }
        }
    }

    pub async fn auth_methods(&self) -> Result<AuthMethodsResponse, ApiError> {
        let body = self
            .call(HttpMethod::Get, endpoints::AUTH_METHODS, None, &[], None, SessionUse::None)
            .await?;
        decode_json(&body)
    }

    /// `POST auth/email/start` with normalized account fields (§2).
    pub async fn start_email_sign_in(
        &self,
        email: &str,
        device_name: &str,
        installation_id: &str,
    ) -> Result<EmailChallengeResponse, ApiError> {
        let email = normalize_email(email);
        if !is_valid_email(&email) {
            return Err(ApiError::InvalidInput("invalid email address".to_string()));
        }
        let request = EmailStartRequest {
            email,
            device_name: normalize_device_name(device_name),
            installation_id: normalize_installation_id(installation_id)?,
        };
        let body = serde_json::to_string(&request).map_err(|_| ApiError::InvalidResponse)?;
        let response = self
            .call(HttpMethod::Post, endpoints::EMAIL_START, Some(body), &[], None, SessionUse::None)
            .await?;
        decode_json(&response)
    }

    /// `POST auth/email/verify`; tolerates the `{auth: ...}` envelope.
    pub async fn verify_email_sign_in(
        &self,
        challenge_id: &str,
        code: &str,
    ) -> Result<AuthResponse, ApiError> {
        let request = EmailVerifyRequest {
            challenge_id: challenge_id.to_string(),
            code: code.to_string(),
        };
        let body = serde_json::to_string(&request).map_err(|_| ApiError::InvalidResponse)?;
        let response = self
            .call(HttpMethod::Post, endpoints::EMAIL_VERIFY, Some(body), &[], None, SessionUse::None)
            .await?;
        decode_auth_response(&response)
    }

    pub async fn me(&self) -> Result<MeResponse, ApiError> {
        let body = self
            .authorized(HttpMethod::Get, endpoints::ME, None)
            .await?;
        decode_json(&body)
    }

    pub async fn devices(&self) -> Result<DevicesResponse, ApiError> {
        let body = self
            .authorized(HttpMethod::Get, endpoints::DEVICES, None)
            .await?;
        decode_json(&body)
    }

    /// Download the signed exit catalog YAML (`GET /api/v1/exit-catalog`).
    pub async fn exit_catalog(&self) -> Result<ExitCatalogResponse, ApiError> {
        self.exit_catalog_with_capabilities(false).await
    }

    /// Download the signed exit catalog YAML, advertising `node-home` only when
    /// both app binary and installed privileged Service support it (RFC §3.3).
    pub async fn exit_catalog_with_capabilities(
        &self,
        accept_node_home: bool,
    ) -> Result<ExitCatalogResponse, ApiError> {
        let headers = catalog_accept_headers_with_node_home(accept_node_home);
        let body = self
            .authorized_with_headers(HttpMethod::Get, endpoints::EXIT_CATALOG, None, headers)
            .await?;
        decode_json(&body)
    }

    /// `GET traffic-policy`: the cloud WeChat-DIRECT routing policy (digest
    /// + revision semantics identical to the exit catalog).
    pub async fn traffic_policy(
        &self,
    ) -> Result<crate::policy::TonoTrafficPolicyResponse, ApiError> {
        let body = self
            .authorized(HttpMethod::Get, endpoints::TRAFFIC_POLICY, None)
            .await?;
        decode_json(&body)
    }

    /// `POST diagnostics/reports`: upload one user-initiated diagnostics
    /// report and return its support reference code.
    ///
    /// This call exists *only* on a path the user explicitly took. There is
    /// no automatic, scheduled, or crash-triggered caller, and adding one
    /// would break the product's stated privacy posture.
    ///
    /// It rides the ordinary authorized transport on purpose: while the kill
    /// switch has the machine blocked, the WFP bootstrap policy still permits
    /// the pinned API IPs on TCP/443, so this upload works in exactly the
    /// situation ("no other connectivity") that produces the reports worth
    /// having. As a POST it inherits the Dns/Connect-only transport retry —
    /// a timeout is never resent, so a delivered report cannot be duplicated.
    pub async fn upload_diagnostics_report(
        &self,
        report: &DiagnosticsReport,
    ) -> Result<DiagnosticsReceipt, ApiError> {
        let identity = self.diagnostics_log_identity().await;
        self.upload_diagnostics_report_for_identity(report, identity).await
    }

    pub async fn upload_diagnostics_report_for_identity(
        &self, report: &DiagnosticsReport, identity: u64,
    ) -> Result<DiagnosticsReceipt, ApiError> {
        let body = serde_json::to_string(&DiagnosticsReportRequest { report })
            .map_err(|_| ApiError::InvalidResponse)?;
        let response = self
            .authorized_for_identity(HttpMethod::Post, endpoints::DIAGNOSTICS_REPORTS, Some(body), Vec::new(), identity)
            .await?;
        let receipt: DiagnosticsReceipt = decode_json(&response)?;
        // A receipt with no code is useless to the user: they would be told
        // to quote nothing. Treat it as a malformed response.
        if receipt.reference_code.trim().is_empty() {
            return Err(ApiError::InvalidResponse);
        }
        Ok(receipt)
    }

    /// `POST telemetry/windows`: upload one periodic diagnostic timeline window.
    ///
    /// Callers must honour the product toggle (default on while testing) and
    /// must never include account emails or secrets in `events`.
    pub async fn upload_telemetry_window(
        &self,
        window: &TelemetryWindowReport,
    ) -> Result<TelemetryWindowReceipt, ApiError> {
        let identity = self.diagnostics_log_identity().await;
        self.upload_telemetry_window_for_identity(window, identity).await
    }

    pub async fn upload_telemetry_window_for_identity(
        &self, window: &TelemetryWindowReport, identity: u64,
    ) -> Result<TelemetryWindowReceipt, ApiError> {
        if window.kind != TELEMETRY_KIND_PERIODIC_WINDOW {
            return Err(ApiError::InvalidInput(
                "telemetry window kind must be periodic_window".to_string(),
            ));
        }
        if window.events.len() as u32 != window.event_count {
            return Err(ApiError::InvalidInput(
                "telemetry eventCount must match events length".to_string(),
            ));
        }
        let body = serde_json::to_string(&TelemetryWindowRequest { window })
            .map_err(|_| ApiError::InvalidResponse)?;
        let response = self
            .authorized_for_identity(HttpMethod::Post, endpoints::TELEMETRY_WINDOWS, Some(body), Vec::new(), identity)
            .await?;
        let receipt: TelemetryWindowReceipt = decode_json(&response)?;
        if receipt.id.trim().is_empty() {
            return Err(ApiError::InvalidResponse);
        }
        Ok(receipt)
    }

    /// Repost a saved telemetry body. `path` is one of the telemetry endpoints;
    /// this does not post anywhere else. The pinned API client is the direct
    /// path the kill switch already allows.
    pub async fn upload_saved_telemetry(
        &self, path: &'static str, body: &str, identity: u64,
    ) -> Result<(), ApiError> {
        if path != endpoints::TELEMETRY_DIAGNOSTICS && path != endpoints::TELEMETRY_FAILURES {
            return Err(ApiError::InvalidInput("telemetry path".to_string()));
        }
        let response = self
            .authorized_for_identity(HttpMethod::Post, path, Some(body.to_string()), Vec::new(), identity)
            .await?;
        saved_telemetry_body_present(&response)?;
        Ok(())
    }

    /// `POST telemetry/failures`: one classified connectFail, the moment it
    /// happens. Same consent as the periodic window. A timeout is never resent.
    pub async fn upload_connect_failure(
        &self,
        report: &ConnectFailureReport,
    ) -> Result<ConnectFailureReceipt, ApiError> {
        let identity = self.diagnostics_log_identity().await;
        self.upload_connect_failure_for_identity(report, identity).await
    }

    pub async fn upload_connect_failure_for_identity(
        &self, report: &ConnectFailureReport, identity: u64,
    ) -> Result<ConnectFailureReceipt, ApiError> {
        let prepared = report.for_wire()?;
        let body = serde_json::to_string(&prepared).map_err(|_| ApiError::InvalidResponse)?;
        let response = self
            .authorized_for_identity(HttpMethod::Post, endpoints::TELEMETRY_FAILURES, Some(body), Vec::new(), identity)
            .await?;
        decode_json(&response)
    }

    /// `POST diagnostics/logs`: upload one gzip segment of the local audit log.
    ///
    /// The body is compressed bytes rather than JSON, because these are the
    /// largest uploads the client makes and a base64 envelope would inflate
    /// every one of them by a third. Metadata travels in headers so the stored
    /// object is exactly the bytes that were compressed.
    ///
    /// Callers must honour the product toggle. Session identifiers are screened
    /// here rather than trusted: they become part of a server-side object key,
    /// and the server refuses anything outside this grammar anyway — failing in
    /// the client turns a rejected upload into an obvious programming error.
    pub async fn upload_diagnostics_log_segment(
        &self,
        segment: DiagnosticsLogSegment<'_>,
    ) -> Result<DiagnosticsLogReceipt, ApiError> {
        let identity = self.diagnostics_log_identity().await;
        self.upload_diagnostics_log_segment_for_identity(segment, identity).await
    }

    /// Capture while the app's account-generation lock still owns the payload.
    /// Refreshing this same account does not change its identity epoch.
    pub async fn diagnostics_log_identity(&self) -> u64 {
        self.state.lock().await.identity_epoch
    }

    pub async fn upload_diagnostics_log_segment_for_identity(
        &self,
        segment: DiagnosticsLogSegment<'_>,
        identity: u64,
    ) -> Result<DiagnosticsLogReceipt, ApiError> {
        self.ensure_log_identity(identity).await?;
        if segment.gzip.len() < 2 || segment.gzip[0] != 0x1f || segment.gzip[1] != 0x8b {
            return Err(ApiError::InvalidInput(
                "diagnostics log segment must be gzip".to_string(),
            ));
        }
        if segment.gzip.len() > MAX_DIAGNOSTICS_LOG_SEGMENT_BYTES {
            return Err(ApiError::InvalidInput(
                "diagnostics log segment is too large".to_string(),
            ));
        }
        if segment.session_id.is_empty()
            || segment.session_id.len() > 64
            || !segment
                .session_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(ApiError::InvalidInput(
                "diagnostics log session id must be 1-64 chars of [0-9A-Za-z-]".to_string(),
            ));
        }
        let headers = vec![
            ("X-Tono-Log-Session".to_string(), segment.session_id.to_string()),
            ("X-Tono-Log-Sequence".to_string(), segment.sequence.to_string()),
            ("X-Tono-Log-Lines".to_string(), segment.line_count.to_string()),
            (
                "X-Tono-Log-Client-Version".to_string(),
                bounded_header(segment.client_version, 40),
            ),
            (
                "X-Tono-Log-Os-Version".to_string(),
                bounded_header(segment.os_version, 80),
            ),
        ];
        let response = self
            .authorized_binary(
                endpoints::DIAGNOSTICS_LOGS,
                BinaryBody {
                    content_type: "application/gzip",
                    bytes: segment.gzip.to_vec(),
                },
                headers,
                identity,
            )
            .await?;
        let receipt: DiagnosticsLogReceipt = decode_json(&response)?;
        if receipt.segment.id.trim().is_empty() {
            return Err(ApiError::InvalidResponse);
        }
        if receipt.stored == Some(false) || receipt.segment.id == "not-stored" {
            return Err(ApiError::Server {
                // The diagnostics no-store contract is HTTP 200, not a
                // transport/authentication failure that should refresh tokens.
                status: 200,
                message: "Tono did not store this network log. Check the device's diagnostic collection authorization.".to_string(),
            });
        }
        Ok(receipt)
    }

    /// `DELETE devices/{uuid}`. Any device except the current one may be
    /// revoked (§2); the current-device check is the caller's policy.
    pub async fn revoke_device(&self, id: &str) -> Result<(), ApiError> {
        Uuid::parse_str(id)
            .map_err(|_| ApiError::InvalidInput("device id must be a UUID".to_string()))?;
        self.authorized(HttpMethod::Delete, &endpoints::device(id), None)
            .await?;
        Ok(())
    }

    /// Best-effort server logout, then a checked local token wipe (§2).
    /// Asynchronous stores must additionally acknowledge durable deletion at their owner.
    pub async fn logout(&self) -> Result<(), ApiError> {
        let identity = {
            let mut state = self.state.lock().await;
            state.identity_epoch = state.identity_epoch.wrapping_add(1);
            state.identity_epoch
        };
        let _ = self.logout_identity(identity).await;
        // A replacement adoption owns its own credentials. The old HTTP response may finish,
        // but neither its 401 retry nor its local wipe may borrow that replacement identity.
        let mut state = self.state.lock().await;
        if state.identity_epoch == identity {
            self.credentials.delete_refresh_token()?;
            state.access_token = None;
            state.access_token_expiry = None;
            state.epoch += 1;
        }
        Ok(())
    }

    async fn logout_identity(&self, identity: u64) -> Result<(), ApiError> {
        self.ensure_log_identity(identity).await?;
        // A restored refresh-only session must still be revoked server-side. Empty credentials
        // fail here without network I/O. This also preserves the normal pre-expiry renewal.
        self.current_access_token(identity).await?;
        let (token, epoch, body) = self.logout_request(identity).await?;
        match self.call(HttpMethod::Post, endpoints::LOGOUT, Some(body), &[], Some(&token), SessionUse::Bearer(identity)).await {
            Err(ApiError::Unauthorized) => {
                let mut state = self.state.lock().await;
                if state.identity_epoch != identity {
                    return Err(ApiError::Unauthorized);
                }
                if state.epoch == epoch {
                    state.access_token = None;
                    state.access_token_expiry = None;
                }
                drop(state);
                self.refresh_access_token(epoch, identity).await?;
                // Rotation can replace the refresh token: capture bearer/body together again,
                // but only for the original logout identity. No transport retry on this replay.
                let (token, _, body) = self.logout_request(identity).await?;
                self.send(HttpMethod::Post, endpoints::LOGOUT, Some(body), &[], Some(&token), SessionUse::Decisive(identity)).await?;
                Ok(())
            }
            result => result.map(|_| ()),
        }
    }

    async fn logout_request(&self, identity: u64) -> Result<(String, u64, String), ApiError> {
        let state = self.state.lock().await;
        if state.identity_epoch != identity {
            return Err(ApiError::Unauthorized);
        }
        let token = state.access_token.clone().ok_or(ApiError::Unauthorized)?;
        let body = serde_json::to_string(&LogoutRequest {
            refresh_token: self.credentials.refresh_token().ok().flatten(),
        }).map_err(|_| ApiError::InvalidResponse)?;
        Ok((token, state.epoch, body))
    }

    /// Send with the current access token; on 401 refresh once and retry
    /// once (§1).
    async fn authorized(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<String>,
    ) -> Result<Vec<u8>, ApiError> {
        self.authorized_with_headers(method, path, body, Vec::new()).await
    }

    async fn authorized_with_headers(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<String>,
        headers: Vec<(String, String)>,
    ) -> Result<Vec<u8>, ApiError> {
        let identity = self.diagnostics_log_identity().await;
        self.authorized_for_identity(method, path, body, headers, identity)
            .await
    }

    async fn authorized_for_identity(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<String>,
        headers: Vec<(String, String)>,
        identity: u64,
    ) -> Result<Vec<u8>, ApiError> {
        let (token, epoch) = self.current_access_token(identity).await?;
        self.ensure_log_identity(identity).await?;
        let response = self
            .call(
                method,
                path,
                body.clone(),
                &headers,
                Some(&token),
                SessionUse::Bearer(identity),
            )
            .await;
        self.ensure_log_identity(identity).await?;
        match response {
            Err(ApiError::Unauthorized) => {
                // Drop the stale token only if nobody refreshed meanwhile.
                let mut state = self.state.lock().await;
                if state.identity_epoch != identity {
                    return Err(ApiError::Unauthorized);
                }
                if state.epoch == epoch {
                    state.access_token = None;
                    state.access_token_expiry = None;
                }
                drop(state);
                let renewed = self.refresh_access_token(epoch, identity).await?;
                self.ensure_log_identity(identity).await?;
                // No transport retry on the replay: the refresh just proved
                // connectivity, and the budget is one retry per logical request.
                let response = self
                    .send(
                        method,
                        path,
                        body,
                        &headers,
                        Some(&renewed),
                        SessionUse::Decisive(identity),
                    )
                    .await;
                self.ensure_log_identity(identity).await?;
                response
            }
            result => result,
        }
    }

    /// Binary twin of [`Self::authorized`], with the same single 401 replay.
    ///
    /// Kept separate rather than generalising `authorized`: that function is on
    /// the path of every request in the product, and threading an
    /// `Option<BinaryBody>` plus a header vector through it would put an unused
    /// branch in all of them to serve exactly one caller.
    async fn authorized_binary(
        &self,
        path: &str,
        body: BinaryBody,
        headers: Vec<(String, String)>,
        identity_epoch: u64,
    ) -> Result<Vec<u8>, ApiError> {
        self.ensure_log_identity(identity_epoch).await?;
        let (token, epoch) = self.current_access_token(identity_epoch).await?;
        self.ensure_log_identity(identity_epoch).await?;
        let build = |bearer: &str| ApiRequest {
            method: HttpMethod::Post,
            url: format!("{}/{API_PREFIX}{path}", self.base_url),
            bearer: Some(bearer.to_string()),
            json_body: None,
            binary_body: Some(body.clone()),
            headers: headers.clone(),
        };
        let result = self.exchange(build(&token), SessionUse::Bearer(identity_epoch)).await;
        self.ensure_log_identity(identity_epoch).await?;
        match result {
            Err(ApiError::Unauthorized) => {
                let mut state = self.state.lock().await;
                if state.identity_epoch != identity_epoch {
                    return Err(ApiError::Unauthorized);
                }
                if state.epoch == epoch {
                    state.access_token = None;
                    state.access_token_expiry = None;
                }
                drop(state);
                let renewed = self.refresh_access_token(epoch, identity_epoch).await?;
                self.ensure_log_identity(identity_epoch).await?;
                let replay = self.exchange(build(&renewed), SessionUse::Decisive(identity_epoch)).await;
                self.ensure_log_identity(identity_epoch).await?;
                replay
            }
            result => result,
        }
    }

    async fn ensure_log_identity(&self, expected: u64) -> Result<(), ApiError> {
        if self.state.lock().await.identity_epoch != expected {
            return Err(ApiError::Unauthorized);
        }
        Ok(())
    }

    /// Concurrent refreshes coalesce: the first caller through
    /// `refresh_lock` performs the one in-flight refresh; waiters observe
    /// the bumped epoch and reuse its token instead of refreshing again.
    async fn refresh_access_token(&self, stale_epoch: u64, identity: u64) -> Result<String, ApiError> {
        let _permit = self.refresh_lock.lock().await;
        let refresh = {
            let state = self.state.lock().await;
            if state.identity_epoch != identity {
                return Err(ApiError::Unauthorized);
            }
            if state.epoch != stale_epoch
                && let Some(token) = &state.access_token {
                    return Ok(token.clone());
                }
            self.credentials.refresh_token()?.ok_or(ApiError::Unauthorized)?
        };
        let body = serde_json::to_string(&RefreshRequest {
            refresh_token: refresh,
        })
        .map_err(|_| ApiError::InvalidResponse)?;
        let response = self
            .call(HttpMethod::Post, endpoints::REFRESH, Some(body), &[], None, SessionUse::Decisive(identity))
            .await?;
        let tokens: TokenResponse = decode_json(&response)?;
        // Commit critical section: adopt()/logout() may have installed a new
        // session while this request was in flight (both bump the epoch).
        // A stale result is discarded, never written over the new
        // session's tokens (L3).
        let mut state = self.state.lock().await;
        if state.identity_epoch != identity {
            return Err(ApiError::Unauthorized);
        }
        if state.epoch != stale_epoch {
            return state.access_token.clone().ok_or(ApiError::Unauthorized);
        }
        // Rotate before exposing the new access token: the stored refresh
        // token is replaced atomically by the store implementation (§2).
        self.credentials.set_refresh_token(&tokens.refresh_token)?;
        state.access_token = Some(tokens.access_token.clone());
        state.access_token_expiry = access_token_expiry_unix(&tokens.access_token);
        state.epoch += 1;
        Ok(tokens.access_token)
    }

    /// One logical API call: the request plus at most one transport
    /// retry (the mainland-link policy, §1). The retry fires only when the
    /// first attempt failed in a way that provably never reached the
    /// server (see [`should_retry_transport`]); a retry that fails in
    /// transport too propagates the *original* error, the more useful
    /// signal, but a retry the server answered propagates that answer.
    ///
    /// Interaction with the 401 replay (an independent mechanism): this
    /// budget is per logical request, so the worst case is first attempt
    /// → transport retry → 401 → refresh → replay — one transport retry
    /// plus one 401 replay, never more. The replay itself does not
    /// transport-retry: the refresh just proved connectivity. There is no
    /// `waitsForConnectivity` equivalent here — the fixed 500 ms interval
    /// partially covers that semantic and is documented as such.
    async fn call(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<String>,
        extra_headers: &[(String, String)],
        bearer: Option<&str>,
        session: SessionUse,
    ) -> Result<Vec<u8>, ApiError> {
        let first = self
            .send(method, path, body.clone(), extra_headers, bearer, session)
            .await;
        match first {
            Err(err) if matches!(err, ApiError::Transport { kind, .. } if should_retry_transport(method, kind)) =>
            {
                tokio::time::sleep(TRANSPORT_RETRY_DELAY).await;
                match self
                    .send(method, path, body, extra_headers, bearer, session)
                    .await
                {
                    Ok(response) => Ok(response),
                    // Propagate the original error: it is the more useful
                    // signal than a second, possibly different, failure.
                    Err(ApiError::Transport { .. }) => Err(err),
                    // The server did answer. Reporting its 401/403/4xx/5xx as
                    // "could not reach Tono" would read a refused session as an
                    // unreachable one.
                    Err(answer) => Err(answer),
                }
            }
            result => result,
        }
    }

    async fn send(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<String>,
        extra_headers: &[(String, String)],
        bearer: Option<&str>,
        session: SessionUse,
    ) -> Result<Vec<u8>, ApiError> {
        let headers = if extra_headers.is_empty() {
            catalog_accept_headers(path)
        } else {
            extra_headers.to_vec()
        };
        let request = ApiRequest {
            method,
            url: format!("{}/{API_PREFIX}{path}", self.base_url),
            bearer: bearer.map(str::to_string),
            json_body: body,
            binary_body: None,
            headers,
        };
        self.exchange(request, session).await
    }

    /// The one place a server answer is read (#582). It sits below `call`'s
    /// transport retry and below renewal's swallowed refresh error, so every
    /// answer is classified and reported, whatever its caller does with it.
    async fn exchange(&self, request: ApiRequest, session: SessionUse) -> Result<Vec<u8>, ApiError> {
        let decisive_bearer = if matches!(session, SessionUse::Decisive(_)) {
            request.bearer.clone()
        } else {
            None
        };
        let response = self.transport.send(request).await?;
        if let Some((identity, verdict)) = session.classify(&response) {
            // Under the identity lock: adopt/logout cannot retire this identity
            // between the check and the report.
            let state = self.state.lock().await;
            // A replay's refreshed bearer can itself be rotated by another request while
            // in flight (especially with a clock ahead of the JWT lifetime). Its 401 then
            // rejects an obsolete token, not the current session. Refresh refusals have
            // no bearer and remain decisive, as do refusals of the current replay token.
            let obsolete_replay = response.status == 401
                && decisive_bearer.as_ref().is_some_and(|bearer| {
                    state.access_token.as_ref().is_some_and(|current| current != bearer)
                });
            if state.identity_epoch == identity {
                if obsolete_replay {
                    // Callers also use Unauthorized to suspend a session. Keep the actual
                    // HTTP failure, without claiming that the accepted successor was refused.
                    return Err(ApiError::Server {
                        status: 401,
                        message: "session changed during this request; please try again".to_string(),
                    });
                }
                if let Some(sink) = &self.verdict_sink {
                    sink.report(identity, verdict);
                }
            }
        }
        map_status(response)
    }
}

fn catalog_accept_headers_with_node_home(accept_node_home: bool) -> Vec<(String, String)> {
    vec![(
        "X-Tono-Accept".to_string(),
        if accept_node_home {
            "hy2, node-home".to_string()
        } else {
            "hy2".to_string()
        },
    )]
}

fn catalog_accept_headers(path: &str) -> Vec<(String, String)> {
    let trimmed = path.trim_start_matches('/');
    if trimmed == endpoints::EXIT_CATALOG {
        catalog_accept_headers_with_node_home(false)
    } else {
        Vec::new()
    }
}

/// The pinned client returns the response bytes. Empty, whitespace-only, and
/// non-UTF-8 bodies are not an accepted telemetry post.
fn saved_telemetry_body_present(body: &[u8]) -> Result<(), ApiError> {
    let text = std::str::from_utf8(body).map_err(|_| ApiError::InvalidResponse)?;
    if text.trim().is_empty() {
        Err(ApiError::InvalidResponse)
    } else {
        Ok(())
    }
}

fn decode_json<R: DeserializeOwned>(body: &[u8]) -> Result<R, ApiError> {
    // Empty 2xx bodies decode as `{}` (macOS parity).
    let bytes = if body.is_empty() {
        b"{}".as_slice()
    } else {
        body
    };
    serde_json::from_slice(bytes).map_err(|_| ApiError::InvalidResponse)
}

/// T6's rate-limit contract uses integer delta-seconds, not an HTTP date.
/// Reject malformed/overflowing metadata and keep the client's local fallback.
pub fn retry_after_seconds(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn map_status(response: ApiResponse) -> Result<Vec<u8>, ApiError> {
    if (200..300).contains(&response.status) {
        return Ok(response.body);
    }
    let envelope = serde_json::from_slice::<ErrorEnvelope>(&response.body).ok();
    let code = envelope.as_ref().and_then(|env| env.error.code.clone());
    let message = envelope.and_then(|env| env.error.message);
    match response.status {
        // #595: the Worker's refusal of a sign-in code, not an expired session. Keyed on the
        // code: the same endpoint also answers a plain 401 (`AUTHENTICATION_FAILED`).
        401 if code.as_deref() == Some("INVALID_OR_EXPIRED_CODE") => Err(ApiError::InvalidOrExpiredCode),
        401 => Err(ApiError::Unauthorized),
        403 if matches!(code.as_deref(), Some("ACCOUNT_EXPIRED" | "QUOTA_EXCEEDED" | "ENTITLEMENT_REQUIRED")) => {
            Err(ApiError::PlanInactive(code.unwrap_or_default()))
        }
        403 => Err(ApiError::Forbidden),
        404 => Err(ApiError::NotFound),
        409 if code.as_deref() == Some("DEVICE_LIMIT") => Err(ApiError::DeviceLimit),
        429 => Err(ApiError::RateLimited { retry_after_secs: response.retry_after_secs }),
        503 if code.as_deref() == Some("EXIT_IDENTITY_PROPAGATING") => Err(ApiError::ExitIdentityPropagating),
        status => Err(ApiError::Server {
            status,
            message: message.unwrap_or_else(|| format!("Tono request failed ({status}).")),
        }),
    }
}

/// §1 origin rules: https only, port 443 only, no userinfo, query, or path.
/// Debug builds additionally allow `http` to loopback hosts for local
/// development (parity with the macOS `#if DEBUG` allowance).
fn validate_base_url(raw: &str) -> Result<String, ApiError> {
    let invalid = || ApiError::InvalidConfiguration;
    let (scheme, rest) = raw.split_once("://").ok_or_else(invalid)?;
    let is_https = scheme.eq_ignore_ascii_case("https");
    let is_http = scheme.eq_ignore_ascii_case("http");
    if (!is_https && !is_http) || rest.is_empty() || rest.contains(['@', '?', '#']) {
        return Err(invalid());
    }
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() || !path.is_empty() {
        return Err(invalid());
    }
    // Authority must be printable ASCII; spaces, controls, and non-ASCII
    // bytes would otherwise reach the transport (L4).
    if !authority.bytes().all(|byte| (0x21..=0x7E).contains(&byte)) {
        return Err(invalid());
    }
    let (host, port): (&str, Option<u16>) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']').ok_or_else(invalid)?;
        let tail = &stripped[end + 1..];
        let port = match tail.strip_prefix(':') {
            Some(text) => Some(text.parse().map_err(|_| invalid())?),
            None if tail.is_empty() => None,
            None => return Err(invalid()),
        };
        (&stripped[..end], port)
    } else if authority.matches(':').count() > 1 {
        return Err(invalid());
    } else {
        match authority.rsplit_once(':') {
            Some((host, text)) => (host, Some(text.parse().map_err(|_| invalid())?)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err(invalid());
    }
    if is_https && port.is_some_and(|port| port != 443) {
        return Err(invalid());
    }
    if is_http {
        let loopback = matches!(
            host.to_ascii_lowercase().as_str(),
            "localhost" | "127.0.0.1" | "::1"
        );
        if !(cfg!(debug_assertions) && loopback) {
            return Err(invalid());
        }
    }
    Ok(format!("{}://{}", scheme.to_ascii_lowercase(), authority))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::MemoryCredentialStore;
    use std::sync::Mutex;

    // ---- mock transport ----

    type Handler = Box<dyn FnMut(&ApiRequest) -> Result<ApiResponse, ApiError> + Send>;

    struct MockTransport {
        requests: Mutex<Vec<ApiRequest>>,
        handler: Mutex<Handler>,
    }

    impl MockTransport {
        fn new(
            handler: impl FnMut(&ApiRequest) -> Result<ApiResponse, ApiError> + Send + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                handler: Mutex::new(Box::new(handler)),
            })
        }

        fn count_to(&self, suffix: &str) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request.url.ends_with(suffix))
                .count()
        }

        fn requests(&self) -> Vec<ApiRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl HttpTransport for MockTransport {
        async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiError> {
            self.requests.lock().unwrap().push(request.clone());
            (self.handler.lock().unwrap())(&request)
        }
    }

    fn json(status: u16, body: &str) -> Result<ApiResponse, ApiError> {
        Ok(ApiResponse { retry_after_secs: None,
            status,
            body: body.as_bytes().to_vec(),
        })
    }

    fn user_json() -> &'static str {
        r#"{"id":"u1","email":"user@example.com","deviceLimit":2,"suspended":false}"#
    }

    fn test_client(
        handler: impl FnMut(&ApiRequest) -> Result<ApiResponse, ApiError> + Send + 'static,
    ) -> (
        ApiClient<Arc<MockTransport>, MemoryCredentialStore>,
        Arc<MockTransport>,
        Arc<MemoryCredentialStore>,
    ) {
        let store = Arc::new(MemoryCredentialStore::new());
        let mock = MockTransport::new(handler);
        let client = ApiClient::new(DEFAULT_BASE_URL, mock.clone(), store.clone()).unwrap();
        (client, mock, store)
    }

    fn auth_response(access: &str, refresh: Option<&str>) -> AuthResponse {
        AuthResponse {
            access_token: access.to_string(),
            refresh_token: refresh.map(str::to_string),
            user: serde_json::from_str(user_json()).unwrap(),
            device: None,
        }
    }

    /// The sign-in screen's per-path list reads this exact shape (`login-paths.ts` in the app):
    /// the macOS label, the elapsed milliseconds, then the detail as the transport wrote it.
    #[test]
    fn each_path_failure_carries_its_label_and_elapsed_time() {
        let combined = [
            path_failure("pinned", Duration::from_millis(10_012), "connect: refused"),
            path_failure("system_dns", Duration::from_millis(30_001), "timeout: timed out"),
            path_failure(
                "relay",
                Duration::from_micros(4_003_900),
                "179.253.233.220:2053: connect: refused",
            ),
        ]
        .join("; ");
        assert_eq!(
            combined,
            "pinned[10012ms connect: refused]; system_dns[30001ms timeout: timed out]; \
             relay[4003ms 179.253.233.220:2053: connect: refused]"
        );
    }

    // ---- account rules ----

    #[test]
    fn email_normalization_and_validation() {
        assert_eq!(normalize_email("  User@Example.COM \n"), "user@example.com");
        assert!(is_valid_email("  a@b.co "));
        assert!(!is_valid_email("no-at-sign"));
        assert!(!is_valid_email("@domain.com"));
        assert!(!is_valid_email("a@nodot"));
        assert!(!is_valid_email("a@b@c.com"));
        assert!(!is_valid_email(""));
    }

    #[test]
    fn device_name_normalization() {
        assert_eq!(normalize_device_name("  My PC  "), "My PC");
        assert_eq!(normalize_device_name("   "), DEFAULT_DEVICE_NAME);
        assert_eq!(normalize_device_name(""), DEFAULT_DEVICE_NAME);
        let long = "x".repeat(100);
        assert_eq!(normalize_device_name(&long).chars().count(), 80);
        // Multibyte characters count as chars, never split a codepoint.
        let wide = "界".repeat(100);
        assert_eq!(normalize_device_name(&wide), "界".repeat(80));
    }

    #[test]
    fn installation_id_rules() {
        let id = new_installation_id();
        assert_eq!(id, id.to_lowercase());
        assert_eq!(normalize_installation_id(&id.to_uppercase()).unwrap(), id);
        assert_eq!(
            normalize_installation_id(&id).unwrap(),
            Uuid::parse_str(&id).unwrap().to_string()
        );
        assert!(matches!(
            normalize_installation_id("not-a-uuid"),
            Err(ApiError::InvalidInput(_))
        ));
    }

    // ---- raw diagnostics log segments ----

    fn segment_headers(request: &ApiRequest) -> std::collections::HashMap<String, String> {
        request.headers.iter().cloned().collect()
    }

    fn log_segment<'a>(gzip: &'a [u8], session: &'a str) -> DiagnosticsLogSegment<'a> {
        DiagnosticsLogSegment {
            session_id: session,
            sequence: 7,
            line_count: 42,
            client_version: "0.0.30",
            os_version: "Windows 11 26100",
            gzip,
        }
    }

    #[tokio::test]
    async fn uploads_a_log_segment_as_gzip_with_its_metadata_in_headers() {
        let (client, mock, _store) = test_client(|request| {
            if request.url.ends_with("auth/refresh") {
                return json(200, r#"{"accessToken":"a","refreshToken":"r"}"#);
            }
            json(201, r#"{"segment":{"id":"seg-1","receivedAt":1786500000}}"#)
        });
        client.adopt(&auth_response("access", Some("refresh"))).await.unwrap();
        let gzip = vec![0x1f, 0x8b, 0x08, 0x00, 0x01, 0x02];
        let receipt = client
            .upload_diagnostics_log_segment(log_segment(&gzip, "FE5919D3-405E-4538"))
            .await
            .unwrap();
        assert_eq!(receipt.segment.id, "seg-1");

        let request = mock
            .requests()
            .into_iter()
            .find(|r| r.url.ends_with("diagnostics/logs"))
            .expect("no upload request");
        // The bytes must arrive exactly as compressed: the server stores the body
        // verbatim, so any re-encoding here would land unreadable objects.
        let body = request.binary_body.clone().expect("binary body");
        assert_eq!(body.bytes, gzip);
        assert_eq!(body.content_type, "application/gzip");
        assert!(request.json_body.is_none());
        let headers = segment_headers(&request);
        assert_eq!(headers.get("X-Tono-Log-Session").unwrap(), "FE5919D3-405E-4538");
        assert_eq!(headers.get("X-Tono-Log-Sequence").unwrap(), "7");
        assert_eq!(headers.get("X-Tono-Log-Lines").unwrap(), "42");
        assert_eq!(headers.get("X-Tono-Log-Client-Version").unwrap(), "0.0.30");
        assert_eq!(headers.get("X-Tono-Log-Os-Version").unwrap(), "Windows 11 26100");
    }

    #[tokio::test]
    async fn an_http_success_without_log_storage_is_not_an_acknowledgement() {
        let (client, mock, _store) = test_client(|_| {
            json(200, r#"{"segment":{"id":"not-stored","receivedAt":1786500000},"stored":false,"reason":"not_enabled"}"#)
        });
        client.adopt(&auth_response("access", Some("refresh"))).await.unwrap();
        let result = client
            .upload_diagnostics_log_segment(log_segment(&[0x1f, 0x8b, 0x08], "no-store"))
            .await;
        assert!(matches!(result, Err(ApiError::Server { status: 200, message }) if message.contains("did not store")));
        assert_eq!(mock.count_to("diagnostics/logs"), 1);
    }

    #[tokio::test]
    async fn a_log_bound_to_a_replaced_identity_is_not_dispatched() {
        let (client, mock, _store) = test_client(|_| panic!("old log must not reach transport"));
        client.adopt(&auth_response("old-access", Some("old-refresh"))).await.unwrap();
        let identity = client.diagnostics_log_identity().await;
        client.adopt(&auth_response("new-access", Some("new-refresh"))).await.unwrap();
        let result = client.upload_diagnostics_log_segment_for_identity(
            log_segment(&[0x1f, 0x8b, 0x08], "old-session"), identity,
        ).await;
        assert_eq!(result, Err(ApiError::Unauthorized));
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn a_late_log_401_is_not_replayed_with_the_replacement_accounts_token() {
        #[derive(Default)]
        struct HeldLog {
            started: tokio::sync::Notify,
            release: tokio::sync::Notify,
            requests: Mutex<Vec<ApiRequest>>,
        }
        #[async_trait]
        impl HttpTransport for HeldLog {
            async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiError> {
                self.requests.lock().unwrap().push(request);
                self.started.notify_one();
                self.release.notified().await;
                json(401, "{}")
            }
        }
        let transport = Arc::new(HeldLog::default());
        let client = Arc::new(ApiClient::new(
            "https://api.example.test", transport.clone(), Arc::new(MemoryCredentialStore::new()),
        ).unwrap());
        client.adopt(&auth_response("old-access", Some("old-refresh"))).await.unwrap();
        let upload_client = client.clone();
        let upload = tokio::spawn(async move {
            upload_client.upload_diagnostics_log_segment(log_segment(&[0x1f, 0x8b, 0x08], "old-session")).await
        });
        tokio::time::timeout(Duration::from_secs(2), transport.started.notified()).await.unwrap();
        let mut replacement = auth_response("replacement-access", Some("replacement-refresh"));
        replacement.user.id = "replacement-account".to_string();
        client.adopt(&replacement).await.unwrap();
        transport.release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(2), upload).await.unwrap().unwrap();
        assert_eq!(result, Err(ApiError::Unauthorized));
        let sent = transport.requests.lock().unwrap();
        assert_eq!(sent.len(), 1, "previous account's raw log must never be replayed");
        assert_eq!(sent[0].bearer.as_deref(), Some("old-access"));
    }

    #[tokio::test]
    async fn refuses_a_segment_that_is_not_gzip_before_sending_anything() {
        let (client, mock, _store) = test_client(|_| json(201, r#"{"segment":{"id":"x","receivedAt":1}}"#));
        client.adopt(&auth_response("access", Some("refresh"))).await.unwrap();
        for bad in [vec![], vec![0x1f], b"{\"a\":1}".to_vec(), vec![0x8b, 0x1f]] {
            assert!(matches!(
                client
                    .upload_diagnostics_log_segment(log_segment(&bad, "s"))
                    .await,
                Err(ApiError::InvalidInput(_))
            ));
        }
        assert_eq!(mock.count_to("diagnostics/logs"), 0);
    }

    #[tokio::test]
    async fn refuses_an_oversized_segment_and_a_session_id_that_could_escape_a_key() {
        let (client, mock, _store) = test_client(|_| json(201, r#"{"segment":{"id":"x","receivedAt":1}}"#));
        client.adopt(&auth_response("access", Some("refresh"))).await.unwrap();
        let mut huge = vec![0x1f, 0x8b];
        huge.resize(MAX_DIAGNOSTICS_LOG_SEGMENT_BYTES + 1, 0);
        assert!(matches!(
            client.upload_diagnostics_log_segment(log_segment(&huge, "s")).await,
            Err(ApiError::InvalidInput(_))
        ));
        let gzip = vec![0x1f, 0x8b, 0x00];
        for session in ["", "../etc/passwd", "a/b", "has space", &"x".repeat(65)] {
            assert!(
                matches!(
                    client
                        .upload_diagnostics_log_segment(log_segment(&gzip, session))
                        .await,
                    Err(ApiError::InvalidInput(_))
                ),
                "accepted session id {session:?}"
            );
        }
        assert_eq!(mock.count_to("diagnostics/logs"), 0);
    }

    #[tokio::test]
    async fn a_log_upload_replays_once_after_a_401_with_the_same_bytes() {
        let attempts = Arc::new(Mutex::new(0u32));
        let seen = attempts.clone();
        let (client, mock, _store) = test_client(move |request| {
            if request.url.ends_with("auth/refresh") {
                return json(200, r#"{"accessToken":"fresh","refreshToken":"r2"}"#);
            }
            let mut count = seen.lock().unwrap();
            *count += 1;
            if *count == 1 {
                return Ok(ApiResponse { retry_after_secs: None, status: 401, body: Vec::new() });
            }
            json(201, r#"{"segment":{"id":"seg-2","receivedAt":2}}"#)
        });
        client.adopt(&auth_response("stale", Some("refresh"))).await.unwrap();
        let gzip = vec![0x1f, 0x8b, 0x11, 0x22];
        let receipt = client
            .upload_diagnostics_log_segment(log_segment(&gzip, "s1"))
            .await
            .unwrap();
        assert_eq!(receipt.segment.id, "seg-2");
        assert_eq!(mock.count_to("diagnostics/logs"), 2);
        // The replay must carry the identical payload — a re-read or re-compress
        // would upload different bytes under the same sequence number.
        let uploads: Vec<_> = mock
            .requests()
            .into_iter()
            .filter(|r| r.url.ends_with("diagnostics/logs"))
            .collect();
        assert_eq!(uploads[0].binary_body, uploads[1].binary_body);
        assert_eq!(uploads[1].bearer.as_deref(), Some("fresh"));
    }

    #[test]
    fn header_values_are_bounded_printable_ascii() {
        assert_eq!(bounded_header("Windows 11", 40), "Windows 11");
        assert_eq!(bounded_header("a\u{7f}b\nc", 40), "abc");
        assert_eq!(bounded_header("中文", 40), "unknown");
        assert_eq!(bounded_header(&"x".repeat(200), 40), "x".repeat(40));
    }

    // ---- base url validation ----

    #[test]
    fn base_url_origin_rules() {
        assert_eq!(
            validate_base_url(DEFAULT_BASE_URL).unwrap(),
            "https://api.afk.ccwu.cc"
        );
        assert_eq!(
            validate_base_url("https://api.afk.ccwu.cc/").unwrap(),
            "https://api.afk.ccwu.cc"
        );
        assert_eq!(
            validate_base_url("https://api.afk.ccwu.cc:443").unwrap(),
            "https://api.afk.ccwu.cc:443"
        );
        for bad in [
            "http://api.afk.ccwu.cc",        // release: https only
            "https://api.afk.ccwu.cc:444",   // 443 only
            "https://user@api.afk.ccwu.cc",  // no userinfo
            "https://api.afk.ccwu.cc/path",  // no path
            "https://api.afk.ccwu.cc?q=1",   // no query
            "https://api.afk.ccwu.cc/#frag", // no fragment
            "api.afk.ccwu.cc",               // scheme required
            "https://",                      // host required
        ] {
            assert_eq!(
                validate_base_url(bad),
                Err(ApiError::InvalidConfiguration),
                "{bad}"
            );
        }
        // Debug builds allow loopback http for development.
        if cfg!(debug_assertions) {
            assert!(validate_base_url("http://127.0.0.1:8787").is_ok());
            assert!(validate_base_url("http://localhost").is_ok());
            assert!(validate_base_url("http://[::1]:8787").is_ok());
        }
        assert!(matches!(
            ApiClient::new(
                "http://evil.example.com",
                MockTransport::new(|_| unreachable!()),
                Arc::new(MemoryCredentialStore::new())
            ),
            Err(ApiError::InvalidConfiguration)
        ));
    }

    // ---- envelope & models ----

    #[test]
    fn auth_response_decodes_wrapped_and_unwrapped() {
        let user = user_json();
        let wrapped =
            format!(r#"{{"auth":{{"accessToken":"a1","refreshToken":"r1","user":{user}}}}}"#);
        let auth = decode_auth_response(wrapped.as_bytes()).unwrap();
        assert_eq!(auth.access_token, "a1");
        assert_eq!(auth.refresh_token.as_deref(), Some("r1"));

        let plain = format!(r#"{{"accessToken":"a2","user":{user}}}"#);
        let auth = decode_auth_response(plain.as_bytes()).unwrap();
        assert_eq!(auth.access_token, "a2");
        assert_eq!(auth.refresh_token, None);

        assert_eq!(
            decode_auth_response(b"{\"nope\":true}").unwrap_err(),
            ApiError::InvalidResponse
        );
    }

    #[test]
    fn jwt_expiry_is_read_only_from_a_three_part_token() {
        // {"exp":1700000000} in base64url, with dummy header/signature.
        let token = "eyJhbGciOiJub25lIn0.eyJleHAiOjE3MDAwMDAwMDB9.sig";
        assert_eq!(access_token_expiry_unix(token), Some(1_700_000_000));
        assert_eq!(access_token_expiry_unix("not-a-jwt"), None);
        assert_eq!(access_token_expiry_unix("a.b"), None);
        assert_eq!(access_token_expiry_unix("access"), None);
    }

    #[tokio::test]
    async fn authorized_refreshes_an_already_expired_jwt_before_the_request() {
        let now = unix_now_secs();
        use base64::Engine as _;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"exp":{}}}"#, now - 10));
        let expired = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
        let store = Arc::new(MemoryCredentialStore::default());
        store.set_refresh_token("refresh").unwrap();
        let mock = MockTransport::new({
            let expired = expired.clone();
            move |request| {
                if request.url.ends_with("auth/refresh") {
                    return json(
                        200,
                        r#"{"accessToken":"fresh","refreshToken":"refresh-2"}"#,
                    );
                }
                if request.bearer.as_deref() == Some("fresh") {
                    return json(200, r#"{"user":{"id":"u","email":"e@x.co"}}"#);
                }
                if request.bearer.as_deref() == Some(expired.as_str()) {
                    panic!("expired token was sent");
                }
                json(401, r#"{"error":{"code":"UNAUTHORIZED","message":"no"}}"#)
            }
        });
        let client = ApiClient::new(DEFAULT_BASE_URL, mock.clone(), store).unwrap();
        client
            .adopt(&auth_response(&expired, Some("refresh")))
            .await
            .unwrap();
        client.me().await.unwrap();
    }

    #[test]
    fn user_model_tolerates_additive_and_partial_payloads() {
        let user: User = serde_json::from_str(
            r#"{"id":"u","email":"e@x.co","futureField":{"nested":1},"expiresAt":1700000000}"#,
        )
        .unwrap();
        assert_eq!(user.expires_at, Some(1_700_000_000));
        assert_eq!(user.device_limit, None);
        // Suspended accounts may be partially populated.
        let user: User =
            serde_json::from_str(r#"{"id":"u","email":"e@x.co","suspended":true}"#).unwrap();
        assert_eq!(user.suspended, Some(true));
        // Numeric-string and ISO-string timestamps degrade gracefully.
        let user: User =
            serde_json::from_str(r#"{"id":"u","email":"e@x.co","expiresAt":"1700000000"}"#)
                .unwrap();
        assert_eq!(user.expires_at, Some(1_700_000_000));
        let user: User = serde_json::from_str(
            r#"{"id":"u","email":"e@x.co","expiresAt":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert_eq!(user.expires_at, None);
    }

    // ---- client behavior ----

    #[tokio::test]
    async fn email_start_sends_normalized_body() {
        let (client, mock, _store) = test_client(|request| {
            assert!(request.url.ends_with("api/v1/auth/email/start"));
            let body: serde_json::Value =
                serde_json::from_str(request.json_body.as_deref().unwrap()).unwrap();
            assert_eq!(body["email"], "user@example.com");
            assert_eq!(body["deviceName"], "Windows PC");
            assert_eq!(
                body["installationId"],
                "2f5b1f2a-0000-4c81-8d2b-3f2d0a1b2c3d"
            );
            json(
                200,
                r#"{"challengeId":"c1","expiresIn":600,"message":"sent"}"#,
            )
        });
        let challenge = client
            .start_email_sign_in(
                "  User@Example.COM ",
                "  ",
                "2F5B1F2A-0000-4C81-8D2B-3F2D0A1B2C3D",
            )
            .await
            .unwrap();
        assert_eq!(challenge.challenge_id, "c1");
        assert_eq!(mock.count_to("auth/email/start"), 1);
    }

    #[tokio::test]
    async fn email_start_reads_the_global_mail_state() {
        let (client, _mock, _store) = test_client(|_| {
            json(
                202,
                r#"{"challengeId":"c1","expiresIn":600,"message":"sent","publicSignup":true,"signupPaused":true,"deliveryDegraded":true}"#,
            )
        });
        let challenge = client.start_email_sign_in("u@x.co", "pc", &new_installation_id()).await.unwrap();
        assert_eq!(
            (challenge.public_signup, challenge.signup_paused, challenge.delivery_degraded),
            (Some(true), Some(true), Some(true))
        );
        let (client, _mock, _store) =
            test_client(|_| json(202, r#"{"challengeId":"c1","expiresIn":600,"message":"sent"}"#));
        let challenge = client.start_email_sign_in("u@x.co", "pc", &new_installation_id()).await.unwrap();
        assert_eq!(challenge.signup_paused, None, "an older server's 202 leaves the earlier reading in place");
    }

    #[tokio::test]
    async fn email_start_rejects_invalid_email_client_side() {
        let (client, mock, _store) = test_client(|_| unreachable!());
        assert!(matches!(
            client
                .start_email_sign_in("nope", "pc", &new_installation_id())
                .await,
            Err(ApiError::InvalidInput(_))
        ));
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn verify_unwraps_auth_envelope() {
        let (client, _mock, _store) = test_client(|_| {
            json(
                200,
                r#"{"auth":{"accessToken":"a1","refreshToken":"r1","user":{"id":"u","email":"e@x.co"}}}"#,
            )
        });
        let auth = client.verify_email_sign_in("c1", "123456").await.unwrap();
        assert_eq!(auth.access_token, "a1");
    }

    #[tokio::test]
    async fn verify_reports_a_refused_code_as_a_code_error_not_an_expired_session() {
        let (client, _mock, _store) = test_client(|_| {
            json(
                401,
                r#"{"error":{"message":"The sign-in code is invalid or expired","code":"INVALID_OR_EXPIRED_CODE"}}"#,
            )
        });
        let result = client.verify_email_sign_in("c1", "123456").await;
        assert_eq!(result.err(), Some(ApiError::InvalidOrExpiredCode));
    }

    #[tokio::test]
    async fn auth_methods_reads_public_signup() {
        let (client, _mock, _store) = test_client(|_| {
            json(
                200,
                r#"{"email":{"enabled":true,"publicSignup":true},"apple":{"enabled":true},"google":{"enabled":false}}"#,
            )
        });
        let email = client.auth_methods().await.unwrap().email;
        assert!(email.public_signup);
        assert!(!email.signup_paused, "absent means not paused");
        let (client, _mock, _store) = test_client(|_| {
            json(
                200,
                r#"{"email":{"enabled":true,"publicSignup":true,"signupPaused":true,"deliveryDegraded":true},"apple":{"enabled":true},"google":{"enabled":false}}"#,
            )
        });
        let email = client.auth_methods().await.unwrap().email;
        assert!(email.signup_paused);
        assert!(email.delivery_degraded);
    }

    #[tokio::test]
    async fn verify_names_a_lapsed_plan_instead_of_a_generic_refusal() {
        let (client, _mock, _store) = test_client(|_| {
            json(
                403,
                r#"{"error":{"message":"Your plan has expired; renew or contact your family","code":"ACCOUNT_EXPIRED"}}"#,
            )
        });
        let err = client.verify_email_sign_in("c1", "123456").await.unwrap_err();
        assert_eq!(err, ApiError::PlanInactive("ACCOUNT_EXPIRED".to_string()));
        // The support prefix is unchanged; the screen reads the code from the message.
        assert_eq!(
            crate::customer_failure::auth_support_prefix(&err),
            "TONO_AUTH_FORBIDDEN"
        );
        assert!(err.to_string().contains("(ACCOUNT_EXPIRED)"));
    }

    #[tokio::test]
    async fn refresh_rotates_tokens_and_stores_new_refresh() {
        let (client, mock, store) = test_client(|request| {
            if request.url.ends_with("auth/refresh") {
                let body: serde_json::Value =
                    serde_json::from_str(request.json_body.as_deref().unwrap()).unwrap();
                assert_eq!(body["refreshToken"], "refresh-1");
                return json(
                    200,
                    r#"{"accessToken":"access-2","refreshToken":"refresh-2"}"#,
                );
            }
            assert_eq!(request.bearer.as_deref(), Some("access-2"));
            json(200, r#"{"user":{"id":"u","email":"e@x.co"}}"#)
        });
        store.set_refresh_token("refresh-1").unwrap();
        let me = client.me().await.unwrap();
        assert_eq!(me.user.id, "u");
        assert_eq!(store.refresh_token().unwrap().as_deref(), Some("refresh-2"));
        assert_eq!(mock.count_to("auth/refresh"), 1);
        // The next authorized call uses the held access token directly.
        client.me().await.unwrap();
        assert_eq!(mock.count_to("auth/refresh"), 1);
        assert_eq!(mock.count_to("/me"), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_401s_coalesce_into_a_single_refresh() {
        let (client, mock, store) = test_client(|request| {
            if request.url.ends_with("auth/refresh") {
                return json(
                    200,
                    r#"{"accessToken":"access-2","refreshToken":"refresh-2"}"#,
                );
            }
            match request.bearer.as_deref() {
                Some("access-2") => json(200, r#"{"user":{"id":"u","email":"e@x.co"}}"#),
                _ => json(
                    401,
                    r#"{"error":{"message":"expired","code":"UNAUTHORIZED"}}"#,
                ),
            }
        });
        store.set_refresh_token("refresh-1").unwrap();
        client
            .adopt(&auth_response("access-1", None))
            .await
            .unwrap();
        let client = Arc::new(client);
        let mut handles = Vec::new();
        for _ in 0..8 {
            let client = client.clone();
            handles.push(tokio::spawn(async move { client.me().await }));
        }
        for handle in handles {
            handle.await.unwrap().unwrap();
        }
        assert_eq!(mock.count_to("auth/refresh"), 1, "refreshes must coalesce");
        assert_eq!(store.refresh_token().unwrap().as_deref(), Some("refresh-2"));
    }

    #[tokio::test]
    async fn retries_once_after_401_then_surfaces_unauthorized() {
        let (client, mock, store) = test_client(|request| {
            if request.url.ends_with("auth/refresh") {
                return json(
                    200,
                    r#"{"accessToken":"access-2","refreshToken":"refresh-2"}"#,
                );
            }
            let _ = request;
            json(
                401,
                r#"{"error":{"message":"expired","code":"UNAUTHORIZED"}}"#,
            )
        });
        store.set_refresh_token("refresh-1").unwrap();
        client
            .adopt(&auth_response("access-1", None))
            .await
            .unwrap();
        assert_eq!(client.me().await.unwrap_err(), ApiError::Unauthorized);
        // Exactly one retry: /me with access-1, refresh, /me with access-2.
        assert_eq!(mock.count_to("/me"), 2);
        assert_eq!(mock.count_to("auth/refresh"), 1);
    }

    #[tokio::test]
    async fn missing_refresh_token_is_unauthorized() {
        let (client, _mock, _store) = test_client(|_| unreachable!());
        assert_eq!(client.me().await.unwrap_err(), ApiError::Unauthorized);
    }

    #[tokio::test]
    async fn device_limit_maps_to_dedicated_error() {
        let (client, _mock, _store) = test_client(|_| {
            json(
                409,
                r#"{"error":{"message":"device limit reached","code":"DEVICE_LIMIT"}}"#,
            )
        });
        assert_eq!(
            client
                .start_email_sign_in("u@x.co", "pc", &new_installation_id())
                .await
                .unwrap_err(),
            ApiError::DeviceLimit
        );
    }

    #[tokio::test]
    async fn status_and_envelope_mapping() {
        // 409 with another code stays a generic server error.
        let (client, _mock, _store) =
            test_client(|_| json(409, r#"{"error":{"message":"conflict","code":"OTHER"}}"#));
        assert_eq!(
            client
                .start_email_sign_in("u@x.co", "pc", &new_installation_id())
                .await
                .unwrap_err(),
            ApiError::Server {
                status: 409,
                message: "conflict".to_string()
            }
        );

        let (client, _mock, store) = test_client(|request| {
            if request.url.ends_with("auth/refresh") {
                return json(200, r#"{"accessToken":"a","refreshToken":"r"}"#);
            }
            if request.url.ends_with("/me") {
                return json(403, r#"{"error":{"message":"forbidden"}}"#);
            }
            json(500, r#"{"error":{"message":"boom","code":"X"}}"#)
        });
        store.set_refresh_token("r0").unwrap();
        assert_eq!(client.me().await.unwrap_err(), ApiError::Forbidden);
        assert_eq!(
            client.devices().await.unwrap_err(),
            ApiError::Server {
                status: 500,
                message: "boom".to_string()
            }
        );

        let (client, _mock, store) = test_client(|_| json(404, "{}"));
        store.set_refresh_token("r0").unwrap();
        client.adopt(&auth_response("a", None)).await.unwrap();
        assert_eq!(
            client
                .revoke_device(&new_installation_id())
                .await
                .unwrap_err(),
            ApiError::NotFound
        );
    }

    #[tokio::test]
    async fn transport_failure_maps_to_transport_error() {
        let (client, mock, _store) = test_client(|_| {
            Err(ApiError::Transport {
                kind: TransportKind::Other,
                message: "dns".to_string(),
            })
        });
        // GET retries any transport kind once, so the mock sees two calls
        // and the *original* error propagates.
        assert_eq!(
            client.auth_methods().await.unwrap_err(),
            ApiError::Transport {
                kind: TransportKind::Other,
                message: "dns".to_string()
            }
        );
        assert_eq!(mock.count_to("auth/methods"), 2);
    }

    // ---- bounded transport retry (mainland link policy) ----

    fn fail_then_ok(
        kind: TransportKind,
        ok_status: u16,
        ok_body: &'static str,
    ) -> impl FnMut(&ApiRequest) -> Result<ApiResponse, ApiError> + Send {
        let mut calls = 0_usize;
        move |_request| {
            calls += 1;
            if calls == 1 {
                Err(ApiError::Transport {
                    kind,
                    message: kind_message(kind).to_string(),
                })
            } else {
                Ok(ApiResponse { retry_after_secs: None,
                    status: ok_status,
                    body: ok_body.as_bytes().to_vec(),
                })
            }
        }
    }

    fn kind_message(kind: TransportKind) -> &'static str {
        match kind {
            TransportKind::Dns => "dns",
            TransportKind::Connect => "connect",
            TransportKind::Tls => "tls",
            TransportKind::Timeout => "timeout",
            TransportKind::Other => "other",
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_retries_every_transport_kind_exactly_once() {
        for kind in [
            TransportKind::Dns,
            TransportKind::Connect,
            TransportKind::Tls,
            TransportKind::Timeout,
            TransportKind::Other,
        ] {
            let (client, mock, _store) = test_client(fail_then_ok(
                kind,
                200,
                r#"{"email":{"enabled":true},"apple":{"enabled":false},"google":{"enabled":false}}"#,
            ));
            let methods = client.auth_methods().await.unwrap();
            assert!(methods.email.enabled, "{kind:?}");
            assert!(!methods.email.public_signup, "{kind:?}: absent means invite-only");
            assert_eq!(
                mock.count_to("auth/methods"),
                2,
                "{kind:?} must retry exactly once"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_retry_failure_propagates_the_original_error() {
        let (client, mock, _store) = test_client(|_| {
            Err(ApiError::Transport {
                kind: TransportKind::Connect,
                message: "connect refused".to_string(),
            })
        });
        let err = client.auth_methods().await.unwrap_err();
        assert_eq!(
            err,
            ApiError::Transport {
                kind: TransportKind::Connect,
                message: "connect refused".to_string()
            }
        );
        assert_eq!(mock.count_to("auth/methods"), 2, "one retry, no more");
    }

    /// A refusal on the retry is the session's answer, not a transport failure:
    /// reporting it as "could not reach Tono" hides a refused session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_the_server_refused_is_not_reported_as_unreachable() {
        let (client, mock, store) = test_client(fail_then_ok(
            TransportKind::Connect,
            401,
            r#"{"error":{"message":"revoked","code":"UNAUTHORIZED"}}"#,
        ));
        store.set_refresh_token("refresh-1").unwrap();
        assert_eq!(client.me().await.unwrap_err(), ApiError::Unauthorized);
        assert_eq!(mock.count_to("auth/refresh"), 2, "one transport retry, then the refusal");
    }

    #[derive(Default)]
    struct Verdicts(Mutex<Vec<(u64, SessionVerdict)>>);

    impl SessionVerdictSink for Verdicts {
        fn report(&self, identity_epoch: u64, verdict: SessionVerdict) {
            self.0.lock().unwrap().push((identity_epoch, verdict));
        }
    }

    const REFRESH_REFUSED: &str =
        r#"{"error":{"message":"Invalid or expired refresh token","code":"INVALID_REFRESH_TOKEN"}}"#;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_obsolete_device_replay_under_clock_skew_does_not_refuse_the_current_session() {
        use base64::Engine as _;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ClockSkewTransport {
            expiry: i64,
            active: AtomicUsize,
            device_calls: AtomicUsize,
            first_sent: tokio::sync::Notify,
            first_reply: tokio::sync::Notify,
            replay_sent: tokio::sync::Notify,
            replay_reply: tokio::sync::Notify,
        }

        impl ClockSkewTransport {
            fn token(&self, index: usize) -> String {
                let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(
                    r#"{{"exp":{},"session":"s{index}"}}"#,
                    self.expiry
                ));
                format!("header.{payload}.sig")
            }
        }

        #[async_trait]
        impl HttpTransport for ClockSkewTransport {
            async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiError> {
                if request.url.ends_with("auth/refresh") {
                    let index = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                    return json(200, &serde_json::json!({
                        "accessToken": self.token(index),
                        "refreshToken": format!("r{index}")
                    }).to_string());
                }
                if request.url.ends_with("/devices") {
                    if self.device_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        self.first_sent.notify_one();
                        self.first_reply.notified().await;
                    } else {
                        self.replay_sent.notify_one();
                        self.replay_reply.notified().await;
                    }
                }
                // Each refresh revokes its predecessor, matching the control plane.
                if request.bearer.as_deref() != Some(self.token(self.active.load(Ordering::SeqCst)).as_str()) {
                    return json(401, r#"{"error":{"code":"AUTHENTICATION_FAILED"}}"#);
                }
                if request.url.ends_with("/me") {
                    json(200, &format!(r#"{{"user":{}}}"#, user_json()))
                } else {
                    json(200, r#"{"devices":[]}"#)
                }
            }
        }

        let transport = Arc::new(ClockSkewTransport {
            // A server-valid JWT looks expired when the system clock is ahead of its lifetime.
            expiry: unix_now_secs() - 1,
            active: AtomicUsize::new(0),
            device_calls: AtomicUsize::new(0),
            first_sent: tokio::sync::Notify::new(),
            first_reply: tokio::sync::Notify::new(),
            replay_sent: tokio::sync::Notify::new(),
            replay_reply: tokio::sync::Notify::new(),
        });
        let verdicts = Arc::new(Verdicts::default());
        let client = Arc::new(ApiClient::new(
            DEFAULT_BASE_URL, transport.clone(), Arc::new(MemoryCredentialStore::new()),
        ).unwrap().with_verdict_sink(verdicts.clone()));
        client.adopt(&auth_response(&transport.token(0), Some("r0"))).await.unwrap();
        let devices = tokio::spawn({
            let client = client.clone();
            async move { client.devices().await }
        });
        tokio::time::timeout(Duration::from_secs(2), transport.first_sent.notified()).await.unwrap();
        client.me().await.unwrap();
        transport.first_reply.notify_one();
        tokio::time::timeout(Duration::from_secs(2), transport.replay_sent.notified()).await.unwrap();
        client.me().await.unwrap();
        transport.replay_reply.notify_one();
        let response = tokio::time::timeout(Duration::from_secs(2), devices).await.unwrap().unwrap();
        assert!(matches!(response.unwrap_err(), ApiError::Server { status: 401, .. }));
        assert_eq!(transport.active.load(Ordering::SeqCst), 3);
        assert!(verdicts.0.lock().unwrap().iter().all(|(_, verdict)| {
            !matches!(verdict, SessionVerdict::Refused { .. })
        }), "obsolete replay must not permanently refuse a valid rotated session");
    }

    #[tokio::test]
    async fn a_current_replay_401_still_refuses_the_session() {
        let (client, _, _) = test_client(|request| {
            if request.url.ends_with("auth/refresh") {
                return json(200, r#"{"accessToken":"current","refreshToken":"refresh-2"}"#);
            }
            json(401, r#"{"error":{"code":"AUTHENTICATION_FAILED"}}"#)
        });
        let verdicts = Arc::new(Verdicts::default());
        let client = client.with_verdict_sink(verdicts.clone());
        client.adopt(&auth_response("old", Some("refresh-1"))).await.unwrap();
        assert_eq!(client.me().await.unwrap_err(), ApiError::Unauthorized);
        assert!(verdicts.0.lock().unwrap().iter().any(|(_, verdict)| {
            matches!(verdict, SessionVerdict::Refused { .. })
        }), "a refusal of the current refreshed token must remain authoritative");
    }

    #[tokio::test]
    async fn a_replay_401_without_a_committed_successor_still_refuses_the_session() {
        let (client, _, _) = test_client(|_| {
            json(401, r#"{"error":{"code":"AUTHENTICATION_FAILED"}}"#)
        });
        let verdicts = Arc::new(Verdicts::default());
        let client = client.with_verdict_sink(verdicts.clone());
        client.adopt(&auth_response("current", Some("refresh-1"))).await.unwrap();
        let identity = client.diagnostics_log_identity().await;
        // Another first-401 handler clears the bearer before its refresh has committed.
        // That alone does not prove an accepted successor to this replay's token exists.
        client.state.lock().await.access_token = None;
        let response = client.send(
            HttpMethod::Get, endpoints::ME, None, &[], Some("current"), SessionUse::Decisive(identity),
        ).await;
        assert_eq!(response.unwrap_err(), ApiError::Unauthorized);
        assert!(verdicts.0.lock().unwrap().iter().any(|(_, verdict)| {
            matches!(verdict, SessionVerdict::Refused { .. })
        }), "only a committed different token can supersede a decisive refusal");
    }

    /// #582 T1: a refusal that only the transport retry heard still reaches the
    /// sink, once; the first attempt's stale-token 401 is not a refusal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refresh_refused_on_the_transport_retry_reports_one_refusal() {
        let mut refreshes = 0_usize;
        let (client, mock, _store) = test_client(move |request| {
            if request.url.ends_with("auth/refresh") {
                refreshes += 1;
                if refreshes == 1 {
                    return Err(ApiError::Transport {
                        kind: TransportKind::Connect,
                        message: "connect".to_string(),
                    });
                }
                return json(401, REFRESH_REFUSED);
            }
            json(401, r#"{"error":{"code":"UNAUTHORIZED","message":"stale"}}"#)
        });
        let verdicts = Arc::new(Verdicts::default());
        let client = client.with_verdict_sink(verdicts.clone());
        client.adopt(&auth_response("access", Some("refresh-1"))).await.unwrap();
        let identity = client.diagnostics_log_identity().await;
        assert_eq!(client.me().await.unwrap_err(), ApiError::Unauthorized);
        assert_eq!(mock.count_to("auth/refresh"), 2, "one transport retry, then the refusal");
        assert_eq!(
            *verdicts.0.lock().unwrap(),
            vec![(identity, SessionVerdict::Refused { code: Some("INVALID_REFRESH_TOKEN".to_string()) })],
        );
    }

    /// #582 T2: early renewal swallows its refresh error so the request can go
    /// out on the old token, but the refusal is still reported even when that
    /// request then fails in transport. A retired identity's late refusal is not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refusal_during_early_renewal_is_reported_but_a_retired_identitys_is_not() {
        use base64::Engine as _;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"exp":{}}}"#, unix_now_secs() + 30));
        let expiring = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
        let (client, _mock, _store) = test_client(|request| {
            if request.url.ends_with("auth/refresh") {
                return json(401, REFRESH_REFUSED);
            }
            Err(ApiError::Transport {
                kind: TransportKind::Timeout,
                message: "timeout".to_string(),
            })
        });
        let verdicts = Arc::new(Verdicts::default());
        let client = client.with_verdict_sink(verdicts.clone());
        client.adopt(&auth_response(&expiring, Some("refresh-1"))).await.unwrap();
        let identity = client.diagnostics_log_identity().await;
        assert!(matches!(client.me().await, Err(ApiError::Transport { .. })));
        assert_eq!(
            *verdicts.0.lock().unwrap(),
            vec![(identity, SessionVerdict::Refused { code: Some("INVALID_REFRESH_TOKEN".to_string()) })],
        );

        // Account A's refresh is refused only after account B has signed in.
        #[derive(Default)]
        struct HeldRefresh {
            started: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }
        #[async_trait]
        impl HttpTransport for HeldRefresh {
            async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiError> {
                if request.url.ends_with("auth/refresh") {
                    self.started.notify_one();
                    self.release.notified().await;
                    return json(401, REFRESH_REFUSED);
                }
                json(401, r#"{"error":{"code":"UNAUTHORIZED","message":"stale"}}"#)
            }
        }
        let transport = Arc::new(HeldRefresh::default());
        let late = Arc::new(Verdicts::default());
        let client = Arc::new(
            ApiClient::new(DEFAULT_BASE_URL, transport.clone(), Arc::new(MemoryCredentialStore::new()))
                .unwrap()
                .with_verdict_sink(late.clone()),
        );
        client.adopt(&auth_response("a-access", Some("a-refresh"))).await.unwrap();
        let request_client = client.clone();
        let request = tokio::spawn(async move { request_client.me().await });
        tokio::time::timeout(Duration::from_secs(2), transport.started.notified()).await.unwrap();
        client.adopt(&auth_response("b-access", Some("b-refresh"))).await.unwrap();
        transport.release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(2), request).await.unwrap().unwrap();
        assert_eq!(result.unwrap_err(), ApiError::Unauthorized);
        assert!(late.0.lock().unwrap().is_empty(), "A's late refusal must not reach B's sink");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn post_retries_only_dns_and_connect() {
        for (kind, expected_calls) in [
            (TransportKind::Dns, 2_usize),
            (TransportKind::Connect, 2),
            (TransportKind::Timeout, 1),
            (TransportKind::Tls, 1),
            (TransportKind::Other, 1),
        ] {
            let (client, mock, _store) = test_client(fail_then_ok(
                kind,
                200,
                r#"{"challengeId":"c1","expiresIn":600,"message":"sent"}"#,
            ));
            let outcome = client
                .start_email_sign_in("user@example.com", "pc", &new_installation_id())
                .await;
            if expected_calls == 2 {
                assert!(outcome.is_ok(), "{kind:?} must retry and succeed");
            } else {
                assert!(outcome.is_err(), "{kind:?} must not retry a POST");
            }
            assert_eq!(
                mock.count_to("auth/email/start"),
                expected_calls,
                "{kind:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_and_parse_failures_never_retry() {
        // 500 with an error envelope: a status, not a transport failure.
        let (client, mock, _store) =
            test_client(|_| json(500, r#"{"error":{"message":"boom","code":"X"}}"#));
        assert!(client.auth_methods().await.is_err());
        assert_eq!(
            mock.count_to("auth/methods"),
            1,
            "HTTP statuses never retry"
        );

        // 200 with garbage: a parse failure, not a transport failure.
        let (client, mock, _store) = test_client(|_| json(200, "{not the schema"));
        assert!(client.auth_methods().await.is_err());
        assert_eq!(
            mock.count_to("auth/methods"),
            1,
            "parse failures never retry"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn email_verify_post_never_retries_on_timeout() {
        let (client, mock, _store) = test_client(|_| {
            Err(ApiError::Transport {
                kind: TransportKind::Timeout,
                message: "timeout".to_string(),
            })
        });
        assert!(client.verify_email_sign_in("c1", "123456").await.is_err());
        assert_eq!(
            mock.count_to("auth/email/verify"),
            1,
            "a possibly-delivered code must never be sent twice"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_post_never_retries_on_timeout() {
        // /me 401s → refresh (POST, Timeout) → must not be retried.
        let (client, mock, store) = test_client(|request| {
            if request.url.ends_with("auth/refresh") {
                return Err(ApiError::Transport {
                    kind: TransportKind::Timeout,
                    message: "timeout".to_string(),
                });
            }
            json(
                401,
                r#"{"error":{"message":"expired","code":"UNAUTHORIZED"}}"#,
            )
        });
        store.set_refresh_token("refresh-1").unwrap();
        assert!(client.me().await.is_err());
        assert_eq!(
            mock.count_to("auth/refresh"),
            1,
            "refresh POST must not retry a timeout"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn logout_post_never_retries_on_timeout() {
        let (client, mock, store) = test_client(|request| {
            if request.url.ends_with("auth/refresh") {
                return json(
                    200,
                    r#"{"accessToken":"access-2","refreshToken":"refresh-2"}"#,
                );
            }
            if request.url.ends_with("auth/logout") {
                return Err(ApiError::Transport {
                    kind: TransportKind::Timeout,
                    message: "timeout".to_string(),
                });
            }
            json(200, r#"{"user":{"id":"u1","email":"e@x.co"}}"#)
        });
        store.set_refresh_token("refresh-1").unwrap();
        client.me().await.unwrap();
        client.logout().await.unwrap();
        assert_eq!(
            mock.count_to("auth/logout"),
            1,
            "logout must not retry a timeout"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn combined_retry_then_401_replay_bound() {
        // First GET: Connect failure → transport retry succeeds with 401 →
        // refresh → replay succeeds. Bounds: 2 calls for the first logical
        // send (attempt + retry), exactly 1 refresh, 1 replay.
        let (client, mock, store) = test_client(|request| {
            if request.url.ends_with("auth/refresh") {
                return json(
                    200,
                    r#"{"accessToken":"access-2","refreshToken":"refresh-2"}"#,
                );
            }
            if request.url.ends_with("/me") {
                match request.bearer.as_deref() {
                    Some("access-2") => {
                        return json(200, r#"{"user":{"id":"u1","email":"e@x.co"}}"#);
                    }
                    Some("access-1") => return json(401, r#"{"error":{"message":"expired"}}"#),
                    _ => {}
                }
            }
            if request.url.ends_with("auth/methods") {
                static CALLS: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                    return Err(ApiError::Transport {
                        kind: TransportKind::Connect,
                        message: "connect".to_string(),
                    });
                }
                return json(
                    200,
                    r#"{"email":{"enabled":true},"apple":{"enabled":false},"google":{"enabled":false}}"#,
                );
            }
            unreachable!()
        });
        store.set_refresh_token("refresh-1").unwrap();
        client
            .adopt(&auth_response("access-1", None))
            .await
            .unwrap();
        client.auth_methods().await.unwrap(); // transport fail → retry → ok
        assert_eq!(mock.count_to("auth/methods"), 2, "one transport retry");
        client.me().await.unwrap(); // 401 → refresh → replay ok
        assert_eq!(mock.count_to("auth/refresh"), 1, "one 401 replay");
    }

    // ---- diagnostics upload ----

    fn sample_report() -> DiagnosticsReport {
        DiagnosticsReport {
            schema_version: DIAGNOSTICS_SCHEMA_VERSION,
            reported_at_ms: 1_712_345_678_901,
            app_version: "0.0.3".to_string(),
            os_version: "Windows 11 Pro".to_string(),
            os_arch: "x86_64".to_string(),
            ui_state: "protectedOffline".to_string(),
            account_state: "ready".to_string(),
            retry_attempt: 2,
            steps: vec![DiagnosticsStep {
                key: "preparing".to_string(),
                state: "completed".to_string(),
                elapsed_ms: Some(1200),
            }],
            audit_log_path: "%USERPROFILE%/traffic-audit.jsonl".to_string(),
            service_log_path: r"C:\ProgramData\Tono\logs\tono-service.log".to_string(),
            ..DiagnosticsReport::default()
        }
    }

    #[tokio::test]
    async fn diagnostics_upload_posts_the_wrapped_report_and_returns_the_code() {
        let (client, mock, store) = test_client(|request| {
            assert!(request.url.ends_with("api/v1/diagnostics/reports"));
            assert_eq!(request.method, HttpMethod::Post);
            assert_eq!(request.bearer.as_deref(), Some("access-1"));
            let body: serde_json::Value =
                serde_json::from_str(request.json_body.as_deref().unwrap()).unwrap();
            // The payload is wrapped in `report` and camelCased.
            assert_eq!(body["report"]["schemaVersion"], 1);
            assert_eq!(body["report"]["uiState"], "protectedOffline");
            assert_eq!(body["report"]["steps"][0]["elapsedMs"], 1200);
            json(
                200,
                r#"{"referenceCode":"TON-4F2K-9QX1","receivedAt":1712345678}"#,
            )
        });
        store.set_refresh_token("r0").unwrap();
        client
            .adopt(&auth_response("access-1", None))
            .await
            .unwrap();
        let receipt = client
            .upload_diagnostics_report(&sample_report())
            .await
            .unwrap();
        assert_eq!(receipt.reference_code, "TON-4F2K-9QX1");
        assert_eq!(receipt.received_at, Some(1_712_345_678));
        assert_eq!(mock.count_to("diagnostics/reports"), 1);
    }

    #[tokio::test]
    async fn diagnostics_upload_rejects_a_receipt_without_a_code() {
        let (client, _mock, store) = test_client(|_| json(200, r#"{"referenceCode":"   "}"#));
        store.set_refresh_token("r0").unwrap();
        client
            .adopt(&auth_response("access-1", None))
            .await
            .unwrap();
        assert_eq!(
            client
                .upload_diagnostics_report(&sample_report())
                .await
                .unwrap_err(),
            ApiError::InvalidResponse
        );
    }

    async fn assert_account_status_keeps_credentials(code: &'static str) {
        let (client, mock, store) = test_client(move |_| {
            json(403, &format!(r#"{{"error":{{"code":"{code}"}}}}"#))
        });
        let verdicts = Arc::new(Verdicts::default());
        let client = client.with_verdict_sink(verdicts.clone());
        store.set_refresh_token("r0").unwrap();
        client.adopt(&auth_response("access-1", None)).await.unwrap();
        let identity = client.diagnostics_log_identity().await;
        verdicts.0.lock().unwrap().clear();
        assert_eq!(client.me().await.unwrap_err(), ApiError::Forbidden);
        assert_eq!(*verdicts.0.lock().unwrap(), vec![(identity, SessionVerdict::Forbidden)]);
        assert_eq!(store.refresh_token().unwrap().as_deref(), Some("r0"));
        assert_eq!(client.diagnostics_log_identity().await, identity);
        assert_eq!(mock.count_to("auth/refresh"), 0);
        assert_eq!(mock.count_to("auth/logout"), 0);
    }

    #[tokio::test]
    async fn account_contract_plan_expired_is_not_a_logout() {
        assert_account_status_keeps_credentials("PLAN_EXPIRED").await;
    }

    #[tokio::test]
    async fn account_contract_quota_exhausted_is_not_a_logout() {
        assert_account_status_keeps_credentials("QUOTA_EXHAUSTED").await;
    }

    #[tokio::test]
    async fn account_contract_device_reauth_required_is_not_a_logout() {
        assert_account_status_keeps_credentials("DEVICE_REAUTH_REQUIRED").await;
    }

    #[test]
    fn retry_after_accepts_only_nonnegative_integer_seconds() {
        assert_eq!(retry_after_seconds(" 120 "), Some(120));
        assert_eq!(retry_after_seconds("0"), Some(0));
        assert_eq!(retry_after_seconds("-1"), None);
        assert_eq!(retry_after_seconds("+1"), None);
        assert_eq!(retry_after_seconds("1.5"), None);
        assert_eq!(retry_after_seconds("Wed, 21 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(retry_after_seconds("18446744073709551616"), None);
    }

    #[tokio::test]
    async fn telemetry_429_preserves_retry_after_without_refresh_or_logout() {
        let (client, mock, store) = test_client(|_| {
            let mut response = json(429, r#"{"error":{"code":"RATE_LIMITED"}}"#)?;
            response.retry_after_secs = Some(120);
            Ok(response)
        });
        store.set_refresh_token("r0").unwrap();
        client.adopt(&auth_response("access-1", None)).await.unwrap();
        let identity = client.diagnostics_log_identity().await;
        assert_eq!(client.upload_saved_telemetry(endpoints::TELEMETRY_DIAGNOSTICS, "{}", identity).await.unwrap_err(),
            ApiError::RateLimited { retry_after_secs: Some(120) });
        assert_eq!(store.refresh_token().unwrap().as_deref(), Some("r0"));
        assert_eq!(mock.count_to("auth/refresh"), 0);
        assert_eq!(mock.count_to("telemetry/diagnostics"), 1);
    }

    #[tokio::test]
    async fn rate_limited_uploads_map_to_their_own_error() {
        let (client, _mock, store) = test_client(|_| {
            json(
                429,
                r#"{"error":{"message":"slow down","code":"RATE_LIMITED"}}"#,
            )
        });
        store.set_refresh_token("r0").unwrap();
        client
            .adopt(&auth_response("access-1", None))
            .await
            .unwrap();
        assert_eq!(
            client
                .upload_diagnostics_report(&sample_report())
                .await
                .unwrap_err(),
            ApiError::RateLimited { retry_after_secs: None }
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn diagnostics_upload_never_retries_a_timeout() {
        let (client, mock, store) = test_client(|_| {
            Err(ApiError::Transport {
                kind: TransportKind::Timeout,
                message: "timeout".to_string(),
            })
        });
        store.set_refresh_token("r0").unwrap();
        client
            .adopt(&auth_response("access-1", None))
            .await
            .unwrap();
        assert!(
            client
                .upload_diagnostics_report(&sample_report())
                .await
                .is_err()
        );
        assert_eq!(
            mock.count_to("diagnostics/reports"),
            1,
            "a possibly-delivered report must never be sent twice"
        );
    }

    #[test]
    fn diagnostics_report_serializes_exactly_the_whitelisted_keys() {
        // The wire contract, spelled out. A field added to the struct without
        // a deliberate update here fails this test — which is the point.
        let value = serde_json::to_value(sample_report()).unwrap();
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "accountState",
                "appVersion",
                "auditLogPath",
                "catalogRevision",
                "dnsEnabled",
                "dnsLastError",
                "error",
                "failedStage",
                "killSwitchLastError",
                "killSwitchLive",
                "killSwitchMode",
                "killSwitchWanted",
                "osArch",
                "osVersion",
                "reportedAtMs",
                "retryAttempt",
                "schemaVersion",
                "selectedServer",
                "serviceBuild",
                "serviceLogPath",
                "serviceProtocol",
                "steps",
                "totalElapsedMs",
                "uiState",
                "virtualAdapters",
            ]
        );
        let step = value["steps"][0].as_object().unwrap();
        let mut step_keys: Vec<&str> = step.keys().map(String::as_str).collect();
        step_keys.sort_unstable();
        assert_eq!(step_keys, ["elapsedMs", "key", "state"]);
    }

    fn sample_connect_failure() -> ConnectFailureReport {
        ConnectFailureReport {
            ts: 1_725_000_000_000,
            stage: "checkingExit".to_string(),
            code: "CORE_EXIT_UNREACHABLE".to_string(),
            error: None,
            node: "Tokyo · Sakura".to_string(),
            app_version: "0.0.72".to_string(),
            os_version: "Windows 11 Pro".to_string(),
            os_arch: "x86_64".to_string(),
            platform: "windows".to_string(),
            core_errors: Some(vec!["dial tcp: i/o timeout".to_string()]),
            tcp_delay_ms: None,
            exit_delay_ms: None,
            transport: Some("tcp".to_string()),
        }
    }

    #[test]
    fn connect_failure_report_serializes_only_the_accepted_keys() {
        let accepted = [
            "ts", "stage", "code", "error", "node", "appVersion", "osVersion", "osArch",
            "platform", "coreErrors", "tcpDelayMs", "exitDelayMs", "transport",
        ];
        let value = serde_json::to_value(sample_connect_failure()).unwrap();
        let keys: Vec<&str> = value.as_object().unwrap().keys().map(String::as_str).collect();
        assert!(keys.iter().all(|key| accepted.contains(key)), "{keys:?}");
        assert_eq!(value["platform"], "windows");
        assert!(value.get("error").is_none());
        assert!(value.get("tcpDelayMs").is_none());
        assert_eq!(value["coreErrors"][0], "dial tcp: i/o timeout");
        assert_eq!(value["transport"], "tcp");
    }

    #[test]
    fn connect_failure_report_drops_an_invalid_transport_and_clips_core_errors() {
        let mut report = sample_connect_failure();
        report.transport = Some("quic".to_string());
        report.core_errors = Some(
            (0..25)
                .map(|_| "x".repeat(400))
                .chain(std::iter::once(String::new()))
                .collect(),
        );
        let prepared = report.for_wire().unwrap();
        assert!(prepared.transport.is_none());
        assert_eq!(prepared.core_errors.as_ref().unwrap().len(), 20);
        assert!(prepared
            .core_errors
            .as_ref()
            .unwrap()
            .iter()
            .all(|line| line.chars().count() == 200));
    }

    #[tokio::test]
    async fn connect_failure_posts_the_unwrapped_body() {
        let (client, mock, store) = test_client(|request| {
            assert!(request.url.ends_with("api/v1/telemetry/failures"));
            assert_eq!(request.method, HttpMethod::Post);
            let body: serde_json::Value =
                serde_json::from_str(request.json_body.as_deref().unwrap()).unwrap();
            assert!(body.get("report").is_none());
            assert_eq!(body["kind"], serde_json::Value::Null);
            assert_eq!(body["stage"], "checkingExit");
            assert_eq!(body["code"], "CORE_EXIT_UNREACHABLE");
            assert_eq!(body["node"], "Tokyo · Sakura");
            json(202, r#"{"accepted":true}"#)
        });
        store.set_refresh_token("r0").unwrap();
        client
            .adopt(&auth_response("access-1", None))
            .await
            .unwrap();
        let receipt = client
            .upload_connect_failure(&sample_connect_failure())
            .await
            .unwrap();
        assert!(receipt.accepted);
        assert_eq!(mock.count_to("telemetry/failures"), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connect_failure_upload_never_retries_a_timeout() {
        let (client, mock, store) = test_client(|_| {
            Err(ApiError::Transport {
                kind: TransportKind::Timeout,
                message: "timeout".to_string(),
            })
        });
        store.set_refresh_token("r0").unwrap();
        client
            .adopt(&auth_response("access-1", None))
            .await
            .unwrap();
        assert!(
            client
                .upload_connect_failure(&sample_connect_failure())
                .await
                .is_err()
        );
        assert_eq!(
            mock.count_to("telemetry/failures"),
            1,
            "a possibly-delivered failure must never be sent twice"
        );
    }

    #[tokio::test]
    async fn revoke_device_validates_uuid() {
        let (client, mock, _store) = test_client(|_| unreachable!());
        assert!(matches!(
            client.revoke_device("not-a-uuid").await,
            Err(ApiError::InvalidInput(_))
        ));
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn logout_posts_refresh_token_and_wipes_local_state() {
        let (client, mock, store) = test_client(|request| {
            if request.url.ends_with("auth/logout") {
                let body: serde_json::Value =
                    serde_json::from_str(request.json_body.as_deref().unwrap()).unwrap();
                assert_eq!(body["refreshToken"], "refresh-1");
            }
            json(200, "{}")
        });
        store.set_refresh_token("refresh-1").unwrap();
        client
            .adopt(&auth_response("access-1", None))
            .await
            .unwrap();
        client.logout().await.unwrap();
        assert_eq!(mock.count_to("auth/logout"), 1);
        assert_eq!(store.refresh_token().unwrap(), None);
        // Subsequent authorized calls cannot refresh anymore.
        assert_eq!(client.me().await.unwrap_err(), ApiError::Unauthorized);
    }

    #[tokio::test]
    async fn held_logout_cannot_revoke_or_wipe_a_replacement_session() {
        #[derive(Default)]
        struct HeldLogout {
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
            requests: Mutex<Vec<ApiRequest>>,
        }
        #[async_trait]
        impl HttpTransport for HeldLogout {
            async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiError> {
                let first = {
                    let mut requests = self.requests.lock().unwrap();
                    requests.push(request);
                    requests.len() == 1
                };
                if first {
                    self.entered.notify_one();
                    self.release.notified().await;
                    json(401, "{}")
                } else {
                    json(200, "{}")
                }
            }
        }
        let transport = Arc::new(HeldLogout::default());
        let store = Arc::new(MemoryCredentialStore::new());
        let client = Arc::new(ApiClient::new("https://api.example.test", transport.clone(), store.clone()).unwrap());
        client.adopt(&auth_response("old-access", Some("old-refresh"))).await.unwrap();
        let task_client = client.clone();
        let logout = tokio::spawn(async move { task_client.logout().await });
        tokio::time::timeout(Duration::from_secs(2), transport.entered.notified()).await.unwrap();
        client.adopt(&auth_response("new-access", Some("new-refresh"))).await.unwrap();
        transport.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), logout).await.unwrap().unwrap().unwrap();
        assert_eq!(store.refresh_token().unwrap().as_deref(), Some("new-refresh"));
        assert_eq!(client.state.lock().await.access_token.as_deref(), Some("new-access"));
        let sent = transport.requests.lock().unwrap();
        assert_eq!(sent.len(), 1, "late logout must not retry with the replacement identity");
        assert_eq!(sent[0].bearer.as_deref(), Some("old-access"));
        let body: serde_json::Value = serde_json::from_str(sent[0].json_body.as_deref().unwrap()).unwrap();
        assert_eq!(body["refreshToken"], "old-refresh");
    }

    #[tokio::test]
    async fn held_json_failure_cannot_replay_an_old_payload_under_a_replacement_account() {
        #[derive(Default)]
        struct HeldReport {
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
            requests: Mutex<Vec<ApiRequest>>,
        }
        #[async_trait]
        impl HttpTransport for HeldReport {
            async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiError> {
                let first = {
                    let mut requests = self.requests.lock().unwrap();
                    requests.push(request);
                    requests.len() == 1
                };
                if first {
                    self.entered.notify_one();
                    self.release.notified().await;
                    json(401, "{}")
                } else {
                    json(200, r#"{"referenceCode":"wrong-account","receivedAt":1}"#)
                }
            }
        }
        let transport = Arc::new(HeldReport::default());
        let store = Arc::new(MemoryCredentialStore::new());
        let client = Arc::new(ApiClient::new("https://api.example.test", transport.clone(), store.clone()).unwrap());
        client.adopt(&auth_response("old-access", Some("old-refresh"))).await.unwrap();
        let identity = client.diagnostics_log_identity().await;
        let task_client = client.clone();
        let upload = tokio::spawn(async move { task_client.upload_diagnostics_report(&sample_report()).await });
        tokio::time::timeout(Duration::from_secs(2), transport.entered.notified()).await.unwrap();
        client.adopt(&auth_response("new-access", Some("new-refresh"))).await.unwrap();
        transport.release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(2), upload).await.unwrap().unwrap();
        assert_eq!(transport.requests.lock().unwrap().len(), 1, "A's report must never be sent with B's bearer");
        assert_eq!(result, Err(ApiError::Unauthorized));
        assert_eq!(store.refresh_token().unwrap().as_deref(), Some("new-refresh"));
        // Account replacement before dispatch, not only while a response is held.
        assert_eq!(client.upload_diagnostics_report_for_identity(&sample_report(), identity).await,
            Err(ApiError::Unauthorized));
        assert_eq!(transport.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn logout_request_omits_null_refresh_token() {
        // The server 400s on an explicit JSON null (it is not `undefined`).
        let json = serde_json::to_value(LogoutRequest {
            refresh_token: None,
        })
        .unwrap();
        assert_eq!(json, serde_json::json!({}));
        let json = serde_json::to_value(LogoutRequest {
            refresh_token: Some("r".to_string()),
        })
        .unwrap();
        assert_eq!(json, serde_json::json!({"refreshToken": "r"}));
    }

    #[tokio::test]
    async fn adopt_persists_refresh_token_when_present() {
        let (client, _mock, store) = test_client(|_| unreachable!());
        client
            .adopt(&auth_response("a", Some("r-new")))
            .await
            .unwrap();
        assert_eq!(store.refresh_token().unwrap().as_deref(), Some("r-new"));
        // Without a refresh token the stored one survives.
        client.adopt(&auth_response("a2", None)).await.unwrap();
        assert_eq!(store.refresh_token().unwrap().as_deref(), Some("r-new"));
    }

    #[tokio::test]
    async fn exit_catalog_decodes_response() {
        let (client, _mock, store) = test_client(|_| {
            json(
                200,
                r#"{"revision":3,"yaml":"proxies: []","sha256":"x","updatedAt":42}"#,
            )
        });
        store.set_refresh_token("r0").unwrap();
        client.adopt(&auth_response("a", None)).await.unwrap();
        let catalog = client.exit_catalog().await.unwrap();
        assert_eq!(catalog.revision, 3);
        assert_eq!(catalog.updated_at, Some(42));
        // A18: a missing `hy2AutoSwitch` is false.
        assert!(!catalog.hy2_auto_switch);
        let catalog_request = _mock
            .requests()
            .into_iter()
            .find(|request| request.url.ends_with("exit-catalog"))
            .expect("catalog GET");
        assert!(catalog_request.headers.iter().any(|(name, value)| {
            name == "X-Tono-Accept" && value == "hy2"
        }));
    }

    #[tokio::test]
    async fn exit_catalog_advertises_node_home_only_when_capable() {
        let (client, _mock, store) = test_client(|_| {
            json(
                200,
                r#"{"revision":4,"yaml":"proxies: []","sha256":"x","routingDigestVersion":2,"routingSha256":"za3ddOVLQnwodcZEMSzcxcHOoIPBS8VYhcbTs7OaVK8","routing":{"homeTunnel":{"homeExitId":"he-1","clientUuid":"11111111-2222-4333-8444-555555555555","exitBaseNames":["Los Angeles · Mesa"]}}}"#,
            )
        });
        store.set_refresh_token("r0").unwrap();
        client.adopt(&auth_response("a", None)).await.unwrap();
        let catalog = client.exit_catalog_with_capabilities(true).await.unwrap();
        assert_eq!(catalog.routing_digest_version, Some(2));
        assert_eq!(
            catalog.routing.as_ref().and_then(|r| r.home_tunnel.as_ref()).map(|t| t.home_exit_id.as_str()),
            Some("he-1")
        );
        let catalog_request = _mock
            .requests()
            .into_iter()
            .find(|request| request.url.ends_with("exit-catalog"))
            .expect("catalog GET");
        assert!(catalog_request.headers.iter().any(|(name, value)| {
            name == "X-Tono-Accept" && value == "hy2, node-home"
        }));
    }

    #[test]
    fn base_url_rejects_non_printable_authority() {
        for bad in [
            "https://api afk.ccwu.cc",
            "https://api.afk.ccwu.c\ncc",
            "https://\tapi.afk.ccwu.cc",
            "https://api.afk.ccwü.cc",
            "https://user@api.afk.ccwu.cc",
        ] {
            assert_eq!(
                validate_base_url(bad),
                Err(ApiError::InvalidConfiguration),
                "{bad:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn in_flight_refresh_cannot_clobber_a_newer_session() {
        // The refresh response is held back until adopt() installs a new
        // session; the stale result must be discarded, never committed (L3).
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let started_tx = std::sync::Mutex::new(Some(started_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (client, mock, store) = test_client(move |request| {
            if request.url.ends_with("auth/refresh") {
                if let Some(tx) = started_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                // Block until the test has run adopt().
                release_rx.recv().unwrap();
                return json(
                    200,
                    r#"{"accessToken":"access-old","refreshToken":"refresh-old"}"#,
                );
            }
            assert_eq!(request.bearer.as_deref(), Some("access-new"));
            json(200, r#"{"user":{"id":"u","email":"e@x.co"}}"#)
        });
        store.set_refresh_token("refresh-1").unwrap();
        let client = Arc::new(client);
        let task_client = client.clone();
        let pending = tokio::spawn(async move { task_client.me().await });
        // The refresh request is now blocked inside the mock.
        started_rx.await.unwrap();
        client
            .adopt(&auth_response("access-new", Some("refresh-new")))
            .await
            .unwrap();
        release_tx.send(()).unwrap();
        assert_eq!(pending.await.unwrap(), Err(ApiError::Unauthorized));
        assert_eq!(mock.count_to("me"), 0, "the retired request cannot borrow the new token");
        let me = client.me().await.unwrap();
        assert_eq!(me.user.id, "u");
        assert_eq!(
            store.refresh_token().unwrap().as_deref(),
            Some("refresh-new"),
            "stale refresh must not overwrite the new session"
        );
        assert_eq!(mock.count_to("auth/refresh"), 1);
    }
}

#[cfg(test)]
mod connect_failure_report_tests {
    use super::*;

    #[test]
    fn a_window_names_its_platform_only_when_set() {
        let report = TelemetryWindowReport {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            kind: TELEMETRY_KIND_PERIODIC_WINDOW.to_string(),
            window_start_ms: 0,
            window_end_ms: 1,
            app_version: "0.0.73".to_string(),
            os_version: "Windows 11".to_string(),
            os_arch: "x86_64".to_string(),
            ui_state: "connected".to_string(),
            account_state: "ready".to_string(),
            selected_server: None,
            catalog_revision: None,
            kill_switch_mode: None,
            kill_switch_wanted: None,
            kill_switch_live: None,
            dns_enabled: None,
            exit_delay_ms: None,
            exit_delay_at_ms: None,
            tcp_delay_ms: None,
            tcp_delay_at_ms: None,
            platform: Some("windows".to_string()),
            bytes_by_route: None,
            route_bytes_interval: None,
            event_count: 0,
            events_dropped: 0,
            events: Vec::new(),
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["platform"], "windows");
        let unnamed = TelemetryWindowReport { platform: None, ..report };
        assert!(serde_json::to_value(&unnamed).unwrap().get("platform").is_none());
    }

    #[test]
    fn a_disconnect_event_names_bytes_up_and_down_only_when_set() {
        let event: TelemetryEvent = serde_json::from_value(serde_json::json!({
            "ts": 1,
            "kind": "disconnectOk",
            "elapsedMs": 1500,
            "bytesUp": 11,
            "bytesDown": 22,
        }))
        .unwrap();
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["bytesUp"], 11);
        assert_eq!(value["bytesDown"], 22);
        assert_eq!(value["elapsedMs"], 1500);
        let unnamed = TelemetryEvent {
            bytes_up: None,
            bytes_down: None,
            elapsed_ms: None,
            ..event
        };
        let omitted = serde_json::to_value(&unnamed).unwrap();
        assert!(omitted.get("bytesUp").is_none());
        assert!(omitted.get("bytesDown").is_none());
        assert!(omitted.get("elapsedMs").is_none());
    }

    #[test]
    fn a_window_names_bytes_by_route_only_when_set() {
        let report = TelemetryWindowReport {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            kind: TELEMETRY_KIND_PERIODIC_WINDOW.to_string(),
            window_start_ms: 0,
            window_end_ms: 1,
            app_version: "0.0.73".to_string(),
            os_version: "Windows 11".to_string(),
            os_arch: "x86_64".to_string(),
            ui_state: "connected".to_string(),
            account_state: "ready".to_string(),
            selected_server: None,
            catalog_revision: None,
            kill_switch_mode: None,
            kill_switch_wanted: None,
            kill_switch_live: None,
            dns_enabled: None,
            exit_delay_ms: None,
            exit_delay_at_ms: None,
            tcp_delay_ms: None,
            tcp_delay_at_ms: None,
            platform: Some("windows".to_string()),
            bytes_by_route: Some(BytesByRoute {
                cloud: 1,
                residential: 2,
                direct: 3,
            }),
            route_bytes_interval: Some(RouteBytesInterval { start_ms: 0, end_ms: 1 }),
            event_count: 0,
            events_dropped: 0,
            events: Vec::new(),
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["routeBytesInterval"], serde_json::json!({ "startMs": 0, "endMs": 1 }));
        let object = value["bytesByRoute"].as_object().expect("bytesByRoute object");
        let accepted = ["cloud", "residential", "direct"];
        assert_eq!(object.len(), 3);
        for key in object.keys() {
            assert!(accepted.contains(&key.as_str()), "unexpected key {key}");
        }
        assert_eq!(object["cloud"], 1);
        assert_eq!(object["residential"], 2);
        assert_eq!(object["direct"], 3);
        let unnamed = TelemetryWindowReport {
            bytes_by_route: None,
            route_bytes_interval: None,
            ..report
        };
        assert!(
            serde_json::to_value(&unnamed)
                .unwrap()
                .get("bytesByRoute")
                .is_none()
        );
    }

    #[test]
    fn a_saved_telemetry_body_must_be_nonempty_utf8() {
        assert_eq!(saved_telemetry_body_present(b"{}"), Ok(()));
        assert_eq!(saved_telemetry_body_present(b"  {\"ok\":true}\n"), Ok(()));
        assert_eq!(saved_telemetry_body_present(b""), Err(ApiError::InvalidResponse));
        assert_eq!(saved_telemetry_body_present(b" \n\t"), Err(ApiError::InvalidResponse));
        assert_eq!(
            saved_telemetry_body_present(&[0xFF, 0xFE]),
            Err(ApiError::InvalidResponse)
        );
    }
}

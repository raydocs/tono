import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'

/**
 * Tono product IPC seam.
 *
 * The backend commands are implemented in Rust (`tono_*`); this module is the only place the
 * frontend spells those command/event names, and the only place the payload shapes are declared.
 */

export type TonoAccountState =
  | 'restoring'
  | 'signedOut'
  | 'authenticating'
  | 'ready'
  | 'suspended'
  | 'error'

export type TonoUiState =
  | 'notConnected'
  | 'connecting'
  | 'connected'
  | 'protectedOffline'
  | 'disconnecting'

/** Idle disconnected: picking a city (including hy2) is Connect, not a silent selection. Protected Offline reconnects inside `tonoSelectServer`. */
export const idleSelectShouldConnect = (uiState: TonoUiState | undefined) =>
  uiState === 'notConnected'

export interface TonoSignInChallenge {
  challengeId: string
  expiresIn: number
  message: string
  /** The 202's global mail state after this request; absent from an older server. */
  signupMode?: TonoSignupMode
  deliveryDegraded?: boolean
}

export interface TonoAccount {
  email: string
  suspended: boolean
  deviceLimit: number
  plan?: string | null
  quotaBytes?: number | null
  usageBytes?: number | null
  /** Epoch seconds. */
  expiresAt?: number | null
}

export interface TonoDevice {
  id: string
  name: string
  createdAt: number | null
  current: boolean
}

export interface TonoServer {
  name: string
  server: string
  port: number
  selected: boolean
  /** False when the exit is known blocked (e.g. GFW); still listed for status. */
  available: boolean
}

export interface TonoCatalogStatus {
  revision: number | null
  nodeCount: number
  lastSyncedAtMs: number | null
  error: string | null
  staleSystemProxy?: string | null
  probeResults?: TonoServerTestResult[]
  probeAtMs?: number | null
}

export interface TonoServerTestResult {
  name: string
  latencyMs: number | null
  error: string | null
}

export interface TonoKillSwitchEndpoint {
  ip: string
  port: number
  /** "tcp" | "udp" on the wire (snake_case `ProxyProtocol`). */
  protocol: string
}

export interface TonoKillSwitch {
  wanted: boolean
  live: boolean
  mode: string
  endpoints: TonoKillSwitchEndpoint[]
  // Nested DTO, not covered by the outer `rename_all = "camelCase"`:
  // `KillSwitchStatus` in the service crate carries no serde rename, so this
  // one field stays snake_case on the wire.
  last_error: string | null
  /** Same snake_case wire name: the last render included the tunnel permit. */
  tunnel_permit_rendered?: boolean
}

export interface TonoStatus {
  accountState: TonoAccountState
  uiState: TonoUiState
  stage: string | null
  stageLabel: string | null
  selectedServer: string | null
  protectionBlocked: boolean
  killSwitch: TonoKillSwitch | null
  /** Existing Service DNS advisory; never changes connection/protection state. */
  resolverPolicyWarning?: string | null
  catalogRevision: number | null
  catalogRequiresChoice: boolean
  /** Opaque, process-local account scope for preferences; never an account ID. */
  routePreferenceScope?: string | null
  /** Monotonic owner token for the current managed controller endpoint. */
  controllerGeneration: number
  exitIp?: string | null
  exitOrg?: string | null
  exitLocation?: string | null
  /** `off` | `on` | `skipped` — optional WeChat/web DIRECT overlay. */
  directOverlay?: string
  /** HTTP generate_204 through the selected exit. Not TCP to the node. */
  exitDelayMs?: number | null
  exitDelayAtMs?: number | null
  /** TCP connect to the selected node's :443. */
  tcpDelayMs?: number | null
  tcpDelayAtMs?: number | null
  claudeHomeActive?: boolean | null
  claudeHomeHost?: string | null
  /** Failed update journal still on disk. Disconnect, then reinstall. */
  updateIncomplete?: boolean
  /** The selected route dropped repeatedly while connected; set until this time. */
  routeUnstableUntilMs?: number | null
  /** Decision 093: the current sign-in request's outcome; absent with none or after success. */
  signInRecovery?: TonoSignInRecovery
  /** While suspended: the server's refusal code, when this process heard it. */
  sessionRefusal?: string
  /** Whether TCP batch probing of all catalog servers is safe without widening WFP. */
  canTestAllServers?: boolean
  /** Active/armed session routing mode (`ai-home` | `stable` | `three-tier`). */
  sessionRoutingMode?: 'ai-home' | 'stable' | 'three-tier' | string | null
}

/**
 * Decision 093. `automatic`: the request is in flight and Tono may still retry it on its own.
 * `userAction`: it ended in `cause` and nothing of it is scheduled; only the user can act
 * (retry, another network, support). Not a promise about later network changes. Protection
 * is a separate state and is never released by this.
 */
export interface TonoSignInRecovery {
  /** Process-local request count; a newer request, a dismissal or a success replaces it. */
  operation: number
  step: 'sendCode' | 'verifyCode'
  phase: 'automatic' | 'userAction'
  cause?:
    | 'relaysUnreachable'
    | 'network'
    | 'clock'
    | 'interception'
    | 'captive'
    | 'localConflict'
    | 'service'
    | 'localStore'
}

export const TONO_STATUS_EVENT = 'tono://status'

const toError = (error: unknown): Error => {
  if (error instanceof Error) return error
  if (typeof error === 'string') return new Error(error)
  try {
    return new Error(JSON.stringify(error))
  } catch {
    return new Error(String(error))
  }
}

/** Stable Rust prefixes → i18n keys for Connect/Disconnect action errors. */
const STABLE_ERROR_KEYS: Array<{ prefix: string; key: string }> = [
  // #588: a certificate the PC's clock cannot date. First, so it wins wherever the
  // transport marked it inside another surface's error (sign-in, diagnostics, catalog).
  { prefix: 'TONO_CLOCK_SKEW', key: 'tono.login.errors.clockSkew' },
  // H21-O-F8: the OS reports a captive portal, or the trust store refused the control
  // plane's certificate for its issuer, signature or name. Ahead of the surface's own
  // prefix for the same reason as the clock.
  { prefix: 'TONO_CAPTIVE_PORTAL', key: 'tono.login.errors.captivePortal' },
  { prefix: 'TONO_TLS_INTERCEPTED', key: 'tono.login.errors.tlsIntercepted' },
  // Sign-in could not reach the control plane. Both transport paths carry the same
  // hostname and TLS SNI, so when both fail the failure is about reaching the server at
  // all — not the account, the code, or the app. Without this entry the raw Rust error
  // chain reached the login screen verbatim.
  { prefix: 'TONO_AUTH_DNS', key: 'tono.login.errors.unreachable' },
  { prefix: 'TONO_AUTH_TCP', key: 'tono.login.errors.unreachable' },
  { prefix: 'TONO_AUTH_TLS', key: 'tono.login.errors.unreachable' },
  { prefix: 'TONO_AUTH_QUIC', key: 'tono.login.errors.unreachable' },
  { prefix: 'TONO_AUTH_TIMEOUT', key: 'tono.login.errors.unreachable' },
  { prefix: 'TONO_AUTH_CAPTIVE', key: 'tono.login.errors.captivePortal' },
  { prefix: 'TONO_AUTH_LOCAL_CONFLICT', key: 'tono.login.errors.unreachable' },
  { prefix: 'TONO_AUTH_API', key: 'tono.login.errors.serverError' },
  { prefix: 'TONO_AUTH_FORBIDDEN', key: 'tono.login.errors.serverError' },
  { prefix: 'TONO_AUTH_STORE', key: 'tono.login.errors.signInNotSaved' },
  { prefix: 'TONO_CONNECT_DNS', key: 'tono.dashboard.errors.nodeUnreachable' },
  { prefix: 'TONO_CONNECT_TCP', key: 'tono.dashboard.errors.nodeUnreachable' },
  { prefix: 'TONO_CONNECT_TLS', key: 'tono.dashboard.errors.protectedHttpsFailed' },
  { prefix: 'TONO_CONNECT_QUIC', key: 'tono.dashboard.errors.nodeUnreachable' },
  { prefix: 'TONO_CONNECT_TIMEOUT', key: 'tono.dashboard.errors.nodeUnreachable' },
  { prefix: 'TONO_CONNECT_TUN', key: 'tono.dashboard.errors.tunDataPlaneBroken' },
  { prefix: 'TONO_CONNECT_CAPTIVE', key: 'tono.login.errors.captivePortal' },
  { prefix: 'TONO_CONNECT_LOCAL_CONFLICT', key: 'tono.dashboard.errors.tunIngressBroken' },
  { prefix: 'TONO_AUTH_UNREACHABLE', key: 'tono.login.errors.unreachable' },
  { prefix: 'TONO_AUTH_RATE_LIMITED', key: 'tono.login.errors.rateLimited' },
  { prefix: 'TONO_AUTH_DEVICE_LIMIT', key: 'tono.login.errors.deviceLimit' },
  { prefix: 'TONO_AUTH_UNAUTHORIZED', key: 'tono.login.errors.sessionExpired' },
  // The Worker's 401 INVALID_OR_EXPIRED_CODE on verify: a wrong or stale code,
  // not a session (#595).
  { prefix: 'TONO_AUTH_INVALID_CODE', key: 'tono.login.errors.codeRejected' },
  // The code was accepted but this PC could not record the session, so the sign-in
  // was refused; the code is used up.
  { prefix: 'TONO_SIGN_IN_NOT_SAVED', key: 'tono.login.errors.signInNotSaved' },
  { prefix: 'TONO_SERVICE_BUSY', key: 'tono.dashboard.errors.serviceBusy' },
  // TonoService itself is down. It is AutoStart and depends on BFE, so this is almost
  // always BFE having been switched off by a third-party "network optimiser".
  {
    prefix: 'TONO_SERVICE_NOT_RUNNING',
    key: 'tono.dashboard.errors.serviceNotRunning',
  },
  // Restore internet could not get a ready Service (an older start helper, a
  // declined prompt, a failed start), so no release ran and nothing about
  // protection was read: unconfirmed, never "still on".
  {
    prefix: 'TONO_PROTECTION_UNCONFIRMED',
    key: 'tono.progress.protectionUnknownBody',
  },
  // Without these two the Rust side's own Chinese sentence reached the UI
  // verbatim, prefix and all, whatever locale the user had chosen.
  {
    prefix: 'TONO_BFE_NOT_RUNNING',
    key: 'tono.dashboard.errors.bfeNotRunning',
  },
  {
    prefix: 'TONO_WFP_ENGINE_WEDGED',
    key: 'tono.dashboard.errors.wfpEngineWedged',
  },
  // Post-lock verification could not confirm the WFP lock, so no TUN probe ran.
  // Listed after the two engine markers: a nested BFE/wedged cause wins.
  {
    prefix: 'TONO_WFP_LOCK_UNVERIFIED',
    key: 'tono.dashboard.errors.wfpLockUnverified',
  },
  {
    prefix: 'TONO_RELEASE_RECONCILING',
    key: 'tono.dashboard.errors.releaseReconciling',
  },
  // Restore internet through the release service: anything but a clean, settled read-back
  // keeps the blocked state and says so (PROPOSAL §10 v5).
  { prefix: 'TONO_RESTORE_PARTIAL', key: 'tono.progress.restorePartial' },
  { prefix: 'TONO_RESTORE_UNKNOWN', key: 'tono.progress.restoreUnknown' },
  { prefix: 'TONO_RESTORE_BUSY', key: 'tono.progress.restoreBusy' },
  // A Connect the release authority did not admit says why.
  {
    prefix: 'TONO_RELEASE_IN_PROGRESS',
    key: 'tono.dashboard.errors.releaseInProgress',
  },
  {
    prefix: 'TONO_RELEASE_UNFINISHED',
    key: 'tono.dashboard.errors.releaseUnfinished',
  },
  {
    prefix: 'TONO_RELEASE_RECORD_CORRUPT',
    key: 'tono.dashboard.errors.releaseRecordCorrupt',
  },
  {
    prefix: 'TONO_STALE_GENERATION',
    key: 'tono.dashboard.errors.staleGeneration',
  },
  {
    prefix: 'TONO_SERVICE_TOO_OLD',
    key: 'tono.dashboard.errors.serviceTooOld',
  },
  // Service code 1014: another signed-in Windows user holds the armed protection.
  // Retrying cannot help, so it must not read as an ordinary failed connect.
  {
    prefix: 'TONO_PROTECTION_HELD_BY_ANOTHER_USER',
    key: 'tono.dashboard.errors.protectionHeldByAnotherUser',
  },
  // Service code 1015: Connect from a Remote Desktop session. Protection would cut
  // that session, so the user must connect at the PC's own console instead.
  {
    prefix: 'TONO_REMOTE_SESSION_CONNECT_REFUSED',
    key: 'tono.dashboard.errors.remoteSessionConnectRefused',
  },
  {
    prefix: 'TONO_BROWSER_DNS_PREFLIGHT',
    key: 'tono.dashboard.errors.browserDnsPreflight',
  },
  {
    prefix: 'TONO_STRICT_ROUTING_CHANGED',
    key: 'tono.dashboard.errors.strictRoutingChanged',
  },
  {
    prefix: 'TONO_CONNECT_HY2_IDLE',
    key: 'tono.dashboard.errors.hy2Idle',
  },
  {
    prefix: 'TONO_NODE_OR_CORE_UNREACHABLE',
    key: 'tono.dashboard.errors.nodeUnreachable',
  },
  // The selected exit itself did not answer the pre-tunnel dial: pick another server.
  {
    prefix: 'TONO_EXIT_UNREACHABLE',
    key: 'tono.dashboard.errors.exitUnreachable',
  },
  // The backend saw a failure it has no rule for. A stable sentence with the support
  // code beats "something went wrong" with the raw probe text.
  {
    prefix: 'UNKNOWN_CLASSIFIED_FAILURE',
    key: 'tono.dashboard.errors.unclassified',
  },
  // The other two post-lock classifications. The backend composes them into
  // English sentences carrying raw probe detail, and the failure they describe
  // takes the full-release path, so without these the marker and its detail
  // reached the dashboard's main error box verbatim. The untranslated string
  // still reaches Copy details and the diagnostics upload, which is where that
  // probe detail belongs.
  {
    prefix: 'TONO_TUN_DATA_PLANE_BROKEN',
    key: 'tono.dashboard.errors.tunDataPlaneBroken',
  },
  {
    prefix: 'TONO_TUN_INGRESS_BROKEN',
    key: 'tono.dashboard.errors.tunIngressBroken',
  },
  // Diagnostics upload (`diagnostics_upload_error` in tono/commands.rs).
  {
    prefix: 'TONO_DIAG_SIGNED_OUT',
    key: 'tono.progress.upload.errors.signedOut',
  },
  {
    prefix: 'TONO_DIAG_RATE_LIMITED',
    key: 'tono.progress.upload.errors.rateLimited',
  },
  {
    prefix: 'TONO_DIAG_UNREACHABLE',
    key: 'tono.progress.upload.errors.unreachable',
  },
  {
    prefix: 'TONO_DIAG_UNAVAILABLE',
    key: 'tono.progress.upload.errors.unavailable',
  },
  { prefix: 'TONO_DIAG_PREVIEW_EXPIRED', key: 'tono.experience.prepareFailed' },
  { prefix: 'TONO_DIAG_FAILED', key: 'tono.progress.upload.errors.failed' },
  // Ahead of the English propagating sentence: the stuck prefix contains that
  // sentence, and the short-retry copy must not win.
  { prefix: 'TONO_EXIT_IDENTITY_STUCK', key: 'tono.nodes.identityStuck' },
  { prefix: 'TONO_STALE_SYSTEM_PROXY', key: 'tono.nodes.staleSystemProxyNotice' },
]

const MESSAGE_ERROR_KEYS: Array<{ match: RegExp; key: string }> = [
  {
    match: /no SHA-256 digest is pinned|cannot be verified \(measured/i,
    key: 'tono.dashboard.errors.coreUnpinned',
  },
  {
    match: /does not match the SHA-256 digest|pinned core digest is not/i,
    key: 'tono.dashboard.errors.coreMismatch',
  },
  {
    match:
      /DNS port 127\.0\.0\.1:53 is unavailable|Another DNS or proxy process/i,
    key: 'tono.dashboard.errors.dnsPortBusy',
  },
  {
    match: /kill switch release failed|protection stays on/i,
    key: 'tono.dashboard.errors.protectionReleaseFailed',
  },
  {
    match: /Claude (?:IPv6 )?anti-leak check failed/i,
    key: 'tono.dashboard.errors.claudeDnsLeak',
  },
  {
    match: /Encrypted DNS|EnableAutoDoh/i,
    key: 'tono.dashboard.errors.encryptedDns',
  },
  {
    match: /device allowance|DEVICE_LIMIT|device limit/i,
    key: 'tono.login.errors.deviceLimit',
  },
  {
    match: /reinstall Tono|install the latest Tono/i,
    key: 'tono.dashboard.errors.coreUnpinned',
  },
  {
    match: /server error 5\d\d|INTERNAL_ERROR|internal server error/i,
    key: 'tono.login.errors.serverError',
  },
  {
    match: /secure exit identity is still being prepared/i,
    key: 'tono.nodes.identityPropagating',
  },
  {
    match: /proxy.*127\.0\.0\.1|127\.0\.0\.1:\d+.*proxy|Failed to connect to proxy/i,
    key: 'tono.nodes.staleSystemProxyNotice',
  },
]

export const isEncryptedDnsFailure = (error: unknown): boolean => {
  const raw =
    error instanceof Error
      ? error.message
      : typeof error === 'string'
        ? error
        : String(error ?? '')
  return /Encrypted DNS|EnableAutoDoh/i.test(raw)
}

const actionErrorRaw = (error: unknown): string =>
  error instanceof Error
    ? error.message
    : typeof error === 'string'
      ? error
      : String(error)

const mappedTonoActionErrorKey = (raw: string): string | null => {
  // H21-O-F7: the backend appends this only to a network/TUN-class connect
  // failure while another VPN adapter is up, so it is the likelier cause.
  if (raw.includes('TONO_OTHER_VPN_PRESENT:')) {
    return 'tono.dashboard.errors.otherVpnPresent'
  }
  if (
    (raw.includes('TONO_NODE_OR_CORE_UNREACHABLE') ||
      raw.includes('CORE_EXIT_UNREACHABLE')) &&
    /tls handshake eof/i.test(raw)
  ) {
    return 'tono.dashboard.errors.protectedHttpsFailed'
  }
  if (raw.includes('CORE_EXIT_UNREACHABLE')) {
    return 'tono.dashboard.errors.nodeUnreachable'
  }
  // The one unfinished-release refusal no Restore internet can clear; Connect already ran
  // Restore internet itself for the others.
  if (raw.includes('TONO_RELEASE_UNFINISHED:') && raw.includes('restart Windows')) {
    return 'tono.dashboard.errors.releaseNeedsRestart'
  }
  for (const { prefix, key } of STABLE_ERROR_KEYS) {
    if (raw.startsWith(prefix) || raw.includes(`${prefix}:`)) {
      return key
    }
  }
  for (const { match, key } of MESSAGE_ERROR_KEYS) {
    if (match.test(raw)) {
      return key
    }
  }
  return null
}

/**
 * Map backend error strings (including stable `TONO_*` prefixes) to a UI message.
 * Pass `t` from `useTranslation` when available. Unmapped errors use
 * `tono.errors.unknownAction`, with the raw text on `detail` for diagnostics.
 */
export type TonoActionErrorDescription = {
  message: string
  detail?: string
}

export const describeTonoActionError = (
  error: unknown,
  t?: (key: string) => string,
): TonoActionErrorDescription => {
  const raw = actionErrorRaw(error)
  const key = mappedTonoActionErrorKey(raw)
  if (key) {
    const message = t ? t(key) : raw
    const code = stableTonoErrorCode(raw)
    if (code && showsSupportCode(code) && !message.includes(code)) {
      return { message: `${message} (${code})` }
    }
    return { message }
  }
  if (t) {
    return {
      message: t('tono.errors.unknownAction'),
      ...(raw ? { detail: raw } : {}),
    }
  }
  return { message: raw }
}

export const formatTonoActionError = (
  error: unknown,
  t?: (key: string) => string,
): string => describeTonoActionError(error, t).message

/** Login, verification, and connect codes belong on the short sentence. */
const showsSupportCode = (code: string): boolean =>
  code.startsWith('TONO_AUTH_') ||
  code.startsWith('TONO_CONNECT_') ||
  code === 'TONO_CLOCK_SKEW' ||
  code === 'TONO_TLS_INTERCEPTED' ||
  code === 'TONO_SIGN_IN_NOT_SAVED' ||
  code === 'TONO_NODE_OR_CORE_UNREACHABLE' ||
  code === 'TONO_EXIT_UNREACHABLE' ||
  code === 'UNKNOWN_CLASSIFIED_FAILURE' ||
  code.startsWith('CORE_')

/** First stable `TONO_*` / `CORE_*` token in a diagnostic string, for Copy details. */
export const stableTonoErrorCode = (
  raw: string | null | undefined,
): string | null => {
  if (!raw) return null
  return (
    raw.match(/\b((?:TONO|CORE)_[A-Z0-9_]+|UNKNOWN_CLASSIFIED_FAILURE)\b/)?.[1] ??
    null
  )
}

/**
 * Connect IPC rejections that are not a failed attempt: a newer click won,
 * or this call overlapped an attempt that is still running. The dashboard
 * must stay on the live connecting state — not flash "something went wrong".
 */
export const isSupersededConnectRejection = (error: unknown): boolean => {
  const raw = (
    error instanceof Error ? error.message : String(error ?? '')
  ).toLowerCase()
  return (
    raw.includes('connection superseded by a newer transition') ||
    raw === 'already connecting' ||
    raw.includes('a connection transition is already in flight')
  )
}

/**
 * Whether a connect rejection means "no usable server is selected" — the
 * guard strings from the backend's `guard_snapshot` (no selection, selection
 * gone from the catalog, catalog not yet available). The dashboard answers
 * these by opening the server picker instead of printing an error the user
 * cannot act on from where they are.
 */
export const connectRejectionNeedsServerChoice = (error: unknown): boolean => {
  const raw = (
    error instanceof Error ? error.message : String(error ?? '')
  ).toLowerCase()
  return (
    raw.includes('select a server') ||
    raw.includes('pick a server') ||
    raw.includes('not in the catalog') ||
    raw.includes('catalog is not available')
  )
}

/** True when the failure is likely a blocked/dead exit the user should switch. */
export const connectErrorSuggestsServerSwitch = (error: unknown): boolean => {
  const raw = error instanceof Error ? error.message : String(error ?? '')
  // A quiet UDP mapping is this same route. Another city will not refill it.
  if (raw.includes('TONO_CONNECT_HY2_IDLE')) return false
  // Same TLS close on every city is not a "pick another server" problem.
  if (/tls handshake eof/i.test(raw)) {
    return false
  }
  return (
    raw.includes('TONO_NODE_OR_CORE_UNREACHABLE') ||
    raw.includes('TONO_EXIT_UNREACHABLE') ||
    // A plain network-class failure on the way to the exit: another server is the
    // next thing to try once a retry has failed.
    /\bTONO_CONNECT_(?:DNS|TCP|QUIC|TIMEOUT)\b/.test(raw) ||
    raw.toLowerCase().includes('node or core unreachable') ||
    raw.toLowerCase().includes('network blocked')
  )
}

/**
 * True when the same TLS/exit failure is worth trying the city's hy2 sibling.
 * Handshake eof is the mobile-DPI case: another TCP city will not help, the
 * backup channel might. Does not turn auto-switch on (G2.8 stays off).
 */
export const connectErrorSuggestsBackupChannel = (error: unknown): boolean => {
  const raw = error instanceof Error ? error.message : String(error ?? '')
  if (!raw) return false
  // Already on the UDP hop. Offering it again is not a different route.
  if (raw.includes('TONO_CONNECT_HY2_IDLE')) return false
  if (/tls handshake eof/i.test(raw)) return true
  if (raw.includes('CORE_EXIT_UNREACHABLE')) return true
  if (raw.includes('TONO_NODE_OR_CORE_UNREACHABLE')) return true
  const lower = raw.toLowerCase()
  return (
    lower.includes('node or core unreachable') ||
    lower.includes('network blocked')
  )
}

const call = <T>(command: string, args?: Record<string, unknown>): Promise<T> =>
  invoke<T>(command, args).catch((error: unknown) => {
    throw toError(error)
  })

export const tonoSignInStart = (email: string) =>
  call<TonoSignInChallenge>('tono_sign_in_start', { email })

/** `auth/methods` email state; global, never about one address. Failure reads `closed`, not degraded. */
export type TonoSignupMode = 'open' | 'paused' | 'closed'
export interface TonoSignupStatus {
  mode: TonoSignupMode
  deliveryDegraded: boolean
}
export const tonoSignupStatus = () =>
  call<TonoSignupStatus>('tono_signup_mode')

export const tonoSignInVerify = (email: string, code: string) =>
  call<TonoAccount>('tono_sign_in_verify', { email, code })

export const tonoSignOut = () => call<void>('tono_sign_out')

/** Decision 093: leave this sign-in (another email); clears its recovery outcome. */
export const tonoSignInDismiss = () => call<void>('tono_sign_in_dismiss')

export const tonoAccount = () => call<TonoAccount | null>('tono_account')

export const tonoDevices = () => call<TonoDevice[]>('tono_devices')

export const tonoRevokeDevice = (id: string) =>
  call<void>('tono_revoke_device', { id })

export const tonoServers = () => call<TonoServer[]>('tono_servers')

export const tonoCatalogStatus = () =>
  call<TonoCatalogStatus>('tono_catalog_status')

export const tonoRefreshCatalog = () =>
  call<TonoCatalogStatus>('tono_refresh_catalog')

export const tonoDisableStaleSystemProxy = () =>
  call<void>('tono_disable_stale_system_proxy')

export const tonoSelectServer = (
  name: string,
  expectation?: { scope: string; catalogRevision: number },
) =>
  call<void>('tono_select_server', {
    name,
    ...(expectation
      ? {
          expectedScope: expectation.scope,
          expectedCatalogRevision: expectation.catalogRevision,
        }
      : {}),
  })

export interface TonoRoutePreferences {
  scope: string
  catalogRevision: number
  favorites: string[]
  recent: { name: string; revision: number; verifiedAtMs: number }[]
  fixedRegion: string | null
}

export const tonoRoutePreferences = () =>
  call<TonoRoutePreferences>('tono_route_preferences')

export const tonoUpdateRoutePreferences = (
  scope: string,
  catalogRevision: number,
  favorites: string[],
  fixedRegion: string | null,
) =>
  call<TonoRoutePreferences>('tono_update_route_preferences', {
    scope,
    catalogRevision,
    favorites,
    fixedRegion,
  })

export const tonoTestCurrentServer = () =>
  call<number>('tono_test_current_server')

export const tonoTestAvailableServers = () =>
  call<TonoServerTestResult[]>('tono_test_available_servers')

export const tonoCancelServerTests = () =>
  call<void>('tono_cancel_server_tests')

export interface TonoServicePrerequisites {
  serviceRunning: boolean
  serviceRegistered: boolean
  bfeRunning: boolean
}

/// Read-only and unelevated, so the shell can call it before the user does anything.
export const tonoServicePrerequisites = () =>
  call<TonoServicePrerequisites>('tono_service_prerequisites')

/// Runs the elevated install/repair path, which also restores BFE.
export const tonoRepairService = () => call<void>('tono_repair_service')

export const tonoConnect = () => call<void>('tono_connect')

export const tonoDisconnect = () => call<void>('tono_disconnect')

/** Restore Normal Internet: resolves only when the read-back proved it restored. */
export const tonoRestoreInternet = () => call<void>('tono_restore_internet')

export const tonoStatus = () => call<TonoStatus>('tono_status')

export const tonoCloseConnection = (id: string, controllerGeneration: number) =>
  call<void>('tono_close_connection', { id, controllerGeneration })

export const tonoCloseAllConnections = (controllerGeneration: number) =>
  call<void>('tono_close_all_connections', { controllerGeneration })

export const tonoRetryRestore = () => call<void>('tono_retry_restore')

export const tonoAuditEnabled = () => call<boolean>('tono_audit_enabled')

export const tonoSetAuditEnabled = (enabled: boolean) =>
  call<void>('tono_set_audit_enabled', { enabled })

export const tonoPeriodicTelemetryEnabled = () =>
  call<boolean>('tono_periodic_telemetry_enabled')

export const tonoSetPeriodicTelemetryEnabled = (enabled: boolean) =>
  call<void>('tono_set_periodic_telemetry_enabled', { enabled })

export const tonoInternalBuild = () => call<boolean>('tono_internal_build')

export const tonoNetworkLogUploadEnabled = () =>
  call<boolean>('tono_network_log_upload_enabled')

export const tonoSetNetworkLogUploadEnabled = (enabled: boolean) =>
  call<void>('tono_set_network_log_upload_enabled', { enabled })

export interface TonoAuditLogInfo {
  path: string
  droppedCount: number
}

export const tonoAuditLogPath = () =>
  call<TonoAuditLogInfo>('tono_audit_log_path')

export type TonoConnectStepState =
  | 'pending'
  | 'current'
  | 'completed'
  | 'failed'

export interface TonoConnectStep {
  key: string
  label: string
  state: TonoConnectStepState
  elapsedMs: number | null
}

export interface TonoConnectProgress {
  steps: TonoConnectStep[]
  totalElapsedMs: number | null
  failedStage: string | null
  error: string | null
  retryAttempt: number
  nextRetryAtMs: number | null
}

export const tonoConnectProgress = () =>
  call<TonoConnectProgress>('tono_connect_progress')

export const tonoRetryNow = () => call<void>('tono_retry_now')

/** "Xs" or "X.Xs", the Mac diagnostics format. */
export const formatTonoElapsed = (ms: number) =>
  ms >= 10000 ? `${Math.round(ms / 1000)}s` : `${(ms / 1000).toFixed(1)}s`

// ---- Diagnostics (manual resend; connect failures also upload automatically) ----
//
// `TonoDiagnosticsReport` mirrors `tono_core::auth::DiagnosticsReport`, which
// is the single definition of the upload payload — see the wire-shape comment
// above it. The whole struct is a hand-written whitelist assembled in Rust;
// the WebView never contributes a field, and it never posts the report itself
// (`tono_prepare_support_report` freezes it backend-side before confirmation).

export interface TonoDiagnosticsStep {
  key: string
  /** "pending" | "current" | "completed" | "failed" */
  state: string
  elapsedMs: number | null
}

export interface TonoDiagnosticsReport {
  schemaVersion: number
  reportedAtMs: number
  appVersion: string
  osVersion: string
  osArch: string
  serviceProtocol: string | null
  serviceBuild: string | null
  uiState: string
  accountState: string
  selectedServer: string | null
  catalogRevision: number | null
  killSwitchMode: string | null
  killSwitchWanted: boolean | null
  killSwitchLive: boolean | null
  killSwitchLastError: string | null
  dnsEnabled: boolean | null
  dnsLastError: string | null
  failedStage: string | null
  error: string | null
  retryAttempt: number
  totalElapsedMs: number | null
  steps: TonoDiagnosticsStep[]
  /** Fixed class tokens ("hyperV", "wsl", …), never adapter names. */
  virtualAdapters: string[]
  auditLogPath: string
  /** SYSTEM/Admins-only; the app cannot read it, only name it. */
  serviceLogPath: string
}

export interface TonoDiagnosticsReceipt {
  referenceCode: string
  receivedAt: number | null
}

/** Local health check / Copy details only. Not part of the cloud diagnostics contract. */
export interface TonoLocalDiagnosticsReport extends TonoDiagnosticsReport {
  localEvidence?: {
    status: 'collected'
    appBuild?: string | null
    buildProvenance?:
      | 'candidate'
      | 'release-workflow'
      | 'development'
      | 'unknown'
    accountScope?: string | null
    protectionLive?: boolean | null
    protectionWanted?: boolean | null
    expectedCoreVersion?: string | null
    reportedCoreVersion?: string | null
    reportedExitProtocol?: string | null
    selectedProtocol?: string | null
    connectionGeneration: number
    controllerGeneration: number
    failureAtMs: number | null
    currentAttemptId?: string | null
    lastFailedAttempt?: {
      id: string
      startedAtMs: number
      failedAtMs: number
      selectedServer: string
      transport: string
      catalogRevision: number | null
      failedStage: string | null
      errorCode: string | null
      connectionGeneration?: number
      errorDetail?: string
      steps: TonoDiagnosticsStep[]
      probeOutcomes?: {
        round: number
        path: string
        origin: string
        passed: boolean
        category: string
        actualStatus: number | null
        elapsedMs: number
      }[]
    } | null
    coreLog: {
      status: string
      inspectedLines: number
      truncated: boolean
      observations: { code: string; count: number }[]
    }
  }
}

export const tonoLocalDiagnosticsReport = () =>
  call<TonoLocalDiagnosticsReport>('tono_local_diagnostics_report')

/** The exact payload an upload would send. Local only — nothing is sent. */
export const tonoDiagnosticsReport = () =>
  call<TonoDiagnosticsReport>('tono_diagnostics_report')

export interface TonoPreparedSupportReport {
  previewId: string
  report: TonoDiagnosticsReport
}

/** Freeze one account-owned schema-v1 body for local review; no upload. */
export const tonoPrepareSupportReport = () =>
  call<TonoPreparedSupportReport>('tono_prepare_support_report')

/**
 * Upload one report and return its support reference code.
 *
 * Only ever called from an explicit user confirmation. There is no automatic,
 * silent, or on-crash caller, by design — this is a VPN.
 */
export const tonoUploadDiagnostics = (previewId: string) =>
  call<TonoDiagnosticsReceipt>('tono_upload_diagnostics', { previewId })

/**
 * Render a report as the plain text "Copy details" puts on the clipboard.
 *
 * The base report matches the upload. Explicit local collection may append
 * whitelisted Core observations; those are not sent by the upload command.
 */
export const formatTonoDiagnostics = (
  report: TonoLocalDiagnosticsReport,
): string => {
  const local = report.localEvidence
  const killSwitch =
    report.killSwitchMode == null
      ? '(unknown)'
      : report.killSwitchWanted === false && report.killSwitchLive === false
        ? `inactive (reported mode=${report.killSwitchMode}, wanted=false, live=false)`
        : `${report.killSwitchMode} (wanted=${report.killSwitchWanted}, live=${report.killSwitchLive})`
  return [
    `Tono v${report.appVersion} diagnostics`,
    `Reported at (UTC): ${new Date(report.reportedAtMs).toISOString()}`,
    `OS: ${report.osVersion} (${report.osArch})`,
    `Service protocol: ${report.serviceProtocol ?? '(unknown)'}${
      report.serviceBuild ? ` (build ${report.serviceBuild})` : ''
    }`,
    `Server: ${report.selectedServer ?? '(none)'}`,
    `Catalog revision: ${report.catalogRevision ?? '(unknown)'}`,
    `UI state: ${report.uiState}`,
    `Account state: ${report.accountState}`,
    `Protection: ${killSwitch}`,
    `Protection last error: ${report.killSwitchLastError ?? '(none)'}`,
    `Protected DNS: ${
      report.dnsEnabled == null ? '(unknown)' : report.dnsEnabled
    }`,
    `DNS last error: ${report.dnsLastError ?? '(none)'}`,
    `Virtual adapters: ${
      report.virtualAdapters.length > 0
        ? report.virtualAdapters.join(', ')
        : '(none)'
    }`,
    `Failed stage: ${report.failedStage ?? '(none)'}`,
    `Error code: ${stableTonoErrorCode(report.error) ?? '(none)'}`,
    `Error: ${report.error ?? '(none)'}`,
    `Retry attempt: ${report.retryAttempt}`,
    `Total elapsed: ${
      report.totalElapsedMs != null
        ? formatTonoElapsed(report.totalElapsedMs)
        : '(n/a)'
    }`,
    'Steps:',
    ...report.steps.map(
      (step) =>
        `  - ${step.key}: ${step.state}${
          step.elapsedMs != null
            ? ` (${formatTonoElapsed(step.elapsedMs)})`
            : ''
        }`,
    ),
    `Audit log: ${report.auditLogPath}`,
    `Service log (admin only): ${report.serviceLogPath}`,
    ...(local
      ? [
          'Local evidence (Copy details only; not included in cloud upload):',
          `App build: ${local.appBuild ?? '(unknown)'}`,
          `Build provenance: ${local.buildProvenance ?? 'unknown'}; not proof of customer-channel publication`,
          `Bundled Core expectation: ${local.expectedCoreVersion ?? '(unknown)'}`,
          `Controller-reported Core version: ${local.reportedCoreVersion ?? '(unavailable; not verified)'}`,
          `Controller-selected exit protocol: ${local.reportedExitProtocol ?? '(unavailable; not verified)'}; not proof of handshake`,
          `Selected catalog protocol: ${local.selectedProtocol ?? '(unknown)'}; not proof of runtime handshake`,
          `Connection generation (process-local): ${local.connectionGeneration}`,
          `Controller generation (process-local): ${local.controllerGeneration}`,
          `Failure at (UTC): ${local.failureAtMs == null ? '(none)' : new Date(local.failureAtMs).toISOString()}`,
          `Current attempt ID: ${local.currentAttemptId ?? '(unknown)'}`,
          ...(local.lastFailedAttempt
            ? [
                `Retained failed attempt (memory only): ${local.lastFailedAttempt.id}`,
                `Attempt started (UTC): ${new Date(local.lastFailedAttempt.startedAtMs).toISOString()}`,
                `Attempt failed (UTC): ${new Date(local.lastFailedAttempt.failedAtMs).toISOString()}`,
                `Attempt server: ${local.lastFailedAttempt.selectedServer}; transport=${local.lastFailedAttempt.transport}; catalog=${local.lastFailedAttempt.catalogRevision ?? '(unknown)'}`,
                `Attempt failure: ${local.lastFailedAttempt.failedStage ?? '(unknown)'}; code=${local.lastFailedAttempt.errorCode ?? '(none)'}`,
                `Attempt generation (process-local): ${local.lastFailedAttempt.connectionGeneration ?? '(unknown)'}`,
                `Attempt cause (scrubbed): ${local.lastFailedAttempt.errorDetail ?? '(not captured)'}`,
                ...local.lastFailedAttempt.steps.map(
                  (step) =>
                    `  - ${step.key}: ${step.state}${step.elapsedMs == null ? '' : ` (${formatTonoElapsed(step.elapsedMs)})`}`,
                ),
                'Completed probes: App observations, not proof of exit transport handshake failure. Missing entries may be unstarted, cancelled or unavailable.',
                ...(local.lastFailedAttempt.probeOutcomes ?? []).map(
                  (probe) =>
                    `  - round=${probe.round} path=${probe.path} origin=${probe.origin} result=${probe.passed ? 'passed' : 'failed'} category=${probe.category} status=${probe.actualStatus ?? 'unknown'} elapsed=${probe.elapsedMs}ms`,
                ),
              ]
            : ['Retained failed attempt: (none captured)']),
          'Recent Core log: not correlated to this attempt; not a root-cause diagnosis',
          `Core log status: ${local.coreLog.status}; inspected lines=${local.coreLog.inspectedLines}; truncated=${local.coreLog.truncated}`,
          ...local.coreLog.observations.map(
            ({ code, count }) => `  - ${code}: ${count}`,
          ),
          'No matched observation does not prove a healthy Core. Raw logs, destinations and credentials are omitted.',
        ]
      : []),
  ].join('\n')
}

// One backend listener, shared by every subscriber (the layout guard plus the
// current page), reference-counted: the first subscriber registers it, the last
// teardown unlistens.
const statusHandlers = new Set<(status: TonoStatus) => void>()
const subscribedCallbacks = new Set<() => void>()
let sharedUnlisten: UnlistenFn | null = null
let sharedListenerLive = false
let sharedRegistration: Promise<void> | null = null

const ensureSharedListener = () => {
  if (sharedListenerLive || sharedRegistration) return

  sharedRegistration = listen<TonoStatus>(TONO_STATUS_EVENT, ({ payload }) => {
    statusHandlers.forEach((handler) => handler(payload))
  })
    .then((unlisten) => {
      if (statusHandlers.size === 0) {
        // Everyone left while the registration was in flight: drop the
        // listener immediately rather than leak it.
        unlisten()
        return
      }
      sharedUnlisten = unlisten
      sharedListenerLive = true
      subscribedCallbacks.forEach((callback) => callback())
      subscribedCallbacks.clear()
    })
    .catch((error) => {
      console.error(
        `[tono] failed to subscribe to ${TONO_STATUS_EVENT}:`,
        error,
      )
    })
    .finally(() => {
      sharedRegistration = null
    })
}

/**
 * Subscribe to status pushes, returning the teardown.
 *
 * Registration is asynchronous, so it can resolve after the caller has already
 * torn down; that is tracked here rather than at each call site. `onSubscribed`
 * runs once the listener is live — re-read the status there to close the gap
 * between the first read and the registration, where a transition would
 * otherwise be missed.
 */
export const subscribeTonoStatus = (
  handler: (status: TonoStatus) => void,
  onSubscribed?: () => void,
): (() => void) => {
  statusHandlers.add(handler)
  if (onSubscribed) {
    if (sharedListenerLive) {
      onSubscribed()
    } else {
      subscribedCallbacks.add(onSubscribed)
    }
  }
  ensureSharedListener()

  return () => {
    statusHandlers.delete(handler)
    if (onSubscribed) {
      subscribedCallbacks.delete(onSubscribed)
    }
    if (statusHandlers.size === 0 && sharedUnlisten) {
      try {
        sharedUnlisten()
      } catch (error) {
        console.error('[tono] status subscription teardown failed:', error)
      }
      sharedUnlisten = null
      sharedListenerLive = false
    }
  }
}

export interface ProxyEnvEntry {
  key: string
  value: string
  source: string
  guidance: string
  autoClearable: boolean
}

export interface TerminalEnvReport {
  hasConflict: boolean
  entries: ProxyEnvEntry[]
  claudeCodeReady: boolean
  canAutoClear: boolean
}

export const tonoCheckTerminalEnv = (): Promise<TerminalEnvReport> =>
  call<TerminalEnvReport>('tono_check_terminal_env')

export const tonoClearTerminalProxyEnv = (): Promise<void> =>
  call<void>('tono_clear_terminal_proxy_env')

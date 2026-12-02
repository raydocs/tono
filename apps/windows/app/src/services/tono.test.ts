import { beforeEach, describe, expect, it, vi } from 'vitest'

const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
}))

vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }))
vi.mock('@tauri-apps/api/event', () => ({ listen: listenMock }))

import {
  connectErrorSuggestsBackupChannel,
  connectErrorSuggestsServerSwitch,
  connectRejectionNeedsServerChoice,
  describeTonoActionError,
  formatTonoActionError,
  formatTonoDiagnostics,
  isEncryptedDnsFailure,
  isSupersededConnectRejection,
  stableTonoErrorCode,
  subscribeTonoStatus,
  tonoAuditEnabled,
  tonoAuditLogPath,
  tonoCancelServerTests,
  tonoCatalogStatus,
  tonoCloseAllConnections,
  tonoCloseConnection,
  tonoPrepareSupportReport,
  tonoRefreshCatalog,
  tonoRoutePreferences,
  tonoSelectServer,
  tonoSetAuditEnabled,
  tonoTestAvailableServers,
  tonoUpdateRoutePreferences,
  tonoUploadDiagnostics,
  type TonoDiagnosticsReport,
  type TonoStatus,
} from './tono'

beforeEach(() => {
  invokeMock.mockReset()
  listenMock.mockReset()
})

describe('tono audit wrappers', () => {
  it('tonoAuditEnabled calls the audit flag command with no args', async () => {
    invokeMock.mockResolvedValue(true)

    await expect(tonoAuditEnabled()).resolves.toBe(true)
    expect(invokeMock).toHaveBeenCalledWith('tono_audit_enabled', undefined)
  })

  it('tonoSetAuditEnabled passes the flag through as args', async () => {
    invokeMock.mockResolvedValue(undefined)

    await tonoSetAuditEnabled(false)
    expect(invokeMock).toHaveBeenCalledWith('tono_set_audit_enabled', {
      enabled: false,
    })
  })

  it('tonoAuditLogPath returns the log info object', async () => {
    const info = { path: '/data/traffic-audit.jsonl', droppedCount: 3 }
    invokeMock.mockResolvedValue(info)

    await expect(tonoAuditLogPath()).resolves.toEqual(info)
    expect(invokeMock).toHaveBeenCalledWith('tono_audit_log_path', undefined)
  })

  it('normalizes backend string errors into Error instances', async () => {
    invokeMock.mockRejectedValue('kill switch still armed')

    await expect(tonoSetAuditEnabled(true)).rejects.toBeInstanceOf(Error)
    await expect(tonoSetAuditEnabled(true)).rejects.toThrow(
      'kill switch still armed',
    )
  })
})

describe('tono server management wrappers', () => {
  it('uses dedicated backend commands without frontend catalog data', async () => {
    invokeMock.mockResolvedValue({ revision: 8, nodeCount: 3 })

    await tonoCatalogStatus()
    await tonoRefreshCatalog()
    await tonoTestAvailableServers()
    await tonoCancelServerTests()

    expect(invokeMock.mock.calls).toEqual([
      ['tono_catalog_status', undefined],
      ['tono_refresh_catalog', undefined],
      ['tono_test_available_servers', undefined],
      ['tono_cancel_server_tests', undefined],
    ])
  })

  it('passes recommendation ownership to atomic admission without changing manual selection', async () => {
    invokeMock.mockResolvedValue(undefined)
    await tonoSelectServer('Tokyo')
    await tonoSelectServer('Buffalo', {
      scope: 'opaque:9',
      catalogRevision: 54,
    })
    await tonoRoutePreferences()
    await tonoUpdateRoutePreferences('opaque:9', 54, ['Buffalo'], 'US')
    expect(invokeMock.mock.calls).toEqual([
      ['tono_select_server', { name: 'Tokyo' }],
      [
        'tono_select_server',
        {
          name: 'Buffalo',
          expectedScope: 'opaque:9',
          expectedCatalogRevision: 54,
        },
      ],
      ['tono_route_preferences', undefined],
      [
        'tono_update_route_preferences',
        {
          scope: 'opaque:9',
          catalogRevision: 54,
          favorites: ['Buffalo'],
          fixedRegion: 'US',
        },
      ],
    ])
  })
})

describe('manual support preview IPC', () => {
  it('requests a local preview and uploads only its identifier, never a renderer payload', async () => {
    invokeMock.mockResolvedValue({
      previewId: 'frozen-9',
      report: { schemaVersion: 1 },
    })
    const preview = await tonoPrepareSupportReport()
    expect(invokeMock.mock.calls).toEqual([
      ['tono_prepare_support_report', undefined],
    ])
    await tonoUploadDiagnostics(preview.previewId)
    expect(invokeMock).toHaveBeenLastCalledWith('tono_upload_diagnostics', {
      previewId: 'frozen-9',
    })
  })
})

describe('tono activity wrappers', () => {
  it('binds close mutations to the controller generation shown by the page', async () => {
    invokeMock.mockResolvedValue(undefined)

    await tonoCloseConnection('connection/id', 12)
    expect(invokeMock).toHaveBeenCalledWith('tono_close_connection', {
      id: 'connection/id',
      controllerGeneration: 12,
    })

    await tonoCloseAllConnections(12)
    expect(invokeMock).toHaveBeenCalledWith('tono_close_all_connections', {
      controllerGeneration: 12,
    })
  })
})

describe('subscribeTonoStatus', () => {
  const payload = { accountState: 'ready' } as TonoStatus

  it('reuses a live backend listener when a later subscriber mounts', async () => {
    const unlisten = vi.fn()
    let emit: ((event: { payload: TonoStatus }) => void) | undefined
    listenMock.mockImplementation((_name: string, callback: unknown) => {
      emit = callback as (event: { payload: TonoStatus }) => void
      return Promise.resolve(unlisten)
    })

    const first = vi.fn()
    const firstLive = vi.fn()
    const second = vi.fn()
    const secondLive = vi.fn()
    const unsubFirst = subscribeTonoStatus(first, firstLive)
    await vi.waitFor(() => expect(firstLive).toHaveBeenCalledTimes(1))
    // A page mounts after the layout's asynchronous registration has settled.
    await Promise.resolve()
    const unsubSecond = subscribeTonoStatus(second, secondLive)

    try {
      expect(listenMock).toHaveBeenCalledTimes(1)
      expect(listenMock).toHaveBeenCalledWith('tono://status', expect.anything())
      expect(secondLive).toHaveBeenCalledTimes(1)
      emit?.({ payload })
      expect(first).toHaveBeenCalledTimes(1)
      expect(second).toHaveBeenCalledTimes(1)
      expect(first).toHaveBeenCalledWith(payload)
      expect(second).toHaveBeenCalledWith(payload)

      unsubFirst()
      expect(unlisten).not.toHaveBeenCalled()
      emit?.({ payload })
      expect(first).toHaveBeenCalledTimes(1)
      expect(second).toHaveBeenCalledTimes(2)
    } finally {
      unsubFirst()
      unsubSecond()
    }
    expect(unlisten).toHaveBeenCalledTimes(1)
  })
})

describe('connectRejectionNeedsServerChoice', () => {
  it('matches every backend guard string that the server picker answers', () => {
    // Verbatim guard_snapshot rejections from app/src-tauri/src/tono/connection.rs.
    for (const message of [
      'select a server first',
      'the selected server is not in the catalog',
      'the exit catalog is not available yet',
      'the selected node left the catalog; pick a server again',
    ]) {
      expect(connectRejectionNeedsServerChoice(new Error(message))).toBe(true)
    }
  })

  it('leaves other rejections to the inline error path', () => {
    for (const message of [
      'TONO_SERVICE_BUSY: repair pending',
      'a connection transition is already in flight',
      'not signed in',
      '',
    ]) {
      expect(connectRejectionNeedsServerChoice(new Error(message))).toBe(false)
    }
    expect(connectRejectionNeedsServerChoice(undefined)).toBe(false)
  })
})

describe('isSupersededConnectRejection', () => {
  it('matches overlapping or cancelled connect IPC, not a failed attempt', () => {
    for (const message of [
      'connection superseded by a newer transition',
      'already connecting',
      'a connection transition is already in flight',
    ]) {
      expect(isSupersededConnectRejection(new Error(message))).toBe(true)
    }
  })

  it('leaves real connect failures on the error path', () => {
    expect(
      isSupersededConnectRejection(
        new Error('TONO_NODE_OR_CORE_UNREACHABLE: tls handshake eof'),
      ),
    ).toBe(false)
    expect(isSupersededConnectRejection(undefined)).toBe(false)
  })
})

describe('connectErrorSuggestsServerSwitch', () => {
  it('recognizes blocked or unreachable exit failures', () => {
    for (const error of [
      new Error('TONO_NODE_OR_CORE_UNREACHABLE: all probes failed'),
      'node or core unreachable after timeout',
      new Error('this server is currently unavailable (network blocked)'),
    ]) {
      expect(connectErrorSuggestsServerSwitch(error)).toBe(true)
    }
  })

  it('suggests switching when the selected exit itself did not answer', () => {
    expect(
      connectErrorSuggestsServerSwitch(
        new Error(
          'TONO_EXIT_UNREACHABLE: tcp connect to the selected exit did not complete before a tunnel was installed',
        ),
      ),
    ).toBe(true)
  })

  it('does not suggest switching for service or account failures', () => {
    for (const error of [
      new Error('TONO_SERVICE_BUSY: repair pending'),
      new Error('not signed in'),
      undefined,
    ]) {
      expect(connectErrorSuggestsServerSwitch(error)).toBe(false)
    }
  })

  it('maps an auth DNS failure to a short message plus its support code', () => {
    expect(
      formatTonoActionError(
        new Error('TONO_AUTH_DNS: could not reach Tono: dns: no such host'),
        (key) => `translated:${key}`,
      ),
    ).toBe('translated:tono.login.errors.unreachable (TONO_AUTH_DNS)')
  })

  it('names a captive portal or an intercepted certificate wherever the transport marked it (H21-O-F8)', () => {
    const translate = (key: string) => `translated:${key}`
    expect(
      formatTonoActionError(
        new Error(
          'TONO_TLS_INTERCEPTED: could not reach Tono: pinned[TONO_TLS_INTERCEPTED: connect: invalid peer certificate: UnknownIssuer]',
        ),
        translate,
      ),
    ).toBe('translated:tono.login.errors.tlsIntercepted (TONO_TLS_INTERCEPTED)')
    expect(
      formatTonoActionError(
        new Error(
          'TONO_AUTH_CAPTIVE: could not reach Tono: TONO_CAPTIVE_PORTAL: pinned[connect: timed out]',
        ),
        translate,
      ),
    ).toBe('translated:tono.login.errors.captivePortal (TONO_AUTH_CAPTIVE)')
  })

  it('maps the stable unreachable prefix to the actionable locale key', () => {
    expect(
      formatTonoActionError(
        new Error('TONO_NODE_OR_CORE_UNREACHABLE: all probes failed'),
        (key) => `translated:${key}`,
      ),
    ).toBe(
      'translated:tono.dashboard.errors.nodeUnreachable (TONO_NODE_OR_CORE_UNREACHABLE)',
    )
  })

  it('maps TONO_EXIT_UNREACHABLE to the pick-another-server copy with its support code', () => {
    expect(
      formatTonoActionError(
        new Error(
          'TONO_EXIT_UNREACHABLE: tcp connect to the selected exit did not complete before a tunnel was installed',
        ),
        (key) => `translated:${key}`,
      ),
    ).toBe(
      'translated:tono.dashboard.errors.exitUnreachable (TONO_EXIT_UNREACHABLE)',
    )
  })

  it('maps UNKNOWN_CLASSIFIED_FAILURE to a stable sentence with its support code', () => {
    const error = new Error(
      'UNKNOWN_CLASSIFIED_FAILURE: post-lock verification raised an error nobody classified',
    )
    expect(describeTonoActionError(error, (key) => `translated:${key}`)).toEqual({
      message:
        'translated:tono.dashboard.errors.unclassified (UNKNOWN_CLASSIFIED_FAILURE)',
    })
    expect(stableTonoErrorCode(error.message)).toBe('UNKNOWN_CLASSIFIED_FAILURE')
    expect(connectErrorSuggestsServerSwitch(error)).toBe(false)
  })

  it('suggests another server after a plain network failure on the way to the exit', () => {
    for (const code of [
      'TONO_CONNECT_DNS',
      'TONO_CONNECT_TCP',
      'TONO_CONNECT_QUIC',
      'TONO_CONNECT_TIMEOUT',
    ]) {
      expect(connectErrorSuggestsServerSwitch(new Error(`${code}: dial failed`))).toBe(
        true,
      )
    }
    for (const code of [
      'TONO_CONNECT_TLS',
      'TONO_CONNECT_TUN',
      'TONO_CONNECT_LOCAL_CONFLICT',
      'TONO_CONNECT_CAPTIVE',
    ]) {
      expect(connectErrorSuggestsServerSwitch(new Error(`${code}: dial failed`))).toBe(
        false,
      )
    }
  })

  it('shows a support code and not a switch instruction when every probe dies at TLS', () => {
    const error = new Error(
      'TONO_NODE_OR_CORE_UNREACHABLE: tls handshake eof [CORE_EXIT_UNREACHABLE]',
    )
    expect(connectErrorSuggestsServerSwitch(error)).toBe(false)
    expect(formatTonoActionError(error, (key) => `translated:${key}`)).toBe(
      'translated:tono.dashboard.errors.protectedHttpsFailed (TONO_NODE_OR_CORE_UNREACHABLE)',
    )
  })

  it('maps a bare CORE_EXIT_UNREACHABLE token without leaking handshake debug', () => {
    const error = new Error('CORE_EXIT_UNREACHABLE: dial timeout')
    expect(formatTonoActionError(error, (key) => `translated:${key}`)).toBe(
      'translated:tono.dashboard.errors.nodeUnreachable (CORE_EXIT_UNREACHABLE)',
    )
    expect(
      formatTonoActionError(error, (key) => `translated:${key}`),
    ).not.toContain('dial timeout')
  })

  it('reports an unreachable Service on Restore internet as unconfirmed protection', () => {
    const error = new Error(
      'TONO_PROTECTION_UNCONFIRMED: the Tono Service is not ready: failed to start the registered service: the helper exited with 1',
    )
    expect(formatTonoActionError(error, (key) => `translated:${key}`)    ).toBe('translated:tono.progress.protectionUnknownBody')
  })

  it('maps kernel pin and DNS-port failures to user-facing keys', () => {
    expect(
      formatTonoActionError(
        new Error(
          'no SHA-256 digest is pinned for the core binary, so "x" cannot be verified; reinstall Tono',
        ),
        (key) => `translated:${key}`,
      ),
    ).toBe('translated:tono.dashboard.errors.coreUnpinned')
    expect(
      formatTonoActionError(
        new Error('DNS port 127.0.0.1:53 is unavailable (TCP: os error 10048)'),
        (key) => `translated:${key}`,
      ),
    ).toBe('translated:tono.dashboard.errors.dnsPortBusy')
    expect(
      formatTonoActionError(
        new Error(
          'TONO_AUTH_DEVICE_LIMIT: this Tono account has reached its device allowance',
        ),
        (key) => `translated:${key}`,
      ),
    ).toBe('translated:tono.login.errors.deviceLimit (TONO_AUTH_DEVICE_LIMIT)')
    expect(
      formatTonoActionError(
        new Error(
          'kill switch release failed; protection stays on: owner mismatch',
        ),
        (key) => `translated:${key}`,
      ),
    ).toBe('translated:tono.dashboard.errors.protectionReleaseFailed')
    expect(
      formatTonoActionError(
        new Error(
          'fake-ip verification failed: Windows Encrypted DNS (DNS over HTTPS) may still be overriding 127.0.0.1. Turn Encrypted DNS off',
        ),
        (key) => `translated:${key}`,
      ),
    ).toBe('translated:tono.dashboard.errors.encryptedDns')
    expect(
      isEncryptedDnsFailure(
        new Error(
          'fake-ip verification failed: Windows Encrypted DNS (DNS over HTTPS) may still be overriding 127.0.0.1',
        ),
      ),
    ).toBe(true)
    expect(
      isEncryptedDnsFailure(
        new Error(
          'fake-ip verification failed: Windows system DNS A query exceeded 5s. Windows Encrypted DNS (DNS over HTTPS) may still be overriding 127.0.0.1',
        ),
      ),
    ).toBe(true)
    expect(isEncryptedDnsFailure(new Error('node unreachable'))).toBe(false)
  })

  it('maps strict browser DNS preflight without exposing backend detail', () => {
    expect(
      formatTonoActionError(
        new Error(
          'TONO_BROWSER_DNS_PREFLIGHT: Chrome: Secure DNS is set to Secure',
        ),
        (key) => `translated:${key}`,
      ),
    ).toBe('translated:tono.dashboard.errors.browserDnsPreflight')
  })
})

describe('connectErrorSuggestsBackupChannel', () => {
  it('does not offer another route when the UDP hop only went idle', () => {
    const error = new Error(
      'TONO_CONNECT_HY2_IDLE: timeout: no recent network activity',
    )
    expect(connectErrorSuggestsServerSwitch(error)).toBe(false)
    expect(connectErrorSuggestsBackupChannel(error)).toBe(false)
    expect(formatTonoActionError(error, (key) => `translated:${key}`)).toBe(
      'translated:tono.dashboard.errors.hy2Idle (TONO_CONNECT_HY2_IDLE)',
    )
  })

  it('offers the backup channel for handshake eof and unreachable exits', () => {
    for (const error of [
      new Error(
        'TONO_NODE_OR_CORE_UNREACHABLE: tls handshake eof [CORE_EXIT_UNREACHABLE]',
      ),
      new Error('CORE_EXIT_UNREACHABLE: dial timeout'),
      new Error('TONO_NODE_OR_CORE_UNREACHABLE: all probes failed'),
      'this server is currently unavailable (network blocked)',
    ]) {
      expect(connectErrorSuggestsBackupChannel(error)).toBe(true)
    }
  })

  it('does not offer the backup channel for service, account, or DNS failures', () => {
    for (const error of [
      new Error('TONO_SERVICE_BUSY: repair pending'),
      new Error('not signed in'),
      new Error('dns probe failed: exit refused'),
      undefined,
    ]) {
      expect(connectErrorSuggestsBackupChannel(error)).toBe(false)
    }
  })
})

describe('describeTonoActionError', () => {
  const t = (key: string) => `translated:${key}`

  it('keeps mapped errors as a message with no diagnostic detail', () => {
    expect(
      describeTonoActionError(
        new Error('TONO_SERVICE_BUSY: repair pending'),
        t,
      ),
    ).toEqual({ message: 'translated:tono.dashboard.errors.serviceBusy' })
    expect(
      formatTonoActionError(new Error('TONO_SERVICE_BUSY: repair pending'), t),
    ).toBe('translated:tono.dashboard.errors.serviceBusy')
  })

  it('asks for a restart when the unfinished release names one', () => {
    expect(
      describeTonoActionError(
        new Error(
          'TONO_RELEASE_UNFINISHED: the last network restore has not finished: WMI DNS batch from process 9564 (not seen to finish) may still take effect; restart Windows, then choose Restore internet',
        ),
        t,
      ),
    ).toEqual({ message: 'translated:tono.dashboard.errors.releaseNeedsRestart' })
  })

  it('tells the user to connect again when the attempt was superseded', () => {
    const error = new Error(
      'TONO_STALE_GENERATION: PrepareCoreStart refused: an explicit release or update takeover superseded this attempt',
    )
    expect(describeTonoActionError(error, t)).toEqual({
      message: 'translated:tono.dashboard.errors.staleGeneration',
    })
    // Another city cannot help a superseded attempt, so no server switch is offered.
    expect(connectErrorSuggestsServerSwitch(error)).toBe(false)
  })

  it('says a dead loopback system proxy is the problem', () => {
    expect(
      describeTonoActionError(
        new Error('TONO_STALE_SYSTEM_PROXY: 127.0.0.1:10090'),
        t,
      ),
    ).toEqual({ message: 'translated:tono.nodes.staleSystemProxyNotice' })
    expect(
      describeTonoActionError(new Error('Failed to connect to proxy'), t),
    ).toEqual({ message: 'translated:tono.nodes.staleSystemProxyNotice' })
  })

  it('returns a localized fallback and the raw text as detail when nothing matches', () => {
    const raw =
      'sc.exe start TonoService failed: os error 10061; HKLM\\SYSTEM\\CurrentControlSet'
    expect(describeTonoActionError(new Error(raw), t)).toEqual({
      message: 'translated:tono.errors.unknownAction',
      detail: raw,
    })
    expect(formatTonoActionError(new Error(raw), t)).toBe(
      'translated:tono.errors.unknownAction',
    )
  })

  it('says an exit identity is still propagating, and that it is stuck after the bound', () => {
    expect(
      describeTonoActionError(
        'your secure exit identity is still being prepared; Tono will retry shortly',
        t,
      ),
    ).toEqual({ message: 'translated:tono.nodes.identityPropagating' })
    expect(
      describeTonoActionError(
        'TONO_EXIT_IDENTITY_STUCK: your secure exit identity is still being prepared; Tono will retry shortly',
        t,
      ),
    ).toEqual({ message: 'translated:tono.nodes.identityStuck' })
  })

  it('returns the raw string when no translator is provided', () => {
    const raw = 'os error 10061'
    expect(describeTonoActionError(raw)).toEqual({ message: raw })
    expect(formatTonoActionError(raw)).toBe(raw)
  })
})

describe('stable diagnostic copy', () => {
  const report = (
    overrides: Partial<TonoDiagnosticsReport> = {},
  ): TonoDiagnosticsReport => ({
    schemaVersion: 1,
    reportedAtMs: 0,
    appVersion: '0.0.72',
    osVersion: 'Windows 11',
    osArch: 'x86_64',
    serviceProtocol: '2.9',
    serviceBuild: null,
    uiState: 'notConnected',
    accountState: 'ready',
    selectedServer: 'Tokyo 1',
    catalogRevision: 1,
    killSwitchMode: 'blocked',
    killSwitchWanted: true,
    killSwitchLive: true,
    killSwitchLastError: null,
    dnsEnabled: true,
    dnsLastError: null,
    failedStage: 'checkingExit',
    error:
      'TONO_NODE_OR_CORE_UNREACHABLE: tls handshake eof [CORE_EXIT_UNREACHABLE]',
    retryAttempt: 1,
    totalElapsedMs: 1200,
    steps: [],
    virtualAdapters: [],
    auditLogPath: 'audit.jsonl',
    serviceLogPath: 'service.log',
    ...overrides,
  })

  it('shows the support code on the sentence and keeps the handshake out of it', () => {
    const error =
      'TONO_NODE_OR_CORE_UNREACHABLE: tls handshake eof [CORE_EXIT_UNREACHABLE]'
    expect(stableTonoErrorCode(error)).toBe('TONO_NODE_OR_CORE_UNREACHABLE')
    expect(
      formatTonoActionError(new Error(error), (key) => `translated:${key}`),
    ).toBe(
      'translated:tono.dashboard.errors.protectedHttpsFailed (TONO_NODE_OR_CORE_UNREACHABLE)',
    )
    expect(
      formatTonoActionError(new Error(error), (key) => `translated:${key}`),
    ).not.toContain('handshake')

    const copied = formatTonoDiagnostics(report())
    expect(copied).toContain('Failed stage: checkingExit')
    expect(copied).toContain('Error code: TONO_NODE_OR_CORE_UNREACHABLE')
    expect(copied).toContain(`Error: ${error}`)
  })

  it('prints (none) when the report has no stable code', () => {
    expect(stableTonoErrorCode('dns probe failed')).toBeNull()
    expect(
      formatTonoDiagnostics(report({ error: 'dns probe failed' })),
    ).toContain('Error code: (none)')
  })

  it('copies bounded local evidence without presenting recent core observations as a root cause', () => {
    const copied = formatTonoDiagnostics({
      ...report({ reportedAtMs: 1712345678901, catalogRevision: 54 }),
      localEvidence: {
        status: 'collected',
        connectionGeneration: 7,
        controllerGeneration: 12,
        failureAtMs: 1712345678000,
        appBuild: 'abcdef0123456789abcdef0123456789abcdef0123',
        expectedCoreVersion: 'expected-core',
        reportedCoreVersion: 'running-core',
        reportedExitProtocol: 'hysteria2',
        selectedProtocol: 'vless-reality',
        coreLog: {
          status: 'available',
          inspectedLines: 3,
          truncated: true,
          observations: [{ code: 'tls_handshake_eof', count: 2 }],
        },
      },
    })
    expect(copied).toContain('Reported at (UTC): 2024-04-05T19:34:38.901Z')
    expect(copied).toContain('Catalog revision: 54')
    expect(copied).toContain(
      'App build: abcdef0123456789abcdef0123456789abcdef0123',
    )
    expect(copied).toContain('Bundled Core expectation: expected-core')
    expect(copied).toContain('Controller-reported Core version: running-core')
    expect(copied).toContain('Controller-selected exit protocol: hysteria2')
    expect(copied).toContain('Selected catalog protocol: vless-reality')
    expect(copied).toContain('Connection generation (process-local): 7')
    expect(copied).toContain('Failure at (UTC): 2024-04-05T19:34:38.000Z')
    expect(copied).toContain('tls_handshake_eof: 2')
    expect(copied).toContain(
      'not correlated to this attempt; not a root-cause diagnosis',
    )
    expect(copied).toContain('truncated=true')
    expect(formatTonoDiagnostics(report({ catalogRevision: null }))).toContain(
      'Catalog revision: (unknown)',
    )
    expect(formatTonoDiagnostics(report())).not.toContain('Recent Core log')
  })

  it('keeps a previous failed attempt distinct from the current retry and recent logs', () => {
    const copied = formatTonoDiagnostics({
      ...report({
        selectedServer: 'Tokyo retry',
        catalogRevision: 55,
        error: null,
      }),
      localEvidence: {
        status: 'collected',
        connectionGeneration: 8,
        controllerGeneration: 13,
        failureAtMs: null,
        coreLog: {
          status: 'unavailable',
          inspectedLines: 0,
          truncated: false,
          observations: [],
        },
        lastFailedAttempt: {
          id: 'attempt-A',
          startedAtMs: 1712345670000,
          failedAtMs: 1712345678000,
          selectedServer: 'Buffalo original',
          transport: 'tcp',
          catalogRevision: 54,
          failedStage: 'verifyingTraffic',
          errorCode: 'TONO_NODE_OR_CORE_UNREACHABLE',
          connectionGeneration: 7,
          errorDetail: 'tls handshake eof <- dial <ip>:443',
          steps: [
            { key: 'verifyingTraffic', state: 'failed', elapsedMs: 2600 },
          ],
          probeOutcomes: [
            {
              round: 1,
              path: 'tun',
              origin: 'Google',
              passed: false,
              category: 'dns',
              actualStatus: null,
              elapsedMs: 173,
            },
            {
              round: 2,
              path: 'loopback',
              origin: 'Apple',
              passed: false,
              category: 'tls',
              actualStatus: null,
              elapsedMs: 891,
            },
          ],
        },
      },
    })
    expect(copied).toContain('Server: Tokyo retry')
    expect(copied).toContain('Retained failed attempt (memory only): attempt-A')
    expect(copied).toContain(
      'Attempt server: Buffalo original; transport=tcp; catalog=54',
    )
    expect(copied).toContain('Attempt started (UTC): 2024-04-05T19:34:30.000Z')
    expect(copied).toContain(
      'Attempt failure: verifyingTraffic; code=TONO_NODE_OR_CORE_UNREACHABLE',
    )
    expect(copied).toContain('Attempt generation (process-local): 7')
    expect(copied).toContain(
      'Attempt cause (scrubbed): tls handshake eof <- dial <ip>:443',
    )
    expect(copied).toContain('verifyingTraffic: failed (2.6s)')
    expect(copied).toContain(
      'round=1 path=tun origin=Google result=failed category=dns status=unknown elapsed=173ms',
    )
    expect(copied).toContain(
      'round=2 path=loopback origin=Apple result=failed category=tls status=unknown elapsed=891ms',
    )
    expect(copied).toContain(
      'App observations, not proof of exit transport handshake failure',
    )
    expect(copied).toContain('Recent Core log: not correlated to this attempt')
  })

  it('maps TONO_STRICT_ROUTING_CHANGED to the strict routing changed key', () => {
    const described = describeTonoActionError(
      'TONO_STRICT_ROUTING_CHANGED: Your routing configuration changed. Strict mode is still blocking traffic. Click Restore internet before reconnecting.',
      (key) => key,
    )
    expect(described.message).toBe('tono.dashboard.errors.strictRoutingChanged')
  })
})

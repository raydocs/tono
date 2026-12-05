// @vitest-environment jsdom
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { createRef, type ReactNode } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
  hasOffer: true,
  loading: false,
  body: 'Release notes' as string | undefined,
  checkUpdate: vi.fn(),
  download: vi.fn(),
  install: vi.fn(),
  downloadAndInstall: vi.fn(),
  nativeInstall: vi.fn(),
  cancel: vi.fn(),
  error: vi.fn(),
  openUrl: vi.fn(),
}))
vi.mock('@/hooks/use-update', () => ({
  useUpdate: () => ({
    updateInfo: mocks.hasOffer
      ? {
          version: '1.2.3',
          manifestSha256: 'a'.repeat(64),
          body: mocks.body,
          download: mocks.download,
          install: mocks.install,
          downloadAndInstall: mocks.downloadAndInstall,
        }
      : undefined,
    checkUpdate: mocks.checkUpdate,
    loading: mocks.loading,
  }),
}))
vi.mock('@/services/update', () => ({
  installUpdate: mocks.nativeInstall,
  cancelUpdateDownload: mocks.cancel,
  UPDATE_DOWNLOAD_CANCELLED: 'TONO_UPDATE_CANCELLED',
}))
vi.mock('@/services/notice-service', () => ({
  showNotice: { error: mocks.error },
}))
vi.mock('@tauri-apps/plugin-shell', () => ({
  open: mocks.openUrl,
}))
vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}))
vi.mock('react-markdown', () => ({
  default: ({ children }: { children: ReactNode }) => <div>{children}</div>,
}))
vi.mock('rehype-raw', () => ({ default: () => {} }))
import { UpdateStateProvider, useUpdateProgress } from '@/services/states'
import { version as appVersion } from '@root/package.json'

import { UpdateViewer } from './update-viewer'

afterEach(cleanup)
beforeEach(() => {
  vi.resetAllMocks()
  mocks.hasOffer = true
  mocks.loading = false
  mocks.body = 'Release notes'
})

function ProgressMirror() {
  const progress = useUpdateProgress()
  return (
    <span data-testid="progress-mirror">
      {progress === null ? 'idle' : `${progress}%`}
    </span>
  )
}

function clickUpdate() {
  const ref = createRef<{ open: () => void; close: () => void }>()
  render(
    <UpdateStateProvider>
      <ProgressMirror />
      <UpdateViewer ref={ref} />
    </UpdateStateProvider>,
  )
  act(() => ref.current?.open())
  fireEvent.click(
    screen.getByRole('button', {
      name: 'settings.modals.update.actions.update',
    }),
  )
  return ref
}

describe('Windows Service-owned update caller', () => {
  it('binds one native request, shows progress and an in-dialog refusal without retry or fallback', async () => {
    mocks.body = undefined
    let refuse!: (error: Error) => void
    mocks.nativeInstall.mockReturnValue(
      new Promise<void>((_, reject) => {
        refuse = reject
      }),
    )
    const ref = clickUpdate()
    expect(mocks.nativeInstall).toHaveBeenCalledWith(
      'a'.repeat(64),
      expect.any(Function),
    )
    const progress = mocks.nativeInstall.mock.calls[0][1]
    act(() => {
      progress({ event: 'Started', data: { contentLength: 1000 } })
      progress({ event: 'Progress', data: { chunkLength: 250 } })
    })
    expect(
      screen.getByRole('progressbar', { value: { now: 25, max: 100 } }),
    ).toBeDefined()
    fireEvent.click(
      screen.getByRole('button', {
        name: 'settings.modals.update.actions.update',
      }),
    )
    expect(mocks.nativeInstall).toHaveBeenCalledOnce()
    const error = new Error('Service refused: protection retained')
    await act(async () => refuse(error))
    await waitFor(() =>
      expect(screen.getByRole('alert').querySelector('p')?.textContent).toBe(
        'tono.update.refused',
      ),
    )
    expect(screen.getByRole('alert').textContent).not.toBe(error.message)
    expect(screen.getByText(error.message)).toBeDefined()
    expect(screen.getByRole('dialog').contains(screen.getByRole('alert'))).toBe(
      true,
    )
    expect(mocks.error).not.toHaveBeenCalled()
    expect(
      screen.queryByRole('progressbar', { value: { max: 100 } }),
    ).toBeNull()
    expect(
      screen.queryByRole('button', {
        name: 'settings.modals.update.actions.update',
      }),
    ).toBeNull()
    fireEvent.click(
      screen.getByRole('button', {
        name: 'settings.modals.update.actions.later',
      }),
    )
    act(() => ref.current?.open())
    expect(screen.getByRole('alert').querySelector('p')?.textContent).toBe(
      'tono.update.refused',
    )
    expect(
      screen.queryByRole('button', {
        name: 'settings.modals.update.actions.update',
      }),
    ).toBeNull()
    expect(mocks.nativeInstall).toHaveBeenCalledOnce()
    expect(mocks.download).not.toHaveBeenCalled()
    expect(mocks.install).not.toHaveBeenCalled()
    expect(mocks.downloadAndInstall).not.toHaveBeenCalled()
  })

  it('keeps Update available after a network failure and shows a human sentence', async () => {
    let refuse!: (error: Error) => void
    mocks.nativeInstall.mockReturnValue(
      new Promise<void>((_, reject) => {
        refuse = reject
      }),
    )
    clickUpdate()
    const error = new Error(
      'Protected update stopped: TONO_UPDATE_DOWNLOAD_FAILED: connection timed out',
    )
    await act(async () => refuse(error))
    await waitFor(() =>
      expect(screen.getByRole('alert').querySelector('p')?.textContent).toBe(
        'tono.update.network',
      ),
    )
    expect(screen.getByText(error.message)).toBeDefined()
    expect(
      screen.getByRole('button', {
        name: 'settings.modals.update.actions.update',
      }),
    ).toBeDefined()
  })

  it('hides Update now when the Service refused over network protection', async () => {
    let refuse!: (error: Error) => void
    mocks.nativeInstall.mockReturnValue(
      new Promise<void>((_, reject) => {
        refuse = reject
      }),
    )
    clickUpdate()
    const error = new Error(
      'Protected update stopped: network protection is uncertain',
    )
    await act(async () => refuse(error))
    await waitFor(() =>
      expect(
        screen.getByRole('alert').querySelector('p')?.textContent,
      ).not.toBe('tono.update.network'),
    )
    expect(
      screen.queryByRole('button', {
        name: 'settings.modals.update.actions.update',
      }),
    ).toBeNull()
    expect(mocks.nativeInstall).toHaveBeenCalledOnce()
  })

  it('cancels a download in flight and leaves the same offer available again', async () => {
    let stop!: (error: Error) => void
    mocks.nativeInstall.mockReturnValue(
      new Promise<void>((_, reject) => {
        stop = reject
      }),
    )
    mocks.cancel.mockResolvedValue(true)
    const ref = clickUpdate()
    fireEvent.click(
      screen.getByRole('button', { name: 'shared.actions.cancel' }),
    )
    expect(mocks.cancel).toHaveBeenCalledOnce()
    await act(async () =>
      stop(
        new Error(
          'Protected update stopped: TONO_UPDATE_CANCELLED: update download cancelled',
        ),
      ),
    )
    act(() => ref.current?.open())
    expect(screen.queryByRole('alert')).toBeNull()
    expect(
      screen.getByRole('button', {
        name: 'settings.modals.update.actions.update',
      }),
    ).toBeDefined()
  })

  it('collapses empty release notes, renders lazy markdown when present, and streams MB + shared progress', async () => {
    mocks.body = '   '
    const ref = createRef<{ open: () => void; close: () => void }>()
    const { container, rerender } = render(
      <UpdateStateProvider>
        <ProgressMirror />
        <UpdateViewer ref={ref} />
      </UpdateStateProvider>,
    )
    act(() => ref.current?.open())

    expect(screen.getByText(`v${appVersion} → v1.2.3`)).toBeDefined()
    expect(screen.getByText('tono.update.protectionNote')).toBeDefined()
    expect(
      screen.getByText('settings.modals.update.messages.available'),
    ).toBeDefined()
    expect(container.querySelector('.tono-update-notes')).toBeNull()

    mocks.body = 'Release highlights'
    rerender(
      <UpdateStateProvider>
        <ProgressMirror />
        <UpdateViewer ref={ref} />
      </UpdateStateProvider>,
    )
    expect(await screen.findByText('Release highlights')).toBeDefined()
    expect(container.querySelector('.tono-update-notes')).not.toBeNull()

    let stop!: (error: Error) => void
    mocks.nativeInstall.mockReturnValue(
      new Promise<void>((_, reject) => {
        stop = reject
      }),
    )
    mocks.cancel.mockResolvedValue(true)
    fireEvent.click(
      screen.getByRole('button', {
        name: 'settings.modals.update.actions.update',
      }),
    )
    const progress = mocks.nativeInstall.mock.calls[0][1]
    const mb = 1024 * 1024
    act(() => {
      progress({ event: 'Started', data: { contentLength: 40 * mb } })
      progress({ event: 'Progress', data: { chunkLength: 10 * mb } })
    })
    expect(screen.getByText('10.0 MB / 40.0 MB · 25%')).toBeDefined()
    expect(screen.getByTestId('progress-mirror').textContent).toBe('25%')

    fireEvent.keyDown(window, { key: 'Escape' })
    expect(mocks.cancel).toHaveBeenCalledOnce()
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
    await act(async () =>
      stop(new Error('TONO_UPDATE_CANCELLED: update download cancelled')),
    )
    expect(screen.getByTestId('progress-mirror').textContent).toBe('idle')
  })

  it('keeps the dialog open after Finished or refused cancellation, and revalidates when opened without an offer', async () => {
    mocks.hasOffer = false
    const emptyRef = createRef<{ open: () => void; close: () => void }>()
    render(
      <UpdateStateProvider>
        <UpdateViewer ref={emptyRef} />
      </UpdateStateProvider>,
    )
    act(() => emptyRef.current?.open())
    expect(mocks.checkUpdate).toHaveBeenCalledOnce()
    expect(
      (
        screen.getByRole('button', {
          name: 'settings.modals.update.actions.update',
        }) as HTMLButtonElement
      ).disabled,
    ).toBe(true)

    cleanup()
    mocks.hasOffer = true
    let resolveInstall!: () => void
    mocks.nativeInstall.mockReturnValue(
      new Promise<void>((resolve) => {
        resolveInstall = resolve
      }),
    )
    mocks.cancel.mockResolvedValue(false)
    clickUpdate()
    const progress = mocks.nativeInstall.mock.calls[0][1]
    act(() => {
      progress({ event: 'Started', data: { contentLength: 1000 } })
    })
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'shared.actions.cancel' }))
    })
    expect(mocks.cancel).toHaveBeenCalledOnce()
    expect(screen.getByRole('dialog')).toBeDefined()

    mocks.cancel.mockClear()
    act(() => {
      progress({ event: 'Finished' })
    })
    fireEvent.keyDown(window, { key: 'Escape' })
    expect(mocks.cancel).not.toHaveBeenCalled()
    expect(screen.getByRole('dialog')).toBeDefined()
    await act(async () => resolveInstall())
  })
})

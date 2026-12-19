import { useEffect, useRef, useState, type KeyboardEvent as ReactKeyboardEvent } from 'react'
import { ChevronRight, Power, Settings, Smartphone } from 'lucide-react'
import type { DeviceStatus, Kernel, Session, StateSnapshot } from '@/api'
import { StatusDot } from '@/components/mizar/status-dot'
import { Button } from '@/components/ui/button'
import { Separator } from '@/components/ui/separator'
import { useRelayStatus } from '@/hooks/use-relay-status'
import { useTheme } from '@/hooks/use-theme'
import { ENGINE_MARKS, RingMark } from '@/icons'
import { enginePhase, enginePhaseDot, enginePhaseLabel } from '@/lib/engine-status'
import { AGENTS } from '@/navigation'
import { applyPlatform } from '@/platform'
import {
  panelHide,
  panelOpenAgent,
  panelOpenSettings,
  panelOpenWindow,
  panelResize,
  quitApp,
} from '@/shell'

/**
 * The tray page.
 *
 * A separate window, not a native menu: the menu bar draws its own rows, and
 * these rows need an icon on the left, two lines of text in the middle and a
 * lamp plus a chevron pinned to the right. A native menu can do none of those.
 *
 * It is the same React bundle, served from the kernel with `?panel=tray`, so it
 * reads state the way the window does. The row copy comes from
 * `lib/engine-status` for the same reason: the panel and the home cards must
 * not disagree about what「已连接」means.
 */
export function TrayPanel({ kernel }: { kernel: Kernel }) {
  const [snapshot, setSnapshot] = useState<StateSnapshot | null>(null)
  // Bumped on every window focus so the content container remounts and replays
  // its entrance. The root must not remount: its ref is what gets measured.
  const [pulse, setPulse] = useState(0)

  // The same appearance authority as the window. This window is not a child of
  // `Providers`, but the hook needs none: it reads the stored preference,
  // paints `.dark`, sets this window's native theme, and listens to both the
  // other windows' broadcasts and the system. Calling it is the whole point —
  // without it the panel kept whatever appearance it was created with.
  useTheme()

  const { serverConnected, relayUrl } = useRelayStatus()

  useEffect(() => {
    let cancelled = false
    const read = () =>
      void kernel
        .state()
        .then((next) => {
          if (cancelled) return
          applyPlatform(next.platform)
          setSnapshot(next)
        })
        .catch(() => {})
    read()
    const timer = window.setInterval(read, 2000)
    return () => {
      cancelled = true
      window.clearInterval(timer)
    }
  }, [kernel])

  // The window is sized to what it actually drew. Measuring the DOM rather than
  // predicting row heights is the only version that cannot drift; the device
  // group and the header lamp both change height, so both are dependencies.
  const root = useRef<HTMLDivElement | null>(null)
  useEffect(() => {
    const element = root.current
    if (element === null) return
    const frame = requestAnimationFrame(() => {
      const height = Math.ceil(element.getBoundingClientRect().height)
      void panelResize(height).catch(() => {})
    })
    return () => cancelAnimationFrame(frame)
  }, [snapshot, serverConnected])

  // The panel is mounted while its window is hidden, so neither the entrance
  // nor the first focus can hang off mount: both wait for the window to be
  // focused again, which is the moment a person can actually see it.
  useEffect(() => {
    const onFocus = () => {
      setPulse((value) => value + 1)
      requestAnimationFrame(() => {
        root.current?.querySelector<HTMLElement>('[data-panel-item]')?.focus()
      })
    }
    window.addEventListener('focus', onFocus)
    return () => window.removeEventListener('focus', onFocus)
  }, [])

  // Escape must work even when focus sits on the body rather than on one of the
  // rows, so the fallback listens on the window; the root handler marks the
  // event handled to keep it from hiding twice.
  useEffect(() => {
    const onKey = (event: globalThis.KeyboardEvent) => {
      if (event.key !== 'Escape' || event.defaultPrevented) return
      event.preventDefault()
      void panelHide().catch(() => {})
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  const onKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    const items = Array.from(
      root.current?.querySelectorAll<HTMLElement>('[data-panel-item]') ?? [],
    )
    if (items.length === 0) return

    const active = document.activeElement
    const index = active instanceof HTMLElement ? items.indexOf(active) : -1

    if (event.key === 'ArrowDown') {
      event.preventDefault()
      const next = index + 1
      items[next >= items.length ? 0 : next]?.focus()
    } else if (event.key === 'ArrowUp') {
      event.preventDefault()
      const next = index - 1
      items[next < 0 ? items.length - 1 : next]?.focus()
    } else if (event.key === 'Home') {
      event.preventDefault()
      items[0]?.focus()
    } else if (event.key === 'End') {
      event.preventDefault()
      items[items.length - 1]?.focus()
    } else if (event.key === 'Escape') {
      // Mark it handled: the window-level fallback checks `defaultPrevented`.
      event.preventDefault()
      void panelHide().catch(() => {})
    }
    // Enter and Space are left to the focused button's native behaviour.
  }

  const engines = snapshot?.engines ?? []
  const devices: DeviceStatus[] = snapshot?.devices ?? []
  const sessions: Session[] = snapshot?.sessions ?? []
  // A phone with only a live-activity token is reachable through the lock
  // screen, but that is only worth a lit lamp while something is running.
  const running = sessions.some((session) => session.running)

  const host = hostOf(relayUrl)
  const serverLabel = `${serverConnected ? '已连接' : '未连接'}${host ? ` · ${host}` : ''}`

  return (
    <div
      ref={root}
      role="menu"
      aria-label="AGI Mizar"
      onKeyDown={onKeyDown}
      className="mz-panel flex w-full flex-col bg-card"
    >
      {/* The card, and the only thing `mz-panel-in` replays on focus: on macOS
          it is a rounded sheet in a transparent gutter, elsewhere it *is* the
          window. */}
      <div key={pulse} className="mz-panel-in mz-panel-card flex w-full flex-col gap-0.5 p-1.5 text-card-foreground">
        <button
          type="button"
          data-panel-item
          role="menuitem"
          onClick={() => void panelOpenWindow().catch(() => {})}
          className="flex h-8 w-full items-center gap-2 rounded-md px-2 hover:bg-accent"
        >
          <RingMark size={14} />
          <span className="text-[13px] font-semibold">AGI Mizar</span>
          <span className="ml-auto">
            <StatusDot state={serverConnected ? 'on' : 'off'} label={serverLabel} />
          </span>
        </button>

        <Separator className="my-0.5" />

        <div role="group" aria-label="Agent">
          {AGENTS.map((agent) => {
            const status = engines.find((entry) => entry.engine === agent.engine)
            const phase = enginePhase(status)
            const Mark = ENGINE_MARKS[agent.engine]
            const count = sessions.filter(
              (session) => session.key.startsWith(`${agent.engine}:`) && session.origin === null,
            ).length
            return (
              <button
                key={agent.engine}
                type="button"
                data-panel-item
                role="menuitem"
                onClick={() => void panelOpenAgent(agent.engine).catch(() => {})}
                className="flex h-11 w-full items-center gap-2.5 rounded-md px-2 text-left outline-none hover:bg-accent focus-visible:ring-2 focus-visible:ring-ring"
              >
                <span className="inline-flex size-4 shrink-0 items-center justify-center text-muted-foreground">
                  <Mark size={16} />
                </span>
                <span className="flex min-w-0 flex-1 flex-col gap-0.5">
                  <span className="truncate text-[13px] font-medium">
                    {agent.name}
                    {agent.engine !== 'dsh' && (
                      <span className="ml-1 text-[11px] font-normal text-muted-foreground">
                        （实验性）
                      </span>
                    )}
                  </span>
                  <span className="text-[11px] text-muted-foreground">
                    {enginePhaseLabel(phase, agent.engine)} · 共 {count} 个会话
                  </span>
                </span>
                <StatusDot
                  state={enginePhaseDot(phase)}
                  label={enginePhaseLabel(phase, agent.engine)}
                  pulse={phase === 'live'}
                />
                <ChevronRight className="size-3 text-muted-foreground/60" aria-hidden />
              </button>
            )
          })}
        </div>

        <Separator className="my-0.5" />

        <div role="group" aria-label="设备">
          {devices.length === 0 ? (
            <div className="flex h-9 items-center px-2 text-[13px] text-muted-foreground">
              没有同账户的设备
            </div>
          ) : (
            devices.map((device) => {
              const connected = device.online || (running && device.liveActivity === true)
              return (
                <div key={device.id} className="flex h-9 items-center gap-2.5 px-2">
                  <Smartphone className="size-3.5 text-muted-foreground" aria-hidden />
                  <span className="min-w-0 flex-1 truncate text-[13px]">{device.name}</span>
                  <StatusDot
                    state={connected ? 'on' : 'off'}
                    label={connected ? '在线' : '离线'}
                  />
                </div>
              )
            })
          )}
        </div>

        <Separator className="my-0.5" />

        <Button
          type="button"
          variant="ghost"
          size="sm"
          data-panel-item
          role="menuitem"
          onClick={() => void panelOpenSettings().catch(() => {})}
          className="h-8 w-full justify-start gap-2 px-2 text-[13px] font-normal"
        >
          <Settings className="size-3.5" aria-hidden />
          设置
        </Button>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          data-panel-item
          role="menuitem"
          onClick={() => void quitApp().catch(() => {})}
          className="h-8 w-full justify-start gap-2 px-2 text-[13px] font-normal"
        >
          <Power className="size-3.5" aria-hidden />
          退出 AGI Mizar
        </Button>
      </div>
    </div>
  )
}

/** The relay's host, for the header lamp's tooltip; a malformed URL has none. */
function hostOf(url: string | null): string | null {
  if (url === null) return null
  try {
    return new URL(url).host
  } catch {
    return null
  }
}

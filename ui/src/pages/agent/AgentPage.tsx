import { useRef, useState } from 'react'
import { Plug, RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import type { DshPluginView, EngineId, EngineStatus, Kernel, Session } from '@/api'
import { Notice } from '@/components/mizar/notice'
import { Segmented } from '@/components/mizar/segmented'
import { StatusDot } from '@/components/mizar/status-dot'
import { PageHeader } from '@/components/shell/PageHeader'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'
import { ScrollArea } from '@/components/ui/scroll-area'
import { Spinner } from '@/components/ui/spinner'
import { ENGINE_MARKS } from '@/icons'
import { failureMessage } from '@/lib/utils'
import { AGENTS, ENGINE_SURFACES, type AgentSurface } from '@/navigation'
import { isWindows } from '@/platform'
import { ComputerUsePipHost } from '@/components/computer-use/ComputerUsePip'
import { computerUseDshDesktopAvailable } from '@/lib/computer-use-desktop'
import { AgentEmptyState } from './AgentEmptyState'
import { visibleAgentSessions } from './RecentSessions'
import { BalanceCard } from './BalanceCard'
import { DependencyCard } from './DependencyCard'
import { PluginCard } from './PluginCard'
import { RecentSessions } from './RecentSessions'

interface AgentPageProps {
  engine: EngineId
  /**
   * Caller-owned. Engines without a GUI/CLI split are forced to `null`. Codex
   * arrives as whatever the caller last chose (the first visit is GUI).
   */
  surface: AgentSurface | null
  status: EngineStatus | undefined
  kernel: Kernel
  /** The kernel's last word on the DSH plugin, shared with the update popup. */
  plugin: DshPluginView | null | undefined
  /** The rows the engine has found, including GUI-created sessions. */
  sessions: Session[]
  onReconnect: (engine: EngineId) => Promise<void>
  /** Navigate to this engine's other surface and remember it for the session. */
  onSurfaceChange: (surface: AgentSurface) => void
  /** Session key from the command palette. Expanded once, then consumed. */
  focusSession?: string
  onFocusSessionConsumed?: () => void
  /** Toolbox switch. The picture-in-picture stays unmounted while this is off. */
  computerUseEnabled?: boolean
}

/**
 * One agent's page: what this computer knows about it, and the one action that
 * is useful when it is not working.
 *
 * "Not installed" and "installed but never configured" stay separate screens.
 * One is a trip to a terminal, the other is one click.
 */
export function AgentPage({
  engine,
  surface: surfaceProp,
  status,
  kernel,
  plugin,
  sessions,
  onReconnect,
  onSurfaceChange,
  focusSession,
  onFocusSessionConsumed,
  computerUseEnabled = false,
}: AgentPageProps) {
  const surface = ENGINE_SURFACES[engine] === null ? null : surfaceProp
  const name = AGENTS.find((agent) => agent.engine === engine)?.name ?? engine
  const connected = status?.connected ?? false
  const engaged = status?.engaged === true
  // A hosted engine with no CLI can still read transcripts; only a silent
  // engine is genuinely missing. `available` alone would hide that history.
  const installed = (status?.available ?? true) || connected
  const configured = status?.configured ?? true
  const ready = installed && configured
  const [busy, setBusy] = useState(false)
  const [notice, setNotice] = useState<string | null>(null)
  const pageRef = useRef<HTMLDivElement>(null)
  const pipSessions =
    engine === 'dsh' && computerUseEnabled
      ? visibleAgentSessions(engine, surface, sessions).map((session) => session.key)
      : []

  async function reconnect() {
    setBusy(true)
    setNotice(null)
    try {
      await kernel.send({ op: 'reconnect', engine })
      await onReconnect(engine)
      toast.success('已重新检查连接')
    } catch (error) {
      setNotice(failureMessage(error, '没有成功'))
    } finally {
      setBusy(false)
    }
  }

  /** Discovery again: for an agent installed after this window opened. */
  async function rescan() {
    setBusy(true)
    setNotice(null)
    try {
      await kernel.send({ op: 'engine_rescan' })
      await onReconnect(engine)
      toast.success('已重新检测')
    } catch (error) {
      setNotice(failureMessage(error, '重新检测没有成功'))
    } finally {
      setBusy(false)
    }
  }

  /** One click for an agent that is here but was never switched on. */
  async function configure() {
    setBusy(true)
    setNotice(null)
    try {
      await kernel.send({ op: 'engine_configure', engine, enabled: true })
      await onReconnect(engine)
      toast.success('已配置')
    } catch (error) {
      setNotice(failureMessage(error, '配置没有成功'))
    } finally {
      setBusy(false)
    }
  }

  // The dependency report is a snapshot of files and a link, and both move
  // while this page is open. Re-read it when anything it describes changes,
  // or "waiting for the plugin" outlives the connection it was waiting for.
  const dependencyRevision = [
    connected,
    installed,
    configured,
    status?.detail ?? '',
    plugin?.installed ?? '',
    plugin?.latest ?? '',
  ].join('|')
  const Mark = ENGINE_MARKS[engine]

  return (
    <div ref={pageRef} className="relative flex h-full min-w-0 flex-1 flex-col">
      <PageHeader
        icon={<Mark size={18} />}
        title={name}
        badge={<AgentStatusBadge engaged={engaged} installed={installed} />}
        center={
          surface === null ? null : (
            <Segmented<AgentSurface>
              value={surface}
              onValueChange={onSurfaceChange}
              ariaLabel="会话来源"
              options={[
                { value: 'gui', label: 'GUI', title: '桌面应用的会话' },
                { value: 'cli', label: 'CLI', title: '命令行的会话' },
              ]}
            />
          )
        }
        actions={
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void (engine === 'dsh' ? reconnect() : rescan())}
            disabled={busy}
          >
            {busy ? <Spinner /> : engine === 'dsh' ? <Plug /> : <RefreshCw />}
            {engine === 'dsh' ? '重新连接' : '重新检测'}
          </Button>
        }
      />

      <ScrollArea className="min-h-0 flex-1">
        {ready ? (
          <div className="mx-auto flex w-full max-w-[960px] flex-col gap-8 px-8 pt-6 pb-10">
            {notice === null ? null : <Notice tone="error">{notice}</Notice>}
            <RecentSessions
              key={`${engine}:${surface ?? ''}`}
              engine={engine}
              surface={surface}
              sessions={sessions}
              kernel={kernel}
              focusSession={focusSession}
              onFocusSessionConsumed={onFocusSessionConsumed}
            />
            <div className="@container">
              <div className="grid grid-cols-1 gap-3 @min-[720px]:grid-cols-2">
                <DependencyCard kernel={kernel} engine={engine} revision={dependencyRevision} />
                {engine === 'dsh' ? (
                  <PluginCard kernel={kernel} plugin={plugin ?? null} />
                ) : (
                  <Card className="p-5 text-sm text-muted-foreground">
                    <p>
                      {surface === 'gui'
                        ? guiSurfaceCopy(name)
                        : engine === 'claude'
                          ? `${name} 的桌面应用与命令行共用同一份会话记录，可以在这里查看或继续。模型与权限由它自己的配置文件管理。上方的「连接依赖」会检查它是否仍可用；装好或修好后可以点「重新检测」。`
                          : `${name} 在本机以命令行工具运行，模型与权限由它自己的配置文件管理。上方的「连接依赖」会检查它是否仍可用；装好或修好后可以点「重新检测」。`}
                    </p>
                  </Card>
                )}
                {engine === 'dsh' ? (
                  <BalanceCard
                    className="@min-[720px]:col-span-2"
                    kernel={kernel}
                    engine={engine}
                    connected={connected}
                  />
                ) : null}
              </div>
            </div>
          </div>
        ) : (
          <div className="flex min-h-full items-center justify-center px-8 pb-10">
            <AgentEmptyState
              engine={engine}
              name={name}
              installed={installed}
              kernel={kernel}
              busy={busy}
              notice={notice}
              onConfigure={() => void configure()}
              onRescan={() => void rescan()}
            />
          </div>
        )}
      </ScrollArea>
      {engine === 'dsh' ? (
        <ComputerUsePipHost
          enabled={computerUseEnabled}
          sessionKeys={pipSessions}
          pageRef={pageRef}
          controlAvailable={computerUseDshDesktopAvailable()}
        />
      ) : null}
    </div>
  )
}

function AgentStatusBadge({ engaged, installed }: { engaged: boolean; installed: boolean }) {
  const label = engaged ? '已连接' : installed ? '未连接' : '未安装'
  return (
    <span className="flex items-center gap-1.5 text-footnote text-muted-foreground">
      <StatusDot
        state={engaged ? 'on' : installed ? 'off' : 'absent'}
        pulse={engaged}
        label={label}
      />
      {label}
    </span>
  )
}

/**
 * What this window can do with the sessions the desktop app wrote.
 *
 * macOS and Linux drive Codex's desktop app over its private Unix socket, so a
 * GUI transcript there can be continued from this window. Windows has no such
 * channel (the control side is compiled only for Unix), so promising "continue
 * here" would be a lie the first click exposes; say what is true instead.
 */
function guiSurfaceCopy(name: string): string {
  if (isWindows()) {
    return `${name} 的会话来自桌面应用。Windows 上这些会话在这里只读：桌面控制通道只在 macOS 与 Linux 提供，要继续请在命令行面操作。模型与权限由那个桌面应用自己的设置管理。`
  }
  return `${name} 的会话来自桌面应用，可以在最近会话里继续。模型与权限由桌面应用自己的设置管理。`
}

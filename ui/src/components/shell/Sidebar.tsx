import { Download, House, Search, Settings, Wrench } from 'lucide-react'
import type { EngineId, EngineStatus, Session, ServerMode, AccountUser } from '@/api'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Kbd } from '@/components/ui/kbd'
import { StatusDot } from '@/components/mizar/status-dot'
import { AGENTS, inToolbox, type Page } from '@/navigation'
import { ENGINE_MARKS, RingMark } from '@/icons'
import { enginePhase, enginePhaseDot, enginePhaseLabel } from '@/lib/engine-status'
import { cn } from '@/lib/utils'
import type { SettingsTabId } from '@/lib/settings-window'
import { desktopPlatform, isMac, isWindows } from '@/platform'
import { AccountChip } from './AccountChip'
import { NavItem } from './NavItem'

interface SidebarProps {
  engines: EngineStatus[]
  sessions: Session[]
  page: Page
  serverConnected: boolean
  serverMode: ServerMode
  serverOrigin: string | null
  relayUrl: string | null
  account: AccountUser | null
  updateCount: number
  onOpenUpdates: () => void
  onNavigate: (page: Page) => void
  onOpenCommandPalette: () => void
  openSettings: (tab?: SettingsTabId) => void | Promise<void>
  onRerunOnboarding: () => Promise<void>
}

const ENGINE_LABEL: Record<EngineId, string> = {
  dsh: 'DSH',
  claude: 'Claude Code',
  codex: 'Codex',
  opencode: 'OpenCode',
  grok: 'Grok',
  antigravity: 'Antigravity CLI',
}

function runningCount(sessions: Session[], engine: EngineId): number {
  return sessions.filter(
    (session) => session.key.startsWith(`${engine}:`) && session.running && session.origin === null,
  ).length
}

/** Lamp label follows `engaged`: bridged is「已连接」, otherwise「未连接」. */
function engineLamp(
  status: EngineStatus | undefined,
  engine: EngineId,
): { state: 'on' | 'off' | 'absent'; label: string } {
  // `assumeInstalled`: the sidebar must not flash「本机未安装」before the
  // snapshot lands.
  const phase = enginePhase(status, true)
  return { state: enginePhaseDot(phase), label: enginePhaseLabel(phase, engine) }
}

function agentEngineActive(page: Page, engine: EngineId): boolean {
  return page.kind === 'agent' && page.engine === engine
}

function modKbd(): string {
  return isMac() ? '⌘K' : 'Ctrl K'
}

export function Sidebar({
  engines,
  sessions,
  page,
  serverConnected,
  serverMode,
  serverOrigin,
  relayUrl,
  account,
  updateCount,
  onOpenUpdates,
  onNavigate,
  onOpenCommandPalette,
  openSettings,
  onRerunOnboarding,
}: SidebarProps) {
  const topDrag = isMac() || isWindows() ? { 'data-tauri-drag-region': true as const } : {}
  const showBrand = isWindows() || desktopPlatform() === 'linux'

  return (
    <aside className="flex h-full w-64 shrink-0 flex-col border-r border-sidebar-border bg-sidebar text-sidebar-foreground">
      <div className={cn('flex h-(--header-h) shrink-0 items-center', showBrand && 'px-4')} {...topDrag}>
        {showBrand && (
          <span className="flex items-center gap-2">
            <RingMark size={16} />
            <span className="text-sm font-semibold">AGI Mizar</span>
          </span>
        )}
      </div>

      <div className="flex flex-1 flex-col px-3 pb-3">
        <button
          type="button"
          onClick={onOpenCommandPalette}
          className="mt-1 flex h-8 w-full items-center gap-2 rounded-lg bg-sidebar-foreground/5 px-2.5 text-footnote text-muted-foreground transition-colors duration-120 hover:bg-sidebar-foreground/8"
        >
          <Search className="size-3.5 shrink-0 opacity-70" aria-hidden />
          <span className="min-w-0 flex-1 truncate text-left">搜索或跳转…</span>
          <Kbd>{modKbd()}</Kbd>
        </button>

        <nav className="mt-3 flex flex-col gap-0.5">
          <NavItem
            active={page.kind === 'home'}
            icon={<House />}
            label="主页"
            onClick={() => onNavigate({ kind: 'home' })}
          />
        </nav>

        <p className="mb-1 mt-5 px-2.5 text-xs font-medium text-muted-foreground">Agent</p>
        <nav className="flex flex-col gap-0.5">
          {AGENTS.map(({ engine }) => {
            const status = engines.find((row) => row.engine === engine)
            const lamp = engineLamp(status, engine)
            const running = runningCount(sessions, engine)
            const Mark = ENGINE_MARKS[engine]
            return (
              <NavItem
                key={engine}
                active={agentEngineActive(page, engine)}
                icon={<Mark size={18} />}
                label={ENGINE_LABEL[engine]}
                badge={
                  engine === 'dsh' ? undefined : (
                    <Badge variant="outline" size="sm">
                      实验性
                    </Badge>
                  )
                }
                trailing={
                  <>
                    {running > 0 && (
                      <span className="text-xs tabular-nums text-muted-foreground">{running}</span>
                    )}
                    <StatusDot
                      state={lamp.state}
                      label={lamp.label}
                      pulse={lamp.state === 'on'}
                    />
                  </>
                }
                onClick={() => onNavigate({ kind: 'agent', engine, surface: null })}
              />
            )
          })}
        </nav>

        <p className="mb-1 mt-5 px-2.5 text-xs font-medium text-muted-foreground">工具</p>
        <nav className="flex flex-col gap-0.5">
          <NavItem
            active={inToolbox(page)}
            icon={<Wrench />}
            label="工具箱"
            onClick={() => onNavigate({ kind: 'toolbox' })}
          />
        </nav>

        <div className="flex-1" />

        {updateCount > 0 ? (
          <button
            type="button"
            aria-label={`软件更新，${updateCount} 项可用`}
            title="查看可用软件更新"
            onClick={onOpenUpdates}
            className="mb-2 flex h-9 w-full items-center gap-2 rounded-lg px-2.5 text-sm font-medium text-sidebar-foreground transition-colors hover:bg-sidebar-foreground/7 active:bg-sidebar-foreground/10"
          >
            <Download className="size-4 text-muted-foreground" aria-hidden />
            <span className="flex-1 text-left">软件更新</span>
            <span className="min-w-5 rounded-full bg-destructive px-1.5 py-0.5 text-center text-[11px] font-semibold leading-none tabular-nums text-white">
              {updateCount > 99 ? '99+' : updateCount}
            </span>
          </button>
        ) : null}

        <div className="flex items-center gap-1">
          <div className="min-w-0 flex-1">
            <AccountChip
              account={account}
              serverConnected={serverConnected}
              serverMode={serverMode}
              serverOrigin={serverOrigin}
              relayUrl={relayUrl}
              openSettings={openSettings}
              rerunOnboarding={onRerunOnboarding}
            />
          </div>
          <Button
            variant="ghost"
            size="icon-sm"
            aria-label="打开设置"
            title="设置（⌘,）"
            onClick={() => void openSettings()}
          >
            <Settings className="size-[18px]" aria-hidden />
          </Button>
        </div>
      </div>
    </aside>
  )
}
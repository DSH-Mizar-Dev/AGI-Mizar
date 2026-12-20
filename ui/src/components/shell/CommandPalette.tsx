import { useMemo } from 'react'
import {
  BrainCircuit,
  Check,
  Download,
  House,
  Info,
  MonitorSmartphone,
  Moon,
  MousePointerClick,
  Network,
  Palette,
  Plug,
  RefreshCw,
  Rocket,
  Server,
  ShieldCheck,
  Sun,
  SunMoon,
  UserRound,
  Wrench,
  type LucideIcon,
} from 'lucide-react'
import { toast } from 'sonner'
import type { DshPluginView, EngineId, ServerMode, Session, ToolView } from '@/api'
import {
  CommandDialog,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
  CommandShortcut,
} from '@/components/ui/command'
import { ClaudeMark, CodexMark, DshMark } from '@/icons'
import { failureMessage } from '@/lib/utils'
import { SETTINGS_TABS, type SettingsTabId } from '@/lib/settings-window'
import type { AgentSurface, Page } from '@/navigation'
import { isMac } from '@/platform'
import type { ThemePreference } from '@/theme'
import { THEMES } from '@/theme'

interface CommandPaletteProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  page: Page
  setPage: (page: Page) => void
  openSettings: (tab?: SettingsTabId) => void | Promise<void>
  sessions: Session[]
  tools: ToolView[]
  theme: ThemePreference
  chooseTheme: (theme: ThemePreference) => void | Promise<void>
  serverMode: ServerMode
  dshPlugin: DshPluginView
  refreshState: () => Promise<void>
  engineRescan: () => Promise<void>
  reconnectDsh: () => Promise<void>
  dshPluginCheck: () => Promise<DshPluginView>
  onFocusSession: (sessionKey: string) => void
}

const SETTINGS_ICONS: Record<SettingsTabId, LucideIcon> = {
  account: UserRound,
  server: Server,
  devices: MonitorSmartphone,
  approval: BrainCircuit,
  appearance: Palette,
  startup: Rocket,
  privacy: ShieldCheck,
  about: Info,
}

const THEME_ICONS: Record<ThemePreference, LucideIcon> = {
  system: SunMoon,
  light: Sun,
  dark: Moon,
}

const ENGINE_NAME: Record<EngineId, string> = {
  dsh: 'DSH',
  claude: 'Claude Code',
  codex: 'Codex',
  opencode: 'OpenCode',
  grok: 'Grok',
  antigravity: 'Antigravity CLI',
}

function modShortcut(digit: string): string {
  return isMac() ? `⌘${digit}` : `Ctrl+${digit}`
}

function sessionEngine(key: string): EngineId {
  const end = key.indexOf(':')
  return (end > 0 ? key.slice(0, end) : 'dsh') as EngineId
}

function sessionDestination(session: Session): { engine: EngineId; surface: AgentSurface | null } {
  const engine = sessionEngine(session.key)
  if (engine === 'dsh') return { engine, surface: null }
  const isGui = session.source === `${engine}_desktop`
  return { engine, surface: isGui ? 'gui' : 'cli' }
}

function relative(at: number): string {
  const minutes = Math.round((Date.now() - at) / 60_000)
  if (minutes < 1) return '刚刚'
  if (minutes < 60) return `${minutes} 分钟前`
  const hours = Math.round(minutes / 60)
  if (hours < 24) return `${hours} 小时前`
  return new Date(at).toLocaleDateString('zh-CN')
}

function cwdTail(cwd: string | null): string {
  if (!cwd) return '—'
  const parts = cwd.split(/[/\\]/).filter(Boolean)
  return parts.at(-1) ?? cwd
}

function toolIcon(id: string): LucideIcon {
  if (id === 'interconnect') return Network
  if (id === 'computer-use') return MousePointerClick
  return Wrench
}

function EngineIcon({ engine, className }: { engine: EngineId; className?: string }) {
  if (engine === 'dsh') return <DshMark size={16} className={className} />
  if (engine === 'claude') return <ClaudeMark size={16} className={className} />
  return <CodexMark size={16} className={className} />
}

export function CommandPalette({
  open,
  onOpenChange,
  setPage,
  openSettings,
  sessions,
  tools,
  theme,
  chooseTheme,
  serverMode,
  dshPlugin,
  refreshState,
  engineRescan,
  reconnectDsh,
  dshPluginCheck,
  onFocusSession,
}: CommandPaletteProps) {
  const settingsTabs = useMemo(
    () =>
      SETTINGS_TABS.filter(
        (tab) => serverMode !== 'selfHosted' || (tab.id !== 'account' && tab.id !== 'privacy'),
      ),
    [serverMode],
  )

  const recentSessions = useMemo(
    () =>
      [...sessions]
        .filter((session) => session.origin === null)
        .sort((a, b) => b.updated_at - a.updated_at)
        .slice(0, 20),
    [sessions],
  )

  function runAndClose(action: () => void | Promise<void>) {
    void (async () => {
      try {
        await action()
        onOpenChange(false)
      } catch (error) {
        toast.error(failureMessage(error, '没有成功'))
      }
    })()
  }

  function goAgent(engine: EngineId, surface: AgentSurface | null, focusSession?: string) {
    setPage({ kind: 'agent', engine, surface })
    if (focusSession) onFocusSession(focusSession)
    onOpenChange(false)
  }

  return (
    <CommandDialog open={open} onOpenChange={onOpenChange} className="max-w-[560px] rounded-2xl p-0 overflow-hidden">
      <CommandInput placeholder="搜索页面、会话或操作…" />
      <CommandList>
        <CommandEmpty>没有匹配的结果</CommandEmpty>

        <CommandGroup heading="跳转">
          <CommandItem value="主页 home" onSelect={() => runAndClose(() => setPage({ kind: 'home' }))}>
            <House aria-hidden />
            主页
            <CommandShortcut>{modShortcut('1')}</CommandShortcut>
          </CommandItem>
          <CommandItem value="DSH agent dsh" onSelect={() => runAndClose(() => goAgent('dsh', null))}>
            <DshMark size={16} aria-hidden />
            DSH
            <CommandShortcut>{modShortcut('2')}</CommandShortcut>
          </CommandItem>
          <CommandItem
            value="Claude Code GUI claude gui"
            onSelect={() => runAndClose(() => goAgent('claude', 'gui'))}
          >
            <ClaudeMark size={16} aria-hidden />
            Claude Code · GUI
          </CommandItem>
          <CommandItem
            value="Claude Code CLI claude cli"
            onSelect={() => runAndClose(() => goAgent('claude', 'cli'))}
          >
            <ClaudeMark size={16} aria-hidden />
            Claude Code · CLI
            <CommandShortcut>{modShortcut('3')}</CommandShortcut>
          </CommandItem>
          <CommandItem value="Codex GUI codex gui" onSelect={() => runAndClose(() => goAgent('codex', 'gui'))}>
            <CodexMark size={16} aria-hidden />
            Codex · GUI
          </CommandItem>
          <CommandItem
            value="Codex CLI codex cli"
            onSelect={() => runAndClose(() => goAgent('codex', 'cli'))}
          >
            <CodexMark size={16} aria-hidden />
            Codex · CLI
            <CommandShortcut>{modShortcut('4')}</CommandShortcut>
          </CommandItem>
          <CommandItem value="工具箱 toolbox" onSelect={() => runAndClose(() => setPage({ kind: 'toolbox' }))}>
            <Wrench aria-hidden />
            工具箱
            <CommandShortcut>{modShortcut('5')}</CommandShortcut>
          </CommandItem>
          {tools.map((tool) => {
            const Icon = toolIcon(tool.id)
            return (
              <CommandItem
                key={tool.id}
                value={`${tool.name} ${tool.id} ${tool.summary}`}
                onSelect={() => runAndClose(() => setPage({ kind: 'tool', id: tool.id }))}
              >
                <Icon aria-hidden />
                {tool.name}
              </CommandItem>
            )
          })}
        </CommandGroup>

        <CommandGroup heading="设置">
          {settingsTabs.map((tab) => {
            const Icon = SETTINGS_ICONS[tab.id]
            return (
              <CommandItem
                key={tab.id}
                value={`设置：${tab.label} settings ${tab.id}`}
                onSelect={() => runAndClose(() => openSettings(tab.id))}
              >
                <Icon aria-hidden />
                设置：{tab.label}
              </CommandItem>
            )
          })}
        </CommandGroup>

        <CommandGroup heading="最近会话">
          {recentSessions.map((session) => {
            const engine = sessionEngine(session.key)
            const title = session.title?.trim() || '未命名会话'
            const meta = `${ENGINE_NAME[engine]} · ${cwdTail(session.cwd)} · ${relative(session.updated_at)}`
            const search = `${title} ${session.cwd ?? ''} ${session.model ?? ''} ${engine}`
            return (
              <CommandItem
                key={session.key}
                value={`${search} ${meta}`}
                onSelect={() => {
                  const dest = sessionDestination(session)
                  runAndClose(() => goAgent(dest.engine, dest.surface, session.key))
                }}
              >
                <EngineIcon engine={engine} />
                <span className="min-w-0 flex-1 truncate">{title}</span>
                <span className="text-xs text-muted-foreground">{meta}</span>
              </CommandItem>
            )
          })}
        </CommandGroup>

        <CommandGroup heading="操作">
          <CommandItem
            value="重新检测已安装的 Agent engine rescan"
            onSelect={() =>
              runAndClose(async () => {
                await engineRescan()
                await refreshState()
                toast.success('已重新检测')
              })
            }
          >
            <RefreshCw aria-hidden />
            重新检测已安装的 Agent
          </CommandItem>
          <CommandItem
            value="重新连接 DSH reconnect"
            onSelect={() =>
              runAndClose(async () => {
                await reconnectDsh()
                await refreshState()
                toast.success('已重新检查连接')
              })
            }
          >
            <Plug aria-hidden />
            重新连接 DSH
          </CommandItem>
          <CommandItem
            value="检查 DSH 插件更新 dsh plugin"
            onSelect={() =>
              runAndClose(async () => {
                const plugin = await dshPluginCheck()
                const latest = plugin.latest ?? dshPlugin.latest
                if (latest && plugin.installed && plugin.installed !== latest) {
                  toast.success(`dsh-mizar 有新版本 ${latest}`)
                } else if (latest && plugin.installed === latest) {
                  toast.success('dsh-mizar 已是最新')
                } else if (latest) {
                  toast.success(`dsh-mizar 有新版本 ${latest}`)
                } else {
                  toast.success('dsh-mizar 已是最新')
                }
              })
            }
          >
            <Download aria-hidden />
            检查 DSH 插件更新
          </CommandItem>
        </CommandGroup>

        <CommandGroup heading="外观">
          {THEMES.map((item) => {
            const Icon = THEME_ICONS[item.value]
            const selected = theme === item.value
            return (
              <CommandItem
                key={item.value}
                value={`外观：${item.label} theme ${item.value}`}
                onSelect={() => runAndClose(() => chooseTheme(item.value))}
              >
                <Icon aria-hidden />
                外观：{item.label}
                {selected ? <Check className="ml-auto size-4" aria-hidden /> : null}
              </CommandItem>
            )
          })}
        </CommandGroup>
      </CommandList>
    </CommandDialog>
  )
}
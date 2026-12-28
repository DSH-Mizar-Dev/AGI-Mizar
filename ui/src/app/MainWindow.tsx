import { useCallback, useEffect, useState } from 'react'
import { motion } from 'motion/react'
import type { DatasetState, DshPluginView, EngineId, ServerView } from '@/api'
import { SoftwareUpdateDialog } from '@/components/SoftwareUpdateDialog'
import { CommandPalette } from '@/components/shell/CommandPalette'
import { ConnectionBanner } from '@/components/shell/ConnectionBanner'
import { Providers } from '@/components/shell/Providers'
import { Sidebar } from '@/components/shell/Sidebar'
import { WindowControls } from '@/components/shell/WindowControls'
import { WindowResizeHandles } from '@/components/shell/WindowResizeHandles'
import { useAccount } from '@/hooks/use-account'
import { useHotkeys } from '@/hooks/use-hotkeys'
import { useKernelState } from '@/hooks/use-kernel-state'
import { useRelayStatus } from '@/hooks/use-relay-status'
import { useSoftwareUpdates } from '@/hooks/use-software-updates'
import { useTheme } from '@/hooks/use-theme'
import { useTools } from '@/hooks/use-tools'
import { useUsage } from '@/hooks/use-usage'
import { kernel } from '@/lib/kernel'
import { PAGE_ENTER } from '@/lib/motion'
import { openSettings } from '@/lib/settings-window'
import { onAnnouncement } from '@/lib/window-bus'
import type { AgentSurface, Page } from '@/navigation'
import { Onboarding } from '@/pages/onboarding/Onboarding'
import { AgentPage } from '@/pages/agent/AgentPage'
import { HomePage } from '@/pages/home/HomePage'
import { ToolSettingsPage } from '@/pages/toolbox/ToolSettingsPage'
import { ToolboxPage } from '@/pages/toolbox/ToolboxPage'
import { platformOf } from '@/platform'

type HostEngine = 'claude' | 'codex'

const SURFACE_KEY = 'agi-mizar.agent-surface'

function loadSurfaceMemory(): Record<HostEngine, AgentSurface> {
  const fallback: Record<HostEngine, AgentSurface> = { claude: 'gui', codex: 'gui' }
  try {
    const raw = localStorage.getItem(SURFACE_KEY)
    if (!raw) return fallback
    const parsed = JSON.parse(raw) as { claude?: unknown; codex?: unknown }
    const pick = (value: unknown): AgentSurface => (value === 'cli' || value === 'gui' ? value : 'gui')
    return { claude: pick(parsed.claude), codex: pick(parsed.codex) }
  } catch {
    return fallback
  }
}

function storeSurfaceMemory(memory: Record<HostEngine, AgentSurface>) {
  try {
    localStorage.setItem(SURFACE_KEY, JSON.stringify(memory))
  } catch {
    // Private mode can refuse storage; the in-memory choice still holds.
  }
}

const EMPTY_DATASET: DatasetState = {
  enabled: false,
  policyVersion: 0,
  since: null,
  excludedProjects: [],
}

const OFFICIAL_SERVER: ServerView = {
  mode: 'official',
  origin: '',
  hasPin: false,
  pinRequired: null,
}

const EMPTY_PLUGIN: DshPluginView = {
  installed: null,
  latest: null,
  minimum: '',
  updateAvailable: false,
  profile: '',
  cli: false,
  error: null,
  lastChecked: null,
}

function isHostEngine(engine: EngineId): engine is HostEngine {
  return engine === 'claude' || engine === 'codex'
}

function pageKey(page: Page): string {
  if (page.kind === 'agent') return `agent:${page.engine}`
  if (page.kind === 'tool') return `tool:${page.id}`
  return page.kind
}

/**
 * The main window: sidebar, the current page, the command palette, and the
 * plugin prompt. Kernel access stays on the shared hooks.
 */
export function MainWindow() {
  const { snapshot, setSnapshot, banner, setBanner, refreshState } = useKernelState()
  const softwareUpdates = useSoftwareUpdates(snapshot, setSnapshot)
  const { serverConnected, relayUrl, readRelayStatus } = useRelayStatus()
  const {
    account,
    accountBusy,
    accountError,
    refreshAccount,
    login,
    githubStart,
    githubExchange,
    appleStart,
    appleExchange,
  } = useAccount({ refreshState })
  const { theme, chooseTheme } = useTheme()
  const { toolBusy, toolReports, toggleTool, openPermissionPane, recheckTool } = useTools({
    setSnapshot,
    setBanner,
  })
  const [page, setPage] = useState<Page>({ kind: 'home' })
  const [surfaceMemory, setSurfaceMemory] = useState<Record<HostEngine, AgentSurface>>(loadSurfaceMemory)
  const [paletteOpen, setPaletteOpen] = useState(false)
  const [focusSession, setFocusSession] = useState<string | undefined>(undefined)

  const sessionCounts = (snapshot?.engines ?? [])
    .map((engine) => `${engine.engine}:${engine.sessions}`)
    .join(',')
  const { usage, usageLoading, usageError } = useUsage(page.kind === 'home', sessionCounts)

  const applyPage = useCallback((next: Page) => {
    setFocusSession(undefined)
    if (next.kind === 'agent' && isHostEngine(next.engine)) {
      const engine = next.engine
      // A named surface is a choice (the segmented control, or a palette
      // entry). No surface means "open what was open last time".
      const surface = next.surface ?? surfaceMemory[engine]
      if (next.surface && surfaceMemory[engine] !== next.surface) {
        const updated = { ...surfaceMemory, [engine]: next.surface }
        setSurfaceMemory(updated)
        storeSurfaceMemory(updated)
      }
      setPage({ kind: 'agent', engine, surface })
      return
    }
    setPage(next)
  }, [surfaceMemory])

  const openAgent = useCallback(
    (engine: EngineId) => {
      applyPage({
        kind: 'agent',
        engine,
        surface: isHostEngine(engine) ? surfaceMemory[engine] : null,
      })
    },
    [applyPage, surfaceMemory],
  )

  const guiding = snapshot !== null && snapshot.onboarding?.done === false
  useHotkeys(
    guiding
      ? {}
      : {
          'mod+K': () => setPaletteOpen((open) => !open),
          'mod+,': () => void openSettings(),
          'mod+1': () => applyPage({ kind: 'home' }),
          'mod+2': () => openAgent('dsh'),
          'mod+3': () => openAgent('claude'),
          'mod+4': () => openAgent('codex'),
          'mod+5': () => applyPage({ kind: 'toolbox' }),
        },
  )

  useEffect(() => {
    const onNavigate = (event: Event) => {
      const detail = (event as CustomEvent<unknown>).detail
      if (detail === 'home') {
        applyPage({ kind: 'home' })
        return
      }
      if (typeof detail !== 'object' || detail === null) return
      const { kind, engine } = detail as { kind?: unknown; engine?: unknown }
      if (kind !== 'agent') return
      if (engine === 'dsh' || engine === 'claude' || engine === 'codex') openAgent(engine)
    }
    window.addEventListener('mizar:navigate', onNavigate)
    return () => window.removeEventListener('mizar:navigate', onNavigate)
  }, [applyPage, openAgent])

  useEffect(() => {
    return onAnnouncement((message) => {
      if (message.type === 'account') void refreshAccount()
      if (message.type === 'server') {
        void refreshState()
        void readRelayStatus()
      }
      if (message.type === 'state') void refreshState()
    })
  }, [refreshAccount, refreshState, readRelayStatus])

  const reconnect = useCallback(
    async (_engine: EngineId) => {
      try {
        await refreshState()
        setBanner(null)
      } catch (error) {
        setBanner(error instanceof Error ? error.message : '内核没有应答')
      }
    },
    [refreshState, setBanner],
  )

  const rerunOnboarding = useCallback(async () => {
    await kernel.send({ op: 'onboarding_reset' })
    await refreshState()
    applyPage({ kind: 'home' })
  }, [applyPage, refreshState])

  const finishOnboarding = useCallback(async () => {
    await refreshState()
    applyPage({ kind: 'home' })
  }, [applyPage, refreshState])

  const engineRescan = useCallback(async () => {
    await kernel.send({ op: 'engine_rescan' })
  }, [])

  const reconnectDsh = useCallback(async () => {
    await kernel.send({ op: 'reconnect', engine: 'dsh' })
  }, [])

  const dshPluginCheck = useCallback(async () => {
    const plugin = await kernel.send<DshPluginView>({ op: 'dsh_plugin_check' })
    setSnapshot((current) => (current === null ? current : { ...current, dshPlugin: plugin }))
    return plugin
  }, [setSnapshot])

  const serverView = snapshot?.server ?? OFFICIAL_SERVER
  const platform = platformOf(snapshot?.platform)
  const selfHosted = serverView.mode === 'selfHosted'
  const serverOrigin = selfHosted ? (relayUrl ?? serverView.origin) : null

  let body
  if (snapshot !== null && snapshot.onboarding?.done === false) {
    body = (
      <Onboarding
        kernel={kernel}
        account={account}
        serverConnected={serverConnected}
        serverInfo={serverView}
        engines={snapshot.engines}
        model={snapshot.model ?? null}
        dataset={snapshot.dataset ?? EMPTY_DATASET}
        platform={platform}
        accountBusy={accountBusy}
        accountError={accountError}
        onLogin={login}
        onGithubStart={githubStart}
        onGithubExchange={githubExchange}
        onAppleStart={appleStart}
        onAppleExchange={appleExchange}
        onRefreshState={refreshState}
        onFinished={finishOnboarding}
      />
    )
  } else {
    const tool = page.kind === 'tool' ? (snapshot?.tools ?? []).find((entry) => entry.id === page.id) ?? null : null
    body = (
      <div className="flex h-full min-h-0 w-full overflow-hidden text-foreground">
        <WindowResizeHandles />
        <WindowControls />
        <div className="flex h-full min-h-0 min-w-0 flex-1">
          <Sidebar
            engines={snapshot?.engines ?? []}
            sessions={snapshot?.sessions ?? []}
            page={page}
            serverConnected={serverConnected}
            serverMode={serverView.mode}
            serverOrigin={serverOrigin}
            relayUrl={relayUrl}
            account={account}
            updateCount={softwareUpdates.availableCount}
            onOpenUpdates={softwareUpdates.openDialog}
            onNavigate={applyPage}
            onOpenCommandPalette={() => setPaletteOpen(true)}
            openSettings={openSettings}
            onRerunOnboarding={rerunOnboarding}
          />
          <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-background">
            <ConnectionBanner banner={banner} refreshState={refreshState} />
            <motion.div
              key={pageKey(page)}
              className="flex min-h-0 min-w-0 flex-1 flex-col"
              initial={{ opacity: 0, y: 6 }}
              animate={{ opacity: 1, y: 0 }}
              transition={PAGE_ENTER}
            >
              {page.kind === 'home' ? (
                <HomePage
                  overview={usage}
                  loading={usageLoading}
                  error={usageError}
                  engines={snapshot?.engines ?? []}
                  sessions={snapshot?.sessions ?? []}
                  devices={snapshot?.devices ?? []}
                  serverConnected={serverConnected}
                  serverMode={serverView.mode}
                  relayUrl={relayUrl}
                  onOpenAgent={openAgent}
                  onOpenSettings={(tab) => void openSettings(tab)}
                />
              ) : null}
              {page.kind === 'agent' ? (
                <AgentPage
                  engine={page.engine}
                  surface={page.surface}
                  status={snapshot?.engines.find((entry) => entry.engine === page.engine)}
                  kernel={kernel}
                  plugin={snapshot?.dshPlugin ?? null}
                  sessions={snapshot?.sessions ?? []}
                  computerUseEnabled={(snapshot?.tools ?? []).some(
                    (tool) => tool.id === 'computer-use' && tool.enabled,
                  )}
                  onReconnect={reconnect}
                  onSurfaceChange={(surface) =>
                    applyPage({ kind: 'agent', engine: page.engine, surface })
                  }
                  focusSession={focusSession}
                  onFocusSessionConsumed={() => setFocusSession(undefined)}
                />
              ) : null}
              {page.kind === 'toolbox' ? (
                <ToolboxPage
                  tools={snapshot?.tools ?? []}
                  busy={toolBusy}
                  reports={toolReports}
                  onOpen={(entry) => applyPage({ kind: 'tool', id: entry.id })}
                  onToggle={(entry, enabled) => void toggleTool(entry, enabled)}
                  onOpenPane={(entry, item) => void openPermissionPane(entry, item)}
                  onRecheck={(entry) => void recheckTool(entry)}
                />
              ) : null}
              {page.kind === 'tool' ? (
                <ToolSettingsPage
                  tool={tool}
                  kernel={kernel}
                  selfHosted={selfHosted}
                  busy={tool !== null && toolBusy === tool.id}
                  onBack={() => applyPage({ kind: 'toolbox' })}
                  onToggle={(enabled) => {
                    if (tool) void toggleTool(tool, enabled)
                  }}
                />
              ) : null}
            </motion.div>
          </main>
        </div>
        {paletteOpen ? (
          <CommandPalette
            open={paletteOpen}
            onOpenChange={setPaletteOpen}
            page={page}
            setPage={applyPage}
            openSettings={openSettings}
            sessions={snapshot?.sessions ?? []}
            tools={snapshot?.tools ?? []}
            theme={theme}
            chooseTheme={chooseTheme}
            serverMode={serverView.mode}
            dshPlugin={snapshot?.dshPlugin ?? EMPTY_PLUGIN}
            refreshState={refreshState}
            engineRescan={engineRescan}
            reconnectDsh={reconnectDsh}
            dshPluginCheck={dshPluginCheck}
            onFocusSession={setFocusSession}
          />
        ) : null}
        <SoftwareUpdateDialog
          open={softwareUpdates.dialogOpen}
          items={softwareUpdates.items}
          snapshot={snapshot}
          checking={softwareUpdates.checking}
          error={softwareUpdates.error}
          setSnapshot={setSnapshot}
          onOpenChange={(open) => {
            if (open) softwareUpdates.openDialog()
            else softwareUpdates.dismissLater()
          }}
          onDismissLater={softwareUpdates.dismissLater}
          onSkipVersions={softwareUpdates.skipVersions}
          onRecheck={softwareUpdates.recheckAll}
        />
      </div>
    )
  }

  return <Providers>{body}</Providers>
}

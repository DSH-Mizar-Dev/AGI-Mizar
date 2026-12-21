import { useCallback, useEffect, useMemo, useState } from 'react'
import { motion } from 'motion/react'
import {
  BrainCircuit,
  Info,
  MonitorSmartphone,
  Palette,
  Rocket,
  Server,
  ShieldCheck,
  UserRound,
} from 'lucide-react'
import type { DatasetState, ServerView } from '@/api'
import { ScrollArea } from '@/components/ui/scroll-area'
import { useAccount } from '@/hooks/use-account'
import { useKernelState } from '@/hooks/use-kernel-state'
import { useOnlineDesktops } from '@/hooks/use-online-desktops'
import { useRelayStatus } from '@/hooks/use-relay-status'
import { useTheme } from '@/hooks/use-theme'
import { PAGE_ENTER } from '@/lib/motion'
import { SETTINGS_TABS, type SettingsTabId } from '@/lib/settings-window'
import { onAnnouncement } from '@/lib/window-bus'
import { isMac, platformOf } from '@/platform'
import { cn } from '@/lib/utils'
import { AboutTab } from '@/pages/settings/AboutTab'
import { AccountTab } from '@/pages/settings/AccountTab'
import { AppearanceTab } from '@/pages/settings/AppearanceTab'
import { ApprovalModelTab } from '@/pages/settings/ApprovalModelTab'
import { DevicesTab } from '@/pages/settings/DevicesTab'
import { PrivacyTab } from '@/pages/settings/PrivacyTab'
import { ServerTab } from '@/pages/settings/ServerTab'
import { StartupTab } from '@/pages/settings/StartupTab'

const TAB_KEY = 'agi-mizar.settings.tab'

const TAB_ICONS = {
  account: UserRound,
  server: Server,
  devices: MonitorSmartphone,
  approval: BrainCircuit,
  appearance: Palette,
  startup: Rocket,
  privacy: ShieldCheck,
  about: Info,
} as const

/** Official until the snapshot says otherwise — the same stand-in the main window uses. */
const OFFICIAL_SERVER: ServerView = {
  mode: 'official',
  origin: '',
  hasPin: false,
  pinRequired: null,
}

const EMPTY_DATASET: DatasetState = {
  enabled: false,
  policyVersion: 0,
  since: null,
  excludedProjects: [],
}

/**
 * The settings window.
 *
 * Tab choice is the URL, then the last choice this machine stored, then the
 * same default the old page used. Kernel polling stays in the shared hooks.
 */
export function SettingsWindow() {
  const { snapshot, refreshState } = useKernelState()
  const { serverConnected, readRelayStatus } = useRelayStatus()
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
    logout,
    removeDevice,
  } = useAccount({ refreshState })
  const { theme, chooseTheme } = useTheme()

  const server = snapshot?.server ?? OFFICIAL_SERVER
  const selfHosted = server.mode === 'selfHosted'
  const tabs = useMemo(
    () =>
      SETTINGS_TABS.filter(
        (item) => !selfHosted || (item.id !== 'account' && item.id !== 'privacy'),
      ),
    [selfHosted],
  )
  const [tab, setTab] = useState<SettingsTabId>(() => preferredTab(selfHosted))
  const onlineDesktops = useOnlineDesktops(tab === 'devices' && account !== null)

  // Remote theme messages are applied inside `useTheme` (paint only, no
  // `set_theme`, no echo). This window refreshes the account when another
  // window signs in or out.
  useEffect(() => {
    return onAnnouncement((message) => {
      if (message.type === 'account') void refreshAccount()
    })
  }, [refreshAccount])

  useEffect(() => {
    if (!tabs.some((item) => item.id === tab)) {
      setTab('server')
      writeTab('server')
    }
  }, [tabs, tab])

  const selectTab = useCallback((next: SettingsTabId) => {
    setTab(next)
    writeTab(next)
  }, [])

  useEffect(() => {
    const onTab = (event: Event) => {
      const detail = (event as CustomEvent<unknown>).detail
      if (typeof detail !== 'string' || !isSettingsTab(detail)) return
      if (!tabs.some((item) => item.id === detail)) return
      selectTab(detail)
    }
    window.addEventListener('mizar:settings-tab', onTab)
    return () => window.removeEventListener('mizar:settings-tab', onTab)
  }, [selectTab, tabs])

  const onServerChanged = useCallback(async () => {
    await refreshState()
    await readRelayStatus()
  }, [readRelayStatus, refreshState])

  const label = SETTINGS_TABS.find((item) => item.id === tab)?.label ?? '设置'
  const drag = isMac() ? { 'data-tauri-drag-region': 'deep' as const } : {}
  const dataset = snapshot?.dataset ?? EMPTY_DATASET

  return (
    <div className="flex h-full flex-col bg-background">
      {isMac() ? (
        <div
          {...drag}
          className="flex h-(--header-h) shrink-0 items-center justify-center text-footnote font-semibold"
        >
          {label}
        </div>
      ) : null}
      <nav
        {...drag}
        role="tablist"
        aria-label="设置分类"
        className="flex h-[68px] shrink-0 items-center justify-center gap-1 overflow-x-auto border-b px-4"
      >
        {tabs.map((item) => {
          const selected = item.id === tab
          const Icon = TAB_ICONS[item.id]
          return (
            <button
              key={item.id}
              id={`settings-tab-${item.id}`}
              type="button"
              role="tab"
              aria-selected={selected}
              aria-controls={`settings-panel-${item.id}`}
              onClick={() => selectTab(item.id)}
              className={cn(
                'flex h-14 min-w-[76px] shrink-0 flex-col items-center justify-center gap-1 rounded-lg px-1.5 text-xs outline-none focus-visible:ring-2 focus-visible:ring-ring',
                selected
                  ? 'bg-accent text-foreground'
                  : 'text-muted-foreground hover:bg-accent/60 hover:text-foreground',
              )}
            >
              <Icon
                size={22}
                strokeWidth={1.75}
                aria-hidden
                className={selected ? 'text-primary' : undefined}
              />
              <span className="whitespace-nowrap">{item.label}</span>
            </button>
          )
        })}
      </nav>
      <ScrollArea className="min-h-0 flex-1">
        <motion.div
          key={tab}
          id={`settings-panel-${tab}`}
          role="tabpanel"
          aria-labelledby={`settings-tab-${tab}`}
          initial={{ opacity: 0, y: 4 }}
          animate={{ opacity: 1, y: 0 }}
          transition={PAGE_ENTER}
          className="mx-auto flex w-full max-w-[600px] flex-col gap-6 px-6 py-6"
        >
          {tab === 'account' ? (
            <AccountTab
              account={account}
              serverConnected={serverConnected}
              busy={accountBusy}
              error={accountError}
              onLogin={login}
              onLogout={logout}
              onGithubStart={githubStart}
              onGithubExchange={githubExchange}
              onAppleStart={appleStart}
              onAppleExchange={appleExchange}
            />
          ) : null}
          {tab === 'server' ? <ServerTab server={server} onChanged={onServerChanged} /> : null}
          {tab === 'devices' ? (
            <DevicesTab
              selfHosted={selfHosted}
              account={account}
              devices={snapshot?.devices ?? []}
              running={(snapshot?.sessions ?? []).some((session) => session.running)}
              serverConnected={serverConnected}
              onlineDesktops={onlineDesktops}
              onRemoveDevice={removeDevice}
            />
          ) : null}
          {tab === 'approval' ? (
            <ApprovalModelTab model={snapshot?.model ?? null} narrator={snapshot?.narrator ?? null} />
          ) : null}
          {tab === 'appearance' ? <AppearanceTab theme={theme} onThemeChange={chooseTheme} /> : null}
          {tab === 'startup' ? <StartupTab platform={platformOf(snapshot?.platform)} /> : null}
          {tab === 'privacy' ? <PrivacyTab dataset={dataset} /> : null}
          {tab === 'about' ? <AboutTab version={snapshot?.version ?? ''} /> : null}
        </motion.div>
      </ScrollArea>
    </div>
  )
}

function isSettingsTab(value: string): value is SettingsTabId {
  return SETTINGS_TABS.some((item) => item.id === value)
}

/** URL `?tab=` (legal and visible) wins, then the stored choice, then the old default. */
function preferredTab(selfHosted: boolean): SettingsTabId {
  const allowed = new Set(
    SETTINGS_TABS.filter(
      (item) => !selfHosted || (item.id !== 'account' && item.id !== 'privacy'),
    ).map((item) => item.id),
  )
  const fromUrl = new URLSearchParams(window.location.search).get('tab')
  if (fromUrl !== null && isSettingsTab(fromUrl) && allowed.has(fromUrl)) return fromUrl
  const stored = readTab()
  if (stored !== null && allowed.has(stored)) return stored
  return selfHosted ? 'server' : 'account'
}

function readTab(): SettingsTabId | null {
  try {
    const stored = localStorage.getItem(TAB_KEY)
    return stored !== null && isSettingsTab(stored) ? stored : null
  } catch {
    return null
  }
}

function writeTab(id: SettingsTabId) {
  try {
    localStorage.setItem(TAB_KEY, id)
  } catch {
    // The choice still applies for this visit; the next one falls back.
  }
}

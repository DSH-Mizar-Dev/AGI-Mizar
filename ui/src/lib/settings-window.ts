import { settingsWindowOpen, shellAvailable } from '../shell'

/** The settings window's tabs, in toolbar order. Ids match the Rust side. */
export const SETTINGS_TABS = [
  { id: 'account', label: '账户' },
  { id: 'server', label: '服务器' },
  { id: 'devices', label: '设备与连接' },
  { id: 'approval', label: '叙事与审批模型' },
  { id: 'appearance', label: '外观' },
  { id: 'startup', label: '启动与窗口' },
  { id: 'privacy', label: '数据与隐私' },
  { id: 'about', label: '关于' },
] as const

export type SettingsTabId = (typeof SETTINGS_TABS)[number]['id']

/**
 * Open settings. In the desktop app that is its own window; in a plain browser
 * (the Linux web UI) it is a second tab on the same origin, which the cookie
 * already authorises.
 */
export async function openSettings(tab?: SettingsTabId): Promise<void> {
  if (shellAvailable()) {
    await settingsWindowOpen(tab ?? null)
    return
  }
  const url = new URL(window.location.href)
  url.search = ''
  url.searchParams.set('window', 'settings')
  if (tab) url.searchParams.set('tab', tab)
  window.open(url.toString(), 'agi-mizar-settings', 'popup,width=720,height=640')
}

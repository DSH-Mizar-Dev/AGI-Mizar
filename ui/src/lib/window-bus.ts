import type { AccentPreference, ThemePreference } from '../theme'

/** What one window tells the others after it changed something they show. */
export type WindowMessage =
  | { type: 'theme'; theme: ThemePreference }
  | { type: 'accent'; accent: AccentPreference }
  | { type: 'account' }
  | { type: 'server' }
  | { type: 'state' }

// The main window and the settings window load the same kernel origin, so one
// channel reaches both. A window never hears its own messages.
const channel = typeof BroadcastChannel === 'undefined' ? null : new BroadcastChannel('agi-mizar')

/** Tell the other windows. */
export function announce(message: WindowMessage): void {
  channel?.postMessage(message)
}

/** Listen to the other windows; returns the way to stop. */
export function onAnnouncement(listener: (message: WindowMessage) => void): () => void {
  if (!channel) return () => {}
  const handle = (event: MessageEvent<WindowMessage>) => listener(event.data)
  channel.addEventListener('message', handle)
  return () => channel.removeEventListener('message', handle)
}

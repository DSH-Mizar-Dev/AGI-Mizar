/**
 * The window's appearance.
 *
 * `system` is the default and the only one that reacts to macOS changing while
 * the app is open; the two explicit choices exist because a person can prefer
 * one at night and the system may be set to the other.
 */

export type ThemePreference = 'system' | 'light' | 'dark'
export type AccentPreference = 'mizar' | 'indigo' | 'emerald' | 'coral' | 'graphite'

/** The appearances a person can pick, in the order the picker lists them. */
export const THEMES: { value: ThemePreference; label: string }[] = [
  { value: 'system', label: '跟随系统' },
  { value: 'light', label: '浅色' },
  { value: 'dark', label: '深色' },
]

export const ACCENTS: AccentPreference[] = ['mizar', 'indigo', 'emerald', 'coral', 'graphite']

const STORAGE_KEY = 'agi-mizar.theme'
const ACCENT_STORAGE_KEY = 'agi-mizar.accent'
const DARK_QUERY = '(prefers-color-scheme: dark)'
const RETIRED = 'oled'
const ACCENT_VALUES: readonly AccentPreference[] = ACCENTS

/** A stored value, read the way this version understands it: the retired
 * 1-Bit choice was a dark window, so it comes back as dark. */
function known(value: string | null): ThemePreference | null {
  if (value === 'light' || value === 'dark') return value
  if (value === RETIRED) return 'dark'
  return null
}

/** Whether this machine still carries the retired 1-Bit choice somewhere. */
export function hasRetiredTheme(): boolean {
  return (
    localStorage.getItem(STORAGE_KEY) === RETIRED ||
    new URLSearchParams(window.location.search).get('theme') === RETIRED
  )
}

/** What the preference resolves to on this machine right now. */
export function resolvedTheme(preference: ThemePreference): 'light' | 'dark' {
  if (preference !== 'system') return preference
  return window.matchMedia(DARK_QUERY).matches ? 'dark' : 'light'
}

/** Whether the person asked the system to keep motion down. */
function motionAllowed(): boolean {
  return !window.matchMedia('(prefers-reduced-motion: reduce)').matches
}

/**
 * Paint the window for this preference.
 *
 * With `animate`, the change is a cross-fade: the old appearance is snapshotted
 * and dissolved into the new one. Two reasons for that over transitional CSS —
 * the font and the corner radius cannot be tweened at all, and a theme swap that
 * animates only the colours looks like the window is being repainted in the
 * wrong order.
 */
export function applyTheme(preference: ThemePreference, { animate = false } = {}): void {
  const paint = () => {
    const root = document.documentElement
    const resolved = resolvedTheme(preference)
    root.dataset.theme = preference
    root.classList.toggle('dark', resolved === 'dark')
    root.style.colorScheme = resolved
  }

  if (!animate || !motionAllowed()) {
    paint()
    return
  }

  // View Transitions dissolve the old snapshot into the new state, which is the
  // only mechanism here that can move between two different typefaces.
  const withTransition = document as Document & {
    startViewTransition?: (update: () => void) => { finished: Promise<void> }
  }
  if (typeof withTransition.startViewTransition === 'function') {
    withTransition.startViewTransition(paint)
    return
  }

  // Older WebKit: fade the colours, and accept that the font snaps. The class is
  // removed afterwards so it never slows down hover or focus transitions.
  document.documentElement.dataset.themeFade = ''
  paint()
  window.setTimeout(() => delete document.documentElement.dataset.themeFade, 220)
}

/** Read the stored preference; `system` when nothing was chosen. */
export function storedTheme(): ThemePreference {
  const stored = known(localStorage.getItem(STORAGE_KEY))
  if (stored) return stored
  // The kernel appends what it remembered to the window's URL.
  return known(new URLSearchParams(window.location.search).get('theme')) ?? 'system'
}

/** Remember the choice. */
export function storeTheme(preference: ThemePreference): void {
  if (preference === 'system') localStorage.removeItem(STORAGE_KEY)
  else localStorage.setItem(STORAGE_KEY, preference)
}

export function applyAccent(accent: AccentPreference): void {
  document.documentElement.dataset.accent =
    ACCENT_VALUES.includes(accent) ? accent : 'mizar'
}

export function storedAccent(): AccentPreference {
  const stored = localStorage.getItem(ACCENT_STORAGE_KEY)
  if (ACCENT_VALUES.includes(stored as AccentPreference)) {
    return stored as AccentPreference
  }
  const fromUrl = new URLSearchParams(window.location.search).get('accent')
  if (ACCENT_VALUES.includes(fromUrl as AccentPreference)) {
    return fromUrl as AccentPreference
  }
  return 'mizar'
}

export function storeAccent(accent: AccentPreference): void {
  localStorage.setItem(ACCENT_STORAGE_KEY, ACCENT_VALUES.includes(accent) ? accent : 'mizar')
}

/** Call `listener` when the system appearance changes, if it does. */
export function onSystemThemeChange(listener: () => void): () => void {
  const query = window.matchMedia(DARK_QUERY)
  query.addEventListener('change', listener)
  return () => query.removeEventListener('change', listener)
}

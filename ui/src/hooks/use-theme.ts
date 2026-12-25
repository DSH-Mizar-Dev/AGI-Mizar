import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { kernel } from '@/lib/kernel'
import { announce, onAnnouncement } from '@/lib/window-bus'
import { shellAvailable, windowSetTheme } from '@/shell'
import {
  applyTheme,
  applyAccent,
  hasRetiredTheme,
  onSystemThemeChange,
  resolvedTheme,
  storeTheme,
  storeAccent,
  storedAccent,
  storedTheme,
  type AccentPreference,
  type ThemePreference,
} from '@/theme'

export function useTheme(): {
  theme: ThemePreference
  accent: AccentPreference
  resolvedTheme: 'light' | 'dark'
  chooseTheme: (next: ThemePreference) => void
  chooseAccent: (next: AccentPreference) => void
} {
  const [theme, setTheme] = useState<ThemePreference>(() => storedTheme())
  const [accent, setAccent] = useState<AccentPreference>(() => storedAccent())
  const painted = useRef<ThemePreference | null>(null)
  const retiredOnce = useRef(false)

  const resolved = useMemo(() => resolvedTheme(theme), [theme])

  useEffect(() => {
    if (!retiredOnce.current && hasRetiredTheme()) {
      retiredOnce.current = true
      storeTheme('dark')
      void kernel.send({ op: 'set_theme', theme: 'dark' }).catch(() => {})
      if (theme !== 'dark') {
        setTheme('dark')
        return
      }
    }
    const animate = painted.current !== null && painted.current !== theme
    painted.current = theme
    applyTheme(theme, { animate })
    storeTheme(theme)
    if (shellAvailable()) {
      void windowSetTheme(theme === 'system' ? null : theme).catch(() => {})
    }
    if (theme !== 'system') return
    return onSystemThemeChange(() => applyTheme(theme))
  }, [theme])

  useEffect(() => {
    return onAnnouncement((message) => {
      if (message.type === 'theme') setTheme(message.theme)
      if (message.type === 'accent') setAccent(message.accent)
    })
  }, [])

  useEffect(() => {
    applyAccent(accent)
    storeAccent(accent)
  }, [accent])

  useEffect(() => {
    const listener = (event: Event) => {
      const detail = (event as CustomEvent<{ theme?: unknown; accent?: unknown }>).detail
      if (detail?.theme === 'system' || detail?.theme === 'light' || detail?.theme === 'dark') {
        setTheme(detail.theme)
      }
      if (
        detail?.accent === 'mizar' ||
        detail?.accent === 'indigo' ||
        detail?.accent === 'emerald' ||
        detail?.accent === 'coral' ||
        detail?.accent === 'graphite'
      ) {
        setAccent(detail.accent)
      }
    }
    window.addEventListener('mizar:appearance', listener)
    return () => window.removeEventListener('mizar:appearance', listener)
  }, [])

  const chooseTheme = useCallback((next: ThemePreference) => {
    setTheme(next)
    void kernel.send({ op: 'set_theme', theme: next }).catch(() => {})
    announce({ type: 'theme', theme: next })
  }, [])

  const chooseAccent = useCallback((next: AccentPreference) => {
    setAccent(next)
    storeAccent(next)
    applyAccent(next)
    void kernel.send({ op: 'set_accent', accent: next }).catch(() => {})
    announce({ type: 'accent', accent: next })
  }, [])

  return { theme, accent, resolvedTheme: resolved, chooseTheme, chooseAccent }
}
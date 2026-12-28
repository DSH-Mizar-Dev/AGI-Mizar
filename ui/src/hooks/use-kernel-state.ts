import { useCallback, useEffect, useState, type Dispatch, type SetStateAction } from 'react'
import type { ApiEvent, StateSnapshot } from '@/api'
import { kernel } from '@/lib/kernel'
import { applyPlatform } from '@/platform'

export function useKernelState(): {
  snapshot: StateSnapshot | null
  setSnapshot: Dispatch<SetStateAction<StateSnapshot | null>>
  banner: string | null
  setBanner: Dispatch<SetStateAction<string | null>>
  refreshState: () => Promise<void>
} {
  const [snapshot, setSnapshot] = useState<StateSnapshot | null>(null)
  const [banner, setBanner] = useState<string | null>(null)

  const refreshState = useCallback(async () => {
    const next = await kernel.state()
    applyPlatform(next.platform)
    setSnapshot(next)
  }, [])

  useEffect(() => {
    let cancelled = false
    void kernel
      .state()
      .then((next) => {
        if (cancelled) return
        applyPlatform(next.platform)
        setSnapshot(next)
      })
      .catch((error: unknown) => {
        if (!cancelled) setBanner(error instanceof Error ? error.message : '内核没有应答')
      })
    return () => {
      cancelled = true
    }
  }, [])

  useEffect(() => {
    const read = () => {
      void kernel
        .state()
        .then((next) => {
          applyPlatform(next.platform)
          setSnapshot(next)
        })
        .catch(() => {})
    }
    const fast = window.setInterval(read, 5_000)
    const slow = window.setInterval(read, 30_000)
    const settle = window.setTimeout(() => window.clearInterval(fast), 60_000)
    return () => {
      window.clearInterval(fast)
      window.clearInterval(slow)
      window.clearTimeout(settle)
    }
  }, [])

  useEffect(() => {
    return kernel.subscribe(
      (event: ApiEvent) => {
        switch (event.type) {
          case 'engine_status':
            setSnapshot((current) => {
              if (current === null) return current
              const engines = current.engines.filter(
                (entry) => entry.engine !== event.status.engine,
              )
              engines.push(event.status)
              return { ...current, engines }
            })
            return
          case 'model_progress':
            setSnapshot((current) =>
              current === null
                ? current
                : { ...current, model: { ...current.model, download: event.download } },
            )
            return
          case 'model_changed':
            setSnapshot((current) =>
              current === null ? current : { ...current, model: event.model },
            )
            return
          case 'onboarding_changed':
            setSnapshot((current) =>
              current === null ? current : { ...current, onboarding: { done: event.done } },
            )
            return
          case 'dsh_plugin_changed':
            setSnapshot((current) =>
              current === null ? current : { ...current, dshPlugin: event.plugin },
            )
            return
          case 'narrator_prefs_changed':
            setSnapshot((current) =>
              current === null ? current : { ...current, narrator: event.narrator },
            )
            return
          case 'app_update_changed':
            setSnapshot((current) =>
              current === null ? current : { ...current, appUpdate: event.update },
            )
            return
          case 'model_check_changed':
            setSnapshot((current) =>
              current === null ? current : { ...current, modelCheck: event.check },
            )
            return
          case 'skipped_updates_changed':
            setSnapshot((current) =>
              current === null ? current : { ...current, skippedUpdates: event.skipped },
            )
            return
          default:
            return
        }
      },
      () => setBanner('与内核的连接已断开'),
    )
  }, [])

  return { snapshot, setSnapshot, banner, setBanner, refreshState }
}
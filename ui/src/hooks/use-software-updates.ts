import { useCallback, useEffect, useMemo, useState } from 'react'
import type { Dispatch, SetStateAction } from 'react'
import type { AppUpdateView, DshPluginView, ModelCheck, StateSnapshot } from '@/api'
import { kernel } from '@/lib/kernel'
import {
  collectPendingUpdates,
  updateBatchSignature,
} from '@/lib/software-updates'
import { shellAvailable, updateCheck, type UpdateStatus } from '@/shell'

export function useSoftwareUpdates(
  snapshot: StateSnapshot | null,
  setSnapshot: Dispatch<SetStateAction<StateSnapshot | null>>,
) {
  const desktopShell = shellAvailable()
  const items = useMemo(
    () =>
      snapshot === null
        ? []
        : collectPendingUpdates(snapshot, { desktopShell }),
    [desktopShell, snapshot],
  )
  const currentSignature = updateBatchSignature(items)
  const [dialogOpen, setDialogOpen] = useState(false)
  const [snoozedSignature, setSnoozedSignature] = useState<string | null>(null)
  const [checking, setChecking] = useState(false)
  const [error, setError] = useState<string | null>(null)

  useEffect(() => {
    if (
      items.length > 0 &&
      snapshot?.onboarding?.done !== false &&
      currentSignature !== snoozedSignature
    ) {
      setDialogOpen(true)
    }
  }, [currentSignature, items.length, snapshot?.onboarding?.done, snoozedSignature])

  const openDialog = useCallback(() => setDialogOpen(true), [])

  const dismissLater = useCallback(() => {
    setSnoozedSignature(currentSignature)
    setDialogOpen(false)
  }, [currentSignature])

  const skipVersions = useCallback(async () => {
    const versions = items.reduce<{ app?: string; model?: string; dshPlugin?: string }>(
      (current, item) => {
        current[item.kind] = item.version
        return current
      },
      {},
    )
    try {
      await kernel.send({ op: 'skip_updates', ...versions })
      setDialogOpen(false)
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : '跳过更新没有保存')
    }
  }, [items])

  const recheckAll = useCallback(async () => {
    setChecking(true)
    setError(null)
    const operations: Promise<void>[] = [
      kernel
        .send<ModelCheck>({ op: 'model_check' })
        .then((modelCheck) =>
          setSnapshot((current) =>
            current === null ? current : { ...current, modelCheck },
          ),
        ),
      kernel
        .send<DshPluginView>({ op: 'dsh_plugin_check' })
        .then((dshPlugin) =>
          setSnapshot((current) =>
            current === null ? current : { ...current, dshPlugin },
          ),
        ),
    ]
    if (desktopShell) {
      operations.push(
        updateCheck().then((answer: UpdateStatus) => {
          const appUpdate: AppUpdateView = {
            ...answer,
            supported: answer.supported ?? true,
          }
          setSnapshot((current) =>
            current === null ? current : { ...current, appUpdate },
          )
        }),
      )
    }
    const results = await Promise.allSettled(operations)
    const failures = results.filter(
      (result): result is PromiseRejectedResult => result.status === 'rejected',
    )
    if (failures.length > 0) {
      const first = failures[0]?.reason
      setError(first instanceof Error ? first.message : '重新检查部分更新失败')
    }
    setChecking(false)
  }, [desktopShell, setSnapshot])

  return {
    items,
    availableCount: items.length,
    dialogOpen,
    setDialogOpen,
    openDialog,
    dismissLater,
    skipVersions,
    recheckAll,
    checking,
    error,
  }
}

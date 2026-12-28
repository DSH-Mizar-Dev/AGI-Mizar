import type {
  AppUpdateView,
  ModelCheck,
  ReleaseNoteEntry,
  StateSnapshot,
} from '@/api'

export type UpdateKind = 'app' | 'model' | 'dshPlugin'

export interface PendingUpdate {
  kind: UpdateKind
  title: string
  current: string | null
  version: string
  installable: boolean
  url: string | null
  source: string | null
  sizeBytes: number | null
  releaseNotes: ReleaseNoteEntry[]
}

export interface PendingUpdateOptions {
  desktopShell?: boolean
}

function numericVersionParts(version: string): number[] {
  return version
    .trim()
    .replace(/^[vV]/, '')
    .split('.')
    .map((part) => Number.parseInt(/^\d+/.exec(part)?.[0] ?? '0', 10))
}

/** Match the kernel's numeric, dot-separated version ordering. */
export function versionIsNewer(candidate: string, baseline: string): boolean {
  const left = numericVersionParts(candidate)
  const right = numericVersionParts(baseline)
  const length = Math.max(left.length, right.length)
  for (let index = 0; index < length; index += 1) {
    const candidatePart = left[index] ?? 0
    const baselinePart = right[index] ?? 0
    if (candidatePart !== baselinePart) return candidatePart > baselinePart
  }
  return false
}

function isNotSkipped(version: string, skipped: string | null | undefined): boolean {
  return skipped == null || versionIsNewer(version, skipped)
}

function appUpdate(snapshot: StateSnapshot, enabled: boolean): PendingUpdate | null {
  const update: AppUpdateView | null | undefined = snapshot.appUpdate
  if (!enabled || !update?.available || update.latest === null) return null
  if (!isNotSkipped(update.latest, snapshot.skippedUpdates?.app)) return null
  return {
    kind: 'app',
    title: 'AGI Mizar 桌面端',
    current: update.current || null,
    version: update.latest,
    installable: update.installable,
    url: update.release_url,
    source: 'GitHub',
    sizeBytes: null,
    releaseNotes: update.release_notes ?? [],
  }
}

function modelUpdate(snapshot: StateSnapshot): PendingUpdate | null {
  const check: ModelCheck | null | undefined = snapshot.modelCheck
  const latest = check?.latest
  if (
    !check ||
    snapshot.narrator?.tier === 'cloud' ||
    !snapshot.model ||
    snapshot.model.installed.length === 0 ||
    latest?.newer !== true ||
    !isNotSkipped(latest.version, snapshot.skippedUpdates?.model)
  ) {
    return null
  }
  return {
    kind: 'model',
    title: 'Mizarllm 本地模型',
    current: check.installed ?? snapshot.model.active?.version ?? null,
    version: latest.version,
    installable: true,
    url: latest.url,
    source: latest.url.toLowerCase().includes('modelscope') ? 'ModelScope' : 'GitHub',
    sizeBytes: latest.size_bytes ?? null,
    releaseNotes: check.releaseNotes ?? [],
  }
}

function dshPluginUpdate(snapshot: StateSnapshot): PendingUpdate | null {
  const plugin = snapshot.dshPlugin
  const dshConfigured = snapshot.engines.some(
    (engine) => engine.engine === 'dsh' && engine.configured,
  )
  if (
    !plugin?.updateAvailable ||
    (plugin.installed === null && !dshConfigured) ||
    plugin.latest === null ||
    !isNotSkipped(plugin.latest, snapshot.skippedUpdates?.dshPlugin)
  ) {
    return null
  }
  return {
    kind: 'dshPlugin',
    title: 'dsh-mizar 插件',
    current: plugin.installed,
    version: plugin.latest,
    installable: plugin.cli,
    url: null,
    source: 'npm',
    sizeBytes: null,
    releaseNotes: [],
  }
}

export function collectPendingUpdates(
  snapshot: StateSnapshot,
  options: PendingUpdateOptions = {},
): PendingUpdate[] {
  if (snapshot.onboarding?.done === false) return []
  return [
    appUpdate(snapshot, options.desktopShell !== false),
    modelUpdate(snapshot),
    dshPluginUpdate(snapshot),
  ].filter((item): item is PendingUpdate => item !== null)
}

export function updateBatchSignature(items: PendingUpdate[]): string {
  return items
    .map(({ kind, version }) => `${kind}:${version}`)
    .sort()
    .join('|')
}

export function serialUpdateOrder(items: PendingUpdate[]): UpdateKind[] {
  const installable = new Set(items.filter((item) => item.installable).map((item) => item.kind))
  return (['dshPlugin', 'model', 'app'] as const).filter((kind) => installable.has(kind))
}

export function orderReleaseNotesNewestFirst(notes: ReleaseNoteEntry[]): ReleaseNoteEntry[] {
  return notes
    .map((note, index) => ({ note, index }))
    .sort((left, right) => {
      if (versionIsNewer(left.note.version, right.note.version)) return -1
      if (versionIsNewer(right.note.version, left.note.version)) return 1
      return left.index - right.index
    })
    .map(({ note }) => note)
}

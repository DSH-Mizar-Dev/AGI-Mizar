import {
  useMemo,
  useRef,
  useState,
  type Dispatch,
  type ReactNode,
  type SetStateAction,
} from 'react'
import {
  BrainCircuit,
  ChevronDown,
  Download,
  ExternalLink,
  Laptop,
  Package,
  RefreshCw,
} from 'lucide-react'
import type {
  DshPluginView,
  ModelCheck,
  ModelState,
  ReleaseNoteEntry,
  StateSnapshot,
} from '@/api'
import { RingMark } from '@/icons'
import { kernel } from '@/lib/kernel'
import {
  orderReleaseNotesNewestFirst,
  serialUpdateOrder,
  type PendingUpdate,
  type UpdateKind,
} from '@/lib/software-updates'
import { updateInstall } from '@/shell'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Spinner } from '@/components/ui/spinner'

interface SoftwareUpdateDialogProps {
  open: boolean
  items: PendingUpdate[]
  snapshot: StateSnapshot | null
  checking: boolean
  error: string | null
  setSnapshot: Dispatch<SetStateAction<StateSnapshot | null>>
  onOpenChange: (open: boolean) => void
  onDismissLater: () => void
  onSkipVersions: () => Promise<void>
  onRecheck: () => Promise<void>
}

const NPM_URL = 'https://www.npmjs.com/package/dsh-mizar'

function formatBytes(bytes: number | null): string | null {
  if (bytes === null || bytes <= 0) return null
  if (bytes >= 1_000_000_000) return `~${(bytes / 1_000_000_000).toFixed(1)} GB`
  return `~${Math.round(bytes / 1_000_000)} MB`
}

function displayDate(date: string | null | undefined): string | null {
  if (!date) return null
  const parsed = new Date(date)
  if (Number.isNaN(parsed.getTime())) return date.slice(0, 10)
  return new Intl.DateTimeFormat('zh-CN', {
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
  }).format(parsed)
}

function InlineMarkdown({ text }: { text: string }) {
  const parts = text.split(/(\*\*[^*]+\*\*|`[^`]+`)/g)
  return (
    <>
      {parts.map((part, index) => {
        if (part.startsWith('**') && part.endsWith('**')) {
          return <strong key={index}>{part.slice(2, -2)}</strong>
        }
        if (part.startsWith('`') && part.endsWith('`')) {
          return (
            <code key={index} className="rounded bg-foreground/7 px-1 py-0.5 font-mono text-[0.92em]">
              {part.slice(1, -1)}
            </code>
          )
        }
        return <span key={index}>{part}</span>
      })}
    </>
  )
}

function SafeMarkdown({ body }: { body: string }) {
  const lines = body.trim().split(/\r?\n/)
  const blocks: ReactNode[] = []
  for (let index = 0; index < lines.length; ) {
    const line = lines[index]?.trim() ?? ''
    if (!line) {
      index += 1
      continue
    }
    const heading = /^(#{1,3})\s+(.+)$/.exec(line)
    if (heading) {
      const level = heading[1]?.length ?? 1
      const content = <InlineMarkdown text={heading[2] ?? ''} />
      blocks.push(
        level === 1 ? (
          <h3 key={index} className="font-semibold tracking-tight">{content}</h3>
        ) : level === 2 ? (
          <h4 key={index} className="font-semibold">{content}</h4>
        ) : (
          <h5 key={index} className="font-medium">{content}</h5>
        ),
      )
      index += 1
      continue
    }
    if (/^[-*]\s+/.test(line)) {
      const items: React.ReactNode[] = []
      while (index < lines.length) {
        const bullet = /^[-*]\s+(.+)$/.exec(lines[index]?.trim() ?? '')
        if (!bullet) break
        items.push(<li key={index}><InlineMarkdown text={bullet[1] ?? ''} /></li>)
        index += 1
      }
      blocks.push(<ul key={`list-${index}`} className="list-disc space-y-1 pl-5">{items}</ul>)
      continue
    }
    blocks.push(
      <p key={index} className="whitespace-pre-wrap">
        <InlineMarkdown text={line} />
      </p>,
    )
    index += 1
  }
  return <div className="space-y-2 text-[13px] leading-relaxed text-foreground/85">{blocks}</div>
}

function ReleaseNotes({
  notes: unsortedNotes,
  releaseUrl,
}: {
  notes: ReleaseNoteEntry[]
  releaseUrl: string | null
}) {
  const notes = useMemo(() => orderReleaseNotesNewestFirst(unsortedNotes), [unsortedNotes])
  const [showOlder, setShowOlder] = useState(false)
  if (notes.length === 0) return null
  const visibleNotes = showOlder ? notes : notes.slice(0, 5)
  const [newest, ...older] = visibleNotes
  const remaining = Math.max(0, notes.length - 5)

  return (
    <div className="space-y-2">
      <div className="max-h-[220px] space-y-2 overflow-y-auto rounded-xl bg-muted/45 p-3 ring-1 ring-border/60">
        {newest ? (
          <article className="relative pl-3">
            <span className="absolute left-0 top-1.5 size-1.5 rounded-full bg-primary" aria-hidden />
            <div className="mb-1 flex flex-wrap items-center gap-2">
              <strong className="text-sm tracking-tight">v{newest.version}</strong>
              <span className="rounded-full bg-primary/10 px-2 py-0.5 text-[10px] font-semibold text-primary">
                最新
              </span>
              {displayDate(newest.publishedAt) ? (
                <span className="text-[11px] text-muted-foreground">
                  {displayDate(newest.publishedAt)}
                </span>
              ) : null}
            </div>
            <SafeMarkdown body={newest.body} />
          </article>
        ) : null}
        {older.map((note) => (
          <details key={`${note.version}-${note.publishedAt ?? ''}`} className="group border-t border-border/60 pt-2">
            <summary className="cursor-pointer list-none text-xs text-muted-foreground marker:hidden">
              <span className="inline-flex items-center gap-1.5">
                <ChevronDown className="size-3 -rotate-90 transition-transform group-open:rotate-0" aria-hidden />
                v{note.version}{displayDate(note.publishedAt) ? ` · ${displayDate(note.publishedAt)}` : ''}
              </span>
            </summary>
            <div className="mt-2 pl-4">
              <SafeMarkdown body={note.body} />
            </div>
          </details>
        ))}
        {remaining > 0 ? (
          <button
            type="button"
            className="border-t border-border/60 pt-2 text-xs font-medium text-primary hover:underline"
            onClick={() => setShowOlder((shown) => !shown)}
          >
            {showOlder ? '收起较早版本' : `展开更早的 ${remaining} 个版本`}
          </button>
        ) : null}
      </div>
      {releaseUrl ? (
        <button
          type="button"
          className="inline-flex items-center gap-1 text-xs text-muted-foreground hover:text-foreground"
          onClick={() => void kernel.send({ op: 'open_external', url: releaseUrl })}
        >
          查看完整发布说明 <ExternalLink className="size-3" aria-hidden />
        </button>
      ) : null}
    </div>
  )
}

function itemIcon(kind: UpdateKind) {
  if (kind === 'app') return <Laptop className="size-[18px]" aria-hidden />
  if (kind === 'model') return <BrainCircuit className="size-[18px]" aria-hidden />
  return <Package className="size-[18px]" aria-hidden />
}

function itemLabel(kind: UpdateKind): string {
  if (kind === 'app') return 'AGI Mizar 桌面端'
  if (kind === 'model') return 'Mizarllm 本地模型'
  return 'dsh-mizar 插件'
}

function ItemCard({
  item,
  snapshot,
  busy,
  activeKind,
  completePlugin,
  error,
  multipleItems,
  onInstall,
  onCancelModel,
}: {
  item: PendingUpdate
  snapshot: StateSnapshot | null
  busy: boolean
  activeKind: UpdateKind | null
  completePlugin: boolean
  error: string | null
  multipleItems: boolean
  onInstall: (item: PendingUpdate) => void
  onCancelModel: () => void
}) {
  const [notesOpen, setNotesOpen] = useState(false)
  const modelDownload = item.kind === 'model' ? snapshot?.model.download : null
  const modelBusy =
    item.kind === 'model' &&
    (activeKind === 'model' || modelDownload?.version === item.version)
  const progress = modelDownload && modelDownload.total > 0
    ? Math.min(100, Math.round((modelDownload.done / modelDownload.total) * 100))
    : null
  const bytes = modelDownload
    ? `${formatBytes(modelDownload.done) ?? '0 MB'} / ${formatBytes(modelDownload.total) ?? '未知大小'}`
    : null
  const appUrl = item.kind === 'app' ? item.url : null
  const dshPlugin = item.kind === 'dshPlugin' ? snapshot?.dshPlugin : null
  const notes = orderReleaseNotesNewestFirst(item.releaseNotes)

  let action = '更新'
  if (item.kind === 'app') action = item.installable ? '更新并重启' : '前往发布页'
  if (item.kind === 'dshPlugin' && !item.installable) action = '前往发布页'
  else if (item.kind === 'dshPlugin' && item.current === null) action = '安装'
  if (item.kind === 'model' && modelBusy) action = '取消'
  if (item.kind === 'dshPlugin' && completePlugin) action = '已安装'

  function handleAction() {
    if (item.kind === 'model' && modelBusy) {
      onCancelModel()
      return
    }
    if (item.kind === 'app' && !item.installable) {
      if (appUrl) void kernel.send({ op: 'open_external', url: appUrl })
      return
    }
    if (item.kind === 'dshPlugin' && !item.installable) {
      void kernel.send({ op: 'open_external', url: NPM_URL })
      return
    }
    onInstall(item)
  }

  return (
    <article className="rounded-2xl border border-border/80 bg-card/85 p-4 shadow-sm">
      <div className="flex items-start gap-3">
        <div className="grid size-10 shrink-0 place-items-center rounded-xl bg-primary/8 text-primary ring-1 ring-primary/10">
          {itemIcon(item.kind)}
        </div>
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h3 className="text-sm font-semibold tracking-tight">{itemLabel(item.kind)}</h3>
            <span className="text-xs text-muted-foreground">
              {item.current ?? '未安装'} <span aria-hidden>→</span> {item.version}
            </span>
          </div>
          <div className="mt-2 flex flex-wrap items-center gap-1.5">
            {item.source ? (
              <span className="rounded-full bg-muted px-2 py-0.5 text-[10px] font-medium text-muted-foreground">
                {item.source}
              </span>
            ) : null}
            {formatBytes(item.sizeBytes) ? (
              <span className="rounded-full bg-muted px-2 py-0.5 text-[10px] font-medium text-muted-foreground">
                {formatBytes(item.sizeBytes)}
              </span>
            ) : null}
            {notes.length > 0 ? (
              <span className="rounded-full bg-muted px-2 py-0.5 text-[10px] font-medium text-muted-foreground">
                含 {notes.length} 个版本更新
              </span>
            ) : null}
          </div>
          {item.kind === 'model' && modelDownload ? (
            <div className="mt-3 space-y-1.5" aria-live="polite">
              <div className="flex items-center justify-between gap-3 text-[11px] text-muted-foreground">
                <span>
                  {modelDownload.state === 'verifying' ? '正在校验 SHA-256…' : modelDownload.source ?? '正在下载'}
                </span>
                <span className="tabular-nums">
                  {modelDownload.state === 'verifying' ? '校验中' : `${progress ?? 0}%`}
                </span>
              </div>
              <div className="h-1.5 overflow-hidden rounded-full bg-muted">
                <div
                  className={`h-full rounded-full bg-primary transition-[width] duration-200 ${modelDownload.state === 'verifying' ? 'w-full animate-pulse' : ''}`}
                  style={modelDownload.state === 'verifying' ? undefined : { width: `${progress ?? 0}%` }}
                />
              </div>
              <p className="text-[10px] tabular-nums text-muted-foreground">{bytes}</p>
            </div>
          ) : null}
          {item.kind === 'dshPlugin' && completePlugin ? (
            <p className="mt-2 text-xs text-emerald-600 dark:text-emerald-400">
              插件已更新，重启 DSH 后生效。
            </p>
          ) : null}
          {error && activeKind === item.kind ? (
            <p className="mt-2 text-xs text-destructive" role="alert">{error}</p>
          ) : null}
          {dshPlugin && !dshPlugin.cli ? (
            <p className="mt-2 text-xs text-muted-foreground">找不到 DSH 命令行，可前往 npm 发布页手动安装。</p>
          ) : null}
        </div>
        <Button
          type="button"
          size="sm"
          variant={item.kind === 'app' && !item.installable ? 'outline' : 'default'}
          onClick={handleAction}
          disabled={
            (busy && !modelBusy) ||
            (item.kind === 'dshPlugin' && completePlugin)
          }
        >
          {busy && activeKind === item.kind && !modelBusy ? <Spinner /> : null}
          {modelBusy ? '取消' : action}
        </Button>
      </div>
      {notes.length > 0 ? (
        <div className="mt-3 border-t border-border/60 pt-3">
          {multipleItems ? (
            <button
              type="button"
              className="mb-2 inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground hover:text-foreground"
              onClick={() => setNotesOpen((open) => !open)}
              aria-expanded={notesOpen}
            >
              <ChevronDown className={`size-3 transition-transform ${notesOpen ? '' : '-rotate-90'}`} />
              {notesOpen ? '收起更新内容' : `查看更新内容（含 ${notes.length} 个版本）`}
            </button>
          ) : null}
          {(!multipleItems || notesOpen) ? (
            <ReleaseNotes
              notes={notes}
              releaseUrl={item.kind === 'app' ? item.url : null}
            />
          ) : null}
        </div>
      ) : null}
    </article>
  )
}

export function SoftwareUpdateDialog({
  open,
  items,
  snapshot,
  checking,
  error,
  setSnapshot,
  onOpenChange,
  onDismissLater,
  onSkipVersions,
  onRecheck,
}: SoftwareUpdateDialogProps) {
  const [activeKind, setActiveKind] = useState<UpdateKind | null>(null)
  const [runningAll, setRunningAll] = useState(false)
  const [operationError, setOperationError] = useState<string | null>(null)
  const [pluginComplete, setPluginComplete] = useState(false)
  const [modelComplete, setModelComplete] = useState<string | null>(null)
  const cancelRequested = useRef(false)
  const busy = runningAll || activeKind !== null
  const installOrder = serialUpdateOrder(items)

  async function downloadModel(version: string) {
    cancelRequested.current = false
    const initial = await kernel.send<ModelState>({ op: 'model_state' })
    if (!initial.installed.some((entry) => entry.version === version)) {
      if (initial.download === null) {
        await kernel.send({ op: 'model_download', version })
      } else if (initial.download.version !== version) {
        throw new Error(`另一个模型版本 ${initial.download.version} 正在下载`)
      }
      while (true) {
        if (cancelRequested.current) throw new Error('模型下载已取消')
        await new Promise((resolve) => window.setTimeout(resolve, 600))
        const model = await kernel.send<ModelState>({ op: 'model_state' })
        setSnapshot((current) => current === null ? current : { ...current, model })
        if (model.installed.some((entry) => entry.version === version)) break
        if (model.download?.version === version && model.download.state === 'failed') {
          throw new Error(model.download.error ?? '模型下载失败')
        }
        if (model.download === null) throw new Error('模型下载已取消或未完成')
      }
    }
    const check = await kernel.send<ModelCheck>({ op: 'model_check' })
    setSnapshot((current) => current === null ? current : { ...current, modelCheck: check })
    setModelComplete(version)
  }

  async function installItem(item: PendingUpdate) {
    setOperationError(null)
    if (item.kind === 'app') {
      if (!item.installable) {
        if (item.url) await kernel.send({ op: 'open_external', url: item.url })
        return
      }
      await updateInstall()
      return
    }
    if (item.kind === 'model') {
      await downloadModel(item.version)
      return
    }
    const updated = await kernel.send<DshPluginView>({ op: 'dsh_plugin_update' })
    setSnapshot((current) => current === null ? current : { ...current, dshPlugin: updated })
    setPluginComplete(true)
  }

  async function runSingle(item: PendingUpdate) {
    if (busy) return
    setActiveKind(item.kind)
    try {
      await installItem(item)
    } catch (failure) {
      setOperationError(failure instanceof Error ? failure.message : '更新没有完成')
    } finally {
      setActiveKind(null)
      cancelRequested.current = false
    }
  }

  async function runAll() {
    if (busy) return
    setOperationError(null)
    setRunningAll(true)
    try {
      for (const kind of installOrder) {
        const item = items.find((candidate) => candidate.kind === kind)
        if (!item) continue
        setActiveKind(kind)
        await installItem(item)
      }
    } catch (failure) {
      setOperationError(failure instanceof Error ? failure.message : '全部更新已停止')
    } finally {
      setActiveKind(null)
      setRunningAll(false)
      cancelRequested.current = false
    }
  }

  async function cancelModel() {
    try {
      await kernel.send({ op: 'model_cancel' })
      cancelRequested.current = true
    } catch (failure) {
      setOperationError(failure instanceof Error ? failure.message : '取消模型下载失败')
    }
  }

  const singleTitle = items.length === 1
    ? `${items[0]?.title ?? '软件'} ${items[0]?.version ?? ''} 可用`
    : '有可用软件更新'
  const combinedError = operationError ?? error

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next && busy) return
        onOpenChange(next)
      }}
    >
      <DialogContent
        className="max-h-[min(88vh,820px)] max-w-[520px] overflow-y-auto border-border/70 bg-background/95 p-0 shadow-2xl backdrop-blur-2xl sm:max-w-[520px]"
        showCloseButton={!busy}
        onEscapeKeyDown={(event) => {
          if (busy) event.preventDefault()
        }}
        onPointerDownOutside={(event) => {
          if (busy) event.preventDefault()
        }}
      >
        <div className="px-6 pb-5 pt-6">
          <DialogHeader className="relative pr-10 text-left">
            <div className="mb-3 grid size-12 place-items-center rounded-2xl bg-primary/8 text-primary shadow-[0_0_32px_color-mix(in_oklch,var(--primary)_14%,transparent)] ring-1 ring-primary/15">
              <RingMark size={25} />
            </div>
            <p className="text-xs font-medium tracking-wide text-muted-foreground">软件更新</p>
            <DialogTitle className="text-xl font-semibold tracking-tight">{singleTitle}</DialogTitle>
            <DialogDescription>
              更新说明按版本从新到旧排列。你可以分别更新，也可以按安全顺序全部更新。
            </DialogDescription>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              className="absolute right-0 top-0"
              onClick={() => void onRecheck()}
              disabled={checking || busy}
            >
              <RefreshCw className={`size-3.5 ${checking ? 'animate-spin' : ''}`} aria-hidden />
              重新检查
            </Button>
          </DialogHeader>

          {combinedError ? (
            <p className="mt-4 rounded-xl bg-destructive/8 px-3 py-2 text-xs text-destructive" role="alert">
              {combinedError}
            </p>
          ) : null}
          {pluginComplete ? (
            <p className="mt-4 rounded-xl bg-emerald-500/8 px-3 py-2 text-xs text-emerald-700 dark:text-emerald-300">
              dsh-mizar 已更新，重启 DSH 后生效。
            </p>
          ) : null}
          {modelComplete ? (
            <p className="mt-4 rounded-xl bg-emerald-500/8 px-3 py-2 text-xs text-emerald-700 dark:text-emerald-300">
              Mizarllm 已更新到 {modelComplete}。
            </p>
          ) : null}

          <div className="mt-5 space-y-3">
            {items.map((item) => (
              <ItemCard
                key={item.kind}
                item={item}
                snapshot={snapshot}
                busy={busy}
                activeKind={activeKind}
                completePlugin={pluginComplete && item.kind === 'dshPlugin'}
                error={operationError}
                multipleItems={items.length >= 2}
                onInstall={(selected) => void runSingle(selected)}
                onCancelModel={() => void cancelModel()}
              />
            ))}
          </div>
        </div>
        <DialogFooter className="sticky bottom-0 flex-row items-center justify-between gap-2 border-t border-border/70 bg-background/90 px-6 py-4 backdrop-blur-xl sm:justify-between">
          <Button
            type="button"
            variant="ghost"
            onClick={() => void onSkipVersions()}
            disabled={busy || items.length === 0}
          >
            跳过这些版本
          </Button>
          <div className="flex items-center gap-2">
            <Button type="button" variant="outline" onClick={onDismissLater} disabled={busy}>
              稍后
            </Button>
            {installOrder.length >= 2 ? (
              <Button type="button" onClick={() => void runAll()} disabled={busy}>
                {runningAll ? <Spinner /> : <Download className="size-4" aria-hidden />}
                {runningAll ? '正在依序更新…' : '全部更新'}
              </Button>
            ) : null}
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

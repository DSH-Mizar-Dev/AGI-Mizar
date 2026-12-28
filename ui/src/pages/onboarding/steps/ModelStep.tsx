import { useEffect, useState } from 'react'
import type { Kernel, ModelCheck, ModelState } from '@/api'
import { ListGroup, ListRow, ListValue } from '@/components/mizar/list'
import { Notice } from '@/components/mizar/notice'
import { Button } from '@/components/ui/button'
import { Progress } from '@/components/ui/progress'
import { Spinner } from '@/components/ui/spinner'
import { formatEta, formatGigabytes, formatModelVersion, formatSpeed } from '@/format'
import { useDownloadSpeed } from '@/lib/use-download-speed'
import { failureMessage } from '@/lib/utils'
import { Check } from 'lucide-react'

/** The model the host judges turns with, downloaded once. */
export function ModelStep({
  kernel,
  model,
  onLater,
}: {
  kernel: Kernel
  model: ModelState | null
  onLater: () => void
}) {
  const [check, setCheck] = useState<ModelCheck | null>(null)
  const [checking, setChecking] = useState(true)
  const [busy, setBusy] = useState<'download' | 'cancel' | null>(null)
  const [error, setError] = useState<string | null>(null)

  const active = model?.active ?? null
  const download = model?.download ?? null
  const latest = check?.latest ?? null
  const percent =
    download === null || download.total === 0 ? 0 : Math.round((download.done / download.total) * 100)
  const { speed, eta } = useDownloadSpeed(download)
  // Where it is coming from, how fast, and how long: a bare percentage cannot
  // tell "stuck" from "crawling", which is the whole complaint about this step.
  const moving = [
    download?.source ?? null,
    download !== null && download.state === 'running' && speed > 0 ? formatSpeed(speed) : null,
    formatEta(eta),
  ].filter((part): part is string => part !== null)
  // The download finishes while this step is mounted, so "ready" has to be
  // judged against the model that is now on disk, not the check made on mount.
  const ready = active !== null && (latest === null || !latest.newer || active.version === latest.version)

  async function recheck() {
    setChecking(true)
    setError(null)
    try {
      setCheck(await kernel.send<ModelCheck>({ op: 'model_check' }))
    } catch (failure) {
      setError(failureMessage(failure, '检查模型版本失败'))
    } finally {
      setChecking(false)
    }
  }

  useEffect(() => {
    // Entering this step is the moment to ask; the answer is one request, and
    // it is re-asked by 重试 if it fails.
    void recheck()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  async function startDownload(version: string) {
    setBusy('download')
    setError(null)
    try {
      await kernel.send({ op: 'model_download', version })
    } catch (failure) {
      setError(failureMessage(failure, '下载没有开始'))
    } finally {
      setBusy(null)
    }
  }

  async function cancelDownload() {
    setBusy('cancel')
    setError(null)
    try {
      await kernel.send({ op: 'model_cancel' })
    } catch (failure) {
      setError(failureMessage(failure, '取消没有成功'))
    } finally {
      setBusy(null)
    }
  }

  return (
    <section>
      <h2 className="text-xl">准备模型</h2>
      <p className="mt-2 text-sm text-muted-foreground">
        Mizarllm 是判断「这一轮做完没有」的本地模型，由这台电脑运行，约 1 GB，只需要下载一次。
      </p>

      <div className="mt-4">
        <ListGroup>
          <ListRow
            title={<span className="text-muted-foreground">当前版本</span>}
            trailing={
              <ListValue selectable>
                {active === null ? '未下载' : formatModelVersion(active.version)}
              </ListValue>
            }
          />
          <ListRow
            title={<span className="text-muted-foreground">最新版本</span>}
            trailing={
              <ListValue selectable>
                {checking ? '读取中…' : latest === null ? '未知' : formatModelVersion(latest.version)}
              </ListValue>
            }
          />
          <div className="px-4 py-3">
            {checking ? (
              <span className="flex items-center gap-1.5 text-sm text-muted-foreground">
                <Spinner className="size-3" />
                正在检查模型版本…
              </span>
            ) : error !== null ? (
              <div className="flex items-center justify-between gap-4">
                <Notice tone="error">{error}</Notice>
                <Button size="sm" variant="outline" onClick={() => void recheck()}>
                  重试
                </Button>
              </div>
            ) : check !== null && check.error !== null ? (
              <div className="flex items-center justify-between gap-4">
                <Notice tone="error">{check.error}</Notice>
                <Button size="sm" variant="outline" onClick={() => void recheck()}>
                  重试
                </Button>
              </div>
            ) : ready ? (
              <div className="flex items-center gap-2 text-sm">
                <Check className="size-3.5" aria-hidden />
                已就绪，无需下载
              </div>
            ) : latest === null ? (
              <div className="flex items-center justify-between gap-4">
                <span className="text-sm text-muted-foreground">没有取到最新版本。</span>
                <Button size="sm" variant="outline" onClick={() => void recheck()}>
                  重试
                </Button>
              </div>
            ) : (
              <div className="flex items-center justify-between gap-4">
                <span className="text-sm">
                  可下载 {formatModelVersion(latest.version)}
                  {latest.size_bytes !== null ? (
                    <span className="text-muted-foreground"> · {formatGigabytes(latest.size_bytes)}</span>
                  ) : null}
                </span>
                <Button size="sm" onClick={() => void startDownload(latest.version)} disabled={busy !== null}>
                  {busy === 'download' ? <Spinner /> : null}
                  下载
                </Button>
              </div>
            )}
          </div>

          {download === null ? null : (
            <div className="px-4 py-3">
              <div className="flex items-center justify-between gap-4 text-sm">
                <span>
                  {download.state === 'verifying'
                    ? `正在校验 ${download.version}`
                    : download.state === 'failed'
                      ? `下载失败 ${download.version}`
                      : `正在下载 ${download.version}`}
                </span>
                <span className="shrink-0 text-muted-foreground tabular-nums">{percent}%</span>
              </div>
              <Progress className="mt-2" value={percent} aria-label={`下载模型 ${download.version}`} />
              <div className="mt-1.5 flex items-center justify-between gap-4 text-sm text-muted-foreground">
                <span className="tabular-nums">
                  {formatGigabytes(download.done)} / {formatGigabytes(download.total)}
                </span>
                {download.state === 'failed' ? (
                  <Button
                    size="sm"
                    variant="outline"
                    onClick={() => void startDownload(download.version)}
                    disabled={busy !== null}
                  >
                    重试
                  </Button>
                ) : (
                  <Button size="sm" variant="outline" onClick={() => void cancelDownload()} disabled={busy !== null}>
                    {busy === 'cancel' ? <Spinner /> : null}
                    取消
                  </Button>
                )}
              </div>
              {moving.length === 0 || download.state === 'failed' ? null : (
                <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-sm text-muted-foreground">
                  {moving.map((part) => (
                    <span key={part} className="tabular-nums">
                      {part}
                    </span>
                  ))}
                </div>
              )}
              {download.error === null ? null : (
                <div className="mt-1.5">
                  <Notice tone="error">{download.error}</Notice>
                </div>
              )}
            </div>
          )}
        </ListGroup>
      </div>

      <div className="mt-4 flex items-center justify-between gap-4">
        <Button variant="ghost" size="sm" onClick={onLater}>
          稍后再下载
        </Button>
        <span className="text-sm text-muted-foreground">之后可以在「设置 → 叙事与审批模型」里下载。</span>
      </div>
    </section>
  )
}

import { useEffect, useState } from 'react'
import type { ModelCheck, ModelRuntime, ModelState, NarratorPrefs, NarratorTier } from '@/api'
import { Button } from '@/components/ui/button'
import { Field, FieldLabel } from '@/components/ui/field'
import { Input } from '@/components/ui/input'
import { Progress } from '@/components/ui/progress'
import { Spinner } from '@/components/ui/spinner'
import { ChoiceCard } from '@/components/mizar/choice-card'
import { ListGroup, ListRow, ListValue } from '@/components/mizar/list'
import { Notice } from '@/components/mizar/notice'
import { StatusDot } from '@/components/mizar/status-dot'
import { formatEta, formatGigabytes, formatModelVersion, formatSpeed } from '@/format'
import { kernel } from '@/lib/kernel'
import { useDownloadSpeed } from '@/lib/use-download-speed'
import { failureMessage } from '@/lib/utils'

const NARRATOR_CHOICES: {
  tier: NarratorTier
  title: string
  detail: string
  hint: string
}[] = [
  {
    tier: 'mizarllm',
    title: 'Mizarllm',
    detail: '本地端侧标准版',
    hint: '延迟稳定，隐私完全留在本地',
  },
  {
    tier: 'mizarllm_lite',
    title: 'Mizarllm Lite',
    detail: '本地端侧轻量化',
    hint: '显著降低内存与算力占用',
  },
  {
    tier: 'cloud',
    title: '云端模型',
    detail: 'OpenAI 兼容接口',
    hint: '可填写 Endpoint、Model 与 API Key',
  },
]

const RUNTIME_LABELS: Record<ModelRuntime['state'], string> = {
  stopped: '未运行',
  starting: '启动中',
  ready: '就绪',
  failed: '启动失败',
}

const RUNTIME_DOTS: Record<ModelRuntime['state'], 'on' | 'off' | 'warn'> = {
  stopped: 'off',
  starting: 'warn',
  ready: 'on',
  failed: 'off',
}

function formatModelLabel(model: { id: string; version: string }): string {
  const name = model.id.toLowerCase().includes('lite') ? 'Mizarllm Lite' : 'Mizarllm'
  return `${name} ${formatModelVersion(model.version)}`
}

/**
 * The narrative judge, then the local model it can run.
 *
 * Local tiers save on click. Cloud waits for an explicit save so a half-typed
 * endpoint is not stored, and so the API key is only sent when the person
 * asks. The key is never copied into the snapshot, a notice, or a log.
 *
 * Progress does not live on this page: the kernel pushes `model_progress` and
 * the window hands the snapshot's download down, so closing the page mid-way
 * and coming back shows the same bar.
 */
export function ApprovalModelTab({
  model,
  narrator,
}: {
  model: ModelState | null
  narrator: NarratorPrefs | null
}) {
  const [check, setCheck] = useState<ModelCheck | null>(null)
  const [checking, setChecking] = useState(false)
  const [busy, setBusy] = useState<'download' | 'cancel' | 'rollback' | null>(null)
  const [error, setError] = useState<string | null>(null)
  const savedTier: NarratorTier = narrator?.tier ?? 'mizarllm'
  const [draftTier, setDraftTier] = useState<NarratorTier | null>(null)
  const [tierBusy, setTierBusy] = useState(false)
  const [cloudBusy, setCloudBusy] = useState(false)
  const [tierError, setTierError] = useState<string | null>(null)
  const shownTier = draftTier ?? savedTier
  const tierLocked = tierBusy || cloudBusy

  useEffect(() => {
    setDraftTier((draft) => (draft === savedTier ? null : draft))
  }, [savedTier])

  const runtime: ModelRuntime = model?.runtime ?? { state: 'stopped', port: null, detail: null }
  const active = model?.active ?? null
  const previous = model?.previous ?? null
  const download = model?.download ?? null
  const latest = check?.latest ?? null
  const percent =
    download === null || download.total === 0 ? 0 : Math.round((download.done / download.total) * 100)
  const { speed, eta } = useDownloadSpeed(download)
  // The source is the difference between "slow" and "slow because this machine
  // is on the release CDN"; speed and the time left say the same thing for a
  // download that is moving at all.
  const moving = [
    download?.source ?? null,
    download !== null && download.state === 'running' && speed > 0 ? formatSpeed(speed) : null,
    formatEta(eta),
  ].filter((part): part is string => part !== null)

  async function checkLatest() {
    setChecking(true)
    setError(null)
    try {
      setCheck(await kernel.send<ModelCheck>({ op: 'model_check' }))
    } catch (failure) {
      setError(failureMessage(failure, '检查模型更新失败'))
    } finally {
      setChecking(false)
    }
  }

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

  async function rollback() {
    setBusy('rollback')
    setError(null)
    try {
      await kernel.send({ op: 'model_rollback' })
      setCheck(null)
    } catch (failure) {
      setError(failureMessage(failure, '回滚没有成功'))
    } finally {
      setBusy(null)
    }
  }

  async function chooseTier(next: NarratorTier) {
    if (tierLocked || next === shownTier) return
    setTierError(null)
    if (next === 'cloud') {
      setDraftTier(savedTier === 'cloud' ? null : 'cloud')
      return
    }
    // Already the stored local tier: leave the cloud draft without a round trip.
    if (next === savedTier) {
      setDraftTier(null)
      return
    }
    setDraftTier(next)
    setTierBusy(true)
    try {
      await kernel.send({ op: 'set_narrator_prefs', tier: next })
    } catch (failure) {
      setDraftTier(null)
      setTierError(failureMessage(failure, '没有切换叙事模型'))
    } finally {
      setTierBusy(false)
    }
  }

  return (
    <>
      <p className="text-sm leading-6 text-muted-foreground">
        叙事与审批模型把一轮过程收成手机上的短句，并判断这一轮是否结束。本地两档延迟稳定，推理与隐私留在这台电脑上。
      </p>
      <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
        {NARRATOR_CHOICES.map((choice) => (
          <ChoiceCard
            key={choice.tier}
            title={choice.title}
            detail={choice.detail}
            hint={choice.hint}
            selected={shownTier === choice.tier}
            disabled={tierLocked}
            onClick={() => void chooseTier(choice.tier)}
          />
        ))}
      </div>
      {tierBusy ? (
        <span className="flex items-center gap-1.5 text-sm text-muted-foreground">
          <Spinner className="size-3" />
          正在保存…
        </span>
      ) : null}
      {tierError === null ? null : <Notice tone="error">{tierError}</Notice>}
      {shownTier === 'cloud' ? (
        <CloudNarratorForm narrator={narrator} disabled={tierBusy} onBusyChange={setCloudBusy} />
      ) : null}
      <ListGroup
        title="本地模型"
        description="供 Mizarllm 与 Mizarllm Lite 使用。可检查更新、下载、取消或回滚。"
      >
        <ListRow
          title="模型"
          trailing={
            <ListValue selectable>
              {active === null ? '未安装' : formatModelLabel(active)}
            </ListValue>
          }
        />
        <ListRow
          title="运行状态"
          trailing={
            <span className="flex items-center gap-2 text-sm text-foreground">
              <StatusDot state={RUNTIME_DOTS[runtime.state]} label={RUNTIME_LABELS[runtime.state]} />
              {RUNTIME_LABELS[runtime.state]}
            </span>
          }
        />
        {runtime.state === 'failed' && runtime.detail !== null ? (
          <div className="px-4 py-3">
            <Notice tone="error">{runtime.detail}</Notice>
          </div>
        ) : null}
        <ListRow
          trailing={
            <div className="flex shrink-0 flex-wrap items-center justify-end gap-2">
              {latest !== null && latest.newer && download === null ? (
                <Button
                  size="sm"
                  onClick={() => void startDownload(latest.version)}
                  disabled={busy !== null}
                >
                  {busy === 'download' ? <Spinner /> : null}
                  下载模型
                </Button>
              ) : null}
              <Button
                size="sm"
                variant="outline"
                onClick={() => void checkLatest()}
                disabled={checking || busy !== null || download !== null}
              >
                {checking ? <Spinner /> : null}
                检查模型更新
              </Button>
            </div>
          }
        >
          <CheckSummary
            checking={checking}
            check={check}
            active={active === null ? null : active.version}
            downloading={download !== null}
          />
        </ListRow>
        {download === null ? null : (
          <div className="px-4 py-3">
            <div className="flex items-center justify-between gap-4 text-sm">
              <span className="text-foreground">
                {download.state === 'verifying'
                  ? `正在校验 ${formatModelVersion(download.version)}`
                  : download.state === 'failed'
                    ? `下载失败 ${formatModelVersion(download.version)}`
                    : `正在下载 ${formatModelVersion(download.version)}`}
              </span>
              <span className="tabular shrink-0 text-muted-foreground">{percent}%</span>
            </div>
            <Progress
              className="mt-2"
              value={percent}
              aria-label={`下载模型 ${formatModelVersion(download.version)}`}
            />
            <div className="mt-1.5 flex items-center justify-between gap-4 text-sm text-muted-foreground">
              <span className="tabular">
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
                <Button
                  size="sm"
                  variant="outline"
                  onClick={() => void cancelDownload()}
                  disabled={busy !== null}
                >
                  {busy === 'cancel' ? <Spinner /> : null}
                  取消
                </Button>
              )}
            </div>
            {moving.length === 0 || download.state === 'failed' ? null : (
              <div className="mt-1 flex flex-wrap items-center gap-x-2 text-sm text-muted-foreground">
                {moving.map((part) => (
                  <span key={part} className="tabular">
                    {part}
                  </span>
                ))}
              </div>
            )}
            {download.error === null ? null : (
              <Notice tone="error" className="mt-1.5">
                {download.error}
              </Notice>
            )}
          </div>
        )}
        {previous === null ? null : (
          <ListRow
            title={`上一版 ${previous.version}`}
            trailing={
              <Button size="sm" variant="outline" onClick={() => void rollback()} disabled={busy !== null}>
                {busy === 'rollback' ? <Spinner /> : null}
                回滚到 {previous.version}
              </Button>
            }
          />
        )}
        {error === null ? null : (
          <div className="px-4 py-3">
            <Notice tone="error">{error}</Notice>
          </div>
        )}
      </ListGroup>
    </>
  )
}

/** The sentence beside 检查模型更新: what was found, or why nothing was. */
function CheckSummary({
  checking,
  check,
  active,
  downloading,
}: {
  checking: boolean
  check: ModelCheck | null
  active: string | null
  downloading: boolean
}) {
  if (checking) {
    return (
      <span className="flex items-center gap-1.5 text-sm text-muted-foreground">
        <Spinner className="size-3" />
        检查中…
      </span>
    )
  }
  if (check === null) {
    return (
      <span className="text-sm text-muted-foreground">
        {active === null ? '还没有安装模型。' : '可检查是否有新版本。'}
      </span>
    )
  }
  if (check.error !== null) return <Notice tone="error">{check.error}</Notice>
  if (check.latest === null) return <span className="text-sm text-muted-foreground">没有取到最新版本。</span>
  if (check.latest.newer) {
    return (
      <span className="text-sm text-foreground">
        可更新到 {check.latest.version}
        <span className="text-muted-foreground">
          {' '}
          {check.latest.size_bytes !== null ? `· ${formatGigabytes(check.latest.size_bytes)}` : null}
          {downloading ? ' · 正在下载' : ''}
        </span>
      </span>
    )
  }
  return <span className="text-sm text-muted-foreground">已是最新（{check.latest.version}）。</span>
}

/**
 * Cloud endpoint, model name, and optional API key.
 *
 * The plaintext key lives only in this field until save or clear. It is not
 * written into the snapshot, a notice, or the console. An empty key field
 * omits `cloud_api_key`, which keeps the stored key.
 */
function CloudNarratorForm({
  narrator,
  disabled,
  onBusyChange,
}: {
  narrator: NarratorPrefs | null
  disabled: boolean
  onBusyChange: (busy: boolean) => void
}) {
  const endpointFromServer = narrator?.cloudEndpoint ?? ''
  const modelFromServer = narrator?.cloudModel ?? ''
  const [endpoint, setEndpoint] = useState(endpointFromServer)
  const [cloudModel, setCloudModel] = useState(modelFromServer)
  const [apiKey, setApiKey] = useState('')
  const [busy, setBusy] = useState<'save' | 'clear' | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [saved, setSaved] = useState<'config' | 'cleared' | null>(null)
  const [keyOverride, setKeyOverride] = useState<boolean | null>(null)
  const keySet = keyOverride ?? (narrator?.cloudApiKeySet ?? false)
  const locked = disabled || busy !== null

  useEffect(() => {
    onBusyChange(busy !== null)
    return () => onBusyChange(false)
  }, [busy, onBusyChange])

  useEffect(() => {
    setEndpoint(endpointFromServer)
    setCloudModel(modelFromServer)
  }, [endpointFromServer, modelFromServer])

  useEffect(() => {
    setKeyOverride(null)
  }, [narrator?.cloudApiKeySet])

  function forgetStatus() {
    setError(null)
    setSaved(null)
  }

  async function save() {
    const secret = apiKey
    setBusy('save')
    forgetStatus()
    try {
      await kernel.send({
        op: 'set_narrator_prefs',
        tier: 'cloud',
        cloud_endpoint: endpoint.trim(),
        cloud_model: cloudModel.trim(),
        ...(secret === '' ? {} : { cloud_api_key: secret }),
      })
      setApiKey('')
      if (secret !== '') setKeyOverride(true)
      setSaved('config')
    } catch (failure) {
      setError(reportedFailure(failure, '没有保存云端配置', secret))
    } finally {
      setBusy(null)
    }
  }

  async function clearKey() {
    const secret = apiKey
    setBusy('clear')
    forgetStatus()
    try {
      await kernel.send({
        op: 'set_narrator_prefs',
        tier: 'cloud',
        cloud_api_key: '',
      })
      setApiKey('')
      setKeyOverride(false)
      setSaved('cleared')
    } catch (failure) {
      setError(reportedFailure(failure, '没有清除密钥', secret))
    } finally {
      setBusy(null)
    }
  }

  return (
    <div className="flex flex-col gap-4">
      <Notice tone="warning">
        云端模型可能会有不可预知的延迟，建议优先使用本地端侧模型以获得更稳定的实时过程推送。
      </Notice>
      <Field>
        <FieldLabel htmlFor="narrator-cloud-endpoint">Endpoint URL</FieldLabel>
        <Input
          id="narrator-cloud-endpoint"
          value={endpoint}
          onChange={(event) => {
            setEndpoint(event.target.value)
            forgetStatus()
          }}
          placeholder="https://api.openai.com/v1"
          autoCapitalize="off"
          autoComplete="off"
          spellCheck={false}
          disabled={locked}
          className="font-mono"
        />
      </Field>
      <Field>
        <FieldLabel htmlFor="narrator-cloud-model">Model</FieldLabel>
        <Input
          id="narrator-cloud-model"
          value={cloudModel}
          onChange={(event) => {
            setCloudModel(event.target.value)
            forgetStatus()
          }}
          placeholder="gpt-4.1-mini"
          autoCapitalize="off"
          autoComplete="off"
          spellCheck={false}
          disabled={locked}
          className="font-mono"
        />
      </Field>
      <Field>
        <FieldLabel htmlFor="narrator-cloud-key">API Key</FieldLabel>
        <Input
          id="narrator-cloud-key"
          type="password"
          value={apiKey}
          onChange={(event) => {
            setApiKey(event.target.value)
            forgetStatus()
          }}
          placeholder={keySet ? '已保存密钥，留空保持不变' : '可选'}
          autoCapitalize="off"
          autoComplete="new-password"
          spellCheck={false}
          disabled={locked}
          className="font-mono tracking-wider"
        />
      </Field>
      <div className="flex items-center justify-between gap-3">
        {keySet ? (
          <Button
            type="button"
            size="sm"
            variant="outline"
            onClick={() => void clearKey()}
            disabled={locked}
          >
            {busy === 'clear' ? <Spinner /> : null}
            清除密钥
          </Button>
        ) : (
          <span />
        )}
        <Button type="button" size="sm" onClick={() => void save()} disabled={locked}>
          {busy === 'save' ? <Spinner /> : null}
          保存云端配置
        </Button>
      </div>
      {error === null ? null : <Notice tone="error">{error}</Notice>}
      {saved === 'config' ? <Notice tone="success">已保存云端配置。</Notice> : null}
      {saved === 'cleared' ? <Notice tone="success">已清除密钥。</Notice> : null}
    </div>
  )
}

/** Drop a kernel error that repeats the key the operator just typed. */
function reportedFailure(failure: unknown, fallback: string, secret: string): string {
  const message = failureMessage(failure, fallback)
  if (secret !== '' && message.includes(secret)) return fallback
  return message
}

import { useState } from 'react'
import type { EngineId, EngineStatus, Kernel } from '@/api'
import { DshPluginHint } from '@/components/DshPluginHint'
import { Notice } from '@/components/mizar/notice'
import { Button } from '@/components/ui/button'
import { Spinner } from '@/components/ui/spinner'
import { ENGINE_INSTALL_HINTS } from '@/engines'
import { ENGINE_MARKS } from '@/icons'
import { failureMessage } from '@/lib/utils'
import { AGENTS } from '@/navigation'
import { ChoiceCard } from './ChoiceCard'

/** Which agents this computer can actually reach, and the install for the rest. */
export function AgentStep({
  kernel,
  engines,
  selected,
  onToggle,
  onRefreshState,
}: {
  kernel: Kernel
  engines: EngineStatus[]
  selected: Set<EngineId>
  onToggle: (engine: EngineId) => void
  onRefreshState: () => Promise<void>
}) {
  const [rescanning, setRescanning] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const missing = AGENTS.filter(({ engine }) => {
    const status = engines.find((candidate) => candidate.engine === engine)
    return status?.available !== true
  })

  async function rescan() {
    setRescanning(true)
    setError(null)
    try {
      await kernel.send({ op: 'engine_rescan' })
      await onRefreshState()
    } catch (failure) {
      setError(failureMessage(failure, '刷新列表没有成功'))
    } finally {
      setRescanning(false)
    }
  }

  return (
    <section>
      <div className="flex items-start justify-between gap-4">
        <div className="min-w-0">
          <h2 className="text-xl">选择要使用的 Agent</h2>
          <p className="mt-2 text-sm text-muted-foreground">
            只列出本机已经安装的。没装的可以先跳过，装好之后在对应的 Agent 页面一键配置。
          </p>
        </div>
        <Button size="sm" variant="outline" className="shrink-0" onClick={() => void rescan()} disabled={rescanning}>
          {rescanning ? <Spinner /> : null}
          刷新列表
        </Button>
      </div>

      <div className="mt-4 grid grid-cols-2 gap-2">
        {AGENTS.map(({ engine, name }) => {
          const status = engines.find((candidate) => candidate.engine === engine)
          const available = status?.available ?? false
          const chosen = selected.has(engine)
          const Mark = ENGINE_MARKS[engine]
          return (
            <ChoiceCard
              key={engine}
              disabled={!available}
              className={available ? undefined : 'border-dashed opacity-50'}
              selected={chosen}
              onClick={() => onToggle(engine)}
              icon={<Mark size={22} />}
              title={name}
              detail={available ? (status?.configured ? '已配置' : '已安装') : '本机未检测到'}
            />
          )
        })}
      </div>

      {selected.has('dsh') ? <DshPluginHint className="mt-3" kernel={kernel} /> : null}

      {missing.length === 0 ? null : (
        <div className="mt-4 flex flex-col gap-1">
          {missing.map(({ engine, name }) => (
            <p key={engine} className="text-sm text-muted-foreground">
              {name}：{ENGINE_INSTALL_HINTS[engine]}
            </p>
          ))}
        </div>
      )}

      {error === null ? null : (
        <div className="mt-3">
          <Notice tone="error">{error}</Notice>
        </div>
      )}
    </section>
  )
}

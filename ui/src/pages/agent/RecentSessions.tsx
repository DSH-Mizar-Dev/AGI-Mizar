import { useEffect, useRef, useState } from 'react'
import { GitFork, MessageSquare, Send } from 'lucide-react'
import { AnimatePresence, motion } from 'motion/react'
import { toast } from 'sonner'
import type { EngineId, Kernel, Session } from '@/api'
import { Notice } from '@/components/mizar/notice'
import { Section } from '@/components/mizar/section'
import { StatusDot } from '@/components/mizar/status-dot'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { Spinner } from '@/components/ui/spinner'
import { PAGE_ENTER, SPRING_SNAPPY } from '@/lib/motion'
import { failureMessage } from '@/lib/utils'
import { AGENTS, sessionOnSurface, type AgentSurface, type AgentTab } from '@/navigation'
import { SessionMessages } from './SessionMessages'

interface RecentSessionsProps {
  engine: EngineId
  surface: AgentSurface | null
  sessions: Session[]
  kernel: Kernel
  focusSession?: string
  onFocusSessionConsumed?: () => void
}

/**
 * The last few rows this engine found, with the surface that created them.
 *
 * A GUI-created transcript is still a session. Say "Claude 桌面" / "Codex 桌面"
 * when the source is known, and keep Claude's desktop rows read-only.
 */
/** The rows this page actually lists. The picture-in-picture uses the same set. */
export function visibleAgentSessions(
  engine: EngineId,
  surface: AgentSurface | null,
  sessions: Session[],
): Session[] {
  const tab = tabFor(engine, surface)
  return sessions
    .filter((session) => sessionOnSurface(session, tab) && session.origin === null)
    .sort((left, right) => right.updated_at - left.updated_at)
    .slice(0, 8)
}

export function RecentSessions({
  engine,
  surface,
  sessions,
  kernel,
  focusSession,
  onFocusSessionConsumed,
}: RecentSessionsProps) {
  const rows = visibleAgentSessions(engine, surface, sessions)
  const [open, setOpen] = useState<string | null>(null)
  const [draft, setDraft] = useState('')
  const [sending, setSending] = useState(false)
  const [forking, setForking] = useState<string | null>(null)
  const [sendError, setSendError] = useState<string | null>(null)
  const [forkError, setForkError] = useState<{ key: string; message: string } | null>(null)
  const rowRefs = useRef(new Map<string, HTMLDivElement>())
  const consumedFocus = useRef<string | null>(null)

  useEffect(() => {
    if (focusSession === undefined || focusSession === '') {
      consumedFocus.current = null
      return
    }
    if (consumedFocus.current === focusSession) return
    consumedFocus.current = focusSession
    setOpen(focusSession)
    rowRefs.current.get(focusSession)?.scrollIntoView({ block: 'nearest' })
    onFocusSessionConsumed?.()
  }, [focusSession, onFocusSessionConsumed])

  /** Open this session's transcript, or close it if it is already open. */
  function toggle(sessionKey: string) {
    setOpen(open === sessionKey ? null : sessionKey)
    setDraft('')
    setSendError(null)
    setForkError(null)
  }

  async function send(session: Session) {
    const text = draft.trim()
    if (text === '' || sending) return
    setSending(true)
    setSendError(null)
    setForkError(null)
    try {
      await kernel.send({
        op: session.running ? 'steer' : 'prompt',
        session: session.key,
        text,
      })
      setDraft('')
      setOpen(null)
    } catch (reason) {
      setSendError(failureMessage(reason, '消息没有发出去'))
    } finally {
      setSending(false)
    }
  }

  async function fork(session: Session) {
    if (forking !== null) return
    setForking(session.key)
    setForkError(null)
    setSendError(null)
    try {
      await kernel.send({ op: 'fork', session: session.key, at_seq: 0 })
      toast.success('已创建分叉')
    } catch (reason) {
      setForkError({ key: session.key, message: failureMessage(reason, '分叉失败') })
    } finally {
      setForking(null)
    }
  }

  return (
    <motion.div
      initial={{ opacity: 0, y: 4 }}
      animate={{ opacity: 1, y: 0 }}
      transition={PAGE_ENTER}
    >
      <Section title="最近会话">
        {rows.length === 0 ? (
          <Card className="px-4 py-3">
            <p className="text-sm text-muted-foreground">{emptySessionsCopy(surface)}</p>
          </Card>
        ) : (
          <Card className="gap-0 divide-y py-0">
            {rows.map((session) => {
              const source =
                session.source === 'claude_desktop'
                  ? 'Claude 桌面'
                  : session.source === 'codex_desktop'
                    ? 'Codex 桌面'
                    : null
              const readOnly = session.source === 'claude_desktop'
              const cwd = session.cwd?.split('/').filter(Boolean).at(-1) ?? null
              const expanded = open === session.key
              return (
                <div
                  key={session.key}
                  data-session-key={session.key}
                  ref={(node) => {
                    if (node) rowRefs.current.set(session.key, node)
                    else rowRefs.current.delete(session.key)
                  }}
                >
                  <div className="flex items-start gap-3 px-4 py-3">
                    <StatusDot
                      className="mt-1.5"
                      state={session.running ? 'on' : 'off'}
                      pulse={session.running}
                      label={session.running ? '运行中' : '未在运行'}
                    />
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-2">
                        <button
                          type="button"
                          aria-expanded={expanded}
                          className="min-w-0 cursor-pointer truncate text-left text-sm font-medium underline-offset-2 hover:underline"
                          onClick={() => toggle(session.key)}
                        >
                          {session.title?.trim() || '未命名会话'}
                        </button>
                        {source === null ? null : (
                          <Badge variant="secondary" size="sm">
                            {source}
                          </Badge>
                        )}
                      </div>
                      <div className="mt-0.5 flex gap-2 text-xs text-muted-foreground">
                        {cwd === null ? null : <span className="truncate">{cwd}</span>}
                        {session.model === null ? null : (
                          <span className="truncate">{session.model}</span>
                        )}
                        <span className="ml-auto shrink-0">{relative(session.updated_at)}</span>
                      </div>
                    </div>
                    <div className="flex items-center gap-1">
                      {readOnly ? (
                        <Badge variant="outline" size="sm">
                          只读
                        </Badge>
                      ) : (
                        <>
                          {engine === 'codex' ? (
                            <Button
                              type="button"
                              variant="ghost"
                              size="sm"
                              disabled={forking !== null}
                              onClick={() => void fork(session)}
                            >
                              {forking === session.key ? <Spinner /> : <GitFork />}
                              {forking === session.key ? '分叉中' : '分叉'}
                            </Button>
                          ) : null}
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            aria-expanded={expanded}
                            className={expanded ? 'bg-accent' : undefined}
                            onClick={() => toggle(session.key)}
                          >
                            <MessageSquare />
                            发消息
                          </Button>
                        </>
                      )}
                    </div>
                  </div>
                  <AnimatePresence initial={false}>
                    {expanded ? (
                      <motion.div
                        key="expand"
                        initial={{ height: 0, opacity: 0 }}
                        animate={{ height: 'auto', opacity: 1 }}
                        exit={{ height: 0, opacity: 0 }}
                        transition={SPRING_SNAPPY}
                        className="overflow-hidden"
                      >
                        <div className="border-t bg-muted/40 px-4 py-3">
                          <SessionMessages kernel={kernel} session={session.key} />
                          {/* A Claude desktop transcript is readable but not
                              continuable from here, so the title opens it
                              without offering a send box the row calls 只读. */}
                          {readOnly ? null : (
                            <div className="mt-3 flex gap-2">
                              <Input
                                autoFocus
                                value={draft}
                                onChange={(event) => setDraft(event.target.value)}
                                onKeyDown={(event) => {
                                  if (event.key === 'Enter') void send(session)
                                  if (event.key === 'Escape') setOpen(null)
                                }}
                                placeholder={session.running ? '追加消息…' : '发消息…'}
                                className="min-w-0 flex-1"
                              />
                              <Button
                                type="button"
                                disabled={sending || draft.trim() === ''}
                                onClick={() => void send(session)}
                              >
                                {sending ? <Spinner /> : <Send />}
                                {sending ? '发送中' : '发送'}
                              </Button>
                            </div>
                          )}
                          {sendError !== null ? (
                            <div className="mt-3">
                              <Notice tone="error">{sendError}</Notice>
                            </div>
                          ) : null}
                        </div>
                      </motion.div>
                    ) : null}
                  </AnimatePresence>
                  {forkError !== null && forkError.key === session.key ? (
                    <div className="px-4 pb-3">
                      <Notice tone="error">{forkError.message}</Notice>
                    </div>
                  ) : null}
                </div>
              )
            })}
          </Card>
        )}
      </Section>
    </motion.div>
  )
}

function tabFor(engine: EngineId, surface: AgentSurface | null): AgentTab {
  const name = AGENTS.find((agent) => agent.engine === engine)?.name ?? engine
  return {
    id: surface === null ? engine : `${engine}-${surface}`,
    engine,
    surface,
    name,
  }
}

function emptySessionsCopy(surface: AgentSurface | null): string {
  const place = surface === 'gui' ? '桌面应用' : surface === 'cli' ? '命令行' : 'DSH'
  return `这里还没有会话。在${place}里开始一个会话后会出现在这里。`
}

function relative(at: number): string {
  if (!Number.isFinite(at) || at <= 0) return ''
  const minutes = Math.max(0, Math.floor((Date.now() - at) / 60_000))
  if (minutes < 1) return '刚刚'
  if (minutes < 60) return `${minutes} 分钟前`
  const hours = Math.floor(minutes / 60)
  if (hours < 24) return `${hours} 小时前`
  const days = Math.floor(hours / 24)
  if (days < 30) return `${days} 天前`
  return new Date(at).toLocaleDateString('zh-CN')
}

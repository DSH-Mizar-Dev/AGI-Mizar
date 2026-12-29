import type { EngineId } from './api'

/** GUI and CLI are different surfaces of the same engine. */
export type AgentSurface = 'gui' | 'cli'

/** Which page the content area is showing. Settings and login live in the settings window. */
export type Page =
  | { kind: 'home' }
  | { kind: 'agent'; engine: EngineId; surface: AgentSurface | null }
  | { kind: 'toolbox' }
  /** One tool's own settings surface; `id` is the tool id on the wire. */
  | { kind: 'tool'; id: string }

/**
 * The surfaces an engine's page can switch between; `null` when it has one.
 *
 * GUI is listed first because the segmented control shows it on the left, and
 * it is also the surface a first visit opens. A later visit opens whatever
 * the person last had open.
 */
export const ENGINE_SURFACES: Record<EngineId, AgentSurface[] | null> = {
  dsh: null,
  claude: null,
  codex: ['gui', 'cli'],
  opencode: null,
  grok: null,
  antigravity: null,
}

/**
 * One row in the sidebar the previous window used, and the shape the session
 * filter still reads.
 *
 * The backend still has three engines. Claude is one unified surface across
 * Desktop and CLI; Codex still exposes a GUI transcript surface and a CLI one.
 */
export interface AgentTab {
  id: string
  engine: EngineId
  surface: AgentSurface | null
  name: string
}

export const AGENT_TABS: AgentTab[] = [
  { id: 'dsh', engine: 'dsh', surface: null, name: 'DSH' },
  { id: 'claude', engine: 'claude', surface: null, name: 'Claude Code' },
  { id: 'codex-gui', engine: 'codex', surface: 'gui', name: 'Codex GUI' },
  { id: 'codex-cli', engine: 'codex', surface: 'cli', name: 'Codex CLI' },
  { id: 'opencode', engine: 'opencode', surface: null, name: 'OpenCode' },
  { id: 'grok', engine: 'grok', surface: null, name: 'Grok' },
  { id: 'antigravity', engine: 'antigravity', surface: null, name: 'Antigravity' },
]

export type AgentTabId = (typeof AGENT_TABS)[number]['id']

/** The tab a page id names. The id is the source of truth on the wire. */
export function agentTab(id: string): AgentTab {
  if (id === 'claude-gui' || id === 'claude-cli') {
    return AGENT_TABS.find((tab) => tab.id === 'claude') ?? AGENT_TABS[0]!
  }
  return AGENT_TABS.find((tab) => tab.id === id) ?? AGENT_TABS[0]!
}

/** The tab shape the session filter reads, for one engine and surface. */
export function agentTabOf(engine: EngineId, surface: AgentSurface | null): AgentTab {
  const name = AGENTS.find((agent) => agent.engine === engine)?.name ?? engine
  return { id: surface ? `${engine}-${surface}` : engine, engine, surface, name }
}

/**
 * Whether a session belongs to this surface.
 *
 * `source` is the desktop adapter's answer: `codex_desktop` and
 * `claude_desktop` are GUI-owned transcripts. Everything else is the CLI
 * surface, including old rows that predate the field.
 */
export function sessionOnSurface(
  session: { key: string; source: string | null },
  tab: AgentTab,
): boolean {
  if (!session.key.startsWith(`${tab.engine}:`)) return false
  if (tab.surface === null) return true
  const isGui = session.source === `${tab.engine}_desktop`
  return tab.surface === 'gui' ? isGui : !isGui
}

/**
 * The three engines, for screens that configure engines rather than surfaces
 * (first-run setup, the menu bar panel).
 */
export const AGENTS: { engine: EngineId; name: string }[] = [
  { engine: 'dsh', name: 'DSH' },
  { engine: 'claude', name: 'Claude Code' },
  { engine: 'codex', name: 'Codex' },
  { engine: 'opencode', name: 'OpenCode' },
  { engine: 'grok', name: 'Grok' },
  { engine: 'antigravity', name: 'Antigravity' },
]

/** Whether two pages point at the same place. */
export function samePage(a: Page, b: Page): boolean {
  if (a.kind !== b.kind) return false
  if (a.kind === 'agent' && b.kind === 'agent') {
    return a.engine === b.engine && a.surface === b.surface
  }
  if (a.kind === 'tool' && b.kind === 'tool') return a.id === b.id
  return true
}

/** Whether the toolbox is the current place, including one tool's page. */
export function inToolbox(page: Page): boolean {
  return page.kind === 'toolbox' || page.kind === 'tool'
}

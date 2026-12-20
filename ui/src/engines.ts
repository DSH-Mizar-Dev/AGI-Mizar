import type { EngineId } from './api'

/**
 * The facts about the three agents that are the same wherever they are shown.
 *
 * The guide and the agent pages both have to say "this one is not here" and
 * "this one needs a plugin", and they must say it the same way — one copy, so
 * the two screens cannot drift.
 */

/**
 * The oldest plugin this window can use.
 *
 * Mirrors `DSH_PLUGIN_MIN_VERSION` in `crates/agi-protocol/src/api.rs`: the
 * kernel uses its copy to decide whether an installed plugin is compatible and
 * the window uses this one before the first snapshot arrives. This is a floor,
 * not the version to install — see `DSH_PLUGIN_INSTALL_VERSION`.
 */
export const DSH_PLUGIN_VERSION = '0.9.0'

/** The version the printed install command asks npm for. */
export const DSH_PLUGIN_INSTALL_VERSION = '0.9.4'

/** The three desktops the shell reports on `<html data-platform>`. */
export type UiPlatform = 'macos' | 'windows' | 'linux'

/**
 * Which desktop this page is running on, in a form that also works in a test.
 *
 * The shell paints the answer before React mounts; a page opened in a browser
 * outside the shell only has its user agent, and a Node test has neither, which
 * is why the last resort is `linux` rather than a throw.
 */
export function currentPlatform(): UiPlatform {
  if (typeof document !== 'undefined') {
    const painted = document.documentElement?.dataset.platform
    if (painted === 'macos' || painted === 'windows' || painted === 'linux') return painted
  }
  if (typeof navigator !== 'undefined') {
    const agent = navigator.userAgent
    if (agent.includes('Windows')) return 'windows'
    if (agent.includes('Macintosh') || agent.includes('Mac OS X')) return 'macos'
  }
  return 'linux'
}

/**
 * The DSH profile the plugin belongs in.
 *
 * DSH's desktop app owns `desktop`; on Linux the harness is driven through
 * `dsh web`, whose profile is `web`, so a command copied from the window has to
 * name the profile the person actually has.
 */
export function dshPluginProfile(platform: UiPlatform): 'web' | 'desktop' {
  return platform === 'linux' ? 'web' : 'desktop'
}

/**
 * What a person pastes into the DSH terminal to add it.
 *
 * The same npm package and profile the one-click install drives; a manual
 * fallback that installed from a GitHub tag would be a second, differently
 * upgraded copy of the plugin.
 */
export function dshPluginCommand(platform: UiPlatform = currentPlatform()): string {
  return `dsh plugin --profile ${dshPluginProfile(platform)} add dsh-mizar@${DSH_PLUGIN_INSTALL_VERSION}`
}

/** One line each: what to install before this window can use the agent. */
export const ENGINE_INSTALL_HINTS: Record<EngineId, string> = {
  dsh: '先安装 DeepSeek Harness（其中带 dsh 命令行），再回到这里重新检测。',
  claude: '在终端运行 npm install -g @anthropic-ai/claude-code，再回到这里重新检测。',
  codex: '安装 ChatGPT 应用，或在终端运行 npm i -g @openai/codex，再回到这里重新检测。',
  opencode: '安装 OpenCode 桌面端，或运行 opencode 并保持后台服务启动。',
  grok: '安装 Grok Build CLI（grok），并在终端完成登录。',
  antigravity: '安装 Antigravity CLI（agy），并在终端完成登录。',
}

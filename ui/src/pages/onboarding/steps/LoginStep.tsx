import { useState, type FormEvent } from 'react'
import { Check } from 'lucide-react'
import type { AccountUser, Kernel } from '@/api'
import { Notice } from '@/components/mizar/notice'
import { Button } from '@/components/ui/button'
import { Field, FieldGroup, FieldLabel, FieldSeparator } from '@/components/ui/field'
import { Input } from '@/components/ui/input'
import { Spinner } from '@/components/ui/spinner'
import { quitApp, shellAvailable, shellFailure } from '@/shell'

/** The phone app's current distribution channels; the guide links to both. */
const MOBILE_APP_TESTFLIGHT = 'https://testflight.apple.com/join/MyaqdT1z'
const MOBILE_APP_ANDROID = 'https://github.com/DSH-Mizar-Dev/DSH-Mizar-Android/releases'

export function LoginStep({
  kernel,
  account,
  serverConnected,
  busy,
  error,
  onLogin,
  onGithubStart,
  onGithubExchange,
  onAppleStart,
  onAppleExchange,
}: {
  kernel: Kernel
  account: AccountUser | null
  serverConnected: boolean
  busy: boolean
  error: string | null
  onLogin: (identifier: string, password: string) => Promise<void>
  onGithubStart: () => Promise<void>
  onGithubExchange: (handoff: string) => Promise<void>
  onAppleStart: () => Promise<void>
  onAppleExchange: (handoff: string) => Promise<void>
}) {
  const [identifier, setIdentifier] = useState('')
  const [password, setPassword] = useState('')
  const [codeStarted, setCodeStarted] = useState<'github' | 'apple' | null>(null)
  const [handoff, setHandoff] = useState('')
  const [quitting, setQuitting] = useState(false)
  const [quitError, setQuitError] = useState<string | null>(null)

  async function submit(event: FormEvent) {
    event.preventDefault()
    if (identifier.trim() === '' || password === '') return
    await onLogin(identifier.trim(), password)
    setPassword('')
  }

  async function quit() {
    setQuitting(true)
    setQuitError(null)
    try {
      await quitApp()
    } catch (failure) {
      setQuitError(shellFailure(failure))
      setQuitting(false)
    }
  }

  return (
    <section>
      <h2 className="text-xl">登录账户</h2>
      <p className="mt-2 text-sm text-muted-foreground">
        手机端与这台电脑登录同一个账户，就能互相找到。这里没有配对码这一步。
      </p>

      {account === null ? (
        <form className="mt-4" onSubmit={submit}>
          <FieldGroup className="gap-4">
            <Field>
              <FieldLabel htmlFor="onboarding-identifier">邮箱或用户名</FieldLabel>
              <Input
                id="onboarding-identifier"
                value={identifier}
                onChange={(event) => setIdentifier(event.target.value)}
                autoComplete="username"
                autoCapitalize="off"
                spellCheck={false}
              />
            </Field>
            <Field>
              <FieldLabel htmlFor="onboarding-password">密码</FieldLabel>
              <Input
                id="onboarding-password"
                type="password"
                value={password}
                onChange={(event) => setPassword(event.target.value)}
                autoComplete="current-password"
              />
            </Field>
          </FieldGroup>

          <div className="mt-4 flex items-center gap-3">
            <Button type="submit" disabled={busy || identifier.trim() === '' || password === ''}>
              {busy ? <Spinner /> : null}
              登录
            </Button>
            <span className="text-sm text-muted-foreground">
              服务器连接：{serverConnected ? '已连接' : '未连接'}
            </span>
          </div>

          {error === null ? null : (
            <div className="mt-3">
              <Notice tone="error">{error}</Notice>
            </div>
          )}

          <FieldSeparator className="my-4">或</FieldSeparator>

          <div className="flex flex-col gap-2">
            <Button
              variant="outline"
              disabled={busy}
              onClick={() => {
                void onGithubStart()
                setCodeStarted('github')
              }}
            >
              使用 GitHub 登录
            </Button>
            <Button
              variant="outline"
              disabled={busy}
              onClick={() => {
                void onAppleStart()
                setCodeStarted('apple')
              }}
            >
              使用 Apple 登录
            </Button>
          </div>

          {codeStarted === null ? null : (
            <div className="mt-3 rounded-xl border p-4">
              <p className="text-sm text-muted-foreground">
                浏览器里完成 {codeStarted === 'apple' ? 'Apple' : 'GitHub'} 授权后，页面会给出一个
                <code>MZ-XXXX-XXXX</code> 代码，粘贴到这里完成登录。
              </p>
              <div className="mt-3 flex gap-2">
                <Input
                  value={handoff}
                  onChange={(event) => setHandoff(event.target.value.toUpperCase())}
                  placeholder="MZ-XXXX-XXXX"
                  spellCheck={false}
                  className="font-mono tracking-wider uppercase"
                />
                <Button
                  disabled={busy || handoff.trim().length < 5}
                  onClick={() =>
                    void (codeStarted === 'apple' ? onAppleExchange(handoff.trim()) : onGithubExchange(handoff.trim()))
                  }
                >
                  完成
                </Button>
              </div>
            </div>
          )}
        </form>
      ) : (
        <div className="mt-4 rounded-xl border px-4 py-3">
          <div className="flex items-center gap-2 text-sm">
            <Check className="size-3.5" aria-hidden />
            已登录为 {account.username}
          </div>
          <p className="mt-1 text-sm text-muted-foreground">
            手机端用同一个账户登录后，就能在这台电脑的会话里远程操作。也可以直接点下一步。
          </p>
        </div>
      )}

      <div className="mt-5 rounded-xl border px-4 py-3">
        <div className="text-sm">下载手机端 DSH Mizar 配合使用</div>
        <p className="mt-0.5 text-sm text-muted-foreground">
          手机与这台电脑登录同一个账户后，就能查看并操控这里的会话。iOS 通过 TestFlight
          分发，Android 直接安装 APK。
        </p>
        <div className="mt-3 flex flex-col gap-3">
          <div className="flex items-start justify-between gap-4">
            <div className="min-w-0">
              <div className="text-sm">iPhone / iPad</div>
              <p className="mt-0.5 selectable font-mono text-footnote break-all text-muted-foreground">
                {MOBILE_APP_TESTFLIGHT}
              </p>
            </div>
            <Button
              size="sm"
              variant="outline"
              className="shrink-0"
              onClick={() => void kernel.send({ op: 'open_external', url: MOBILE_APP_TESTFLIGHT })}
            >
              打开 TestFlight 链接 ↗
            </Button>
          </div>
          <div className="flex items-start justify-between gap-4">
            <div className="min-w-0">
              <div className="text-sm">Android</div>
              <p className="mt-0.5 selectable font-mono text-footnote break-all text-muted-foreground">
                {MOBILE_APP_ANDROID}
              </p>
            </div>
            <Button
              size="sm"
              variant="outline"
              className="shrink-0"
              onClick={() => void kernel.send({ op: 'open_external', url: MOBILE_APP_ANDROID })}
            >
              打开下载页 ↗
            </Button>
          </div>
        </div>
      </div>

      <div className="mt-6 flex items-center gap-3">
        <Button
          variant="ghost"
          size="sm"
          onClick={() => void quit()}
          disabled={quitting || !shellAvailable()}
          title={shellAvailable() ? undefined : '仅桌面窗口可用'}
        >
          {quitting ? <Spinner /> : null}
          退出应用
        </Button>
        {shellAvailable() ? null : <span className="text-sm text-muted-foreground">仅桌面窗口可用</span>}
        {quitError === null ? null : <Notice tone="error">{quitError}</Notice>}
      </div>
    </section>
  )
}

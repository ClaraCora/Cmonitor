import { useState } from "react"
import { Glass } from "glisse"
import { Eye, EyeOff } from "lucide-react"

import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { api } from "@/lib/api"

/** lucide removed brand marks in v1, and the GitHub logo is what makes this
 *  button recognisable at a glance. */
function GithubMark() {
  return (
    <svg viewBox="0 0 16 16" fill="currentColor" aria-hidden className="size-4">
      <path d="M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27s1.36.09 2 .27c1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.01 8.01 0 0 0 16 8c0-4.42-3.58-8-8-8Z" />
    </svg>
  )
}

// The hub redirects a failed GitHub sign-in back here with the reason attached,
// so it is readable in context rather than as a bare 401 page.
function callbackError(): string {
  const reason = new URLSearchParams(location.search).get("login_error")
  if (reason) history.replaceState({}, "", location.pathname)
  return reason ?? ""
}

export function Login({ siteName, github, passwordEnabled, onDone }: { siteName: string; github: boolean; passwordEnabled: boolean; onDone: () => void }) {
  const [password, setPassword] = useState("")
  const [showPassword, setShowPassword] = useState(false)
  const [error, setError] = useState(callbackError)
  const [busy, setBusy] = useState(false)

  async function submit(e: React.FormEvent) {
    e.preventDefault()
    if (busy) return
    setBusy(true)
    setError("")
    try {
      await api("/auth/login", { method: "POST", body: JSON.stringify({ password }) })
      onDone()
    } catch (err) {
      setError((err as Error).message)
    } finally {
      setBusy(false)
    }
  }

  return (
    <main className="grid min-h-svh place-items-center p-4 sm:p-6">
      <Glass variant="regular" className="admin-login-glass flex w-full max-w-sm flex-col gap-5 rounded-2xl border p-6 sm:p-8">
        <header className="flex items-center gap-3 border-b border-(--admin-divider) pb-5">
          <img src={`${import.meta.env.BASE_URL}favicon.svg`} alt="" width={44} height={44} className="size-11 shrink-0 rounded-xl" />
          <div className="min-w-0">
            <p className="mb-0.5 truncate text-sm text-muted-foreground" title={siteName}>{siteName}</p>
            <h1 className="text-2xl font-semibold tracking-tight">登录后台</h1>
          </div>
        </header>

        {error && (
          <p role="alert" data-tone="error" className="admin-notice px-3 py-2 text-sm">{error}</p>
        )}

        {github && (
          <Button asChild className="w-full">
            <a href="/api/auth/github">
              <GithubMark /> 使用 GitHub 登录
            </a>
          </Button>
        )}

        {passwordEnabled && <form onSubmit={submit} className="space-y-3">
          <div className="space-y-1.5">
            <Label htmlFor="password" className="text-xs">应急密码</Label>
            <div className="relative">
              <Input
                id="password"
                type={showPassword ? "text" : "password"}
                className="h-11 pe-12"
                name="password"
                required
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                autoComplete="current-password"
              />
              <Button type="button" variant="ghost" size="icon" className="absolute inset-y-0 end-0 size-11"
                aria-label="显示密码" aria-pressed={showPassword} onClick={() => setShowPassword(value => !value)}>
                {showPassword ? <EyeOff aria-hidden="true" /> : <Eye aria-hidden="true" />}
              </Button>
            </div>
          </div>
          <Button type="submit" variant={github ? "outline" : "default"} className="w-full" disabled={busy}>
            {busy ? "登录中…" : "登录"}
          </Button>
        </form>}
        {!passwordEnabled && <p className="text-sm text-muted-foreground">应急密码登录已关闭。{github ? "请使用 GitHub 登录。" : "请由服务器管理员恢复登录配置。"}</p>}
      </Glass>
    </main>
  )
}

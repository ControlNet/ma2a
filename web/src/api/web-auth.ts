import ky, { HTTPError } from "ky"
import { z } from "zod"

export const CsrfCookieNameSchema = z.string().regex(/^ma2a_csrf(?:_[0-9a-f]+)?$/)

const LoginResponseSchema = z
  .strictObject({
    csrf_token: z.string().regex(/^[0-9a-f]{64}$/),
    csrf_cookie: CsrfCookieNameSchema.optional(),
  })
  .readonly()

const CsrfTokenSchema = z.string().regex(/^[0-9a-f]{64}$/)
const CSRF_COOKIE = "ma2a_csrf"
const sessionCsrfCookies = new WeakMap<WebSession, string>()

function csrfCookieName(session?: WebSession): string {
  const scoped = session === undefined ? undefined : sessionCsrfCookies.get(session)
  if (scoped !== undefined) return scoped
  if (typeof document !== "undefined") {
    const content = document
      .querySelector('meta[name="ma2a-csrf-cookie"]')
      ?.getAttribute("content")
      ?.trim()
    const parsed = CsrfCookieNameSchema.safeParse(content)
    if (parsed.success) return parsed.data
  }
  return CSRF_COOKIE
}

function rememberCsrfCookieName(cookieName: string): void {
  if (typeof document === "undefined") return
  const existing = document.querySelector('meta[name="ma2a-csrf-cookie"]')
  if (existing !== null) {
    existing.setAttribute("content", cookieName)
    return
  }
  if (document.head === null) return
  const meta = document.createElement("meta")
  meta.name = "ma2a-csrf-cookie"
  meta.content = cookieName
  document.head.appendChild(meta)
}

const http = ky.create({
  credentials: "same-origin",
  retry: 0,
  timeout: 5_000,
})

export class WebAuthenticationError extends Error {
  readonly name = "WebAuthenticationError"

  constructor(readonly cause: unknown) {
    super("The Runtime did not accept this sign-in attempt")
  }
}

export type WebSession = {
  readonly csrfToken: string
}

export function adoptCsrfCookieName(cookieName: string, session?: WebSession): void {
  const parsed = CsrfCookieNameSchema.parse(cookieName)
  rememberCsrfCookieName(parsed)
  if (session !== undefined) {
    sessionCsrfCookies.set(session, parsed)
  }
}

function splitCookiePair(part: string): readonly [string, string] {
  const trimmed = part.trim()
  const equals = trimmed.indexOf("=")
  return equals === -1 ? [trimmed, ""] : [trimmed.slice(0, equals), trimmed.slice(equals + 1)]
}

export function currentWebSession(session?: WebSession): WebSession | undefined {
  const csrfCookie = csrfCookieName(session)
  const tokens = document.cookie
    .split(";")
    .map(splitCookiePair)
    .filter(([name]) => name === csrfCookie)
    .map(([, value]) => CsrfTokenSchema.safeParse(value))
  if (tokens.length !== 1) {
    return undefined
  }
  const token = tokens[0]
  if (token?.success !== true) return undefined
  const current: WebSession = { csrfToken: token.data }
  sessionCsrfCookies.set(current, csrfCookie)
  return current
}

export async function loginAndTouchSession(password: string): Promise<WebSession> {
  try {
    const payload: unknown = await http
      .post(new URL("/api/v1/web/auth/login", window.location.origin), {
        json: { password },
      })
      .json()
    const session = LoginResponseSchema.parse(payload)
    await http.post(new URL("/api/v1/web/session/touch", window.location.origin), {
      headers: { "x-csrf-token": session.csrf_token },
    })
    const webSession: WebSession = { csrfToken: session.csrf_token }
    if (session.csrf_cookie !== undefined) {
      adoptCsrfCookieName(session.csrf_cookie, webSession)
    }
    return webSession
  } catch (error) {
    throw new WebAuthenticationError(error)
  }
}

/**
 * Logs `session` out. `signedIn` tells whether the page is still signed in with it, read when
 * the answer arrives.
 */
export async function logoutSession(
  session: WebSession,
  signedIn: () => boolean = () => true,
): Promise<void> {
  try {
    await postLogout(session.csrfToken)
  } catch (error) {
    // Another tab may have signed in again since this page loaded, replacing the session cookie
    // with one whose CSRF token this page never saw. The browser's current session is still
    // valid then, so log it out with the token its cookie carries instead of reporting success.
    // A page that has signed in again since sending the request owns that session now, and a
    // late refusal never logs it out.
    const current = currentWebSession(session)
    if (
      error instanceof HTTPError &&
      error.response.status === 403 &&
      signedIn() &&
      current !== undefined &&
      current.csrfToken !== session.csrfToken
    ) {
      try {
        await postLogout(current.csrfToken)
        return
      } catch (retry) {
        throw new WebAuthenticationError(retry)
      }
    }
    throw new WebAuthenticationError(error)
  }
}

/**
 * Whether a failed logout found the session already gone, so the page may sign out.
 *
 * The Runtime answers 401 only for a session that no longer exists; any other refusal, 403
 * for a stale CSRF token included, leaves the browser's session live.
 */
export function sessionIsGone(error: unknown): boolean {
  const cause = error instanceof WebAuthenticationError ? error.cause : error
  return cause instanceof HTTPError && cause.response.status === 401
}

async function postLogout(csrfToken: string): Promise<void> {
  await http.post(new URL("/api/v1/web/auth/logout", window.location.origin), {
    headers: { "x-csrf-token": csrfToken },
  })
}

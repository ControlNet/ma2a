import { type ReactNode, useRef, useState } from "react"

import { mutationFailureText } from "../api/mutations"
import { Inspector } from "../components/inspector"
import { ThemeToggle } from "../components/theme-toggle"
import { Button, Card, Pill, Section } from "../components/ui"
import type { RuntimeActions } from "../runtime-actions"
import type { RuntimeViewData } from "../view-model"
import { type Boundary, TrustChain } from "../viz/trust-chain"

const SECRETS = ["Password", "Invitation ticket secret", "Endpoint and Space private keys"]

/**
 * Rows follow SECRETS. Retention is the question, not handling: a password does
 * pass through the browser on sign-in, and protected storage keeps only an
 * Argon2id verifier, never the password itself.
 */
const BOUNDARIES: readonly Boundary[] = [
  {
    name: "Browser",
    guard: "host-only HttpOnly cookie",
    presence: ["transient", "never", "never"],
  },
  {
    name: "Loopback HTTP",
    guard: "same-origin, Host pinned",
    presence: ["transient", "never", "never"],
  },
  {
    name: "Private IPC",
    guard: "current-user UID or SID",
    presence: ["transient", "transient", "never"],
  },
  {
    name: "Runtime memory",
    guard: "zeroized after use",
    presence: ["transient", "transient", "transient"],
  },
  {
    name: "Protected storage",
    guard: "verifier and digests only",
    presence: ["never", "never", "retained"],
  },
  {
    name: "Owner-only file",
    guard: "written once on request",
    presence: ["never", "retained", "never"],
  },
]

export function SettingsScreen({
  runtime,
}: {
  readonly runtime: RuntimeViewData | undefined
}): ReactNode {
  return (
    <Section title="Settings">
      <Card label="Secret retention">
        <div className="scroll-x">
          <TrustChain boundaries={BOUNDARIES} secrets={SECRETS} />
        </div>
        <ul className="trust-legend">
          <li>
            <span aria-hidden="true" className="trust__mark trust__mark--retained" />
            retained here
          </li>
          <li>
            <span aria-hidden="true" className="trust__mark trust__mark--transient" />
            handled in passing, not kept
          </li>
          <li>
            <span aria-hidden="true" className="trust__mark trust__mark--never" />
            never present
          </li>
        </ul>
      </Card>
      <div className="split">
        <Card label="Appearance">
          <ThemeToggle />
          <p className="field__help">Follows the system until you pick one.</p>
        </Card>
        <Card label="Password recovery">
          <p className="field__help">A reset revokes every prior session.</p>
          <div className="command">
            <code className="command__line">ma2a ui init</code>
            <code className="command__line">ma2a ui revoke-all</code>
          </div>
        </Card>
        <Card label="Browser storage">
          <p className="field__help">
            No password, bearer token, verifier, invite secret or key material in localStorage,
            sessionStorage or a URL.
          </p>
          <div className="cluster">
            <Pill tone="accent">{runtime?.uiAuth.active_sessions ?? "unknown"} active session</Pill>
          </div>
        </Card>
      </div>
    </Section>
  )
}

export function SettingsInspector({
  runtime,
  actions,
  onLogout,
  onSessionsRevoked,
}: {
  readonly runtime: RuntimeViewData | undefined
  readonly actions: RuntimeActions | undefined
  readonly onLogout: (() => Promise<void>) | undefined
  readonly onSessionsRevoked: (() => void) | undefined
}): ReactNode {
  const [message, setMessage] = useState<string | undefined>()
  const [pendingAction, setPendingAction] = useState<"logout" | "revoke" | null>(null)
  const pendingRef = useRef(false)
  const logout = (): void => {
    if (onLogout === undefined || pendingRef.current) return
    pendingRef.current = true
    setPendingAction("logout")
    void onLogout().then(
      () => undefined,
      () => {
        pendingRef.current = false
        setPendingAction(null)
        setMessage("The current session could not be logged out.")
      },
    )
  }
  const revokeAll = (): void => {
    if (actions === undefined || pendingRef.current) return
    pendingRef.current = true
    setPendingAction("revoke")
    setMessage("Revoking sessions…")
    void actions.revokeSessions().then(
      () => {
        pendingRef.current = false
        setPendingAction(null)
        setMessage("All browser sessions were revoked. Sign in again.")
        onSessionsRevoked?.()
      },
      (error: unknown) => {
        pendingRef.current = false
        setPendingAction(null)
        setMessage(
          mutationFailureText(
            error,
            "No answer came back, so sessions may already be revoked.",
            "Sessions could not be revoked.",
          ),
        )
      },
    )
  }
  const busy = pendingAction !== null
  return (
    <Inspector eyebrow="Session" title="This browser session">
      <Card label="Cookie boundary">
        <div className="cluster">
          <Pill tone="accent">host-only</Pill>
          <Pill tone="accent">HttpOnly</Pill>
          <Pill tone="accent">SameSite=Strict</Pill>
          <Pill tone="accent">CSRF per session</Pill>
        </div>
        <p className="field__help">
          Active sessions: {runtime?.uiAuth.active_sessions ?? "unknown"}.
        </p>
      </Card>
      <div className="cluster">
        <Button disabled={onLogout === undefined || busy} onClick={logout}>
          {pendingAction === "logout" ? "Logging out…" : "Log out"}
        </Button>
        <Button disabled={actions === undefined || busy} onClick={revokeAll} variant="danger">
          {pendingAction === "revoke" ? "Revoking…" : "Revoke all sessions"}
        </Button>
      </div>
      {message === undefined ? null : (
        <p className="field__help" role="status">
          {message}
        </p>
      )}
    </Inspector>
  )
}

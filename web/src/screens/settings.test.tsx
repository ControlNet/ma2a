import "@testing-library/jest-dom/vitest"

import { render, screen } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { expect, test, vi } from "vitest"

import { RuntimeMutationRejectedError } from "../api/mutations"
import { ONE_RUNTIME_FIXTURE } from "../test/fixtures"
import { runtimeActions } from "./actions.fixture"
import { SettingsInspector, SettingsScreen } from "./settings"

test("revoke all forces local sign-out without calling authenticated logout", async () => {
  const user = userEvent.setup()
  const actions = runtimeActions()
  const onLogout = vi.fn(() => Promise.resolve())
  const onSessionsRevoked = vi.fn()
  render(
    <SettingsInspector
      actions={actions}
      onLogout={onLogout}
      onSessionsRevoked={onSessionsRevoked}
      runtime={ONE_RUNTIME_FIXTURE}
    />,
  )

  await user.click(screen.getByRole("button", { name: "Revoke all sessions" }))

  expect(actions.revokeSessions).toHaveBeenCalledOnce()
  expect(onSessionsRevoked).toHaveBeenCalledOnce()
  expect(onLogout).not.toHaveBeenCalled()
})

test("the trust boundary is about retention, and says so about the password", () => {
  render(<SettingsScreen runtime={ONE_RUNTIME_FIXTURE} />)

  const browser = screen.getByRole("columnheader", { name: /Browser/ })
  expect(browser).toBeInTheDocument()
  expect(screen.getAllByText("handled transiently, not retained").length).toBeGreaterThan(0)
  expect(screen.getAllByText("retained here").length).toBeGreaterThan(0)
  expect(screen.getByText("ma2a ui init")).toBeInTheDocument()
  expect(screen.getByText(/handled in passing, not kept/)).toBeInTheDocument()
})

test.each([
  [new TypeError("Failed to fetch"), "No answer came back, so sessions may already be revoked."],
  [
    new RuntimeMutationRejectedError("conflict", "Wait for the current rotation to finish."),
    "Wait for the current rotation to finish.",
  ],
  [new RuntimeMutationRejectedError("conflict"), "Sessions could not be revoked."],
])(
  "revoke all reports indeterminate, remediated, and definite failures: %s",
  async (error, expected) => {
    const user = userEvent.setup()
    const actions = { ...runtimeActions(), revokeSessions: async () => Promise.reject(error) }
    render(
      <SettingsInspector
        actions={actions}
        onLogout={undefined}
        onSessionsRevoked={undefined}
        runtime={ONE_RUNTIME_FIXTURE}
      />,
    )

    await user.click(screen.getByRole("button", { name: "Revoke all sessions" }))

    expect(await screen.findByText(expected)).toBeInTheDocument()
  },
)

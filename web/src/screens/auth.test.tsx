import "@testing-library/jest-dom/vitest"

import { fireEvent, render, screen } from "@testing-library/react"
import { expect, test } from "vitest"

import { LoginScreen, SetupScreen } from "./auth"

test("auth screens show the active browser host instead of a hardcoded loopback address", () => {
  const { unmount } = render(<LoginScreen />)
  expect(screen.getByText(`Runtime Console · ${window.location.hostname}`)).toBeInTheDocument()
  unmount()

  render(<SetupScreen />)
  expect(screen.getByText(`Runtime Console · ${window.location.hostname}`)).toBeInTheDocument()
})

test("a sign-in still in flight is not sent again", () => {
  let attempts = 0
  const onLogin = (): Promise<void> => {
    attempts += 1
    return new Promise<void>(() => undefined)
  }
  render(<LoginScreen onLogin={onLogin} />)
  fireEvent.change(screen.getByLabelText("Password"), {
    target: { value: "browser-login-password-9!" },
  })
  const form = screen.getByLabelText("Password").closest("form")
  if (form === null) throw new Error("the password sits in a form")

  fireEvent.submit(form)
  fireEvent.submit(form)

  expect(attempts).toBe(1)
})

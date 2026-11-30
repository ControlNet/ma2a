import "@testing-library/jest-dom/vitest"

import { act, render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, expect, test, vi } from "vitest"

import { App } from "./app"
import { ONE_RUNTIME_FIXTURE } from "./test/fixtures"
import { controllers, holdControllers } from "./test/runtime-controller-fakes"

afterEach(() => {
  controllers.length = 0
  vi.restoreAllMocks()
  Reflect.deleteProperty(document, "cookie")
  window.history.replaceState(null, "", "/")
})

function stubSpaceServer(dropFirst: boolean) {
  const observedIds: string[] = []
  const committed = new Map<string, { space_id: string; name: string; member_count: number }>()
  let shouldDrop = dropFirst
  vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init): Promise<Response> => {
    const request = new Request(input, init)
    const path = new URL(request.url).pathname
    if (path === "/api/v1/web/auth/login") return Response.json({ csrf_token: "ef".repeat(32) })
    if (path === "/api/v1/web/session/touch") return new Response(null, { status: 204 })
    const command = (await request.json()) as { request_id: string; name: string }
    observedIds.push(command.request_id)
    let space = committed.get(command.request_id)
    if (space === undefined) {
      space = {
        space_id: (committed.size + 1).toString(16).padStart(64, "0"),
        name: command.name,
        member_count: 1,
      }
      committed.set(command.request_id, space)
    }
    if (shouldDrop) {
      shouldDrop = false
      throw new TypeError("Failed to fetch")
    }
    return Response.json({
      version: 1,
      request_id: command.request_id,
      revision: 12,
      result: { type: "space_created", payload: space },
    })
  })
  return { observedIds, committed }
}

function setCsrfCookie(token = "cd".repeat(32)): void {
  Object.defineProperty(document, "cookie", { configurable: true, value: `ma2a_csrf=${token}` })
}

// Retrying an unresolved Space creation in the same page (either by submitting the same name or
// via the explicit retry button) must reuse the original request ID so the server creates one Space.
test.each(["form", "button"] as const)(
  "retrying a failed Space creation in the same page reuses the original request ID (%s)",
  async (method) => {
    setCsrfCookie()
    const server = stubSpaceServer(true)
    window.history.replaceState(null, "", "/spaces")
    holdControllers()
    const user = userEvent.setup()

    render(<App />)
    act(() => controllers[0]?.onRuntime(ONE_RUNTIME_FIXTURE))
    const form = within(screen.getByRole("form", { name: "Create a Space" }))
    await user.type(form.getByLabelText("Name"), "Staging")
    await user.click(form.getByRole("button", { name: "Create" }))
    expect(await form.findByText(/may already exist.*same name/)).toBeInTheDocument()
    expect(await screen.findByText(/Unresolved request for “Staging”/)).toBeInTheDocument()

    if (method === "button") {
      await user.click(screen.getByRole("button", { name: "Retry pending creation" }))
    } else {
      await user.click(form.getByRole("button", { name: "Create" }))
    }
    expect(await form.findByText("Space created by the Runtime.")).toBeInTheDocument()

    expect(screen.queryByText(/Unresolved request for/)).not.toBeInTheDocument()
    expect(server.observedIds).toHaveLength(2)
    expect(server.observedIds[1]).toBe(server.observedIds[0])
    expect(server.committed.size).toBe(1)
  },
)

// Starting a new creation clears the unresolved record so submitting the same name uses a new ID.
test("discarding an unresolved Space creation lets the same name start a new Space", async () => {
  setCsrfCookie()
  const server = stubSpaceServer(true)
  window.history.replaceState(null, "", "/spaces")
  holdControllers()
  const user = userEvent.setup()

  render(<App />)
  act(() => controllers[0]?.onRuntime(ONE_RUNTIME_FIXTURE))
  const form = within(screen.getByRole("form", { name: "Create a Space" }))
  await user.type(form.getByLabelText("Name"), "Staging")
  await user.click(form.getByRole("button", { name: "Create" }))
  expect(await form.findByText(/may already exist.*same name/)).toBeInTheDocument()

  await user.click(await screen.findByRole("button", { name: "Start new creation" }))
  expect(screen.queryByText(/Unresolved request for/)).not.toBeInTheDocument()
  await user.click(form.getByRole("button", { name: "Create" }))
  expect(await form.findByText("Space created by the Runtime.")).toBeInTheDocument()

  expect(server.observedIds).toHaveLength(2)
  expect(server.observedIds[1]).not.toBe(server.observedIds[0])
  expect(server.committed.size).toBe(2)
})

// A fresh creation refused before dispatch (HTTP 422/403) must not keep or display an unresolved
// request, whereas an HTTP 403 on a retry of a lost attempt must keep the unresolved request intact.
test.each([422, 403])(
  "a fresh HTTP %i leaves no unresolved Space creation while a 403 retry keeps one",
  async (freshStatus) => {
    setCsrfCookie()
    const observedIds: string[] = []
    const answers: Array<"drop" | number> = [freshStatus, "drop", 403]
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init): Promise<Response> => {
      const command = (await new Request(input, init).json()) as { request_id: string }
      observedIds.push(command.request_id)
      const next = answers.shift()
      if (next === "drop") throw new TypeError("Failed to fetch")
      return new Response(null, { status: next ?? 500 })
    })
    window.history.replaceState(null, "", "/spaces")
    holdControllers()
    const user = userEvent.setup()

    render(<App />)
    act(() => controllers[0]?.onRuntime(ONE_RUNTIME_FIXTURE))
    const form = within(screen.getByRole("form", { name: "Create a Space" }))
    await user.type(form.getByLabelText("Name"), "Staging")
    await user.click(form.getByRole("button", { name: "Create" }))
    expect(await form.findByText("The Runtime rejected the request.")).toBeInTheDocument()
    expect(screen.queryByText(/Unresolved request for/)).not.toBeInTheDocument()

    await user.click(form.getByRole("button", { name: "Create" }))
    expect(await form.findByText(/may already exist.*same name/)).toBeInTheDocument()
    expect(screen.getByText(/Unresolved request for “Staging”/)).toBeInTheDocument()

    await user.click(screen.getByRole("button", { name: "Retry pending creation" }))
    expect(await form.findByText("The Runtime rejected the request.")).toBeInTheDocument()
    expect(screen.getByText(/Unresolved request for “Staging”/)).toBeInTheDocument()
    expect(observedIds).toHaveLength(3)
    expect(observedIds[1]).not.toBe(observedIds[0])
    expect(observedIds[2]).toBe(observedIds[1])
  },
)

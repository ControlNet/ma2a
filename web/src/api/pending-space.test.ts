import { afterEach, expect, test, vi } from "vitest"

import type { RequestId } from "./generated"
import { createRuntimeMutationClient } from "./mutations"
import { createPendingSpaceTracker, type PendingSpaceCreation } from "./pending-space"

afterEach(() => {
  vi.restoreAllMocks()
})

test("tracks pending Space creations in memory by name and notifies onChange", () => {
  const observed: (PendingSpaceCreation | undefined)[] = []
  let next = 0
  const nextId = (): RequestId => (++next).toString(16).padStart(32, "0") as RequestId
  const tracker = createPendingSpaceTracker((entry) => observed.push(entry))

  const first = tracker.begin("Operations", nextId)
  tracker.markUnsettled(first.requestId)
  const retry = tracker.begin("Operations", nextId)
  const second = tracker.begin("Staging", nextId)

  expect(first.reused).toBe(false)
  expect(retry.reused).toBe(true)
  expect(retry.requestId).toBe(first.requestId)
  expect(second.reused).toBe(false)
  expect(second.requestId).not.toBe(first.requestId)
  expect(observed).toEqual([{ name: "Operations", requestId: first.requestId }])

  tracker.discard(second.requestId)
  expect(observed.at(-1)).toEqual({ name: "Operations", requestId: first.requestId })

  tracker.settle(first.requestId)
  expect(observed.at(-1)).toBeUndefined()
})

test("different-name refusal and pre-dispatch 403/422 keep Alpha's original request ID", async () => {
  for (const betaAnswer of [
    new Response(null, { status: 403 }),
    new Response(null, { status: 422 }),
    Response.json({ version: 1, error: "conflict", remediation: null }),
  ]) {
    const observed: (PendingSpaceCreation | undefined)[] = []
    const sentIds: string[] = []
    let next = 0
    const answers: Array<"drop" | Response | "create"> = ["drop", betaAnswer, "create"]
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init): Promise<Response> => {
      const command = (await new Request(input, init).json()) as { request_id: string }
      sentIds.push(command.request_id)
      const answer = answers.shift()
      if (answer === "drop") throw new TypeError("Failed to fetch")
      if (answer === "create") {
        return Response.json({
          version: 1,
          request_id: command.request_id,
          revision: 12,
          result: {
            type: "space_created",
            payload: { space_id: "ab".repeat(32), name: "Alpha", member_count: 1 },
          },
        })
      }
      return answer ?? new Response(null, { status: 500 })
    })
    const client = createRuntimeMutationClient({
      csrfToken: () => "cd".repeat(32),
      requestId: () => (++next).toString(16).padStart(32, "0"),
      onPendingSpaceCreation: (pending) => observed.push(pending),
    })

    await expect(client.createSpace("Alpha")).rejects.toThrow()
    await expect(client.createSpace("Beta")).rejects.toThrow()
    expect(observed.at(-1)).toEqual({
      name: "Alpha",
      requestId: "01".padStart(32, "0") as RequestId,
    })

    await expect(client.createSpace("Alpha")).resolves.toBeDefined()
    expect(sentIds).toEqual([
      "01".padStart(32, "0"),
      "02".padStart(32, "0"),
      "01".padStart(32, "0"),
    ])
    vi.restoreAllMocks()
  }
})

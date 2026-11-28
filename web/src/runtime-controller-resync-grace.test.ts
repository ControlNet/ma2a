import { describe, expect, test } from "vitest"

import { stampedRuntimeSnapshot as runtimeSnapshot } from "./api/test-fixtures"
import { RuntimeController, UNCERTAIN_GRACE_MS } from "./runtime-controller"
import { fakeClient, flushRecovery, ManualScheduler } from "./test/runtime-controller-fakes"

describe("runtime controller resync uncertainty grace", () => {
  test("marks the snapshot uncertain 400 ms into resync backoff before a read and recovers online", async () => {
    const scheduler = new ManualScheduler()
    let revision = 10
    let reads = 0
    let pendingSnapshot: ((stamped: ReturnType<typeof runtimeSnapshot>) => void) | undefined
    const connections: string[] = []
    const given = fakeClient(() => {
      reads += 1
      revision += 1
      const currentRevision = revision
      if (reads === 3) {
        return new Promise((resolve) => {
          pendingSnapshot = resolve
        })
      }
      return Promise.resolve(runtimeSnapshot(currentRevision))
    })
    const controller = new RuntimeController(
      {
        onRuntime: (runtime) => {
          if (runtime !== undefined) connections.push(runtime.connection)
        },
        onSessionExpired: () => undefined,
        onError: () => undefined,
      },
      given.client,
      scheduler,
    )
    await controller.start()
    expect(connections).toEqual(["online"])

    // First resync is immediate; second backs off 250 ms and carries the 400 ms grace into refresh.
    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    scheduler.advance(250)
    await flushRecovery()
    expect(reads).toBe(3)
    expect(connections.at(-1)).toBe("online")
    scheduler.advance(149)
    expect(connections.at(-1)).toBe("online")
    scheduler.advance(1)
    expect(connections.at(-1)).toBe("uncertain")
    pendingSnapshot?.(runtimeSnapshot(revision))
    await flushRecovery()
    expect(connections.at(-1)).toBe("online")

    // 1 s and 4 s resync backoffs both transition to uncertain at 400 ms before any read begins.
    for (const delayMs of [1_000, 4_000]) {
      const readsBefore = reads
      given.callbacks.at(-1)?.onOpen()
      given.callbacks.at(-1)?.onResyncRequired()
      await flushRecovery()
      scheduler.advance(UNCERTAIN_GRACE_MS - 1)
      expect(reads).toBe(readsBefore)
      expect(connections.at(-1)).toBe("online")
      scheduler.advance(1)
      expect(reads).toBe(readsBefore)
      expect(connections.at(-1)).toBe("uncertain")
      scheduler.advance(delayMs - UNCERTAIN_GRACE_MS)
      await flushRecovery()
      expect(reads).toBe(readsBefore + 1)
      expect(connections.at(-1)).toBe("online")
    }
    controller.stop()
  })

  test("transitions from uncertain to offline when a delayed resync read fails", async () => {
    const scheduler = new ManualScheduler()
    let revision = 10
    let reads = 0
    const connections: string[] = []
    const given = fakeClient(() => {
      reads += 1
      if (reads === 4) return Promise.reject(new TypeError("down"))
      revision += 1
      return Promise.resolve(runtimeSnapshot(revision))
    })
    const controller = new RuntimeController(
      {
        onRuntime: (runtime) => {
          if (runtime !== undefined) connections.push(runtime.connection)
        },
        onSessionExpired: () => undefined,
        onError: () => undefined,
      },
      given.client,
      scheduler,
    )
    await controller.start()

    // Immediate, then 250 ms, then 1_000 ms backoff whose delayed read fails.
    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    scheduler.advance(250)
    await flushRecovery()

    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    scheduler.advance(UNCERTAIN_GRACE_MS)
    expect(reads).toBe(3)
    expect(connections.at(-1)).toBe("uncertain")

    scheduler.advance(1_000 - UNCERTAIN_GRACE_MS)
    await flushRecovery()
    expect(reads).toBe(4)
    expect(connections.at(-1)).toBe("offline")

    // Offline retry stays offline until the snapshot succeeds and restores online.
    scheduler.advance(250)
    await flushRecovery()
    expect(reads).toBe(5)
    expect(connections.at(-1)).toBe("online")
    controller.stop()
  })
})

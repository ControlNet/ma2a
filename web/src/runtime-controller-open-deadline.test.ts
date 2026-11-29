import { describe, expect, test } from "vitest"

import { stampedRuntimeSnapshot as runtimeSnapshot } from "./api/test-fixtures"
import {
  RuntimeController,
  STREAM_LIVENESS_DEADLINE_MS,
  STREAM_OPEN_DEADLINE_MS,
  UNCERTAIN_GRACE_MS,
} from "./runtime-controller"
import { fakeClient, flushRecovery, ManualScheduler } from "./test/runtime-controller-fakes"

describe("runtime controller subscription opening deadline", () => {
  test("closes a silent subscription, marks uncertain, and retries on the backoff schedule", async () => {
    const scheduler = new ManualScheduler()
    let revision = 10
    let reads = 0
    const connections: string[] = []
    const given = fakeClient(() => {
      reads += 1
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
    expect(reads).toBe(1)
    expect(connections).toEqual(["online"])
    expect(given.closed()).toBe(0)

    // First silent subscription expires -> closed, 250 ms retry scheduled -> recovers online.
    scheduler.advance(STREAM_OPEN_DEADLINE_MS - 1)
    expect(given.closed()).toBe(0)
    expect(reads).toBe(1)
    scheduler.advance(1)
    await flushRecovery()
    expect(given.closed()).toBe(1)
    scheduler.advance(250)
    await flushRecovery()
    expect(reads).toBe(2)
    expect(given.callbacks).toHaveLength(2)

    // Second silent subscription expires -> 1 s retry, uncertain after UNCERTAIN_GRACE_MS.
    scheduler.advance(STREAM_OPEN_DEADLINE_MS)
    await flushRecovery()
    expect(given.closed()).toBe(2)
    scheduler.advance(UNCERTAIN_GRACE_MS - 1)
    expect(connections.at(-1)).toBe("online")
    scheduler.advance(1)
    expect(connections.at(-1)).toBe("uncertain")
    scheduler.advance(1_000 - UNCERTAIN_GRACE_MS)
    await flushRecovery()
    expect(reads).toBe(3)
    expect(connections.at(-1)).toBe("online")

    // Third silent subscription expires -> 4 s retry, uncertain after UNCERTAIN_GRACE_MS.
    scheduler.advance(STREAM_OPEN_DEADLINE_MS)
    await flushRecovery()
    expect(given.closed()).toBe(3)
    scheduler.advance(UNCERTAIN_GRACE_MS)
    expect(connections.at(-1)).toBe("uncertain")
    scheduler.advance(4_000 - UNCERTAIN_GRACE_MS)
    await flushRecovery()
    expect(reads).toBe(4)
    expect(connections.at(-1)).toBe("online")
    controller.stop()
  })

  test("cancels the opening deadline on open, replacement, and stop", async () => {
    // Open cancels the deadline.
    const openScheduler = new ManualScheduler()
    let openReads = 0
    const openGiven = fakeClient(() => {
      openReads += 1
      return Promise.resolve(runtimeSnapshot(10 + openReads))
    })
    const openController = new RuntimeController(
      { onRuntime: () => undefined, onSessionExpired: () => undefined, onError: () => undefined },
      openGiven.client,
      openScheduler,
    )
    await openController.start()
    openScheduler.advance(STREAM_OPEN_DEADLINE_MS - 1)
    openGiven.callbacks[0]?.onOpen()
    expect(openScheduler.pending()).toBe(1)
    openScheduler.advance(STREAM_OPEN_DEADLINE_MS * 2)
    await flushRecovery()
    expect(openReads).toBe(1)
    expect(openGiven.closed()).toBe(0)
    openController.stop()
    expect(openScheduler.pending()).toBe(0)

    // Replacement resets the deadline for the new subscription.
    const replaceScheduler = new ManualScheduler()
    let replaceReads = 0
    const replaceGiven = fakeClient(() => {
      replaceReads += 1
      return Promise.resolve(runtimeSnapshot(20 + replaceReads))
    })
    const replaceController = new RuntimeController(
      { onRuntime: () => undefined, onSessionExpired: () => undefined, onError: () => undefined },
      replaceGiven.client,
      replaceScheduler,
    )
    await replaceController.start()
    replaceScheduler.advance(STREAM_OPEN_DEADLINE_MS - 100)
    await replaceController.refresh()
    expect(replaceReads).toBe(2)
    expect(replaceGiven.closed()).toBe(1)
    replaceScheduler.advance(100)
    await flushRecovery()
    expect(replaceGiven.closed()).toBe(1)
    replaceScheduler.advance(STREAM_OPEN_DEADLINE_MS - 100)
    await flushRecovery()
    expect(replaceGiven.closed()).toBe(2)
    replaceController.stop()

    // Stop cancels the deadline.
    const stopScheduler = new ManualScheduler()
    let stopReads = 0
    const stopGiven = fakeClient(() => {
      stopReads += 1
      return Promise.resolve(runtimeSnapshot(30 + stopReads))
    })
    const stopController = new RuntimeController(
      { onRuntime: () => undefined, onSessionExpired: () => undefined, onError: () => undefined },
      stopGiven.client,
      stopScheduler,
    )
    await stopController.start()
    stopController.stop()
    expect(stopScheduler.pending()).toBe(0)
    stopScheduler.advance(STREAM_OPEN_DEADLINE_MS * 2)
    await flushRecovery()
    expect(stopReads).toBe(1)
    expect(stopGiven.closed()).toBe(1)
  })

  test("clears the opening deadline during an in-flight refresh on both success and failure", async () => {
    // Success path: a slow refresh past the opening deadline must not queue a redundant reload.
    const okScheduler = new ManualScheduler()
    let okReads = 0
    let resolveOk: ((stamped: ReturnType<typeof runtimeSnapshot>) => void) | undefined
    const okGiven = fakeClient(() => {
      okReads += 1
      if (okReads === 2) {
        return new Promise((resolve) => {
          resolveOk = resolve
        })
      }
      return Promise.resolve(runtimeSnapshot(10 + okReads))
    })
    const okController = new RuntimeController(
      { onRuntime: () => undefined, onSessionExpired: () => undefined, onError: () => undefined },
      okGiven.client,
      okScheduler,
    )
    await okController.start()
    const okRefresh = okController.refresh()
    okScheduler.advance(STREAM_OPEN_DEADLINE_MS)
    okScheduler.advance(250)
    await flushRecovery()
    resolveOk?.(runtimeSnapshot(12))
    await okRefresh
    await flushRecovery()
    expect(okReads).toBe(2)
    expect(okGiven.callbacks).toHaveLength(2)
    okController.stop()

    // Failure path: a slow failing refresh past the opening deadline must still start offline
    // backoff at 250 ms rather than advancing retryAttempt early.
    const failScheduler = new ManualScheduler()
    let failReads = 0
    let rejectFail: ((error: Error) => void) | undefined
    const connections: string[] = []
    const failGiven = fakeClient(() => {
      failReads += 1
      if (failReads === 2) {
        return new Promise((_resolve, reject) => {
          rejectFail = reject
        })
      }
      return Promise.resolve(runtimeSnapshot(20 + failReads))
    })
    const failController = new RuntimeController(
      {
        onRuntime: (runtime) => {
          if (runtime !== undefined) connections.push(runtime.connection)
        },
        onSessionExpired: () => undefined,
        onError: () => undefined,
      },
      failGiven.client,
      failScheduler,
    )
    await failController.start()
    const failRefresh = failController.refresh()
    failScheduler.advance(STREAM_OPEN_DEADLINE_MS)
    failScheduler.advance(250)
    await flushRecovery()
    rejectFail?.(new TypeError("network down"))
    await failRefresh
    await flushRecovery()
    expect(connections.at(-1)).toBe("offline")
    const retryDelays = failScheduler.delays.filter(
      (delay) =>
        delay !== UNCERTAIN_GRACE_MS &&
        delay !== STREAM_OPEN_DEADLINE_MS &&
        delay !== STREAM_LIVENESS_DEADLINE_MS,
    )
    expect(retryDelays).toEqual([250])
    failController.stop()
  })

  test("clears and suspends the liveness deadline during an in-flight refresh", async () => {
    const scheduler = new ManualScheduler()
    let reads = 0
    let resolveRefresh: ((stamped: ReturnType<typeof runtimeSnapshot>) => void) | undefined
    const given = fakeClient(() => {
      reads += 1
      if (reads === 2) {
        return new Promise((resolve) => {
          resolveRefresh = resolve
        })
      }
      return Promise.resolve(runtimeSnapshot(30 + reads))
    })
    const controller = new RuntimeController(
      { onRuntime: () => undefined, onSessionExpired: () => undefined, onError: () => undefined },
      given.client,
      scheduler,
    )
    await controller.start()
    given.callbacks[0]?.onOpen()

    const refreshing = controller.refresh()
    given.callbacks[0]?.onHeartbeat?.()
    scheduler.advance(STREAM_LIVENESS_DEADLINE_MS + 1_000)
    await flushRecovery()
    resolveRefresh?.(runtimeSnapshot(32))
    await refreshing
    await flushRecovery()

    expect(reads).toBe(2)
    expect(given.callbacks).toHaveLength(2)
    controller.stop()
  })
})

import { describe, expect, test } from "vitest"

import { stampedRuntimeSnapshot as runtimeSnapshot } from "./api/test-fixtures"
import {
  RuntimeController,
  STREAM_LIVENESS_DEADLINE_MS,
  UNCERTAIN_GRACE_MS,
} from "./runtime-controller"
import { fakeClient, flushRecovery, ManualScheduler } from "./test/runtime-controller-fakes"

const HEARTBEAT_INTERVAL_MS = 15_000

describe("runtime controller open-stream liveness", () => {
  test("keeps a healthy idle stream open while heartbeats arrive and closes it when they stop", async () => {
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
    given.callbacks[0]?.onOpen()

    // Five simulated minutes of idle heartbeats keep the single stream open and online.
    for (let tick = 0; tick < 20; tick += 1) {
      scheduler.advance(HEARTBEAT_INTERVAL_MS)
      given.callbacks[0]?.onHeartbeat?.()
      await flushRecovery()
    }
    expect(reads).toBe(1)
    expect(given.closed()).toBe(0)
    expect(connections).toEqual(["online"])

    // Once heartbeats stop, the stream stays open until the deadline and then closes and reloads.
    scheduler.advance(STREAM_LIVENESS_DEADLINE_MS - 1)
    await flushRecovery()
    expect(reads).toBe(1)
    expect(given.closed()).toBe(0)

    scheduler.advance(1)
    await flushRecovery()
    expect(given.closed()).toBe(1)
    expect(reads).toBe(2)
    expect(given.callbacks).toHaveLength(2)
    controller.stop()
  })

  test("marks a silent open stream uncertain while recovering and retries when replacement fails", async () => {
    const scheduler = new ManualScheduler()
    let revision = 10
    let reads = 0
    let rejectSecond: ((error: Error) => void) | undefined
    const connections: string[] = []
    const given = fakeClient(() => {
      reads += 1
      revision += 1
      if (reads === 2) {
        return new Promise((_resolve, reject) => {
          rejectSecond = reject
        })
      }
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
    given.callbacks[0]?.onOpen()
    expect(connections).toEqual(["online"])

    // Silence past the liveness deadline closes the stream and starts a replacement snapshot read.
    scheduler.advance(STREAM_LIVENESS_DEADLINE_MS)
    await flushRecovery()
    expect(given.closed()).toBe(1)
    expect(reads).toBe(2)

    // While the replacement read is still pending past UNCERTAIN_GRACE_MS, state becomes uncertain.
    scheduler.advance(UNCERTAIN_GRACE_MS - 1)
    expect(connections.at(-1)).toBe("online")
    scheduler.advance(1)
    expect(connections.at(-1)).toBe("uncertain")

    // If the replacement read fails, the controller marks offline and retries on backoff.
    rejectSecond?.(new TypeError("network path lost"))
    await flushRecovery()
    expect(connections.at(-1)).toBe("offline")

    scheduler.advance(250)
    await flushRecovery()
    expect(reads).toBe(3)
    expect(connections.at(-1)).toBe("online")
    expect(given.callbacks).toHaveLength(2)
    controller.stop()
  })

  test("cancels the liveness deadline on disconnect, resync-required, replacement, and stop", async () => {
    // Stop cancels the liveness deadline.
    const stopScheduler = new ManualScheduler()
    let stopReads = 0
    const stopGiven = fakeClient(() => {
      stopReads += 1
      return Promise.resolve(runtimeSnapshot(10 + stopReads))
    })
    const stopController = new RuntimeController(
      { onRuntime: () => undefined, onSessionExpired: () => undefined, onError: () => undefined },
      stopGiven.client,
      stopScheduler,
    )
    await stopController.start()
    stopGiven.callbacks[0]?.onOpen()
    stopController.stop()
    expect(stopScheduler.pending()).toBe(0)
    stopScheduler.advance(STREAM_LIVENESS_DEADLINE_MS * 2)
    await flushRecovery()
    expect(stopReads).toBe(1)

    // Replacement resets the deadline for the new stream.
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
    replaceGiven.callbacks[0]?.onOpen()
    replaceScheduler.advance(STREAM_LIVENESS_DEADLINE_MS - 100)
    await replaceController.refresh()
    replaceGiven.callbacks[1]?.onOpen()
    replaceScheduler.advance(100)
    await flushRecovery()
    expect(replaceReads).toBe(2)
    expect(replaceGiven.closed()).toBe(1)
    replaceController.stop()

    // Disconnect and resync-required each cancel the open stream's liveness deadline immediately,
    // both on immediate replacement and when repeated resyncs enter backoff.
    for (const trigger of ["onDisconnect", "onResyncRequired"] as const) {
      const scheduler = new ManualScheduler()
      let reads = 0
      const given = fakeClient(() => {
        reads += 1
        return Promise.resolve(runtimeSnapshot(30 + reads))
      })
      const controller = new RuntimeController(
        { onRuntime: () => undefined, onSessionExpired: () => undefined, onError: () => undefined },
        given.client,
        scheduler,
      )
      await controller.start()
      given.callbacks[0]?.onOpen()
      scheduler.advance(STREAM_LIVENESS_DEADLINE_MS - 100)
      given.callbacks[0]?.[trigger]()
      await flushRecovery()
      given.callbacks[1]?.onOpen()
      scheduler.advance(100)
      await flushRecovery()
      expect(reads).toBe(2)
      expect(given.closed()).toBe(1)

      given.callbacks[1]?.[trigger]()
      await flushRecovery()
      expect(given.closed()).toBe(2)
      expect(scheduler.pending()).toBe(2)
      controller.stop()
    }
  })
})

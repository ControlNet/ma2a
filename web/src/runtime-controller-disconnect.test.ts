import { describe, expect, test } from "vitest"

import type { RuntimeApiClient, RuntimeEventCallbacks } from "./api/client"
import type { SpaceDetails } from "./api/codec"
import { DEFAULT_BOOT_ID, stampedRuntimeSnapshot as runtimeSnapshot } from "./api/test-fixtures"
import {
  RuntimeController,
  STREAM_LIVENESS_DEADLINE_MS,
  STREAM_OPEN_DEADLINE_MS,
  UNCERTAIN_GRACE_MS,
} from "./runtime-controller"
import { STREAM_STABLE_MS } from "./runtime-controller-support"
import {
  fakeClient,
  flushRecovery,
  ManualScheduler,
  spaceDetailFixture,
} from "./test/runtime-controller-fakes"

function retryDelays(scheduler: ManualScheduler): number[] {
  return scheduler.delays.filter(
    (delay) =>
      delay !== UNCERTAIN_GRACE_MS &&
      delay !== STREAM_OPEN_DEADLINE_MS &&
      delay !== STREAM_LIVENESS_DEADLINE_MS,
  )
}

describe("runtime controller post-open disconnect backoff", () => {
  test("backs off 250 ms -> 1 s -> 4 s, pauses Space details, and surfaces uncertain after grace", async () => {
    const scheduler = new ManualScheduler()
    const details = Array.from({ length: 5 }, (_, index) => spaceDetailFixture(index + 1))
    let revision = 10
    let reads = 0
    const connections: string[] = []
    const callbacks: RuntimeEventCallbacks[] = []
    const pendingDetails: Array<{ resolve: (value: SpaceDetails) => void; detail: SpaceDetails }> =
      []
    const client: RuntimeApiClient = {
      fetchSnapshot: () => {
        reads += 1
        revision += 1
        const base = runtimeSnapshot(revision)
        return Promise.resolve({
          ...base,
          snapshot: { ...base.snapshot, spaces: details.map((item) => item.space) },
          bootId: DEFAULT_BOOT_ID,
        })
      },
      fetchSpaceDetails: (spaceId) =>
        new Promise<SpaceDetails>((resolve) => {
          const match = details.find((item) => item.space.space_id === spaceId)
          if (match === undefined) throw new Error(`unexpected space ${spaceId}`)
          pendingDetails.push({ resolve, detail: match })
        }),
      subscribe: (_rev, _boot, cb) => {
        callbacks.push(cb)
        return () => undefined
      },
    }
    const controller = new RuntimeController(
      {
        onRuntime: (runtime) => {
          if (runtime !== undefined) connections.push(runtime.connection)
        },
        onSessionExpired: () => undefined,
        onError: () => undefined,
      },
      client,
      scheduler,
    )
    await controller.start()
    expect(reads).toBe(1)
    expect(pendingDetails).toHaveLength(4)

    // First short-lived disconnect reconnects at once without waiting.
    callbacks.at(-1)?.onOpen()
    callbacks.at(-1)?.onDisconnect()
    await flushRecovery()
    expect(reads).toBe(2)
    expect(retryDelays(scheduler)).toEqual([])
    for (const item of pendingDetails.splice(0)) item.resolve(item.detail)
    await flushRecovery()
    expect(pendingDetails).toHaveLength(4)

    // Second short-lived disconnect backs off 250 ms and pauses Space detail loading.
    callbacks.at(-1)?.onOpen()
    callbacks.at(-1)?.onDisconnect()
    await flushRecovery()
    expect(reads).toBe(2)
    expect(retryDelays(scheduler)).toEqual([250])
    for (const item of pendingDetails.splice(0)) item.resolve(item.detail)
    await flushRecovery()
    expect(pendingDetails).toHaveLength(0)

    scheduler.advance(250)
    await flushRecovery()
    expect(reads).toBe(3)
    expect(connections.at(-1)).toBe("online")

    // 1 s and 4 s backoffs mark the snapshot uncertain after UNCERTAIN_GRACE_MS before reading.
    for (const delayMs of [1_000, 4_000]) {
      const readsBefore = reads
      callbacks.at(-1)?.onOpen()
      callbacks.at(-1)?.onDisconnect()
      await flushRecovery()
      expect(reads).toBe(readsBefore)
      scheduler.advance(UNCERTAIN_GRACE_MS - 1)
      expect(connections.at(-1)).toBe("online")
      scheduler.advance(1)
      expect(connections.at(-1)).toBe("uncertain")
      scheduler.advance(delayMs - UNCERTAIN_GRACE_MS)
      await flushRecovery()
      expect(reads).toBe(readsBefore + 1)
      expect(connections.at(-1)).toBe("online")
    }

    expect(retryDelays(scheduler)).toEqual([250, 1_000, 4_000])
    controller.stop()
  })

  test("first disconnect of a stable stream still reconnects at once and resets backoff", async () => {
    const scheduler = new ManualScheduler()
    let revision = 10
    let reads = 0
    const given = fakeClient(() => {
      reads += 1
      revision += 1
      return Promise.resolve(runtimeSnapshot(revision))
    })
    const controller = new RuntimeController(
      { onRuntime: () => undefined, onSessionExpired: () => undefined, onError: () => undefined },
      given.client,
      scheduler,
    )
    await controller.start()

    // Drive into 250 ms backoff via two short-lived disconnects.
    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onDisconnect()
    await flushRecovery()
    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onDisconnect()
    await flushRecovery()
    expect(retryDelays(scheduler)).toEqual([250])

    scheduler.advance(250)
    await flushRecovery()
    expect(reads).toBe(3)

    // Staying open for STREAM_STABLE_MS makes the next disconnect immediate again.
    given.callbacks.at(-1)?.onOpen()
    scheduler.advance(STREAM_STABLE_MS)
    given.callbacks.at(-1)?.onDisconnect()
    await flushRecovery()
    expect(reads).toBe(4)
    expect(retryDelays(scheduler)).toEqual([250])

    // And a subsequent short-lived disconnect restarts at 250 ms.
    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onDisconnect()
    await flushRecovery()
    expect(retryDelays(scheduler)).toEqual([250, 250])
    controller.stop()
  })
})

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
import { fakeClient, flushRecovery, ManualScheduler } from "./test/runtime-controller-fakes"

function retryDelays(scheduler: ManualScheduler): number[] {
  return scheduler.delays.filter(
    (delay) =>
      delay !== UNCERTAIN_GRACE_MS &&
      delay !== STREAM_OPEN_DEADLINE_MS &&
      delay !== STREAM_LIVENESS_DEADLINE_MS,
  )
}

function spaceDetail(index: number): SpaceDetails {
  return {
    revision: 10,
    space: {
      space_id: index.toString(16).padStart(64, "0"),
      name: `Space ${index}`,
      member_count: 1,
      generation: 1,
      chain_hash: "aa".repeat(32),
      revoked_count: 0,
    },
    members: [
      {
        endpoint_id: "bb".repeat(32),
        label: "peer",
        echo: true,
        relay_provider: false,
        files_read: false,
        files_write: false,
        exec: false,
        shell: false,
        proxy: false,
        process: false,
        agent: false,
        service: false,
      },
    ],
  }
}

describe("runtime controller resync backoff", () => {
  test("keeps the first resync immediate and backs off boundedly on consecutive resync-only streams", async () => {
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
    expect(reads).toBe(1)

    // First resync-required after open refetches immediately without waiting.
    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    expect(reads).toBe(2)
    expect(retryDelays(scheduler)).toEqual([])

    // Repeated open-and-resync responses over 10 s of simulated time stay bounded by backoff.
    let delivered = 1
    for (let tick = 0; tick < 1_000; tick += 1) {
      if (given.callbacks.length > delivered) {
        const next = given.callbacks[delivered]
        delivered += 1
        next?.onOpen()
        next?.onResyncRequired()
        await flushRecovery()
      }
      scheduler.advance(10)
      await flushRecovery()
    }

    // Delays: 250 ms, 1_000 ms, 4_000 ms, 4_000 ms (next fires at 9_250 ms, then 4_000 ms pending).
    expect(retryDelays(scheduler)).toEqual([250, 1_000, 4_000, 4_000, 4_000])
    expect(reads).toBe(6)
    expect(given.callbacks).toHaveLength(6)
    controller.stop()
  })

  test("resets resync backoff after a stream stays usable and keeps backoff before the threshold", async () => {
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

    // Drive backoff to its 4_000 ms cap: immediate, 250, 1_000, 4_000.
    for (let i = 0; i < 4; i += 1) {
      given.callbacks.at(-1)?.onOpen()
      given.callbacks.at(-1)?.onResyncRequired()
      await flushRecovery()
      if (i > 0) {
        scheduler.runNext()
        await flushRecovery()
      }
    }
    expect(retryDelays(scheduler)).toEqual([250, 1_000, 4_000])

    // Just under 4_000 ms of open time does not reset backoff.
    given.callbacks.at(-1)?.onOpen()
    scheduler.advance(3_999)
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    expect(retryDelays(scheduler)).toEqual([250, 1_000, 4_000, 4_000])

    scheduler.advance(4_000)
    await flushRecovery()

    // Staying open for 4_000 ms resets backoff: the next resync is immediate and restarts at 250 ms.
    const readsBeforeStableResync = reads
    given.callbacks.at(-1)?.onOpen()
    scheduler.advance(4_000)
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    expect(reads).toBe(readsBeforeStableResync + 1)
    expect(scheduler.pending()).toBe(1)

    given.callbacks.at(-1)?.onOpen()
    expect(scheduler.pending()).toBe(1)
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    expect(retryDelays(scheduler).at(-1)).toBe(250)
    controller.stop()
  })

  test("resets resync backoff as soon as a stream delivers a usable event", async () => {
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

    // First resync immediate, second backed off by 250 ms.
    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    expect(retryDelays(scheduler)).toEqual([250])

    scheduler.advance(250)
    await flushRecovery()

    // Receiving an incremental event proves the stream is usable and resets backoff immediately.
    given.callbacks.at(-1)?.onOpen()
    given.callbacks
      .at(-1)
      ?.onEvent({ type: "snapshot_invalidated", revision: revision + 1, changed: {} })
    await flushRecovery()

    const readsBeforeNextResync = reads
    given.callbacks.at(-1)?.onOpen()
    given.callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    expect(reads).toBe(readsBeforeNextResync + 1)
    expect(scheduler.pending()).toBe(1)
    controller.stop()
    expect(scheduler.pending()).toBe(0)
  })

  test("pauses Space detail loading during resync backoff and cancels on stop", async () => {
    const scheduler = new ManualScheduler()
    const details = Array.from({ length: 5 }, (_, index) => spaceDetail(index + 1))
    let revision = 10
    const callbacks: RuntimeEventCallbacks[] = []
    const pendingDetails: Array<{ resolve: (value: SpaceDetails) => void; detail: SpaceDetails }> =
      []
    const client: RuntimeApiClient = {
      fetchSnapshot: () => {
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
      { onRuntime: () => undefined, onSessionExpired: () => undefined, onError: () => undefined },
      client,
      scheduler,
    )
    await controller.start()
    expect(pendingDetails).toHaveLength(4)

    // First resync is immediate; once the first batch settles, the new snapshot starts 4 fetches.
    callbacks.at(-1)?.onOpen()
    callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    for (const item of pendingDetails.splice(0)) item.resolve(item.detail)
    await flushRecovery()
    expect(pendingDetails).toHaveLength(4)

    // Second resync backs off 250 ms, arms the 400 ms grace timer, and pauses detail loading.
    callbacks.at(-1)?.onOpen()
    callbacks.at(-1)?.onResyncRequired()
    await flushRecovery()
    expect(retryDelays(scheduler)).toEqual([250])
    expect(scheduler.pending()).toBe(2)

    // Settling in-flight details during the backoff window must not start the 5th Space fetch.
    for (const item of pendingDetails.splice(0)) item.resolve(item.detail)
    await flushRecovery()
    expect(pendingDetails).toHaveLength(0)

    // Stopping cancels the pending resync retry so advancing the clock fetches nothing.
    controller.stop()
    scheduler.advance(10_000)
    await flushRecovery()
    expect(callbacks).toHaveLength(2)
    expect(pendingDetails).toHaveLength(0)
  })
})

import { describe, expect, test } from "vitest"

import type { RuntimeApiClient, RuntimeEventCallbacks } from "./api/client"
import type { SpaceDetails } from "./api/codec"
import { DEFAULT_BOOT_ID, stampedRuntimeSnapshot as runtimeSnapshot } from "./api/test-fixtures"
import { RuntimeController, UNCERTAIN_GRACE_MS } from "./runtime-controller"
import {
  fakeClient,
  flushRecovery,
  ManualScheduler,
  spaceDetailFixture,
} from "./test/runtime-controller-fakes"
import type { RuntimeViewData } from "./view-model"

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

  test("marks a displayed snapshot uncertain after 400 ms on pre-open SSE refusals and keeps it across detail responses", async () => {
    const scheduler = new ManualScheduler()
    const firstDetail = spaceDetailFixture(1)
    const secondDetail = spaceDetailFixture(2)
    const details = [firstDetail, secondDetail]
    let revision = 10
    let reads = 0
    const callbacks: RuntimeEventCallbacks[] = []
    const pendingDetails: Array<(value: SpaceDetails) => void> = []
    let latest: RuntimeViewData | undefined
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
      fetchSpaceDetails: () =>
        new Promise<SpaceDetails>((resolve) => {
          pendingDetails.push(resolve)
        }),
      subscribe: (_rev, _boot, cb) => {
        callbacks.push(cb)
        return () => undefined
      },
    }
    const controller = new RuntimeController(
      {
        onRuntime: (runtime) => {
          latest = runtime
        },
        onSessionExpired: () => undefined,
        onError: () => undefined,
      },
      client,
      scheduler,
    )
    await controller.start()
    expect(reads).toBe(1)
    expect(latest?.connection).toBe("online")
    expect(pendingDetails).toHaveLength(2)

    // 250 ms delay: detail response before grace keeps online, and snapshot refreshes at 250 ms.
    callbacks.at(-1)?.onDisconnect()
    await flushRecovery()
    scheduler.advance(100)
    pendingDetails.shift()?.(firstDetail)
    await flushRecovery()
    expect(latest?.spaces[0]?.members).toHaveLength(1)
    expect(latest?.connection).toBe("online")
    scheduler.advance(149)
    expect(reads).toBe(1)
    scheduler.advance(1)
    await flushRecovery()
    expect(reads).toBe(2)
    expect(latest?.connection).toBe("online")

    // 1 s delay: becomes uncertain at 400 ms before the retry runs.
    callbacks.at(-1)?.onDisconnect()
    await flushRecovery()
    scheduler.advance(UNCERTAIN_GRACE_MS - 1)
    expect(reads).toBe(2)
    expect(latest?.connection).toBe("online")
    scheduler.advance(1)
    expect(reads).toBe(2)
    expect(latest?.connection).toBe("uncertain")
    scheduler.advance(1_000 - UNCERTAIN_GRACE_MS)
    await flushRecovery()
    expect(reads).toBe(3)
    expect(latest?.connection).toBe("online")

    // 4 s delay: becomes uncertain at 400 ms, and a late Space detail leaves it uncertain.
    callbacks.at(-1)?.onDisconnect()
    await flushRecovery()
    scheduler.advance(UNCERTAIN_GRACE_MS - 1)
    expect(latest?.connection).toBe("online")
    scheduler.advance(1)
    expect(reads).toBe(3)
    expect(latest?.connection).toBe("uncertain")

    pendingDetails.shift()?.(secondDetail)
    await flushRecovery()
    expect(latest?.spaces[1]?.members).toHaveLength(1)
    expect(latest?.connection).toBe("uncertain")

    scheduler.advance(4_000 - UNCERTAIN_GRACE_MS)
    await flushRecovery()
    expect(reads).toBe(4)
    expect(latest?.connection).toBe("online")
    callbacks.at(-1)?.onOpen()
    scheduler.advance(UNCERTAIN_GRACE_MS * 2)
    expect(latest?.connection).toBe("online")
    controller.stop()
  })
})

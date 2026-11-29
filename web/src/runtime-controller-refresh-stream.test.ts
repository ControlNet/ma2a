import { describe, expect, test } from "vitest"

import type { RuntimeApiClient, RuntimeEventCallbacks } from "./api/client"
import { DEFAULT_BOOT_ID, stampedRuntimeSnapshot as runtimeSnapshot } from "./api/test-fixtures"
import {
  RuntimeController,
  STREAM_LIVENESS_DEADLINE_MS,
  STREAM_OPEN_DEADLINE_MS,
  UNCERTAIN_GRACE_MS,
} from "./runtime-controller"
import {
  fakeClient,
  flushRecovery,
  ManualScheduler,
  spaceDetailFixture,
} from "./test/runtime-controller-fakes"
import type { RuntimeViewData } from "./view-model"

function retryDelays(scheduler: ManualScheduler): number[] {
  return scheduler.delays.filter(
    (delay) =>
      delay !== UNCERTAIN_GRACE_MS &&
      delay !== STREAM_OPEN_DEADLINE_MS &&
      delay !== STREAM_LIVENESS_DEADLINE_MS,
  )
}

describe("runtime controller superseded stream callbacks during refresh", () => {
  test("ignores pre-open onDisconnect during an in-flight refresh on both success and failure", async () => {
    // Success path: closing a superseded pre-open stream mid-refresh must not queue another read.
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
    okGiven.callbacks[0]?.onDisconnect()
    expect(okGiven.closed()).toBe(1)
    okScheduler.advance(1_000)
    await flushRecovery()
    resolveOk?.(runtimeSnapshot(12))
    await okRefresh
    await flushRecovery()
    expect(okReads).toBe(2)
    expect(okGiven.callbacks).toHaveLength(2)
    expect(retryDelays(okScheduler)).toEqual([])
    okController.stop()

    // Failure path: pre-open disconnect mid-refresh must not advance retryAttempt before offline.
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
    failGiven.callbacks[0]?.onDisconnect()
    expect(failGiven.closed()).toBe(1)
    failScheduler.advance(1_000)
    await flushRecovery()
    rejectFail?.(new TypeError("network down"))
    await failRefresh
    await flushRecovery()
    expect(connections.at(-1)).toBe("offline")
    expect(retryDelays(failScheduler)).toEqual([250])
    failController.stop()
  })

  test.each(["onResyncRequired", "onDisconnect"] as const)(
    "ignores post-open %s during an in-flight refresh without reloading or clearing cached details",
    async (callbackName) => {
      const detail = spaceDetailFixture(1)
      const makeSnapshot = (revision: number) => {
        const base = runtimeSnapshot(revision, DEFAULT_BOOT_ID)
        return { ...base, snapshot: { ...base.snapshot, spaces: [detail.space] } }
      }

      // Success path: closes the superseded stream, keeps cached details, avoids redundant reload
      // and avoids incrementing resyncStreak.
      const okScheduler = new ManualScheduler()
      let okReads = 0
      let okDetailFetches = 0
      let okClosed = 0
      let resolveOk: ((stamped: ReturnType<typeof runtimeSnapshot>) => void) | undefined
      const okCallbacks: RuntimeEventCallbacks[] = []
      let okLatest: RuntimeViewData | undefined
      const okClient: RuntimeApiClient = {
        fetchSnapshot: () => {
          okReads += 1
          if (okReads === 2) {
            return new Promise((resolve) => {
              resolveOk = resolve
            })
          }
          return Promise.resolve(makeSnapshot(10 + okReads))
        },
        fetchSpaceDetails: () => {
          okDetailFetches += 1
          return Promise.resolve(detail)
        },
        subscribe: (_rev, _boot, cb) => {
          okCallbacks.push(cb)
          let active = true
          return () => {
            if (!active) return
            active = false
            okClosed += 1
          }
        },
      }
      const okController = new RuntimeController(
        {
          onRuntime: (runtime) => {
            okLatest = runtime
          },
          onSessionExpired: () => undefined,
          onError: () => undefined,
        },
        okClient,
        okScheduler,
      )
      await okController.start()
      await flushRecovery()
      expect(okLatest?.spaces[0]?.members).toHaveLength(1)
      okCallbacks[0]?.onOpen()

      const okRefresh = okController.refresh()
      okCallbacks[0]?.[callbackName]()
      expect(okClosed).toBe(1)
      resolveOk?.(makeSnapshot(12))
      await okRefresh
      await flushRecovery()
      expect(okReads).toBe(2)
      expect(okCallbacks).toHaveLength(2)
      expect(okDetailFetches).toBe(1)
      expect(okLatest?.spaces[0]?.members).toHaveLength(1)

      // Because resyncStreak was untouched, a real post-open resync on stream 2 is still immediate.
      okCallbacks[1]?.onOpen()
      okCallbacks[1]?.[callbackName]()
      await flushRecovery()
      expect(okReads).toBe(3)
      expect(retryDelays(okScheduler)).toEqual([])
      okController.stop()

      // Failure path: cached Space details stay visible offline and retry starts at 250 ms.
      const failScheduler = new ManualScheduler()
      let failReads = 0
      let failClosed = 0
      let rejectFail: ((error: Error) => void) | undefined
      const failCallbacks: RuntimeEventCallbacks[] = []
      let failLatest: RuntimeViewData | undefined
      const failClient: RuntimeApiClient = {
        fetchSnapshot: () => {
          failReads += 1
          if (failReads === 2) {
            return new Promise((_resolve, reject) => {
              rejectFail = reject
            })
          }
          return Promise.resolve(makeSnapshot(20 + failReads))
        },
        fetchSpaceDetails: () => Promise.resolve(detail),
        subscribe: (_rev, _boot, cb) => {
          failCallbacks.push(cb)
          let active = true
          return () => {
            if (!active) return
            active = false
            failClosed += 1
          }
        },
      }
      const failController = new RuntimeController(
        {
          onRuntime: (runtime) => {
            failLatest = runtime
          },
          onSessionExpired: () => undefined,
          onError: () => undefined,
        },
        failClient,
        failScheduler,
      )
      await failController.start()
      await flushRecovery()
      expect(failLatest?.spaces[0]?.members).toHaveLength(1)
      failCallbacks[0]?.onOpen()

      const failRefresh = failController.refresh()
      failCallbacks[0]?.[callbackName]()
      expect(failClosed).toBe(1)
      rejectFail?.(new TypeError("network down"))
      await failRefresh
      await flushRecovery()
      expect(failLatest?.connection).toBe("offline")
      expect(failLatest?.spaces[0]?.members).toHaveLength(1)
      expect(retryDelays(failScheduler)).toEqual([250])
      failController.stop()
    },
  )
})

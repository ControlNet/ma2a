import { describe, expect, test, vi } from "vitest"

import {
  createRuntimeApiClient,
  type RuntimeApiClient,
  type RuntimeEventCallbacks,
} from "./api/client"
import type { SpaceDetails } from "./api/codec"
import { DEFAULT_BOOT_ID, stampedRuntimeSnapshot as runtimeSnapshot } from "./api/test-fixtures"
import { RuntimeController } from "./runtime-controller"
import { flushRecovery, ManualScheduler, spaceDetailFixture } from "./test/runtime-controller-fakes"
import type { RuntimeViewData } from "./view-model"

type PendingDetail = {
  readonly spaceId: string
  readonly signal: AbortSignal | undefined
  readonly resolve: (detail: SpaceDetails) => void
}

function abortableFetch(requests: PendingDetail[]): RuntimeApiClient["fetchSpaceDetails"] {
  return (spaceId, signal) =>
    new Promise<SpaceDetails>((resolve, reject) => {
      const abort = (): void => {
        reject(new DOMException("Aborted", "AbortError"))
      }
      if (signal?.aborted) {
        abort()
        return
      }
      signal?.addEventListener("abort", abort, { once: true })
      requests.push({
        spaceId,
        signal,
        resolve: (detail) => {
          signal?.removeEventListener("abort", abort)
          resolve(detail)
        },
      })
    })
}

describe("Space detail fetch cancellation", () => {
  test("aborts stalled detail fetches on resync and starts replacement-epoch fetches immediately", async () => {
    const scheduler = new ManualScheduler()
    const details = Array.from({ length: 5 }, (_, index) => spaceDetailFixture(index + 1))
    let reads = 0
    let resolveSecond: ((stamped: ReturnType<typeof runtimeSnapshot>) => void) | undefined
    const callbacks: RuntimeEventCallbacks[] = []
    const requests: PendingDetail[] = []
    let latest: RuntimeViewData | undefined
    const makeSnapshot = (revision: number) => {
      const base = runtimeSnapshot(revision, DEFAULT_BOOT_ID)
      return { ...base, snapshot: { ...base.snapshot, spaces: details.map((item) => item.space) } }
    }
    const client: RuntimeApiClient = {
      fetchSnapshot: () => {
        reads += 1
        if (reads === 2) {
          return new Promise((resolve) => {
            resolveSecond = resolve
          })
        }
        return Promise.resolve(makeSnapshot(10 + reads))
      },
      fetchSpaceDetails: abortableFetch(requests),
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
    expect(requests).toHaveLength(4)
    expect(requests.every((req) => req.signal !== undefined && !req.signal.aborted)).toBe(true)

    // Resync aborts all 4 stalled epoch-0 fetches and waits for the replacement snapshot.
    callbacks[0]?.onOpen()
    callbacks[0]?.onResyncRequired()
    await flushRecovery()
    expect(requests.slice(0, 4).every((req) => req.signal?.aborted)).toBe(true)
    expect(requests).toHaveLength(4)

    // Once the replacement snapshot installs, new-epoch detail fetches start without waiting on old promises.
    resolveSecond?.(makeSnapshot(12))
    await flushRecovery()
    expect(requests).toHaveLength(8)
    const epochTwo = requests.slice(4)
    expect(epochTwo.every((req) => req.signal !== undefined && !req.signal.aborted)).toBe(true)

    for (let index = 4; index < 9; index += 1) {
      const req = requests[index]
      const match = details.find((item) => item.space.space_id === req?.spaceId)
      if (req === undefined || match === undefined) throw new Error("missing new-epoch request")
      req.resolve(match)
      await flushRecovery()
    }
    expect(latest?.spaces.every((space) => space.members?.length === 1)).toBe(true)
    controller.stop()
  })

  test("aborts stalled detail fetches on bootId change and on stop without reporting errors", async () => {
    const scheduler = new ManualScheduler()
    const details = Array.from({ length: 5 }, (_, index) => spaceDetailFixture(index + 1))
    let bootId = DEFAULT_BOOT_ID
    let revision = 10
    const requests: PendingDetail[] = []
    const errors: unknown[] = []
    const client: RuntimeApiClient = {
      fetchSnapshot: () => {
        const base = runtimeSnapshot(revision, bootId)
        return Promise.resolve({
          ...base,
          snapshot: { ...base.snapshot, spaces: details.map((item) => item.space) },
        })
      },
      fetchSpaceDetails: abortableFetch(requests),
      subscribe: () => () => undefined,
    }
    const controller = new RuntimeController(
      {
        onRuntime: () => undefined,
        onSessionExpired: () => undefined,
        onError: (error) => errors.push(error),
      },
      client,
      scheduler,
    )
    await controller.start()
    expect(requests).toHaveLength(4)

    // A confirmed restart aborts the 4 stale fetches so epoch-1 fetches start immediately.
    bootId = "bb".repeat(16)
    revision = 5
    await controller.refresh()
    await flushRecovery()
    expect(requests.slice(0, 4).every((req) => req.signal?.aborted)).toBe(true)
    expect(requests).toHaveLength(8)
    expect(requests.slice(4).every((req) => req.signal !== undefined && !req.signal.aborted)).toBe(
      true,
    )

    // Stopping aborts the new in-flight fetches without surfacing errors or starting a 5th fetch.
    controller.stop()
    await flushRecovery()
    expect(requests.slice(4).every((req) => req.signal?.aborted)).toBe(true)
    expect(requests).toHaveLength(8)
    expect(errors).toEqual([])
  })

  test("forwards an AbortSignal from fetchSpaceDetails to the underlying HTTP request", async () => {
    let observedSignal: AbortSignal | undefined
    vi.spyOn(globalThis, "fetch").mockImplementation((input, init) => {
      const signal = input instanceof Request ? input.signal : (init?.signal ?? undefined)
      observedSignal = signal
      return new Promise<Response>((_resolve, reject) => {
        const abort = (): void => reject(new DOMException("Aborted", "AbortError"))
        if (signal?.aborted) {
          abort()
          return
        }
        signal?.addEventListener("abort", abort, { once: true })
      })
    })
    try {
      const client = createRuntimeApiClient(
        { snapshot: "/api/v1/snapshot", events: "/api/v1/events" },
        () => ({ addEventListener: () => undefined, close: () => undefined }),
      )
      const abortController = new AbortController()
      const pending = client.fetchSpaceDetails("aa".repeat(32), abortController.signal)
      await flushRecovery()
      expect(observedSignal).toBeDefined()
      expect(observedSignal?.aborted).toBe(false)

      abortController.abort()
      await expect(pending).rejects.toThrow()
      expect(observedSignal?.aborted).toBe(true)
    } finally {
      vi.restoreAllMocks()
    }
  })
})

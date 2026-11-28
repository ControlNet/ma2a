import { vi } from "vitest"

import type { RuntimeApiClient, RuntimeEventCallbacks } from "../api/client"
import type { SpaceDetails } from "../api/codec"
import {
  RuntimeController,
  type RuntimeControllerCallbacks,
  type RuntimeRetryScheduler,
} from "../runtime-controller"

// Each controller the console starts is held here instead of loading anything; the test plays
// the Runtime through its callbacks. A test file empties it after each test.
export const controllers: RuntimeControllerCallbacks[] = []
export function holdControllers(): void {
  vi.spyOn(RuntimeController.prototype, "start").mockImplementation(function (
    this: RuntimeController,
  ) {
    controllers.push((this as unknown as { callbacks: RuntimeControllerCallbacks }).callbacks)
    return Promise.resolve()
  })
  vi.spyOn(RuntimeController.prototype, "refresh").mockResolvedValue(undefined)
}

/** Runs each scheduled retry only when a test asks, and records every delay asked for. */
export class ManualScheduler implements RuntimeRetryScheduler {
  readonly delays: number[] = []
  private currentMs = 0
  private tasks: Array<{ readonly runAt: number; readonly task: () => void } | undefined> = []

  now(): number {
    return this.currentMs
  }

  schedule(delayMs: number, task: () => void): () => void {
    this.delays.push(delayMs)
    const index = this.tasks.push({ runAt: this.currentMs + delayMs, task }) - 1
    return () => {
      this.tasks[index] = undefined
    }
  }

  advance(ms: number): void {
    this.currentMs += ms
    while (true) {
      let nextIndex = -1
      let nextRunAt = Number.POSITIVE_INFINITY
      for (let i = 0; i < this.tasks.length; i += 1) {
        const entry = this.tasks[i]
        if (entry !== undefined && entry.runAt <= this.currentMs && entry.runAt < nextRunAt) {
          nextIndex = i
          nextRunAt = entry.runAt
        }
      }
      if (nextIndex === -1) return
      const entry = this.tasks[nextIndex]
      this.tasks[nextIndex] = undefined
      entry?.task()
    }
  }

  runNext(): void {
    const index = this.tasks.findIndex((entry) => entry !== undefined)
    const entry = index === -1 ? undefined : this.tasks[index]
    if (entry === undefined) return
    this.tasks[index] = undefined
    this.currentMs = Math.max(this.currentMs, entry.runAt)
    entry.task()
  }

  pending(): number {
    return this.tasks.filter((entry) => entry !== undefined).length
  }
}

export function fakeClient(fetchSnapshot: RuntimeApiClient["fetchSnapshot"]): {
  readonly client: RuntimeApiClient
  readonly callbacks: RuntimeEventCallbacks[]
  readonly baselines: number[]
  readonly viewSequences: (number | undefined)[]
  readonly bootIds: string[]
  readonly closed: () => number
} {
  const callbacks: RuntimeEventCallbacks[] = []
  const baselines: number[] = []
  const viewSequences: (number | undefined)[] = []
  const bootIds: string[] = []
  let closed = 0
  return {
    client: {
      fetchSnapshot,
      fetchSpaceDetails: () => Promise.reject(new Error("No Space details in this fixture")),
      subscribe: (revision, bootId, eventCallbacks, viewSequence) => {
        baselines.push(revision)
        viewSequences.push(viewSequence)
        bootIds.push(bootId)
        callbacks.push(eventCallbacks)
        let active = true
        return () => {
          if (!active) return
          active = false
          closed += 1
        }
      },
    },
    callbacks,
    baselines,
    viewSequences,
    bootIds,
    closed: () => closed,
  }
}

export async function flushRecovery(): Promise<void> {
  for (let continuation = 0; continuation < 4; continuation += 1) {
    await Promise.resolve()
  }
}

export function spaceDetailFixture(index: number): SpaceDetails {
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

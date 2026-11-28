import type { RuntimeSnapshot, SpaceDetails, StampedRuntimeSnapshot } from "./api/client"

export type RuntimeRetryScheduler = {
  readonly now: () => number
  readonly schedule: (delayMs: number, task: () => void) => () => void
}

export const RETRY_DELAYS_MS = [250, 1_000, 4_000] as const
export const STREAM_STABLE_MS = 4_000

export const browserRetryScheduler: RuntimeRetryScheduler = {
  now: () => performance.now(),
  schedule: (delayMs, task) => {
    const timeout = window.setTimeout(task, delayMs)
    return () => window.clearTimeout(timeout)
  },
}

export class RetryBackoff {
  private cancelTimer: (() => void) | undefined
  private cancelGrace: (() => void) | undefined
  private graceArmed = false
  private retryAttempt = 0
  private resyncStreak = 0
  private streamOpenedAt: number | undefined

  constructor(
    private readonly scheduler: RuntimeRetryScheduler,
    private readonly onGrace: () => void = () => undefined,
  ) {}

  armGrace(delayMs: number): void {
    if (this.graceArmed) return
    this.graceArmed = true
    this.cancelGrace = this.scheduler.schedule(delayMs, () => {
      this.cancelGrace = undefined
      this.onGrace()
    })
  }

  clearGrace(): void {
    this.cancelGrace?.()
    this.cancelGrace = undefined
    this.graceArmed = false
  }

  cancel(): void {
    this.cancelTimer?.()
    this.cancelTimer = undefined
  }

  cancelAll(): void {
    this.cancel()
    this.clearGrace()
  }

  markStreamOpen(): void {
    this.retryAttempt = 0
    this.streamOpenedAt = this.scheduler.now()
  }

  markStreamUsable(): void {
    this.resyncStreak = 0
  }

  markStreamClosed(): void {
    if (
      this.streamOpenedAt !== undefined &&
      this.scheduler.now() - this.streamOpenedAt >= STREAM_STABLE_MS
    ) {
      this.resyncStreak = 0
    }
    this.streamOpenedAt = undefined
  }

  scheduleRetry(hasSnapshot: boolean, task: () => void): void {
    if (this.cancelTimer !== undefined) return
    const delay = retryDelayMs(this.retryAttempt, hasSnapshot)
    if (delay === undefined) return
    this.retryAttempt += 1
    this.scheduleOnce(delay, task)
  }

  scheduleResync(task: () => void): boolean {
    this.markStreamClosed()
    const attempt = this.resyncStreak
    this.resyncStreak = Math.min(this.resyncStreak + 1, RETRY_DELAYS_MS.length)
    if (attempt === 0) return false
    const delay = retryDelayMs(attempt - 1, true)
    if (delay === undefined) return false
    this.scheduleOnce(delay, task)
    return true
  }

  private scheduleOnce(delayMs: number, task: () => void): void {
    if (this.cancelTimer !== undefined) return
    this.cancelTimer = this.scheduler.schedule(delayMs, () => {
      this.cancelTimer = undefined
      task()
    })
  }
}

export function isSnapshotAtLeast(
  candidate: StampedRuntimeSnapshot,
  current: StampedRuntimeSnapshot | undefined,
): boolean {
  if (current === undefined || candidate.bootId !== current.bootId) return true
  if (candidate.snapshot.revision !== current.snapshot.revision) {
    return candidate.snapshot.revision > current.snapshot.revision
  }
  return candidate.snapshot.view_sequence >= current.snapshot.view_sequence
}

export function pruneStaleDetails(
  details: Map<string, SpaceDetails>,
  spaces: readonly RuntimeSnapshot["spaces"][number][],
): void {
  const hashes = new Map(spaces.map((space) => [space.space_id, space.chain_hash]))
  for (const [id, detail] of details) {
    if (hashes.get(id) !== detail.space.chain_hash) details.delete(id)
  }
}

export function detailMatchesSpace(
  detail: SpaceDetails,
  space: RuntimeSnapshot["spaces"][number],
): boolean {
  return (
    detail.space.space_id === space.space_id &&
    detail.space.chain_hash === space.chain_hash &&
    detail.space.member_count === space.member_count &&
    detail.space.generation === space.generation
  )
}

export function retryDelayMs(attempt: number, hasSnapshot: boolean): number | undefined {
  return hasSnapshot
    ? RETRY_DELAYS_MS[Math.min(attempt, RETRY_DELAYS_MS.length - 1)]
    : RETRY_DELAYS_MS[attempt]
}

import { HTTPError } from "ky"
import {
  createRuntimeApiClient,
  type RuntimeApiClient,
  RuntimeStateCoordinator,
  type StampedRuntimeSnapshot,
} from "./api/client"
import type { SpaceDetails } from "./api/codec"
import {
  browserRetryScheduler,
  detailMatchesSpace,
  isSnapshotAtLeast,
  pruneStaleDetails,
  RetryBackoff,
  type RuntimeRetryScheduler,
} from "./runtime-controller-support"
import { runtimeViewFromSnapshot } from "./runtime-view"
import type { ConnectionState, RuntimeViewData } from "./view-model"

export type RuntimeControllerCallbacks = {
  readonly onRuntime: (runtime: RuntimeViewData | undefined) => void
  readonly onCsrfCookie?: (cookieName: string) => void
  readonly onSessionExpired: () => void
  readonly onError: (error: unknown) => void
}

export type { RuntimeRetryScheduler }

/**
 * How long a resync may run before the console reports the state as uncertain.
 *
 * A snapshot invalidation makes local state genuinely uncertain until the
 * replacement snapshot lands, and that is what the coordinator tracks. Painting
 * it immediately would flag every ordinary revision change, because the refetch
 * that resolves it usually completes in milliseconds, so the reader sees a blink
 * rather than a fact. The grace period reports only the uncertainty that lasts
 * long enough to act on; a slow or failing resync still surfaces.
 */
export const UNCERTAIN_GRACE_MS = 400

export class RuntimeController {
  private readonly coordinator: RuntimeStateCoordinator
  private readonly retries: RetryBackoff
  private closeEvents: (() => void) | undefined
  private subscriptionEpoch = 0
  private latest: StampedRuntimeSnapshot | undefined
  private recoveryPending = false
  private refreshQueued = false
  private offline = false
  private stopped = false
  private detailsPaused = false
  private readonly details = new Map<string, SpaceDetails>()
  private readonly failedDetails = new Set<string>()
  private detailEpoch = 0
  private detailWorkers = 0
  private readonly detailPending = new Set<string>()

  constructor(
    private readonly callbacks: RuntimeControllerCallbacks,
    private readonly client: RuntimeApiClient = createRuntimeApiClient({
      snapshot: "/api/v1/snapshot",
      events: "/api/v1/events",
    }),
    scheduler: RuntimeRetryScheduler = browserRetryScheduler,
  ) {
    this.retries = new RetryBackoff(scheduler, () => {
      if (!this.stopped && !this.offline) this.emit("uncertain")
    })
    this.coordinator = new RuntimeStateCoordinator({
      fetchSnapshot: () => this.client.fetchSnapshot(),
      onIncremental: () => undefined,
      onSnapshot: (stamped) => this.install(stamped),
      onRecoveryError: (error) => this.handleError(error),
    })
  }

  async start(): Promise<void> {
    if (this.stopped || this.recoveryPending) return
    this.recoveryPending = true
    try {
      const stamped = await this.client.fetchSnapshot()
      if (this.stopped) return
      if (isSnapshotAtLeast(stamped, this.latest)) {
        this.coordinator.install(stamped)
      }
    } catch (error) {
      this.handleError(error)
      this.scheduleRetry()
    } finally {
      this.recoveryPending = false
      if (this.refreshQueued && !this.stopped) {
        this.refreshQueued = false
        void this.refresh()
      }
    }
  }

  async refresh(): Promise<void> {
    if (this.stopped) return
    if (this.recoveryPending) {
      this.refreshQueued = true
      return
    }
    this.recoveryPending = true
    this.retries.cancel()
    if (!this.offline) this.retries.armGrace(UNCERTAIN_GRACE_MS)
    try {
      await this.coordinator.resyncRequired()
    } finally {
      if (this.coordinator.currentState().kind === "uncertain") this.retries.clearGrace()
      this.recoveryPending = false
    }
    if (this.stopped) return
    if (this.coordinator.currentState().kind === "uncertain") {
      this.offline = true
      this.refreshQueued = false
      this.dropEvents()
      this.emit("offline")
      this.scheduleRetry()
    } else if (this.refreshQueued) {
      this.refreshQueued = false
      await this.refresh()
    }
  }

  stop(): void {
    this.stopped = true
    this.clearDetails()
    this.retries.cancelAll()
    this.dropEvents()
  }

  private dropEvents(): void {
    this.retries.markStreamClosed()
    this.subscriptionEpoch += 1
    this.closeEvents?.()
    this.closeEvents = undefined
  }

  private emit(connection: ConnectionState): void {
    if (this.latest === undefined) return
    this.callbacks.onRuntime(
      runtimeViewFromSnapshot(this.latest.snapshot, connection, this.details, this.failedDetails),
    )
  }

  private install(stamped: StampedRuntimeSnapshot): void {
    if (this.stopped) return
    if (this.latest !== undefined && this.latest.bootId !== stamped.bootId) this.clearDetails()
    const { snapshot } = stamped
    this.latest = stamped
    pruneStaleDetails(this.details, snapshot.spaces)
    this.failedDetails.clear()
    this.offline = false
    this.detailsPaused = false
    this.retries.cancelAll()
    if (stamped.csrfCookie !== undefined) this.callbacks.onCsrfCookie?.(stamped.csrfCookie)
    this.emit("online")
    this.loadDetails()
    this.dropEvents()
    // A stream the Runtime refuses at once, as when every event connection is taken, would
    // otherwise reload the snapshot in a tight loop. Only an open stream resets the refusal pause,
    // and only losing one reconnects at once. Repeated streams that only emit resync-required
    // without staying usable back off separately so baseline misses cannot drive a refetch loop.
    let opened = false
    const epoch = this.subscriptionEpoch
    const isActive = (): boolean =>
      epoch === this.subscriptionEpoch && !this.stopped && !this.offline
    const guard = (fn: () => void) => (): void => {
      if (isActive()) fn()
    }
    const resync = (allowBackoff: boolean): void => {
      this.dropEvents()
      this.clearDetails()
      if (allowBackoff && this.retries.scheduleResync(() => void this.refresh())) {
        this.detailsPaused = true
        this.retries.armGrace(UNCERTAIN_GRACE_MS)
      } else {
        void this.refresh()
      }
    }
    this.closeEvents = this.client.subscribe(
      snapshot.revision,
      stamped.bootId,
      {
        onOpen: guard(() => {
          opened = true
          this.retries.markStreamOpen()
        }),
        onEvent: guard(() => {
          this.retries.markStreamUsable()
          void this.refresh()
        }),
        onResyncRequired: guard(() => resync(true)),
        onDisconnect: guard(() => (opened ? resync(false) : this.scheduleRetry())),
        onPayloadError: (error) => {
          if (isActive()) this.handleError(error)
        },
      },
      snapshot.view_sequence,
    )
  }

  private clearDetails(): void {
    this.detailEpoch += 1
    this.details.clear()
    this.failedDetails.clear()
  }

  private publishDetails(): void {
    if (!this.stopped && !this.offline) {
      this.emit(this.coordinator.currentState().kind === "uncertain" ? "uncertain" : "online")
    }
  }

  private loadDetails(): void {
    const latestSnapshot = this.latest?.snapshot
    if (this.stopped || this.detailsPaused || latestSnapshot === undefined) return
    for (const space of latestSnapshot.spaces) {
      if (this.detailWorkers >= 4) break
      const key = `${this.detailEpoch}:${space.space_id}:${space.chain_hash}`
      if (
        this.details.has(space.space_id) ||
        this.failedDetails.has(space.space_id) ||
        this.detailPending.has(key)
      )
        continue
      const epoch = this.detailEpoch
      const currentSpace = () =>
        this.latest?.snapshot.spaces.find((item) => item.space_id === space.space_id)
      this.detailWorkers += 1
      this.detailPending.add(key)
      void this.client
        .fetchSpaceDetails(space.space_id)
        .then((detail) => {
          if (this.stopped || epoch !== this.detailEpoch) return
          const current = currentSpace()
          if (current === undefined || current.chain_hash !== space.chain_hash) return
          if (!detailMatchesSpace(detail, current)) {
            this.failedDetails.add(space.space_id)
            this.callbacks.onError(
              new Error("Space membership changed while loading; refresh to retry."),
            )
            return
          }
          this.details.set(space.space_id, detail)
        })
        .catch((error: unknown) => {
          if (this.stopped || epoch !== this.detailEpoch) return
          if (currentSpace()?.chain_hash !== space.chain_hash) return
          this.failedDetails.add(space.space_id)
          this.handleError(error)
        })
        .finally(() => {
          this.detailWorkers -= 1
          this.detailPending.delete(key)
          if (this.stopped || this.offline) return
          if (epoch === this.detailEpoch) this.publishDetails()
          this.loadDetails()
        })
    }
  }

  /**
   * Reports one failure of this controller's own requests.
   *
   * A stopped controller belongs to a page or session that has moved on: a
   * request of it that fails late must neither paint an error over the new
   * page nor end the session that replaced it.
   */
  private handleError(error: unknown): void {
    if (this.stopped) return
    if (error instanceof HTTPError && error.response.status === 401) {
      this.stop()
      this.callbacks.onSessionExpired()
      return
    }
    this.callbacks.onError(error)
  }

  private scheduleRetry(): void {
    if (this.stopped) return
    this.retries.scheduleRetry(this.latest !== undefined, () => void this.refresh())
  }
}

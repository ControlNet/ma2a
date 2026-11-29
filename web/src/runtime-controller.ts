import { HTTPError } from "ky"
import {
  createRuntimeApiClient,
  type RuntimeApiClient,
  RuntimeStateCoordinator,
  type StampedRuntimeSnapshot,
} from "./api/client"
import {
  browserRetryScheduler,
  isSnapshotAtLeast,
  RetryBackoff,
  type RuntimeRetryScheduler,
  SpaceDetailLoader,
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
export const STREAM_OPEN_DEADLINE_MS = 10_000
export const STREAM_LIVENESS_DEADLINE_MS = 45_000

export class RuntimeController {
  private readonly coordinator: RuntimeStateCoordinator
  private readonly retries: RetryBackoff
  private closeEvents: (() => void) | undefined
  private subscriptionEpoch = 0
  private latest: StampedRuntimeSnapshot | undefined
  private recoveryPending = false
  private streamRefreshing = false
  private refreshQueued = false
  private offline = false
  private stopped = false
  private readonly detailLoader = new SpaceDetailLoader()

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
    this.streamRefreshing = true
    this.retries.cancel()
    this.retries.clearDeadline()
    if (!this.offline && this.latest !== undefined) this.retries.armGrace(UNCERTAIN_GRACE_MS)
    try {
      await this.coordinator.resyncRequired()
    } finally {
      if (this.coordinator.currentState().kind === "uncertain") this.retries.clearGrace()
      this.streamRefreshing = false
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
      runtimeViewFromSnapshot(
        this.latest.snapshot,
        connection,
        this.detailLoader.details,
        this.detailLoader.failed,
      ),
    )
  }

  private install(stamped: StampedRuntimeSnapshot): void {
    if (this.stopped) return
    if (this.latest !== undefined && this.latest.bootId !== stamped.bootId) this.clearDetails()
    const { snapshot } = stamped
    this.latest = stamped
    this.detailLoader.prune(snapshot.spaces)
    this.offline = false
    this.detailLoader.paused = false
    this.retries.cancelAll()
    if (stamped.csrfCookie !== undefined) this.callbacks.onCsrfCookie?.(stamped.csrfCookie)
    this.emit("online")
    this.loadDetails()
    this.dropEvents()
    // A stream the Runtime refuses at once, as when every event connection is taken, would
    // otherwise reload the snapshot in a tight loop. Only an open stream resets the refusal pause.
    // Repeated streams that disconnect before STREAM_STABLE_MS or only emit resync-required without
    // staying usable back off separately so short-lived streams cannot drive a refetch loop.
    let opened = false
    const epoch = this.subscriptionEpoch
    const isActive = (): boolean =>
      epoch === this.subscriptionEpoch && !this.stopped && !this.offline
    const guard = (fn: () => void) => (): void => {
      if (isActive()) fn()
    }
    const resync = (): void => {
      this.dropEvents()
      if (this.streamRefreshing) return
      this.clearDetails()
      this.detailLoader.paused = true
      if (this.retries.scheduleResync(() => void this.refresh())) {
        this.retries.armGrace(UNCERTAIN_GRACE_MS)
      } else {
        void this.refresh()
      }
    }
    const refuse = (): void => {
      this.dropEvents()
      if (this.streamRefreshing) return
      this.scheduleRetry()
      this.retries.armGrace(UNCERTAIN_GRACE_MS)
    }
    const armLiveness = (): void => {
      if (!this.streamRefreshing && isActive()) {
        this.retries.armDeadline(STREAM_LIVENESS_DEADLINE_MS, () => {
          if (opened && isActive()) resync()
        })
      }
    }
    this.streamRefreshing = false
    this.closeEvents = this.client.subscribe(
      snapshot.revision,
      stamped.bootId,
      {
        onOpen: guard(() => {
          opened = true
          this.retries.markStreamOpen()
          armLiveness()
        }),
        onHeartbeat: guard(() => {
          if (!opened) {
            opened = true
            this.retries.markStreamOpen()
          }
          this.retries.markStreamUsable()
          armLiveness()
        }),
        onEvent: guard(() => {
          this.retries.markStreamUsable()
          void this.refresh()
        }),
        onResyncRequired: guard(resync),
        onDisconnect: guard(() => (opened ? resync() : refuse())),
        onPayloadError: (error) => {
          if (isActive()) this.handleError(error)
        },
      },
      snapshot.view_sequence,
    )
    if (!opened && !this.streamRefreshing && isActive()) {
      this.retries.armDeadline(STREAM_OPEN_DEADLINE_MS, () => {
        if (!opened && isActive()) refuse()
      })
    }
  }

  private clearDetails(): void {
    this.detailLoader.clear()
  }

  private publishDetails(): void {
    if (!this.stopped && !this.offline) {
      this.emit(this.retries.isUncertain ? "uncertain" : "online")
    }
  }

  private loadDetails(): void {
    this.detailLoader.load({
      isStopped: () => this.stopped,
      isOffline: () => this.offline,
      currentSpaces: () => this.latest?.snapshot.spaces,
      fetchDetail: (spaceId, signal) => this.client.fetchSpaceDetails(spaceId, signal),
      onMembershipError: (error) => this.callbacks.onError(error),
      onError: (error) => this.handleError(error),
      onSettled: () => this.publishDetails(),
    })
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

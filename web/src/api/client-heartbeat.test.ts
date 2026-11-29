import { describe, expect, test } from "vitest"

import { createRuntimeApiClient } from "./client"

type FakeEventListener = (event: Event) => void

class FakeHeartbeatEventSource {
  readonly listeners = new Map<string, FakeEventListener[]>()
  closed = false

  addEventListener(type: string, listener: FakeEventListener): void {
    const listeners = this.listeners.get(type) ?? []
    listeners.push(listener)
    this.listeners.set(type, listeners)
  }

  dispatch(type: string, event: Event): void {
    for (const listener of this.listeners.get(type) ?? []) {
      listener(event)
    }
  }

  close(): void {
    this.closed = true
  }
}

describe("runtime API SSE heartbeat listener", () => {
  test("forwards named heartbeat events to onHeartbeat and suppresses them after unsubscribe", () => {
    let source: FakeHeartbeatEventSource | undefined
    const client = createRuntimeApiClient(
      { snapshot: "/api/v1/snapshot", events: "/api/v1/events" },
      () => {
        source = new FakeHeartbeatEventSource()
        return source
      },
    )
    let heartbeats = 0
    const unsubscribe = client.subscribe(10, "ab".repeat(16), {
      onOpen: () => undefined,
      onHeartbeat: () => {
        heartbeats += 1
      },
      onEvent: () => undefined,
      onResyncRequired: () => undefined,
      onDisconnect: () => undefined,
      onPayloadError: () => undefined,
    })

    source?.dispatch("open", new Event("open"))
    source?.dispatch("heartbeat", new MessageEvent("heartbeat", { data: "{}" }))
    expect(heartbeats).toBe(1)

    unsubscribe()
    source?.dispatch("heartbeat", new MessageEvent("heartbeat", { data: "{}" }))
    expect(heartbeats).toBe(1)
  })
})

import type { RequestId } from "./generated"

/** Unresolved Space creation tracked in memory for the current page life. */
export type PendingSpaceCreation = {
  readonly name: string
  readonly requestId: RequestId
}

export type PendingSpaceTracker = {
  readonly begin: (
    name: string,
    nextId: () => RequestId,
  ) => { readonly requestId: RequestId; readonly reused: boolean }
  readonly markUnsettled: (requestId: RequestId) => void
  readonly settle: (requestId: RequestId) => void
  readonly discard: (requestId: RequestId) => void
}

/** Tracks unresolved Space creations in memory from name to RequestId for one page life. */
export function createPendingSpaceTracker(
  onChange?: (pending: PendingSpaceCreation | undefined) => void,
): PendingSpaceTracker {
  const entries = new Map<string, RequestId>()
  const findById = (requestId: RequestId): PendingSpaceCreation | undefined => {
    for (const [name, id] of entries) {
      if (id === requestId) return { name, requestId: id }
    }
    return undefined
  }
  const latest = (): PendingSpaceCreation | undefined => {
    let last: PendingSpaceCreation | undefined
    for (const [name, requestId] of entries) last = { name, requestId }
    return last
  }
  const remove = (requestId: RequestId): void => {
    const matched = findById(requestId)
    if (matched === undefined) return
    entries.delete(matched.name)
    onChange?.(latest())
  }
  return {
    begin: (name, nextId) => {
      const existing = entries.get(name)
      if (existing !== undefined) return { requestId: existing, reused: true }
      const requestId = nextId()
      entries.set(name, requestId)
      return { requestId, reused: false }
    },
    markUnsettled: (requestId) => {
      const matched = findById(requestId)
      if (matched !== undefined) onChange?.(matched)
    },
    settle: remove,
    discard: remove,
  }
}

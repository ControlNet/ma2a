# Control Synchronization Protocol v1

Control v1 reconciles signed Space manifests, target-specific address records, and Private Relay advertisements between existing members. It uses the exact Iroh ALPN `ma2a/control/1` and does not require a pre-existing connection.

## Eligibility and authorization

A zero-Space Runtime advertises enrollment only. The control handler is registered on the long-lived router, but `ma2a/control/1` becomes eligible for new incoming connections only after durable local membership exists. Enrollment completion enables control without replacing the Endpoint or changing its Endpoint ID.

Iroh authenticates the remote Endpoint ID before Runtime parses the control request. Runtime invokes the centralized endpoint-oriented remote authorization seam before decoding peer-controlled bytes, then independently derives the currently valid Spaces shared by the local and remote Endpoints. No authorized shared Space returns an authorization rejection. Request cursors and push pages are accepted only when every contained Space ID belongs to that independently derived set; a peer-provided Space ID only narrows authority and never creates authorization.

## Transport framing

The initiator opens one bidirectional stream, writes one canonical request of at most 1,048,576 bytes, and finishes its send side. The responder reads to EOF with the same cap.

The response frame is `status:u8 || body_len:u32 big-endian || body`. Status zero carries one canonical `ControlResponseV1`; nonzero status carries an empty body. Stable rejection statuses are unauthorized `1`, invalid `2`, and unavailable `255`. Connect, stream admission, reads, writes, mailbox delivery, and replies have ten-second I/O deadlines. A connection takes one of its peer's admission slots before its stream is accepted, and one over the per-peer or Runtime-wide bound is closed at once. A responder frees the slot once its response is written, before it waits for the peer to close.

## Canonical request

A request begins with `MCQ1`, followed by a big-endian `u16` cursor count. At most 64 Space cursors are allowed and they are canonically sorted by Space ID without duplicates. A Runtime sends at most 63 Spaces per request, so each response page's share of the batch can still carry a full 16 KiB address record. A responder still accepts 64: it first gives every page an equal share of the batch, then hands what short pages leave unused, in request order, to the pages that still have more, so full-sized records keep arriving even when an equal 64th is too small for one. A Runtime sharing more than 63 Spaces with a peer sends that peer several requests in the same round; every peer's first request is queued before any peer's second, so one peer with many Spaces does not hold back the rest.

Each `ControlCursorV1` contains:

- `space_id[32]`
- latest accepted manifest generation as big-endian `u64`
- latest accepted manifest chain hash `[32]`
- up to 256 sorted unique address entries `(endpoint_id[32], sequence:u64)`
- up to 256 sorted unique relay entries `(provider_endpoint_id[32], sequence:u64)`

The cursor section is followed by up to 64 opportunistic push pages. Push pages budget the remaining bytes of the 1 MiB request from the same equal initial share: each shared Space starts with an equal share, unused space is handed to pages that still have more in an order that rotates across rounds while keeping canonical Space order on the wire, and empty push pages are omitted so they take no page headers. Decoding rejects over-limit counts, unknown artifact kinds, invalid booleans, trailing bytes, noncanonical ordering, duplicates, or any re-encoding mismatch.

## Canonical response and pages

A response begins with `MCR1` and contains up to 64 Space-local pages. Request and response pages share this encoding:

`space_id[32] || more:u8 || artifact_count:u16 || artifacts`

Each page contains at most 256 artifacts. An artifact is `kind:u8 || signed_len:u32 || signed_bytes`, where kind `0` is a signed manifest, `1` is a signed Space address record, and `2` is a signed Private Relay advertisement. The complete encoded request or response remains within 1 MiB.

A response answers exactly one request. The responder refuses a request naming any Space it does not share, so a successful response carries exactly one page for each Space the request carried a cursor for, an empty page when nothing changed. A response with a page missing, repeated, or for any other Space, even one the two Runtimes share, is refused as invalid before anything in it is applied, and that request counts as failed, so the peer is not reported as synchronized in that round. Only a local failure ends the round itself.

The sender forwards original canonical signed bytes unchanged. It does not re-sign, normalize, or attribute trust to the forwarding peer. `more = 1` means another bounded round may retrieve additional artifacts.

## Reconciliation

For each authorized shared Space, the responder verifies the receiver's manifest generation and hash against its local contiguous chain. A cursor beyond the responder's latest generation, as after the responder committed only the prefix a requester pushed, gets an empty page: the responder has nothing the requester lacks and pulls the rest in its own rounds. A cursor at a generation the responder holds with a different hash is still rejected as a fork. It returns the missing contiguous manifest suffix, then current unexpired address and relay artifacts whose signed sequence exceeds the corresponding receiver cursor. A subject without a receiver cursor entry is one the receiver has never accepted anything from, so all of its current artifacts are returned, including a first artifact at sequence zero.

Opportunistic push pages carry the sender's bounded contiguous manifest chain starting from generation 1 plus, when the complete chain fits, the sender's current unexpired address and relay artifacts. Because a requester does not know the responder's cursor before receiving a response and a receiver validates records against the chain the page brings it to while rejecting manifest gaps, records are held back whenever the full manifest prefix does not fit. Consequently, a single Space whose complete manifest history exceeds one request's remaining push budget (at most 1 MiB minus cursors and page header) cannot deliver later manifests or records by unidirectional push alone; after the responder commits the pushed prefix, bidirectional synchronization still converges through the responder's cursor-based pull rounds. A receiver accepts already-known manifests only when their canonical bytes exactly match its accepted chain, applies newer manifests sequentially through `SpaceChain`, and rejects gaps or forks.

Every received address record passes the existing exact-target signer, Space membership, clock, signature, sequence, rollback, and fork validator. Every relay advertisement passes the existing provider signer-binding, Space authorization, clock, signature, sequence, rollback, and fork validator. A malformed, expired, stale, forked, signer-mismatched, or cross-Space artifact fails closed. Complete pages are decoded, validated, and staged before manifests, address records, and relay advertisements are committed in one SQLite transaction with one Runtime revision increment; a later invalid artifact leaves every earlier artifact unapplied. Because one refused artifact refuses its page, a sender leaves out any stored relay advertisement that would no longer pass these checks, such as one whose URL names a user, accepted before the current relay URL rules; it keeps the stored advertisement, so its sequence still refuses a rollback.

After persistence, Runtime atomically refreshes the private address lookup authorization snapshots and validated records. Learned revocation therefore changes control eligibility and target resolution immediately for that Space without changing independent Spaces.

## Scheduling and bounds

Each Space selects at most four fresh, known, unrevoked peer Endpoints per round and rotates the selection offset across rounds. Peers are deduplicated across Spaces. Runtime resolves them only through the private Space address lookup and allows at most eight concurrent active dials.

Each peer receives at most three attempts, and only transient transport or unavailable-service failures are retried. The delay before each retry is cryptographically sampled full jitter in the inclusive range from zero through the capped exponential delay; permanent authorization, framing, validation, and peer-rejection failures return immediately. The complete scheduled round, including all peer batches and response application, has one 30-second aggregate deadline. A round with prepared peers but no successful exchange reports failure; an empty round completes without network work.

Runtime owns and joins control tasks. The seven trigger classes are startup, accepted manifest advancement, accepted SpaceAddressRecord advancement, accepted PrivateRelayAdvertisement advancement, post-enrollment completion, explicit synchronization, and a deterministic per-Endpoint periodic interval in the bounded range 60 through 89 seconds. Concurrent triggers merge into one typed pending scope. A peer-targeted explicit request retains every requested peer that is currently eligible instead of replacing it with the rotating global fanout window. Pending targeted peers run before a pending global round, except that a global round goes next after any targeted round, so targeted requests cannot starve it. Explicit waiters are indexed by the round they requested, so completion of an older in-flight round cannot complete a newer peer-targeted or state-wide request; each waiter reports the success or failure of its own active or pending round.

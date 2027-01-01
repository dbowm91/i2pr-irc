# Managed IRC combined-grant lifecycle probe

Development-only signed static fixture against I2PR
`866094d5d2f5a2018acd2e48a230b1b9d794e41c`. It shares the canonical
IRC wire parser and typed NetworkId, not the standalone runtime or store.
The router checkout is test-only, at sibling `router/`; no released or
production dependency is added. The inherited-channel driver is the
narrow nonblocking fcntl/poll pattern from I2PR Plan 660, with one owner,
fixed per-operation and whole-fixture deadlines, no thread, socket or
runtime driver. It uses the explicit v1.2 SDK negotiation, signed manifest
range, and exact administrator-granted Sam + LocalService set; the other
services are refused.

A signed Secured process opens two private transient PRIMARY/STREAM
identity scopes, keyed by different synthetic NetworkIds. It checks
distinct private destinations without logging them, closes one scope and
proves the other retains its destination. It publishes one daemon-owned
ephemeral loopback local service; the host test sends an exact synthetic
IRC PING, the guest validates it with the IRC parser and responds with a
fixed PONG. The local detach must not affect the surviving SAM scope.
The guest closes all logical handles and unpublishes; the canonical
manager/daemon bridge must report zero live sessions/streams before
shutdown. The persistent catalog is then re-opened and the signed app
starts a fresh launch instance, repeating the contained exercise. No
external I2P peer, actual IRC service, user authentication or real chat
history is involved. Transient destinations are not persistent identity
keys. The transcript records only bounded verdicts and the fixture
loopback port, not destinations or secrets.

## Remaining managed bouncer boundary

The standalone daemon is not currently a Secured application. Its default
Tokio runtime creates OS worker threads, uses OS shutdown signals and
loopback TCP listeners, and SamProvider opens the external SAM bridge
TCP sockets. Secured AppHost instead has single-thread static ELF,
inherited EOF lifecycle and only granted logical streams. The SDK Session
has one mutable event owner; the standalone I2pStreamProvider returns
independent async ByteStream handles. A bounded adapter must multiplex
those handles, preserve per-NetworkId release/identity, support
correlated operations and partial frames, and propagate terminal EOF
without retries or cross-network delivery. The proof here is not that
production adapter. LocalService must likewise inject authenticated
stream I/O without exposing a guest TCP listener; startup and shutdown
need the manager lifecycle rather than host signals. Bounded IRC
owner/controller tasks, local auth, per-client playback cursors and
reconnect schedules must retain their standalone semantics.

The concrete SQLCipher Store starts a dedicated OS thread even for
`StorePath::Memory`. Its file-backed path depends on SQLite random writes,
truncation, locking/journal durability and synchronous blocking calls.
The Secured default-kill syscall policy does not permit pwrite64 or
ftruncate or thread creation; a manager-owned stable data directory
alone does not establish that any of these operations work. The
standalone open/init procedure also assumes local credentials and
exclusive state lease, which must not be bypassed. This fixture does
not open a database, store keys, weaken the sandbox, or claim durable
history or identity key recovery.

A preferred next architecture is a narrowly specified administrator-granted
router-owned durable state capability, scoped by verified publisher/AppId
and launch instance. It should expose only bounded named records or typed
transactions, not paths, file descriptors, arbitrary SQL or network I/O.
The host would own serialization, quotas, ordering, atomic commit and
restart recovery, with authenticated app/instance access, key management,
redacted failures, explicit durability receipts and cancellation rules
that distinguish committed from ambiguous operations. The IRC app would
map its bounded encrypted history, credentials and per-client cursors
onto that contract; account/identity segregation and multi-app denial
must be proved independently. This would also serve Mail without
duplicating storage authority.

An alternative is a deliberately constrained app-owned cooperative
storage format using only already-permitted bounded sequential file
operations, authenticated encryption with a reviewed provider, atomic
replace and fsync/recovery under the existing data-tree policy, and no
OS worker or arbitrary filesystem access. It requires substantial new
storage engineering, crash/rollback and cross-platform qualification,
and migration from SQLCipher. Neither option is implemented or proven
here. Do not broaden the sandbox or silently replace encrypted durable
state with RAM to make a managed app appear ready.

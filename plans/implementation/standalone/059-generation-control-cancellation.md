# Plan 059 — Generation-local controller cancellation

Status: active. Stacked on Plan 058 qualified head `72c2e2da1b9981f5ec8f665c0e581eb6fd4a7455`.

## Scope
The owner awaits the controller for setup actions and bound administrative
commands while the controller can be awaiting that same owner. The prerequisite
for scheduled online disconnect is to remove these cycles without abandoning
the joined ownership invariant.

Registration uses the existing bounded action decoder against private durable
storage. The owner drives one generation-local control future concurrently
with its existing select loop and a FIFO of at most 64 in-flight plus queued
requests combined. Terminal or detached sessions cancel their pending work;
teardown drops remaining futures before joining sessions and writer. The
controller discards only abandoned, not-yet-started generation-scoped requests.
Already-started serialized commands and external request commit behavior are
unchanged. The controller signals stop then joins before provider release.

## Acceptance
- Actual bound local control client changes its own channel presentation and
  deletes its own Network without deadlock; the other Network survives,
  upstream QUIT and local EOF observed, real durable store confirms deletion.
- Controlled abandoned queued generation request does not mutate state;
  external request with a dropped response retains existing behavior.
- Deterministic FIFO capacity + cancellation and inherited activity-window
  tests; no change to admission windows, session identity or replay.
- Native pinned CI, no ignored public/network tests, no release or merge.

Actual scheduled online disconnect remains separate. No external traffic,
new transport grants, or history availability guarantee.

## Admission fixture ordering

The existing admission reader, session writer and normal projection are
unchanged from the preceding main tree. Registration drains already-decoded
CAP and pre-away commands before transfer; PING can be answered during
registration, and its PONG uses the priority control queue, independently
of the normal projection. The same-read test must observe both full frames
rather than assume the first read containing PONG also contains welcome.
It retains the bound outcome and checks exactly one observed welcome and
PONG plus welcome before the normal 005 frame. Other welcome-burst tests
now wait for the 005 frame they already asserted, not an earlier frame.
The ordinary pipelined application-command registration boundary remains
separate work; this change does not claim a resolution of that behavior.

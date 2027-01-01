# Plan 060 — Per-Network online activity closure

Scope: enforce Plan 057–059's optional activity window across an admitted standalone Network generation, without changing default always-on behavior, durable policy schema, or provider routing.

## Acceptance

- Pin the second validated admission decision's policy through provider return, registration, and online operation; stored edits apply to later attempts.
- At an observed closing boundary, fence the upstream writer, stop queued writes, use the existing generic QUIT only between frames, and bound that close attempt to two seconds. Do not append to an ambiguous partial write or replay queued chat.
- Drop generation-bound control work and join existing downstream session/writer ownership, then admit only according to current policy. Retain identity, durable history and independent provider scope.
- Exercise the actual local wire path with a virtual clock, two Networks on a shared endpoint, jittered boundaries, an interrupted registration and an interrupted write. Keep the always-on Network responsive. Run native and managed qualification gates.

Non-goals: live policy reload, daemon administrative command, cancelling an already-started provider call, exact wall-clock teardown guarantees while admitted storage/handlers are executing, or live I2P/IRC qualification.

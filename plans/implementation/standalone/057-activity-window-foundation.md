# Plan 057 — Per-Network activity-window foundation

## Scope

Add optional UTC weekly activity schedules to the domain and durable typed Store. Existing deployments remain always-on; a missing row means disabled. The schedule model and storage are separate from the live owner lifecycle. No scheduler, reconnect behavior, CLI, SAM identity release or client attachment changes are included.

## Contract

- 1–32 nominal half-open weekly windows, bounded inward jitter, cyclic overlap rejection, explicit UTC and deterministic per-Network/per-occurrence derivation from a retained seed.
- Typed current decision and next effective boundary, with injected wall clock and stable restart semantics.
- Additive schema 8 to 9 migration; whole-set replacement in one transaction; network deletion cascade; independent policy and regular configuration updates; malformed rows fail closed at policy read.
- Source and synthetic local tests: boundary and wraparound, overlap and invalid inputs, fixed jitter vectors, fake clock and restart, encrypted same-server identity isolation, old schema migration, rollback and corrupt policy reads.

## Follow-up

The runtime controller must explicitly opt in, load policy before allocating upstream work, and reconcile it with the existing reconnect budget. A scheduled pause requires joined owner shutdown and catalog cleanup, preserves local retained history without promising offline message collection, and must not trigger a reconnect via downstream detach or attachment. Manual override is a separate explicit operation scoped to one identity until the next policy boundary. Clock jumps must reconcile current intent without replay. Keep real external traffic and M010 live closure separate.

# Plan 061 — Store worker wakeup and accepted-work drain

The bounded store worker polled its request queue after a 25 ms shutdown-only
wait. Sequential typed operations therefore accumulated artificial latency,
visible during channel-heavy startup. Shutdown could also discard a request
already removed from the queue before its outcome was delivered.

## Acceptance

- Wake the single worker on successful enqueue or shutdown, without polling or
  an additional request queue. Retain bounded typed overload and cancellation.
- Linearize admission with shutdown and drain every accepted request, including
  already-started or canceled-reply mutations; never hold the admission lock
  during SQLite work. Keep the existing commit-state and durability contracts.
- Preserve the actual diagnostics test and its channel-count/overflow assertions.
  Prove accepted cursor commits survive shutdown and subsequent store reopen.
  No new network permissions, schema, dependencies, or CI lanes.

# Plan 058 — Per-Network activity connect admission

Status: active. Depends on Plan 057. Scope: new upstream attempts; no scheduled online disconnection yet.

- The controller owns one task per durable Network and injects a civil-time source. The owner reads its scoped policy before global reconnect admission and again before provider acquisition. Missing policies preserve always-on behavior; corrupt or unavailable policies fail closed. No independent task or reconnect authority is introduced.
- A held owner waits on a bounded timer, services stop and refuses local attachment or live-dependent requests, and retains its durable identity and provider scope. Deletion and shutdown still join the owner before releasing that scope; stale catalog handles are removed when the controller stops an owner.
- Qualify the real controller and store with a virtual civil clock and scripted provider: two identities on one endpoint, paused startup, active window opening, no reconnect after stream loss in a closed window, controller refusal and joined deletion, closing while waiting for a permit, and malformed durable policy.
- Remaining: cancellation-safe online and in-flight activity transitions, including owner requests awaiting the controller, and operator schedule configuration. No public peer, anonymity, exact cutoff or M010 closure claim.

# 056 — Contiguous legacy live-write receipts

## Contract

Use the existing downstream writer acknowledgment and durable profile/buffer cursor. A socket write and flush, not queue acceptance, establishes delivery evidence. Only the next retained event after the current durable cursor may advance it. Multiple attachments of one profile share that profile's cursor; a different profile and a different Network's buffer do not.

A bounded generation-local receipt queue (256 pending entries, 32 examined per drain) is correlated to the durable event ID after append. A bounded ingest queue and the existing maximum sessions limit also bound pre-append receipts. Never await a writer or a live cursor commit in the live receipt drain. Submit one conditional atomic commit to the existing bounded store worker; an explicit durable commit receipt is observed without creating another queue. The worker checks the first retained row and advances in one transaction. If receipts are lost, fail, exceed capacity, or the store cannot commit, replay may duplicate delivery. A later receipt cannot retire a retained gap. A crash between socket write and cursor commit is at-least-once, not exactly-once. Legacy replay stops at a malformed or uncommitted predecessor. Explicit CHATHISTORY clients retain their existing independent history semantics.

## Qualification

- Reproduce an actual live frame reaching a durable profile and entering retained history on the prior source, but without the profile's cursor advancing.
- Verify actual live receipt and encrypted restart, independent profiles and capability surfaces, detachment and missed-only preload, a stalled/closed writer alongside a healthy profile, and a 51-event backlog that cannot be jumped by a later live receipt.
- Reuse the canonical tagged-frame parser for acknowledged replay; test a retained valid tag above the untagged frame ceiling.
- Preserve the original 400-line slow-store stress gate and prove the conditional store operation rejects cross-buffer, stale and gapped events.
- Run the native verification matrix; no public I2P traffic or managed-app production qualification is implied.

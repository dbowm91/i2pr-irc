# Optional upstream activity schedules

This library foundation represents an optional weekly policy for one durable Network (one IRC identity, not an endpoint or attached IRC client). A missing policy means always-on, preserving current bouncer behavior. Schema 9 migrates existing networks without enabling schedules.

The standalone daemon does not yet enforce these policies or expose a scheduling command. The following describes the typed Rust API for a future runtime controller.

- Week offsets are whole UTC seconds from Monday 00:00. Windows include the start and exclude the end; durations can cross midnight or Sunday into Monday. There is no local timezone or automatic daylight-saving adjustment.
- An enabled policy has 1–32 non-overlapping nominal windows, including across the week boundary. Adjacent windows are accepted. Clearing the policy is distinct from an invalid or empty enabled policy.
- Start jitter delays activation by up to the configured number of seconds; end jitter advances deactivation by up to its configured bound. Each bound is at most six hours, and their sum must be less than the window duration. Jitter never takes activity outside the operator's nominal interval.
- A stable 32-byte seed, distinct for each Network, is part of the stored configuration. SHA-256 derives two offsets from the seed, Network identity, nominal window, and UTC occurrence. It does not repeatedly sample the boundary as time advances. Restarting or evaluating the same occurrence yields the same bounds. A production caller should generate the seed from the existing OS-random capability when creating a new policy, and preserve it across edits unless deliberately replacing it.
- The decision evaluates current intent and returns the earliest subsequent effective boundary (if representable), not a history of missed events. An adjacent interval may keep intent unchanged at a boundary. The runtime must evaluate again on wake or clock change rather than blindly replaying earlier transitions.
- Deleting a Network removes its policy. Ordinary network-record edits preserve it. Invalid retained policy rows return a typed error; they are not treated as absent.

Example: nominal Monday 09:00–17:00 UTC, both boundaries jittered inward by at most 30 minutes.

```rust
use i2pr_irc_core::{ActivitySchedule, ActivityWindow, NetworkId, WallTime};
use i2pr_irc_store::StoreHandle;

async fn inspect_schedule(
    store: &StoreHandle,
    network: NetworkId,
    seed: [u8; 32],
    now: WallTime,
) -> Result<(), Box<dyn std::error::Error>> {
    let window = ActivityWindow::new(9 * 3600, 8 * 3600, 1800, 1800)?;
    let schedule = ActivitySchedule::new(seed, vec![window])?;
    store.save_activity_schedule(network, Some(&schedule)).await?;
    if let Some(saved) = store.load_activity_schedule(network).await? {
        let decision = saved.decision_at(network, now)?;
        println!("Current scheduled intent: {}", decision.active);
    }
    Ok(())
}
```

Use `save_activity_schedule(network, None)` to disable the library policy. Keep seeds and schedule information in the private state store; the standalone daemon's default SQLCipher store encrypts the database.

An upstream schedule is not a downstream detach mechanism. When the eventual controller intentionally disconnects upstream, the bouncer cannot receive new IRC messages during that time; local retained history is separate. Timing variation is not a guarantee of anonymity or resistance to identity correlation.

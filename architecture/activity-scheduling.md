# Optional upstream activity schedules

The activity-window library represents an optional weekly policy for one durable Network (one IRC identity, not an endpoint or attached IRC client). A missing policy means always-on, preserving current bouncer behavior. Schema 9 migrates existing networks without enabling schedules.

The standalone runtime controller now admits new upstream attempts only when the stored policy allows them. This is a connect-admission step, not complete scheduled connection management: a connection already in progress or online is not disconnected at a closing boundary. The daemon still has no scheduling command.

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

## Runtime connect admission

Controller-created owners use the process wall clock to evaluate the stored policy before requesting a reconnect permit, then re-read and evaluate it again after admission and immediately before the provider call. A missing stored policy permits the attempt. A paused or unreadable policy holds the owner idle without calling the provider, with one-second bounded rechecks of durable state and civil time. Wall-clock jumps are evaluated in place, without replaying missed windows. The existing reconnect backoff and global budget remain in force; a wait for a permit can consume a token if the window closes before the second check.

During a hold, the same durable Network and owner remain in the catalog. Operator diagnostics report idle with `activity-paused` or `activity-unavailable`; they do not imply a connection or pending reconnection. Local attachment and live-dependent commands are explicitly refused; an already registered downstream client receives a fixed unavailable error. The owner keeps no new history or messages on behalf of a missing upstream. Its SAM provider scope is not released until normal deletion or process shutdown; identities never switch between Networks.

A closing window does not yet cancel an in-flight connect or disconnect a registered connection. Once that connection fails or ends, no new attempt is admitted while the policy is observed closed. Automatic scheduled shutdown of an online generation remains separate work. The generation-local control prerequisite below removes the controller/owner await cycle so future online closure can use the existing joined teardown. Do not interpret the current step as an exact disconnection-time or anonymity guarantee. Direct low-level owners built without a runtime controller retain their existing independent API contract; the standalone daemon constructs its owners through the controller.

## Generation-local controller cancellation

Bound downstream administrative commands are polled as one generation-local future with a bounded FIFO (64 commands including the active command), not inline while the owner must service controller requests. Overflow is explicitly refused. The owner continues to handle upstream and supervisor events while a command awaits the controller. Session removal drops its queued work and active future; generation teardown drops all such work before closing local sessions and the upstream writer. It does not spawn detached tasks or replay a command in a later generation.

The controller checks a generation-scoped request's response channel before admission: an abandoned queued command is ignored. Once a request has begun its serialized controller mutation, it may complete even if its initiating session disappears; loss of its reply is not rollback or a reason to retry. External control handles retain their existing behavior. A bound client that deletes or replaces its own Network should expect its connection to close, not an acknowledgement that cannot be delivered after joined teardown.

Registration reads the same bounded, typed action-set decoder directly from the private store, leaving mutation ownership with the controller. The controller signals and joins the owner without awaiting an additional stop-command acknowledgement. This is a lifecycle prerequisite only; running upstream activity windows still have connect-admission behavior until the next online-disconnect change is qualified.

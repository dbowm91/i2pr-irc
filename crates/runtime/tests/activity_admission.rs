use i2pr_irc_core::{
    ActivitySchedule, ActivityWindow, ClientId, I2pEndpoint, NetworkId, SessionId, VirtualWallClock,
};
use i2pr_irc_runtime::{
    AdmissionOutcome, RuntimeControlHandle, RuntimeController, RuntimeError,
    admission::{DownstreamAdmission, NetworkSelection},
    reconnect::{ReconnectBudget, ReconnectScheduler},
};
use i2pr_irc_store::{NetworkRecord, Store, StorePath, testing};
use i2pr_irc_testkit::{FakeI2pStreamProvider, FaultScript, ScriptedStream};
use std::{sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const CEILING: Duration = Duration::from_secs(15);
const THURSDAY: u32 = 3 * 24 * 60 * 60;

fn record(network: u64, nick: &str) -> NetworkRecord {
    NetworkRecord {
        network: NetworkId(network),
        display_name: format!("net-{network}"),
        endpoint: I2pEndpoint::parse("irc.example.i2p").unwrap(),
        nick: nick.into(),
        username: "user".into(),
        realname: "bouncer".into(),
        auto_away: false,
        keep_nick: false,
        sasl: None,
        desired_channels: Vec::new(),
    }
}

fn policy(start: u32) -> ActivitySchedule {
    ActivitySchedule::new([7; 32], vec![ActivityWindow::new(start, 10, 0, 0).unwrap()]).unwrap()
}

async fn wait_for_scope(provider: &FakeI2pStreamProvider, network: NetworkId) {
    tokio::time::timeout(CEILING, async {
        while !provider.requested_scopes().contains(&network) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected mock upstream attempt");
}

async fn wait_for_hold(control: &RuntimeControlHandle, network: NetworkId, reason: &str) {
    tokio::time::timeout(CEILING, async {
        loop {
            if let Ok(report) = control.diagnostics(Some(network)).await
                && report.networks[0].last_error == Some(reason)
            {
                let status = &report.networks[0];
                assert_eq!(status.phase.as_deref(), Some("idle"));
                assert_eq!(status.generation, None);
                assert_eq!(status.sessions_attached, 0);
                assert_eq!(status.sessions_active, 0);
                assert_eq!(status.channels_visible, 0);
                assert_eq!(status.channels_detached, 0);
                assert_eq!(status.next_retry_delay, None);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("activity hold becomes observable");
}

#[tokio::test]
async fn scheduled_identity_waits_and_reopens_without_affecting_always_on_identity() {
    let store = Store::open(&StorePath::Memory).unwrap();
    let handle = store.handle_clone();
    let scheduled = NetworkId(1);
    let always_on = NetworkId(2);
    handle.save_network(&record(1, "alpha")).await.unwrap();
    handle.save_network(&record(2, "beta")).await.unwrap();
    handle
        .save_activity_schedule(scheduled, Some(&policy(THURSDAY + 10)))
        .await
        .unwrap();

    let clock = VirtualWallClock::default();
    let provider = Arc::new(FakeI2pStreamProvider::default());
    for _ in 0..2 {
        provider.queue_outcome(Ok(FaultScript::default())).unwrap();
    }
    let (controller, control) = RuntimeController::new(provider.clone(), handle.clone());
    let mut controller = controller.with_activity_clock(Arc::new(clock.clone()));
    let task = tokio::spawn(async move { controller.serve().await });

    wait_for_hold(&control, scheduled, "activity-paused").await;
    wait_for_scope(&provider, always_on).await;
    let _other_peer = tokio::time::timeout(CEILING, provider.take_peer())
        .await
        .unwrap();
    assert_eq!(provider.requested_scopes(), vec![always_on]);
    assert!(matches!(
        tokio::time::timeout(CEILING, control.reconcile(scheduled))
            .await
            .unwrap(),
        Err(RuntimeError::ActivityPaused)
    ));

    let (mut client, stream, _faults) = ScriptedStream::pair(FaultScript::default());
    let admission = DownstreamAdmission::with_registration_timeout(
        Some(NetworkSelection {
            network: scheduled,
            expected_nick: "alpha".into(),
        }),
        control.clone(),
        SessionId(101),
        ClientId(7),
        CEILING,
    );
    let attachment = tokio::spawn(async move { admission.run(Box::new(stream)).await });
    client
        .write_all(b"NICK alpha\r\nUSER user 0 * :client\r\n")
        .await
        .unwrap();
    tokio::time::timeout(CEILING, async {
        let mut response = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let count = client.read(&mut buf).await.unwrap();
            assert_ne!(count, 0, "client closed before activity refusal");
            response.extend_from_slice(&buf[..count]);
            assert!(response.len() <= 16 * 1024);
            if response
                .windows(b"ERROR :Upstream unavailable\r\n".len())
                .any(|window| window == b"ERROR :Upstream unavailable\r\n")
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        tokio::time::timeout(CEILING, attachment)
            .await
            .unwrap()
            .unwrap(),
        AdmissionOutcome::Refused
    );
    assert_eq!(provider.requested_scopes(), vec![always_on]);

    clock.advance(10).unwrap();
    wait_for_scope(&provider, scheduled).await;
    let scheduled_peer = tokio::time::timeout(CEILING, provider.take_peer())
        .await
        .unwrap();
    clock.advance(10).unwrap();
    drop(scheduled_peer);
    wait_for_hold(&control, scheduled, "activity-paused").await;
    assert_eq!(provider.requested_scopes(), vec![always_on, scheduled]);

    assert!(
        tokio::time::timeout(CEILING, control.delete(scheduled))
            .await
            .unwrap()
            .unwrap()
    );
    assert_eq!(provider.released_scopes(), vec![scheduled]);
    let snapshot = control.status().await.unwrap();
    assert_eq!(snapshot.networks.len(), 1);
    assert_eq!(snapshot.networks[0].network, always_on);
    assert!(snapshot.networks[0].live);

    control.request_stop();
    tokio::time::timeout(CEILING, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn a_window_closed_during_shared_admission_never_reaches_the_provider() {
    let store = Store::open(&StorePath::Memory).unwrap();
    let handle = store.handle_clone();
    let scheduled = NetworkId(1);
    handle.save_network(&record(1, "alpha")).await.unwrap();
    handle
        .save_activity_schedule(scheduled, Some(&policy(THURSDAY)))
        .await
        .unwrap();

    let clock = VirtualWallClock::default();
    let provider = Arc::new(FakeI2pStreamProvider::default());
    let scheduler = ReconnectScheduler::new(ReconnectBudget {
        max_in_flight: 1,
        ..ReconnectBudget::default()
    })
    .unwrap();
    let blocker = scheduler.acquire(NetworkId(2)).await.unwrap();
    let (controller, control) =
        RuntimeController::with_reconnect(provider.clone(), handle, scheduler.clone());
    let mut controller = controller.with_activity_clock(Arc::new(clock.clone()));
    let task = tokio::spawn(async move { controller.serve().await });
    tokio::time::timeout(CEILING, async {
        while scheduler.diagnostics().pending_waiters != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    clock.advance(10).unwrap();
    drop(blocker);
    wait_for_hold(&control, scheduled, "activity-paused").await;
    assert!(provider.requested_scopes().is_empty());
    assert_eq!(scheduler.diagnostics().in_flight, 0);
    assert_eq!(scheduler.diagnostics().pending_waiters, 0);

    control.request_stop();
    tokio::time::timeout(CEILING, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn corrupt_activity_schedule_is_unavailable_not_always_on() {
    let dir = testing::temp_dir("runtime-activity-corrupt");
    let path = dir.db("activity.sqlite3");
    let scheduled = NetworkId(1);
    let store = Store::open(&StorePath::File(path.clone())).unwrap();
    let handle = store.handle_clone();
    handle.save_network(&record(1, "alpha")).await.unwrap();
    handle
        .save_activity_schedule(scheduled, Some(&policy(THURSDAY)))
        .await
        .unwrap();
    store.shutdown().unwrap();
    testing::execute(&path, "DELETE FROM network_activity_windows;");

    let store = Store::open(&StorePath::File(path)).unwrap();
    let provider = Arc::new(FakeI2pStreamProvider::default());
    let (controller, control) = RuntimeController::new(provider.clone(), store.handle_clone());
    let mut controller = controller.with_activity_clock(Arc::new(VirtualWallClock::default()));
    let task = tokio::spawn(async move { controller.serve().await });

    wait_for_hold(&control, scheduled, "activity-unavailable").await;
    assert!(provider.requested_scopes().is_empty());
    assert!(matches!(
        tokio::time::timeout(CEILING, control.reconcile(scheduled))
            .await
            .unwrap(),
        Err(RuntimeError::ActivityUnavailable)
    ));
    control.request_stop();
    tokio::time::timeout(CEILING, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    store.shutdown().unwrap();
}

async fn read_until(stream: &mut ScriptedStream, marker: &[u8]) -> Vec<u8> {
    tokio::time::timeout(CEILING, async {
        let mut bytes = Vec::new();
        while !bytes.windows(marker.len()).any(|window| window == marker) {
            let mut buf = [0u8; 1024];
            let count = stream.read(&mut buf).await.unwrap();
            assert!(count > 0, "stream closed before expected frame");
            bytes.extend_from_slice(&buf[..count]);
            assert!(bytes.len() < 32 * 1024);
        }
        bytes
    })
    .await
    .expect("expected local scripted wire frame")
}

async fn register_peer(peer: &mut ScriptedStream, nick: &str) {
    let registration = read_until(peer, b"USER user 0 * :bouncer\r\n").await;
    assert!(String::from_utf8_lossy(&registration).contains(&format!("NICK {nick}\r\n")));
    peer.write_all(format!(":srv CAP * LS :\r\n:srv 001 {nick} :welcome\r\n").as_bytes())
        .await
        .unwrap();
    read_until(peer, b"CAP END\r\n").await;
}

async fn wait_online(control: &RuntimeControlHandle, network: NetworkId) -> u64 {
    tokio::time::timeout(CEILING, async {
        loop {
            let report = control.diagnostics(Some(network)).await.unwrap();
            let status = &report.networks[0];
            if status.phase.as_deref() == Some("online") {
                return status.generation.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("network becomes online")
}

async fn attach_client(
    control: &RuntimeControlHandle,
    network: NetworkId,
    nick: &str,
) -> ScriptedStream {
    let (mut client, stream, _faults) = ScriptedStream::pair(FaultScript::default());
    let session = SessionId(104);
    let admission = DownstreamAdmission::with_registration_timeout(
        Some(NetworkSelection {
            network,
            expected_nick: nick.into(),
        }),
        control.clone(),
        session,
        ClientId(7),
        CEILING,
    );
    let task = tokio::spawn(async move { admission.run(Box::new(stream)).await });
    client
        .write_all(format!("NICK {nick}\r\nUSER user 0 * :client\r\n").as_bytes())
        .await
        .unwrap();
    read_until(&mut client, b" 001 ").await;
    assert_eq!(
        tokio::time::timeout(CEILING, task).await.unwrap().unwrap(),
        AdmissionOutcome::Bound { network, session }
    );
    client
}

#[tokio::test]
async fn online_schedule_closes_one_identity_and_reopens_same_scope_without_peer_failure() {
    let store = Store::open(&StorePath::Memory).unwrap();
    let handle = store.handle_clone();
    let scheduled = NetworkId(1);
    let always_on = NetworkId(2);
    handle.save_network(&record(1, "alpha")).await.unwrap();
    handle.save_network(&record(2, "beta")).await.unwrap();
    let schedule = ActivitySchedule::new(
        [9; 32],
        vec![
            ActivityWindow::new(THURSDAY + 10, 10, 2, 2).unwrap(),
            ActivityWindow::new(THURSDAY + 30, 10, 2, 2).unwrap(),
        ],
    )
    .unwrap();
    handle
        .save_activity_schedule(scheduled, Some(&schedule))
        .await
        .unwrap();
    let clock = VirtualWallClock::default();
    use i2pr_irc_core::WallClock;
    let provider = Arc::new(FakeI2pStreamProvider::default());
    for _ in 0..3 {
        provider.queue_outcome(Ok(FaultScript::default())).unwrap();
    }
    let (controller, control) = RuntimeController::new(provider.clone(), handle.clone());
    let mut controller = controller.with_activity_clock(Arc::new(clock.clone()));
    let task = tokio::spawn(async move { controller.serve().await });
    wait_for_hold(&control, scheduled, "activity-paused").await;
    let mut beta = tokio::time::timeout(CEILING, provider.take_peer())
        .await
        .unwrap();
    register_peer(&mut beta, "beta").await;
    let beta_generation = wait_online(&control, always_on).await;

    let first = schedule
        .decision_at(scheduled, clock.now())
        .unwrap()
        .next_boundary
        .unwrap();
    clock
        .advance(first.unix_seconds() - clock.now().unix_seconds())
        .unwrap();
    let mut alpha = tokio::time::timeout(CEILING, provider.take_peer())
        .await
        .unwrap();
    register_peer(&mut alpha, "alpha").await;
    let alpha_generation = wait_online(&control, scheduled).await;
    let mut client = attach_client(&control, scheduled, "alpha").await;
    client
        .write_all(b"PRIVMSG friend :before-window-close\r\n")
        .await
        .unwrap();
    read_until(&mut alpha, b"PRIVMSG friend :before-window-close\r\n").await;

    let closing = schedule
        .decision_at(scheduled, clock.now())
        .unwrap()
        .next_boundary
        .unwrap();
    clock
        .advance(closing.unix_seconds() - clock.now().unix_seconds())
        .unwrap();
    // The peer remains open throughout the transition. Only the owner can end it.
    let mut quit = Vec::new();
    tokio::time::timeout(CEILING, alpha.read_to_end(&mut quit))
        .await
        .unwrap()
        .unwrap();
    let quit = String::from_utf8_lossy(&quit);
    assert_eq!(
        quit.matches("QUIT :Bouncer shutting down\r\n").count(),
        1,
        "{quit}"
    );
    assert!(quit.ends_with("QUIT :Bouncer shutting down\r\n"));
    let mut local = Vec::new();
    tokio::time::timeout(CEILING, client.read_to_end(&mut local))
        .await
        .unwrap()
        .unwrap();
    wait_for_hold(&control, scheduled, "activity-paused").await;
    assert_eq!(provider.requested_scopes(), vec![always_on, scheduled]);
    assert!(provider.released_scopes().is_empty());
    assert_eq!(wait_online(&control, always_on).await, beta_generation);
    beta.write_all(b"PING :beta-still-online\r\n")
        .await
        .unwrap();
    let beta_wire = read_until(&mut beta, b"PONG :beta-still-online\r\n").await;
    assert!(!String::from_utf8_lossy(&beta_wire).contains("QUIT"));
    tokio::time::sleep(Duration::from_millis(1150)).await;
    assert_eq!(provider.requested_scopes(), vec![always_on, scheduled]);

    let reopening = schedule
        .decision_at(scheduled, clock.now())
        .unwrap()
        .next_boundary
        .unwrap();
    clock
        .advance(reopening.unix_seconds() - clock.now().unix_seconds())
        .unwrap();
    let mut replacement = tokio::time::timeout(CEILING, provider.take_peer())
        .await
        .unwrap();
    register_peer(&mut replacement, "alpha").await;
    assert!(wait_online(&control, scheduled).await > alpha_generation);
    replacement
        .write_all(b"PING :alpha-new-generation\r\n")
        .await
        .unwrap();
    let wire = read_until(&mut replacement, b"PONG :alpha-new-generation\r\n").await;
    assert!(!String::from_utf8_lossy(&wire).contains("before-window-close"));
    assert_eq!(
        provider.requested_scopes(),
        vec![always_on, scheduled, scheduled]
    );
    assert!(provider.released_scopes().is_empty());
    assert_eq!(wait_online(&control, always_on).await, beta_generation);
    control.request_stop();
    tokio::time::timeout(CEILING, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn closed_window_cancels_stalled_write_and_never_replays_queued_chat() {
    let store = Store::open(&StorePath::Memory).unwrap();
    let handle = store.handle_clone();
    let network = NetworkId(1);
    handle.save_network(&record(1, "alpha")).await.unwrap();
    let schedule = ActivitySchedule::new(
        [7; 32],
        vec![
            ActivityWindow::new(THURSDAY, 10, 0, 0).unwrap(),
            ActivityWindow::new(THURSDAY + 30, 10, 0, 0).unwrap(),
        ],
    )
    .unwrap();
    handle
        .save_activity_schedule(network, Some(&schedule))
        .await
        .unwrap();
    let clock = VirtualWallClock::default();
    let provider = Arc::new(FakeI2pStreamProvider::default());
    provider
        .queue_outcome(Ok(FaultScript {
            capture_writes: true,
            ..Default::default()
        }))
        .unwrap();
    provider.queue_outcome(Ok(FaultScript::default())).unwrap();
    let (controller, control) = RuntimeController::new(provider.clone(), handle.clone());
    let mut controller = controller.with_activity_clock(Arc::new(clock.clone()));
    let task = tokio::spawn(async move { controller.serve().await });
    let mut peer = tokio::time::timeout(CEILING, provider.take_peer())
        .await
        .unwrap();
    let faults = tokio::time::timeout(CEILING, provider.take_controller())
        .await
        .unwrap();
    register_peer(&mut peer, "alpha").await;
    wait_online(&control, network).await;
    let mut client = attach_client(&control, network, "alpha").await;
    faults.stall_write(0, true);
    client
        .write_all(b"PRIVMSG friend :uncertain-first\r\nPRIVMSG friend :queued-second\r\n")
        .await
        .unwrap();
    tokio::time::timeout(CEILING, async {
        loop {
            let report = control.diagnostics(Some(network)).await.unwrap();
            if report.networks[0].upstream_normal_queue_depth > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queued chat behind stalled writer");
    clock.advance(10).unwrap();
    let mut wire = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), peer.read_to_end(&mut wire))
        .await
        .expect("scheduled close bounded even under stalled write")
        .unwrap();
    let trace = faults.bytes_written(0);
    assert!(!faults.trace_truncated(0));
    assert!(!String::from_utf8_lossy(&trace).contains("uncertain-first"));
    assert!(!String::from_utf8_lossy(&trace).contains("queued-second"));
    let mut local = Vec::new();
    tokio::time::timeout(CEILING, client.read_to_end(&mut local))
        .await
        .unwrap()
        .unwrap();
    wait_for_hold(&control, network, "activity-paused").await;
    assert_eq!(provider.requested_scopes(), vec![network]);
    clock.advance(20).unwrap();
    let mut replacement = tokio::time::timeout(CEILING, provider.take_peer())
        .await
        .unwrap();
    register_peer(&mut replacement, "alpha").await;
    wait_online(&control, network).await;
    replacement
        .write_all(b"PING :replacement-ready\r\n")
        .await
        .unwrap();
    let wire = read_until(&mut replacement, b"PONG :replacement-ready\r\n").await;
    let wire = String::from_utf8_lossy(&wire);
    assert!(!wire.contains("uncertain-first"));
    assert!(!wire.contains("queued-second"));
    assert_eq!(provider.requested_scopes(), vec![network, network]);
    control.request_stop();
    tokio::time::timeout(CEILING, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn closing_window_during_registration_drops_unregistered_upstream() {
    let store = Store::open(&StorePath::Memory).unwrap();
    let handle = store.handle_clone();
    let network = NetworkId(1);
    handle.save_network(&record(1, "alpha")).await.unwrap();
    handle
        .save_activity_schedule(network, Some(&policy(THURSDAY)))
        .await
        .unwrap();
    let clock = VirtualWallClock::default();
    let provider = Arc::new(FakeI2pStreamProvider::default());
    provider.queue_outcome(Ok(FaultScript::default())).unwrap();
    let (controller, control) = RuntimeController::new(provider.clone(), handle);
    let mut controller = controller.with_activity_clock(Arc::new(clock.clone()));
    let task = tokio::spawn(async move { controller.serve().await });
    let mut peer = tokio::time::timeout(CEILING, provider.take_peer())
        .await
        .unwrap();
    read_until(&mut peer, b"USER user 0 * :bouncer\r\n").await;
    // Deliberately withhold server registration acknowledgement and leave the peer open.
    clock.advance(10).unwrap();
    let mut wire = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), peer.read_to_end(&mut wire))
        .await
        .unwrap()
        .unwrap();
    assert!(wire.is_empty());
    wait_for_hold(&control, network, "activity-paused").await;
    assert_eq!(provider.requested_scopes(), vec![network]);
    control.request_stop();
    tokio::time::timeout(CEILING, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    store.shutdown().unwrap();
}

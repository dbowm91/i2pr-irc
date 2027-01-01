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

use i2pr_irc_core::{ActivitySchedule, ActivityWindow, I2pEndpoint, NetworkId, WallTime};
use i2pr_irc_store::{
    CommitState, NetworkRecord, Store, StoreErrorKind, StoreKey, StoreOpenOptions, StorePath,
    fallback_display_name, testing,
};

fn network(id: u64, nick: &str) -> NetworkRecord {
    NetworkRecord {
        network: NetworkId(id),
        display_name: fallback_display_name(NetworkId(id)),
        endpoint: I2pEndpoint::parse("irc.example.i2p").unwrap(),
        nick: nick.into(),
        username: "user".into(),
        realname: "bouncer".into(),
        auto_away: false,
        keep_nick: false,
        sasl: None,
        desired_channels: vec![],
    }
}

fn policy(seed: u8, start: u32) -> ActivitySchedule {
    ActivitySchedule::new(
        [seed; 32],
        vec![ActivityWindow::new(start, 4000, 100, 120).unwrap()],
    )
    .unwrap()
}

fn encrypted(path: &std::path::Path) -> Store {
    Store::open_with_options(
        &StorePath::File(path.to_path_buf()),
        StoreOpenOptions::encrypted(StoreKey::from_bytes([0x42; 32])),
    )
    .unwrap()
}

#[tokio::test]
async fn schedules_are_independent_and_restart_stable_in_encrypted_store() {
    let dir = testing::temp_dir("activity-encrypted");
    let path = dir.db("activity.sqlite3");
    let first = NetworkId(1);
    let second = NetworkId(2);
    let first_policy = policy(7, 259_200);
    let second_policy = policy(11, 263_200);
    let store = encrypted(&path);
    let handle = store.handle();
    handle.save_network(&network(1, "alpha")).await.unwrap();
    handle.save_network(&network(2, "beta")).await.unwrap();
    assert_eq!(handle.load_activity_schedule(first).await.unwrap(), None);
    assert_eq!(handle.load_activity_schedule(second).await.unwrap(), None);

    handle
        .save_activity_schedule(first, Some(&first_policy))
        .await
        .unwrap();
    handle
        .save_activity_schedule(second, Some(&second_policy))
        .await
        .unwrap();
    let mut renamed = network(1, "renamed");
    renamed.display_name = "renamed network".into();
    handle.save_network(&renamed).await.unwrap();
    let before = first_policy.decision_at(first, WallTime(150)).unwrap();
    assert!(before.active);
    assert!(
        !second_policy
            .decision_at(second, WallTime(150))
            .unwrap()
            .active
    );
    drop(handle);
    store.shutdown().unwrap();

    let store = encrypted(&path);
    let handle = store.handle();
    let loaded = handle.load_activity_schedule(first).await.unwrap().unwrap();
    assert_eq!(loaded, first_policy);
    assert_eq!(loaded.decision_at(first, WallTime(150)).unwrap(), before);
    assert_eq!(
        handle.load_activity_schedule(second).await.unwrap(),
        Some(second_policy.clone())
    );
    handle.save_activity_schedule(first, None).await.unwrap();
    assert_eq!(handle.load_activity_schedule(first).await.unwrap(), None);
    assert_eq!(
        handle.load_activity_schedule(second).await.unwrap(),
        Some(second_policy)
    );
    handle.remove_network(second).await.unwrap();
    handle.save_network(&network(2, "new-beta")).await.unwrap();
    assert_eq!(handle.load_activity_schedule(second).await.unwrap(), None);
    drop(handle);
    store.shutdown().unwrap();
}

#[tokio::test]
async fn replacement_is_atomic_and_unknown_network_is_not_disabled() {
    let dir = testing::temp_dir("activity-rollback");
    let path = dir.db("activity.sqlite3");
    let id = NetworkId(1);
    let old = policy(7, 0);
    let new = policy(11, 10_000);
    let store = Store::open(&StorePath::File(path.clone())).unwrap();
    let handle = store.handle();
    let unknown = NetworkId(2);
    assert_eq!(
        handle
            .load_activity_schedule(unknown)
            .await
            .unwrap_err()
            .kind(),
        &StoreErrorKind::InvalidRequest("unknown activity schedule network")
    );
    assert_eq!(
        handle
            .save_activity_schedule(unknown, None)
            .await
            .unwrap_err()
            .kind(),
        &StoreErrorKind::InvalidRequest("unknown activity schedule network")
    );
    handle.save_network(&network(1, "alpha")).await.unwrap();
    handle.save_activity_schedule(id, Some(&old)).await.unwrap();
    drop(handle);
    store.shutdown().unwrap();

    testing::execute(
        &path,
        "CREATE TRIGGER reject_activity BEFORE INSERT ON network_activity_windows
         BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;",
    );
    let store = Store::open(&StorePath::File(path.clone())).unwrap();
    let handle = store.handle();
    let failure = handle
        .save_activity_schedule(id, Some(&new))
        .await
        .unwrap_err();
    assert_eq!(failure.commit_state(), CommitState::RolledBack);
    assert_eq!(handle.load_activity_schedule(id).await.unwrap(), Some(old));
    drop(handle);
    store.shutdown().unwrap();

    testing::execute(&path, "DROP TRIGGER reject_activity;");
    let store = Store::open(&StorePath::File(path.clone())).unwrap();
    let handle = store.handle();
    handle.save_activity_schedule(id, Some(&new)).await.unwrap();
    assert_eq!(handle.load_activity_schedule(id).await.unwrap(), Some(new));
    handle.remove_network(id).await.unwrap();
    assert_eq!(
        testing::count(&path, "SELECT count(*) FROM network_activity_schedules"),
        0
    );
    assert_eq!(
        testing::count(&path, "SELECT count(*) FROM network_activity_windows"),
        0
    );
    drop(handle);
    store.shutdown().unwrap();
}

#[tokio::test]
async fn malformed_policy_rows_fail_closed_instead_of_becoming_always_on() {
    let dir = testing::temp_dir("activity-corrupt");
    let path = dir.db("activity.sqlite3");
    let id = NetworkId(1);
    let store = Store::open(&StorePath::File(path.clone())).unwrap();
    let handle = store.handle();
    handle.save_network(&network(1, "alpha")).await.unwrap();
    handle
        .save_activity_schedule(id, Some(&policy(7, 0)))
        .await
        .unwrap();
    drop(handle);
    store.shutdown().unwrap();

    testing::execute(
        &path,
        "INSERT INTO network_activity_windows
            (network_id, position, start_second, duration_seconds,
             start_jitter_seconds, end_jitter_seconds)
         VALUES (1, 1, 10, 3000, 0, 0);",
    );
    let store = Store::open(&StorePath::File(path.clone())).unwrap();
    let handle = store.handle();
    assert_eq!(
        handle.load_activity_schedule(id).await.unwrap_err().kind(),
        &StoreErrorKind::Corrupt("activity schedule")
    );
    drop(handle);
    store.shutdown().unwrap();

    testing::execute(&path, "DELETE FROM network_activity_windows;");
    let store = Store::open(&StorePath::File(path)).unwrap();
    let handle = store.handle();
    assert_eq!(
        handle.load_activity_schedule(id).await.unwrap_err().kind(),
        &StoreErrorKind::Corrupt("activity schedule")
    );
    drop(handle);
    store.shutdown().unwrap();
}

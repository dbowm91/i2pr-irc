#!/usr/bin/env python3
"""Extend only the disposable signed-package harness at the pinned router revision."""
import pathlib
import sys

path = pathlib.Path(sys.argv[1]) / "crates/i2pr-daemon/src/app_runtime_qualification.rs"
source = path.read_text()
assert source.count("    fn signed_fixture_package_with_capabilities(") == 1
assert source.count("        expected_datagrams: usize,") == 1
marker = "    async fn wait_for_managed_transcripts("
assert source.count(marker) == 1
source = source.replace(marker, r"""    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[tokio::test]
    async fn signed_external_irc_owner_combined_grants() {
        let external = std::env::var_os(EXTERNAL_APP_BINARY).expect("external IRC owner fixture required");
        let bytes = std::fs::read(external).expect("external static app");
        let scratch = Scratch::new("external-irc-owner");
        let root = scratch.path.join("managed-apps");
        let store = AppStateStore::open(&root).expect("state store opens");
        let app_id = AppId::parse("catalog.irc.owner.samwirev12").expect("IRC owner app id");
        let archive = scratch.path.join("irc-owner.i2prapp");
        let publisher = signed_fixture_package_with_capabilities(
            &archive, &app_id, &bytes, &["sam", "local_service"]);
        let installed = store.install_package(&archive).expect("signed probe installs");
        assert_eq!(installed.identity.app_id, app_id);
        store.mutate(|state| {
            state.trusted_publishers.push(publisher.clone());
            state.apps.push(AppPolicy {
                publisher_id: publisher.clone(),
                app_id: app_id.clone(),
                selected: Some(installed.identity.clone()),
                granted_capabilities: vec![Capability::Sam, Capability::LocalService],
                launch_profile: Some(LaunchProfile::Secured),
                autostart: true,
                max_connections: 4,
                resource_ceilings: ResourceCeilings {
                    memory_bytes: Some(512 * 1024 * 1024),
                    open_files: Some(64),
                },
            });
            Ok(())
        }).expect("persist explicit trust and exact grants");
        let ids = [app_id];
        let data = root.join("app-data").join(&publisher).join(ids[0].as_str());
        let mut seen = BTreeSet::new();
        let mut previous_instance = None;
        for _ in 0..2 {
            let peer = async {
                let port = tokio::time::timeout(DEADLINE, async {
                    loop {
                        if let Ok(entries) = std::fs::read_dir(&data) {
                            for entry in entries.flatten() {
                                if seen.contains(&entry.path()) {
                                    continue;
                                }
                                for row in read_transcript(&entry.path()) {
                                    if row["step"] == "irc-listening" {
                                        return row["detail"]["port"].as_u64().unwrap() as u16;
                                    }
                                }
                            }
                        }
                        tokio::time::sleep(POLL_STEP).await;
                    }
                }).await.expect("owner local service published");
                let mut client = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                    .await.expect("daemon-owned local listener");
                tokio::io::AsyncWriteExt::write_all(&mut client, b"PING :managed-owner-fixture\r\n")
                    .await.expect("synthetic local request");
                let expected = b":bouncer PONG bouncer :managed-owner-fixture\r\n";
                let mut bytes = vec![0; expected.len()];
                tokio::time::timeout(DEADLINE, client.read_exact(&mut bytes))
                    .await.expect("local PONG deadline").expect("local PONG read");
                assert_eq!(bytes, expected);
                let mut trailing = [0; 1];
                assert_eq!(tokio::time::timeout(DEADLINE, client.read(&mut trailing))
                    .await.expect("local close deadline").expect("local close"), 0);
            };
            let ((outcome, paths), ()) = tokio::join!(
                run_persistent_catalog(&root, &ids, &seen, 0), peer
            );
            outcome.assert_succeeded("signed secured combined IRC fixture");
            assert_eq!(outcome.detail("capabilities"), &serde_json::json!(["Sam","LocalService"]));
            assert_eq!(outcome.detail("identities-distinct"), &serde_json::json!(true));
            assert_eq!(outcome.detail("sibling-survived"), &serde_json::json!(true));
            assert_eq!(outcome.detail("owner-lifecycle"), &serde_json::json!({
                "local_pong":true,"closed":3,"unpublished":true,"sibling_after_detach":true
            }));
            assert_eq!((outcome.sessions, outcome.streams), (0, 0));
            assert_eq!(paths.len(), 1);
            assert!(seen.is_disjoint(&paths));
            seen.extend(paths);
            let instance = outcome.detail("start")["instance"].as_str().unwrap().to_owned();
            assert_ne!(previous_instance.as_ref(), Some(&instance));
            previous_instance = Some(instance);
        }
        println!("PASS: two signed Secured catalog launches, combined grants, independent transient identities, sibling survives release and local detach, zero live handles");
    }

""" + marker)
before_cleanup = """        let (sessions, streams) = bridge.counts().await;

        // Closing the bridge closes its owned transport;"""
assert source.count(before_cleanup) == 1
source = source.replace(before_cleanup, """        if app_ids.len() == 1 && app_ids[0].as_str() == "catalog.irc.owner.samwirev12" {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    if bridge.counts().await == (0, 0) {
                        break;
                    }
                    tokio::time::sleep(POLL_STEP).await;
                }
            }).await.expect("manager must retire the completed app session");
        }
        let (sessions, streams) = bridge.counts().await;

        // Closing the bridge closes its owned transport;""")
path.write_text(source)

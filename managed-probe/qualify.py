#!/usr/bin/env python3
"""Adapt the exact upstream signed-package test harness, not product code."""
import pathlib
import sys

path = pathlib.Path(sys.argv[1]) / "crates/i2pr-daemon/src/app_runtime_qualification.rs"
source = path.read_text()
signature = "    fn signed_fixture_package(path: &Path, app_id: &AppId, application: &[u8]) -> String {"
assert source.count(signature) == 1
source = source.replace(signature, """    fn signed_fixture_package(path: &Path, app_id: &AppId, application: &[u8]) -> String {
        signed_fixture_package_with_capabilities(path, app_id, application, &["sam", "i2cp"])
    }

    fn signed_fixture_package_with_capabilities(
        path: &Path, app_id: &AppId, application: &[u8], capabilities: &[&str],
    ) -> String {""")
marker = '"requested_capabilities": ["sam", "i2cp"],'
assert source.count(marker) == 1
source = source.replace(marker, '"requested_capabilities": capabilities,')
marker = "    async fn wait_for_managed_transcripts("
assert source.count(marker) == 1
source = source.replace(marker, """    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[tokio::test]
    async fn signed_external_irc_probe_uses_only_sam() {
        let external = std::env::var_os(EXTERNAL_APP_BINARY).expect("external IRC probe required");
        let bytes = std::fs::read(external).expect("external static app");
        let scratch = Scratch::new("external-irc");
        let root = scratch.path.join("managed-apps");
        let store = AppStateStore::open(&root).expect("state store opens");
        let app_id = AppId::parse("catalog.irc.sam").expect("IRC probe app id");
        let archive = scratch.path.join("irc.i2prapp");
        let publisher = signed_fixture_package_with_capabilities(&archive, &app_id, &bytes, &["sam"]);
        let installed = store.install_package(&archive).expect("signed probe installs");
        assert_eq!(installed.identity.app_id, app_id);
        store.mutate(|state| {
            state.trusted_publishers.push(publisher.clone());
            state.apps.push(AppPolicy {
                publisher_id: publisher.clone(),
                app_id: app_id.clone(),
                selected: Some(installed.identity.clone()),
                granted_capabilities: vec![Capability::Sam],
                launch_profile: Some(LaunchProfile::Secured),
                autostart: true,
                max_connections: 2,
                resource_ceilings: ResourceCeilings {
                    memory_bytes: Some(512 * 1024 * 1024),
                    open_files: Some(64),
                },
            });
            Ok(())
        }).expect("persist explicit trust and SAM grant");
        let ids = [app_id];
        let (outcome, _) = run_persistent_catalog(&root, &ids, &BTreeSet::new()).await;
        outcome.assert_succeeded("signed secured IRC probe");
        assert_eq!(outcome.detail("capabilities"), &serde_json::json!(["Sam"]));
        assert_eq!(outcome.detail("sam-version")["version"], "3.1");
        assert_eq!(outcome.detail("sam-session")["accepted"], true);
        assert!(outcome.recorded("closed-sam"));
        println!("PASS: signed package, secured apphost, SAM-only capability, private session, close");
    }

""" + marker)
path.write_text(source)

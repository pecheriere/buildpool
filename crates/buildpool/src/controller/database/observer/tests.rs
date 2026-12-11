use super::{Database, Provider, Worker};

const CONFIG: &str = r#"default_platform = "linux/amd64"
[aws]
region = "us-east-2"
[[aws.instances]]
name = "standby"
instance_id = "i-00000000000000001"
platform = "linux/amd64"
slots = 1
"#;
const WORKER_ID: &str = "ec2-i-00000000000000001";

#[test]
fn snapshot_preserves_provider_lifecycle_after_an_idle_stop() {
    let dir = tempfile::tempdir().unwrap();
    let database = Database::open(&dir.path().join("observer.sqlite"), CONFIG).unwrap();
    let controller_id = database.observer_id().unwrap();
    database.set_draining(WORKER_ID, true).unwrap();
    for (provider_state, expected_state) in [
        ("running", "retiring"),
        ("starting", "starting"),
        ("stopping", "stopping"),
        ("stopped", "stopped"),
        ("offline", "offline"),
        ("unknown", "unknown"),
    ] {
        let snapshot = database
            .observer_snapshot(
                controller_id.clone(),
                10_000,
                0,
                10_000,
                vec![Worker {
                    id: WORKER_ID.into(),
                    name: WORKER_ID.into(),
                    provider: Provider::Aws,
                    platform: "linux/amd64".into(),
                    state: provider_state,
                    maintenance: None,
                    slots: 1,
                    leased: 0,
                }],
            )
            .unwrap();
        let payload = serde_json::to_value(snapshot).unwrap();
        assert_eq!(
            payload["workers"][0]["state"], expected_state,
            "{provider_state}"
        );
        assert_eq!(payload["workers"][0]["maintenance"], "retiring");
    }
}

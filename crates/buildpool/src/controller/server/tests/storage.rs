use super::*;
use serde_json::json;

#[tokio::test]
async fn storage_job_admission_scopes_objects_and_keeps_the_queued_contract() {
    let workspace = tempfile::tempdir().unwrap();
    let keys = tempfile::tempdir().unwrap();
    let signer = crate::egress::tests::fixture(keys.path());
    let config = format!(
        r#"{CONFIG}
[egress]
signing_key = {:?}
[storage]
bucket = "example-buildpool-ci"
region = "us-east-2"
input_prefix = "inputs/ci"
output_prefix = "results/ci"
[storage.object_cache]
prefix = "blobs/ci"
read_role = "arn:aws:iam::123456789012:role/blob-reader"
"#,
        signer.signing_key
    );
    let state = test_state_with_config(workspace.path(), &config);
    let valid = json!({"job": {
        "source": {"key": "inputs/ci/tree.pack",
                   "revision": "0123456789abcdef0123456789abcdef01234567",
                   "format": "git-objects", "generation": "2026-week-49"},
        "container": {"kind": "image", "value": "alpine"},
        "argv": ["true"], "env": {}, "exclude": [], "caches": {},
        "output": {"path": "report", "key": "results/ci/attempt-1"},
        "fresh": true, "network": {"run": {"kind": "none"}, "build": {"kind": "none"}}
    }});
    for (pointer, value) in [
        ("/job/source/key", json!("inputs/ci-sibling/tree.pack")),
        ("/job/source/key", json!("inputs/ci/../ci/tree.pack")),
        ("/job/source/revision", json!("main")),
        ("/job/source/generation", json!("../other")),
        ("/job/output/key", json!("inputs/ci/attempt-1")),
        ("/job/output/path", json!("../report")),
    ] {
        let mut spec = valid.clone();
        *spec.pointer_mut(pointer).unwrap() = value;
        let (status, _) = send_to(
            state.clone(),
            reqwest::Method::POST,
            "/v1/storage-jobs",
            &spec.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{pointer}");
    }
    let (status, body) = send_to(
        state.clone(),
        reqwest::Method::POST,
        "/v1/storage-jobs",
        &valid.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let claim = state.database.claim().unwrap().unwrap();
    let storage = claim.job.storage.unwrap();
    assert_eq!(storage.source.generation.as_deref(), Some("2026-week-49"));
    assert_eq!(storage.source.key, "inputs/ci/tree.pack");
    assert_eq!(storage.output.unwrap().key, "results/ci/attempt-1");
    assert!(claim.job.job.output.is_none());
}

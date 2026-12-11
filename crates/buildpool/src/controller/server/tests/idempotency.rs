use super::{TOKEN, send_request, test_state};
use crate::controller::JobView;
use axum::http::StatusCode;
use reqwest::Method;

const ENDPOINT: &str = "/v1/submissions/workspace";
const JOB: &str = r#"{"job":{"source":"source","container":{"kind":"image","value":"alpine"},"argv":["true"],"env":{},"exclude":[],"caches":{},"output":null,"fresh":false,"network":{"run":{"kind":"none"},"build":{"kind":"none"}}}}"#;

#[tokio::test]
async fn a_submission_key_recovers_the_same_job_after_concurrency_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("source")).unwrap();
    let initial = test_state(dir.path());
    let key = Some("ci:run:123:2");
    let one = send_request(initial.clone(), Method::POST, ENDPOINT, JOB, TOKEN, key);
    let two = send_request(initial.clone(), Method::POST, ENDPOINT, JOB, TOKEN, key);
    let ((one_status, one_body), (two_status, two_body)) = tokio::join!(one, two);
    assert!(
        (one_status == StatusCode::ACCEPTED && two_status == StatusCode::OK)
            || (one_status == StatusCode::OK && two_status == StatusCode::ACCEPTED),
        "{one_status} {one_body}, {two_status} {two_body}"
    );
    let first: JobView = serde_json::from_str(&one_body).unwrap();
    let second: JobView = serde_json::from_str(&two_body).unwrap();
    assert_eq!(first.id, second.id);

    drop(initial);
    std::fs::remove_dir(dir.path().join("source")).unwrap();
    let restarted = test_state(dir.path());
    let (status, body) =
        send_request(restarted.clone(), Method::POST, ENDPOINT, JOB, TOKEN, key).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let replay: JobView = serde_json::from_str(&body).unwrap();
    assert_eq!(replay.id, first.id);
    let (status, body) = send_request(
        restarted.clone(),
        Method::GET,
        "/v1/submissions/job/ci:run:123:2",
        "",
        TOKEN,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(serde_json::from_str::<JobView>(&body).unwrap().id, first.id);
    let (status, body) = send_request(
        restarted.clone(),
        Method::GET,
        "/v1/submissions/job/unknown",
        "",
        TOKEN,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        serde_json::from_str::<Option<JobView>>(&body)
            .unwrap()
            .is_none()
    );
    for (endpoint, body, key, expected) in [
        (ENDPOINT, "{}", key, StatusCode::CONFLICT),
        ("/v1/submissions/storage", JOB, key, StatusCode::CONFLICT),
        (ENDPOINT, JOB, None, StatusCode::BAD_REQUEST),
        (
            ENDPOINT,
            JOB,
            Some("spaces not allowed"),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        assert_eq!(
            send_request(restarted.clone(), Method::POST, endpoint, body, TOKEN, key)
                .await
                .0,
            expected
        );
    }
    assert_eq!(restarted.database.list(None, 10).unwrap().len(), 1);
}

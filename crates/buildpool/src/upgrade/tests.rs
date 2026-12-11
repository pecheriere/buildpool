use super::*;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::Request,
    response::{IntoResponse, Redirect},
    routing::{any, get},
};
use serde_json::json;
use tokio::{net::TcpListener, task::JoinHandle};

const TOKEN: &str = "test-upgrade-bearer";

async fn serve(router: Router) -> (Client, JoinHandle<std::io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let client = Client::new(&origin, "test".into(), TOKEN).unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, router).await });
    (client, task)
}

#[test]
fn upgrade_credentials_require_a_bare_https_or_literal_loopback_origin() {
    for origin in [
        "http://localhost:8080",
        "http://example.com",
        "http://[::]:8080",
        "https://example.com/anything",
        "https://example.com/?other",
        "https://example.com/#fragment",
        "https://user:embedded-password@example.com",
    ] {
        assert!(
            Client::new(origin, "test".into(), TOKEN).is_err(),
            "{origin}"
        );
    }
    for origin in [
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
        "https://example.com",
    ] {
        assert!(
            Client::new(origin, "test".into(), TOKEN).is_ok(),
            "{origin}"
        );
    }
}

#[tokio::test]
async fn upgrade_requests_keep_the_exact_environment_candidate_and_revision() {
    let app = Router::new().route(
        "/v1/upgrades/{action}",
        any(|request: Request<Body>| async move {
            let (parts, body) = request.into_parts();
            assert_eq!(
                parts.headers[AUTHORIZATION].to_str().unwrap(),
                format!("Bearer {TOKEN}"),
            );
            let action = parts.uri.path();
            let rollout = json!({
                "rollout_id": "rollout-9",
                "environment": "test",
                "candidate_id": "candidate-2",
                "generation": 9,
                "phase": "accepted",
                "targets": [],
            });
            if parts.method == Method::GET {
                assert_eq!(parts.uri.query(), Some("environment=test"));
                return match action {
                    "/v1/upgrades/candidates" => Json(json!({
                        "environment": "test",
                        "generation": 8,
                        "mode": "confirm",
                        "candidates": [{
                            "candidate_id": "candidate-2",
                            "version": "v0.7.2",
                            "state": "eligible",
                        }],
                    })),
                    "/v1/upgrades/status" => Json(Value::Null),
                    "/v1/upgrades/rollout-9" => Json(rollout),
                    _ => unreachable!(),
                };
            }
            assert_eq!(parts.method, Method::POST);
            assert_eq!(parts.uri.query(), None);
            let body = to_bytes(body, 1024).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            let decision = json!({
                "environment": "test",
                "candidate_id": "candidate-2",
                "expected_generation": 8,
            });
            match action {
                "/v1/upgrades/apply" => {
                    assert_eq!(body, decision);
                    Json(rollout)
                }
                "/v1/upgrades/decline" => {
                    assert_eq!(body, decision);
                    Json(json!({"generation": 9}))
                }
                "/v1/upgrades/policy" => {
                    assert_eq!(
                        body,
                        json!({"environment": "test", "mode": "auto", "expected_generation": 8}),
                    );
                    Json(json!({"mode": "auto", "generation": 9}))
                }
                _ => unreachable!(),
            }
        }),
    );
    let (client, task) = serve(app).await;
    let candidates = client.candidates().await.unwrap();
    assert_eq!(candidates.generation, 8);
    assert_eq!(candidates.mode, Mode::Confirm);
    assert_eq!(
        candidates.candidates.first().unwrap().candidate_id,
        "candidate-2",
    );
    assert!(client.status(None).await.unwrap().is_none());
    assert_eq!(
        client.apply("candidate-2", 8).await.unwrap().rollout_id,
        "rollout-9",
    );
    assert_eq!(
        client
            .status(Some("rollout-9"))
            .await
            .unwrap()
            .unwrap()
            .candidate_id,
        "candidate-2",
    );
    assert_eq!(
        client.decline("candidate-2", 8).await.unwrap(),
        json!({"generation": 9}),
    );
    assert_eq!(
        client.policy(Mode::Auto, 8).await.unwrap(),
        json!({"mode": "auto", "generation": 9}),
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn upgrade_requests_reject_redirects_bounded_payloads_and_stale_decisions() {
    let app = Router::new()
        .route(
            "/v1/upgrades/status",
            get(|| async { Redirect::temporary("/outside-the-upgrade-api") }),
        )
        .route(
            "/outside-the-upgrade-api",
            get(|| async { Json(Value::Null) }),
        )
        .route(
            "/v1/upgrades/candidates",
            get(|| async { " ".repeat(MAX_RESPONSE_BYTES + 1) }),
        )
        .route(
            "/v1/upgrades/apply",
            any(|| async {
                (
                    StatusCode::CONFLICT,
                    Json(json!({"error": {"code": "stale_generation", "message": "refresh"}})),
                )
                    .into_response()
            }),
        );
    let (client, task) = serve(app).await;
    let redirected = client.status(None).await.unwrap_err();
    assert_eq!(
        redirected.downcast_ref::<HttpError>().unwrap().status,
        StatusCode::TEMPORARY_REDIRECT,
    );
    let oversized = client.candidates().await.unwrap_err();
    assert!(oversized.to_string().contains("too large"));
    let conflict = client.apply("candidate-2", 8).await.unwrap_err();
    let conflict = conflict.downcast_ref::<HttpError>().unwrap();
    assert_eq!(conflict.status, StatusCode::CONFLICT);
    assert_eq!(conflict.details.as_ref().unwrap().code, "stale_generation");
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

use super::*;
use axum::{Json, Router, response::IntoResponse, routing::post};
use reqwest::{
    StatusCode,
    header::{HeaderMap, LOCATION},
};

#[tokio::test]
async fn session_http_matches_dagger_wire_format_and_keeps_errors() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = NonZeroU16::new(listener.local_addr().unwrap().port()).unwrap();
    let app = Router::new().route(
        "/query",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers[AUTHORIZATION], "Basic dGVzdC10b2tlbjo=");
            assert_eq!(body.get("variables"), Some(&Value::Null));
            match body["query"].as_str().unwrap() {
                "{ result }" => Json(json!({"data": {"result": "ok"}})).into_response(),
                "{ failed }" => Json(json!({"data": {"failed": null}, "errors": [
                    {"message": "engine error"}
                ]}))
                .into_response(),
                "{ killed }" => Json(json!({"errors": [{
                    "message": "exit code: 137",
                    "path": ["container", "withExec", "stdout"],
                    "extensions": {"_type": "EXEC_ERROR", "exitCode": 137, "stdout": "", "stderr": "oom"}
                }]}))
                .into_response(),
                "{ redirect }" => {
                    (StatusCode::TEMPORARY_REDIRECT, [(LOCATION, "/other")]).into_response()
                }
                _ => panic!("unexpected query"),
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = SessionClient::new(&ConnectParams {
        port,
        session_token: "test-token".into(),
    })
    .unwrap();
    let result: String = client
        .query("{ result }", "/result", &Value::Null)
        .await
        .unwrap();
    assert_eq!(result, "ok");
    let graphql = client
        .query::<Value>("{ failed }", "/failed", &Value::Null)
        .await
        .unwrap_err();
    assert_eq!(graphql.to_string(), "Dagger query failed: engine error");
    let killed = client
        .query::<Value>("{ killed }", "/container/withExec", &Value::Null)
        .await
        .unwrap_err();
    let failure = killed.downcast_ref::<QueryError>().unwrap();
    let result = failure.command_failure("/container/withExec").unwrap();
    assert_eq!(result.exit_code, 137);
    assert_eq!(result.stderr, "oom");
    assert!(
        failure
            .command_failure("/container/from/withExec")
            .is_none()
    );
    let redirect = client
        .query::<Value>("{ redirect }", "/redirect", &Value::Null)
        .await
        .unwrap_err();
    assert!(redirect.to_string().contains("unexpected redirect"));
    server.abort();
}

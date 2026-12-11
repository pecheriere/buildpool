use super::{ApiError, ApiResult, App, StateData, invalid, prepare, rejected, signal_cancellation};
use crate::{
    Job,
    controller::{
        JobView, StorageSubmission, StoredSubmission, Submission,
        database::submission::{Enqueue, Replay, SubmissionKey},
        protocol::{StoredStorage, valid_submission_key},
    },
};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
};

pub(super) async fn submit(
    State(state): State<App>,
    body: Result<Json<Submission>, JsonRejection>,
) -> ApiResult<(StatusCode, Json<JobView>)> {
    let Json(spec) = body.map_err(rejected)?;
    enqueue(&state, spec.into(), None).await
}

pub(super) async fn submit_storage(
    State(state): State<App>,
    body: Result<Json<StorageSubmission>, JsonRejection>,
) -> ApiResult<(StatusCode, Json<JobView>)> {
    let Json(spec) = body.map_err(rejected)?;
    let spec = storage_spec(&state, spec);
    enqueue(&state, spec, None).await
}

pub(super) async fn supports_replay() -> Json<bool> {
    Json(true)
}

pub(super) async fn lookup(
    State(state): State<App>,
    Path(key): Path<String>,
) -> ApiResult<Json<Option<JobView>>> {
    Ok(Json(state.database.submission_by_key(path_key(&key)?)?))
}

pub(super) async fn cancel(
    State(state): State<App>,
    Path(key): Path<String>,
) -> ApiResult<Json<Option<JobView>>> {
    let job = state.database.cancel_submission(path_key(&key)?)?;
    if let Some(job) = &job {
        signal_cancellation(&state, job)?;
    }
    Ok(Json(job))
}

pub(super) async fn submit_keyed(
    State(state): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<JobView>)> {
    enqueue_keyed::<Submission>(&state, &headers, body, "workspace", Into::into).await
}

pub(super) async fn submit_storage_keyed(
    State(state): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<JobView>)> {
    enqueue_keyed::<StorageSubmission>(&state, &headers, body, "storage", |spec| {
        storage_spec(&state, spec)
    })
    .await
}

async fn enqueue_keyed<T: serde::de::DeserializeOwned>(
    state: &StateData,
    headers: &HeaderMap,
    body: Bytes,
    kind: &str,
    convert: impl FnOnce(T) -> StoredSubmission,
) -> ApiResult<(StatusCode, Json<JobView>)> {
    let is_json = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return Err(ApiError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "expected application/json".into(),
        ));
    }
    let key = key(headers, kind, &body)?;
    match state.database.submission(&key)? {
        Replay::Accepted(job) => return Ok((StatusCode::OK, Json(job))),
        Replay::Conflict => return Err(conflict()),
        Replay::Cancelled => return Err(cancelled()),
        Replay::Unseen => {}
    }
    let Json(spec) = Json::<T>::from_bytes(&body).map_err(rejected)?;
    enqueue(state, convert(spec), Some(key)).await
}

fn storage_spec(state: &StateData, spec: StorageSubmission) -> StoredSubmission {
    let job = spec.job;
    StoredSubmission {
        job: Job {
            source: state.root.clone(),
            container: job.container,
            argv: job.argv,
            env: job.env,
            exclude: job.exclude,
            caches: job.caches,
            output: None,
            fresh: job.fresh,
            network: job.network,
        },
        options: spec.options,
        storage: Some(StoredStorage {
            source: job.source,
            output: job.output,
        }),
    }
}

fn key(headers: &HeaderMap, kind: &str, body: &[u8]) -> ApiResult<SubmissionKey> {
    let headers = headers.get_all("idempotency-key");
    let mut values = headers.iter();
    let Some(value) = values.next() else {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "idempotency key required".into(),
        ));
    };
    let candidate = value
        .to_str()
        .ok()
        .filter(|value| valid_submission_key(value));
    let Some(value) = candidate.filter(|_| values.next().is_none()) else {
        return Err(invalid_key());
    };
    Ok(SubmissionKey::new(value.into(), kind, body))
}

fn path_key(key: &str) -> ApiResult<&str> {
    valid_submission_key(key)
        .then_some(key)
        .ok_or_else(invalid_key)
}

fn invalid_key() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid idempotency key".into())
}

fn conflict() -> ApiError {
    ApiError(
        StatusCode::CONFLICT,
        "idempotency key already belongs to a different submission".into(),
    )
}

fn cancelled() -> ApiError {
    ApiError(StatusCode::GONE, "submission key was cancelled".into())
}

async fn enqueue(
    state: &StateData,
    mut spec: StoredSubmission,
    key: Option<SubmissionKey>,
) -> ApiResult<(StatusCode, Json<JobView>)> {
    let pool = state.pool.read().await;
    pool.apply_queue_policy(&mut spec.options);
    prepare(state, &pool, &mut spec).map_err(invalid)?;
    let request = pool.request(&spec.options);
    if let Some(key) = key {
        match state.database.enqueue_keyed(&spec, &request, &key)? {
            Enqueue::Created(job) => Ok((StatusCode::ACCEPTED, Json(job))),
            Enqueue::Existing(job) => Ok((StatusCode::OK, Json(job))),
            Enqueue::Conflict => Err(conflict()),
            Enqueue::Cancelled => Err(cancelled()),
        }
    } else {
        Ok((
            StatusCode::ACCEPTED,
            Json(state.database.enqueue(&spec, &request)?),
        ))
    }
}

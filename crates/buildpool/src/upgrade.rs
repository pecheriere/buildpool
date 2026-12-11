//! A client for the independent, private Buildpool upgrade coordinator.

use anyhow::{Context, Result, ensure};
use reqwest::{
    Method, StatusCode, Url,
    header::{AUTHORIZATION, HeaderValue},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{fmt, net::IpAddr, time::Duration};

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const UPGRADES: &str = "/v1/upgrades/";

/// How an environment authorizes eligible upgrades.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Wait for a specific operator decision.
    Confirm,
    /// Submit eligible upgrades through the same approval path automatically.
    Auto,
}

/// Candidate and policy state at one environment generation.
#[derive(Debug, Deserialize, Serialize)]
pub struct Candidates {
    /// Environment this state describes.
    pub environment: String,
    /// Generation to bind to a decision on this state.
    pub generation: u64,
    /// Current authorization policy.
    pub mode: Mode,
    /// Available, deferred, and held release candidates.
    pub candidates: Vec<Candidate>,
}

/// A verified or held release candidate offered by private operations.
#[derive(Debug, Deserialize, Serialize)]
pub struct Candidate {
    /// Immutable identity to use when making a decision.
    pub candidate_id: String,
    /// Human-readable release version.
    pub version: String,
    /// Coordinator state, such as `eligible` or `held`.
    pub state: String,
    /// The coordinator's explanation when there is one.
    pub reason: Option<String>,
}

/// A durable rollout visible independently of the build controllers.
#[derive(Debug, Deserialize, Serialize)]
pub struct Rollout {
    /// Stable operation ID to use for subsequent reads.
    pub rollout_id: String,
    /// Environment this rollout belongs to.
    pub environment: String,
    /// Exact release candidate being applied.
    pub candidate_id: String,
    /// Environment generation associated with the rollout.
    pub generation: u64,
    /// Current coordinator phase.
    pub phase: String,
    /// Last recorded state for each target.
    pub targets: Vec<Target>,
}

/// The coordinator's last observation of a rollout target.
#[derive(Debug, Deserialize, Serialize)]
pub struct Target {
    /// Name configured by the operator.
    pub name: String,
    /// Target type.
    pub kind: String,
    /// Current rollout phase for this target.
    pub phase: String,
    /// Last observed installation identity.
    pub observed_identity: Option<Value>,
    /// The coordinator's explanation when there is one.
    pub reason: Option<String>,
}

#[derive(Serialize)]
struct Decision<'a> {
    environment: &'a str,
    candidate_id: &'a str,
    expected_generation: u64,
}

#[derive(Serialize)]
struct Policy<'a> {
    environment: &'a str,
    mode: Mode,
    expected_generation: u64,
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: ApiError,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    code: String,
    message: String,
}

#[derive(Debug)]
struct HttpError {
    status: StatusCode,
    details: Option<ApiError>,
}

impl fmt::Display for HttpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "upgrade coordinator returned {}", self.status)?;
        if let Some(details) = &self.details {
            write!(formatter, " ({:?}): {:?}", details.code, details.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for HttpError {}

/// An authenticated client scoped to one environment.
pub struct Client {
    url: Url,
    environment: String,
    authorization: HeaderValue,
    http: reqwest::Client,
}

impl Client {
    /// Connect to an HTTPS origin or a literal loopback HTTP origin.
    ///
    /// Credentials are never delegated to a proxy or to a redirect.
    ///
    /// # Errors
    /// Returns an error for an invalid origin, environment, or bearer credential.
    pub fn new(origin: &str, environment: String, token: &str) -> Result<Self> {
        let url = Url::parse(origin).context("parsing upgrade coordinator URL")?;
        let loopback = url.host_str().is_some_and(|host| {
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
        });
        ensure!(
            url.host().is_some()
                && (url.scheme() == "https" || (url.scheme() == "http" && loopback)),
            "upgrade coordinator URL must use HTTPS or literal loopback HTTP"
        );
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/",
            "upgrade coordinator URL must contain only a scheme and address"
        );
        ensure!(valid_id(&environment), "invalid upgrade environment");
        ensure!(
            !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "invalid upgrade bearer credential"
        );
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .context("invalid bearer credential")?;
        authorization.set_sensitive(true);
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self {
            url,
            environment,
            authorization,
            http,
        })
    }

    /// Read the candidates and the revision for the next decision.
    ///
    /// # Errors
    /// Returns an error on an unsuccessful or invalid response.
    pub async fn candidates(&self) -> Result<Candidates> {
        let candidates: Candidates = self.get("candidates").await?;
        ensure!(
            candidates.environment == self.environment,
            "upgrade coordinator responded for a different environment"
        );
        Ok(candidates)
    }

    /// Approve an exact candidate at the expected revision.
    ///
    /// # Errors
    /// Returns an error for an invalid identity or a rejected request.
    pub async fn apply(&self, candidate_id: &str, expected_generation: u64) -> Result<Rollout> {
        let rollout: Rollout = self
            .decide("apply", candidate_id, expected_generation)
            .await?;
        ensure!(
            rollout.environment == self.environment && rollout.candidate_id == candidate_id,
            "upgrade coordinator responded for a different candidate or environment"
        );
        Ok(rollout)
    }

    /// Decline an exact candidate at the expected revision.
    ///
    /// # Errors
    /// Returns an error for an invalid identity or a rejected request.
    pub async fn decline(&self, candidate_id: &str, expected_generation: u64) -> Result<Value> {
        self.decide("decline", candidate_id, expected_generation)
            .await
    }

    /// Show the current rollout, or an exact rollout by its ID.
    ///
    /// # Errors
    /// Returns an error for an invalid identity or a rejected request.
    pub async fn status(&self, rollout_id: Option<&str>) -> Result<Option<Rollout>> {
        if let Some(id) = rollout_id {
            ensure!(
                valid_id(id) && !matches!(id, "status" | "candidates"),
                "invalid rollout identity"
            );
        }
        let status: Option<Rollout> = self.get(rollout_id.unwrap_or("status")).await?;
        ensure!(
            rollout_id.is_none() || status.is_some(),
            "upgrade coordinator did not return the requested rollout"
        );
        if let Some(rollout) = &status {
            ensure!(
                rollout.environment == self.environment
                    && rollout_id.is_none_or(|id| rollout.rollout_id == id),
                "upgrade coordinator responded for a different rollout or environment"
            );
        }
        Ok(status)
    }

    /// Change how future candidates are approved at the expected revision.
    ///
    /// # Errors
    /// Returns an error on an unsuccessful or invalid response.
    pub async fn policy(&self, mode: Mode, expected_generation: u64) -> Result<Value> {
        self.post(
            "policy",
            &Policy {
                environment: &self.environment,
                mode,
                expected_generation,
            },
        )
        .await
    }

    async fn decide<T: DeserializeOwned>(
        &self,
        action: &str,
        candidate_id: &str,
        expected_generation: u64,
    ) -> Result<T> {
        ensure!(valid_id(candidate_id), "invalid upgrade candidate identity");
        let decision = Decision {
            environment: &self.environment,
            candidate_id,
            expected_generation,
        };
        self.post(action, &decision).await
    }

    fn request(&self, method: Method, endpoint: &str) -> Result<reqwest::RequestBuilder> {
        let mut url = self.url.join(UPGRADES)?;
        url.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("invalid upgrade coordinator URL"))?
            .pop_if_empty()
            .push(endpoint);
        Ok(self
            .http
            .request(method, url)
            .header(AUTHORIZATION, self.authorization.clone()))
    }

    async fn get<T: DeserializeOwned>(&self, endpoint: &str) -> Result<T> {
        send(
            self.request(Method::GET, endpoint)?
                .query(&[("environment", &self.environment)]),
        )
        .await
    }

    async fn post<T: DeserializeOwned>(&self, endpoint: &str, body: &impl Serialize) -> Result<T> {
        send(self.request(Method::POST, endpoint)?.json(body)).await
    }
}

fn valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    id.len() <= 128
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

async fn send<T: DeserializeOwned>(request: reqwest::RequestBuilder) -> Result<T> {
    let mut response = request
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("connecting to the upgrade coordinator")?;
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .context("reading the upgrade coordinator response")?
    {
        ensure!(
            body.len().saturating_add(chunk.len()) <= MAX_RESPONSE_BYTES,
            "upgrade coordinator response is too large"
        );
        body.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(HttpError {
            status,
            details: serde_json::from_slice::<ErrorResponse>(&body)
                .ok()
                .map(|response| response.error),
        }
        .into());
    }
    serde_json::from_slice(&body).context("reading the upgrade coordinator response")
}

#[cfg(all(test, feature = "engine"))]
mod tests;

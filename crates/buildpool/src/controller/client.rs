use super::{
    ControllerCapacity, ControllerConfig, JobTimings, JobView, StorageSubmission, Submission,
};
use crate::{Attempt, JobResult, Stats};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Method, Url};
use serde::{Serialize, de::DeserializeOwned};

pub struct Client {
    url: Url,
    token: String,
    http: reqwest::Client,
}

impl Client {
    pub fn new(server: &str, token: String) -> Result<Self> {
        let url = Url::parse(server).context("parsing controller URL")?;
        let loopback = match url.host() {
            Some(url_host) => matches!(
                url_host.to_string().as_str(),
                "127.0.0.1" | "[::1]" | "localhost"
            ),
            None => false,
        };
        ensure!(
            url.scheme() == "https" || (url.scheme() == "http" && loopback),
            "controller URL must use HTTPS or loopback HTTP"
        );
        ensure!(
            cfg!(feature = "tls") || url.scheme() != "https",
            "this build of the Buildpool client has no TLS; use http://127.0.0.1 or enable the tls feature"
        );
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/",
            "controller URL must contain only a scheme and address"
        );
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(20))
            .build()?;
        Ok(Self { url, token, http })
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        endpoint: &str,
        body: Option<&impl Serialize>,
    ) -> Result<T> {
        let request = self
            .http
            .request(method, self.url.join(endpoint)?)
            .bearer_auth(&self.token);
        let request = match body {
            Some(body) => request.json(body),
            None => request,
        };
        let response = request
            .send()
            .await
            .context("connecting to Buildpool controller")?;
        let status = response.status();
        if !status.is_success() {
            let payload = response
                .json::<serde_json::Value>()
                .await
                .unwrap_or_default();
            let message = payload
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("controller request failed");
            bail!("{status}: {message}");
        }
        Ok(response.json().await?)
    }

    pub async fn submit(&self, job: &Submission) -> Result<JobView> {
        self.request(Method::POST, "/v1/jobs", Some(job)).await
    }

    pub async fn submit_storage(&self, job: &StorageSubmission) -> Result<JobView> {
        self.request(Method::POST, "/v1/storage-jobs", Some(job))
            .await
    }

    pub async fn list(&self, before: Option<i64>, limit: u32) -> Result<Vec<JobView>> {
        let endpoint = match before {
            Some(before) => format!("/v1/jobs?before={before}&limit={limit}"),
            None => format!("/v1/jobs?limit={limit}"),
        };
        self.request(Method::GET, &endpoint, None::<&()>).await
    }

    pub async fn job(&self, id: i64) -> Result<JobView> {
        self.request(Method::GET, &format!("/v1/jobs/{id}"), None::<&()>)
            .await
    }

    pub async fn cancel(&self, id: i64) -> Result<JobView> {
        self.request(Method::DELETE, &format!("/v1/jobs/{id}"), None::<&()>)
            .await
    }

    pub async fn result(&self, id: i64) -> Result<JobResult> {
        self.request(Method::GET, &format!("/v1/jobs/{id}/result"), None::<&()>)
            .await
    }

    pub async fn storage_result(&self, id: i64) -> Result<super::StorageResult> {
        self.request(Method::GET, &format!("/v1/jobs/{id}/result"), None::<&()>)
            .await
    }

    pub async fn attempts(&self, id: i64) -> Result<Vec<Attempt>> {
        self.request(Method::GET, &format!("/v1/jobs/{id}/attempts"), None::<&()>)
            .await
    }

    pub async fn timings(&self, id: i64) -> Result<JobTimings> {
        self.request(Method::GET, &format!("/v1/jobs/{id}/timings"), None::<&()>)
            .await
    }

    pub async fn stats(&self, since_seconds: u64) -> Result<Stats> {
        self.request(
            Method::GET,
            &format!("/v1/stats?since_seconds={since_seconds}"),
            None::<&()>,
        )
        .await
    }

    pub async fn capacity(&self) -> Result<ControllerCapacity> {
        self.request(Method::GET, "/v1/capacity", None::<&()>).await
    }

    pub async fn replace_capacity(
        &self,
        capacity: &ControllerCapacity,
    ) -> Result<ControllerCapacity> {
        self.request(Method::PUT, "/v1/capacity", Some(capacity))
            .await
    }

    pub async fn config(&self) -> Result<ControllerConfig> {
        self.request(Method::GET, "/v1/config", None::<&()>).await
    }

    pub async fn replace_config(&self, config: &ControllerConfig) -> Result<ControllerConfig> {
        self.request(Method::PUT, "/v1/config", Some(config)).await
    }
}

#[cfg(test)]
mod tests {
    use super::Client;

    #[cfg(not(feature = "tls"))]
    #[test]
    fn client_without_tls_refuses_an_https_server() {
        let error = Client::new("https://controller.example.com", "token".into())
            .err()
            .expect("https must be refused without the tls feature");
        assert!(error.to_string().contains("has no TLS"), "{error}");
    }

    #[cfg(feature = "tls")]
    #[test]
    fn client_with_tls_accepts_an_https_server() {
        assert!(Client::new("https://controller.example.com", "token".into()).is_ok());
    }

    #[test]
    fn client_accepts_a_loopback_http_server() {
        assert!(Client::new("http://127.0.0.1:8080", "token".into()).is_ok());
    }
}

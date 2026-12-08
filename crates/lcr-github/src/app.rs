use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::{Method, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize};

use crate::{
    AccessToken, AppCredentials, Clock, GithubError, InstallationToken, JobTokenPermissions,
    system_clock,
};

pub const DEFAULT_API_URL: &str = "https://api.github.com";

const API_VERSION: &str = "2022-11-28";
const USER_AGENT: &str = concat!("local-ci-runner/", env!("CARGO_PKG_VERSION"));
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Instalación de la App en una cuenta, con los permisos que el dueño le concedió.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    pub id: u64,
    pub account: String,
    pub permissions: BTreeMap<String, String>,
}

/// Cuerpo de `POST /app/installations/{id}/access_tokens`. Vacío pide un token con todo lo de
/// la instalación; para un job se limita a su repositorio y sus permisos.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TokenRequest {
    /// Nombres sin dueño (`local-ci-runner`, no `juanmmm21/local-ci-runner`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub repositories: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
struct InstallationBody {
    id: u64,
    #[serde(default)]
    account: Option<AccountBody>,
    #[serde(default)]
    permissions: BTreeMap<String, String>,
}

/// La App tal como la ve GitHub (`GET /app`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AppInfo {
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub permissions: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct RepositoriesBody {
    total_count: usize,
    repositories: Vec<RepositoryBody>,
}

#[derive(Deserialize)]
struct RepositoryBody {
    full_name: String,
}

#[derive(Deserialize)]
struct AccountBody {
    login: String,
}

#[derive(Deserialize)]
struct TokenBody {
    token: String,
    expires_at: String,
    #[serde(default)]
    permissions: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct ErrorBody {
    message: String,
}

/// Cliente de la API de GitHub que habla como la App.
#[derive(Clone)]
pub struct GithubApp {
    http: reqwest::Client,
    api_url: String,
    credentials: AppCredentials,
    clock: Clock,
}

impl std::fmt::Debug for GithubApp {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GithubApp")
            .field("api_url", &self.api_url)
            .field("credentials", &self.credentials)
            .finish_non_exhaustive()
    }
}

impl GithubApp {
    /// `api_url` es [`DEFAULT_API_URL`] salvo en GitHub Enterprise o en los tests.
    pub fn new(credentials: AppCredentials, api_url: &str) -> Result<Self, GithubError> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(GithubError::Client)?;
        Ok(Self {
            http,
            api_url: api_url.trim_end_matches('/').to_owned(),
            credentials,
            clock: system_clock(),
        })
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub(crate) fn api_url(&self) -> &str {
        &self.api_url
    }

    pub fn now(&self) -> u64 {
        (self.clock)()
    }

    pub async fn app_info(&self) -> Result<AppInfo, GithubError> {
        let endpoint = "/app";
        let response = send(self.as_app(Method::GET, endpoint)?, endpoint).await?;
        read_json(response, endpoint).await
    }

    /// Las cuentas donde está instalada la App, con lo que se le concedió en cada una.
    pub async fn installations(&self) -> Result<Vec<Installation>, GithubError> {
        let mut installations = Vec::new();
        for page in 1.. {
            let endpoint = format!("/app/installations?per_page=100&page={page}");
            let response = send(self.as_app(Method::GET, &endpoint)?, &endpoint).await?;
            let batch: Vec<InstallationBody> = read_json(response, &endpoint).await?;
            let done = batch.len() < 100;
            installations.extend(batch.into_iter().map(installation));
            if done {
                break;
            }
        }
        Ok(installations)
    }

    /// Repos (`dueño/nombre`) a los que llega un token de instalación.
    pub async fn installation_repositories(
        &self,
        token: &AccessToken,
    ) -> Result<Vec<String>, GithubError> {
        let mut repositories = Vec::new();
        for page in 1.. {
            let endpoint = format!("/installation/repositories?per_page=100&page={page}");
            let request = self.request(Method::GET, &endpoint, token.expose());
            let response = send(request, &endpoint).await?;
            let body: RepositoriesBody = read_json(response, &endpoint).await?;
            let empty = body.repositories.is_empty();
            repositories.extend(body.repositories.into_iter().map(|repo| repo.full_name));
            if empty || repositories.len() >= body.total_count {
                break;
            }
        }
        Ok(repositories)
    }

    /// La instalación que cubre `owner/repo`; [`GithubError::NotInstalled`] si no hay.
    pub async fn repo_installation(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<Installation, GithubError> {
        let endpoint = format!("/repos/{owner}/{repo}/installation");
        let request = self.as_app(Method::GET, &endpoint)?;
        let response = send(request, &endpoint).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(GithubError::NotInstalled {
                repository: format!("{owner}/{repo}"),
            });
        }
        let body: InstallationBody = read_json(response, &endpoint).await?;
        Ok(installation(body))
    }

    pub async fn create_installation_token(
        &self,
        installation_id: u64,
        request: &TokenRequest,
    ) -> Result<InstallationToken, GithubError> {
        let endpoint = format!("/app/installations/{installation_id}/access_tokens");
        let body = serde_json::to_vec(request).map_err(|error| GithubError::Encode {
            endpoint: endpoint.clone(),
            reason: error.to_string(),
        })?;
        let builder = self
            .as_app(Method::POST, &endpoint)?
            .header("Content-Type", "application/json")
            .body(body);
        let response = send(builder, &endpoint).await?;
        let body: TokenBody = read_json(response, &endpoint).await?;
        let expires_at = lcr_results::parse_rfc3339(&body.expires_at)
            .map(|millis| millis / 1000)
            .ok_or_else(|| GithubError::UnexpectedResponse {
                endpoint: endpoint.clone(),
                reason: format!("`expires_at` is not a date: {}", body.expires_at),
            })?;
        Ok(InstallationToken {
            token: AccessToken::new(body.token),
            expires_at,
            permissions: body.permissions,
        })
    }

    /// Token de `GITHUB_TOKEN` para un job: solo `repository` y solo `permissions`.
    pub async fn create_job_token(
        &self,
        installation: &Installation,
        repository: &str,
        permissions: &JobTokenPermissions,
    ) -> Result<InstallationToken, GithubError> {
        let request = TokenRequest {
            repositories: vec![repository.to_owned()],
            permissions: Some(permissions.request_body()),
        };
        self.create_installation_token(installation.id, &request)
            .await
    }

    /// Anula un token de instalación antes de que caduque. GitHub hace lo mismo con el
    /// `GITHUB_TOKEN` al acabar cada job, así que un token filtrado en un log no sirve de nada.
    pub async fn revoke_installation_token(&self, token: &AccessToken) -> Result<(), GithubError> {
        let endpoint = "/installation/token";
        let request = self.request(Method::DELETE, endpoint, token.expose());
        let response = send(request, endpoint).await?;
        // Si ya estaba caducado o anulado, el objetivo está cumplido.
        if response.status() == StatusCode::UNAUTHORIZED {
            return Ok(());
        }
        check_status(response, endpoint).await.map(|_| ())
    }

    fn as_app(&self, method: Method, endpoint: &str) -> Result<RequestBuilder, GithubError> {
        let jwt = self.credentials.app_jwt(self.now())?;
        Ok(self.request(method, endpoint, &jwt))
    }

    pub(crate) fn request(&self, method: Method, endpoint: &str, bearer: &str) -> RequestBuilder {
        self.request_accepting(method, endpoint, bearer, "application/vnd.github+json")
    }

    /// Como [`Self::request`] con otro `Accept` (el contenido crudo de un fichero, por ejemplo).
    pub(crate) fn request_accepting(
        &self,
        method: Method,
        endpoint: &str,
        bearer: &str,
        accept: &str,
    ) -> RequestBuilder {
        self.http
            .request(method, format!("{}{endpoint}", self.api_url))
            .bearer_auth(bearer)
            .header("Accept", accept)
            .header("X-GitHub-Api-Version", API_VERSION)
    }
}

fn installation(body: InstallationBody) -> Installation {
    Installation {
        id: body.id,
        account: body
            .account
            .map(|account| account.login)
            .unwrap_or_default(),
        permissions: body.permissions,
    }
}

pub(crate) async fn send(
    request: RequestBuilder,
    endpoint: &str,
) -> Result<reqwest::Response, GithubError> {
    request.send().await.map_err(|source| GithubError::Http {
        endpoint: endpoint.to_owned(),
        source,
    })
}

pub(crate) async fn check_status(
    response: reqwest::Response,
    endpoint: &str,
) -> Result<reqwest::Response, GithubError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let text = response.text().await.unwrap_or_default();
    let message = serde_json::from_str::<ErrorBody>(&text)
        .map(|body| body.message)
        .unwrap_or_else(|_| text.chars().take(200).collect());
    Err(GithubError::Api {
        endpoint: endpoint.to_owned(),
        status: status.as_u16(),
        message,
    })
}

pub(crate) async fn read_json<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
    endpoint: &str,
) -> Result<T, GithubError> {
    let response = check_status(response, endpoint).await?;
    let bytes = response.bytes().await.map_err(|source| GithubError::Http {
        endpoint: endpoint.to_owned(),
        source,
    })?;
    serde_json::from_slice(&bytes).map_err(|error| GithubError::UnexpectedResponse {
        endpoint: endpoint.to_owned(),
        reason: error.to_string(),
    })
}

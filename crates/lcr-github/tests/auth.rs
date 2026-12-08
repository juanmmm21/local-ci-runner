//! La autenticación de la App contra un GitHub falso en `127.0.0.1`, que comprueba la firma del
//! JWT con la clave pública igual que haría el de verdad.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use indexmap::IndexMap;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use lcr_github::{
    AppCredentials, GithubApp, GithubError, InstallationTokens, job_token_permissions,
};
use lcr_workflow::Permissions;
use serde::Deserialize;
use serde_json::{Value, json};

const KEY: &[u8] = include_bytes!("fixtures/test-only-app-key.pem");
const PUBLIC_KEY: &[u8] = include_bytes!("fixtures/test-only-app-key.pub.pem");
const APP_ID: &str = "4242";
/// 2027-01-15T08:00:00Z
const NOW: u64 = 1_800_000_000;

#[derive(Default)]
struct Fake {
    issued: AtomicUsize,
    token_bodies: Mutex<Vec<Value>>,
    revoked: Mutex<Vec<String>>,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
}

fn app_is_authenticated(headers: &HeaderMap) -> bool {
    let Some(jwt) = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    else {
        return false;
    };
    let versioned = headers
        .get("x-github-api-version")
        .is_some_and(|value| value == "2022-11-28");
    let mut validation = Validation::new(Algorithm::RS256);
    // El reloj de la prueba está en 2027: la caducidad se comprueba en el test unitario.
    validation.validate_exp = false;
    validation.set_required_spec_claims(&["iss", "iat", "exp"]);
    let key = DecodingKey::from_rsa_pem(PUBLIC_KEY).unwrap();
    versioned
        && jsonwebtoken::decode::<Claims>(jwt, &key, &validation)
            .is_ok_and(|token| token.claims.iss == APP_ID)
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(json!({ "message": "A JSON web token could not be decoded" })),
    )
        .into_response()
}

async fn installation(headers: HeaderMap, Path((owner, repo)): Path<(String, String)>) -> Response {
    if !app_is_authenticated(&headers) {
        return unauthorized();
    }
    if owner != "juanmmm21" || repo == "not-installed" {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({ "message": "Not Found" })),
        )
            .into_response();
    }
    axum::Json(json!({
        "id": 77,
        "account": { "login": "juanmmm21" },
        "permissions": { "checks": "write", "contents": "read", "metadata": "read", "actions": "read" }
    }))
    .into_response()
}

async fn access_token(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    body: String,
) -> Response {
    if !app_is_authenticated(&headers) {
        return unauthorized();
    }
    if id != 77 {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({ "message": "Not Found" })),
        )
            .into_response();
    }
    let request: Value = serde_json::from_str(&body).unwrap();
    if request.pointer("/permissions/contents") == Some(&json!("write")) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(json!({ "message": "The permissions requested are not granted to this installation." })),
        )
            .into_response();
    }
    fake.token_bodies.lock().unwrap().push(request.clone());
    let number = fake.issued.fetch_add(1, Ordering::SeqCst) + 1;
    let permissions = request
        .get("permissions")
        .cloned()
        .unwrap_or_else(|| json!({ "checks": "write", "contents": "read", "metadata": "read" }));
    (
        StatusCode::CREATED,
        axum::Json(json!({
            "token": format!("ghs_fake{number}"),
            "expires_at": "2027-01-15T09:00:00Z",
            "permissions": permissions,
        })),
    )
        .into_response()
}

async fn app_info(headers: HeaderMap) -> Response {
    if !app_is_authenticated(&headers) {
        return unauthorized();
    }
    axum::Json(json!({
        "slug": "lcr-test",
        "name": "lcr test",
        "permissions": { "checks": "write", "contents": "read", "metadata": "read" }
    }))
    .into_response()
}

async fn installations(headers: HeaderMap) -> Response {
    if !app_is_authenticated(&headers) {
        return unauthorized();
    }
    axum::Json(json!([{
        "id": 77,
        "account": { "login": "juanmmm21" },
        "permissions": { "checks": "write" }
    }]))
    .into_response()
}

async fn installation_repositories(headers: HeaderMap, uri: axum::http::Uri) -> Response {
    let token_ok = headers.get("authorization").is_some_and(|value| {
        value
            .to_str()
            .unwrap_or_default()
            .starts_with("Bearer ghs_")
    });
    if !token_ok {
        return unauthorized();
    }
    // 101 repos de 100 en 100, como pagina GitHub.
    let page: usize = uri
        .query()
        .unwrap_or_default()
        .split('&')
        .find_map(|pair| pair.strip_prefix("page="))
        .and_then(|value| value.parse().ok())
        .unwrap_or(1);
    let repositories: Vec<Value> = (0..101)
        .skip((page - 1) * 100)
        .take(100)
        .map(|index| json!({ "full_name": format!("juanmmm21/repo-{index}") }))
        .collect();
    axum::Json(json!({ "total_count": 101, "repositories": repositories })).into_response()
}

async fn revoke(State(fake): State<Arc<Fake>>, headers: HeaderMap) -> StatusCode {
    let token = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_owned();
    if !token.starts_with("ghs_") {
        return StatusCode::UNAUTHORIZED;
    }
    fake.revoked.lock().unwrap().push(token);
    StatusCode::NO_CONTENT
}

async fn start_fake() -> (String, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    let router = Router::new()
        .route("/repos/{owner}/{repo}/installation", get(installation))
        .route("/app/installations/{id}/access_tokens", post(access_token))
        .route("/installation/token", delete(revoke))
        .route("/app", get(app_info))
        .route("/app/installations", get(installations))
        .route("/installation/repositories", get(installation_repositories))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{address}/"), fake)
}

fn app(url: &str, clock: Arc<AtomicU64>) -> GithubApp {
    let credentials = AppCredentials::from_pem(APP_ID, KEY).unwrap();
    GithubApp::new(credentials, url)
        .unwrap()
        .with_clock(Arc::new(move || clock.load(Ordering::SeqCst)))
}

#[tokio::test]
async fn finds_the_installation_of_a_repository() {
    let (url, _) = start_fake().await;
    let app = app(&url, Arc::new(AtomicU64::new(NOW)));
    let installation = app
        .repo_installation("juanmmm21", "local-ci-runner")
        .await
        .unwrap();
    assert_eq!(installation.id, 77);
    assert_eq!(installation.account, "juanmmm21");
    assert_eq!(installation.permissions["checks"], "write");

    let missing = app.repo_installation("juanmmm21", "not-installed").await;
    assert!(
        matches!(missing, Err(GithubError::NotInstalled { ref repository }) if repository == "juanmmm21/not-installed")
    );
}

#[tokio::test]
async fn lists_the_app_its_installations_and_their_repositories() {
    let (url, _) = start_fake().await;
    let app = Arc::new(app(&url, Arc::new(AtomicU64::new(NOW))));
    let info = app.app_info().await.unwrap();
    assert_eq!(info.slug, "lcr-test");
    assert_eq!(info.permissions["checks"], "write");

    let installations = app.installations().await.unwrap();
    assert_eq!(installations.len(), 1);
    assert_eq!(installations[0].account, "juanmmm21");

    let token = InstallationTokens::new(app.clone())
        .token(77)
        .await
        .unwrap();
    let repositories = app.installation_repositories(&token).await.unwrap();
    assert_eq!(repositories.len(), 101);
    assert_eq!(repositories[100], "juanmmm21/repo-100");
}

#[tokio::test]
async fn a_wrong_key_is_rejected_by_github_with_its_message() {
    let (url, _) = start_fake().await;
    let credentials = AppCredentials::from_pem("9999", KEY).unwrap();
    let app = GithubApp::new(credentials, &url).unwrap();
    let error = app
        .repo_installation("juanmmm21", "local-ci-runner")
        .await
        .unwrap_err();
    assert!(
        matches!(&error, GithubError::Api { status: 401, message, .. } if message.contains("JSON web token")),
        "{error}"
    );
}

#[tokio::test]
async fn installation_tokens_are_reused_and_renewed_before_they_expire() {
    let (url, fake) = start_fake().await;
    let clock = Arc::new(AtomicU64::new(NOW));
    let tokens = InstallationTokens::new(Arc::new(app(&url, clock.clone())));

    let first = tokens.token(77).await.unwrap();
    assert_eq!(first.expose(), "ghs_fake1");
    // El token caduca a las 09:00, una hora después: a media hora sigue valiendo.
    clock.store(NOW + 1_800, Ordering::SeqCst);
    assert_eq!(tokens.token(77).await.unwrap(), first);
    assert_eq!(fake.issued.load(Ordering::SeqCst), 1);

    // A 5 minutos justos todavía no se renueva; a menos, sí.
    clock.store(NOW + 3_600 - 301, Ordering::SeqCst);
    assert_eq!(tokens.token(77).await.unwrap(), first);
    clock.store(NOW + 3_600 - 299, Ordering::SeqCst);
    assert_eq!(tokens.token(77).await.unwrap().expose(), "ghs_fake2");

    tokens.forget(77).await;
    assert_eq!(tokens.token(77).await.unwrap().expose(), "ghs_fake3");
    // El token del runner no se limita: pide todo lo de la instalación.
    assert_eq!(fake.token_bodies.lock().unwrap()[0], json!({}));
}

#[tokio::test]
async fn concurrent_callers_share_one_renewal() {
    let (url, fake) = start_fake().await;
    let tokens = Arc::new(InstallationTokens::new(Arc::new(app(
        &url,
        Arc::new(AtomicU64::new(NOW)),
    ))));
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let tokens = tokens.clone();
            tokio::spawn(async move { tokens.token(77).await.unwrap() })
        })
        .collect();
    for task in tasks {
        assert_eq!(task.await.unwrap().expose(), "ghs_fake1");
    }
    assert_eq!(fake.issued.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_job_token_is_limited_to_its_repository_and_permissions_and_revoked() {
    let (url, fake) = start_fake().await;
    let app = app(&url, Arc::new(AtomicU64::new(NOW)));
    let installation = app
        .repo_installation("juanmmm21", "local-ci-runner")
        .await
        .unwrap();
    let job_permissions = Permissions::Scoped(IndexMap::from([
        ("contents".to_owned(), "write".to_owned()),
        ("checks".to_owned(), "write".to_owned()),
    ]));
    let permissions =
        job_token_permissions(None, Some(&job_permissions), &installation.permissions);
    // `contents: write` se rebaja a lo que tiene la App en vez de hacer que GitHub lo rechace.
    assert_eq!(permissions.dropped.len(), 1);

    let token = app
        .create_job_token(&installation, "local-ci-runner", &permissions)
        .await
        .unwrap();
    assert_eq!(token.expires_at, NOW + 3_600);
    assert_eq!(
        token.permissions,
        BTreeMap::from([
            ("checks".to_owned(), "write".to_owned()),
            ("contents".to_owned(), "read".to_owned()),
            ("metadata".to_owned(), "read".to_owned()),
        ])
    );
    assert_eq!(
        fake.token_bodies.lock().unwrap()[0],
        json!({
            "repositories": ["local-ci-runner"],
            "permissions": { "checks": "write", "contents": "read", "metadata": "read" }
        })
    );

    app.revoke_installation_token(&token.token).await.unwrap();
    assert_eq!(*fake.revoked.lock().unwrap(), vec!["ghs_fake1".to_owned()]);
}

#[tokio::test]
async fn github_refusing_a_token_is_an_error_with_its_reason() {
    let (url, _) = start_fake().await;
    let app = app(&url, Arc::new(AtomicU64::new(NOW)));
    let request = lcr_github::TokenRequest {
        repositories: vec![],
        permissions: Some(BTreeMap::from([(
            "contents".to_owned(),
            "write".to_owned(),
        )])),
    };
    let error = app
        .create_installation_token(77, &request)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, GithubError::Api { status: 422, message, endpoint } if message.contains("not granted") && endpoint == "/app/installations/77/access_tokens"),
        "{error}"
    );
}

#[tokio::test]
async fn an_unreachable_api_is_an_http_error() {
    let app = app("http://127.0.0.1:9", Arc::new(AtomicU64::new(NOW)));
    let error = app
        .repo_installation("juanmmm21", "local-ci-runner")
        .await
        .unwrap_err();
    assert!(matches!(error, GithubError::Http { .. }), "{error}");
}

//! El sondeo de re-ejecuciones contra un GitHub falso que se porta como el de verdad (medido el
//! 2026-12-08 en `eb43c13`): al pedir un re-run, el check no cambia y el suite de la App vuelve a
//! `queued` sin conclusión; con `If-None-Match` igual contesta 304, y un SHA que no existe da 422.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use lcr_github::{AccessToken, AppCredentials, GithubApp, LcrJobRef, RerunWatcher};
use serde::Deserialize;
use serde_json::{Value, json};

const KEY: &[u8] = include_bytes!("fixtures/test-only-app-key.pem");
const TOKEN: &str = "ghs_reruns";
const APP_ID: u64 = 4242;
const SHA: &str = "eb43c13aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SUITE: u64 = 130_032_037_547;

struct Suite {
    status: &'static str,
    conclusion: Option<&'static str>,
    updated_at: &'static str,
    runs: Vec<(&'static str, &'static str)>,
}

struct Fake {
    suite: Mutex<Suite>,
    hits: Mutex<Vec<String>>,
}

impl Fake {
    fn set(
        &self,
        status: &'static str,
        conclusion: Option<&'static str>,
        updated_at: &'static str,
    ) {
        let mut suite = self.suite.lock().unwrap();
        suite.status = status;
        suite.conclusion = conclusion;
        suite.updated_at = updated_at;
    }

    fn hits(&self) -> Vec<String> {
        std::mem::take(&mut *self.hits.lock().unwrap())
    }
}

#[derive(Deserialize)]
struct SuitesQuery {
    app_id: u64,
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .is_some_and(|value| value == format!("Bearer {TOKEN}").as_str())
}

async fn suites(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Path((_owner, _repo, sha)): Path<(String, String, String)>,
    Query(query): Query<SuitesQuery>,
) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if sha != SHA {
        fake.hits.lock().unwrap().push(format!("suites {sha} 422"));
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(json!({ "message": "No commit found for SHA" })),
        )
            .into_response();
    }
    assert_eq!(query.app_id, APP_ID, "the suites are filtered by the app");
    let body = {
        let suite = fake.suite.lock().unwrap();
        json!({
            "total_count": 1,
            "check_suites": [{
                "id": SUITE,
                "head_branch": "main",
                "head_sha": SHA,
                "status": suite.status,
                "conclusion": suite.conclusion,
                "latest_check_runs_count": suite.runs.len(),
                "updated_at": suite.updated_at,
                "rerequestable": true,
            }],
        })
    };
    let etag = format!("\"{:x}\"", fnv(body.to_string().as_bytes()));
    let not_modified = headers
        .get("if-none-match")
        .is_some_and(|value| value == etag.as_str());
    let status = if not_modified { 304 } else { 200 };
    fake.hits.lock().unwrap().push(format!("suites {status}"));
    if not_modified {
        return (StatusCode::NOT_MODIFIED, [("etag", etag)]).into_response();
    }
    ([("etag", etag)], axum::Json(body)).into_response()
}

async fn runs(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Path((_owner, _repo, suite)): Path<(String, String, u64)>,
) -> Response {
    if !authorized(&headers) || suite != SUITE {
        return StatusCode::NOT_FOUND.into_response();
    }
    fake.hits.lock().unwrap().push("runs".to_owned());
    let runs: Vec<Value> = fake
        .suite
        .lock()
        .unwrap()
        .runs
        .iter()
        .enumerate()
        .map(|(index, (name, status))| {
            json!({
                "id": 100 + index,
                "name": name,
                "external_id": format!("lcr-1796745420-{index}"),
                "status": status,
                "conclusion": (*status == "completed").then_some("failure"),
            })
        })
        .collect();
    axum::Json(json!({ "total_count": runs.len(), "check_runs": runs })).into_response()
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

async fn start_fake() -> (String, Arc<Fake>) {
    let fake = Arc::new(Fake {
        suite: Mutex::new(Suite {
            status: "completed",
            conclusion: Some("failure"),
            updated_at: "2026-12-08T15:58:11Z",
            runs: vec![("rust", "completed"), ("lint", "completed")],
        }),
        hits: Mutex::new(Vec::new()),
    });
    let router = Router::new()
        .route(
            "/repos/{owner}/{repo}/commits/{sha}/check-suites",
            get(suites),
        )
        .route(
            "/repos/{owner}/{repo}/check-suites/{suite}/check-runs",
            get(runs),
        )
        .with_state(Arc::clone(&fake));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (url, fake)
}

fn watcher(url: &str) -> RerunWatcher {
    let app = GithubApp::new(AppCredentials::from_pem("4242", KEY).unwrap(), url).unwrap();
    RerunWatcher::new(Arc::new(app), "juanmmm21", "local-ci-runner", APP_ID)
}

#[tokio::test]
async fn a_rerun_button_is_seen_once_and_maps_to_the_lcr_jobs() {
    let (url, fake) = start_fake().await;
    let token = AccessToken::new(TOKEN);
    let mut watcher = watcher(&url);
    watcher.watch(&SHA.to_ascii_uppercase(), 1);

    // Nada pedido: el suite está terminado. El segundo sondeo es un 304.
    assert!(watcher.poll(&token).await.unwrap().requests.is_empty());
    let quiet = watcher.poll(&token).await.unwrap();
    assert!(quiet.requests.is_empty());
    assert_eq!((quiet.api_requests, quiet.not_modified), (1, 1));
    assert_eq!(fake.hits(), ["suites 200", "suites 304"]);

    // Alguien pulsa «Re-run»: el suite vuelve a la cola.
    fake.set("queued", None, "2026-12-08T16:30:35Z");
    let report = watcher.poll(&token).await.unwrap();
    assert_eq!(report.requests.len(), 1);
    let request = &report.requests[0];
    assert_eq!(request.head_sha, SHA);
    assert_eq!(request.head_branch.as_deref(), Some("main"));
    assert_eq!(request.suite_id, SUITE);
    let names: Vec<&str> = request
        .checks
        .iter()
        .map(|check| check.name.as_str())
        .collect();
    assert_eq!(names, ["rust", "lint"]);
    assert_eq!(
        request.checks[1].lcr_job(),
        Some(LcrJobRef {
            run_id: 1_796_745_420,
            unit: 1
        })
    );
    assert_eq!(request.checks[0].conclusion.as_deref(), Some("failure"));
    assert_eq!(fake.hits(), ["suites 200", "runs"]);

    // Hasta que lcr cree checks nuevos el suite sigue en cola: no se pide dos veces.
    assert!(watcher.poll(&token).await.unwrap().requests.is_empty());
    assert_eq!(fake.hits(), ["suites 304"]);

    // Si se vuelve a pulsar, cambia `updated_at` y se pide otra vez.
    fake.set("queued", None, "2026-12-08T16:45:00Z");
    assert_eq!(watcher.poll(&token).await.unwrap().requests.len(), 1);
}

#[tokio::test]
async fn a_queued_suite_with_checks_still_running_is_lcr_at_work() {
    let (url, fake) = start_fake().await;
    let token = AccessToken::new(TOKEN);
    let mut watcher = watcher(&url);
    watcher.watch(SHA, 1);
    fake.set("queued", None, "2026-12-08T17:00:00Z");
    fake.suite.lock().unwrap().runs[1].1 = "queued";
    assert!(watcher.poll(&token).await.unwrap().requests.is_empty());

    // Cuando terminan y GitHub lo cierra, y luego alguien pulsa, sí cuenta.
    fake.suite.lock().unwrap().runs[1].1 = "completed";
    fake.set("completed", Some("success"), "2026-12-08T17:05:00Z");
    assert!(watcher.poll(&token).await.unwrap().requests.is_empty());
    fake.set("queued", None, "2026-12-08T17:10:00Z");
    assert_eq!(watcher.poll(&token).await.unwrap().requests.len(), 1);
}

#[tokio::test]
async fn a_commit_github_no_longer_has_stops_being_watched() {
    let (url, fake) = start_fake().await;
    let token = AccessToken::new(TOKEN);
    let mut watcher = watcher(&url);
    let orphan = "0".repeat(40);
    watcher.watch(&orphan, 1);
    watcher.watch(SHA, 2);
    let report = watcher.poll(&token).await.unwrap();
    assert_eq!(report.gone, std::slice::from_ref(&orphan));
    assert_eq!(watcher.watched().collect::<Vec<_>>(), [SHA]);
    fake.hits();
    watcher.poll(&token).await.unwrap();
    assert_eq!(fake.hits(), ["suites 304"]);
}

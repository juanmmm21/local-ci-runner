//! Los check runs contra un GitHub falso en `127.0.0.1` que guarda cada petición y valida lo que
//! valida el de verdad: 50 anotaciones como mucho por petición, `output.title` y `summary`
//! obligatorios y textos de 65 535 caracteres como mucho.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{patch, post};
use lcr_github::{
    AccessToken, AppCredentials, CheckAnnotation, CheckAnnotationLevel, CheckConclusion,
    CheckOutput, GithubApp, GithubError, NewCheckRun, StepAnnotation, log_text,
};
use serde_json::{Value, json};

const KEY: &[u8] = include_bytes!("fixtures/test-only-app-key.pem");
const TOKEN: &str = "ghs_checks";

#[derive(Default)]
struct Fake {
    requests: Mutex<Vec<(String, Value)>>,
}

fn reject(message: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        axum::Json(json!({ "message": message })),
    )
        .into_response()
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .is_some_and(|value| value == format!("Bearer {TOKEN}").as_str())
}

async fn create(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if body["head_sha"].as_str().is_none_or(|sha| sha.len() != 40) {
        return reject("No commit found for SHA");
    }
    fake.requests
        .lock()
        .unwrap()
        .push((format!("POST {owner}/{repo}"), body));
    (StatusCode::CREATED, axum::Json(json!({ "id": 9001 }))).into_response()
}

async fn update(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Path((owner, repo, id)): Path<(String, String, u64)>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(output) = body.get("output") {
        let annotations = output["annotations"].as_array().map_or(0, Vec::len);
        if annotations > 50 {
            return reject("Only 50 annotations are allowed per request");
        }
        if output["title"].as_str().is_none() || output["summary"].as_str().is_none() {
            return reject("Invalid request: title and summary are required");
        }
        for key in ["summary", "text"] {
            if output[key]
                .as_str()
                .is_some_and(|text| text.chars().count() > 65_535)
            {
                return reject("output is too long");
            }
        }
    }
    fake.requests
        .lock()
        .unwrap()
        .push((format!("PATCH {owner}/{repo}/{id}"), body));
    axum::Json(json!({ "id": id })).into_response()
}

async fn start_fake() -> (String, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    let router = Router::new()
        .route("/repos/{owner}/{repo}/check-runs", post(create))
        .route("/repos/{owner}/{repo}/check-runs/{id}", patch(update))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (url, fake)
}

fn app(url: &str) -> GithubApp {
    GithubApp::new(AppCredentials::from_pem("4242", KEY).unwrap(), url).unwrap()
}

fn new_check() -> NewCheckRun {
    NewCheckRun {
        name: "test (ubuntu-latest, 3.13)".to_owned(),
        head_sha: "a".repeat(40),
        external_id: "lcr-run-7-job-3".to_owned(),
    }
}

#[tokio::test]
async fn a_check_goes_from_queued_to_in_progress_to_completed() {
    let (url, fake) = start_fake().await;
    let app = app(&url);
    let token = AccessToken::new(TOKEN);
    let check = app
        .create_check_run(&token, "juanmmm21", "demo", &new_check())
        .await
        .unwrap();
    assert_eq!(check.id, 9001);
    app.start_check_run(&token, &check, 1_800_000_000)
        .await
        .unwrap();

    let annotations: Vec<CheckAnnotation> = (0..120)
        .map(|index| {
            let step = StepAnnotation {
                message: format!("problem {index}"),
                file: Some("src/lib.rs".to_owned()),
                line: Some(index + 1),
                ..Default::default()
            };
            CheckAnnotation::from_step(&step, CheckAnnotationLevel::Warning, "ci.yml")
        })
        .collect();
    let lines: Vec<String> = (0..30_000)
        .map(|index| format!("log line {index}"))
        .collect();
    let output = CheckOutput {
        title: "1 step failed".to_owned(),
        summary: "`cargo test` exited with 101".to_owned(),
        text: Some(log_text(&lines)),
        annotations,
    };
    app.complete_check_run(
        &token,
        &check,
        CheckConclusion::Failure,
        1_800_000_090,
        &output,
    )
    .await
    .unwrap();

    let requests = fake.requests.lock().unwrap();
    let kinds: Vec<&str> = requests.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "POST juanmmm21/demo",
            "PATCH juanmmm21/demo/9001",
            "PATCH juanmmm21/demo/9001",
            "PATCH juanmmm21/demo/9001",
            "PATCH juanmmm21/demo/9001",
        ]
    );
    let created = &requests[0].1;
    assert_eq!(created["status"], "queued");
    assert_eq!(created["name"], "test (ubuntu-latest, 3.13)");
    assert_eq!(created["external_id"], "lcr-run-7-job-3");

    let started = &requests[1].1;
    assert_eq!(started["status"], "in_progress");
    assert_eq!(started["started_at"], "2027-01-15T08:00:00.000Z");

    let completed = &requests[2].1;
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["conclusion"], "failure");
    assert_eq!(completed["completed_at"], "2027-01-15T08:01:30.000Z");
    assert_eq!(
        completed["output"]["annotations"].as_array().unwrap().len(),
        50
    );
    assert!(
        completed["output"]["text"]
            .as_str()
            .unwrap()
            .contains("log line 29999")
    );

    // Las tandas siguientes solo añaden anotaciones: ni estado ni texto.
    for (_, later) in &requests[3..] {
        assert!(later.get("status").is_none() && later.get("conclusion").is_none());
        assert!(later["output"].get("text").is_none());
    }
    assert_eq!(
        requests[3].1["output"]["annotations"]
            .as_array()
            .unwrap()
            .len(),
        50
    );
    assert_eq!(
        requests[4].1["output"]["annotations"]
            .as_array()
            .unwrap()
            .len(),
        20
    );
    assert_eq!(
        requests[4].1["output"]["annotations"][19]["start_line"],
        120
    );
}

#[tokio::test]
async fn a_check_without_annotations_is_closed_in_one_request() {
    let (url, fake) = start_fake().await;
    let app = app(&url);
    let token = AccessToken::new(TOKEN);
    let check = app
        .create_check_run(&token, "juanmmm21", "demo", &new_check())
        .await
        .unwrap();
    let output = CheckOutput {
        title: "Not supported by lcr".to_owned(),
        summary: "`macos-14` needs a macOS runner, which only runs on Apple hardware".to_owned(),
        text: None,
        annotations: Vec::new(),
    };
    app.complete_check_run(
        &token,
        &check,
        CheckConclusion::Failure,
        1_800_000_000,
        &output,
    )
    .await
    .unwrap();
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].1["output"]["annotations"], json!([]));
    assert!(requests[1].1["output"].get("text").is_none());
}

#[tokio::test]
async fn github_refusing_a_check_is_an_error_with_its_message() {
    let (url, _) = start_fake().await;
    let mut check = new_check();
    check.head_sha = "not-a-sha".to_owned();
    let error = app(&url)
        .create_check_run(&AccessToken::new(TOKEN), "juanmmm21", "demo", &check)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, GithubError::Api { status: 422, message, .. } if message == "No commit found for SHA"),
        "{error}"
    );
}

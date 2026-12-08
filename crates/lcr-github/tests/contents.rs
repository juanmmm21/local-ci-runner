//! Los workflows de un commit y el commit de fusión de un pull request, contra un GitHub falso
//! que contesta como la API de contenidos: la carpeta da la lista en JSON, el fichero da su
//! texto solo si se pide crudo, y una ref o carpeta que no existe da 404.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use lcr_github::{AccessToken, AppCredentials, GithubApp, MergeCommit};
use serde_json::{Value, json};

const KEY: &[u8] = include_bytes!("fixtures/test-only-app-key.pem");
const TOKEN: &str = "ghs_contents_token";

#[derive(Default)]
struct Fake {
    /// (ref, ruta) → contenido
    files: Mutex<BTreeMap<(String, String), String>>,
    /// número → (`mergeable`, `merge_commit_sha`)
    pulls: Mutex<BTreeMap<u64, (Value, Value)>>,
    raw_requests: Mutex<usize>,
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({"message": "Not Found"})),
    )
        .into_response()
}

async fn contents(
    State(fake): State<Arc<Fake>>,
    Path((_owner, _repo, path)): Path<(String, String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if headers
        .get("authorization")
        .is_none_or(|value| value != format!("Bearer {TOKEN}").as_str())
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(git_ref) = query.get("ref") else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let files = fake.files.lock().unwrap();
    if let Some(text) = files.get(&(git_ref.clone(), path.clone())) {
        let raw = headers
            .get("accept")
            .is_some_and(|value| value == "application/vnd.github.raw+json");
        if !raw {
            // La API de verdad daría JSON con el contenido en base64.
            return StatusCode::NOT_ACCEPTABLE.into_response();
        }
        *fake.raw_requests.lock().unwrap() += 1;
        return text.clone().into_response();
    }
    let prefix = format!("{path}/");
    let entries: Vec<Value> = files
        .keys()
        .filter(|(entry_ref, entry_path)| entry_ref == git_ref && entry_path.starts_with(&prefix))
        .map(|(_, entry_path)| {
            let rest = &entry_path[prefix.len()..];
            match rest.split_once('/') {
                Some((dir, _)) => {
                    json!({"type": "dir", "name": dir, "path": format!("{prefix}{dir}")})
                }
                None => json!({"type": "file", "name": rest, "path": entry_path}),
            }
        })
        .collect();
    if entries.is_empty() {
        return not_found();
    }
    axum::Json(Value::Array(entries)).into_response()
}

async fn pull(
    State(fake): State<Arc<Fake>>,
    Path((_owner, _repo, number)): Path<(String, String, u64)>,
) -> Response {
    match fake.pulls.lock().unwrap().get(&number) {
        Some((mergeable, sha)) => axum::Json(json!({
            "number": number,
            "mergeable": mergeable,
            "merge_commit_sha": sha,
        }))
        .into_response(),
        None => not_found(),
    }
}

async fn commit(Path((_owner, _repo, sha)): Path<(String, String, String)>) -> Response {
    match sha.as_str() {
        "c1" => axum::Json(json!({"sha": "c1", "message": "docs: typo [skip ci]"})).into_response(),
        _ => not_found(),
    }
}

async fn start_fake() -> (GithubApp, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    let router = Router::new()
        .route("/repos/{owner}/{repo}/contents/{*path}", get(contents))
        .route("/repos/{owner}/{repo}/pulls/{number}", get(pull))
        .route("/repos/{owner}/{repo}/git/commits/{sha}", get(commit))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let credentials = AppCredentials::from_pem("4242", KEY).unwrap();
    (GithubApp::new(credentials, &url).unwrap(), fake)
}

fn add(fake: &Fake, git_ref: &str, path: &str, text: &str) {
    fake.files
        .lock()
        .unwrap()
        .insert((git_ref.to_owned(), path.to_owned()), text.to_owned());
}

#[tokio::test]
async fn the_workflows_of_a_commit_are_its_yaml_files_read_raw() {
    let (app, fake) = start_fake().await;
    add(
        &fake,
        "c1",
        ".github/workflows/release.yaml",
        "name: release\n",
    );
    add(&fake, "c1", ".github/workflows/ci.yml", "name: ci\n");
    add(
        &fake,
        "c1",
        ".github/workflows/README.md",
        "# not a workflow\n",
    );
    add(
        &fake,
        "c1",
        ".github/workflows/old/ci.yml",
        "name: nested\n",
    );
    add(&fake, "c2", ".github/workflows/ci.yml", "name: newer\n");
    let token = AccessToken::new(TOKEN);

    let files = app
        .workflow_files(&token, "juanmmm21", "demo", "c1")
        .await
        .unwrap();
    let found: Vec<(&str, &str)> = files
        .iter()
        .map(|file| (file.path.as_str(), file.source.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            (".github/workflows/ci.yml", "name: ci\n"),
            (".github/workflows/release.yaml", "name: release\n"),
        ]
    );
    assert_eq!(*fake.raw_requests.lock().unwrap(), 2);

    let newer = app
        .workflow_files(&token, "juanmmm21", "demo", "c2")
        .await
        .unwrap();
    assert_eq!(newer[0].source, "name: newer\n");
}

#[tokio::test]
async fn a_commit_without_the_folder_has_no_workflows() {
    let (app, _fake) = start_fake().await;
    let files = app
        .workflow_files(&AccessToken::new(TOKEN), "juanmmm21", "demo", "c9")
        .await
        .unwrap();
    assert!(files.is_empty());
}

#[tokio::test]
async fn the_merge_commit_is_used_only_when_github_says_it_is_mergeable() {
    let (app, fake) = start_fake().await;
    {
        let mut pulls = fake.pulls.lock().unwrap();
        pulls.insert(1, (json!(true), json!("m1")));
        pulls.insert(2, (json!(false), Value::Null));
        pulls.insert(3, (Value::Null, json!("stale")));
    }
    let token = AccessToken::new(TOKEN);
    let merge = |number| app.merge_commit(&token, "juanmmm21", "demo", number);
    assert_eq!(merge(1).await.unwrap(), MergeCommit::Ready("m1".to_owned()));
    assert_eq!(merge(2).await.unwrap(), MergeCommit::Conflicts);
    assert_eq!(merge(3).await.unwrap(), MergeCommit::NotReady);
    assert!(merge(4).await.is_err());
}

#[tokio::test]
async fn the_commit_message_is_read() {
    let (app, _fake) = start_fake().await;
    let token = AccessToken::new(TOKEN);
    assert_eq!(
        app.commit_message(&token, "juanmmm21", "demo", "c1")
            .await
            .unwrap(),
        "docs: typo [skip ci]"
    );
    assert!(
        app.commit_message(&token, "juanmmm21", "demo", "zz")
            .await
            .is_err()
    );
}

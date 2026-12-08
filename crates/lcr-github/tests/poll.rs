//! El sondeo contra un GitHub falso en `127.0.0.1` que contesta 304 cuando el `ETag` coincide y
//! pagina los pull requests de dos en dos con cabecera `Link`, como el de verdad.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use lcr_github::{
    AccessToken, AppCredentials, GithubApp, PolledEvent, PullRequestAction, RepoEvent, RepoPoller,
};
use lcr_workflow::{TriggerDecision, parse_workflow};
use serde_json::{Value, json};

const KEY: &[u8] = include_bytes!("fixtures/test-only-app-key.pem");
const TOKEN: &str = "ghs_poll_token";
const PAGE_SIZE: usize = 2;

#[derive(Default)]
struct Repo {
    /// Sin ningún commit: GitHub da 409 a las refs.
    empty: bool,
    heads: BTreeMap<String, String>,
    tags: BTreeMap<String, String>,
    /// número → (rama, sha, repo de la cabeza)
    pulls: BTreeMap<u64, (String, String, String)>,
    /// `base...head` → ficheros
    compares: BTreeMap<String, Vec<String>>,
    pull_files: BTreeMap<u64, Vec<String>>,
}

#[derive(Default)]
struct Fake {
    base_url: Mutex<String>,
    repo: Mutex<Repo>,
    full: Mutex<usize>,
    not_modified: Mutex<usize>,
}

fn etag_of(body: &str) -> String {
    // FNV-1a: basta con que cambie cuando cambia el cuerpo.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in body.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("W/\"{hash:016x}\"")
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .is_some_and(|value| value == format!("Bearer {TOKEN}").as_str())
}

fn respond(fake: &Fake, headers: &HeaderMap, body: Value, link: Option<String>) -> Response {
    if !authorized(headers) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"message": "Bad credentials"})),
        )
            .into_response();
    }
    let text = body.to_string();
    let etag = etag_of(&text);
    if headers
        .get("if-none-match")
        .is_some_and(|value| value == etag.as_str())
    {
        *fake.not_modified.lock().unwrap() += 1;
        return (StatusCode::NOT_MODIFIED, [("etag", etag)]).into_response();
    }
    *fake.full.lock().unwrap() += 1;
    let mut response = (
        StatusCode::OK,
        [
            ("etag", etag),
            ("content-type", "application/json".to_owned()),
        ],
        text,
    )
        .into_response();
    if let Some(link) = link {
        response.headers_mut().insert("link", link.parse().unwrap());
    }
    response
}

fn refs(map: &BTreeMap<String, String>, prefix: &str) -> Value {
    Value::Array(
        map.iter()
            .map(|(name, sha)| json!({"ref": format!("{prefix}{name}"), "object": {"sha": sha, "type": "commit"}}))
            .collect(),
    )
}

async fn repo_info(State(fake): State<Arc<Fake>>, headers: HeaderMap) -> Response {
    respond(&fake, &headers, json!({"default_branch": "main"}), None)
}

async fn heads(State(fake): State<Arc<Fake>>, headers: HeaderMap) -> Response {
    if fake.repo.lock().unwrap().empty {
        return (
            StatusCode::CONFLICT,
            axum::Json(json!({"message": "Git Repository is empty."})),
        )
            .into_response();
    }
    let body = refs(&fake.repo.lock().unwrap().heads, "refs/heads/");
    respond(&fake, &headers, body, None)
}

async fn tags(State(fake): State<Arc<Fake>>, headers: HeaderMap) -> Response {
    if fake.repo.lock().unwrap().empty {
        return (
            StatusCode::CONFLICT,
            axum::Json(json!({"message": "Git Repository is empty."})),
        )
            .into_response();
    }
    let body = refs(&fake.repo.lock().unwrap().tags, "refs/tags/");
    respond(&fake, &headers, body, None)
}

fn query_page(uri: &Uri) -> usize {
    uri.query()
        .unwrap_or_default()
        .split('&')
        .find_map(|pair| pair.strip_prefix("page="))
        .and_then(|value| value.parse().ok())
        .unwrap_or(1)
}

async fn pulls(State(fake): State<Arc<Fake>>, headers: HeaderMap, uri: Uri) -> Response {
    assert!(uri.query().unwrap_or_default().contains("state=open"));
    let page = query_page(&uri);
    let all: Vec<Value> = fake
        .repo
        .lock()
        .unwrap()
        .pulls
        .iter()
        .map(|(number, (head_ref, sha, head_repo))| {
            json!({
                "number": number,
                "head": {"ref": head_ref, "sha": sha, "repo": {"full_name": head_repo}},
                "base": {"ref": "main", "sha": "base-sha", "repo": {"full_name": "juanmmm21/demo"}},
            })
        })
        .collect();
    let start = (page - 1) * PAGE_SIZE;
    let chunk: Vec<Value> = all.iter().skip(start).take(PAGE_SIZE).cloned().collect();
    let link = (start + PAGE_SIZE < all.len()).then(|| {
        let base = fake.base_url.lock().unwrap().clone();
        format!(
            "<{base}/repos/juanmmm21/demo/pulls?state=open&per_page=100&page={}>; rel=\"next\"",
            page + 1
        )
    });
    respond(&fake, &headers, Value::Array(chunk), link)
}

async fn compare(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Path((_, _, spec)): Path<(String, String, String)>,
) -> Response {
    let files = fake.repo.lock().unwrap().compares.get(&spec).cloned();
    match files {
        Some(files) => {
            let body = json!({"files": files.iter().map(|name| json!({"filename": name})).collect::<Vec<_>>()});
            respond(&fake, &headers, body, None)
        }
        None => (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"message": "Not Found"})),
        )
            .into_response(),
    }
}

async fn pull_files(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Path((_, _, number)): Path<(String, String, u64)>,
    uri: Uri,
) -> Response {
    let page = query_page(&uri);
    let files = fake
        .repo
        .lock()
        .unwrap()
        .pull_files
        .get(&number)
        .cloned()
        .unwrap_or_default();
    let chunk: Vec<Value> = files
        .iter()
        .skip((page - 1) * 100)
        .take(100)
        .map(|name| json!({"filename": name}))
        .collect();
    respond(&fake, &headers, Value::Array(chunk), None)
}

async fn start_fake() -> (String, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    let router = Router::new()
        .route("/repos/{owner}/{repo}", get(repo_info))
        .route("/repos/{owner}/{repo}/git/matching-refs/heads", get(heads))
        .route("/repos/{owner}/{repo}/git/matching-refs/tags", get(tags))
        .route("/repos/{owner}/{repo}/pulls", get(pulls))
        .route("/repos/{owner}/{repo}/compare/{spec}", get(compare))
        .route(
            "/repos/{owner}/{repo}/pulls/{number}/files",
            get(pull_files),
        )
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    *fake.base_url.lock().unwrap() = url.clone();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (url, fake)
}

fn poller(url: &str) -> RepoPoller {
    let credentials = AppCredentials::from_pem("4242", KEY).unwrap();
    let app = Arc::new(GithubApp::new(credentials, url).unwrap());
    RepoPoller::new(app, "juanmmm21", "demo")
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[tokio::test]
async fn the_first_poll_is_a_baseline_and_unchanged_repos_cost_nothing() {
    let (url, fake) = start_fake().await;
    {
        let mut repo = fake.repo.lock().unwrap();
        repo.heads.insert("main".into(), "m1".into());
        for number in 1..=5 {
            repo.pulls.insert(
                number,
                (
                    format!("feat/{number}"),
                    format!("p{number}"),
                    "juanmmm21/demo".into(),
                ),
            );
        }
    }
    let mut poller = poller(&url);
    let token = AccessToken::new(TOKEN);

    let first = poller.poll(&token).await.unwrap();
    assert!(first.baseline);
    assert!(first.events.is_empty());
    // repo + heads + tags + 3 páginas de pull requests
    assert_eq!((first.requests, first.not_modified), (6, 0));
    assert_eq!(poller.snapshot().unwrap().pulls.len(), 5);

    let second = poller.poll(&token).await.unwrap();
    assert!(!second.baseline);
    assert!(second.events.is_empty());
    assert_eq!((second.requests, second.not_modified), (6, 6));
    assert_eq!(*fake.full.lock().unwrap(), 6);
}

#[tokio::test]
async fn changes_become_events_with_their_files() {
    let (url, fake) = start_fake().await;
    {
        let mut repo = fake.repo.lock().unwrap();
        repo.heads.insert("main".into(), "m1".into());
        repo.pulls
            .insert(7, ("feat/a".into(), "a1".into(), "juanmmm21/demo".into()));
    }
    let mut poller = poller(&url);
    let token = AccessToken::new(TOKEN);
    poller.poll(&token).await.unwrap();

    {
        let mut repo = fake.repo.lock().unwrap();
        repo.heads.insert("main".into(), "m2".into());
        repo.heads.insert("feat/b".into(), "b1".into());
        repo.tags.insert("v1.0.0".into(), "t1".into());
        repo.pulls
            .insert(7, ("feat/a".into(), "a2".into(), "juanmmm21/demo".into()));
        repo.pulls
            .insert(8, ("evil".into(), "e1".into(), "someone/demo".into()));
        repo.compares
            .insert("m1...m2".into(), strings(&["README.md"]));
        repo.compares
            .insert("main...b1".into(), strings(&["src/lib.rs"]));
        repo.pull_files
            .insert(7, (0..150).map(|index| format!("src/{index}.rs")).collect());
        repo.pull_files
            .insert(8, strings(&[".github/workflows/ci.yml"]));
    }
    let report = poller.poll(&token).await.unwrap();
    let summary: Vec<(String, Option<usize>)> = report
        .events
        .iter()
        .map(|polled| {
            let label = match &polled.event {
                RepoEvent::Push {
                    git_ref, before, ..
                } => format!("push {git_ref} {before:?}"),
                RepoEvent::PullRequest { action, pull } => {
                    format!("pr {} {}", pull.number, action.as_str())
                }
            };
            (label, polled.changed_files.as_ref().map(Vec::len))
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("push refs/heads/feat/b None".to_owned(), Some(1)),
            ("push refs/heads/main Some(\"m1\")".to_owned(), Some(1)),
            ("push refs/tags/v1.0.0 None".to_owned(), None),
            ("pr 7 synchronize".to_owned(), Some(150)),
            ("pr 8 opened".to_owned(), Some(1)),
        ]
    );
    let fork = report
        .events
        .iter()
        .find_map(|polled| match &polled.event {
            RepoEvent::PullRequest { pull, action } if pull.number == 8 => {
                assert_eq!(*action, PullRequestAction::Opened);
                Some(pull.clone())
            }
            _ => None,
        })
        .unwrap();
    assert!(fork.is_from_fork(&poller.repository()));

    // fleet-ci.yml: un push a main que solo toca el README no lo dispara.
    let workflow = parse_workflow(include_str!("../../../tests/fixtures/fleet-ci.yml")).unwrap();
    let decisions: Vec<bool> = report
        .events
        .iter()
        .map(|polled: &PolledEvent| {
            workflow.on.decide(&polled.trigger_event()).unwrap() == TriggerDecision::Run
        })
        .collect();
    assert_eq!(decisions, vec![false, false, false, true, true]);
}

#[tokio::test]
async fn a_failed_poll_keeps_the_previous_state() {
    let (url, fake) = start_fake().await;
    fake.repo
        .lock()
        .unwrap()
        .heads
        .insert("main".into(), "m1".into());
    let mut poller = poller(&url);
    poller.poll(&AccessToken::new(TOKEN)).await.unwrap();

    fake.repo
        .lock()
        .unwrap()
        .heads
        .insert("main".into(), "m2".into());
    let error = poller
        .poll(&AccessToken::new("ghs_wrong"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("401"), "{error}");
    assert_eq!(poller.snapshot().unwrap().branches["main"], "m1");

    // Sin la comparación, el push sigue saliendo, con ficheros desconocidos.
    let report = poller.poll(&AccessToken::new(TOKEN)).await.unwrap();
    assert_eq!(report.events.len(), 1);
    assert_eq!(report.events[0].changed_files, None);
}

#[tokio::test]
async fn an_empty_repository_has_no_refs_until_its_first_push() {
    let (url, fake) = start_fake().await;
    fake.repo.lock().unwrap().empty = true;
    let mut poller = poller(&url);
    let token = AccessToken::new(TOKEN);
    let first = poller.poll(&token).await.unwrap();
    assert!(first.baseline);
    assert!(poller.snapshot().unwrap().branches.is_empty());

    {
        let mut repo = fake.repo.lock().unwrap();
        repo.empty = false;
        repo.heads.insert("main".into(), "m1".into());
    }
    let report = poller.poll(&token).await.unwrap();
    assert_eq!(report.events.len(), 1);
    // La primera rama de un repo es la de por defecto: no hay con qué compararla.
    assert_eq!(report.events[0].changed_files, None);
}

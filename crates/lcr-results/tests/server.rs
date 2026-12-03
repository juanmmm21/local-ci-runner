//! El servicio por HTTP de verdad, en `127.0.0.1`, con las mismas peticiones que hacen
//! `@actions/cache` y el SDK de Azure. No necesita Docker ni salir del PC.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use lcr_results::{JobAccess, JobGrant, ResultsServer};
use serde_json::{Value, json};

const CACHE: &str = "twirp/github.actions.results.api.v1.CacheService";

fn temp_root(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!(
        "lcr-results-it-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

async fn start(root: &Path) -> ResultsServer {
    ResultsServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), root)
        .await
        .expect("server")
}

fn grant(server: &ResultsServer, git_ref: &str) -> JobAccess {
    server
        .grant(JobGrant {
            repository: "juanmmm21/local-ci-runner".to_owned(),
            git_ref: git_ref.to_owned(),
            fallback_refs: vec!["refs/heads/main".to_owned()],
            run_id: 7,
        })
        .expect("grant")
}

async fn call(access: &JobAccess, method: &str, body: Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .post(format!("{}{CACHE}/{method}", access.results_url()))
        .bearer_auth(access.token())
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("request");
    let status = response.status().as_u16();
    let body = serde_json::from_slice(&response.bytes().await.expect("body")).expect("json body");
    (status, body)
}

async fn put(url: &str, query: &str, body: Vec<u8>, blob_type: bool) -> u16 {
    let mut request = reqwest::Client::new()
        .put(format!("{url}{query}"))
        .body(body);
    if blob_type {
        request = request.header("x-ms-blob-type", "BlockBlob");
    }
    request.send().await.expect("put").status().as_u16()
}

async fn get(url: &str) -> (u16, Vec<u8>) {
    let response = reqwest::get(url).await.expect("get");
    let status = response.status().as_u16();
    (status, response.bytes().await.expect("bytes").to_vec())
}

#[tokio::test]
async fn caches_are_saved_in_blocks_restored_by_prefix_and_immutable() {
    let root = temp_root("blocks");
    let server = start(&root).await;
    let access = grant(&server, "refs/heads/main");

    let lookup =
        json!({ "key": "cargo-linux-abc", "restore_keys": ["cargo-linux-"], "version": "v1" });
    let (status, body) = call(&access, "GetCacheEntryDownloadURL", lookup.clone()).await;
    assert_eq!((status, &body["ok"]), (200, &json!(false)));

    let entry = json!({ "key": "cargo-linux-abc", "version": "v1" });
    let (status, body) = call(&access, "CreateCacheEntry", entry.clone()).await;
    assert_eq!((status, &body["ok"]), (200, &json!(true)), "{body}");
    let upload = body["signed_upload_url"].as_str().expect("url").to_owned();
    assert!(upload.starts_with(server.url()));
    // Mientras se sube, nadie más puede reservarla.
    let (_, again) = call(&access, "CreateCacheEntry", entry.clone()).await;
    assert_eq!(again["ok"], json!(false));

    // Como el SDK de Azure por encima de 128 MiB: bloques y lista.
    assert_eq!(
        put(
            &upload,
            "?comp=block&blockid=QUFB",
            b"hello ".to_vec(),
            false
        )
        .await,
        201
    );
    assert_eq!(
        put(
            &upload,
            "?comp=block&blockid=QkJC",
            b"world".to_vec(),
            false
        )
        .await,
        201
    );
    let list = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
                <BlockList><Latest>QUFB</Latest><Latest>QkJC</Latest></BlockList>";
    assert_eq!(
        put(&upload, "?comp=blocklist", list.as_bytes().to_vec(), false).await,
        201
    );
    let finalize = json!({ "key": "cargo-linux-abc", "version": "v1", "size_bytes": "11" });
    let (status, body) = call(&access, "FinalizeCacheEntryUpload", finalize).await;
    assert_eq!((status, &body["ok"]), (200, &json!(true)), "{body}");
    assert!(
        body["entry_id"]
            .as_str()
            .is_some_and(|id| id.parse::<i64>().is_ok())
    );

    let lookup =
        json!({ "key": "cargo-linux-def", "restore_keys": ["cargo-linux-"], "version": "v1" });
    let (_, body) = call(&access, "GetCacheEntryDownloadURL", lookup).await;
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["matched_key"], json!("cargo-linux-abc"));
    let download = body["signed_download_url"].as_str().expect("url");
    assert_eq!(get(download).await, (200, b"hello world".to_vec()));

    // Inmutable, y otra versión (otras rutas) no la ve.
    let (_, body) = call(&access, "CreateCacheEntry", entry).await;
    assert_eq!(body["ok"], json!(false));
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|m| m.contains("already exists"))
    );
    let other = json!({ "key": "cargo-linux-abc", "version": "v2" });
    let (_, body) = call(&access, "GetCacheEntryDownloadURL", other).await;
    assert_eq!(body["ok"], json!(false));

    // Al acabar el job, su token y sus URL dejan de valer.
    let token = access.token().to_owned();
    let url = access.results_url().to_owned();
    drop(access);
    let response = reqwest::Client::new()
        .post(format!("{url}{CACHE}/GetCacheEntryDownloadURL"))
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .body(json!({ "key": "x", "version": "v1" }).to_string())
        .send()
        .await
        .expect("request");
    assert_eq!(response.status().as_u16(), 401);
    assert_eq!(get(download).await.0, 404);

    server.shutdown().await.expect("shutdown");
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[tokio::test]
async fn single_shot_uploads_and_branches_fall_back_to_the_default_one() {
    let root = temp_root("single");
    let server = start(&root).await;
    let main = grant(&server, "refs/heads/main");
    let (_, body) = call(
        &main,
        "CreateCacheEntry",
        json!({ "key": "npm-1", "version": "v1" }),
    )
    .await;
    let upload = body["signed_upload_url"].as_str().expect("url").to_owned();
    // Sin `x-ms-blob-type` no es un `Put Blob` válido.
    assert_eq!(put(&upload, "", b"x".to_vec(), false).await, 400);
    assert_eq!(put(&upload, "", b"node_modules".to_vec(), true).await, 201);

    // Un tamaño que no cuadra no se publica.
    let wrong = json!({ "key": "npm-1", "version": "v1", "size_bytes": 3 });
    let (_, body) = call(&main, "FinalizeCacheEntryUpload", wrong).await;
    assert_eq!(body["ok"], json!(false));
    let (_, body) = call(
        &main,
        "CreateCacheEntry",
        json!({ "key": "npm-1", "version": "v1" }),
    )
    .await;
    let upload = body["signed_upload_url"].as_str().expect("url").to_owned();
    assert_eq!(put(&upload, "", b"node_modules".to_vec(), true).await, 201);
    let right = json!({ "key": "npm-1", "version": "v1", "size_bytes": 12 });
    let (_, body) = call(&main, "FinalizeCacheEntryUpload", right).await;
    assert_eq!(body["ok"], json!(true), "{body}");

    // Una rama nueva ve la caché de la rama por defecto, pero guarda en la suya.
    let feature = grant(&server, "refs/heads/feature");
    let (_, body) = call(
        &feature,
        "GetCacheEntryDownloadURL",
        json!({ "key": "npm-1", "version": "v1" }),
    )
    .await;
    assert_eq!(body["matched_key"], json!("npm-1"));
    let (_, body) = call(
        &feature,
        "CreateCacheEntry",
        json!({ "key": "npm-1", "version": "v1" }),
    )
    .await;
    assert_eq!(body["ok"], json!(true));

    // Twirp: errores con código y mensaje.
    let (status, body) = call(&main, "Unknown", json!({})).await;
    assert_eq!((status, &body["code"]), (404, &json!("bad_route")));
    let (status, body) = call(
        &main,
        "CreateCacheEntry",
        json!({ "key": "a,b", "version": "v1" }),
    )
    .await;
    assert_eq!((status, &body["code"]), (400, &json!("invalid_argument")));
    let artifacts = reqwest::Client::new()
        .post(format!(
            "{}twirp/github.actions.results.api.v1.ArtifactService/CreateArtifact",
            main.results_url()
        ))
        .bearer_auth(main.token())
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .expect("request");
    assert_eq!(artifacts.status().as_u16(), 501);
    let body: Value =
        serde_json::from_slice(&artifacts.bytes().await.expect("body")).expect("json");
    assert!(
        body["msg"]
            .as_str()
            .is_some_and(|m| m.contains("not supported by lcr yet"))
    );

    drop((main, feature));
    server.shutdown().await.expect("shutdown");
    std::fs::remove_dir_all(root).expect("cleanup");
}

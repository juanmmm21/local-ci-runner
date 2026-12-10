//! El `ArtifactService` por HTTP de verdad, en `127.0.0.1`, con las peticiones que hacen
//! `upload-artifact@v7` y `download-artifact@v8` (`@actions/artifact`): Twirp con los nombres de
//! campo de protobuf y el contenido por `Put Block` + `Put Block List` del SDK de Azure.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use lcr_results::{JobAccess, JobGrant, ResultsServer, backend_ids};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const ARTIFACTS: &str = "twirp/github.actions.results.api.v1.ArtifactService";

fn temp_root(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!(
        "lcr-artifacts-it-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn grant(server: &ResultsServer, run_id: u64) -> JobAccess {
    server
        .grant(JobGrant {
            repository: "juanmmm21/local-ci-runner".to_owned(),
            git_ref: "refs/heads/main".to_owned(),
            fallback_refs: Vec::new(),
            run_id,
        })
        .expect("grant")
}

/// Ids de backend como los saca `@actions/artifact` del token.
fn ids(access: &JobAccess) -> (String, String) {
    backend_ids(access.token()).expect("backend ids")
}

async fn call(access: &JobAccess, method: &str, body: Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .post(format!("{}{ARTIFACTS}/{method}", access.results_url()))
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

/// Sube `content` en bloques de `block` bytes, como `BlockBlobClient.uploadStream`.
async fn upload_blocks(url: &str, content: &[u8], block: usize) {
    let client = reqwest::Client::new();
    let mut list = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><BlockList>");
    for (index, chunk) in content.chunks(block).enumerate() {
        let id = STANDARD.encode(format!("block-{index:06}"));
        let status = client
            .put(format!("{url}?comp=block&blockid={}", urlencode(&id)))
            .body(chunk.to_vec())
            .send()
            .await
            .expect("put block")
            .status();
        assert_eq!(status.as_u16(), 201);
        list.push_str(&format!("<Latest>{id}</Latest>"));
    }
    list.push_str("</BlockList>");
    let status = client
        .put(format!("{url}?comp=blocklist"))
        .header("x-ms-blob-content-type", "application/zip")
        .body(list)
        .send()
        .await
        .expect("put block list")
        .status();
    assert_eq!(status.as_u16(), 201);
}

fn urlencode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn digest(content: &[u8]) -> String {
    let hash: String = Sha256::digest(content)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256:{hash}")
}

/// `uploadArtifact` entero: crear, subir y finalizar. Devuelve el id.
async fn upload(access: &JobAccess, name: &str, mime: &str, content: &[u8]) -> String {
    let (run, job) = ids(access);
    let (status, created) = call(
        access,
        "CreateArtifact",
        json!({
            "workflow_run_backend_id": run,
            "workflow_job_run_backend_id": job,
            "name": name,
            "version": 7,
            "mime_type": mime,
        }),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    assert_eq!(created["ok"], true);
    upload_blocks(
        created["signed_upload_url"].as_str().expect("url"),
        content,
        5,
    )
    .await;
    let (status, finalized) = call(
        access,
        "FinalizeArtifact",
        json!({
            "workflow_run_backend_id": run,
            "workflow_job_run_backend_id": job,
            "name": name,
            "size": content.len().to_string(),
            "hash": digest(content),
        }),
    )
    .await;
    assert_eq!(status, 200, "{finalized}");
    assert_eq!(finalized["ok"], true);
    finalized["artifact_id"].as_str().expect("id").to_owned()
}

#[tokio::test]
async fn artifacts_are_shared_by_the_jobs_of_a_run_and_downloaded_as_uploaded() {
    let root = temp_root("roundtrip");
    let server = ResultsServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), 0..=0, &root)
        .await
        .expect("server");
    let build = grant(&server, 41);
    let content = b"PK\x03\x04 pretend this is a zip with some bytes";
    let id = upload(&build, "dist", "application/zip", content).await;
    assert_eq!(id, "1");

    // Otro job de la misma ejecución lo ve y lo baja, como `download-artifact`.
    let test = grant(&server, 41);
    let (run, job) = ids(&test);
    let (status, listed) = call(
        &test,
        "ListArtifacts",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job }),
    )
    .await;
    assert_eq!(status, 200);
    let artifacts = listed["artifacts"].as_array().expect("artifacts");
    assert_eq!(artifacts.len(), 1);
    let artifact = &artifacts[0];
    assert_eq!(artifact["name"], "dist");
    assert_eq!(artifact["database_id"], "1");
    assert_eq!(artifact["size"], content.len().to_string());
    assert_eq!(artifact["digest"], digest(content));
    assert_eq!(artifact["workflow_run_backend_id"], run);
    assert_eq!(artifact["workflow_job_run_backend_id"], ids(&build).1);
    assert!(
        artifact["created_at"]
            .as_str()
            .is_some_and(|date| date.ends_with('Z') && date.len() == 24)
    );

    let (_, by_id) = call(
        &test,
        "ListArtifacts",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job,
                "id_filter": "1" }),
    )
    .await;
    assert_eq!(by_id["artifacts"].as_array().map(Vec::len), Some(1));
    let (_, other_name) = call(
        &test,
        "ListArtifacts",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job,
                "name_filter": "logs" }),
    )
    .await;
    assert_eq!(other_name["artifacts"].as_array().map(Vec::len), Some(0));

    let (status, signed) = call(
        &test,
        "GetSignedArtifactURL",
        json!({ "workflow_run_backend_id": run,
                "workflow_job_run_backend_id": artifact["workflow_job_run_backend_id"],
                "name": "dist" }),
    )
    .await;
    assert_eq!(status, 200, "{signed}");
    let response = reqwest::get(signed["signed_url"].as_str().expect("url"))
        .await
        .expect("download");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(
        response.headers()["content-type"].to_str().expect("type"),
        "application/zip"
    );
    assert_eq!(
        response.headers()["content-disposition"]
            .to_str()
            .expect("disposition"),
        "attachment; filename*=UTF-8''dist.zip"
    );
    assert_eq!(response.bytes().await.expect("bytes").as_ref(), content);

    // Los nombres son únicos en la ejecución; en otra ejecución no se ve nada.
    let (run_b, job_b) = ids(&build);
    let (status, duplicate) = call(
        &build,
        "CreateArtifact",
        json!({ "workflow_run_backend_id": run_b, "workflow_job_run_backend_id": job_b,
                "name": "dist", "version": 7 }),
    )
    .await;
    assert_eq!(status, 409, "{duplicate}");
    assert_eq!(duplicate["code"], "already_exists");

    let elsewhere = grant(&server, 42);
    let (run_e, job_e) = ids(&elsewhere);
    let (_, empty) = call(
        &elsewhere,
        "ListArtifacts",
        json!({ "workflow_run_backend_id": run_e, "workflow_job_run_backend_id": job_e }),
    )
    .await;
    assert_eq!(empty["artifacts"].as_array().map(Vec::len), Some(0));
    let (status, denied) = call(
        &elsewhere,
        "GetSignedArtifactURL",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job,
                "name": "dist" }),
    )
    .await;
    assert_eq!(status, 403, "{denied}");

    // `overwrite: true`: listar, borrar y volver a subir con un id nuevo.
    let (status, deleted) = call(
        &test,
        "DeleteArtifact",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job,
                "name": "dist" }),
    )
    .await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["artifact_id"], "1");
    let (status, _) = call(
        &test,
        "DeleteArtifact",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job,
                "name": "dist" }),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(upload(&test, "dist", "application/zip", b"v2").await, "2");

    server.shutdown().await.expect("shutdown");
    std::fs::remove_dir_all(&root).expect("cleanup");
}

#[tokio::test]
async fn raw_files_keep_their_type_and_name_and_bad_uploads_are_refused() {
    let root = temp_root("raw");
    let server = ResultsServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), 0..=0, &root)
        .await
        .expect("server");
    let job = grant(&server, 7);
    let (run, job_id) = ids(&job);

    // `archive: false`: el fichero tal cual, con su tipo y su nombre (con espacios y tildes).
    upload(&job, "informe final ñ.html", "text/html", b"<h1>ok</h1>").await;
    let (_, signed) = call(
        &job,
        "GetSignedArtifactURL",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job_id,
                "name": "informe final ñ.html" }),
    )
    .await;
    let response = reqwest::get(signed["signed_url"].as_str().expect("url"))
        .await
        .expect("download");
    assert_eq!(response.headers()["content-type"], "text/html");
    assert_eq!(
        response.headers()["content-disposition"],
        "attachment; filename*=UTF-8''informe%20final%20%C3%B1.html"
    );

    // Un digest que no casa: se rechaza y el artefacto no aparece.
    let (_, created) = call(
        &job,
        "CreateArtifact",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job_id,
                "name": "corrupt", "version": 7,
                "expires_at": "2099-01-01T00:00:00Z" }),
    )
    .await;
    upload_blocks(
        created["signed_upload_url"].as_str().expect("url"),
        b"abc",
        2,
    )
    .await;
    let (status, refused) = call(
        &job,
        "FinalizeArtifact",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job_id,
                "name": "corrupt", "size": "3", "hash": digest(b"abd") }),
    )
    .await;
    assert_eq!(status, 400, "{refused}");
    let (_, listed) = call(
        &job,
        "ListArtifacts",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job_id,
                "name_filter": "corrupt" }),
    )
    .await;
    assert_eq!(listed["artifacts"].as_array().map(Vec::len), Some(0));

    // Finalizar sin haber subido nada, o con el job de otro token, tampoco vale.
    let (_, _) = call(
        &job,
        "CreateArtifact",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job_id,
                "name": "empty", "version": 7 }),
    )
    .await;
    let (status, _) = call(
        &job,
        "FinalizeArtifact",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job_id,
                "name": "empty", "size": "0" }),
    )
    .await;
    assert_eq!(status, 412);
    let sibling = grant(&server, 7);
    let (status, _) = call(
        &sibling,
        "CreateArtifact",
        json!({ "workflow_run_backend_id": run, "workflow_job_run_backend_id": job_id,
                "name": "stolen", "version": 7 }),
    )
    .await;
    assert_eq!(status, 403);

    // Al acabar el job su subida a medias se suelta y el nombre vuelve a estar libre.
    drop(job);
    let (run_s, job_s) = ids(&sibling);
    let (status, created) = call(
        &sibling,
        "CreateArtifact",
        json!({ "workflow_run_backend_id": run_s, "workflow_job_run_backend_id": job_s,
                "name": "empty", "version": 7 }),
    )
    .await;
    assert_eq!(status, 200, "{created}");

    assert_eq!(
        server
            .artifacts(7)
            .expect("artifacts")
            .into_iter()
            .map(|artifact| artifact.name)
            .collect::<Vec<_>>(),
        vec!["informe final ñ.html"]
    );
    server.shutdown().await.expect("shutdown");
    std::fs::remove_dir_all(&root).expect("cleanup");
}

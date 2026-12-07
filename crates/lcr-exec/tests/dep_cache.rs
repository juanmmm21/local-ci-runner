//! Caché de dependencias en volúmenes con nombre (ADR 0011) contra Docker de verdad. Se lanza a
//! propósito: `cargo test -p lcr-exec --test dep_cache -- --ignored`.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use bollard::Docker;
use bollard::query_parameters::RemoveVolumeOptions;
use indexmap::IndexMap;
use lcr_exec::{
    ActionStore, CancelHandle, ContainerSpec, DepCacheKind, DependencyCache, Engine, JobConclusion,
    JobEnvironment, JobResult, LogEntry, RunInfo, UsageMarks, run_job,
};
use lcr_workflow::parse_workflow;
use serde_json::json;

const IMAGE: &str = "alpine:3";

const WRITE: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: |
          test "$HOME" = /root
          echo first > ~/.npm/seen
          mkdir -p ~/.cargo/registry/cache && echo crate > ~/.cargo/registry/cache/a.crate
          mkdir -p ~/.cargo/bin && echo tool > ~/.cargo/bin/tool
"#;

const READ: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: |
          test "$(cat ~/.npm/seen)" = first
          test "$(cat ~/.cargo/registry/cache/a.crate)" = crate
          # Solo se guardan cachés: lo instalado en `~/.cargo/bin` no pasa al job siguiente.
          test ! -e ~/.cargo/bin/tool
"#;

fn run_info(repo: &str) -> RunInfo {
    RunInfo {
        repository: repo.to_owned(),
        sha: "abc123".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        event_name: "push".to_owned(),
        event: json!({}),
        actor: "juanmmm21".to_owned(),
        workflow: "Deps".to_owned(),
        run_id: 1,
        run_number: 1,
        run_attempt: 1,
        head_ref: None,
        base_ref: None,
        server_url: "https://github.com".to_owned(),
    }
}

async fn run(engine: &Engine, yaml: &str, cache: &DependencyCache, name: &str) -> JobResult {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("lcr-test-deps-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let workflow = parse_workflow(yaml).unwrap();
    let mut job = JobEnvironment::new(
        &workflow,
        "build",
        None,
        &run_info(cache.repo()),
        &IndexMap::new(),
    )
    .unwrap();
    let owner = std::fs::metadata(&dir).unwrap();
    let mut spec = ContainerSpec::new(IMAGE, name, dir.clone());
    spec.workspace_owner = Some((owner.uid(), owner.gid()));
    spec.dependency_cache = Some(cache.clone());
    let actions = ActionStore::new(std::env::temp_dir().join("lcr-test-actions")).unwrap();
    // El mando se queda vivo hasta el final: soltarlo no debe contar como cancelar, pero así
    // no depende de ello.
    let (_handle, token) = CancelHandle::new();
    let result = run_job(engine, &spec, &actions, &mut job, token, |_| {})
        .await
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    result
}

#[tokio::test]
#[ignore = "needs Docker and pulls alpine:3"]
async fn dependency_caches_survive_between_jobs_of_the_same_repo() {
    let engine = Engine::connect().await.unwrap();
    engine.ensure_image(IMAGE).await.unwrap();
    let marks_dir = std::env::temp_dir().join(format!("lcr-test-marks-{}", std::process::id()));
    let marks = UsageMarks::new(marks_dir.clone());
    let pid = std::process::id();
    let cache = DependencyCache::new(&format!("lcr-test/deps-{pid}"))
        .unwrap()
        .with_marks(marks.clone());
    let other = DependencyCache::new(&format!("lcr-test/other-{pid}"))
        .unwrap()
        .with_marks(marks.clone());

    let first = run(&engine, WRITE, &cache, "write").await;
    assert_eq!(first.conclusion, JobConclusion::Success, "{first:#?}");
    let announced = first.messages.iter().any(|entry| {
        matches!(entry, LogEntry::Runner(text)
            if text.starts_with(&format!("dependency caches of {} in /root:", cache.repo())))
    });
    assert!(announced, "{:#?}", first.messages);
    for kind in DepCacheKind::ALL {
        assert!(marks.last_used(&cache.volume_name(kind)).is_some());
    }

    let second = run(&engine, READ, &cache, "read").await;
    assert_eq!(second.conclusion, JobConclusion::Success, "{second:#?}");
    // Otro repo no ve las cachés del primero.
    let isolated = run(&engine, READ, &other, "other").await;
    assert_eq!(isolated.conclusion, JobConclusion::Failure);

    let measured = engine.dependency_volumes(Some(&marks)).await;

    // La limpieza es global (borra los volúmenes de cualquier repo): aquí se borran a mano solo
    // los de la prueba, antes de comprobar nada, para no dejarlos ni tocar las cachés de verdad.
    let docker = Docker::connect_with_defaults().unwrap();
    for repo in [&cache, &other] {
        for kind in DepCacheKind::ALL {
            docker
                .remove_volume(
                    &repo.volume_name(kind),
                    Some(RemoveVolumeOptions { force: false }),
                )
                .await
                .unwrap();
        }
    }
    let measured = measured.unwrap();
    let npm = measured
        .iter()
        .find(|volume| volume.name == cache.volume_name(DepCacheKind::Npm))
        .expect("npm volume measured");
    assert!(npm.size_bytes > 0);
    assert!(!npm.in_use);
    assert!(npm.last_used > std::time::UNIX_EPOCH);
    std::fs::remove_dir_all(marks_dir).unwrap();
}

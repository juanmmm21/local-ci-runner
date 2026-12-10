//! Caché de verdad (ADR 0007): `actions/cache@v4` guarda en el servicio de resultados de `lcr`
//! en un job y lo restaura en el siguiente, y el token llega enmascarado a las acciones. Necesita
//! Docker y red: `cargo test -p lcr-exec --test cache -- --ignored`.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::os::unix::fs::MetadataExt;

use indexmap::IndexMap;
use lcr_exec::{
    ActionStore, ActionsRuntime, CancelToken, ContainerSpec, Engine, JobConclusion, JobEnvironment,
    JobResult, LogEntry, RunInfo, run_job,
};
use lcr_results::{JobGrant, ResultsServer};
use lcr_workflow::parse_workflow;
use serde_json::json;

const RUNNER_IMAGE: &str = "catthehacker/ubuntu:act-24.04";

const WORKFLOW: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - id: cache
        uses: actions/cache@v4
        with:
          path: deps
          key: deps-${{ hashFiles('lock.txt') }}
          restore-keys: |
            deps-
      - if: steps.cache.outputs.cache-hit != 'true'
        run: mkdir -p deps && echo "built for $(cat lock.txt)" > deps/marker
      - run: echo "marker=$(cat deps/marker) hit=${{ steps.cache.outputs.cache-hit }}"
      - uses: docker://alpine:3
        with:
          entrypoint: sh
          args: -c "echo token=$ACTIONS_RUNTIME_TOKEN"
"#;

fn run_info(run_id: u64) -> RunInfo {
    RunInfo {
        repository: format!("lcr-tests/cache-{}", std::process::id()),
        sha: "abc123".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        event_name: "push".to_owned(),
        event: json!({}),
        actor: "juanmmm21".to_owned(),
        workflow: "Cache".to_owned(),
        run_id,
        run_number: 1,
        run_attempt: 1,
        head_ref: None,
        base_ref: None,
        server_url: "https://github.com".to_owned(),
    }
}

async fn run(engine: &Engine, server: &ResultsServer, lock: &str, run_id: u64) -> JobResult {
    let host_dir =
        std::env::temp_dir().join(format!("lcr-test-cache-{}-{run_id}", std::process::id()));
    std::fs::create_dir_all(&host_dir).expect("workspace");
    std::fs::write(host_dir.join("lock.txt"), lock).expect("lock");
    let run = run_info(run_id);
    let workflow = parse_workflow(WORKFLOW).expect("workflow");
    let mut job =
        JobEnvironment::new(&workflow, "build", None, &run, &IndexMap::new()).expect("job");
    let access = server
        .grant(JobGrant {
            repository: run.repository.clone(),
            git_ref: run.git_ref.clone(),
            fallback_refs: Vec::new(),
            run_id,
        })
        .expect("grant");
    job.set_actions_runtime(Some(ActionsRuntime {
        results_url: access.results_url().to_owned(),
        token: access.token().to_owned(),
    }));
    let owner = std::fs::metadata(&host_dir).expect("metadata");
    let mut spec = ContainerSpec::new(RUNNER_IMAGE, "cache", host_dir.clone());
    spec.workspace_owner = Some((owner.uid(), owner.gid()));
    let actions =
        ActionStore::new(std::env::temp_dir().join("lcr-test-actions")).expect("action store");
    let result = run_job(
        engine,
        &spec,
        &actions,
        &mut job,
        CancelToken::never(),
        |_| {},
    )
    .await
    .expect("job ran");
    let token = access.token().to_owned();
    drop(access);
    std::fs::remove_dir_all(&host_dir).expect("cleanup");
    let everything = log_text(&result);
    assert!(
        !everything.contains(&token),
        "the runtime token leaked:\n{everything}"
    );
    result
}

fn log_text(result: &JobResult) -> String {
    result
        .steps
        .iter()
        .flat_map(|step| step.log.iter())
        .map(|entry| match entry {
            LogEntry::Output(line) => line.text.clone(),
            LogEntry::Annotation(annotation) => annotation.message.clone(),
            LogEntry::Runner(text) | LogEntry::Debug(text) | LogEntry::GroupStart(text) => {
                text.clone()
            }
            LogEntry::GroupEnd => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
#[ignore = "needs Docker and network"]
async fn actions_cache_saves_and_restores_through_the_results_service() {
    let engine = Engine::connect().await.expect("docker");
    engine.ensure_image(RUNNER_IMAGE).await.expect("image");
    engine.ensure_image("alpine:3").await.expect("image");
    let gateway = engine.job_network().await.expect("gateway");
    let root = std::env::temp_dir().join(format!("lcr-test-results-{}", std::process::id()));
    let server = ResultsServer::start(gateway.into(), 0..=0, &root)
        .await
        .expect("server");

    let first = run(&engine, &server, "v1", 1).await;
    let text = log_text(&first);
    assert_eq!(first.conclusion, JobConclusion::Success, "{text}");
    assert!(text.contains("marker=built for v1 hit="), "{text}");
    assert!(text.contains("Cache saved with key: deps-"), "{text}");
    // El token llega a las acciones de Docker, y al log solo enmascarado.
    assert!(text.contains("token=***"), "{text}");

    let second = run(&engine, &server, "v1", 2).await;
    let text = log_text(&second);
    assert!(text.contains("marker=built for v1 hit=true"), "{text}");

    // Otro lock: la clave cambia y casa por `restore-keys`, como en GitHub.
    let third = run(&engine, &server, "v2", 3).await;
    let text = log_text(&third);
    assert!(text.contains("Cache hit for restore-key: deps-"), "{text}");
    // Restaurar por prefijo no es un acierto: el paso que compila vuelve a correr.
    assert!(text.contains("marker=built for v2 hit=false"), "{text}");

    server.shutdown().await.expect("shutdown");
    std::fs::remove_dir_all(root).expect("cleanup");
}

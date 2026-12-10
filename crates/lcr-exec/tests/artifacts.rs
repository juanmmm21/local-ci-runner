//! Artefactos de verdad (ADR 0007): `upload-artifact@v7` sube en un job y `download-artifact@v8`
//! lo baja en otro de la misma ejecución, a través del servicio de resultados de `lcr`, con el
//! digest comprobado por la propia acción. Necesita Docker y red:
//! `cargo test -p lcr-exec --test artifacts -- --ignored`.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use indexmap::IndexMap;
use lcr_exec::{
    ActionStore, ActionsRuntime, CancelToken, ContainerSpec, Engine, JobConclusion, JobEnvironment,
    JobResult, LogEntry, RunInfo, run_job,
};
use lcr_results::{JobGrant, ResultsServer};
use lcr_workflow::parse_workflow;
use serde_json::json;

const RUNNER_IMAGE: &str = "catthehacker/ubuntu:act-24.04";
const RUN_ID: u64 = 4242;

const WORKFLOW: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p dist/sub
          echo "hello from build" > dist/a.txt
          echo "nested" > dist/sub/b.txt
          echo "<h1>report</h1>" > report.html
      - id: dist
        uses: actions/upload-artifact@v7
        with:
          name: dist
          path: dist
      - uses: actions/upload-artifact@v7
        with:
          path: report.html
          archive: false
      - run: echo "id=${{ steps.dist.outputs.artifact-id }} digest=${{ steps.dist.outputs.artifact-digest }}"
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v8
        with:
          name: dist
          path: out
      - uses: actions/download-artifact@v8
        with:
          path: all
      - run: |
          echo "a=$(cat out/a.txt) b=$(cat out/sub/b.txt)"
          echo "all=$(ls all | sort | tr '\n' ' ')"
          echo "raw=$(cat all/report.html/report.html)"
      - id: again
        continue-on-error: true
        uses: actions/upload-artifact@v7
        with:
          name: dist
          path: out
      - uses: actions/upload-artifact@v7
        with:
          name: dist
          path: out/sub
          overwrite: true
"#;

fn run_info() -> RunInfo {
    RunInfo {
        repository: format!("lcr-tests/artifacts-{}", std::process::id()),
        sha: "abc123".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        event_name: "push".to_owned(),
        event: json!({}),
        actor: "juanmmm21".to_owned(),
        workflow: "Artifacts".to_owned(),
        run_id: RUN_ID,
        run_number: 1,
        run_attempt: 1,
        head_ref: None,
        base_ref: None,
        server_url: "https://github.com".to_owned(),
    }
}

async fn run(engine: &Engine, server: &ResultsServer, job_id: &str, host_dir: &Path) -> JobResult {
    std::fs::create_dir_all(host_dir).expect("workspace");
    let run = run_info();
    let workflow = parse_workflow(WORKFLOW).expect("workflow");
    let mut job =
        JobEnvironment::new(&workflow, job_id, None, &run, &IndexMap::new()).expect("job");
    let access = server
        .grant(JobGrant {
            repository: run.repository.clone(),
            git_ref: run.git_ref.clone(),
            fallback_refs: Vec::new(),
            run_id: run.run_id,
        })
        .expect("grant");
    job.set_actions_runtime(Some(ActionsRuntime {
        results_url: access.results_url().to_owned(),
        token: access.token().to_owned(),
    }));
    let owner = std::fs::metadata(host_dir).expect("metadata");
    let mut spec = ContainerSpec::new(RUNNER_IMAGE, job_id, host_dir.to_path_buf());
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
    drop(access);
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
async fn artifacts_travel_between_the_jobs_of_a_run() {
    let engine = Engine::connect().await.expect("docker");
    engine.ensure_image(RUNNER_IMAGE).await.expect("image");
    let gateway = engine.job_network().await.expect("gateway");
    let base = std::env::temp_dir().join(format!("lcr-test-artifacts-{}", std::process::id()));
    let server = ResultsServer::start(gateway.into(), 0..=0, &base.join("results"))
        .await
        .expect("server");

    let build = run(&engine, &server, "build", &base.join("build")).await;
    let text = log_text(&build);
    assert_eq!(build.conclusion, JobConclusion::Success, "{text}");
    assert!(text.contains("id=1 digest="), "{text}");

    let test = run(&engine, &server, "test", &base.join("test")).await;
    let text = log_text(&test);
    assert_eq!(test.conclusion, JobConclusion::Success, "{text}");
    assert!(text.contains("a=hello from build b=nested"), "{text}");
    // Sin `name`, una carpeta por artefacto; el que se subió sin zip llega tal cual.
    assert!(text.contains("all=dist report.html "), "{text}");
    assert!(text.contains("raw=<h1>report</h1>"), "{text}");
    // El mismo nombre otra vez falla como en GitHub; con `overwrite` sustituye al anterior.
    assert!(text.contains("already exists"), "{text}");
    let artifacts = server.artifacts(RUN_ID).expect("artifacts");
    let names: Vec<(i64, &str)> = artifacts
        .iter()
        .map(|artifact| (artifact.id, artifact.name.as_str()))
        .collect();
    assert_eq!(names, vec![(2, "report.html"), (3, "dist")]);

    server.shutdown().await.expect("shutdown");
    std::fs::remove_dir_all(&base).expect("cleanup");
}

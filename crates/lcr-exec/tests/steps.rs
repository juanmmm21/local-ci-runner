//! Pasos `run` de verdad dentro de un contenedor. Se lanzan a propósito:
//! `cargo test -p lcr-exec -- --ignored` (usa `alpine:3`, que no trae bash: así se prueba también
//! la caída a `sh` del shell por defecto).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::PathBuf;

use indexmap::IndexMap;
use lcr_exec::{
    ContainerSpec, Engine, JobEnvironment, OutputStream, RunInfo, StepsState, prepare_job_files,
    run_step,
};
use lcr_workflow::expr::JobStatus;
use lcr_workflow::parse_workflow;
use serde_json::json;

const TEST_IMAGE: &str = "alpine:3";

const WORKFLOW: &str = r#"
name: Steps
on: push
env:
  GREETING: hello
jobs:
  build:
    runs-on: ubuntu-latest
    env:
      TARGET: ${{ github.repository }}
    steps:
      - run: |
          echo "$GREETING $TARGET from $GITHUB_REF_NAME"
          echo "to stderr" >&2
          pwd
      - run: printf '%s\n' "${{ env.GREETING }}" > out.txt && cat out.txt
        working-directory: sub
      - run: |
          false
          echo "not reached"
      - run: echo nope
        working-directory: missing
      - run: cat "$GITHUB_EVENT_PATH"
        shell: sh
"#;

fn run_info() -> RunInfo {
    RunInfo {
        repository: "juanmmm21/local-ci-runner".to_owned(),
        sha: "abc123".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        event_name: "push".to_owned(),
        event: json!({"head_commit": {"message": "test"}}),
        actor: "juanmmm21".to_owned(),
        workflow: "Steps".to_owned(),
        run_id: 1,
        run_number: 1,
        run_attempt: 1,
        head_ref: None,
        base_ref: None,
        server_url: "https://github.com".to_owned(),
    }
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn run_steps_execute_with_shell_env_and_working_directory() {
    let engine = Engine::connect().await.expect("docker");
    engine.ensure_image(TEST_IMAGE).await.expect("image");
    let host_dir: PathBuf =
        std::env::temp_dir().join(format!("lcr-test-steps-{}", std::process::id()));
    std::fs::create_dir_all(host_dir.join("sub")).expect("workspace");

    let workflow = parse_workflow(WORKFLOW).expect("workflow");
    let job =
        JobEnvironment::new(&workflow, "build", None, &run_info(), &IndexMap::new()).expect("job");
    let container = engine
        .start(&ContainerSpec::new(TEST_IMAGE, "steps", host_dir.clone()))
        .await
        .expect("container");
    prepare_job_files(&container, job.run())
        .await
        .expect("event");

    let mut results = Vec::new();
    for index in 0..job.steps().len() {
        let step = job
            .prepare_step(index, &StepsState::default(), JobStatus::Success)
            .expect("prepared");
        let mut streamed = 0;
        let run = run_step(&container, &step, |_| streamed += 1)
            .await
            .expect("step ran");
        assert_eq!(streamed, run.log.len());
        results.push(run);
    }
    container.remove().await.expect("remove");

    let texts = |index: usize| -> Vec<(OutputStream, String)> {
        results[index]
            .log
            .iter()
            .map(|line| (line.stream, line.text.clone()))
            .collect()
    };
    // stdout y stderr son tuberías distintas: el orden solo se garantiza dentro de cada una.
    let stream = |index: usize, wanted: OutputStream| -> Vec<String> {
        texts(index)
            .into_iter()
            .filter(|(stream, _)| *stream == wanted)
            .map(|(_, text)| text)
            .collect()
    };
    assert_eq!(results[0].exit_code, 0);
    assert_eq!(
        stream(0, OutputStream::Stdout),
        [
            "hello juanmmm21/local-ci-runner from main",
            "/github/workspace"
        ]
    );
    assert_eq!(stream(0, OutputStream::Stderr), ["to stderr"]);
    assert_eq!(results[1].exit_code, 0);
    assert_eq!(texts(1), [(OutputStream::Stdout, "hello".to_owned())]);
    // El fichero lo escribió el paso en el workspace montado: se ve desde el host.
    assert_eq!(
        std::fs::read_to_string(host_dir.join("sub/out.txt")).expect("out.txt"),
        "hello\n"
    );
    // `-e`: el script se corta en el primer fallo.
    assert_eq!(results[2].exit_code, 1);
    assert!(texts(2).is_empty());
    assert_eq!(results[3].exit_code, 1);
    assert!(texts(3)[0].1.contains("/github/workspace/missing"));
    assert_eq!(results[4].exit_code, 0);
    assert!(
        texts(4)
            .iter()
            .any(|(_, text)| text.contains("\"message\": \"test\""))
    );
    // Los scripts van al contenedor, no al checkout.
    let mut entries: Vec<String> = std::fs::read_dir(&host_dir)
        .expect("read workspace")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort();
    assert_eq!(entries, ["sub"]);
    let _ = std::fs::remove_dir_all(&host_dir);
}

#[tokio::test]
#[ignore = "needs Docker and downloads catthehacker/ubuntu:act-24.04 (~570 MB) the first time"]
async fn real_runner_image_runs_bash_python_and_pipefail() {
    const IMAGE: &str = "catthehacker/ubuntu:act-24.04";
    let yaml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo "$BASH_VERSION" | cut -d. -f1
      - run: false | true
        shell: bash
      - run: false | true
      - run: print(2 + 3)
        shell: python
"#;
    let engine = Engine::connect().await.expect("docker");
    engine.ensure_image(IMAGE).await.expect("image");
    let host_dir: PathBuf =
        std::env::temp_dir().join(format!("lcr-test-real-{}", std::process::id()));
    std::fs::create_dir_all(&host_dir).expect("workspace");
    let workflow = parse_workflow(yaml).expect("workflow");
    let job =
        JobEnvironment::new(&workflow, "build", None, &run_info(), &IndexMap::new()).expect("job");
    let container = engine
        .start(&ContainerSpec::new(IMAGE, "real-image", host_dir.clone()))
        .await
        .expect("container");
    let mut results = Vec::new();
    for index in 0..job.steps().len() {
        let step = job
            .prepare_step(index, &StepsState::default(), JobStatus::Success)
            .expect("prepared");
        results.push(run_step(&container, &step, |_| {}).await.expect("step ran"));
    }
    container.remove().await.expect("remove");
    let _ = std::fs::remove_dir_all(&host_dir);

    // Sin `shell` corre bash de verdad (la imagen lo trae), sin `pipefail`.
    assert_eq!(results[0].exit_code, 0);
    assert_eq!(results[0].log[0].text, "5");
    // `shell: bash` añade `pipefail`; el de por defecto no.
    assert_ne!(results[1].exit_code, 0);
    assert_eq!(results[2].exit_code, 0);
    assert_eq!(results[3].exit_code, 0);
    assert_eq!(results[3].log[0].text, "5");
}

//! Pasos `run` de verdad dentro de un contenedor. Se lanzan a propósito:
//! `cargo test -p lcr-exec -- --ignored` (usa `alpine:3`, que no trae bash: así se prueba también
//! la caída a `sh` del shell por defecto).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::PathBuf;

use indexmap::IndexMap;
use lcr_exec::{
    AnnotationLevel, ContainerSpec, Engine, JobEnvironment, LogEntry, Masker, OutputStream,
    RunInfo, StepConclusion, StepRecord, StepRun, StepsState, prepare_job_files, run_step,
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

/// Las líneas de salida normal del log, sin grupos ni anotaciones.
fn output_lines(run: &StepRun) -> Vec<(OutputStream, String)> {
    run.log
        .iter()
        .filter_map(|entry| match entry {
            LogEntry::Output(line) => Some((line.stream, line.text.clone())),
            _ => None,
        })
        .collect()
}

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
        let run = run_step(&container, &step, &mut Masker::default(), |_| streamed += 1)
            .await
            .expect("step ran");
        assert_eq!(streamed, run.log.len());
        results.push(run);
    }
    container.remove().await.expect("remove");

    let texts = |index: usize| output_lines(&results[index]);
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
    let missing: Vec<_> = results[3].annotations().collect();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].level, AnnotationLevel::Error);
    assert!(missing[0].message.contains("/github/workspace/missing"));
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
        results.push(
            run_step(&container, &step, &mut Masker::default(), |_| {})
                .await
                .expect("step ran"),
        );
    }
    container.remove().await.expect("remove");
    let _ = std::fs::remove_dir_all(&host_dir);

    // Sin `shell` corre bash de verdad (la imagen lo trae), sin `pipefail`.
    assert_eq!(results[0].exit_code, 0);
    assert_eq!(output_lines(&results[0])[0].1, "5");
    // `shell: bash` añade `pipefail`; el de por defecto no.
    assert_ne!(results[1].exit_code, 0);
    assert_eq!(results[2].exit_code, 0);
    assert_eq!(results[3].exit_code, 0);
    assert_eq!(output_lines(&results[3])[0].1, "5");
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn file_and_workflow_commands_flow_between_steps() {
    let yaml = r##"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - id: setter
        run: |
          echo "FROM_ENV=first" >> "$GITHUB_ENV"
          { echo 'MULTI<<EOF'; echo 'a'; echo 'b'; echo 'EOF'; } >> "$GITHUB_ENV"
          echo "version=1.2.3" >> "$GITHUB_OUTPUT"
          mkdir -p /opt/mytool/bin
          printf '#!/bin/sh\necho tool-ok\n' > /opt/mytool/bin/mytool
          chmod +x /opt/mytool/bin/mytool
          echo /opt/mytool/bin >> "$GITHUB_PATH"
          echo "# Summary with s3cr3t" >> "$GITHUB_STEP_SUMMARY"
          echo "::add-mask::s3cr3t"
          echo "the secret is s3cr3t"
          echo "::group::Details"
          echo "::warning file=src/main.rs,line=3::careful"
          echo "::endgroup::"
      - run: |
          echo "$FROM_ENV|$MULTI"
          mytool
          echo "s3cr3t again" >&2
          echo "${{ steps.setter.outputs.version }}"
      - run: echo "not a valid line" >> "$GITHUB_ENV"
"##;
    let engine = Engine::connect().await.expect("docker");
    engine.ensure_image(TEST_IMAGE).await.expect("image");
    let host_dir: PathBuf =
        std::env::temp_dir().join(format!("lcr-test-commands-{}", std::process::id()));
    std::fs::create_dir_all(&host_dir).expect("workspace");
    let workflow = parse_workflow(yaml).expect("workflow");
    let mut job =
        JobEnvironment::new(&workflow, "build", None, &run_info(), &IndexMap::new()).expect("job");
    let container = engine
        .start(&ContainerSpec::new(
            TEST_IMAGE,
            "commands",
            host_dir.clone(),
        ))
        .await
        .expect("container");
    job.set_image_path(container.default_path().await.expect("path"));

    let mut masker = Masker::default();
    let mut steps = StepsState::default();
    let mut results = Vec::new();
    for index in 0..job.steps().len() {
        let step = job
            .prepare_step(index, &steps, JobStatus::Success)
            .expect("prepared");
        let run = run_step(&container, &step, &mut masker, |_| {})
            .await
            .expect("step ran");
        job.apply_file_commands(&run.commands);
        if let Some(id) = &job.steps()[index].id {
            let conclusion = if run.succeeded() {
                StepConclusion::Success
            } else {
                StepConclusion::Failure
            };
            steps.record(
                id.clone(),
                StepRecord {
                    outcome: conclusion,
                    conclusion,
                    outputs: run.commands.outputs.clone(),
                },
            );
        }
        results.push(run);
    }
    container.remove().await.expect("remove");
    let _ = std::fs::remove_dir_all(&host_dir);

    let first = &results[0];
    assert!(first.succeeded(), "{first:?}");
    assert_eq!(first.commands.outputs["version"], "1.2.3");
    assert_eq!(
        first.commands.summary.as_deref(),
        Some("# Summary with ***\n")
    );
    assert_eq!(
        first.log,
        [
            LogEntry::Output(lcr_exec::OutputLine {
                stream: OutputStream::Stdout,
                text: "the secret is ***".to_owned(),
            }),
            LogEntry::GroupStart("Details".to_owned()),
            LogEntry::Annotation(lcr_exec::Annotation {
                level: AnnotationLevel::Warning,
                message: "careful".to_owned(),
                title: None,
                file: Some("src/main.rs".to_owned()),
                line: Some(3),
                end_line: None,
                column: None,
                end_column: None,
            }),
            LogEntry::GroupEnd,
        ]
    );

    let second = &results[1];
    assert!(second.succeeded(), "{second:?}");
    let stdout: Vec<String> = output_lines(second)
        .into_iter()
        .filter(|(stream, _)| *stream == OutputStream::Stdout)
        .map(|(_, text)| text)
        .collect();
    assert_eq!(stdout, ["first|a", "b", "tool-ok", "1.2.3"]);
    assert_eq!(
        output_lines(second)
            .into_iter()
            .filter(|(stream, _)| *stream == OutputStream::Stderr)
            .map(|(_, text)| text)
            .collect::<Vec<_>>(),
        ["*** again"]
    );

    // El proceso acaba bien, pero el `GITHUB_ENV` mal escrito hace fallar el paso.
    let third = &results[2];
    assert_eq!(third.exit_code, 0);
    assert!(third.command_failed);
    assert!(!third.succeeded());
    assert!(third.annotations().any(|annotation| {
        annotation.level == AnnotationLevel::Error && annotation.message.contains("GITHUB_ENV")
    }));
}

//! El bucle del job contra Docker de verdad: `if:`, `continue-on-error`, `timeout-minutes` de
//! paso y de job, cancelación y `outputs`. Se lanzan a propósito:
//! `cargo test -p lcr-exec --test job -- --ignored`.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use lcr_exec::{
    ActionStore, CancelHandle, CancelToken, ContainerSpec, Engine, JobConclusion, JobEnvironment,
    JobEvent, JobResult, LogEntry, RunInfo, StepConclusion, run_job,
};
use lcr_workflow::parse_workflow;
use serde_json::json;

const TEST_IMAGE: &str = "alpine:3";
/// La imagen de verdad de los jobs, con `node`: hace falta para las acciones de JavaScript.
const RUNNER_IMAGE: &str = "catthehacker/ubuntu:act-24.04";

fn run_info() -> RunInfo {
    RunInfo {
        repository: "juanmmm21/local-ci-runner".to_owned(),
        sha: "abc123".to_owned(),
        git_ref: "refs/heads/main".to_owned(),
        event_name: "push".to_owned(),
        event: json!({}),
        actor: "juanmmm21".to_owned(),
        workflow: "Job".to_owned(),
        run_id: 1,
        run_number: 1,
        run_attempt: 1,
        head_ref: None,
        base_ref: None,
        server_url: "https://github.com".to_owned(),
    }
}

/// Ejecuta el job `build` del workflow y comprueba que el log en directo coincide con el final.
async fn run(yaml: &str, name: &str, cancel: CancelToken) -> JobResult {
    run_on(TEST_IMAGE, yaml, name, cancel).await
}

async fn run_on(image: &str, yaml: &str, name: &str, cancel: CancelToken) -> JobResult {
    run_with_files(image, yaml, name, &[], cancel).await
}

/// Como [`run_on`], con ficheros puestos en el workspace antes de empezar (ruta relativa →
/// contenido). Escribirlos desde un paso no vale para las acciones: el paso evaluaría sus
/// `${{ }}` al escribirlas.
async fn run_with_files(
    image: &str,
    yaml: &str,
    name: &str,
    files: &[(&str, &str)],
    cancel: CancelToken,
) -> JobResult {
    let engine = Engine::connect().await.expect("docker");
    engine.ensure_image(image).await.expect("image");
    let host_dir: PathBuf =
        std::env::temp_dir().join(format!("lcr-test-job-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&host_dir).expect("workspace");
    for (path, contents) in files {
        let path = host_dir.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("action dir");
        std::fs::write(path, contents).expect("action file");
    }
    let workflow = parse_workflow(yaml).expect("workflow");
    let mut job =
        JobEnvironment::new(&workflow, "build", None, &run_info(), &IndexMap::new()).expect("job");
    let owner = std::fs::metadata(&host_dir).expect("metadata");
    let mut spec = ContainerSpec::new(image, name, host_dir.clone());
    spec.workspace_owner = Some((owner.uid(), owner.gid()));
    let mut live_entries = 0usize;
    let mut finished = 0usize;
    // Caché compartida por todos los tests: cada acción se baja una sola vez.
    let actions =
        ActionStore::new(std::env::temp_dir().join("lcr-test-actions")).expect("action store");
    let result = run_job(
        &engine,
        &spec,
        &actions,
        &mut job,
        cancel,
        |event| match event {
            JobEvent::StepLog { .. } => live_entries += 1,
            JobEvent::StepFinished(_) => finished += 1,
            JobEvent::StepStarted { .. } | JobEvent::JobLog(_) => {}
        },
    )
    .await
    .expect("job ran");
    // Lo que crean los pasos es de root dentro del contenedor; sin devolverlo, esto fallaría.
    std::fs::remove_dir_all(&host_dir).expect("cleanup");
    let logged: usize = result.steps.iter().map(|step| step.log.len()).sum();
    assert_eq!(live_entries, logged);
    assert_eq!(finished, result.steps.len());
    result
}

fn texts(result: &JobResult, index: usize) -> Vec<String> {
    result.steps[index]
        .log
        .iter()
        .map(|entry| match entry {
            LogEntry::Output(line) => line.text.clone(),
            LogEntry::Annotation(annotation) => annotation.message.clone(),
            LogEntry::Runner(text) | LogEntry::Debug(text) | LogEntry::GroupStart(text) => {
                text.clone()
            }
            LogEntry::GroupEnd => String::new(),
        })
        .collect()
}

fn outcomes(result: &JobResult) -> Vec<(StepConclusion, StepConclusion)> {
    result
        .steps
        .iter()
        .map(|step| (step.outcome, step.conclusion))
        .collect()
}

const CONDITIONS: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    outputs:
      version: ${{ steps.meta.outputs.version }}
      tolerated: ${{ steps.flaky.outcome }}/${{ steps.flaky.conclusion }}
    steps:
      - id: meta
        run: |
          echo "version=1.2.3" >> "$GITHUB_OUTPUT"
          echo "STAGE=built" >> "$GITHUB_ENV"
          mkdir -p build && echo artifact > build/out.txt
      - id: flaky
        continue-on-error: true
        run: exit 3
      - if: failure()
        run: echo "not while everything counts as success"
      - name: Use ${{ steps.meta.outputs.version }}
        run: |
          echo "stage $STAGE"
          exit 1
      - if: success()
        run: echo "skipped after a failure"
      - if: always()
        run: echo "cleanup with $STAGE"
      - if: always()
        uses: actions/checkout@v4
      - if: failure() && steps.flaky.outcome == 'failure'
        run: echo "failure seen"
"#;

#[tokio::test]
#[ignore = "needs Docker"]
async fn conditions_continue_on_error_and_outputs() {
    let result = run(CONDITIONS, "conditions", CancelToken::never()).await;
    use StepConclusion::{Failure, Skipped, Success};
    assert_eq!(
        outcomes(&result),
        [
            (Success, Success),
            (Failure, Success),
            (Skipped, Skipped),
            (Failure, Failure),
            (Skipped, Skipped),
            (Success, Success),
            (Failure, Failure),
            (Success, Success),
        ]
    );
    assert_eq!(result.conclusion, JobConclusion::Failure);
    assert_eq!(result.steps[1].exit_code, Some(3));
    assert_eq!(result.steps[3].name, "Use 1.2.3");
    assert_eq!(
        texts(&result, 3),
        ["stage built", "process completed with exit code 1"]
    );
    assert_eq!(texts(&result, 5), ["cleanup with built"]);
    assert_eq!(result.outputs["version"], "1.2.3");
    assert_eq!(result.outputs["tolerated"], "failure/success");
    let unsupported: Vec<_> = result.unsupported().map(|(step, _)| step.index).collect();
    assert_eq!(unsupported, [6]);
    assert!(texts(&result, 6)[0].starts_with("not supported: jobs.build.steps[6].uses"));
    assert!(texts(&result, 6)[0].contains("is a JavaScript action (node"));
    assert!(texts(&result, 6)[0].contains("the job image has no `node`"));
    assert!(result.messages.iter().any(|entry| matches!(
        entry,
        LogEntry::Runner(text) if text.contains("action `actions/checkout@v4`")
    )));
}

const ACTIONS: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: |
          mkdir -p .github/actions/hello
          printf 'name: hello\nruns:\n  using: composite\n  steps:\n    - run: echo hi\n      shell: sh\n' > .github/actions/hello/action.yml
      - continue-on-error: true
        uses: ./.github/actions/hello
      - continue-on-error: true
        uses: ./.github/actions/missing
      - uses: docker://alpine:3
"#;

/// Las acciones locales se leen al llegar a su paso: aquí las crea el paso anterior.
#[tokio::test]
#[ignore = "needs Docker"]
async fn local_actions_are_read_when_their_step_runs() {
    let result = run(ACTIONS, "actions", CancelToken::never()).await;
    use StepConclusion::{Failure, Success};
    assert_eq!(
        outcomes(&result),
        [
            (Success, Success),
            (Success, Success),
            (Failure, Success),
            (Failure, Failure),
        ]
    );
    assert_eq!(texts(&result, 1), ["Run echo hi", "", "hi"]);
    assert_eq!(result.steps[1].unsupported, None);
    assert_eq!(result.steps[2].unsupported, None);
    assert!(texts(&result, 2)[0].contains("can't find `action.yml`"));
    assert!(texts(&result, 3)[0].contains("`docker://alpine:3` is a Docker container action"));
}

const GREET_ACTION: &str = r#"
inputs:
  who:
    required: true
  punctuation:
    default: "!"
outputs:
  greeting:
    value: ${{ steps.say.outputs.text }}
runs:
  using: composite
  steps:
    - id: say
      shell: sh
      run: |
        echo "text=hello ${{ inputs.who }}${{ inputs.punctuation }}" >> "$GITHUB_OUTPUT"
        echo "GREETED=${{ inputs.who }}" >> "$GITHUB_ENV"
        echo "from $GITHUB_ACTION_PATH with '$OUTER_ENV'"
    - shell: sh
      run: echo "${{ github.action_path }} ${{ steps.say.outputs.text }} $GREETED"
"#;

const OUTER_ACTION: &str = r#"
inputs:
  fail:
    default: "false"
outputs:
  inner:
    value: ${{ steps.nested.outputs.greeting }}
runs:
  using: composite
  steps:
    - id: nested
      uses: ./.github/actions/greet
      with:
        who: nested
    - continue-on-error: true
      shell: sh
      run: exit 7
    - shell: sh
      run: test "${{ inputs.fail }}" != true
    - shell: sh
      run: echo "this only runs if the action is going well"
    - if: failure()
      shell: sh
      run: echo "the action failed, cleaning up"
"#;

const SLOW_ACTION: &str = r#"
runs:
  using: composite
  steps:
    - shell: sh
      run: sleep 30
    - if: always()
      shell: sh
      run: echo "not after the step timed out"
"#;

const COMPOSITE: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - id: greet
        uses: ./.github/actions/greet
        with:
          who: juan
        env:
          OUTER_ENV: from-the-step
      - run: echo "said '${{ steps.greet.outputs.greeting }}', GREETED=$GREETED"
      - id: outer
        uses: ./.github/actions/outer
      - id: failing
        continue-on-error: true
        uses: ./.github/actions/outer
        with:
          fail: "true"
      - run: echo "outer gave '${{ steps.outer.outputs.inner }}', failing was ${{ steps.failing.outcome }}/${{ steps.failing.conclusion }}"
      - name: Too slow
        timeout-minutes: 0.05
        uses: ./.github/actions/slow
"#;

/// Acciones compuestas locales: entradas con `default`, salidas que salen de sus pasos,
/// `GITHUB_ENV` que llega a los pasos de fuera, el `env` del paso que la usa, una compuesta
/// dentro de otra, `continue-on-error` y `failure()` dentro (que mira el estado de la acción) y
/// el `timeout-minutes` del paso que la usa cortando sus pasos.
#[tokio::test]
#[ignore = "needs Docker"]
async fn composite_actions_run_their_steps_in_order() {
    let started = Instant::now();
    let result = run_with_files(
        TEST_IMAGE,
        COMPOSITE,
        "composite",
        &[
            (".github/actions/greet/action.yml", GREET_ACTION),
            (".github/actions/outer/action.yml", OUTER_ACTION),
            (".github/actions/slow/action.yml", SLOW_ACTION),
        ],
        CancelToken::never(),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(25));
    use StepConclusion::{Failure, Success};
    assert_eq!(
        outcomes(&result),
        [
            (Success, Success),
            (Success, Success),
            (Success, Success),
            (Failure, Success),
            (Success, Success),
            (Failure, Failure),
        ]
    );
    let greet = texts(&result, 0);
    assert!(
        greet.contains(
            &"from /github/workspace/.github/actions/greet with 'from-the-step'".to_owned()
        )
    );
    assert!(
        greet.contains(&"/github/workspace/.github/actions/greet hello juan! juan".to_owned()),
        "{greet:?}"
    );
    assert_eq!(texts(&result, 1), ["said 'hello juan!', GREETED=juan"]);
    let failing = texts(&result, 3);
    assert!(failing.contains(&"the action failed, cleaning up".to_owned()));
    assert!(!failing.contains(&"this only runs if the action is going well".to_owned()));
    assert!(texts(&result, 2).contains(&"this only runs if the action is going well".to_owned()));
    assert_eq!(
        texts(&result, 4),
        ["outer gave 'hello nested!', failing was failure/success"]
    );
    let slow = texts(&result, 5);
    assert!(
        slow.iter()
            .any(|line| line.contains("the step has timed out")),
        "{slow:?}"
    );
    assert!(!slow.contains(&"not after the step timed out".to_owned()));
    assert_eq!(result.conclusion, JobConclusion::Failure);
}

/// Una compuesta local con `actions/checkout` dentro: la acción remota se baja al llegar al
/// paso, se copia al contenedor (que ya está en marcha) y su `post` corre al final del job como
/// paso propio.
#[tokio::test]
#[ignore = "needs Docker, network access to GitHub and catthehacker/ubuntu:act-24.04"]
async fn remote_actions_inside_a_local_composite_are_fetched_when_reached() {
    let wrapper = r#"
runs:
  using: composite
  steps:
    - uses: actions/checkout@v4
      with:
        repository: juanmmm21/local-ci-runner
        path: lcr
"#;
    let yaml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: ./.github/actions/wrapper
"#;
    let result = run_with_files(
        RUNNER_IMAGE,
        yaml,
        "composite-checkout",
        &[(".github/actions/wrapper/action.yml", wrapper)],
        CancelToken::never(),
    )
    .await;
    use StepConclusion::Failure;
    assert_eq!(outcomes(&result)[0], (Failure, Failure));
    let wrapper = texts(&result, 0);
    assert!(wrapper.contains(&"Input required and not supplied: token".to_owned()));
    assert_eq!(result.steps.len(), 2);
    assert_eq!(result.steps[1].name, "Post Run actions/checkout@v4");
    assert_eq!(result.steps[1].phase, lcr_exec::StepPhase::Post);
    assert!(
        result
            .messages
            .iter()
            .any(|entry| matches!(entry, LogEntry::Runner(text) if text.contains("action `actions/checkout@v4`")))
    );
}

/// `dtolnay/rust-toolchain`, la compuesta remota que más usan los workflows de Juan: instala
/// rustup y el toolchain con sus propios pasos, deja `cargo` en el `PATH` de los siguientes por
/// `GITHUB_PATH` y da sus salidas.
#[tokio::test]
#[ignore = "needs Docker, network access and catthehacker/ubuntu:act-24.04; downloads a Rust toolchain"]
async fn real_rust_toolchain_composite_installs_rust() {
    let yaml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - id: rust
        uses: dtolnay/rust-toolchain@stable
        with:
          components: rustfmt
      - run: |
          echo "toolchain ${{ steps.rust.outputs.name }} key ${{ steps.rust.outputs.cachekey }}"
          cargo --version
          cargo fmt --version
"#;
    let result = run_on(RUNNER_IMAGE, yaml, "rust-toolchain", CancelToken::never()).await;
    use StepConclusion::Success;
    assert_eq!(
        outcomes(&result),
        [(Success, Success), (Success, Success)],
        "{:?}",
        texts(&result, 0)
    );
    let used = texts(&result, 1);
    assert!(used[0].starts_with("toolchain stable key 20"), "{used:?}");
    assert!(used.iter().any(|line| line.starts_with("cargo 1.")));
    assert!(used.iter().any(|line| line.starts_with("rustfmt ")));
}

/// Una acción remota que no existe hace fallar el job antes de arrancar nada.
#[tokio::test]
#[ignore = "needs Docker and network access to GitHub"]
async fn a_missing_remote_action_fails_the_job_setup() {
    let yaml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo never
      - uses: juanmmm21/this-repo-does-not-exist-lcr@v1
"#;
    let result = run(yaml, "missing-action", CancelToken::never()).await;
    assert_eq!(result.conclusion, JobConclusion::Failure);
    assert!(result.steps.is_empty());
    let annotation = result.annotations().next().expect("setup error");
    assert!(
        annotation
            .message
            .starts_with("jobs.build.steps[1].uses: unable to resolve action")
    );
}

const JAVASCRIPT: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - name: Write the action
        run: |
          mkdir -p .github/actions/js
          cat > .github/actions/js/action.yml <<'EOF'
          name: js
          inputs:
            who:
              required: true
            greeting:
              default: hello ${{ github.actor }}
          outputs:
            said: {}
          runs:
            using: node20
            main: main.js
            post: post.js
            post-if: always()
          EOF
          cat > .github/actions/js/main.js <<'EOF'
          const fs = require('fs');
          const said = `${process.env.INPUT_GREETING}, ${process.env['INPUT_WHO']}`;
          console.log(said);
          console.log(`::add-mask::${process.env.INPUT_WHO}`);
          console.log(`from ${process.env.GITHUB_ACTION_PATH} as ${process.env.GITHUB_ACTION}`);
          fs.appendFileSync(process.env.GITHUB_OUTPUT, `said=${said}\n`);
          fs.appendFileSync(process.env.GITHUB_STATE, `started=${Date.now() > 0}\n`);
          EOF
          cat > .github/actions/js/post.js <<'EOF'
          console.log(`post sees started=${process.env.STATE_started}`);
          process.exit(process.env.STATE_started === 'true' ? 0 : 1);
          EOF
      - id: greet
        uses: ./.github/actions/js
        with:
          who: secret-name
      - run: echo "the action said ${{ steps.greet.outputs.said }}"
      - run: exit 1
"#;

/// Una acción de JavaScript local: entradas con su `default` evaluado, salidas, máscaras, estado
/// que pasa al `post`, y el `post` corriendo al final aunque el job haya fallado.
#[tokio::test]
#[ignore = "needs Docker and downloads catthehacker/ubuntu:act-24.04 (~570 MB) the first time"]
async fn javascript_actions_run_with_inputs_outputs_and_post() {
    let result = run_on(RUNNER_IMAGE, JAVASCRIPT, "javascript", CancelToken::never()).await;
    use StepConclusion::{Failure, Success};
    assert_eq!(
        outcomes(&result),
        [
            (Success, Success),
            (Success, Success),
            (Success, Success),
            (Failure, Failure),
            (Success, Success),
        ]
    );
    let main = texts(&result, 1);
    // La máscara vale desde que se pide, no hacia atrás.
    assert_eq!(main[0], "hello juanmmm21, secret-name");
    assert_eq!(
        main[1],
        "from /github/workspace/.github/actions/js as greet"
    );
    assert_eq!(texts(&result, 2), ["the action said hello juanmmm21, ***"]);
    assert_eq!(result.steps[4].name, "Post Run ./.github/actions/js");
    assert_eq!(result.steps[4].phase, lcr_exec::StepPhase::Post);
    assert_eq!(texts(&result, 4), ["post sees started=true"]);
    assert_eq!(result.conclusion, JobConclusion::Failure);
}

/// `actions/checkout` de verdad, con el `node` de la imagen, su `post` y el código de la acción
/// de solo lectura. Sin la GitHub App (Fase 5) no hay `GITHUB_TOKEN`: el `default` de `token`
/// queda vacío y checkout falla diciéndolo, igual que haría en GitHub sin token.
#[tokio::test]
#[ignore = "needs Docker, network access to GitHub and catthehacker/ubuntu:act-24.04"]
async fn real_checkout_action_runs_and_asks_for_a_token() {
    let yaml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          repository: juanmmm21/local-ci-runner
          path: lcr
      - if: always()
        run: |
          if touch /github/actions/actions/checkout/*/action.yml 2>/dev/null; then exit 1; fi
          echo "action code is read-only"
"#;
    let result = run_on(RUNNER_IMAGE, yaml, "checkout", CancelToken::never()).await;
    use StepConclusion::{Failure, Success};
    assert_eq!(
        outcomes(&result),
        [(Failure, Failure), (Success, Success), (Success, Success)]
    );
    let checkout = texts(&result, 0);
    assert!(checkout.contains(&"qualified repository = 'juanmmm21/local-ci-runner'".to_owned()));
    assert!(checkout.contains(&"Input required and not supplied: token".to_owned()));
    assert_eq!(texts(&result, 1), ["action code is read-only"]);
    assert_eq!(result.steps[2].name, "Post Run actions/checkout@v4");
    assert_eq!(result.steps[2].phase, lcr_exec::StepPhase::Post);
}

const STEP_TIMEOUT: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - timeout-minutes: 0.05
        run: |
          echo started
          sleep 31 &
          sleep 32
      - if: always()
        run: |
          if ps -o args | grep -q '^sleep 3[12]'; then echo "still alive"; exit 1; fi
          echo "all gone"
"#;

#[tokio::test]
#[ignore = "needs Docker"]
async fn step_timeout_kills_the_whole_process_tree() {
    let started = Instant::now();
    let result = run(STEP_TIMEOUT, "step-timeout", CancelToken::never()).await;
    assert!(started.elapsed() < Duration::from_secs(25));
    use StepConclusion::{Failure, Success};
    assert_eq!(outcomes(&result), [(Failure, Failure), (Success, Success)]);
    assert_eq!(
        texts(&result, 0),
        ["started", "the step has timed out after 0.05 minutes"]
    );
    assert_eq!(texts(&result, 1), ["all gone"]);
    assert_eq!(result.conclusion, JobConclusion::Failure);
}

const JOB_TIMEOUT: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    timeout-minutes: 0.05
    steps:
      - run: sleep 60
      - run: echo "never"
      - if: always()
        run: echo "post ${{ job.status }}"
"#;

#[tokio::test]
#[ignore = "needs Docker"]
async fn job_timeout_cancels_and_still_runs_always_steps() {
    let started = Instant::now();
    let result = run(JOB_TIMEOUT, "job-timeout", CancelToken::never()).await;
    assert!(started.elapsed() < Duration::from_secs(25));
    use StepConclusion::{Cancelled, Skipped, Success};
    assert_eq!(
        outcomes(&result),
        [
            (Cancelled, Cancelled),
            (Skipped, Skipped),
            (Success, Success)
        ]
    );
    assert_eq!(texts(&result, 2), ["post cancelled"]);
    assert_eq!(result.conclusion, JobConclusion::TimedOut);
    assert!(result.annotations().any(|annotation| {
        annotation.message == "the job has exceeded its maximum execution time of 0.05 minutes"
    }));
}

const CANCELLED: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: sleep 60
      - run: echo "never"
      - if: cancelled()
        run: echo "cleanup after cancel"
"#;

#[tokio::test]
#[ignore = "needs Docker"]
async fn cancellation_stops_the_running_step() {
    let (handle, token) = CancelHandle::new();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        handle.cancel();
        handle
    });
    let started = Instant::now();
    let result = run(CANCELLED, "cancelled", token).await;
    drop(canceller.await.expect("canceller"));
    assert!(started.elapsed() < Duration::from_secs(25));
    use StepConclusion::{Cancelled, Skipped, Success};
    assert_eq!(
        outcomes(&result),
        [
            (Cancelled, Cancelled),
            (Skipped, Skipped),
            (Success, Success)
        ]
    );
    assert_eq!(texts(&result, 2), ["cleanup after cancel"]);
    assert_eq!(result.conclusion, JobConclusion::Cancelled);
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn job_if_false_skips_without_a_container() {
    let yaml = r#"
on: push
jobs:
  build:
    if: github.event_name == 'pull_request'
    runs-on: ubuntu-latest
    steps:
      - run: echo never
"#;
    let result = run(yaml, "skipped", CancelToken::never()).await;
    assert_eq!(result.conclusion, JobConclusion::Skipped);
    assert!(result.steps.is_empty());
}

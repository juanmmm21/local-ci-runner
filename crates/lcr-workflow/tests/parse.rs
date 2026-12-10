// Los helpers de los tests de integración no llevan #[test], así que el permiso de clippy.toml no les llega.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use lcr_workflow::{
    ActionRef, BoolOrExpr, ConcurrencyQueue, JobBody, Matrix, MatrixDimension, NumberOrExpr,
    Permissions, ReusableSecrets, RunsOn, StepAction, WorkflowError, parse_action_ref,
    parse_workflow,
};
use serde_json::json;

fn fixture(name: &str) -> String {
    let path = format!("{}/../../tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("cannot read {path}: {error}"))
}

fn error_path(source: &str) -> String {
    match parse_workflow(source) {
        Err(WorkflowError::Invalid { path, .. }) => path,
        other => panic!("expected a validation error, got {other:?}"),
    }
}

#[test]
fn every_real_fixture_parses() {
    let dir = format!("{}/../../tests/fixtures", env!("CARGO_MANIFEST_DIR"));
    let mut count = 0;
    for entry in std::fs::read_dir(&dir).expect("fixtures directory") {
        let path = entry.expect("fixture entry").path();
        if path.extension().is_some_and(|ext| ext == "yml") {
            let source = std::fs::read_to_string(&path).expect("fixture text");
            parse_workflow(&source).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            count += 1;
        }
    }
    assert!(count >= 6, "expected the real workflows in tests/fixtures");
}

#[test]
fn trigger_shorthands() {
    let single =
        parse_workflow("on: push\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo\n")
            .expect("single event");
    assert!(single.on.get("push").is_some());

    let list = parse_workflow(
        "on: [push, pull_request]\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo\n",
    )
    .expect("list of events");
    assert_eq!(list.on.events.len(), 2);
}

#[test]
fn trigger_filters_and_schedule() {
    let workflow = parse_workflow(
        r#"
on:
  push:
    branches: [main, "feat/**"]
    tags: ["v*"]
    paths-ignore: ["docs/**"]
  pull_request:
    types: [opened, synchronize]
  schedule:
    - cron: "0 4 * * 1"
  workflow_dispatch:
    inputs:
      level:
        description: Log level
        required: true
        default: warning
        type: choice
        options: [info, warning]
jobs:
  a:
    runs-on: ubuntu-latest
    steps:
      - run: echo hi
"#,
    )
    .expect("filters");
    let push = workflow.on.get("push").expect("push");
    assert_eq!(
        push.branches.as_deref(),
        Some(&["main".to_owned(), "feat/**".to_owned()][..])
    );
    assert_eq!(push.tags.as_deref(), Some(&["v*".to_owned()][..]));
    assert_eq!(
        push.paths_ignore.as_deref(),
        Some(&["docs/**".to_owned()][..])
    );
    assert!(push.paths.is_none());
    assert_eq!(
        workflow
            .on
            .get("pull_request")
            .and_then(|f| f.types.clone()),
        Some(vec!["opened".to_owned(), "synchronize".to_owned()])
    );
    assert_eq!(
        workflow.on.get("schedule").expect("schedule").cron,
        vec!["0 4 * * 1"]
    );
    let input = &workflow
        .on
        .get("workflow_dispatch")
        .expect("dispatch")
        .inputs["level"];
    assert!(input.required);
    assert_eq!(input.default.as_deref(), Some("warning"));
    assert_eq!(input.options, vec!["info", "warning"]);
}

#[test]
fn rvscope_ci_shape() {
    let workflow = parse_workflow(&fixture("rvscope-ci.yml")).expect("rvscope ci");
    assert_eq!(workflow.name.as_deref(), Some("CI"));
    assert!(workflow.on.get("workflow_dispatch").is_some());
    let concurrency = workflow.concurrency.as_ref().expect("concurrency");
    assert_eq!(concurrency.group, "ci-${{ github.ref }}");
    assert_eq!(concurrency.cancel_in_progress, BoolOrExpr::Literal(true));
    assert_eq!(concurrency.queue, ConcurrencyQueue::Single);
    assert_eq!(workflow.env["CARGO_TERM_COLOR"], "always");

    let rust = &workflow.jobs["rust"];
    assert_eq!(
        rust.runs_on,
        RunsOn::Labels(vec!["ubuntu-latest".to_owned()])
    );
    let JobBody::Steps(steps) = &rust.body else {
        panic!("rust job has steps");
    };
    assert_eq!(
        steps[0].action,
        StepAction::Uses {
            reference: ActionRef::Remote {
                owner: "actions".to_owned(),
                repo: "checkout".to_owned(),
                path: None,
                git_ref: "v7".to_owned(),
            },
            with: indexmap::IndexMap::new(),
        }
    );
    assert_eq!(steps[0].display_name(), "Run actions/checkout@v7");
    assert_eq!(steps[3].display_name(), "Format");
}

#[test]
fn matrix_include_and_expression_runs_on() {
    let workflow = parse_workflow(&fixture("bplus-tree-native-wheels.yml")).expect("wheels");
    let build = &workflow.jobs["build"];
    assert_eq!(build.runs_on, RunsOn::Expr("${{ matrix.os }}".to_owned()));
    let strategy = build.strategy.as_ref().expect("strategy");
    assert_eq!(strategy.fail_fast, BoolOrExpr::Literal(false));
    let Matrix::Literal(matrix) = &strategy.matrix else {
        panic!("literal matrix");
    };
    assert!(matrix.dimensions.is_empty());
    assert_eq!(matrix.include.len(), 2);
    assert_eq!(matrix.include[1]["target"], json!("aarch64"));

    let test = &workflow.jobs["test"];
    assert_eq!(test.needs, vec!["build"]);
    let Matrix::Literal(matrix) = &test.strategy.as_ref().expect("strategy").matrix else {
        panic!("literal matrix");
    };
    assert_eq!(
        matrix.dimensions["python-version"],
        MatrixDimension::Values(vec![json!("3.11"), json!("3.13")])
    );
}

#[test]
fn job_level_fields() {
    let workflow = parse_workflow(
        r#"
on: push
permissions: read-all
jobs:
  setup:
    runs-on: ubuntu-latest
    outputs:
      matrix: ${{ steps.gen.outputs.matrix }}
    steps:
      - id: gen
        run: echo "matrix=[1,2]" >> "$GITHUB_OUTPUT"
  build:
    needs: [setup]
    if: ${{ github.event_name == 'push' }}
    runs-on: [self-hosted, linux]
    timeout-minutes: 30
    continue-on-error: ${{ matrix.experimental }}
    permissions: {}
    environment:
      name: production
      url: https://example.com
    strategy:
      max-parallel: 2
      matrix: ${{ fromJSON(needs.setup.outputs.matrix) }}
    container:
      image: rust:1.85
      env:
        CI: true
      options: --cpus 2
    services:
      db: postgres:17
    defaults:
      run:
        shell: bash
        working-directory: app
    steps:
      - name: Build
        run: cargo build
        timeout-minutes: 5
        working-directory: crates
        env:
          RETRIES: 3
  release:
    needs: build
    uses: org/repo/.github/workflows/release.yml@v1
    with:
      dry-run: true
    secrets: inherit
"#,
    )
    .expect("job fields");
    assert_eq!(workflow.permissions, Some(Permissions::ReadAll));
    assert_eq!(
        workflow.jobs["setup"].outputs["matrix"],
        "${{ steps.gen.outputs.matrix }}"
    );

    let build = &workflow.jobs["build"];
    assert_eq!(
        build.runs_on,
        RunsOn::Labels(vec!["self-hosted".to_owned(), "linux".to_owned()])
    );
    assert_eq!(build.timeout_minutes, Some(NumberOrExpr::Literal(30.0)));
    assert_eq!(
        build.continue_on_error,
        BoolOrExpr::Expr("${{ matrix.experimental }}".to_owned())
    );
    assert_eq!(
        build.permissions,
        Some(Permissions::Scoped(indexmap::IndexMap::new()))
    );
    assert_eq!(build.environment.as_deref(), Some("production"));
    let strategy = build.strategy.as_ref().expect("strategy");
    assert_eq!(
        strategy.matrix,
        Matrix::Expr("${{ fromJSON(needs.setup.outputs.matrix) }}".to_owned())
    );
    assert_eq!(strategy.max_parallel, Some(NumberOrExpr::Literal(2.0)));
    assert_eq!(strategy.fail_fast, BoolOrExpr::Literal(true));
    let container = build.container.as_ref().expect("container");
    assert_eq!(container.image, "rust:1.85");
    assert_eq!(container.env["CI"], "true");
    assert_eq!(build.services["db"].image, "postgres:17");
    assert_eq!(build.defaults.shell.as_deref(), Some("bash"));
    let JobBody::Steps(steps) = &build.body else {
        panic!("steps");
    };
    assert_eq!(steps[0].env["RETRIES"], "3");
    assert_eq!(steps[0].working_directory.as_deref(), Some("crates"));

    let JobBody::Reusable {
        uses,
        with,
        secrets,
    } = &workflow.jobs["release"].body
    else {
        panic!("reusable workflow");
    };
    assert_eq!(uses, "org/repo/.github/workflows/release.yml@v1");
    assert_eq!(with["dry-run"], "true");
    assert_eq!(*secrets, ReusableSecrets::Inherit);
}

#[test]
fn yaml_anchors_are_resolved() {
    let workflow = parse_workflow(
        r#"
on: push
jobs:
  a:
    runs-on: ubuntu-latest
    env: &common
      LANG: C.UTF-8
    steps:
      - run: echo a
  b:
    runs-on: ubuntu-latest
    env:
      <<: *common
      EXTRA: "1"
    steps:
      - run: echo b
"#,
    )
    .expect("anchors");
    assert_eq!(workflow.jobs["b"].env["LANG"], "C.UTF-8");
    assert_eq!(workflow.jobs["b"].env["EXTRA"], "1");
}

#[test]
fn action_references() {
    assert_eq!(
        parse_action_ref("PyO3/maturin-action@v1", "x").expect("remote"),
        ActionRef::Remote {
            owner: "PyO3".to_owned(),
            repo: "maturin-action".to_owned(),
            path: None,
            git_ref: "v1".to_owned(),
        }
    );
    assert_eq!(
        parse_action_ref("github/codeql-action/init@v3", "x").expect("sub path"),
        ActionRef::Remote {
            owner: "github".to_owned(),
            repo: "codeql-action".to_owned(),
            path: Some("init".to_owned()),
            git_ref: "v3".to_owned(),
        }
    );
    assert_eq!(
        parse_action_ref("./.github/actions/setup", "x").expect("local"),
        ActionRef::Local("./.github/actions/setup".to_owned())
    );
    assert_eq!(
        parse_action_ref("docker://alpine:3.20", "x").expect("docker"),
        ActionRef::Docker("alpine:3.20".to_owned())
    );
    assert!(parse_action_ref("actions/checkout", "x").is_err());
    assert!(parse_action_ref("checkout@v4", "x").is_err());
    assert!(parse_action_ref("docker://", "x").is_err());
}

#[test]
fn errors_point_at_the_field() {
    let base = |job: &str| format!("on: push\njobs:\n{job}");
    assert_eq!(
        error_path(
            "on:\n  schedule:\n    - cron: '0 4 * * 1'\n    - cron: '61 4 * * *'\n\
             jobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo\n"
        ),
        "on.schedule[1].cron"
    );
    assert_eq!(
        error_path(&base("  a:\n    runs-on: x\n    stepz: []\n")),
        "jobs.a.stepz"
    );
    assert_eq!(
        error_path(&base(
            "  a:\n    runs-on: x\n    steps:\n      - run: echo\n      - uses: actions/checkout\n"
        )),
        "jobs.a.steps[1].uses"
    );
    assert_eq!(
        error_path(&base(
            "  a:\n    runs-on: x\n    steps:\n      - run: echo\n        uses: a/b@v1\n"
        )),
        "jobs.a.steps[0]"
    );
    assert_eq!(
        error_path(&base("  a:\n    steps:\n      - run: echo\n")),
        "jobs.a"
    );
    assert_eq!(
        error_path(&base(
            "  1bad:\n    runs-on: x\n    steps:\n      - run: echo\n"
        )),
        "jobs.1bad"
    );
    assert_eq!(
        error_path(&base(
            "  a:\n    runs-on: x\n    steps:\n      - id: s\n        run: echo\n      - id: s\n        run: echo\n"
        )),
        "jobs.a.steps[1].id"
    );
    assert_eq!(
        error_path(
            "on:\n  push:\n    branches: [main]\n    branches-ignore: [dev]\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo\n"
        ),
        "on.push"
    );
    assert_eq!(
        error_path("jobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo\n"),
        "on"
    );
    assert_eq!(error_path("on: push\njobs: {}\n"), "jobs");
    assert_eq!(
        error_path(&base(
            "  a:\n    runs-on: x\n    timeout-minutes: soon\n    steps:\n      - run: echo\n"
        )),
        "jobs.a.timeout-minutes"
    );
}

#[test]
fn concurrency_queue_is_read_and_checked() {
    let job = "jobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo\n";
    let workflow = parse_workflow(&format!(
        "on: push\nconcurrency:\n  group: deploy\n  queue: max\n{job}"
    ))
    .expect("queue: max");
    let concurrency = workflow.concurrency.as_ref().expect("concurrency");
    assert_eq!(concurrency.queue, ConcurrencyQueue::Max);
    assert_eq!(concurrency.cancel_in_progress, BoolOrExpr::Literal(false));

    assert_eq!(
        error_path(&format!(
            "on: push\nconcurrency:\n  group: deploy\n  queue: all\n{job}"
        )),
        "concurrency.queue"
    );
    assert_eq!(
        error_path(&format!(
            "on: push\nconcurrency:\n  group: deploy\n  queue: max\n  cancel-in-progress: true\n{job}"
        )),
        "concurrency.queue"
    );
    assert_eq!(
        error_path(
            "on: push\njobs:\n  a:\n    runs-on: x\n    concurrency:\n      group: g\n      queue: 3\n    steps:\n      - run: echo\n"
        ),
        "jobs.a.concurrency.queue"
    );
}

#[test]
fn broken_yaml_is_an_error_not_a_panic() {
    assert!(matches!(
        parse_workflow("on: [push\n"),
        Err(WorkflowError::Yaml(_))
    ));
    assert!(parse_workflow("- just\n- a list\n").is_err());
    assert!(parse_workflow("").is_err());
}

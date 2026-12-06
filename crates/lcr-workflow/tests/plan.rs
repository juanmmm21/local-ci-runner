// Los helpers de los tests de integración no llevan #[test], así que el permiso de clippy.toml no les llega.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use lcr_workflow::expr::{Contexts, ExprValue};
use lcr_workflow::plan::{
    PlanEntry, PlanError, PlannedJob, ResolvedConcurrency, group_key, plan_job, plan_workflow,
    resolve_concurrency,
};
use lcr_workflow::{ConcurrencyQueue, parse_workflow};
use serde_json::json;

const WORKFLOW: &str = r#"
on: push
jobs:
  setup:
    runs-on: ubuntu-latest
    outputs:
      crates: ${{ steps.list.outputs.crates }}
    steps:
      - id: list
        run: echo 'crates=["core","cli"]' >> "$GITHUB_OUTPUT"
  test:
    needs: setup
    runs-on: ${{ matrix.os }}
    strategy:
      matrix:
        os: [ubuntu-latest, ubuntu-24.04]
        rust: [stable]
    steps:
      - run: cargo test
  per-crate:
    needs: setup
    name: Crate ${{ matrix.crate }}
    runs-on: [self-hosted, "${{ github.event_name }}"]
    strategy:
      matrix:
        crate: ${{ fromJSON(needs.setup.outputs.crates) }}
    steps:
      - run: cargo test -p ${{ matrix.crate }}
  release:
    needs: [test, per-crate]
    uses: ./.github/workflows/release.yml
"#;

fn github_contexts() -> Contexts {
    let mut contexts = Contexts::new();
    contexts.insert("github", ExprValue::from(json!({"event_name": "push"})));
    contexts
}

fn job_names(entries: &[PlanEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| match entry {
            PlanEntry::Job(PlannedJob { name, .. }) => name.clone(),
            PlanEntry::Deferred { job_id, .. } => format!("{job_id} (deferred)"),
            PlanEntry::Reusable { job_id, .. } => format!("{job_id} (reusable)"),
        })
        .collect()
}

#[test]
fn stages_with_matrices_and_deferred_jobs() {
    let workflow = parse_workflow(WORKFLOW).expect("workflow");
    let plan = plan_workflow(&workflow, &github_contexts()).expect("plan");
    let stages: Vec<Vec<String>> = plan.stages.iter().map(|stage| job_names(stage)).collect();
    assert_eq!(
        stages,
        vec![
            vec!["setup".to_owned()],
            vec![
                "test (ubuntu-latest, stable)".to_owned(),
                "test (ubuntu-24.04, stable)".to_owned(),
                "per-crate (deferred)".to_owned(),
            ],
            vec!["release (reusable)".to_owned()],
        ]
    );
    let PlanEntry::Job(test) = &plan.stages[1][1] else {
        panic!("planned job");
    };
    assert_eq!(test.runs_on, vec!["ubuntu-24.04"]);
}

#[test]
fn deferred_job_expands_once_needs_are_known() {
    let workflow = parse_workflow(WORKFLOW).expect("workflow");
    let mut contexts = github_contexts();
    contexts.insert(
        "needs",
        ExprValue::from(
            json!({"setup": {"result": "success", "outputs": {"crates": "[\"core\",\"cli\"]"}}}),
        ),
    );
    let entries = plan_job(&workflow.jobs["per-crate"], &contexts).expect("expand");
    // El nombre usa una expresión, así que GitHub no añade los valores entre paréntesis.
    assert_eq!(job_names(&entries), vec!["Crate core", "Crate cli"]);
    let PlanEntry::Job(job) = &entries[0] else {
        panic!("planned job");
    };
    assert_eq!(job.runs_on, vec!["self-hosted", "push"]);
}

#[test]
fn concurrency_group_is_evaluated_per_combination() {
    let workflow = parse_workflow(
        r#"
on: push
jobs:
  deploy:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        region: [eu, us]
    concurrency:
      group: deploy-${{ github.ref }}-${{ matrix.region }}
      cancel-in-progress: ${{ github.ref == 'refs/heads/main' }}
    steps:
      - run: echo
"#,
    )
    .expect("workflow");
    let mut contexts = Contexts::new();
    contexts.insert(
        "github",
        ExprValue::from(json!({"event_name": "push", "ref": "refs/heads/main"})),
    );
    let entries = plan_job(&workflow.jobs["deploy"], &contexts).expect("expand");
    let groups: Vec<ResolvedConcurrency> = entries
        .iter()
        .map(|entry| match entry {
            PlanEntry::Job(PlannedJob { concurrency, .. }) => concurrency.clone().expect("a group"),
            other => panic!("planned job, got {other:?}"),
        })
        .collect();
    assert_eq!(
        groups,
        vec![
            ResolvedConcurrency {
                group: "deploy-refs/heads/main-eu".to_owned(),
                cancel_in_progress: true,
                queue: ConcurrencyQueue::Single,
            },
            ResolvedConcurrency {
                group: "deploy-refs/heads/main-us".to_owned(),
                cancel_in_progress: true,
                queue: ConcurrencyQueue::Single,
            },
        ]
    );
}

#[test]
fn an_empty_concurrency_group_is_an_error_with_its_path() {
    let workflow = parse_workflow(
        r#"
on: push
jobs:
  deploy:
    runs-on: ubuntu-latest
    concurrency:
      group: ${{ github.head_ref }}
    steps:
      - run: echo
"#,
    )
    .expect("workflow");
    // `github.head_ref` no existe en un push: el grupo queda vacío.
    let contexts = github_contexts();
    match plan_job(&workflow.jobs["deploy"], &contexts) {
        Err(PlanError::Invalid { job, field, .. }) => {
            assert_eq!(job, "deploy");
            assert_eq!(field, "concurrency.group");
        }
        other => panic!("expected an empty-group error, got {other:?}"),
    }
}

#[test]
fn queue_max_with_a_cancel_expression_that_comes_true_is_an_error() {
    let workflow = parse_workflow(
        r#"
on: push
concurrency:
  group: deploy
  queue: max
  cancel-in-progress: ${{ github.ref == 'refs/heads/main' }}
jobs:
  a:
    runs-on: x
    steps:
      - run: echo
"#,
    )
    .expect("workflow");
    let concurrency = workflow.concurrency.as_ref().expect("concurrency");
    let mut contexts = Contexts::new();
    contexts.insert("github", ExprValue::from(json!({"ref": "refs/heads/dev"})));
    let resolved = resolve_concurrency(concurrency, &contexts, "").expect("dev keeps the queue");
    assert_eq!(resolved.queue, ConcurrencyQueue::Max);
    assert!(!resolved.cancel_in_progress);

    contexts.insert("github", ExprValue::from(json!({"ref": "refs/heads/main"})));
    match resolve_concurrency(concurrency, &contexts, "") {
        Err(PlanError::Invalid { field, .. }) => assert_eq!(field, "concurrency.queue"),
        other => panic!("expected the queue/cancel conflict, got {other:?}"),
    }
}

#[test]
fn group_keys_ignore_case() {
    assert_eq!(group_key("Prod"), group_key("prod"));
    assert_ne!(group_key("prod"), group_key("prod-eu"));
}

#[test]
fn resolve_concurrency_reads_the_available_contexts() {
    let workflow = parse_workflow(
        "on: push\nconcurrency: ci-${{ github.ref }}\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo\n",
    )
    .expect("workflow");
    let mut contexts = Contexts::new();
    contexts.insert("github", ExprValue::from(json!({"ref": "refs/heads/dev"})));
    let resolved = resolve_concurrency(
        workflow.concurrency.as_ref().expect("workflow concurrency"),
        &contexts,
        "",
    )
    .expect("resolve");
    assert_eq!(
        resolved,
        ResolvedConcurrency {
            group: "ci-refs/heads/dev".to_owned(),
            cancel_in_progress: false,
            queue: ConcurrencyQueue::Single,
        }
    );
}

#[test]
fn matrix_errors_name_the_job() {
    let workflow = parse_workflow(
        "on: push\njobs:\n  a:\n    runs-on: x\n    strategy:\n      matrix:\n        os: []\n    steps:\n      - run: echo\n",
    )
    .expect("workflow");
    match plan_workflow(&workflow, &github_contexts()) {
        Err(PlanError::Matrix { job, .. }) => assert_eq!(job, "a"),
        other => panic!("expected a matrix error, got {other:?}"),
    }
}

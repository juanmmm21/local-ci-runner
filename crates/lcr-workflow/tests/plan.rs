// Los helpers de los tests de integración no llevan #[test], así que el permiso de clippy.toml no les llega.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use lcr_workflow::expr::{Contexts, ExprValue};
use lcr_workflow::parse_workflow;
use lcr_workflow::plan::{PlanEntry, PlanError, PlannedJob, plan_job, plan_workflow};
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

// Los helpers de los tests de integración no llevan #[test], así que el permiso de clippy.toml no les llega.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use lcr_workflow::expr::{Contexts, EvalEnv, ExprValue};
use lcr_workflow::graph::{GraphError, job_stages, transitive_needs};
use lcr_workflow::matrix::{Combination, MatrixError, combination_label, expand_matrix};
use lcr_workflow::{Matrix, parse_workflow};
use serde_json::{Value, json};

fn matrix_of(yaml: &str) -> Matrix {
    let source = format!(
        "on: push\njobs:\n  a:\n    runs-on: x\n    strategy:\n      matrix:\n{}\n    steps:\n      - run: echo\n",
        yaml.lines()
            .map(|line| format!("        {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let workflow = parse_workflow(&source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    workflow.jobs["a"]
        .strategy
        .clone()
        .expect("strategy")
        .matrix
}

fn expand(yaml: &str) -> Vec<Value> {
    let contexts = Contexts::new();
    expand_matrix(&matrix_of(yaml), &EvalEnv::new(&contexts))
        .expect("expand")
        .into_iter()
        .map(|combination| Value::Object(combination.into_iter().collect()))
        .collect()
}

#[test]
fn cartesian_product_in_declaration_order() {
    assert_eq!(
        expand("os: [ubuntu, macos]\nversion: [1, 2]"),
        vec![
            json!({"os": "ubuntu", "version": 1}),
            json!({"os": "ubuntu", "version": 2}),
            json!({"os": "macos", "version": 1}),
            json!({"os": "macos", "version": 2}),
        ]
    );
}

#[test]
fn exclude_matches_partially() {
    assert_eq!(
        expand("os: [ubuntu, macos]\nversion: [1, 2]\nexclude:\n  - os: macos\n    version: 1"),
        vec![
            json!({"os": "ubuntu", "version": 1}),
            json!({"os": "ubuntu", "version": 2}),
            json!({"os": "macos", "version": 2}),
        ]
    );
    assert_eq!(
        expand("os: [ubuntu, macos]\nversion: [1, 2]\nexclude:\n  - os: macos"),
        vec![
            json!({"os": "ubuntu", "version": 1}),
            json!({"os": "ubuntu", "version": 2})
        ]
    );
}

/// El ejemplo de `include` de la documentación de GitHub, con su resultado exacto.
#[test]
fn include_follows_the_documented_example() {
    let combinations = expand(
        "fruit: [apple, pear]
animal: [cat, dog]
include:
  - color: green
  - color: pink
    animal: cat
  - fruit: apple
    shape: circle
  - fruit: banana
  - fruit: banana
    animal: cat",
    );
    assert_eq!(
        combinations,
        vec![
            json!({"fruit": "apple", "animal": "cat", "color": "pink", "shape": "circle"}),
            json!({"fruit": "apple", "animal": "dog", "color": "green", "shape": "circle"}),
            json!({"fruit": "pear", "animal": "cat", "color": "pink"}),
            json!({"fruit": "pear", "animal": "dog", "color": "green"}),
            json!({"fruit": "banana"}),
            json!({"fruit": "banana", "animal": "cat"}),
        ]
    );
}

#[test]
fn include_only_matrix() {
    assert_eq!(
        expand(
            "include:\n  - os: ubuntu-latest\n    target: x86_64\n  - os: macos-14\n    target: aarch64"
        ),
        vec![
            json!({"os": "ubuntu-latest", "target": "x86_64"}),
            json!({"os": "macos-14", "target": "aarch64"}),
        ]
    );
}

#[test]
fn matrix_from_expressions() {
    let mut contexts = Contexts::new();
    contexts.insert(
        "needs",
        ExprValue::from(json!({"setup": {"outputs": {
            "matrix": "{\"crate\": [\"a\", \"b\"], \"include\": [{\"crate\": \"a\", \"slow\": true}]}",
            "versions": "[\"1.85\", \"stable\"]"
        }}})),
    );
    let env = EvalEnv::new(&contexts);

    let whole = matrix_of("${{ fromJSON(needs.setup.outputs.matrix) }}");
    assert!(matches!(whole, Matrix::Expr(_)));
    let combinations = expand_matrix(&whole, &env).expect("whole matrix");
    assert_eq!(combinations.len(), 2);
    assert_eq!(combinations[0]["slow"], json!(true));

    let dimension =
        matrix_of("toolchain: ${{ fromJSON(needs.setup.outputs.versions) }}\nos: [linux]");
    let combinations = expand_matrix(&dimension, &env).expect("dimension");
    assert_eq!(combinations[1]["toolchain"], json!("stable"));

    let not_a_list = matrix_of("toolchain: ${{ 'stable' }}");
    assert!(matches!(
        expand_matrix(&not_a_list, &env),
        Err(MatrixError::Shape(_))
    ));
}

#[test]
fn limits_and_empty_matrices() {
    let contexts = Contexts::new();
    let env = EvalEnv::new(&contexts);
    let big = matrix_of("a: [1,2,3,4,5,6,7]\nb: [1,2,3,4,5,6,7]\nc: [1,2,3,4,5,6,7]");
    assert_eq!(expand_matrix(&big, &env), Err(MatrixError::TooLarge(343)));
    let empty = matrix_of("os: []");
    assert!(matches!(
        expand_matrix(&empty, &env),
        Err(MatrixError::Shape(_))
    ));
}

#[test]
fn labels_like_github() {
    let combination: Combination = [
        ("os".to_owned(), json!("ubuntu-latest")),
        ("python".to_owned(), json!(3.13)),
        ("experimental".to_owned(), json!(false)),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        combination_label(&combination),
        "ubuntu-latest, 3.13, false"
    );
}

fn workflow_with_jobs(jobs: &str) -> lcr_workflow::Workflow {
    parse_workflow(&format!("on: push\njobs:\n{jobs}")).expect("workflow")
}

fn job(id: &str, needs: &str) -> String {
    format!("  {id}:\n    runs-on: x\n    needs: {needs}\n    steps:\n      - run: echo\n")
}

#[test]
fn stages_follow_needs_and_yaml_order() {
    let workflow = workflow_with_jobs(
        &[
            job("lint", "[]"),
            job("test", "[build]"),
            job("build", "[]"),
            job("release", "[test, lint]"),
            job("docs", "[build]"),
        ]
        .concat(),
    );
    assert_eq!(
        job_stages(&workflow).expect("stages"),
        vec![vec!["lint", "build"], vec!["test", "docs"], vec!["release"]]
    );
    let all: Vec<String> = transitive_needs(&workflow, "release").into_iter().collect();
    assert_eq!(all, vec!["test", "lint", "build"]);
}

#[test]
fn graph_errors() {
    let unknown = workflow_with_jobs(&job("a", "[ghost]"));
    assert_eq!(
        job_stages(&unknown),
        Err(GraphError::UnknownJob {
            job: "a".to_owned(),
            needed: "ghost".to_owned()
        })
    );
    let itself = workflow_with_jobs(&job("a", "[a]"));
    assert_eq!(
        job_stages(&itself),
        Err(GraphError::SelfDependency("a".to_owned()))
    );
    let cycle = workflow_with_jobs(
        &[
            job("a", "[c]"),
            job("b", "[a]"),
            job("c", "[b]"),
            job("d", "[a]"),
        ]
        .concat(),
    );
    assert_eq!(
        job_stages(&cycle),
        Err(GraphError::Cycle(vec![
            "a".into(),
            "c".into(),
            "b".into(),
            "a".into()
        ]))
    );
}

#[test]
fn real_fixtures_have_valid_graphs() {
    let dir = format!("{}/../../tests/fixtures", env!("CARGO_MANIFEST_DIR"));
    for entry in std::fs::read_dir(&dir).expect("fixtures") {
        let path = entry.expect("entry").path();
        // `tests/fixtures/actions/` guarda manifiestos de acciones, no workflows.
        if !path.extension().is_some_and(|ext| ext == "yml") {
            continue;
        }
        let workflow =
            parse_workflow(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        job_stages(&workflow).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    }
}

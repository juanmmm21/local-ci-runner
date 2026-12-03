//! Lector de `action.yml`: manifiestos reales de acciones públicas y errores con la ruta del campo.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use lcr_workflow::{ActionRuns, DockerImage, StepAction, parse_action};

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/../../tests/fixtures/actions/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

fn error_of(source: &str) -> String {
    parse_action(source)
        .expect_err("the manifest should be rejected")
        .to_string()
}

#[test]
fn every_real_action_parses() {
    let dir = format!(
        "{}/../../tests/fixtures/actions",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut count = 0;
    for entry in std::fs::read_dir(&dir).expect("actions directory") {
        let path = entry.expect("fixture entry").path();
        let source = std::fs::read_to_string(&path).expect("fixture text");
        parse_action(&source).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        count += 1;
    }
    assert!(count >= 4, "expected the real action manifests");
}

#[test]
fn checkout_is_a_node_action_with_post() {
    let action = parse_action(&fixture("checkout.yml")).expect("checkout");
    assert_eq!(action.name.as_deref(), Some("Checkout"));
    let ActionRuns::Node(node) = &action.runs else {
        panic!("expected a node action, got {:?}", action.runs);
    };
    assert!(node.using.starts_with("node"));
    assert_eq!(node.main, "dist/index.js");
    assert_eq!(node.post.as_deref(), Some("dist/index.js"));
    let token = &action.inputs["token"];
    assert_eq!(token.default.as_deref(), Some("${{ github.token }}"));
    assert_eq!(action.inputs["fetch-depth"].default.as_deref(), Some("1"));
    assert!(
        action
            .runs
            .kind_name()
            .starts_with("JavaScript action (node")
    );
}

#[test]
fn setup_python_keeps_post_if() {
    let action = parse_action(&fixture("setup-python.yml")).expect("setup-python");
    let ActionRuns::Node(node) = &action.runs else {
        panic!("expected a node action");
    };
    assert_eq!(node.using, "node20");
    assert_eq!(node.post_if.as_deref(), Some("success()"));
    assert!(action.outputs.contains_key("python-version"));
}

#[test]
fn rust_toolchain_is_composite_with_shells() {
    let action = parse_action(&fixture("rust-toolchain.yml")).expect("rust-toolchain");
    let ActionRuns::Composite(composite) = &action.runs else {
        panic!("expected a composite action");
    };
    assert!(!composite.steps.is_empty());
    assert!(
        composite
            .steps
            .iter()
            .filter(|step| matches!(step.action, StepAction::Run(_)))
            .all(|step| step.shell.is_some())
    );
    assert!(action.inputs["toolchain"].required);
    assert_eq!(action.runs.using(), "composite");
    assert!(action.outputs.values().all(|output| output.value.is_some()));
}

#[test]
fn docker_actions_by_dockerfile_and_by_image() {
    let built = parse_action(
        "name: x\nruns:\n  using: docker\n  image: Dockerfile\n  args: ['--fast', '${{ inputs.who }}']\n  env:\n    A: 1\n",
    )
    .expect("dockerfile action");
    let ActionRuns::Docker(docker) = &built.runs else {
        panic!("expected a docker action");
    };
    assert_eq!(
        docker.image,
        DockerImage::Dockerfile("Dockerfile".to_owned())
    );
    assert_eq!(docker.args, vec!["--fast", "${{ inputs.who }}"]);
    assert_eq!(docker.env["A"], "1");

    let pulled = parse_action("runs:\n  using: Docker\n  image: docker://alpine:3.20\n")
        .expect("registry action");
    assert_eq!(pulled.runs.kind_name(), "Docker action (`alpine:3.20`)");
}

#[test]
fn loose_inputs_are_accepted() {
    let action = parse_action(
        "name: x\ninputs:\n  bare:\n  quoted:\n    required: 'true'\n  number:\n    default: 3\nruns:\n  using: node24\n  main: index.js\n",
    )
    .expect("loose inputs");
    assert!(!action.inputs["bare"].required);
    assert!(action.inputs["quoted"].required);
    assert_eq!(action.inputs["number"].default.as_deref(), Some("3"));
}

#[test]
fn unknown_top_level_keys_are_ignored_but_runs_is_strict() {
    parse_action(
        "name: x\nbranding:\n  icon: box\nauthor: me\nruns:\n  using: node20\n  main: a.js\n",
    )
    .expect("branding and author are fine");
    assert_eq!(
        error_of("runs:\n  using: node20\n  main: a.js\n  steps: []\n"),
        "runs.steps: unknown key"
    );
}

#[test]
fn errors_point_at_the_field() {
    assert_eq!(error_of("name: x\n"), "runs: the action has no `runs`");
    assert_eq!(
        error_of("runs:\n  main: a.js\n"),
        "runs.using: the action does not say how it runs"
    );
    assert!(error_of("runs:\n  using: node8\n  main: a.js\n").starts_with("runs.using: `node8`"));
    assert_eq!(
        error_of("runs:\n  using: node20\n"),
        "runs.main: a JavaScript action needs `main`"
    );
    assert_eq!(
        error_of("runs:\n  using: docker\n"),
        "runs.image: a Docker action needs an `image`"
    );
    assert_eq!(
        error_of("runs:\n  using: composite\n"),
        "runs.steps: a composite action needs `steps`"
    );
    assert_eq!(
        error_of("runs:\n  using: composite\n  steps:\n    - run: echo hi\n"),
        "runs.steps[0].shell: `run` steps of a composite action must set `shell`"
    );
    assert_eq!(
        error_of(
            "runs:\n  using: composite\n  steps:\n    - run: echo hi\n      shell: bash\n      timeout-minutes: 3\n"
        ),
        "runs.steps[0].timeout-minutes: steps of a composite action cannot set `timeout-minutes`"
    );
    assert_eq!(
        error_of("inputs:\n  a:\n    required: maybe\nruns:\n  using: node20\n  main: a.js\n"),
        "inputs.a.required: expected `true` or `false`"
    );
    assert_eq!(
        error_of("inputs:\n  Token: {}\n  token: {}\nruns:\n  using: node20\n  main: a.js\n"),
        "inputs.token: duplicate input (input names are case-insensitive)"
    );
    assert_eq!(
        error_of("inputs:\n  a:\n    secret: true\nruns:\n  using: node20\n  main: a.js\n"),
        "inputs.a.secret: unknown key"
    );
}

# local-ci-runner

A self-hosted runner for GitHub Actions written in Rust, built around its own workflow engine so that existing workflows can run on your own machine unchanged and CI stops burning hosted minutes.

## What it is

GitHub's hosted runners are convenient until the free minutes run out on private repositories. The official self-hosted runner is the obvious alternative, but it only picks up jobs whose workflow says `runs-on: self-hosted`, which means editing every workflow in every repository, and it speaks a private protocol with GitHub.

local-ci-runner takes the other route: it is its own workflow engine. It parses the YAML, evaluates the `${{ }}` expression language, expands matrices and orders jobs exactly the way GitHub does, so a workflow written for `ubuntu-latest` needs no changes at all. Today the command-line tool, `lcr`, validates workflows and shows the precise plan of jobs a run would produce; running each job in a disposable Docker container and reporting it back to GitHub as a check run with its log build on this same engine.

## What makes it interesting

- **A faithful implementation of the Actions expression language**, not string substitution: a tokenizer and a precedence-climbing parser for `${{ }}` (literals including hexadecimal and exponents, `'It''s'` escapes, property and index access, `.*` object filters such as `github.event.issue.labels.*.name`), and an evaluator that reproduces GitHub's loose semantics: type coercion to numbers in `==` and `<` (`'0x10' == 16`, `null == 0`, `NaN` never equal to itself), case-insensitive string comparisons and property names, and `&&` / `||` returning operands instead of booleans so that `env.X || 'default'` works. It ships every built-in function (`contains`, `startsWith`, `endsWith`, `format`, `join`, `toJSON`, `fromJSON`, `hashFiles`, `case` and the status functions) and the implicit `success() &&` that GitHub prepends to `if:` conditions, including the well-known trap that `if: ${{ false }} && false` is a non-empty string and therefore true.
- **Matrix expansion with GitHub's exact `include` / `exclude` rules**: the cartesian product in declaration order, partial-match exclusions, and inclusions that extend every compatible combination without ever overwriting an original value, or become a new combination when none fits. The test suite reproduces the fruit-and-animal example from GitHub's documentation result for result. Matrices produced at run time (`matrix: ${{ fromJSON(needs.setup.outputs.matrix) }}`) are deferred until the job they depend on has finished, and the 256-job limit is enforced.
- **Errors that point at the field**: the YAML is walked by hand rather than deserialized blindly, because Actions accepts several shapes for the same key (`on: push`, `on: [push]`, `on: {push: {branches: …}}`). Every error carries the path of the offending field, such as `jobs.build.steps[1].uses`, and unknown keys, duplicate step ids, conflicting filters (`branches` with `branches-ignore`) and dependency cycles are rejected the way GitHub rejects them. YAML anchors and merge keys are resolved first.
- **Tested against real workflows**: `tests/fixtures/` holds unmodified workflows from public repositories (Rust and WebAssembly builds, Python wheels across an OS matrix, Docker image releases, iOS builds), and every one of them must parse, form a valid job graph and plan cleanly in CI.
- **A pure core**: the `lcr-workflow` crate knows nothing about Docker or the network. Parsing, expressions, matrices and planning are deterministic functions over plain data, which is what makes them easy to test exhaustively; `hashFiles` is injected by whoever owns the filesystem.

## How it works

A run goes through the same stages GitHub uses:

1. **Parse** the workflow into a typed model: triggers with their filters, jobs, steps, strategies, containers and services. Strings that contain expressions stay as written, because they can only be evaluated once the run's contexts exist.
2. **Order** the jobs by `needs` into stages. Jobs within a stage are independent and can run in parallel; stages keep the order of the YAML so the plan is always the same.
3. **Expand** each job's matrix with the contexts known before the run starts (`github`, `inputs`, `vars`) and name each resulting job the way GitHub names its check (`test (ubuntu-latest, 3.13)`, or the rendered `name:` if it uses expressions). `runs-on` is resolved per combination.
4. **Defer** whatever depends on the outputs of an earlier job; it is expanded again with the `needs` context once those jobs finish.
5. **Place** each job on a container image chosen from its `runs-on` labels. A job no image can honestly stand in for is marked unsupported with its reason instead of being run somewhere it was not written for.
6. **Sandbox** each job in its own disposable container, talking to the Docker daemon through its API (`bollard`), never the `docker` binary. The container is unprivileged with `no-new-privileges`, capped in CPU, memory (no extra swap) and process count, and sees only the repository checkout, mounted at `/github/workspace`; a workspace that would expose the Docker socket is refused. Removal is guaranteed: explicitly when the job ends, in the background if the job's task is dropped or cancelled, and, if the process itself dies, by a sweep on the next start that removes every `lcr`-labelled container whose owning process is gone, while leaving those of a concurrent `lcr` alone.
7. **Run** each `run:` step inside that container the way the GitHub runner does. The script, with its expressions already evaluated, is written into the container's own `RUNNER_TEMP` (never into the checkout) and launched with the same shell templates: `bash -e` falling back to `sh -e` when no shell is set, `bash --noprofile --norc -eo pipefail` for `shell: bash`, `sh -e`, `python`, `pwsh` or a custom `command {0}` template; Windows-only shells are rejected with the field that asked for them. The environment is layered workflow → job → step, each layer seeing the previous ones through `env`, with GitHub's default variables on top (`GITHUB_*` and `RUNNER_*` cannot be overridden, `CI` can) and the event payload at `GITHUB_EVENT_PATH`. Expressions see the `github`, `runner`, `env`, `vars`, `secrets`, `inputs`, `matrix`, `strategy`, `steps` and `job` contexts. `working-directory` and `defaults.run` resolve relative to the workspace, and a missing directory fails the step with a clear message. Output streams back line by line, stdout and stderr kept apart, together with the exit code.
8. **Talk back** through the same channels a step has on GitHub. Before each step `lcr` creates empty `GITHUB_ENV`, `GITHUB_OUTPUT`, `GITHUB_PATH`, `GITHUB_STEP_SUMMARY` and `GITHUB_STATE` files for it inside the container and reads them back afterwards, even when the step failed. They are parsed with the official runner's rules, multi-line `NAME<<DELIMITER` values included: `GITHUB_ENV` becomes a layer between the job's env and each later step's own `env` (`NODE_OPTIONS` is refused, as on GitHub), `GITHUB_OUTPUT` fills `steps.<id>.outputs`, and `GITHUB_PATH` entries go in front of the image's `PATH`, newest first. The output itself is scanned for workflow commands with the same parser GitHub uses (`::group::`, `::debug::`, `::error file=…,line=…::`, `::warning`, `::notice`, `::stop-commands::`, `::echo::`, and the deprecated `::set-output` and `::save-state` with their warning); `::add-mask::` values and secrets become `***` in every later line, group title, annotation and step summary, for the rest of the job. A malformed command file or a disabled command (`::set-env`, `::add-path`) fails the step even when the script exits with 0, exactly as on GitHub, and problem matchers, which only turn compiler output into annotations, are reported as not supported yet instead of silently ignored.

The design decisions behind the runner as a whole (interpreting workflows instead of wrapping the official runner, polling the REST API with conditional requests instead of exposing a webhook endpoint from a home network, and reporting through check runs signed by a GitHub App, the only kind of client allowed to write them) are recorded in [`docs/decisions/`](docs/decisions/).

## Architecture

```text
local-ci-runner/
├── Cargo.toml                    workspace (edition 2024, unsafe code forbidden)
├── crates/
│   ├── lcr-workflow/             the engine core, pure Rust
│   │   ├── src/model.rs          typed model of a workflow
│   │   ├── src/parse.rs          YAML → model, with field-path errors
│   │   ├── src/expr/             ${{ }} values, lexer, parser, evaluator and templates
│   │   ├── src/matrix.rs         strategy.matrix expansion
│   │   ├── src/graph.rs          job stages from `needs`, cycle detection
│   │   └── src/plan.rs           run plan: jobs, check names, runs-on, deferred matrices
│   ├── lcr-exec/                 job execution in Docker
│   │   ├── src/image.rs          runs-on labels → container images
│   │   ├── src/container.rs      job container lifecycle, exec with streamed output, file copy
│   │   ├── src/context.rs        contexts, layered env and prepared run steps (pure)
│   │   ├── src/shell.rs          GitHub's shell templates for run steps (pure)
│   │   ├── src/file_commands.rs  GITHUB_ENV, GITHUB_OUTPUT, GITHUB_PATH, summary and state (pure)
│   │   ├── src/workflow_commands.rs  ::commands:: in the log, annotations and masking (pure)
│   │   └── src/step.rs           runs a prepared step and collects what it left behind
│   └── lcr-cli/                  the `lcr` binary
├── docs/decisions/               architecture decision records
└── tests/fixtures/               real workflows from public repositories
```

## Requirements and installation

- Rust 1.85 or newer (edition 2024).

```bash
git clone https://github.com/juanmmm21/local-ci-runner.git
cd local-ci-runner
cargo install --path crates/lcr-cli
```

## Usage

### Validate workflows

`lcr check` parses each file, validates its structure and job graph, and exits with a non-zero status if any of them is wrong, so it can guard a pre-commit hook or a CI step:

```console
$ lcr check .github/workflows/*.yml
ok    .github/workflows/ci.yml — CI: 1 job, 7 steps

$ lcr check broken.yml cycle.yml
error broken.yml: jobs.build.steps[1].uses: `dtolnay/rust-toolchain` needs a version after `@` (for example `actions/checkout@v4`)
error cycle.yml: jobs depend on each other in a cycle: a -> b -> a
2 of 2 workflows have errors
```

### See what a run would do

`lcr plan` shows every job a run would create, grouped in stages that can run in parallel, with matrices expanded and each job named as its check will be:

```console
$ lcr plan tests/fixtures/bplus-tree-native-wheels.yml
native wheels
stage 1
  build (ubuntu-latest, x86_64)  [ubuntu-latest] on catthehacker/ubuntu:act-24.04
  build (macos-14, aarch64)  [macos-14] unsupported: `macos-14` needs a macOS runner, which only runs on Apple hardware
  lint  [ubuntu-latest] on catthehacker/ubuntu:act-24.04
stage 2
  test (ubuntu-latest, 3.11)  [ubuntu-latest] on catthehacker/ubuntu:act-24.04
  test (ubuntu-latest, 3.13)  [ubuntu-latest] on catthehacker/ubuntu:act-24.04
  test (macos-14, 3.11)  [macos-14] unsupported: `macos-14` needs a macOS runner, which only runs on Apple hardware
  test (macos-14, 3.13)  [macos-14] unsupported: `macos-14` needs a macOS runner, which only runs on Apple hardware
7 jobs (3 unsupported)
```

`--event` and `--ref` set the triggering event and Git ref (`push` and `refs/heads/main` by default); if the event is not one of the workflow's triggers, `lcr` says so before planning.

Each job shows the container image it will run on. `ubuntu-latest` and `ubuntu-24.04` map to `catthehacker/ubuntu:act-24.04` and `ubuntu-22.04` to `catthehacker/ubuntu:act-22.04`: images that mirror GitHub's Ubuntu runners closely enough for the common actions at about 570 MB instead of the 19 GB of a full replica. `--image LABEL=IMAGE` (repeatable) points any label at another image, for example one pinned by digest. Labels are matched case-insensitively, as GitHub does. Jobs that ask for macOS, Windows, ARM or `self-hosted` machines are reported as unsupported with the reason, never run on something else.

## Programmatic use

`lcr-workflow` works as a library on its own:

```rust
use lcr_workflow::expr::{Contexts, EvalEnv, ExprValue, evaluate_condition, render};
use lcr_workflow::parse_workflow;
use lcr_workflow::plan::{PlanEntry, plan_workflow};

let workflow = parse_workflow(&std::fs::read_to_string(".github/workflows/ci.yml")?)?;

let mut contexts = Contexts::new();
contexts.insert(
    "github",
    ExprValue::from(serde_json::json!({ "event_name": "push", "ref": "refs/heads/main" })),
);

for entry in plan_workflow(&workflow, &contexts)?.jobs() {
    if let PlanEntry::Job(job) = entry {
        println!("{} on {:?}", job.name, job.runs_on);
    }
}

let env = EvalEnv::new(&contexts);
assert_eq!(render("ref=${{ github.ref }}", &env)?, "ref=refs/heads/main");
assert!(evaluate_condition(Some("github.event_name == 'push'"), &env)?);
```

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Tests that need a Docker daemon are marked `#[ignore]`, so the commands above pass on any machine; run them on purpose with `cargo test -p lcr-exec -- --ignored`. Most use `alpine:3`, a few megabytes, which has no bash and so also exercises the `sh` fallback; one runs bash, `pipefail` and python steps on the real `catthehacker/ubuntu:act-24.04` image (about 570 MB on first pull).

The workspace forbids `unsafe` and denies `unwrap` / `expect` outside tests: malformed input is always an error value, never a panic, and the expression parser caps nesting depth so hostile input cannot overflow the stack. CI runs the three commands above and then validates its own workflow and every fixture with `lcr check`.

## Troubleshooting

- **`unknown key` on a workflow GitHub accepts.** The parser rejects keys it does not know, as GitHub does. If GitHub has added a new key, it needs to be added to the lists at the top of `crates/lcr-workflow/src/parse.rs`; until then the error points at the exact field.
- **An `if:` condition is always true.** Mixing text and expressions (`if: ${{ a }} && b`) produces a string, and any non-empty string is true. This matches GitHub's behaviour; write the whole condition inside one `${{ }}` or leave the braces out.
- **`unrecognized named-value`.** Only GitHub's contexts exist (`github`, `env`, `vars`, `job`, `jobs`, `steps`, `runner`, `secrets`, `strategy`, `matrix`, `needs`, `inputs`); anything else is a typo, and GitHub rejects it too.
- **A job shows as `expanded later`.** Its matrix reads `needs.*.outputs`, which only exist after those jobs run. This is expected.

## License

[MIT](LICENSE)

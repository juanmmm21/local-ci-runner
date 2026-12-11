# local-ci-runner

A self-hosted runner for GitHub Actions written in Rust, built around its own workflow engine so that existing workflows can run on your own machine unchanged and CI stops burning hosted minutes.

## What it is

GitHub's hosted runners are convenient until the free minutes run out on private repositories. The official self-hosted runner is the obvious alternative, but it only picks up jobs whose workflow says `runs-on: self-hosted`, which means editing every workflow in every repository, and it speaks a private protocol with GitHub.

local-ci-runner takes the other route: it is its own workflow engine. It parses the YAML, evaluates the `${{ }}` expression language, expands matrices and orders jobs exactly the way GitHub does, so a workflow written for `ubuntu-latest` needs no changes at all. Today the command-line tool, `lcr`, validates workflows, shows the precise plan of jobs a run would produce, and runs whole workflows on a copy of your local checkout, each job in a disposable Docker container and as many at once as their `needs` and your limits allow, streaming the log as it goes: `run:` scripts as well as JavaScript, composite and Docker actions, with `actions/cache` and `Swatinem/rust-cache` saving and restoring through its own implementation of GitHub's cache service. Run as a service, `lcr daemon` watches your repositories, runs every push, pull request and scheduled workflow the same way, and reports each job back to GitHub as a check run with its steps and log, so the result shows up on the commit next to everything else:

![A check run reported by local-ci-runner on a commit of this repository: every step of the Rust CI job passed, with the cached actions and dependency caches it used](docs/images/check-run.png)

## What makes it interesting

- **A faithful implementation of the Actions expression language**, not string substitution: a tokenizer and a precedence-climbing parser for `${{ }}` (literals including hexadecimal and exponents, `'It''s'` escapes, property and index access, `.*` object filters such as `github.event.issue.labels.*.name`), and an evaluator that reproduces GitHub's loose semantics: type coercion to numbers in `==` and `<` (`'0x10' == 16`, `null == 0`, `NaN` never equal to itself), case-insensitive string comparisons and property names, and `&&` / `||` returning operands instead of booleans so that `env.X || 'default'` works. It ships every built-in function (`contains`, `startsWith`, `endsWith`, `format`, `join`, `toJSON`, `fromJSON`, `hashFiles`, `case` and the status functions) and the implicit `success() &&` that GitHub prepends to `if:` conditions, including the well-known trap that `if: ${{ false }} && false` is a non-empty string and therefore true.
- **Matrix expansion with GitHub's exact `include` / `exclude` rules**: the cartesian product in declaration order, partial-match exclusions, and inclusions that extend every compatible combination without ever overwriting an original value, or become a new combination when none fits. The test suite reproduces the fruit-and-animal example from GitHub's documentation result for result. Matrices produced at run time (`matrix: ${{ fromJSON(needs.setup.outputs.matrix) }}`) are deferred until the job they depend on has finished, and the 256-job limit is enforced.
- **A scheduler with GitHub's rules for chained jobs**: a job starts when everything in its `needs` has finished, its `if:` is evaluated once with `success()`, `failure()` and `cancelled()` reflecting every earlier job (a skipped dependency is neither a success nor a failure, so it skips its dependants unless their condition says otherwise), and only then is its matrix expanded, with the `needs` context already filled in. Outputs travel between jobs (merged across a matrix, last value wins) but never when they contain a masked value. `fail-fast` cancels the rest of a matrix, `max-parallel` caps it, a global limit caps the whole run, jobs that share a `concurrency` group run one at a time (with `cancel-in-progress`, a newcomer cancels the one running), and cancelling still runs the jobs that ask for `always()`. The scheduler is a plain state machine with no I/O, tested rule by rule without Docker.
- **Errors that point at the field**: the YAML is walked by hand rather than deserialized blindly, because Actions accepts several shapes for the same key (`on: push`, `on: [push]`, `on: {push: {branches: …}}`). Every error carries the path of the offending field, such as `jobs.build.steps[1].uses`, and unknown keys, duplicate step ids, conflicting filters (`branches` with `branches-ignore`) and dependency cycles are rejected the way GitHub rejects them. YAML anchors and merge keys are resolved first.
- **Tested against real workflows**: `tests/fixtures/` holds unmodified workflows from public repositories (Rust and WebAssembly builds, Python wheels across an OS matrix, Docker image releases, iOS builds), and every one of them must parse, form a valid job graph and plan cleanly in CI.
- **A pure core**: the `lcr-workflow` crate knows nothing about Docker or the network. Parsing, expressions, matrices and planning are deterministic functions over plain data, which is what makes them easy to test exhaustively; `hashFiles` is injected by whoever owns the filesystem.

## How it works

A run goes through the same stages GitHub uses:

1. **Parse** the workflow into a typed model: triggers with their filters, jobs, steps, strategies, containers and services. Strings that contain expressions stay as written, because they can only be evaluated once the run's contexts exist.
2. **Order** the jobs by `needs` into stages. Jobs within a stage are independent and can run in parallel; stages keep the order of the YAML so the plan is always the same.
3. **Expand** each job's matrix with the contexts known before the run starts (`github`, `inputs`, `vars`) and name each resulting job the way GitHub names its check (`test (ubuntu-latest, 3.13)`, or the rendered `name:` if it uses expressions). `runs-on` is resolved per combination.
4. **Schedule** the jobs as the run goes: each one waits for its `needs`, then its `if:` decides whether it runs, is skipped or (after a cancellation) is cancelled, and only then is its matrix expanded with the `needs` context, so matrices built from an earlier job's outputs need nothing special. Combinations start in order within the job's `max-parallel` and the run's global limit; a failure under `fail-fast` cancels the combinations still running or waiting. A job-level `concurrency` group, evaluated per combination, lets only one job of the group run at a time; with `cancel-in-progress: true` the one waiting cancels the one running. Each job gets the `needs` context and, for its own `if:`, the status of every earlier job.
5. **Place** each job on a container image chosen from its `runs-on` labels. A job no image can honestly stand in for is marked unsupported with its reason instead of being run somewhere it was not written for.
6. **Sandbox** each job in its own disposable container, talking to the Docker daemon through its API (`bollard`), never the `docker` binary. The container is unprivileged with `no-new-privileges` and without the `NET_RAW` and `MKNOD` capabilities (no hand-crafted packets to spoof ARP or DNS, no device files; `ping` and `apt-get` still work), runs on a Docker network of its own, `lcr-jobs` (created on first use, bridge interface `lcr0`, IPv4 only, inter-container traffic disabled, so two jobs running at once cannot reach each other and other containers on the machine are out of sight), is capped in CPU, memory (no extra swap) and process count, pinned to cores of its own so that `nproc` and `make -j` see the CPUs the job really has, as on GitHub, and sees only the repository checkout, mounted at `/github/workspace`; a workspace that would expose the Docker socket is refused. Removal is guaranteed: explicitly when the job ends, in the background if the job's task is dropped or cancelled, and, if the process itself dies, by a sweep on the next start that removes every `lcr`-labelled container whose owning process is gone, while leaving those of a concurrent `lcr` alone.
7. **Run** each `run:` step inside that container the way the GitHub runner does. The script, with its expressions already evaluated, is written into the container's own `RUNNER_TEMP` (never into the checkout) and launched with the same shell templates: `bash -e` falling back to `sh -e` when no shell is set, `bash --noprofile --norc -eo pipefail` for `shell: bash`, `sh -e`, `python`, `pwsh` or a custom `command {0}` template; Windows-only shells are rejected with the field that asked for them. The environment is layered workflow → job → step, each layer seeing the previous ones through `env`, with GitHub's default variables on top (`GITHUB_*` and `RUNNER_*` cannot be overridden, `CI` can) and the event payload at `GITHUB_EVENT_PATH`. Expressions see the `github`, `runner`, `env`, `vars`, `secrets`, `inputs`, `matrix`, `strategy`, `steps` and `job` contexts. `working-directory` and `defaults.run` resolve relative to the workspace, and a missing directory fails the step with a clear message. Output streams back line by line, stdout and stderr kept apart, together with the exit code.
8. **Talk back** through the same channels a step has on GitHub. Before each step `lcr` creates empty `GITHUB_ENV`, `GITHUB_OUTPUT`, `GITHUB_PATH`, `GITHUB_STEP_SUMMARY` and `GITHUB_STATE` files for it inside the container and reads them back afterwards, even when the step failed. They are parsed with the official runner's rules, multi-line `NAME<<DELIMITER` values included: `GITHUB_ENV` becomes a layer between the job's env and each later step's own `env` (`NODE_OPTIONS` is refused, as on GitHub), `GITHUB_OUTPUT` fills `steps.<id>.outputs`, and `GITHUB_PATH` entries go in front of the image's `PATH`, newest first. The output itself is scanned for workflow commands with the same parser GitHub uses (`::group::`, `::debug::`, `::error file=…,line=…::`, `::warning`, `::notice`, `::stop-commands::`, `::echo::`, and the deprecated `::set-output` and `::save-state` with their warning); `::add-mask::` values and secrets become `***` in every later line, group title, annotation and step summary, for the rest of the job. A malformed command file or a disabled command (`::set-env`, `::add-path`) fails the step even when the script exits with 0, exactly as on GitHub, and problem matchers, which only turn compiler output into annotations, are reported as not supported yet instead of silently ignored.

9. **Drive the job** step by step with GitHub's rules. Each step's `if:` is evaluated with the implicit `success()` against the job's status so far, so `failure()`, `always()` and `cancelled()` steps run exactly when they would on GitHub; a step whose `if:`, `env` or script cannot be evaluated fails with the field that broke it, and a step `lcr` cannot run, such as an action, fails as *not supported* with the reason, never as a silent pass. `continue-on-error` keeps `steps.<id>.outcome` as `failure` while turning `conclusion` into `success`. `timeout-minutes` applies per step and per job (360 minutes by default): Docker cannot kill an `exec` from outside, so every step records its PID and, when its time is up or the run is cancelled, its whole process tree is frozen and killed through `/proc`, leaving nothing running in the background. A job that times out or is cancelled still runs its `always()` and `cancelled()` steps within a five-minute grace period, like the official runner, and ends as `timed_out` or `cancelled`. The job's `outputs` are evaluated at the end; one that fails to evaluate is dropped with a warning instead of failing the job. Before the container is removed, everything in the workspace is handed back to the user who owns it, so files that steps created as root can be deleted from the host.
10. **Fetch actions** the way the official runner does in its *Set up job* stage. Every `owner/repo[/path]@ref` in the job is resolved to a commit and its tarball is downloaded once per commit into `~/.cache/lcr/actions/`; a commit never changes, so it is never fetched again. Tags and branches can move (`v4` does), so they are resolved on every run, but not through the REST API: anonymous API calls are capped at 60 an hour and even a conditional request answered with `304 Not Modified` spends one, which would allow about twenty jobs an hour. Instead `lcr` reads the repository's ref advertisement over git's smart HTTP protocol (what `git ls-remote` does), picks the ref the way `git rev-parse` would (a tag wins over a branch of the same name, and an annotated tag resolves to its commit) and downloads the tarball from `codeload.github.com`; neither counts against the API limit. Only a short commit SHA, which no ref advertises, falls back to the API. Without network, the last commit seen for that version is used with a warning. An action that does not exist fails the job before its container starts, as on GitHub. Local actions (`uses: ./path`) are read from the workspace when their step is reached, because an earlier step may be the one that creates them. Each `action.yml` is parsed into a typed manifest (inputs with their defaults and `required`, outputs, and `runs` for `node12` to `node24`, `composite` and `docker`) with errors that name the field, and paths that would leave the action's folder, including through symlinks, are refused. Remote actions used inside composite actions are fetched in the same stage, down to GitHub's limit of ten nested levels, and the images of remote Docker actions are pulled or built there too.

The design decisions behind the runner as a whole (interpreting workflows instead of wrapping the official runner, polling the REST API with conditional requests instead of exposing a webhook endpoint from a home network, and reporting through check runs signed by a GitHub App, the only kind of client allowed to write them) are recorded in [`docs/decisions/`](docs/decisions/).

11. **Run JavaScript actions** with the `node` of the job image, found once when the container starts (the runner image ships Node 24). GitHub already runs `node12`, `node16` and `node20` actions on a newer Node, so the image's Node is used as long as it is not older than the one the action asks for; an image without `node`, or with an older one, makes the step fail as not supported with the reason. Remote actions are bind-mounted read-only at `/github/actions/<owner>/<repo>/<sha>`, so a step can read its action's code but never alter the cache that every job shares; local actions are already in the workspace. Inputs reach the action as `INPUT_<NAME>` (upper case, spaces as underscores, exactly as `@actions/core` reads them), taken from `with:` or from the manifest's `default`, both evaluated with the step's contexts so that defaults such as `${{ github.token }}` work; inputs the action does not declare are still passed with GitHub's *Unexpected input(s)* warning, and deprecated ones warn with their message. `GITHUB_ACTION_PATH`, `GITHUB_ACTION_REPOSITORY` and `GITHUB_ACTION_REF` are set, and `GITHUB_ACTION` gets the names GitHub generates for steps without an id (`__actions_checkout`, then `__actions_checkout_2`). `pre` scripts of remote actions run before the first step, and `post` scripts of every action whose main part ran are run after the last step in reverse order, each under its `pre-if` / `post-if` (`always()` by default) and shown as `Pre …` / `Post …` steps; whatever a phase saves with `GITHUB_STATE` reaches the later phases of the same step as `STATE_<name>`. Each phase gets its own command files, script and PID slot, so a `post` can never read what the main step left behind by mistake.
12. **Run composite actions** step by step inside the job, the way the official runner does. Their steps see the action's `inputs` (from `with:` or the evaluated `default`), their own `steps` context, `github.action_path` and `GITHUB_ACTION_PATH`, and the `env` of the step that uses the action, layered above `GITHUB_ENV` and below each inner step's own `env`. The job's `defaults.run` does not reach them and the `secrets` context does not exist there, both as on GitHub, so a composite that relies on either fails here exactly as it would there. `success()` and `failure()` inside the action follow the action's own status, which is how a cleanup step with `if: failure()` in a composite fires after one of its siblings failed even though the job was fine; `continue-on-error` works per inner step. What the inner steps write to `GITHUB_ENV` and `GITHUB_PATH` reaches every later step of the job, the action's `outputs` are evaluated from its steps when they finish, and the `timeout-minutes` of the step that uses the action stops its inner steps when it runs out. Composite actions can nest other composites, JavaScript actions (whose `post` runs at the end of the job like any other) and local actions. In the log, each inner step shows up as a heading inside the step that uses the action, as on GitHub. A local composite that uses remote actions is only known when its step is reached, after the container has started, so those actions are downloaded then and copied into the container instead of mounted (symbolic links are copied as links, never followed).
13. **Run Docker actions** (`runs.using: docker` and `uses: docker://image`) in a container of their own, next to the job's, as the official runner does with `docker run`. The action container inherits exactly the job's already-checked mounts (the workspace, and action code still read-only) and shares its network, with the same CPU, memory and process limits, unprivileged, with `no-new-privileges` and the same dropped capabilities. To make that possible the job's `RUNNER_TEMP`, its event folder and a `HOME` for actions (`/github/home`) live in anonymous volumes of the job container rather than in its layer, so both containers see the command files at the same paths and `GITHUB_OUTPUT`, `GITHUB_ENV` and `GITHUB_STATE` work unchanged, even for actions that run as a non-root user. Images from a registry are pulled when missing; actions built from a `Dockerfile` are built through the Docker API with the Dockerfile's folder as context (symbolic links are sent as links), tagged per action commit and built once: remote ones during *Set up job*, before the job container starts, so a broken image fails the job up front as on GitHub; local ones when their step is reached, once per job. Inputs arrive as `INPUT_*`, `runs.env` and `runs.args` are evaluated with the action's `inputs`, `runs.entrypoint` replaces the image's entrypoint, and `pre-entrypoint` / `post-entrypoint` run as the step's `Pre` and `Post` phases in fresh containers from the same image. For `docker://` steps, `with.args` is split on whitespace with double quotes grouping and becomes the container's arguments, and `with.entrypoint` its entrypoint. The container's `PATH` is its image's own, since `GITHUB_PATH` entries refer to the job container. An entrypoint that cannot start fails the step with exit code 127 instead of the job, and an action container is always removed: when its step ends, when it times out or is cancelled, and together with the job container that owns it.
14. **Serve caches** to `actions/cache` and `Swatinem/rust-cache` without changing them. Those actions do not store anything on the runner: they talk to GitHub's *results service*, Twirp calls in JSON that hand back signed Azure Blob Storage URLs, which the Azure SDK then uploads to (in one request up to 128 MiB, in blocks above that). `lcr` runs its own implementation of that service (the `lcr-results` crate, built on `axum`) inside the same process that runs the jobs, listening only on the gateway of the `lcr-jobs` network, on the first free port of 47100–47109 (fixed so that the firewall below can open just those), so job containers and the Docker actions that share their network can reach it and nothing else on the LAN can. Each job gets its own JWT-shaped `ACTIONS_RUNTIME_TOKEN` (random, masked in the log, revoked when the job ends) together with `ACTIONS_RESULTS_URL` and `ACTIONS_CACHE_SERVICE_V2`, and, as with the official runner, only action steps see them. Entries live in `~/.cache/lcr/results/cache/`, per repository and per ref, and follow GitHub's rules: the job's ref is searched first and then the pull request base and the default branch; each key, the primary one and then every `restore-keys` entry, matches exactly first and then as a prefix, newest first; the `version` (paths plus compression) must always match; entries are immutable, and reserving one that exists or is being uploaded is refused the way GitHub refuses it. Uploads stream to disk and are published with an atomic `rename`, so two `lcr` processes saving the same key never mix their files. `hashFiles()` works in step expressions, hashing the workspace on the host with the official runner's globbing rules and SHA-256 construction, so cache keys such as `cargo-${{ hashFiles('**/Cargo.lock') }}` change exactly when the files do.

15. **Keep package caches between runs** of the same repository, which a hosted runner forgets every time. Each job mounts named Docker volumes of its repository over the download caches of cargo (`~/.cargo/registry` and `~/.cargo/git`), npm (`~/.npm`), pip (`~/.cache/pip`) and Go (`~/go/pkg/mod` and `~/.cache/go-build`), under the `HOME` the job image declares (`/root` for images that run as root). Only caches are kept, never installations: their contents are verified by hash or version by the package manager itself and they are safe to share between concurrent jobs, so what gets built does not change, only where it is downloaded from. `~/.cargo/bin`, toolchains and build directories stay out on purpose, because they could make a job pass locally that fails on GitHub. One repository never sees another's volumes, and a cache that Docker cannot provide makes the job run without it and say so, never fail. With the volumes warm, a Go job that downloads its modules and rebuilds its build cache on every push goes from 40 to 9 seconds. `--no-dep-cache` runs from scratch, as GitHub does.
16. **Keep the disk in check.** After every run, dependency volumes and `actions/cache` entries are each trimmed to a limit (`--dep-cache-max` and `--actions-cache-max`, 20 GiB each by default) by removing the least recently used first. Docker does not record when a volume was last mounted, so `lcr` keeps that date as the modification time of an empty file per volume in `~/.cache/lcr/dep-volumes/`; cache entries already get their archive's date refreshed on every hit. Volumes mounted by a running job are never removed, and an entry is moved out of the cache with an atomic `rename` before it is deleted, so no job can find it half gone.

17. **Keep artifacts** for `actions/upload-artifact` (v4 and later) and `actions/download-artifact`, also without changing them. They use the same results service: `CreateArtifact` hands out a signed URL, the zip (or, with `archive: false`, the file as it is) is streamed to it in blocks, and `FinalizeArtifact` checks the size and the SHA-256 digest the action computed before publishing the artifact with an atomic `rename`; `ListArtifacts`, `GetSignedArtifactURL` and `DeleteArtifact` serve the download side and `overwrite: true`. Artifacts belong to the run, as on GitHub: every job of the run sees them (the run and job ids travel inside the token, which `@actions/artifact` decodes), names are unique within the run, ids only grow, and a job cannot read or write another run's artifacts. Downloads carry the stored content type and an RFC 5987 file name, so `download-artifact` unzips archives, saves raw files under their own name and verifies their digest. They are kept in `~/.cache/lcr/results/runs/<run>/` until their `retention-days` (90 days by default) and `lcr run` prints where they are when it finishes.

18. **Use the local checkout as it is.** In `lcr run` the workspace already holds the repository at the commit being tested, so an `actions/checkout` of that same repository and commit is skipped with a line in the log saying why, and its `ref` and `commit` outputs are still set. This is what lets real workflows run untouched without handing them any token. Anything the local copy cannot stand in for (another repository or ref, a sub-path, submodules, LFS) runs the real action, and once a job has its own token every checkout runs as on GitHub.
19. **Explain failures that come from the runner rather than the project.** When a step fails, its output is checked for causes that point at the environment: a command or shared library the image lacks, or a tool trying to reach a Docker daemon. The log then gets an annotation that says so, instead of leaving a bare `command not found` to decode.
20. **Keep a history that survives restarts.** Runs, jobs, steps and every log line are stored in SQLite (the `lcr-queue` crate, `rusqlite` with a bundled SQLite) as they happen, not when the job ends, so whatever a step printed before a crash or a power cut is still there. The log is stored already masked, so secrets never reach the database. Every job records the PID of the `lcr` process running it; when `lcr` starts, jobs left *in progress* by a process that no longer exists are closed as failed with an error annotation saying why, their unfinished step as cancelled, and the queued jobs of a run tied to that process as cancelled. The schema is versioned with `PRAGMA user_version` and migrated forward in transactions, and a database written by a newer `lcr` is refused instead of being damaged. The database runs in WAL mode, so the history can be read while another `lcr` writes to it.
21. **Share `concurrency` groups between runs** with GitHub's rules, kept in the same database so they outlive a restart. A group belongs to a repository and ignores case (`prod` and `Prod` are one group). At most one run, or one job, holds it at a time; a newcomer waits, and by default replaces the one that was already waiting, which is closed as cancelled without running. With `queue: max` up to 100 wait in arrival order and any beyond that are cancelled; with `cancel-in-progress` the newcomer asks for the running one to be cancelled and takes the group once its containers are gone. Claims run in an immediate SQLite transaction, so two `lcr` processes asking at the same moment can never both get the group, and a holder that finished without letting go is cleared the next time anyone looks at the group.
22. **Authenticate as a GitHub App.** Only an App can write check runs, and an App has no password: `lcr` signs a short-lived RS256 JWT with the App's private key (backdated a minute, valid for nine, as GitHub advises), trades it for an installation token and caches that token per installation, renewing it five minutes before it expires; concurrent callers share a single renewal. Each job gets its own `GITHUB_TOKEN`, an installation token narrowed to the job's repository and to the permissions its `permissions:` block asks for (the job's block wins over the workflow's; with neither, GitHub's restricted default of reading contents and packages). Requests are trimmed to what the installation was granted, since asking for more makes GitHub refuse the whole token, and every lowered permission, unknown scope or invalid value is reported. `id-token` and `models` have no App equivalent and are reported as unsupported. The token is revoked when the job ends, and tokens and keys print as `[redacted]` in any debug output.

23. **Watch repositories by polling, without spending API quota.** A home PC behind NAT cannot receive webhooks, so `lcr` reads each repository's branches, tags and open pull requests and compares them with the previous snapshot: a new or moved branch or tag is a `push`, and a pull request becomes `opened`, `synchronize` or `reopened`. Every page is requested again with the `If-None-Match` of its last `ETag`, and GitHub does not count `304 Not Modified` answers against the rate limit, so an unchanged repository costs nothing. The first poll only takes the baseline (otherwise every branch would run at start-up), and a poll that fails half-way keeps the previous state so no change is lost. Changed files come from the compare API (against the previous commit, or the default branch for a new branch) and from the pull request's file list, capped at the 300 files GitHub itself filters on.

24. **Apply `on:` filters exactly as GitHub does.** `branches`, `tags`, `paths` and their `-ignore` variants follow GitHub's filter pattern cheat sheet: `*` stops at `/`, `**` does not, `**/` also matches no directory at all, `?` and `+` repeat the previous character or `[class]`, `\` escapes, and with `!` negations the last matching pattern wins. A push of a branch is ignored when only tag filters are set (and the other way round), path filters must pass together with branch filters but are never applied to tags, `pull_request` defaults to `opened`, `synchronize` and `reopened` and filters on the base branch, and only the first 300 changed files count. A broken pattern, or a list made only of negations, is rejected when the workflow is read, with the field path (`on.push.paths[1]`).

25. **Report every job as a check run** of the GitHub App, next to GitHub's own: created *queued* when the scheduler queues the job, *in progress* when it starts and *completed* with the job's conclusion. The title says what happened in one line (`All 8 steps passed`, ``Failed at `cargo test` ``), the summary lists every step with its outcome, runner notices and the steps' `GITHUB_STEP_SUMMARY`, and the text carries the end of the log in a code block, as much as fits GitHub's 65,535 characters and saying how many earlier lines were left out. Annotations go in batches of 50, the API's limit per request; those without a file, such as the runner's own, are placed on line 1 of the workflow, as the official runner does. Anything `lcr` cannot run is a failure with its reason, never a green or grey check, and a GitHub API error is reported without stopping the job.

26. **Run on its own.** `lcr daemon` puts the pieces together: it polls the configured repositories, reads the workflows at the commit of each change straight from GitHub, applies their `on:` filters and `[skip ci]`, and runs what passes with the same engine as `lcr run`, but starting each job from an empty workspace with its own `GITHUB_TOKEN`, as GitHub does. Each run gets its id from the state database, which is also `github.run_id` and the key of its checks, so when **Re-run** is pressed on GitHub it finds the run in its history and repeats it on the same commit, with the same event and the next `run_attempt`. Runs go side by side under one global job limit, a `concurrency` group, of a workflow or of a single job, decides which of them waits or is cancelled, and a repository's snapshot is only saved once everything its changes started has finished, so nothing is lost if the daemon stops.

## Architecture

```text
local-ci-runner/
├── Cargo.toml                    workspace (edition 2024, unsafe code forbidden)
├── crates/
│   ├── lcr-workflow/             the engine core, pure Rust
│   │   ├── src/model.rs          typed model of a workflow
│   │   ├── src/parse.rs          YAML → model, with field-path errors
│   │   ├── src/action.rs         action.yml → typed manifest (node, composite, docker)
│   │   ├── src/expr/             ${{ }} values, lexer, parser, evaluator and templates
│   │   ├── src/matrix.rs         strategy.matrix expansion
│   │   ├── src/graph.rs          job stages from `needs`, cycle detection
│   │   ├── src/needs.rs          the `needs` context and the status earlier jobs leave for `if:`
│   │   ├── src/filter.rs         `on:` filter patterns (`*`, `**`, `?`, `+`, `[]`, `!`)
│   │   ├── src/trigger.rs        whether a push or pull request triggers a workflow
│   │   ├── src/cron.rs           `on.schedule` cron expressions and the last slot in a window
│   │   └── src/plan.rs           run plan: jobs, check names, runs-on, job-level `if:`, strategy settings
│   ├── lcr-exec/                 job execution in Docker
│   │   ├── src/actions.rs        resolves `uses:` to a commit, downloads and caches actions
│   │   ├── src/image.rs          runs-on labels → container images
│   │   ├── src/container.rs      job and action containers, image builds, exec with streamed output, file copy, cache volumes
│   │   ├── src/dep_cache.rs      per-repository dependency cache volumes and their least-recently-used cleanup (pure)
│   │   ├── src/context.rs        contexts, layered env and prepared run steps (pure)
│   │   ├── src/docker_action.rs  image, entrypoint and args of Docker action steps (pure)
│   │   ├── src/shell.rs          GitHub's shell templates for run steps (pure)
│   │   ├── src/file_commands.rs  GITHUB_ENV, GITHUB_OUTPUT, GITHUB_PATH, summary and state (pure)
│   │   ├── src/workflow_commands.rs  ::commands:: in the log, annotations and masking (pure)
│   │   ├── src/step.rs           runs a prepared step and collects what it left behind
│   │   ├── src/hash_files.rs     hashFiles() over the job workspace
│   │   └── src/job.rs            the job loop: if, continue-on-error, timeouts, cancellation, outputs, composite actions
│   ├── lcr-results/              the results service that cache and artifact actions talk to
│   │   ├── src/server.rs         Twirp JSON API and Azure-style blob uploads and downloads
│   │   ├── src/cache.rs          immutable on-disk cache entries, GitHub's lookup rules and size-based cleanup
│   │   ├── src/artifact.rs       per-run artifacts: unique names, growing ids, retention
│   │   ├── src/time.rs           protobuf timestamps (RFC 3339) without a date crate
│   │   ├── src/blob.rs           Put Block List parsing
│   │   └── src/token.rs          per-job runtime tokens
│   ├── lcr-queue/                the scheduler and persistent state in SQLite
│   │   ├── src/scheduler.rs      which jobs start, wait, are skipped or cancelled: needs, if, fail-fast, limits
│   │   ├── src/groups.rs         concurrency groups shared between runs: who runs, who waits, who is replaced
│   │   ├── src/schema.rs         versioned migrations
│   │   ├── src/snapshots.rs      each repository's poll snapshot, kept across restarts
│   │   ├── src/store.rs          runs and jobs with their state transitions, recovery after a crash
│   │   ├── src/listing.rs        read-only access, filtered run listing and recent totals for `lcr status`
│   │   ├── src/recorder.rs       live recording of steps and log lines from the job loop
│   │   └── src/model.rs          ids, statuses and GitHub's rule for a run's conclusion
│   ├── lcr-github/               GitHub App authentication and repository polling
│   │   ├── src/jwt.rs            RS256 app JWTs signed with the app's private key
│   │   ├── src/app.rs            installation lookup, installation and job tokens, revocation
│   │   ├── src/tokens.rs         installation tokens cached per installation and renewed before expiry
│   │   ├── src/permissions.rs    a job's `permissions:` block → app permissions, trimmed to the installation (pure)
│   │   ├── src/checks.rs         check runs: queued, in progress, completed with the log tail and annotations
│   │   ├── src/snapshot.rs       branches, tags and open pull requests, and the events between two snapshots (pure)
│   │   ├── src/fetch.rs          conditional GETs with ETags and pagination
│   │   ├── src/poll.rs           repository polling and the files each event changed
│   │   ├── src/contents.rs       a commit's workflows, message and pull request merge commit, read without a checkout
│   │   └── src/reruns.rs         re-runs asked for on GitHub, seen through the app's check suite
│   └── lcr-cli/                  the `lcr` binary
│       ├── src/checkout.rs       disposable copy of the local checkout for each job
│       ├── src/history.rs        saves each run in the history database
│       ├── src/status.rs         `lcr status`: the history as a table, one run in detail, saved logs
│       ├── src/execute.rs        the run engine shared by `lcr run` and `lcr daemon`: scheduler, jobs, checks, live log
│       ├── src/checks.rs         each job's log and result as its check run
│       ├── src/job_groups.rs     job-level concurrency groups shared between the daemon's runs
│       ├── src/github.rs         `lcr github check` and `lcr github reruns`
│       ├── src/daemon/           `lcr daemon`: TOML configuration, polling, which workflows each change runs, scheduled runs, running them, repeating re-runs, failure notices and its systemd unit
│       ├── src/size.rs           disk sizes on the command line (`20G`, `512M`)
│       ├── src/stop.rs           Ctrl+C and SIGTERM: the first cancels cleanly, the second quits
│       └── src/run.rs            `lcr run`: a workflow on the local checkout
├── docs/decisions/               architecture decision records
├── examples/daemon.toml          every daemon setting, kept valid by a test
└── tests/fixtures/               real workflows and action manifests from public repositories
```

## Requirements and installation

- Rust 1.88 or newer (edition 2024) and a C compiler: SQLite is built from source and linked in.
- For `lcr run`: a Docker daemon the current user can reach, and `git`.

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
  build (ubuntu-latest, x86_64)  [ubuntu-latest] on lcr-local/ubuntu:24.04-bc6790cbc018
  build (macos-14, aarch64)  [macos-14] unsupported: `macos-14` needs a macOS runner, which only runs on Apple hardware
  lint  [ubuntu-latest] on lcr-local/ubuntu:24.04-bc6790cbc018
stage 2
  test (ubuntu-latest, 3.11)  [ubuntu-latest] on lcr-local/ubuntu:24.04-bc6790cbc018
  test (ubuntu-latest, 3.13)  [ubuntu-latest] on lcr-local/ubuntu:24.04-bc6790cbc018
  test (macos-14, 3.11)  [macos-14] unsupported: `macos-14` needs a macOS runner, which only runs on Apple hardware
  test (macos-14, 3.13)  [macos-14] unsupported: `macos-14` needs a macOS runner, which only runs on Apple hardware
7 jobs (3 unsupported)
```

`--event` and `--ref` set the triggering event and Git ref (`push` and `refs/heads/main` by default); if the event is not one of the workflow's triggers, `lcr` says so before planning.

Each job shows the container image it will run on. `ubuntu-latest` and `ubuntu-24.04` map to `lcr`'s own image, built on the first run from a recipe shipped inside the binary (`crates/lcr-exec/images/ubuntu-24.04.Dockerfile`): `catthehacker/ubuntu:act-24.04`, which mirrors GitHub's Ubuntu runner closely enough for the common actions, plus what GitHub's runner preinstalls and that image lacks: Rust through `rustup` with `rustfmt` and `clippy`, and the shared libraries and fonts Chromium needs for Playwright or Puppeteer. It takes about 3.5 GB on disk, against some 60 GB for a full replica of the runner. The image tag carries a hash of the recipe, so a new recipe is rebuilt on its own; `ubuntu-22.04` maps to `catthehacker/ubuntu:act-22.04`. `--image LABEL=IMAGE` (repeatable) points any label at another image, for example one pinned by digest. Labels are matched case-insensitively, as GitHub does. Jobs that ask for macOS, Windows, ARM or `self-hosted` machines are reported as unsupported with the reason, never run on something else.

### Run a workflow locally

`lcr run` runs a workflow in Docker on the checkout of the current directory and streams its log. Jobs start as soon as their `needs` have finished, each in a fresh container, several at a time; when more than one can run at once, every line carries the name of its job:

```console
$ lcr run .github/workflows/pipeline.yml

▶ setup
setup |   ── Run echo 'matrix={"n":[1,2,3]}' >> "$GITHUB_OUTPUT"
setup |      ✓ success
setup |   ✓ success in 0.4s
setup |   output matrix={"n":[1,2,3]}
setup |   output version=1.2.0

▶ build (1)
▶ build (2)
▶ flaky (1)
build (1) |      build 1.2.0 n=1 index=0
build (2) |      build 1.2.0 n=2 index=1
flaky (1) |   ✓ success in 0.4s

▶ flaky (2)
flaky (2) |      error: process completed with exit code 1
flaky (2) |   ✗ failure in 0.4s

▶ flaky (3)
  cancelled by fail-fast: `flaky (2)` failed
  ✗ cancelled
(…)
▶ deploy
  skipped: a job it needs did not succeed (no `if:` means `success()`)
  – skipped

▶ report
report |      build=success flaky=failure
report |   ✓ success in 0.3s

failure (success 6 · failure 1 · cancelled 1 · skipped 1)
```

`--job ID` runs that job and every job it needs, directly or not, since those are what fill its `needs` context. `--max-jobs N` caps how many jobs run at once (by default as many as fit in half the CPU cores, between 1 and 4, since each job gets the 4 CPUs of a GitHub runner and up to 8 GiB); `strategy.max-parallel` still applies within each matrix. A single job streams its log without the prefix:

```console
$ lcr run .github/workflows/ci.yml --job build

▶ build
  image lcr-local/ubuntu:24.04-bc6790cbc018
  [lcr] using cached action `dtolnay/rust-toolchain@stable` (3900882)
  ── Run ./.github/actions/greet
     ▸ Run echo "greeting=hello ${{ inputs.who }}" >> "$GITHUB_OUTPUT"
     ▸ Run echo "said hello from $GITHUB_ACTION_PATH"
     said hello from /github/workspace/.github/actions/greet
     ✓ success
  ── Run dtolnay/rust-toolchain@stable
     ▸ Parse toolchain version
     ▸ Set $CARGO_HOME
     ▸ Install rustup if needed
     (rustup's installer output, trimmed here)
     ▸ rustup toolchain install stable
     info: syncing channel updates for stable-x86_64-unknown-linux-gnu
       stable-x86_64-unknown-linux-gnu installed - rustc 1.100.1 (20ddd0171 2026-11-25)
     ▸ rustup default stable
     ▸ Create cachekey
     ▸ Disable incremental compilation
     ▸ Enable colors in Cargo output
     ▸ Enable Cargo sparse registry
     ▸ Work around spurious network errors in curl 8.0
     ▸ rustc +stable --version --verbose
     rustc 1.100.1 (20ddd0171 2026-11-25)
     ✓ success
  ── Run echo "${{ steps.greet.outputs.greeting }}"
     hello juanmmm21
     rustfmt 1.11.0-stable (20ddd01716 2026-11-25)
     ✓ success
  ✓ success in 8.5s
```

Each job works on its own copy of the checkout: a `git clone` of the current commit on the same branch (hard links when the cache directory shares a filesystem with the repository), plus every uncommitted change, staged or not, and every new file git does not ignore. Steps see the same tree a push would give them on GitHub, `.git` included, without `target/` or `node_modules/` leaking in, and nothing they do touches your working tree. `--bind` mounts the directory itself instead, which also works outside a git repository. The repository name, commit and branch come from the checkout and its `origin` remote; `--ref`, `--event` and `--input NAME=VALUE` override them.

`--event workflow_dispatch` is how a manual run starts, and its inputs go through the same checks as GitHub's **Run workflow** form: the workflow must declare `workflow_dispatch`, undeclared inputs are rejected, required inputs need a value or a `default`, a `choice` must be one of its `options` (the first one if none is given) and a `boolean` must be `true` or `false`. In expressions, `inputs.*` keeps booleans and numbers typed, while `github.event.inputs.*` holds them as strings, as on GitHub:

```console
$ lcr run .github/workflows/deploy.yml --event workflow_dispatch --input target=qa
on.workflow_dispatch.inputs.target: `qa` is not one of the options (staging, production)
```

Groups print as headings, annotations with their file and line, and `::debug::` lines only with `--debug`. Ctrl+C cancels the run the way GitHub's cancel button does: in every running job the current step is killed, `always()` and `cancelled()` steps still run and the container is removed; jobs that had not started are marked cancelled, except later jobs whose `if:` asks for `always()` or `cancelled()`, which still run. A second Ctrl+C quits at once, and the next `lcr run` removes anything left behind. The exit status is non-zero if any job did not succeed, unless the job has `continue-on-error`. With `--bind` every job shares the same directory, so they run one at a time.

Every run is saved, with its jobs, steps and full masked log, in `$XDG_STATE_HOME/lcr/lcr.db` (by default `~/.local/state/lcr/lcr.db`); `--state-db PATH` uses another database and `--no-history` saves nothing. If an earlier `lcr run` was killed in the middle of a job, the next one marks that job as failed and says so. A database that cannot be opened never stops a run: `lcr` warns and runs the job without history.

Package caches persist between runs of the same repository in Docker volumes named `lcr-deps.<owner>.<repo>.…`, which `docker volume ls` shows; *Set up job* lists the ones a job mounts. When a run ends, the least recently used volumes and `actions/cache` entries are removed until each kind fits its limit, and `lcr` prints what it freed:

```console
removed 2 actions/cache entries, 290.8 MiB freed; 249.6 MiB left (limit 300.0 MiB)
```

`--dep-cache-max SIZE` and `--actions-cache-max SIZE` set the limits (binary units: `20G`, `512M`; 20 GiB each by default), and `--no-dep-cache` runs a job from a clean slate to check that it passes the way it would on GitHub.

### Connect a GitHub App

Reporting results as check runs and watching repositories both go through a GitHub App you create once for your own account; `lcr` never needs your personal token.

1. Open **Settings → Developer settings → GitHub Apps → New GitHub App** (`https://github.com/settings/apps/new`).
2. Give it a name that is unique on GitHub (it is the name your checks will show) and any homepage URL, such as the repository's.
3. Uncheck **Webhook → Active**: `lcr` polls GitHub, so nothing has to reach your machine.
4. Under **Repository permissions** set **Checks** to *Read and write*, and **Contents**, **Actions** and **Pull requests** to *Read-only* (**Metadata** is read-only on its own). Without *Pull requests*, GitHub answers `403 Resource not accessible by integration` when `lcr` lists the pull requests of a private repository. Workflows whose `permissions:` ask for more (publishing releases, commenting on pull requests) only get it if the app has it too; anything missing is lowered and reported, never silently granted.
5. Choose **Only on this account** and create the app. Note the **App ID** at the top of its page.
6. Under **Private keys**, generate a key and keep the downloaded `.pem` out of any repository, readable only by you:

   ```bash
   install -D -m 600 ~/Downloads/<app-name>.*.private-key.pem ~/.config/lcr/github-app.private-key.pem
   ```

7. Open **Install App**, install it on your account and pick all repositories or the ones `lcr` should build.

Then check everything end to end. `lcr github check` signs in as the app, compares its permissions with the ones above, lists every installation and its repositories, and polls each repository twice; the second poll should come back entirely as `304 Not Modified`, which costs no API quota:

```console
$ lcr github check --app-id 1234567 --repo you/your-repo
App `lcr-you` (lcr-you), id 1234567
  ok       checks: write
  ok       contents: read
  ok       metadata: read
  ok       actions: read
  ok       pull_requests: read
Installed on `you` (installation 190498838), 89 repositories
  you/your-repo: 1 branches, 0 tags, 0 open pull requests (default `main`); polling again: 4/4 answers not modified
All good: 1 repositories polled.
```

To see the checks on GitHub, run a workflow with `--checks` on a clean checkout whose commit is pushed; every job shows up on that commit as a check of your app:

```console
$ lcr run .github/workflows/ci.yml --checks --app-id 1234567
[lcr] reporting checks on https://github.com/you/your-repo/commit/eb43c13…
```

The **Re-run** buttons of those checks work without webhooks. Pressing one leaves the check untouched but puts the app's check suite on that commit back in the queue, and `lcr` polls the suite of every commit it has reported on with ETags, so a commit with nothing new costs a free `304`. GitHub does not say which button was pressed, so every `lcr` check on the commit runs again. `lcr github reruns` shows what is waiting, by default on the `HEAD` of the current checkout:

```console
$ lcr github reruns --app-id 1234567
Re-run asked for on you/your-repo@eb43c1376f8a7c54d37967f953ade150a9ab1993 (main), check suite 130032037547:
  rust (was success): lcr run 1796745420, job 0
```

GitHub's **Run workflow** button is not supported: it creates a GitHub Actions run, which either runs on GitHub's own runners or, with Actions turned off, does not exist, and the run that can be polled does not carry its inputs. Start manual runs with `lcr run --event workflow_dispatch` instead; with `--checks`, their results show up on GitHub all the same.

`--app-id` and `--key` (`--app-key` in `lcr run`) can also come from `LCR_GITHUB_APP_ID` and `LCR_GITHUB_APP_KEY`; the key defaults to `~/.config/lcr/github-app.private-key.pem`, and `lcr` warns if other users can read it. Without `--repo`, every installed repository is polled. A repository with no commits yet is simply seen as having no branches.

### Watch repositories

`lcr daemon` watches the repositories listed in `~/.config/lcr/daemon.toml` (see [`examples/daemon.toml`](examples/daemon.toml) for every setting), decides for each push, pull request and `schedule` which workflows GitHub would run, runs them in Docker and reports every job as a check run of the App on the commit. It reads those workflows from GitHub at the commit of the event, so no local checkout is needed: the pushed commit for a push and the test merge commit for a pull request, exactly as GitHub does. Commits whose message says `[skip ci]` (or `[ci skip]`, `[no ci]`, `[skip actions]`, `[actions skip]`, or a `skip-checks: true` trailer) run nothing, and pull requests with conflicts run nothing either.

```toml
app-id = 1234567

[[repo]]
name = "you/your-repo"

[[repo]]
name = "you/another-repo"
workflows = ["ci.yml"]   # only these files of .github/workflows
```

The first look at a repository only takes a snapshot of its branches, tags and pull requests, which is kept in the state database so that what is pushed while the daemon is stopped is still seen. From then on, each triggered workflow runs with the same engine as `lcr run`:

```console
$ lcr daemon
lcr daemon: watching 2 repositories every 60 s
you/your-repo: push to refs/heads/main (5d95e4c)
  run        .github/workflows/ci.yml — CI (1 job)
you/your-repo#1 CI on refs/heads/main: checks on https://github.com/you/your-repo/commit/5d95e4c…
you/your-repo#1 rust |   ── Run actions/checkout@v7
…
you/your-repo#1 rust |   ✓ success in 32.0s
you/your-repo#1 success (success 1)
```

Unlike `lcr run`, each job starts from an empty workspace, as on GitHub, and its own `actions/checkout` downloads the code with the job's `GITHUB_TOKEN`. Pull requests run on GitHub's test merge commit (`refs/pull/<n>/merge`) and their checks show up on the head of the branch. Several runs go at once, and `max-jobs` caps the jobs of all of them together. Pull requests from forks and Dependabot branches get a read-only token, no secrets and no dependency cache. A repository's snapshot is only saved once every run its changes started has finished, so a daemon stopped half-way runs those changes again when it comes back, and a change it cannot handle yet (a pull request whose merge commit GitHub is still preparing, or GitHub being unreachable) is retried on the next poll. Ctrl+C or SIGTERM cancels the running jobs, letting their `always()` steps run, closes their checks as cancelled and closes the runs still waiting for a concurrency group; a second signal quits at once.

Workflows with `on: schedule` run too, on the latest commit of the default branch as on GitHub, with their checks on that commit and `github.event.schedule` set to the cron that fired. Cron expressions follow GitHub's POSIX syntax in UTC (`*`, lists, ranges, steps, `JAN`–`DEC` and `SUN`–`SAT`); a broken one makes the workflow invalid, naming `on.schedule[0].cron`. Unlike GitHub, a slot is not lost when the machine was off: the daemon keeps, per cron, how far it has looked, and on start it runs a missed slot **once**, however many were missed (three days off are one deploy, not three). A cron that appears in a new commit waits for its next slot instead of catching up on hours before it existed:

```console
you/your-site: schedule `17 5 * * *` at 2026-12-10 05:17 UTC, missed while lcr was not running (main at 24660bb)
  run        .github/workflows/deploy.yml — Build & deploy (1 job)
```

The **Re-run** buttons of its checks work too. For a week after a run, the daemon keeps polling the app's check suite on its commit (a free `304` while nothing changes, and it picks those commits up again after a restart), and when a re-run is asked for it repeats every `lcr` run on that commit from the state database: the workflow as it was at that commit, the same event payload, and `github.run_attempt` one higher. A pull request from a fork is still treated as one when it runs again.

```console
you/your-repo: re-run requested on 685adf7
  re-run       .github/workflows/ci.yml — CI (run 1, attempt 2)
you/your-repo#2 CI on refs/heads/main (attempt 2): checks on https://github.com/you/your-repo/commit/685adf7…
```

A workflow-level `concurrency` group is shared between the daemon's runs with GitHub's rules. The group is evaluated with the run's `github` context and claimed before any job starts. A newer run waits for the one holding the group and replaces any run that was already waiting, which ends as a cancelled check that names the newer run. With `cancel-in-progress` the newer run first cancels the running one and starts once its containers are gone. The common `ci-${{ github.ref }}` pattern therefore behaves as on GitHub when two pushes land on the same branch:

```console
you/your-repo#2 cancels run 1: newer in the concurrency group `ci-refs/heads/main` with cancel-in-progress
you/your-repo#2 waiting: another run holds the concurrency group `ci-refs/heads/main`
you/your-repo#1 cancelled (cancelled 1)
you/your-repo#2 its turn in the concurrency group: starting
```

A job-level `concurrency` group follows the same rules across runs. Before its container starts, a job such as `deploy` with `concurrency: deploy-prod` claims the group: it waits (its check stays queued) while a job from another run holds it, replaces a job that was already waiting, and with `cancel-in-progress` cancels the running one first. A job and a whole run can share a group too, since groups belong to the repository. A job whose own run already holds that group as its workflow-level group simply goes ahead instead of waiting for itself.

With `--dry-run` it only says what it would run; `--once` polls every repository once, waits for the runs it starts and exits:

```console
$ lcr daemon --dry-run --once
lcr daemon (dry run): watching 2 repositories every 60 s; nothing is run
as many jobs at once as fit in half the CPU cores; dependency caches up to 20.0 GiB; actions/cache up to 20.0 GiB; ubuntu-latest on lcr-local/ubuntu:24.04-bc6790cbc018
you/your-repo: push to refs/heads/main (75c58c4)
  would run  .github/workflows/ci.yml — CI (1 job)
you/another-repo: push to refs/heads/main (00c8a70)
  nothing to run: the commit message says `[skip ci]`, so GitHub does not run its workflows either
```

A dry run never marks a change as handled, so the same changes are still there for a later run. Configuration mistakes name the field, such as `repo[1].workflows[0]`, and unknown keys are errors rather than silently ignored.

### Give jobs their secrets

Workflows that read `secrets.NAME` (a deploy token, an API key) get them from a TOML file per repository, named by `secrets` in its `[[repo]]` table. It holds one `NAME = "value"` per line (triple quotes for multi-line values such as keys) and must be readable by you alone, like an SSH key: a file other users can read is refused, and so are names GitHub would refuse (`GITHUB_` prefix, leading digit, other characters), empty values and duplicates that differ only in case.

```toml
[[repo]]
name = "you/your-site"
secrets = "~/.config/lcr/secrets/your-site.toml"   # chmod 600
```

Only code from the repository itself gets them, which is GitHub's rule: pushes and pull requests from its own branches. A pull request from a fork never does, and neither does a Dependabot branch, whose new dependency nobody has reviewed yet; both also get a read-only `GITHUB_TOKEN` and no dependency cache, which is shared by every branch of the repository. For them the file is not even opened. Every job's log and check say which secrets it got, by name, or why it got none (`repository secrets withheld: pull request from a fork`). The values are added to the job's mask before its first step, so they show up as `***` in the log, the check and the history, and they only reach a step that asks for them through an expression, as on GitHub. The file is read again for every run, so changing a secret needs no restart, and a file that cannot be read stops the run with a failed check that says why instead of running it without them.

`lcr run --secrets-file PATH` takes the same file for a local run.

### Run it as a service

`lcr daemon install` writes a systemd user unit, `~/.config/systemd/user/lcr.service`, that runs the installed `lcr` with your configuration. It refuses a configuration that does not load, so a broken file shows up now rather than in the journal, and it never replaces a unit that differs from the one it would write unless asked with `--force`. It only writes the file; enabling it is up to you, since from then on the daemon reports checks on your repositories:

```console
$ lcr daemon install
wrote /home/you/.config/systemd/user/lcr.service
it runs `/home/you/.cargo/bin/lcr` on 2 repositories
next:
  systemctl --user daemon-reload
  systemctl --user enable --now lcr.service
  loginctl enable-linger "$USER"   # keep it running without an open session
  journalctl --user -u lcr.service -f
```

Run it from the binary that `cargo install` put in `~/.cargo/bin`: one under `target/` changes with every build and disappears with `cargo clean`, and `install` warns about it. `systemctl --user stop lcr` sends SIGTERM, which the daemon handles like Ctrl+C: on this repository's CI, stopped half-way through its job, the service was down in about two seconds, the job's check on GitHub ended as cancelled and no container was left. systemd waits up to two minutes for cleanup steps before killing it, and only the daemon gets that SIGTERM (`KillMode=mixed`). Any container left after a kill is removed on the next start. Since the snapshot was not saved, the change that was cut short runs again and gets a new check. The unit restarts the daemon 30 seconds after a failure, for example when Docker is not up yet at login. It has no ordering on `docker.service`, because a user manager cannot see system units.

### Keep jobs off your network

Jobs need the internet (packages, actions), but nothing else: not your router, not the other machines at home, not the services of the machine running them, not your Tailscale network. Workflows of public repositories include pull requests from forks, which is code written by strangers. `lcr` runs without root, so it cannot set firewall rules itself; `lcr daemon firewall` prints them, as an nftables table of its own (`inet lcr`) for traffic coming in on the `lcr0` interface:

- traffic the machine would route on is rejected towards private ranges (10/8, 172.16/12, 192.168/16), CGNAT (100.64/10, where Tailscale addresses live), link-local, loopback, reserved ranges and multicast; IPv6 is dropped; DNS stays open, since Docker may forward a job's lookups to the machine's resolvers from the job's network;
- traffic to the machine itself, on any of its addresses, is rejected except the results service ports, 47100–47109.

The table runs just before Docker's own rules and only ever rejects job traffic, so Docker's networking is untouched; a rejected connection fails at once instead of timing out. Loading it twice replaces it, and `nft -f` applies all of it or nothing.

```console
$ lcr daemon firewall | sudo nft -f -          # now, until the next reboot
$ lcr daemon firewall --unit | sudo tee /etc/systemd/system/lcr-firewall.service >/dev/null
$ sudo systemctl daemon-reload && sudo systemctl enable --now lcr-firewall.service
```

The unit carries the rules inside it and starts before `docker.service`, so no job starts unprotected after a reboot; stopping it removes the table. `cargo test -p lcr-cli --test firewall -- --ignored` checks the rules without touching the host's network: it loads them in a disposable container that mocks the machine with network namespaces (a job network on `lcr0`, a home network, the internet, a home and a Tailscale address) and probes from the job side, before and after.

### Get told when a run fails

Give the daemon a command in a `[notify]` table and it runs it whenever a run fails or times out, including a workflow that could not even be planned. Cancelled runs do not count. The command gets a JSON notice on its standard input, so it can send it on however you like: a chat bot, a desktop notification, an email. lcr knows nothing about any of them:

```toml
[notify]
command = ["/usr/local/bin/ci-alert", "--from", "lcr"]   # no shell; the first item is the program
timeout = 30                                              # seconds before it is stopped
```

The notice comes from the history, like `lcr status`: the jobs that broke the run (failures allowed by `continue-on-error` are left out), the first step that failed in each, and up to five of its errors, already masked:

```json
{
  "version": 1,
  "event": "run_failed",
  "run": 1,
  "repository": "you/demo",
  "workflow": "Demo",
  "workflow_path": ".github/workflows/ci.yml",
  "event_name": "push",
  "git_ref": "refs/heads/master",
  "branch": "master",
  "sha": "444de014b4e7c586234bda857e8d0037f2befba3",
  "conclusion": "failure",
  "attempt": null,
  "from_fork": false,
  "checks_url": "https://github.com/you/demo/commit/444de014b4e7c586234bda857e8d0037f2befba3/checks",
  "reason": null,
  "jobs": [
    {
      "name": "test",
      "conclusion": "failure",
      "step": "Tests",
      "errors": [
        "error: expected 3, got 4 (src/app.py:12)",
        "error: process completed with exit code 1"
      ]
    }
  ],
  "status_command": "lcr status 1"
}
```

`branch` reads `#7` for a pull request, `attempt` counts the daemon's re-runs (it is `null` for a run started with `lcr run`, as here), `reason` explains a run with no jobs, and `version` changes only if a field changes in a way that would break a reader. The daemon waits for the command in a separate thread, up to its timeout, so the outcome lands in the journal; a notice that fails is logged and never touches the run or its checks. `lcr daemon notify RUN` sends the notice of a saved failed run, which is the easy way to try a new command, and `--print` only shows the JSON.

### Check the history

Everything `lcr run` and the daemon run is kept in the history database, so `lcr status` answers "what has the runner been doing?" without reading the journal. It opens the database read-only, which makes it safe to use while the daemon is writing to it:

![lcr status listing the last deploys of a website (from a push, a manual dispatch and the daily schedule) and the detail of a CI run started by the daemon, with every step and its time](docs/images/lcr-status.png)

The header counts what is queued or running now and how the last day's runs ended. `--repo NAME` (with or without the owner) and `--failed` narrow the list, and `-n` sets its length. Give a run number to see where it went wrong: every job with its steps and times, error annotations under the step that raised them, what was not supported and why, and whether the daemon started it (with the attempt, so re-runs show up) or someone ran `lcr run`. Here, a small demo workflow, run with its own history, whose second matrix leg fails:

```console
$ lcr status 1 --state-db demo.db
run #1  ✗ failure
  repository  local/lcr-status-demo
  workflow    Demo  (.github/workflows/ci.yml)
  event       push on refs/heads/master
  commit      029b9754813f18fafdb2f6e201ca3ffd7cf3a036
  started by  lcr run
  queued      2026-12-09 20:42 UTC (just now)
  took        820ms

jobs
  ✓ build  [ubuntu-latest]  441ms
      ✓ Run echo "compiling"  64ms
  ✓ test (3.11)  [ubuntu-latest]  336ms
      ✓ Tests  68ms
  ✗ test (3.12) (failure)  [ubuntu-latest]  347ms
      ✗ Tests  67ms
          error: expected 3, got 4 (src/app.py:12)
          error: process completed with exit code 1
```

`lcr status 1 --log` prints the saved log of the failed jobs (all of them if none failed), and `--job` picks one by its check name or its key under `jobs:`. Colours are only used on a terminal and never with `NO_COLOR` set. Times are shown in UTC, since lcr carries no time-zone database.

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

// Does a push to main that only touches the README trigger it?
let files = vec!["README.md".to_owned()];
let event = lcr_workflow::TriggerEvent::push("refs/heads/main", Some(&files));
println!("{:?}", workflow.on.decide(&event)?);

// The inputs of a manual run, checked and typed as GitHub does.
let given = indexmap::IndexMap::from([("debug".to_owned(), "true".to_owned())]);
let inputs = lcr_workflow::resolve_dispatch_inputs(&workflow.on, &given)?;
println!("{:?}", inputs.context);
```

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The results service is tested over real HTTP on `127.0.0.1` as part of the normal suite: block and single-shot uploads, prefix restores, branch fallback, immutability and token revocation. GitHub App authentication is tested the same way against a fake GitHub API that verifies the JWT signature with the public key: installation lookup, token reuse and renewal at the five-minute mark, one renewal for many concurrent callers, job tokens limited to one repository with trimmed permissions, revocation, and GitHub's error messages passed through. Listing the app, its installations and their repositories (paged by 100) is tested the same way, and so are check runs, against a fake that enforces GitHub's limits: a check going from queued to completed, 120 annotations split into batches of 50, a 30,000-line log trimmed to its end, and GitHub's refusal of an unknown commit. Polling is tested against a fake API that answers `304` when the `ETag` matches and pages pull requests through `Link` headers: the baseline, an empty repository that answers `409` until its first push, an unchanged repository costing only `304`s, pushes, tags, synchronized and fork pull requests with their changed files run through a real workflow's filters, and a failed poll that loses nothing. The RSA key in `crates/lcr-github/tests/fixtures` was generated for those tests and is not used anywhere else. Tests that need a Docker daemon are marked `#[ignore]`, so the commands above pass on any machine; run them on purpose with `cargo test -p lcr-exec -- --ignored`. A few also reach GitHub to download real actions (`actions/checkout`, `dtolnay/rust-toolchain`). They cover the job loop end to end too: conditions and `continue-on-error`, a step timeout that must leave no process alive, a job timeout and a cancellation that still run their cleanup steps, files created by steps that the host must be able to delete afterwards, local actions created by an earlier step, a missing remote action that must fail the job before anything runs, a JavaScript action with inputs, outputs, masks and a `post` that reads its saved state, the real `actions/checkout` running from its read-only mount, composite actions nested in each other with inputs, outputs, `failure()` cleanup and a timeout, a local composite whose `actions/checkout` is downloaded mid-job, the real `dtolnay/rust-toolchain` installing Rust, a local Docker action built from its `Dockerfile` with inputs, args, outputs, saved state and a `post-entrypoint`, `docker://` steps sharing the workspace, event and `HOME`, a Docker step that times out and must leave no container behind, an image that cannot be pulled failing the job setup, GitHub's own `actions/hello-world-docker-action`, and the real `actions/cache` saving a cache in one job, restoring it in the next and falling back to `restore-keys` when the lock file changes, with the runtime token masked. Package cache volumes are checked the same way: what one job leaves in `~/.npm` and `~/.cargo/registry` is there for the next job of the same repository, a job of another repository does not see it, and a binary installed in `~/.cargo/bin` does not carry over. Most use `alpine:3`, a few megabytes, which has no bash or node and so also exercises the `sh` fallback and the missing-Node report; the rest run on the real `catthehacker/ubuntu:act-24.04` image (about 570 MB on first pull).

The workspace forbids `unsafe` and denies `unwrap` / `expect` outside tests: malformed input is always an error value, never a panic, and the expression parser caps nesting depth so hostile input cannot overflow the stack. CI runs the three commands above and then validates its own workflow and every fixture with `lcr check`.

The scheduler's rules are unit tests with no Docker: needs results and outputs, skipped and failed dependencies against `always()` and `failure()`, a matrix built from an earlier job's outputs, `max-parallel` and the global limit, `fail-fast` with and without `continue-on-error`, cancellation that still runs `always()` jobs, and `--job` pulling in what a job needs. `cargo test -p lcr-cli --test scheduler -- --ignored` then runs a whole pipeline of that shape through `lcr run` in Docker and checks every job in its history.

The compatibility suite runs the real workflows in `tests/fixtures`, unchanged, against pinned clones of their public repositories: `cargo test -p lcr-cli --test compat -- --ignored --test-threads 1`. Python with a version matrix, Go with the race detector, Rust with `actions/cache` or `Swatinem/rust-cache`, and Node with the npm cache all pass as they do on GitHub. So do a Python and Rust lint job that calls `cargo clippy` without installing Rust, and a WebAssembly site whose 90 Playwright tests drive Chromium, axe accessibility checks included, both thanks to `lcr`'s image. The jobs that cannot pass are pinned down too, each with the explanation `lcr` gives: macOS matrix entries and a step that needs Docker inside the job. Each case also checks that the run landed in its history database, completed, with the right conclusion and a log for every job.

## Troubleshooting

- **`unknown key` on a workflow GitHub accepts.** The parser rejects keys it does not know, as GitHub does. If GitHub has added a new key, it needs to be added to the lists at the top of `crates/lcr-workflow/src/parse.rs`; until then the error points at the exact field.
- **An `if:` condition is always true.** Mixing text and expressions (`if: ${{ a }} && b`) produces a string, and any non-empty string is true. This matches GitHub's behaviour; write the whole condition inside one `${{ }}` or leave the braces out.
- **`unrecognized named-value`.** Only GitHub's contexts exist (`github`, `env`, `vars`, `job`, `jobs`, `steps`, `runner`, `secrets`, `strategy`, `matrix`, `needs`, `inputs`); anything else is a typo, and GitHub rejects it too.
- **`lcr run --job X` also runs other jobs.** Those are the jobs X needs, directly or through others: its `needs` context holds their results and outputs, and running X with an empty one would be pretending.
- **A job is `skipped` although nothing failed.** A job it needs was skipped (its `if:` was false), and a job without `if:` only runs when everything before it succeeded, as on GitHub. Use `if: ${{ !failure() && !cancelled() }}` or `always()` to run it anyway.
- **A job output is missing with `skipped: it contains a secret`.** Outputs that contain a masked value never leave the job, as on GitHub, so they do not reach other jobs through `needs`.
- **A step fails as `not supported`.** The step uses something `lcr` does not execute, such as a JavaScript action on an image without a recent enough `node`. Inside a composite action the step that uses it fails, and the reason names the inner step. The job fails at that step on purpose, with the reason in the log and in the summary, rather than reporting a success it did not earn; the workflow itself never needs changing.
- **`unable to resolve action … rate limit is used up`.** Only actions pinned to a short commit SHA (`@11bd719`) use the REST API, whose anonymous limit is 60 requests an hour. Pin to the full 40-character SHA, a tag or a branch instead; versions seen before keep working from the cache.
- **`actions/checkout` shows as `skipped` in `lcr run`.** The workspace already is the local checkout (uncommitted changes included), so a checkout of the same repository and commit is not run and the log says so; it would need a job token that only a GitHub App can issue. A checkout of another repository, another ref, a sub-path or with submodules or LFS does run for real, and a notice names the inputs that prevented the skip; without a token it then fails with `Input required and not supplied: token`.
- **A failed step ends with `… is not installed in the job image` or `the shared library … is missing`.** GitHub's hosted runners preinstall far more than `lcr`'s image (several language toolchains, databases, cloud CLIs). Install the tool in the workflow, or map the label to a fuller image with `--image ubuntu-latest=catthehacker/ubuntu:full-24.04` (about 19 GB to download and 60 GB on disk).
- **The first run stops at `building the lcr image from its recipe`.** It downloads `act-24.04`, Rust and the Chromium libraries once, which takes a few minutes; later runs reuse the image. To refresh it, `docker rmi` it and the next run builds it again.
- **A step fails with `this step needs a Docker daemon inside the job`.** It runs `docker` itself (`PyO3/maturin-action` does, for its manylinux images). Jobs never get the Docker socket, since it would hand them the whole machine, so these steps are not supported.
- **`unrecognized named-value: 'secrets'` inside a composite action.** Composite actions have no `secrets` context on GitHub either; the workflow has to pass the secret in through an input.
- **`could not pull the image of docker://…`.** Images are pulled anonymously; one from a private registry, or a typo in the name, fails the job setup with Docker's own message.
- **A Docker action ends with `exec /entrypoint.sh failed: Permission denied` and exit code 126.** The script its `ENTRYPOINT` (or `pre-entrypoint` / `post-entrypoint`) points at is not executable inside the image; GitHub fails the same way. Mark it executable in the repository or with `RUN chmod +x` in the `Dockerfile`.
- **`can't find action.yml` for a local action.** `uses: ./path` is read from the workspace when the step starts, so the folder must exist by then, either in the repository or created by an earlier step.
- **`Failed to restore` / `Failed to save` warnings from a cache action.** The action could not reach the results service. `lcr` serves it on the gateway of the `lcr-jobs` network (`docker network inspect lcr-jobs` shows it); a firewall that blocks traffic from the `lcr0` interface to the host stops it, and the job carries on uncached, as it would on GitHub when the cache service is down. Allow incoming TCP from `lcr0` to ports 47100–47109 (the table from `lcr daemon firewall` does); if all ten are taken by other processes, the log says the service could not listen.
- **"The Docker network `lcr-jobs` for jobs cannot be used".** A network with that name exists but was not created by `lcr` (another driver, IPv6, inter-container traffic allowed or another bridge name), and jobs refuse to run less isolated than intended. Remove it with `docker network rm lcr-jobs` when no job is running and `lcr` creates the right one on the next job.
- **`download-artifact` with `github-token` or `run-id` fails.** Those inputs read another run's artifacts through GitHub's public REST API, which knows nothing about the runs `lcr` keeps locally, so the step fails with the API's answer. Without them it downloads from the current run through `lcr`.
- **`an artifact named … already exists in this run`.** Artifact names are unique per run, as on GitHub; use a different name per job (for example with the matrix values) or `overwrite: true`.
- **A job shows as `expanded later` in `lcr plan`.** Its matrix reads `needs.*.outputs`, which only exist after those jobs run. `lcr run` expands it as soon as they finish.

## License

[MIT](LICENSE)

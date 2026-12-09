//! `lcr github check`: comprueba la GitHub App de punta a punta contra GitHub (clave, permisos,
//! instalaciones y un sondeo de cada repo), para saber que el demonio podrá trabajar.
//! `lcr github reruns`: enseña las re-ejecuciones pedidas desde GitHub en unos commits, con el
//! mismo sondeo que usará el demonio (ADR 0015).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use lcr_github::{
    AppCredentials, DEFAULT_API_URL, GithubApp, InstallationTokens, RepoPoller, RerunWatcher,
};

use crate::checkout::inspect;

/// Lo que la guía del README pide a la App: escribir checks y leer el código, los metadatos,
/// las ejecuciones y los pull requests (sin este último, GitHub da 403 al listar los de un repo
/// privado).
const RECOMMENDED: &[(&str, &str)] = &[
    ("checks", "write"),
    ("contents", "read"),
    ("metadata", "read"),
    ("actions", "read"),
    ("pull_requests", "read"),
];

pub struct CheckArgs {
    pub app_id: String,
    pub key: PathBuf,
    pub api_url: Option<String>,
    /// Sondear solo estos repos (`dueño/nombre`); vacío, todos los instalados.
    pub repos: Vec<String>,
}

/// Ruta por defecto de la clave: `$XDG_CONFIG_HOME/lcr/github-app.private-key.pem`.
pub fn default_key_path() -> PathBuf {
    config_home().join("lcr").join("github-app.private-key.pem")
}

/// `$XDG_CONFIG_HOME`, o `~/.config` si no está o no es absoluta (como pide la especificación XDG).
pub fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
}

pub struct RerunsArgs {
    pub app_id: u64,
    pub key: PathBuf,
    pub api_url: Option<String>,
    pub repo: Option<String>,
    pub commits: Vec<String>,
    pub workspace: PathBuf,
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the async runtime: {error}"))
}

pub fn check(args: &CheckArgs) -> Result<(), String> {
    runtime()?.block_on(check_async(args))
}

pub fn reruns(args: &RerunsArgs) -> Result<(), String> {
    runtime()?.block_on(reruns_async(args))
}

/// Un SHA entero: el sondeo pregunta por commits concretos, no por ramas que se mueven.
fn full_sha(text: &str) -> Result<String, String> {
    let sha = text.trim().to_ascii_lowercase();
    if sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(sha)
    } else {
        Err(format!(
            "--commit `{text}`: expected a full 40-character commit SHA"
        ))
    }
}

async fn reruns_async(args: &RerunsArgs) -> Result<(), String> {
    let (repo, commits) = match (&args.repo, args.commits.is_empty()) {
        (Some(repo), false) => (repo.clone(), args.commits.clone()),
        _ => {
            let checkout = inspect(&args.workspace)?;
            let repo = match (args.repo.clone(), checkout.repository) {
                (Some(repo), _) | (None, Some(repo)) => repo,
                (None, None) => {
                    return Err(format!(
                        "{}: `origin` is not a GitHub repository; pass --repo OWNER/NAME",
                        checkout.root.display()
                    ));
                }
            };
            let commits = if args.commits.is_empty() {
                vec![checkout.sha]
            } else {
                args.commits.clone()
            };
            (repo, commits)
        }
    };
    let commits = commits
        .iter()
        .map(|commit| full_sha(commit))
        .collect::<Result<Vec<_>, _>>()?;
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| format!("--repo `{repo}`: expected OWNER/NAME"))?;

    let pem = read_key(&args.key)?;
    let credentials = AppCredentials::from_pem(args.app_id.to_string(), &pem)
        .map_err(|error| error.to_string())?;
    let api_url = args.api_url.as_deref().unwrap_or(DEFAULT_API_URL);
    let app = Arc::new(GithubApp::new(credentials, api_url).map_err(|error| error.to_string())?);
    let installation = app
        .repo_installation(owner, name)
        .await
        .map_err(|error| error.to_string())?;
    let token = InstallationTokens::new(app.clone())
        .token(installation.id)
        .await
        .map_err(|error| error.to_string())?;

    let mut watcher = RerunWatcher::new(app.clone(), owner, name, args.app_id);
    let now = app.now();
    for commit in &commits {
        watcher.watch(commit, now);
    }
    let report = watcher
        .poll(&token)
        .await
        .map_err(|error| error.to_string())?;
    for gone in &report.gone {
        println!("{repo}@{gone}: GitHub does not know this commit");
    }
    if report.requests.is_empty() {
        println!(
            "No re-run asked for on {repo} at {} commit(s).",
            commits.len() - report.gone.len()
        );
        return Ok(());
    }
    for request in &report.requests {
        let branch = request
            .head_branch
            .as_deref()
            .map(|branch| format!(" ({branch})"))
            .unwrap_or_default();
        println!(
            "Re-run asked for on {repo}@{}{branch}, check suite {}:",
            request.head_sha, request.suite_id
        );
        for check in &request.checks {
            let conclusion = check.conclusion.as_deref().unwrap_or("none");
            match check.lcr_job() {
                Some(job) => println!(
                    "  {} (was {conclusion}): lcr run {}, job {}",
                    check.name, job.run_id, job.unit
                ),
                None => println!("  {} (was {conclusion}): not created by lcr", check.name),
            }
        }
    }
    Ok(())
}

pub fn read_key(path: &Path) -> Result<Vec<u8>, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(path)
            .map_err(|error| format!("{}: cannot read the private key: {error}", path.display()))?;
        if metadata.permissions().mode() & 0o077 != 0 {
            eprintln!(
                "warning: {} can be read by other users; run `chmod 600` on it",
                path.display()
            );
        }
    }
    std::fs::read(path)
        .map_err(|error| format!("{}: cannot read the private key: {error}", path.display()))
}

async fn check_async(args: &CheckArgs) -> Result<(), String> {
    let pem = read_key(&args.key)?;
    let credentials =
        AppCredentials::from_pem(&args.app_id, &pem).map_err(|error| error.to_string())?;
    let api_url = args.api_url.as_deref().unwrap_or(DEFAULT_API_URL);
    let app = Arc::new(GithubApp::new(credentials, api_url).map_err(|error| error.to_string())?);

    let info = app
        .app_info()
        .await
        .map_err(|error| format!("the app could not authenticate: {error}"))?;
    println!("App `{}` ({}), id {}", info.name, info.slug, args.app_id);
    let mut problems = 0usize;
    for (scope, wanted) in RECOMMENDED {
        let granted = info.permissions.get(*scope).map(String::as_str);
        let enough = matches!(
            (granted, *wanted),
            (Some("write"), _) | (Some("read"), "read")
        );
        let shown = granted.unwrap_or("none");
        if enough {
            println!("  ok       {scope}: {shown}");
        } else {
            problems += 1;
            println!("  missing  {scope}: {shown}, needs {wanted}");
        }
    }

    let installations = app
        .installations()
        .await
        .map_err(|error| error.to_string())?;
    if installations.is_empty() {
        println!("The app is not installed anywhere yet: open its page on GitHub, `Install App`.");
        return Err("nothing to poll".to_owned());
    }
    let tokens = InstallationTokens::new(app.clone());
    let mut polled = 0usize;
    for installation in &installations {
        let token = tokens
            .token(installation.id)
            .await
            .map_err(|error| error.to_string())?;
        let repositories = app
            .installation_repositories(&token)
            .await
            .map_err(|error| error.to_string())?;
        println!(
            "Installed on `{}` (installation {}), {} repositories",
            installation.account,
            installation.id,
            repositories.len()
        );
        for repository in &repositories {
            let wanted = args.repos.is_empty()
                || args
                    .repos
                    .iter()
                    .any(|repo| repo.eq_ignore_ascii_case(repository));
            if !wanted {
                println!("  {repository}");
                continue;
            }
            let Some((owner, name)) = repository.split_once('/') else {
                continue;
            };
            let mut poller = RepoPoller::new(app.clone(), owner, name);
            let first = poller.poll(&token).await;
            let second = poller.poll(&token).await;
            match (first, second, poller.snapshot()) {
                (Ok(_), Ok(again), Some(snapshot)) => {
                    polled += 1;
                    println!(
                        "  {repository}: {} branches, {} tags, {} open pull requests \
                         (default `{}`); polling again: {}/{} answers not modified",
                        snapshot.branches.len(),
                        snapshot.tags.len(),
                        snapshot.pulls.len(),
                        snapshot.default_branch,
                        again.not_modified,
                        again.requests
                    );
                }
                (Err(error), _, _) | (_, Err(error), _) => {
                    problems += 1;
                    println!("  {repository}: polling failed: {error}");
                }
                (Ok(_), Ok(_), None) => {}
            }
        }
    }
    for repo in &args.repos {
        let installed = installations.iter().any(|installation| {
            repo.split_once('/')
                .is_some_and(|(owner, _)| owner.eq_ignore_ascii_case(&installation.account))
        });
        if !installed {
            problems += 1;
            println!("  {repo}: the app is not installed on its account");
        }
    }
    if problems > 0 {
        return Err(format!("{problems} problem(s) found"));
    }
    println!("All good: {polled} repositories polled.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_full_shas_are_watched() {
        let sha = "EB43C1376F8A7C54D37967F953ADE150A9AB1993";
        assert_eq!(
            full_sha(sha).as_deref(),
            Ok(sha.to_ascii_lowercase().as_str())
        );
        assert!(full_sha("eb43c13").is_err());
        assert!(full_sha("main").is_err());
        assert!(full_sha(&"g".repeat(40)).is_err());
    }
}

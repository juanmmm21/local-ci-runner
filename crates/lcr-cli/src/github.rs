//! `lcr github check`: comprueba la GitHub App de punta a punta contra GitHub (clave, permisos,
//! instalaciones y un sondeo de cada repo), para saber que el demonio podrá trabajar.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use lcr_github::{AppCredentials, DEFAULT_API_URL, GithubApp, InstallationTokens, RepoPoller};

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
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    config.join("lcr").join("github-app.private-key.pem")
}

pub fn check(args: &CheckArgs) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the async runtime: {error}"))?;
    runtime.block_on(check_async(args))
}

fn read_key(path: &Path) -> Result<Vec<u8>, String> {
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

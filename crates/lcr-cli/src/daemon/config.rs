//! Configuración de `lcr daemon` en TOML: la App, cada cuánto sondear, los límites y los repos
//! que vigila. Se lee entera y se valida al arrancar; un error dice el campo
//! (`repo[2].workflows[0]`) en vez de fallar a mitad de la noche.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use indexmap::IndexMap;
use lcr_exec::ImageMap;
use serde::Deserialize;

use crate::daemon::notify::{DEFAULT_NOTIFY_TIMEOUT_SECS, NotifyConfig};
use crate::size::parse_size;

pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 60;
/// Por debajo, 50 repos con 4 peticiones cada uno se comen la cuota por hora de la App aunque
/// las respuestas 304 no cuenten (las de un repo que cambia sí cuentan).
pub const MIN_POLL_INTERVAL_SECS: u64 = 15;
const DEFAULT_CACHE_MAX: &str = "20G";

/// Un repo vigilado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoConfig {
    pub owner: String,
    pub name: String,
    /// Solo estos ficheros de `.github/workflows` (`ci.yml`); vacío, todos.
    pub workflows: Vec<String>,
    /// Fichero de secretos del repo (ADR 0026). Se lee en cada ejecución de confianza, así que
    /// cambiarlo no pide reiniciar; las de forks y Dependabot ni lo abren.
    pub secrets: Option<PathBuf>,
}

impl RepoConfig {
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// Si el demonio se ocupa del workflow de ese fichero.
    pub fn watches_workflow(&self, file_name: &str) -> bool {
        self.workflows.is_empty() || self.workflows.iter().any(|wanted| wanted == file_name)
    }
}

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub app_id: u64,
    pub app_key: PathBuf,
    pub api_url: Option<String>,
    pub poll_interval: Duration,
    /// `None`: lo de serie de `lcr run` (los jobs de 4 CPU que caben en medio PC).
    pub max_jobs: Option<usize>,
    /// `None`: sin caché de dependencias entre ejecuciones.
    pub dep_cache_max: Option<u64>,
    pub actions_cache_max: u64,
    pub state_db: Option<PathBuf>,
    pub images: ImageMap,
    pub repos: Vec<RepoConfig>,
    /// La orden que recibe el aviso de cada ejecución fallida; `None`, sin avisos.
    pub notify: Option<NotifyConfig>,
}

/// Dónde resolver las rutas relativas y `~/` de la configuración.
#[derive(Debug, Clone)]
pub struct PathBase {
    pub config_dir: PathBuf,
    pub home: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    /// Campo con el problema (`repo[1].name`); vacío si es de sintaxis.
    pub field: String,
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.field.is_empty() {
            write!(formatter, "{}", self.message)
        } else {
            write!(formatter, "{}: {}", self.field, self.message)
        }
    }
}

fn error(field: impl Into<String>, message: impl Into<String>) -> ConfigError {
    ConfigError {
        field: field.into(),
        message: message.into(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawConfig {
    app_id: u64,
    app_key: Option<String>,
    api_url: Option<String>,
    poll_interval: Option<u64>,
    max_jobs: Option<u16>,
    /// Un tamaño (`20G`) u `off`.
    dep_cache_max: Option<String>,
    actions_cache_max: Option<String>,
    state_db: Option<String>,
    #[serde(default)]
    images: IndexMap<String, String>,
    #[serde(default)]
    repo: Vec<RawRepo>,
    notify: Option<RawNotify>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNotify {
    command: Vec<String>,
    timeout: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepo {
    name: String,
    #[serde(default)]
    workflows: Vec<String>,
    secrets: Option<String>,
}

impl DaemonConfig {
    /// Lee y valida una configuración. `default_key` es la clave cuando no se da `app-key`.
    pub fn parse(text: &str, base: &PathBase, default_key: PathBuf) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(text).map_err(|parse| error("", parse.to_string()))?;

        let poll_secs = raw.poll_interval.unwrap_or(DEFAULT_POLL_INTERVAL_SECS);
        if poll_secs < MIN_POLL_INTERVAL_SECS {
            return Err(error(
                "poll-interval",
                format!("{poll_secs} seconds is too often; the least is {MIN_POLL_INTERVAL_SECS}"),
            ));
        }
        let max_jobs = match raw.max_jobs {
            Some(0) => return Err(error("max-jobs", "must be at least 1")),
            other => other.map(usize::from),
        };
        let dep_cache_max = match raw.dep_cache_max.as_deref() {
            Some(text) if text.trim().eq_ignore_ascii_case("off") => None,
            other => Some(
                parse_size(other.unwrap_or(DEFAULT_CACHE_MAX))
                    .map_err(|reason| error("dep-cache-max", reason))?,
            ),
        };
        let actions_cache_max = parse_size(
            raw.actions_cache_max
                .as_deref()
                .unwrap_or(DEFAULT_CACHE_MAX),
        )
        .map_err(|reason| error("actions-cache-max", reason))?;
        let api_url = match raw.api_url {
            Some(url) if !(url.starts_with("https://") || url.starts_with("http://")) => {
                return Err(error("api-url", format!("`{url}` is not an http(s) URL")));
            }
            other => other,
        };

        let mut images = ImageMap::github_hosted();
        for (label, image) in &raw.images {
            images
                .apply_override(&format!("{label}={image}"))
                .map_err(|reason| error(format!("images.{label}"), reason.to_string()))?;
        }

        let repos = raw
            .repo
            .into_iter()
            .enumerate()
            .map(|(index, repo)| repo_config(index, repo, base))
            .collect::<Result<Vec<_>, _>>()?;
        if repos.is_empty() {
            return Err(error(
                "repo",
                "no repositories to watch; add a [[repo]] table with `name = \"OWNER/NAME\"`",
            ));
        }
        for (index, repo) in repos.iter().enumerate() {
            let earlier = repos[..index]
                .iter()
                .position(|other| other.full_name().eq_ignore_ascii_case(&repo.full_name()));
            if let Some(earlier) = earlier {
                return Err(error(
                    format!("repo[{index}].name"),
                    format!("`{}` is already repo[{earlier}]", repo.full_name()),
                ));
            }
        }

        let notify = raw
            .notify
            .map(|notify| notify_config(notify, base))
            .transpose()?;

        Ok(Self {
            app_id: raw.app_id,
            app_key: match raw.app_key {
                Some(path) => resolve_path(&path, base, "app-key")?,
                None => default_key,
            },
            api_url,
            poll_interval: Duration::from_secs(poll_secs),
            max_jobs,
            dep_cache_max,
            actions_cache_max,
            state_db: raw
                .state_db
                .map(|path| resolve_path(&path, base, "state-db"))
                .transpose()?,
            images,
            repos,
            notify,
        })
    }

    /// Lee la configuración de un fichero; las rutas relativas van desde su carpeta.
    pub fn load(path: &Path, default_key: PathBuf) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|reason| {
            format!(
                "{}: cannot read the configuration: {reason}",
                path.display()
            )
        })?;
        let config_dir = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(Path::to_owned)
            .unwrap_or_else(|| PathBuf::from("."));
        let base = PathBase {
            config_dir,
            home: std::env::var_os("HOME").map(PathBuf::from),
        };
        Self::parse(&text, &base, default_key)
            .map_err(|reason| format!("{}: {reason}", path.display()))
    }
}

/// `$XDG_CONFIG_HOME/lcr/daemon.toml`, al lado de la clave de la App.
pub fn default_config_path() -> PathBuf {
    crate::github::default_key_path().with_file_name("daemon.toml")
}

fn repo_config(index: usize, repo: RawRepo, base: &PathBase) -> Result<RepoConfig, ConfigError> {
    let field = format!("repo[{index}].name");
    let (owner, name) = repo
        .name
        .split_once('/')
        .filter(|(owner, name)| valid_part(owner) && valid_part(name))
        .ok_or_else(|| error(&field, format!("`{}` is not OWNER/NAME", repo.name)))?;
    for (position, workflow) in repo.workflows.iter().enumerate() {
        let field = format!("repo[{index}].workflows[{position}]");
        if workflow.contains('/') || !(workflow.ends_with(".yml") || workflow.ends_with(".yaml")) {
            return Err(error(
                field,
                format!("`{workflow}` is not a file name in .github/workflows (like `ci.yml`)"),
            ));
        }
        if repo.workflows[..position].contains(workflow) {
            return Err(error(field, format!("`{workflow}` is listed twice")));
        }
    }
    Ok(RepoConfig {
        owner: owner.to_owned(),
        name: name.to_owned(),
        secrets: repo
            .secrets
            .map(|path| resolve_path(&path, base, &format!("repo[{index}].secrets")))
            .transpose()?,
        workflows: repo.workflows,
    })
}

fn notify_config(raw: RawNotify, base: &PathBase) -> Result<NotifyConfig, ConfigError> {
    let mut command = raw.command;
    let Some(program) = command.first_mut() else {
        return Err(error(
            "notify.command",
            "is empty; give the program and its arguments, like [\"/usr/local/bin/alert\", \"lcr\"]",
        ));
    };
    if program.trim().is_empty() {
        return Err(error("notify.command[0]", "the program is empty"));
    }
    // Un nombre suelto se busca en el PATH del servicio, que no es el de la terminal: una ruta
    // con `/` o `~/` se resuelve aquí para que no dependa de eso.
    if program.contains('/') {
        *program = resolve_path(program, base, "notify.command[0]")?
            .to_string_lossy()
            .into_owned();
    }
    let timeout = raw.timeout.unwrap_or(DEFAULT_NOTIFY_TIMEOUT_SECS);
    if timeout == 0 {
        return Err(error("notify.timeout", "must be at least 1 second"));
    }
    Ok(NotifyConfig {
        command,
        timeout: Duration::from_secs(timeout),
    })
}

/// Lo que GitHub admite en un dueño o un nombre de repo.
fn valid_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn resolve_path(text: &str, base: &PathBase, field: &str) -> Result<PathBuf, ConfigError> {
    if text.is_empty() {
        return Err(error(field, "is empty"));
    }
    if let Some(rest) = text.strip_prefix("~/") {
        let home = base
            .home
            .as_ref()
            .ok_or_else(|| error(field, "uses `~` but HOME is not set"))?;
        return Ok(home.join(rest));
    }
    let path = PathBuf::from(text);
    Ok(if path.is_absolute() {
        path
    } else {
        base.config_dir.join(path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> PathBase {
        PathBase {
            config_dir: PathBuf::from("/etc/lcr"),
            home: Some(PathBuf::from("/home/juan")),
        }
    }

    fn parse(text: &str) -> Result<DaemonConfig, ConfigError> {
        DaemonConfig::parse(text, &base(), PathBuf::from("/default/key.pem"))
    }

    fn field_of(text: &str) -> String {
        match parse(text) {
            Ok(_) => panic!("expected an error in:\n{text}"),
            Err(problem) => problem.field,
        }
    }

    #[test]
    fn the_example_in_the_repository_is_valid() {
        let config = parse(include_str!("../../../../examples/daemon.toml")).unwrap();
        assert_eq!(config.app_id, 6117842);
        assert_eq!(
            config.app_key,
            PathBuf::from("/home/juan/.config/lcr/github-app.private-key.pem")
        );
        assert_eq!(config.repos.len(), 2);
        assert!(!config.repos[1].watches_workflow("release.yml"));
    }

    #[test]
    fn a_minimal_config_gets_the_defaults() {
        let config = parse(
            r#"
app-id = 6117842

[[repo]]
name = "juanmmm21/local-ci-runner"
"#,
        )
        .unwrap();
        assert_eq!(config.app_id, 6117842);
        assert_eq!(config.app_key, PathBuf::from("/default/key.pem"));
        assert_eq!(config.poll_interval, Duration::from_secs(60));
        assert_eq!(config.max_jobs, None);
        assert_eq!(config.dep_cache_max, Some(20 << 30));
        assert_eq!(config.actions_cache_max, 20 << 30);
        assert_eq!(config.state_db, None);
        assert_eq!(
            config.repos,
            [RepoConfig {
                owner: "juanmmm21".into(),
                name: "local-ci-runner".into(),
                workflows: vec![],
                secrets: None,
            }]
        );
        assert!(config.repos[0].watches_workflow("anything.yml"));
        assert_eq!(config.notify, None);
    }

    #[test]
    fn the_notify_command_is_read_with_its_program_resolved() {
        let config = |notify: &str| {
            parse(&format!(
                "app-id = 1\n\n{notify}\n\n[[repo]]\nname = \"juanmmm21/infraping\"\n"
            ))
        };
        let read = config("[notify]\ncommand = [\"~/bin/alert\", \"--from\", \"lcr\"]")
            .unwrap()
            .notify;
        assert_eq!(
            read,
            Some(NotifyConfig {
                command: vec!["/home/juan/bin/alert".into(), "--from".into(), "lcr".into()],
                timeout: Duration::from_secs(DEFAULT_NOTIFY_TIMEOUT_SECS),
            })
        );
        let relative = config("[notify]\ncommand = [\"hooks/alert.sh\"]\ntimeout = 5")
            .unwrap()
            .notify
            .unwrap();
        assert_eq!(relative.command, ["/etc/lcr/hooks/alert.sh"]);
        assert_eq!(relative.timeout, Duration::from_secs(5));
        // Un nombre suelto se deja para el PATH.
        let bare = config("[notify]\ncommand = [\"notify-send\"]")
            .unwrap()
            .notify
            .unwrap();
        assert_eq!(bare.command, ["notify-send"]);

        for (notify, field) in [
            ("[notify]\ncommand = []", "notify.command"),
            ("[notify]\ncommand = [\" \"]", "notify.command[0]"),
            ("[notify]\ncommand = [\"a\"]\ntimeout = 0", "notify.timeout"),
        ] {
            assert_eq!(
                config(notify).err().map(|problem| problem.field).as_deref(),
                Some(field)
            );
        }
        assert!(config("[notify]\ncommand = [\"a\"]\nshell = true").is_err());
    }

    #[test]
    fn a_full_config_is_read_with_its_paths_resolved() {
        let config = parse(
            r#"
app-id = 1
app-key = "~/.config/lcr/key.pem"
api-url = "https://ghe.example.com/api/v3"
poll-interval = 30
max-jobs = 3
dep-cache-max = "off"
actions-cache-max = "5G"
state-db = "state/lcr.db"

[images]
ubuntu-latest = "catthehacker/ubuntu:full-24.04"

[[repo]]
name = "juanmmm21/bplus"
workflows = ["ci.yml", "lint.yaml"]

[[repo]]
name = "juanmmm21/rvscope"
secrets = "secrets/rvscope.toml"
"#,
        )
        .unwrap();
        assert_eq!(config.repos[0].secrets, None);
        assert_eq!(
            config.repos[1].secrets,
            Some(PathBuf::from("/etc/lcr/secrets/rvscope.toml"))
        );
        assert_eq!(
            config.app_key,
            PathBuf::from("/home/juan/.config/lcr/key.pem")
        );
        assert_eq!(
            config.state_db,
            Some(PathBuf::from("/etc/lcr/state/lcr.db"))
        );
        assert_eq!(config.poll_interval, Duration::from_secs(30));
        assert_eq!(config.max_jobs, Some(3));
        assert_eq!(config.dep_cache_max, None);
        assert_eq!(config.actions_cache_max, 5 << 30);
        assert_eq!(
            config
                .images
                .resolve(&["ubuntu-latest".to_owned()])
                .unwrap(),
            "catthehacker/ubuntu:full-24.04"
        );
        assert!(config.repos[0].watches_workflow("lint.yaml"));
        assert!(!config.repos[0].watches_workflow("release.yml"));
        assert_eq!(config.repos[1].full_name(), "juanmmm21/rvscope");
    }

    #[test]
    fn mistakes_name_the_field() {
        let repo = "\n[[repo]]\nname = \"juanmmm21/demo\"\n";
        assert_eq!(
            field_of(&format!("app-id = 1\npoll-interval = 5{repo}")),
            "poll-interval"
        );
        assert_eq!(
            field_of(&format!("app-id = 1{repo}secrets = \"\"\n")),
            "repo[0].secrets"
        );
        assert_eq!(
            field_of(&format!("app-id = 1\nmax-jobs = 0{repo}")),
            "max-jobs"
        );
        assert_eq!(
            field_of(&format!("app-id = 1\ndep-cache-max = \"lots\"{repo}")),
            "dep-cache-max"
        );
        assert_eq!(
            field_of(&format!("app-id = 1\napi-url = \"ghe.local\"{repo}")),
            "api-url"
        );
        assert_eq!(
            field_of(&format!("app-id = 1\n[images]\nubuntu-latest = \"\"{repo}")),
            "images.ubuntu-latest"
        );
        assert_eq!(field_of("app-id = 1\n"), "repo");
        assert_eq!(
            field_of("app-id = 1\n[[repo]]\nname = \"demo\"\n"),
            "repo[0].name"
        );
        assert_eq!(
            field_of("app-id = 1\n[[repo]]\nname = \"juanmmm21/../x\"\n"),
            "repo[0].name"
        );
        assert_eq!(
            field_of(&format!(
                "app-id = 1{repo}\n[[repo]]\nname = \"Juanmmm21/Demo\"\n"
            )),
            "repo[1].name"
        );
        assert_eq!(
            field_of(
                "app-id = 1\n[[repo]]\nname = \"a/b\"\nworkflows = [\"ci.yml\", \".github/workflows/x.yml\"]\n"
            ),
            "repo[0].workflows[1]"
        );
        assert_eq!(
            field_of(
                "app-id = 1\n[[repo]]\nname = \"a/b\"\nworkflows = [\"ci.yml\", \"ci.yml\"]\n"
            ),
            "repo[0].workflows[1]"
        );
    }

    #[test]
    fn unknown_keys_and_bad_syntax_are_errors_with_their_place() {
        let unknown = parse("app-id = 1\npoll_interval = 30\n[[repo]]\nname = \"a/b\"\n")
            .unwrap_err()
            .to_string();
        assert!(unknown.contains("poll_interval"), "{unknown}");
        let missing = parse("[[repo]]\nname = \"a/b\"\n").unwrap_err().to_string();
        assert!(missing.contains("app-id"), "{missing}");
        let syntax = parse("app-id = \n").unwrap_err().to_string();
        assert!(syntax.contains("line 1"), "{syntax}");
    }
}

//! Descarga, caché y lectura de las acciones que usan los pasos (`uses:`).
//!
//! Una acción remota (`owner/repo[/ruta]@ref`) se resuelve a un commit y se baja entera, como hace
//! el runner oficial, a `<raíz>/repos/<owner>/<repo>/<sha>/`. El contenido de un commit no cambia,
//! así que lo bajado no se vuelve a pedir nunca. Las etiquetas y ramas sí se resuelven cada vez
//! (pueden moverse, como `v4`), leyendo las refs con el protocolo HTTP de git en vez de con la
//! API REST: la API anónima solo da 60 peticiones por hora y gasta una incluso con `ETag` y
//! respuesta 304 (comprobado el 2026-12-03). Sin red, se usa el último commit conocido.

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::read::GzDecoder;
use lcr_workflow::{ACTION_MANIFEST_NAMES, ActionManifest, ActionRef, parse_action};
use reqwest::StatusCode;
use reqwest::header::ACCEPT;
use serde_json::{Value as JsonValue, json};
use thiserror::Error;

use crate::container::{ACTIONS_DIR, ReadOnlyMount, WORKSPACE_DIR};

/// Tope del tarball de una acción. Las más pesadas (con `node_modules` dentro) rondan las decenas
/// de MiB; esto corta descargas absurdas sin molestar a las reales.
pub const MAX_ACTION_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Tope del anuncio de refs: los repos de acciones más grandes rondan los 100 KiB.
const MAX_REF_LIST_BYTES: u64 = 16 * 1024 * 1024;

const GITHUB_API: &str = "https://api.github.com";
const GITHUB_GIT: &str = "https://github.com";
const GITHUB_CODELOAD: &str = "https://codeload.github.com";
const CLIENT_NAME: &str = concat!("local-ci-runner/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Error)]
pub enum ActionError {
    #[error("`{0}` is not a valid action reference: {1}")]
    InvalidReference(String, &'static str),
    #[error("unable to resolve action `{0}`: repository or version not found")]
    NotFound(String),
    #[error(
        "unable to resolve action `{reference}`: GitHub's anonymous rate limit is used up{reset}"
    )]
    RateLimited { reference: String, reset: String },
    #[error("unable to resolve action `{reference}`: GitHub answered {status}")]
    Http { reference: String, status: u16 },
    #[error("unable to download action `{reference}`: {source}")]
    Network {
        reference: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("the archive of `{0}` is bigger than {MAX_ACTION_ARCHIVE_BYTES} bytes")]
    TooBig(String),
    #[error("the archive of `{reference}` is not valid: {message}")]
    BadArchive { reference: String, message: String },
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("can't find `action.yml` or `action.yaml` for action `{0}`")]
    NoManifest(String),
    #[error("the manifest of `{0}` points outside the action")]
    ManifestOutside(String),
    #[error("{file}: {source}")]
    Manifest {
        file: PathBuf,
        #[source]
        source: lcr_workflow::WorkflowError,
    },
    #[error("cannot start the HTTP client: {0}")]
    Client(#[source] reqwest::Error),
}

/// De dónde salió el commit de una acción remota.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// El `uses:` ya era un SHA completo.
    Pinned,
    /// GitHub lo ha confirmado ahora (200 o 304).
    Checked,
    /// GitHub no ha respondido y se usa el último commit que dio para esa versión.
    Stale,
}

/// El repo de una acción, bajado y listo en disco.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedRepo {
    pub sha: String,
    pub dir: PathBuf,
    pub resolution: Resolution,
    /// Si se ha bajado ahora (y no estaba ya en la caché).
    pub downloaded: bool,
}

/// Una acción lista para un paso: su manifiesto y dónde está, o una imagen de `docker://`.
#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedAction {
    Manifest {
        /// Lo escrito en `uses:`.
        written: String,
        /// Commit de una acción remota; `None` en las locales (`./ruta`).
        sha: Option<String>,
        /// Carpeta de la acción en el host (la de su `action.yml`).
        dir: PathBuf,
        /// La misma carpeta vista desde el contenedor del job.
        container_dir: String,
        /// Lo que hay que montar para que el contenedor la vea; `None` en las locales, que ya
        /// están en el workspace.
        mount: Option<ReadOnlyMount>,
        manifest: Box<ActionManifest>,
    },
    DockerImage(String),
}

impl ResolvedAction {
    /// Qué es, en palabras, para el log y los motivos de «no soportado».
    pub fn describe(&self) -> String {
        match self {
            ResolvedAction::Manifest {
                written,
                sha,
                manifest,
                ..
            } => {
                let commit = sha
                    .as_deref()
                    .map(|sha| format!(" ({})", short_sha(sha)))
                    .unwrap_or_default();
                format!("`{written}`{commit} is a {}", manifest.runs.kind_name())
            }
            ResolvedAction::DockerImage(image) => {
                format!("`docker://{image}` is a Docker container action")
            }
        }
    }
}

/// Caché de acciones en disco más el cliente con el que se bajan.
#[derive(Debug, Clone)]
pub struct ActionStore {
    root: PathBuf,
    http: reqwest::Client,
    api: String,
    git: String,
    codeload: String,
}

impl ActionStore {
    /// Caché en `root` contra GitHub.
    pub fn new(root: PathBuf) -> Result<Self, ActionError> {
        Self::with_endpoints(root, GITHUB_API, GITHUB_GIT, GITHUB_CODELOAD)
    }

    /// Igual que [`ActionStore::new`] pero con otros servidores (GitHub Enterprise o pruebas):
    /// la API REST, el servidor de git y el de tarballs.
    pub fn with_endpoints(
        root: PathBuf,
        api: &str,
        git: &str,
        codeload: &str,
    ) -> Result<Self, ActionError> {
        let http = reqwest::Client::builder()
            .user_agent(CLIENT_NAME)
            .build()
            .map_err(ActionError::Client)?;
        Ok(Self {
            root,
            http,
            api: api.trim_end_matches('/').to_owned(),
            git: git.trim_end_matches('/').to_owned(),
            codeload: codeload.trim_end_matches('/').to_owned(),
        })
    }

    /// `$XDG_CACHE_HOME/lcr/actions` o `~/.cache/lcr/actions`.
    pub fn default_root() -> Option<PathBuf> {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
            .map(|cache| cache.join("lcr").join("actions"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resuelve un `uses:` de paso a su acción. Las remotas se bajan si no están; las locales se
    /// leen de `workspace` (el checkout en el host).
    pub async fn resolve(
        &self,
        reference: &ActionRef,
        workspace: &Path,
    ) -> Result<(ResolvedAction, Option<FetchedRepo>), ActionError> {
        let written = reference.as_written();
        match reference {
            ActionRef::Docker(image) => Ok((ResolvedAction::DockerImage(image.clone()), None)),
            ActionRef::Local(path) => {
                let sub_path = safe_sub_path(path.trim_start_matches("./"), &written)?;
                let (dir, manifest) = load_action(workspace, sub_path.as_deref(), &written)?;
                Ok((
                    ResolvedAction::Manifest {
                        written,
                        sha: None,
                        dir,
                        container_dir: join_container_path(WORKSPACE_DIR, sub_path.as_deref()),
                        mount: None,
                        manifest: Box::new(manifest),
                    },
                    None,
                ))
            }
            ActionRef::Remote {
                owner,
                repo,
                path,
                git_ref,
            } => {
                let sub_path = safe_sub_path(path.as_deref().unwrap_or_default(), &written)?;
                let fetched = self.fetch(owner, repo, git_ref).await?;
                let (dir, manifest) = load_action(&fetched.dir, sub_path.as_deref(), &written)?;
                let root = container_action_root(owner, repo, &fetched.sha);
                Ok((
                    ResolvedAction::Manifest {
                        written,
                        sha: Some(fetched.sha.clone()),
                        dir,
                        container_dir: join_container_path(&root, sub_path.as_deref()),
                        mount: Some(ReadOnlyMount {
                            source: fetched.dir.clone(),
                            target: root,
                        }),
                        manifest: Box::new(manifest),
                    },
                    Some(fetched),
                ))
            }
        }
    }

    /// Trae `owner/repo` en la versión `git_ref` a la caché, si no estaba ya.
    pub async fn fetch(
        &self,
        owner: &str,
        repo: &str,
        git_ref: &str,
    ) -> Result<FetchedRepo, ActionError> {
        let reference = format!("{owner}/{repo}@{git_ref}");
        check_name(owner, &reference)?;
        check_name(repo, &reference)?;
        check_ref(git_ref, &reference)?;
        // GitHub no distingue mayúsculas en owner/repo: sin esto, `Actions/Checkout` bajaría otra
        // copia.
        let repo_dir = self
            .root
            .join("repos")
            .join(owner.to_ascii_lowercase())
            .join(repo.to_ascii_lowercase());

        let (sha, resolution) = if is_full_sha(git_ref) {
            (git_ref.to_ascii_lowercase(), Resolution::Pinned)
        } else {
            self.resolve_ref(owner, repo, git_ref, &reference).await?
        };
        let dir = repo_dir.join(&sha);
        if dir.is_dir() {
            return Ok(FetchedRepo {
                sha,
                dir,
                resolution,
                downloaded: false,
            });
        }
        let archive = self.download(owner, repo, &sha, &reference).await?;
        // El pid solo separa procesos; los jobs concurrentes de un mismo `lcr` necesitan además un
        // número propio para no desempaquetar ni borrar en la carpeta de otro.
        let download_id = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
        let staging = repo_dir.join(format!(".tmp-{sha}-{}-{download_id}", std::process::id()));
        let unpack_staging = staging.clone();
        let unpack_reference = reference.clone();
        let top = tokio::task::spawn_blocking(move || {
            unpack(&archive, &unpack_staging, &unpack_reference)
        })
        .await
        .map_err(|error| ActionError::BadArchive {
            reference: reference.clone(),
            message: format!("unpacking stopped: {error}"),
        })?;
        let top = match top {
            Ok(top) => top,
            Err(error) => {
                remove_quietly(&staging);
                return Err(error);
            }
        };
        let renamed = std::fs::rename(&top, &dir);
        remove_quietly(&staging);
        if let Err(source) = renamed {
            // Otro `lcr` pudo bajar el mismo commit a la vez: entonces el suyo vale igual.
            if !dir.is_dir() {
                return Err(ActionError::Io { path: dir, source });
            }
        }
        Ok(FetchedRepo {
            sha,
            dir,
            resolution,
            downloaded: true,
        })
    }

    async fn resolve_ref(
        &self,
        owner: &str,
        repo: &str,
        git_ref: &str,
        reference: &str,
    ) -> Result<(String, Resolution), ActionError> {
        let cache_file = self.ref_cache_file(owner, repo, git_ref);
        let resolved = match self.list_refs(owner, repo, reference).await {
            Ok(refs) => match pick_ref(&refs, git_ref) {
                Some(sha) => Ok(sha),
                // Un SHA corto no sale en el anuncio de refs: solo la API sabe expandirlo.
                None if looks_like_short_sha(git_ref) => {
                    self.resolve_with_api(owner, repo, git_ref, reference).await
                }
                None => Err(ActionError::NotFound(reference.to_owned())),
            },
            Err(error) => Err(error),
        };
        match resolved {
            Ok(sha) => {
                // Si no se puede guardar, solo se pierde el respaldo sin red: no es un error.
                let _ = write_ref_cache(&cache_file, &sha);
                Ok((sha, Resolution::Checked))
            }
            Err(
                error @ (ActionError::Network { .. }
                | ActionError::Http { .. }
                | ActionError::RateLimited { .. }),
            ) => match read_ref_cache(&cache_file) {
                Some(sha) => Ok((sha, Resolution::Stale)),
                None => Err(error),
            },
            Err(error) => Err(error),
        }
    }

    /// Las refs del repo según el protocolo HTTP de git (`info/refs`), el mismo que usa
    /// `git ls-remote`. No pasa por la API REST, así que no gasta su cuota anónima de 60
    /// peticiones por hora, que cuenta incluso las respuestas 304.
    async fn list_refs(
        &self,
        owner: &str,
        repo: &str,
        reference: &str,
    ) -> Result<Vec<(String, String)>, ActionError> {
        let url = format!(
            "{}/{owner}/{repo}.git/info/refs?service=git-upload-pack",
            self.git
        );
        let network = |source| ActionError::Network {
            reference: reference.to_owned(),
            source,
        };
        let mut response = self.http.get(&url).send().await.map_err(network)?;
        match response.status() {
            StatusCode::OK => {}
            // GitHub contesta 401 (pide credenciales) tanto si el repo no existe como si es
            // privado: para una acción pública es lo mismo.
            StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED => {
                return Err(ActionError::NotFound(reference.to_owned()));
            }
            status => {
                return Err(ActionError::Http {
                    reference: reference.to_owned(),
                    status: status.as_u16(),
                });
            }
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(network)? {
            body.extend_from_slice(&chunk);
            if body.len() as u64 > MAX_REF_LIST_BYTES {
                return Err(ActionError::TooBig(reference.to_owned()));
            }
        }
        parse_ref_advertisement(&body).map_err(|message| ActionError::BadArchive {
            reference: reference.to_owned(),
            message: format!("unreadable ref list: {message}"),
        })
    }

    async fn resolve_with_api(
        &self,
        owner: &str,
        repo: &str,
        git_ref: &str,
        reference: &str,
    ) -> Result<String, ActionError> {
        let url = format!("{}/repos/{owner}/{repo}/commits/{git_ref}", self.api);
        let network = |source| ActionError::Network {
            reference: reference.to_owned(),
            source,
        };
        let response = self
            .http
            .get(&url)
            .header(ACCEPT, "application/vnd.github.sha")
            .send()
            .await
            .map_err(network)?;
        let status = response.status();
        match status {
            StatusCode::OK => {
                let sha = response
                    .text()
                    .await
                    .map_err(network)?
                    .trim()
                    .to_ascii_lowercase();
                if is_full_sha(&sha) {
                    Ok(sha)
                } else {
                    Err(ActionError::BadArchive {
                        reference: reference.to_owned(),
                        message: "GitHub did not answer with a commit SHA".to_owned(),
                    })
                }
            }
            StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY => {
                Err(ActionError::NotFound(reference.to_owned()))
            }
            StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
                let reset = response
                    .headers()
                    .get("x-ratelimit-reset")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .map(|epoch| format!(" until epoch second {epoch}"))
                    .unwrap_or_default();
                Err(ActionError::RateLimited {
                    reference: reference.to_owned(),
                    reset,
                })
            }
            _ => Err(ActionError::Http {
                reference: reference.to_owned(),
                status: status.as_u16(),
            }),
        }
    }

    async fn download(
        &self,
        owner: &str,
        repo: &str,
        sha: &str,
        reference: &str,
    ) -> Result<Vec<u8>, ActionError> {
        // `codeload` es adonde redirige `GET /repos/{o}/{r}/tarball/{ref}` de la API, pero
        // pidiéndolo directamente no se gasta una petición de la cuota.
        let url = format!("{}/{owner}/{repo}/tar.gz/{sha}", self.codeload);
        let network = |source| ActionError::Network {
            reference: reference.to_owned(),
            source,
        };
        let mut response = self.http.get(&url).send().await.map_err(network)?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Err(ActionError::NotFound(reference.to_owned())),
            status => {
                return Err(ActionError::Http {
                    reference: reference.to_owned(),
                    status: status.as_u16(),
                });
            }
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_ACTION_ARCHIVE_BYTES)
        {
            return Err(ActionError::TooBig(reference.to_owned()));
        }
        let mut archive = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(network)? {
            archive.extend_from_slice(&chunk);
            if archive.len() as u64 > MAX_ACTION_ARCHIVE_BYTES {
                return Err(ActionError::TooBig(reference.to_owned()));
            }
        }
        Ok(archive)
    }

    fn ref_cache_file(&self, owner: &str, repo: &str, git_ref: &str) -> PathBuf {
        // `check_ref` no deja pasar `%`, así que codificar `/` así no puede chocar con otra ref.
        self.root
            .join("refs")
            .join(owner.to_ascii_lowercase())
            .join(repo.to_ascii_lowercase())
            .join(format!("{}.json", git_ref.replace('/', "%2F")))
    }
}

/// Lee el manifiesto de la acción que hay en `base/sub_path`.
pub fn load_action(
    base: &Path,
    sub_path: Option<&str>,
    written: &str,
) -> Result<(PathBuf, ActionManifest), ActionError> {
    let dir = match sub_path {
        Some(sub_path) => base.join(sub_path),
        None => base.to_path_buf(),
    };
    let Some(file) = ACTION_MANIFEST_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|file| file.is_file())
    else {
        return Err(ActionError::NoManifest(written.to_owned()));
    };
    // Un enlace simbólico en el repo de la acción (o en el checkout) no debe llevar a leer
    // ficheros del host que no son de la acción.
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| ActionError::Io { path, source }
    };
    let real_base = base.canonicalize().map_err(io(base))?;
    let real_file = file.canonicalize().map_err(io(&file))?;
    if !real_file.starts_with(&real_base) {
        return Err(ActionError::ManifestOutside(written.to_owned()));
    }
    let source = std::fs::read_to_string(&real_file).map_err(io(&file))?;
    let manifest = parse_action(&source).map_err(|source| ActionError::Manifest {
        file: file.clone(),
        source,
    })?;
    Ok((dir, manifest))
}

/// Dónde ve el job el repo de una acción remota en un commit. Una carpeta por commit, igual que
/// en la caché: dos versiones de la misma acción en un job no se pisan.
pub fn container_action_root(owner: &str, repo: &str, sha: &str) -> String {
    format!(
        "{ACTIONS_DIR}/{}/{}/{sha}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    )
}

fn join_container_path(base: &str, sub_path: Option<&str>) -> String {
    match sub_path {
        Some(sub) if !sub.is_empty() => format!("{base}/{}", sub.trim_end_matches('/')),
        _ => base.to_owned(),
    }
}

/// Los primeros siete caracteres de un commit, como los enseña GitHub.
pub fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// La subcarpeta de una acción (`owner/repo/sub@ref` o `./sub`), sin poder salir de su raíz.
fn safe_sub_path(path: &str, written: &str) -> Result<Option<String>, ActionError> {
    let path = path.trim_end_matches('/');
    if path.is_empty() || path == "." {
        return Ok(None);
    }
    let escapes = Path::new(path)
        .components()
        .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir));
    if escapes {
        return Err(ActionError::InvalidReference(
            written.to_owned(),
            "the path must stay inside the action's repository",
        ));
    }
    Ok(Some(path.to_owned()))
}

fn check_name(name: &str, reference: &str) -> Result<(), ActionError> {
    let valid = !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if valid {
        Ok(())
    } else {
        Err(ActionError::InvalidReference(
            reference.to_owned(),
            "owner and repository may only contain letters, digits, `-`, `_` and `.`",
        ))
    }
}

/// Lo que se admite en la versión de un `uses:`. Más estricto que git, pero cubre etiquetas,
/// ramas y SHAs reales, y así la ref puede ir tal cual en la URL y en el nombre de un fichero.
fn check_ref(git_ref: &str, reference: &str) -> Result<(), ActionError> {
    let valid = !git_ref.is_empty()
        && !git_ref.starts_with('/')
        && !git_ref.ends_with('/')
        && !git_ref.contains("..")
        && !git_ref.contains("//")
        && git_ref
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '+'));
    if valid {
        Ok(())
    } else {
        Err(ActionError::InvalidReference(
            reference.to_owned(),
            "the version may only contain letters, digits, `-`, `_`, `.`, `+` and `/`",
        ))
    }
}

fn is_full_sha(text: &str) -> bool {
    text.len() == 40 && text.chars().all(|c| c.is_ascii_hexdigit())
}

/// Último commit que dio una versión, para cuando GitHub no contesta.
fn read_ref_cache(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    let value: JsonValue = serde_json::from_str(&text).ok()?;
    let sha = value.get("sha")?.as_str()?.to_owned();
    is_full_sha(&sha).then_some(sha)
}

fn write_ref_cache(file: &Path, sha: &str) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Escritura en un temporal y renombrado: otro `lcr` leyendo a la vez nunca ve medio fichero.
    let staging = file.with_extension(format!("json.tmp-{}", std::process::id()));
    std::fs::write(&staging, json!({ "sha": sha }).to_string())?;
    std::fs::rename(&staging, file)
}

/// Lee el anuncio de refs de `info/refs` (formato pkt-line del protocolo de git): pares
/// `(sha, nombre)`, con las etiquetas anotadas también como `nombre^{}` apuntando a su commit.
fn parse_ref_advertisement(body: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut refs = Vec::new();
    let mut pos = 0;
    while pos < body.len() {
        let header = body
            .get(pos..pos + 4)
            .and_then(|header| std::str::from_utf8(header).ok())
            .ok_or("truncated packet length")?;
        let length = usize::from_str_radix(header, 16)
            .map_err(|_| format!("bad packet length `{header}`"))?;
        if length == 0 {
            pos += 4;
            continue;
        }
        let line = body
            .get(pos + 4..pos + length.max(4))
            .filter(|_| length >= 4)
            .ok_or("truncated packet")?;
        pos += length;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if line.starts_with(b"#") {
            continue;
        }
        if let Some(message) = line.strip_prefix(b"ERR ") {
            return Err(String::from_utf8_lossy(message).into_owned());
        }
        // La primera ref lleva detrás `\0` y las capacidades del servidor.
        let line = line.split(|byte| *byte == 0).next().unwrap_or_default();
        let line = std::str::from_utf8(line).map_err(|_| "ref line is not UTF-8")?;
        if let Some((sha, name)) = line.split_once(' ')
            && is_full_sha(sha)
        {
            refs.push((sha.to_ascii_lowercase(), name.to_owned()));
        }
    }
    Ok(refs)
}

/// El commit al que apunta `name` con el orden de `git rev-parse` (`refs/<n>`, luego etiqueta,
/// luego rama). De una etiqueta anotada vale su commit (`^{}`), no el objeto etiqueta.
fn pick_ref(refs: &[(String, String)], name: &str) -> Option<String> {
    let candidates = if name.starts_with("refs/") {
        vec![name.to_owned()]
    } else {
        vec![
            format!("refs/{name}"),
            format!("refs/tags/{name}"),
            format!("refs/heads/{name}"),
        ]
    };
    let find = |wanted: &str| {
        refs.iter()
            .find(|(_, ref_name)| ref_name == wanted)
            .map(|(sha, _)| sha.clone())
    };
    candidates
        .iter()
        .find_map(|candidate| find(&format!("{candidate}^{{}}")).or_else(|| find(candidate)))
}

/// Numera las descargas en curso de este proceso para que cada una tenga su carpeta temporal.
static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

fn looks_like_short_sha(text: &str) -> bool {
    (7..40).contains(&text.len()) && text.chars().all(|c| c.is_ascii_hexdigit())
}

/// Desempaqueta el tarball de GitHub en `staging` y devuelve su única carpeta de primer nivel
/// (`owner-repo-sha/`), que es la raíz de la acción.
fn unpack(archive: &[u8], staging: &Path, reference: &str) -> Result<PathBuf, ActionError> {
    let io = |source| ActionError::Io {
        path: staging.to_path_buf(),
        source,
    };
    if staging.exists() {
        std::fs::remove_dir_all(staging).map_err(io)?;
    }
    std::fs::create_dir_all(staging).map_err(io)?;
    let bad = |message: String| ActionError::BadArchive {
        reference: reference.to_owned(),
        message,
    };
    // Se lee el gzip entero con tope: un tarball pequeño puede descomprimirse a algo enorme.
    let mut tar_bytes = Vec::new();
    GzDecoder::new(archive)
        .take(MAX_ACTION_ARCHIVE_BYTES * 4 + 1)
        .read_to_end(&mut tar_bytes)
        .map_err(|error| bad(format!("not a gzip file: {error}")))?;
    if tar_bytes.len() as u64 > MAX_ACTION_ARCHIVE_BYTES * 4 {
        return Err(ActionError::TooBig(reference.to_owned()));
    }
    // `unpack` de `tar` ya rechaza rutas absolutas, `..` y escribir a través de enlaces que
    // salgan de `staging`.
    tar::Archive::new(tar_bytes.as_slice())
        .unpack(staging)
        .map_err(|error| bad(error.to_string()))?;

    let mut tops = std::fs::read_dir(staging)
        .map_err(io)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io)?;
    match (tops.pop(), tops.is_empty()) {
        (Some(top), true) if top.path().is_dir() => Ok(top.path()),
        _ => Err(bad("expected a single top-level folder".to_owned())),
    }
}

fn remove_quietly(path: &Path) {
    if path.exists() {
        // Un temporal que no se puede borrar solo ocupa sitio; el siguiente `fetch` lo pisa.
        let _ = std::fs::remove_dir_all(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lcr-actions-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tarball(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (path, contents) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, contents.as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    const NODE_ACTION: &str = "name: x\nruns:\n  using: node20\n  main: index.js\n";

    #[test]
    fn references_are_checked() {
        assert!(check_name("actions", "r").is_ok());
        assert!(check_name("rust-toolchain.v2", "r").is_ok());
        assert!(check_name("..", "r").is_err());
        assert!(check_name("a/b", "r").is_err());
        assert!(check_name("", "r").is_err());
        assert!(check_ref("v4", "r").is_ok());
        assert!(check_ref("releases/v1.2+build", "r").is_ok());
        assert!(check_ref("../../etc", "r").is_err());
        assert!(check_ref("v1?x=1", "r").is_err());
        assert!(check_ref("a//b", "r").is_err());
        assert!(check_ref("", "r").is_err());
        assert!(is_full_sha("11bd71901bbe5b1630ceea73d27597364c9af683"));
        assert!(!is_full_sha("11bd719"));
        assert_eq!(
            short_sha("11bd71901bbe5b1630ceea73d27597364c9af683"),
            "11bd719"
        );
    }

    #[test]
    fn sub_paths_cannot_escape() {
        assert_eq!(safe_sub_path("", "w").unwrap(), None);
        assert_eq!(safe_sub_path(".", "w").unwrap(), None);
        assert_eq!(
            safe_sub_path("setup/rust/", "w").unwrap().as_deref(),
            Some("setup/rust")
        );
        assert!(safe_sub_path("../other", "w").is_err());
        assert!(safe_sub_path("a/../../b", "w").is_err());
        assert!(safe_sub_path("/etc", "w").is_err());
    }

    #[test]
    fn ref_cache_round_trip() {
        let dir = temp("refcache");
        let store = ActionStore::new(dir.clone()).unwrap();
        let file = store.ref_cache_file("Actions", "Checkout", "releases/v1");
        assert!(file.ends_with("refs/actions/checkout/releases%2Fv1.json"));
        assert_eq!(read_ref_cache(&file), None);
        let sha = "11bd71901bbe5b1630ceea73d27597364c9af683";
        write_ref_cache(&file, sha).unwrap();
        assert_eq!(read_ref_cache(&file).as_deref(), Some(sha));
        std::fs::write(&file, "{\"sha\": \"nope\"}").unwrap();
        assert_eq!(read_ref_cache(&file), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn pkt(line: &str) -> String {
        format!("{:04x}{line}", line.len() + 4)
    }

    const TAG_OBJECT: &str = "1111111111111111111111111111111111111111";
    const TAG_COMMIT: &str = "2222222222222222222222222222222222222222";
    const BRANCH: &str = "3333333333333333333333333333333333333333";
    const LIGHT_TAG: &str = "4444444444444444444444444444444444444444";

    fn advertisement() -> String {
        [
            pkt("# service=git-upload-pack\n"),
            "0000".to_owned(),
            pkt(&format!(
                "{BRANCH} HEAD\0multi_ack symref=HEAD:refs/heads/main\n"
            )),
            pkt(&format!("{BRANCH} refs/heads/main\n")),
            pkt(&format!("{BRANCH} refs/heads/v4\n")),
            pkt(&format!("{TAG_OBJECT} refs/tags/v4\n")),
            pkt(&format!("{TAG_COMMIT} refs/tags/v4^{{}}\n")),
            pkt(&format!("{LIGHT_TAG} refs/tags/v4.1.0\n")),
            "0000".to_owned(),
        ]
        .concat()
    }

    #[test]
    fn ref_advertisements_are_parsed() {
        let refs = parse_ref_advertisement(advertisement().as_bytes()).unwrap();
        assert_eq!(refs.len(), 6);
        assert_eq!(refs[0], (BRANCH.to_owned(), "HEAD".to_owned()));
        assert!(parse_ref_advertisement(b"0010# service").is_err());
        assert!(parse_ref_advertisement(b"zzzz").is_err());
        assert!(parse_ref_advertisement(b"0002").is_err());
        assert_eq!(
            parse_ref_advertisement(pkt("ERR access denied").as_bytes()).unwrap_err(),
            "access denied"
        );
        assert_eq!(parse_ref_advertisement(b"0000").unwrap(), Vec::new());
    }

    #[test]
    fn refs_resolve_like_git_rev_parse() {
        let refs = parse_ref_advertisement(advertisement().as_bytes()).unwrap();
        // La etiqueta gana a la rama del mismo nombre, y vale el commit, no el objeto etiqueta.
        assert_eq!(pick_ref(&refs, "v4").as_deref(), Some(TAG_COMMIT));
        assert_eq!(pick_ref(&refs, "v4.1.0").as_deref(), Some(LIGHT_TAG));
        assert_eq!(pick_ref(&refs, "main").as_deref(), Some(BRANCH));
        assert_eq!(pick_ref(&refs, "refs/heads/v4").as_deref(), Some(BRANCH));
        assert_eq!(pick_ref(&refs, "v5"), None);
        assert!(looks_like_short_sha("11bd719"));
        assert!(!looks_like_short_sha("v4"));
        assert!(!looks_like_short_sha("abc"));
    }

    /// Servidor de tarballs mínimo: espera a tener `clients` peticiones y responde a todas a la
    /// vez, para que las descargas acaben juntas y se desempaqueten en paralelo.
    async fn serve_tarball(archive: Vec<u8>, clients: usize) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut sockets = Vec::new();
            while sockets.len() < clients {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = socket.read(&mut buffer).await.unwrap();
                    assert!(read > 0, "request cut short");
                    request.extend_from_slice(&buffer[..read]);
                }
                sockets.push(socket);
            }
            for mut socket in sockets {
                let archive = archive.clone();
                tokio::spawn(async move {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        archive.len()
                    );
                    socket.write_all(head.as_bytes()).await.unwrap();
                    socket.write_all(&archive).await.unwrap();
                });
            }
        });
        format!("http://{address}")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_jobs_download_the_same_action_without_clashing() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let mut entries = vec![(
            "owner-repo-0123456/action.yml".to_owned(),
            NODE_ACTION.to_owned(),
        )];
        for index in 0..400 {
            entries.push((
                format!("owner-repo-0123456/dist/file{index}.js"),
                "x".repeat(2048),
            ));
        }
        let borrowed: Vec<(&str, &str)> = entries
            .iter()
            .map(|(path, contents)| (path.as_str(), contents.as_str()))
            .collect();
        let clients = 6;
        let codeload = serve_tarball(tarball(&borrowed), clients).await;
        let root = temp("concurrent");
        let store = std::sync::Arc::new(
            ActionStore::with_endpoints(root.clone(), "http://unused", "http://unused", &codeload)
                .unwrap(),
        );
        let fetches: Vec<_> = (0..clients)
            .map(|_| {
                let store = store.clone();
                tokio::spawn(async move { store.fetch("owner", "repo", sha).await })
            })
            .collect();
        for fetch in fetches {
            let fetched = fetch.await.unwrap().unwrap();
            assert!(fetched.dir.join("action.yml").is_file());
            assert!(fetched.dir.join("dist/file399.js").is_file());
        }
        let leftovers: Vec<_> = std::fs::read_dir(root.join("repos/owner/repo"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "staging left behind: {leftovers:?}");
    }

    #[test]
    fn unpack_returns_the_single_top_folder() {
        let dir = temp("unpack");
        let archive = tarball(&[
            ("actions-checkout-abc/action.yml", NODE_ACTION),
            ("actions-checkout-abc/dist/index.js", "console.log(1)"),
        ]);
        let top = unpack(&archive, &dir.join("staging"), "r").unwrap();
        assert!(top.ends_with("actions-checkout-abc"));
        let (action_dir, manifest) = load_action(&top, None, "actions/checkout@v4").unwrap();
        assert_eq!(action_dir, top);
        assert_eq!(manifest.runs.using(), "node20");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unpack_rejects_broken_archives() {
        let dir = temp("broken");
        assert!(matches!(
            unpack(b"not gzip", &dir.join("a"), "r"),
            Err(ActionError::BadArchive { .. })
        ));
        let two_tops = tarball(&[("a/action.yml", NODE_ACTION), ("b/x", "")]);
        assert!(matches!(
            unpack(&two_tops, &dir.join("b"), "r"),
            Err(ActionError::BadArchive { .. })
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn manifests_are_found_and_checked() {
        let dir = temp("manifest");
        std::fs::create_dir_all(dir.join("setup")).unwrap();
        std::fs::write(dir.join("setup/action.yaml"), NODE_ACTION).unwrap();
        let (found, _) = load_action(&dir, Some("setup"), "./setup").unwrap();
        assert_eq!(found, dir.join("setup"));

        assert!(matches!(
            load_action(&dir, Some("missing"), "./missing"),
            Err(ActionError::NoManifest(_))
        ));

        std::fs::create_dir_all(dir.join("broken")).unwrap();
        std::fs::write(dir.join("broken/action.yml"), "name: x\n").unwrap();
        let error = load_action(&dir, Some("broken"), "./broken").unwrap_err();
        assert!(
            error
                .to_string()
                .ends_with("action.yml: runs: the action has no `runs`")
        );

        let outside = temp("manifest-outside");
        std::fs::write(outside.join("action.yml"), NODE_ACTION).unwrap();
        std::fs::create_dir_all(dir.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("action.yml"), dir.join("link/action.yml"))
            .unwrap();
        assert!(matches!(
            load_action(&dir, Some("link"), "./link"),
            Err(ActionError::ManifestOutside(_))
        ));
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn remote_actions_live_under_one_folder_per_commit() {
        assert_eq!(
            container_action_root("Actions", "Checkout", "abc123"),
            "/github/actions/actions/checkout/abc123"
        );
        assert_eq!(join_container_path("/r", None), "/r");
        assert_eq!(join_container_path("/r", Some("")), "/r");
        assert_eq!(join_container_path("/r", Some("sub/dir/")), "/r/sub/dir");
    }

    #[test]
    fn descriptions_say_what_the_action_is() {
        let manifest = parse_action(NODE_ACTION).unwrap();
        let action = ResolvedAction::Manifest {
            written: "actions/checkout@v4".to_owned(),
            sha: Some("11bd71901bbe5b1630ceea73d27597364c9af683".to_owned()),
            dir: PathBuf::from("/x"),
            container_dir:
                "/github/actions/actions/checkout/11bd71901bbe5b1630ceea73d27597364c9af683"
                    .to_owned(),
            mount: None,
            manifest: Box::new(manifest),
        };
        assert_eq!(
            action.describe(),
            "`actions/checkout@v4` (11bd719) is a JavaScript action (node20)"
        );
        assert_eq!(
            ResolvedAction::DockerImage("alpine:3".to_owned()).describe(),
            "`docker://alpine:3` is a Docker container action"
        );
    }

    #[tokio::test]
    async fn local_actions_come_from_the_workspace() {
        let dir = temp("local");
        std::fs::create_dir_all(dir.join(".github/actions/setup")).unwrap();
        std::fs::write(dir.join(".github/actions/setup/action.yml"), NODE_ACTION).unwrap();
        let store = ActionStore::new(dir.join("cache")).unwrap();
        let reference = ActionRef::Local("./.github/actions/setup".to_owned());
        let (action, fetched) = store.resolve(&reference, &dir).await.unwrap();
        assert!(fetched.is_none());
        assert!(matches!(action, ResolvedAction::Manifest { sha: None, .. }));
        let escape = ActionRef::Local("./../elsewhere".to_owned());
        assert!(matches!(
            store.resolve(&escape, &dir).await,
            Err(ActionError::InvalidReference(..))
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Red de verdad: `cargo test -p lcr-exec -- --ignored`.
    #[tokio::test]
    #[ignore = "needs network access to GitHub"]
    async fn checkout_is_downloaded_once_and_then_revalidated() {
        let dir = temp("network");
        let store = ActionStore::new(dir.clone()).unwrap();
        let first = store.fetch("actions", "checkout", "v4").await.unwrap();
        assert!(first.downloaded);
        assert_eq!(first.resolution, Resolution::Checked);
        assert!(first.dir.join("action.yml").is_file());
        let again = store.fetch("Actions", "Checkout", "v4").await.unwrap();
        assert!(!again.downloaded);
        assert_eq!(again.sha, first.sha);
        let pinned = store
            .fetch("actions", "checkout", &first.sha)
            .await
            .unwrap();
        assert_eq!(pinned.resolution, Resolution::Pinned);
        assert!(!pinned.downloaded);

        let reference =
            lcr_workflow::parse_action_ref("dtolnay/rust-toolchain@stable", "uses").unwrap();
        let (action, _) = store.resolve(&reference, &dir).await.unwrap();
        assert!(action.describe().ends_with("is a composite action"));
        assert!(matches!(
            store
                .fetch("juanmmm21", "this-repo-does-not-exist-lcr", "v1")
                .await,
            Err(ActionError::NotFound(_))
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

//! El servidor HTTP: Twirp con JSON en `/twirp/<servicio>/<método>` y blobs en
//! `/_lcr/blobs/<id>`, con un id aleatorio que hace de permiso como la SAS de una URL firmada.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::io::ReaderStream;

use crate::ResultsError;
use crate::artifact::{Artifact, ArtifactStore, NewArtifact, expiry};
use crate::blob::{BlockRef, parse_block_list};
use crate::cache::{CacheEntry, CachePrune, CacheStore, MAX_ENTRY_BYTES, discard, now_millis};
use crate::time::{format_rfc3339, parse_rfc3339};
use crate::token::{hex, issue_token, random_hex};

const CACHE_SERVICE: &str = "github.actions.results.api.v1.CacheService";
const ARTIFACT_SERVICE: &str = "github.actions.results.api.v1.ArtifactService";
const BLOB_PATH: &str = "_lcr/blobs";
/// Máximo de claves por búsqueda (la principal y nueve `restore-keys`), como GitHub.
const MAX_KEYS: usize = 10;
const MAX_KEY_LENGTH: usize = 512;
/// Tope del XML de `Put Block List`: 10 GiB en bloques de 4 MiB son unos 150 KiB.
const MAX_BLOCK_LIST_BYTES: usize = 4 * 1024 * 1024;
/// Lo que manda `upload-artifact` cuando el contenido es un zip.
const ZIP_MIME: &str = "application/zip";

/// Puertos donde escucha el servicio, el primero libre. Son fijos para que el cortafuegos de la
/// red de los jobs (ADR 0025) pueda abrir solo estos; hay diez para que `lcr run` conviva con el
/// demonio y con alguna otra ejecución a mano.
pub const RESULTS_PORTS: RangeInclusive<u16> = 47100..=47109;

/// A qué tiene derecho el token de un job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobGrant {
    /// `owner/repo`: las cachés nunca se cruzan entre repositorios.
    pub repository: String,
    /// Ref del job, donde se guardan sus cachés y la primera donde se buscan.
    pub git_ref: String,
    /// Refs donde se busca después, en orden: la base de un pull request y la rama por defecto.
    pub fallback_refs: Vec<String>,
    /// Ejecución del job: sus artefactos los ven todos los jobs de la misma ejecución.
    pub run_id: u64,
}

/// Token de un job y dónde usarlo. Al soltarlo se revoca y se borran sus subidas sin terminar.
#[derive(Debug)]
pub struct JobAccess {
    token: String,
    results_url: String,
    shared: Arc<Shared>,
}

impl JobAccess {
    pub fn token(&self) -> &str {
        &self.token
    }

    /// `ACTIONS_RESULTS_URL`, con la barra final.
    pub fn results_url(&self) -> &str {
        &self.results_url
    }
}

impl Drop for JobAccess {
    fn drop(&mut self) {
        self.shared.revoke(&self.token);
    }
}

/// El servicio en marcha. Se para con [`ResultsServer::shutdown`] o al soltarlo.
#[derive(Debug)]
pub struct ResultsServer {
    shared: Arc<Shared>,
    url: String,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<std::io::Result<()>>>,
}

impl ResultsServer {
    /// Arranca el servicio en `ip` (la pasarela de la red de los jobs; `127.0.0.1` en las
    /// pruebas), en el primer puerto libre de `ports` (`0..=0`: uno cualquiera), con el almacén en
    /// `root`.
    pub async fn start(
        ip: IpAddr,
        ports: RangeInclusive<u16>,
        root: &Path,
    ) -> Result<Self, ResultsError> {
        let cache = CacheStore::open(root)?;
        let artifacts = ArtifactStore::open(root, now_millis())?;
        let listener = bind_first_free(ip, ports).await?;
        let addr: SocketAddr = listener.local_addr().map_err(|source| ResultsError::Bind {
            addr: ip.to_string(),
            source,
        })?;
        let url = format!("http://{addr}/");
        let shared = Arc::new(Shared {
            cache,
            artifacts,
            url: url.clone(),
            inner: Mutex::new(Inner::default()),
        });
        let app = Router::new()
            .route("/twirp/{service}/{method}", post(twirp))
            .route(
                &format!("/{BLOB_PATH}/{{id}}"),
                get(download_blob).put(upload_blob),
            )
            .with_state(Arc::clone(&shared));
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    // Si se suelta el emisor sin mandar nada, también es hora de parar.
                    let _ = stopped.await;
                })
                .await
        });
        Ok(Self {
            shared,
            url,
            stop: Some(stop),
            task: Some(task),
        })
    }

    /// `http://<ip>:<puerto>/`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Emite el token de un job.
    pub fn grant(&self, grant: JobGrant) -> Result<JobAccess, ResultsError> {
        let job_backend_id = random_hex(16)?;
        let token = issue_token(&run_backend_id(grant.run_id), &job_backend_id)?;
        let mut refs = vec![grant.git_ref.clone()];
        for fallback in grant.fallback_refs {
            if !refs.contains(&fallback) {
                refs.push(fallback);
            }
        }
        self.shared
            .lock()
            .map_err(|error| ResultsError::Stopped(error.message))?
            .grants
            .insert(
                token.clone(),
                Grant {
                    repository: grant.repository,
                    refs,
                    run_id: grant.run_id,
                    job_backend_id,
                },
            );
        Ok(JobAccess {
            token,
            results_url: self.url.clone(),
            shared: Arc::clone(&self.shared),
        })
    }

    /// Carpeta con los artefactos de una ejecución (puede no existir si no subió ninguno).
    pub fn artifacts_dir(&self, run_id: u64) -> PathBuf {
        self.shared.artifacts.run_dir(run_id)
    }

    /// Artefactos vivos de una ejecución, por id.
    pub fn artifacts(&self, run_id: u64) -> Result<Vec<Artifact>, ResultsError> {
        self.shared.artifacts.list(run_id, now_millis())
    }

    /// Borra las entradas de caché usadas hace más tiempo hasta caber en `max_bytes`
    /// ([`CacheStore::prune`]).
    pub fn prune_cache(&self, max_bytes: u64) -> Result<CachePrune, ResultsError> {
        self.shared.cache.prune(max_bytes)
    }

    /// Deja de aceptar conexiones y espera a que terminen las que haya.
    pub async fn shutdown(mut self) -> Result<(), ResultsError> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        match self.task.take() {
            Some(task) => match task.await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(ResultsError::Stopped(error.to_string())),
                Err(error) => Err(ResultsError::Stopped(error.to_string())),
            },
            None => Ok(()),
        }
    }
}

/// El primer puerto de `ports` en el que se puede escuchar. Solo se salta los ocupados: otro
/// error (la IP no es del PC, por ejemplo) no se arregla probando el siguiente.
async fn bind_first_free(
    ip: IpAddr,
    ports: RangeInclusive<u16>,
) -> Result<TcpListener, ResultsError> {
    let label = if ports.start() == ports.end() {
        format!("{ip}:{}", ports.start())
    } else {
        format!("{ip}:{}-{}", ports.start(), ports.end())
    };
    let mut last_error = None;
    for port in ports {
        match TcpListener::bind((ip, port)).await {
            Ok(listener) => return Ok(listener),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => last_error = Some(error),
            Err(source) => {
                return Err(ResultsError::Bind {
                    addr: label,
                    source,
                });
            }
        }
    }
    Err(ResultsError::Bind {
        addr: label,
        source: last_error.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "the port range is empty")
        }),
    })
}

impl Drop for ResultsServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

#[derive(Debug)]
struct Shared {
    cache: CacheStore,
    artifacts: ArtifactStore,
    url: String,
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    grants: HashMap<String, Grant>,
    blobs: HashMap<String, Blob>,
    /// Entradas que se están subiendo, con el id de su blob: nadie más puede reservarlas.
    reservations: HashMap<EntryId, String>,
    /// Artefactos que se están subiendo, por ejecución y nombre, con el id de su blob.
    artifact_uploads: HashMap<(u64, String), PendingArtifact>,
}

#[derive(Debug, Clone)]
struct PendingArtifact {
    blob: String,
    mime_type: String,
    expires_at: u64,
}

#[derive(Debug, Clone)]
struct Grant {
    repository: String,
    /// La primera es la del job.
    refs: Vec<String>,
    run_id: u64,
    job_backend_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EntryId {
    repository: String,
    git_ref: String,
    key: String,
    version: String,
}

#[derive(Debug)]
enum Blob {
    Upload(Upload),
    Download(Download),
}

#[derive(Debug, Clone)]
struct Download {
    token: String,
    path: PathBuf,
    content_type: String,
    /// Para `Content-Disposition`: `download-artifact` guarda con ese nombre lo que no es zip.
    file_name: Option<String>,
}

#[derive(Debug, Clone)]
struct Upload {
    token: String,
    dir: PathBuf,
    /// Si ya tiene contenido confirmado (`Put Blob` o `Put Block List`).
    committed: bool,
}

/// El mutex envenenado solo puede venir de un pánico en otro hilo: se informa, no se propaga.
#[derive(Debug)]
struct Poisoned {
    message: String,
}

impl Shared {
    fn lock(&self) -> Result<MutexGuard<'_, Inner>, Poisoned> {
        self.inner.lock().map_err(|error| Poisoned {
            message: error.to_string(),
        })
    }

    fn blob_url(&self, id: &str) -> String {
        format!("{}{BLOB_PATH}/{id}", self.url)
    }

    fn revoke(&self, token: &str) {
        let Ok(mut inner) = self.lock() else {
            return;
        };
        inner.grants.remove(token);
        let mut dirs = Vec::new();
        inner.blobs.retain(|_, blob| match blob {
            Blob::Upload(upload) if upload.token == token => {
                dirs.push(upload.dir.clone());
                false
            }
            Blob::Download(download) => download.token != token,
            Blob::Upload(_) => true,
        });
        let Inner {
            blobs,
            reservations,
            artifact_uploads,
            ..
        } = &mut *inner;
        reservations.retain(|_, blob| blobs.contains_key(blob));
        artifact_uploads.retain(|_, pending| blobs.contains_key(&pending.blob));
        drop(inner);
        for dir in dirs {
            discard(&dir);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Twirp

/// Error de Twirp: `{"code": "...", "msg": "..."}` con el estado HTTP de su código.
#[derive(Debug)]
struct TwirpError {
    code: &'static str,
    msg: String,
}

impl TwirpError {
    fn new(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            code,
            msg: msg.into(),
        }
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        Self::new("internal", error.to_string())
    }
}

impl From<Poisoned> for TwirpError {
    fn from(error: Poisoned) -> Self {
        Self::internal(error.message)
    }
}

impl IntoResponse for TwirpError {
    fn into_response(self) -> Response {
        let status = match self.code {
            "unauthenticated" => StatusCode::UNAUTHORIZED,
            "permission_denied" => StatusCode::FORBIDDEN,
            "already_exists" => StatusCode::CONFLICT,
            "failed_precondition" => StatusCode::PRECONDITION_FAILED,
            "bad_route" | "not_found" => StatusCode::NOT_FOUND,
            "invalid_argument" | "malformed" => StatusCode::BAD_REQUEST,
            "unimplemented" => StatusCode::NOT_IMPLEMENTED,
            "resource_exhausted" => StatusCode::TOO_MANY_REQUESTS,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (
            status,
            [(header::CONTENT_TYPE, "application/json")],
            json!({ "code": self.code, "msg": self.msg }).to_string(),
        )
            .into_response()
    }
}

async fn twirp(
    State(shared): State<Arc<Shared>>,
    UrlPath((service, method)): UrlPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match twirp_call(shared, &service, &method, &headers, &body).await {
        Ok(value) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            value.to_string(),
        )
            .into_response(),
        Err(error) => error.into_response(),
    }
}

async fn twirp_call(
    shared: Arc<Shared>,
    service: &str,
    method: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<serde_json::Value, TwirpError> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .ok_or_else(|| TwirpError::new("unauthenticated", "missing bearer token"))?
        .to_owned();
    let grant = shared
        .lock()?
        .grants
        .get(&token)
        .cloned()
        .ok_or_else(|| TwirpError::new("unauthenticated", "unknown or expired token"))?;
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/protobuf"))
    {
        return Err(TwirpError::new(
            "malformed",
            "lcr only speaks Twirp with JSON (application/json)",
        ));
    }
    let caller = Caller {
        token,
        grant,
        shared,
    };
    match (service, method) {
        (CACHE_SERVICE, "GetCacheEntryDownloadURL") => {
            let request = parse(body)?;
            Ok(json!(caller.cache_download_url(request).await?))
        }
        (CACHE_SERVICE, "CreateCacheEntry") => {
            let request = parse(body)?;
            Ok(json!(caller.create_cache_entry(request).await?))
        }
        (CACHE_SERVICE, "FinalizeCacheEntryUpload") => {
            let request = parse(body)?;
            Ok(json!(caller.finalize_cache_entry(request).await?))
        }
        (ARTIFACT_SERVICE, "CreateArtifact") => {
            let request = parse(body)?;
            Ok(json!(caller.create_artifact(request).await?))
        }
        (ARTIFACT_SERVICE, "FinalizeArtifact") => {
            let request = parse(body)?;
            Ok(json!(caller.finalize_artifact(request).await?))
        }
        (ARTIFACT_SERVICE, "ListArtifacts") => {
            let request = parse(body)?;
            Ok(json!(caller.list_artifacts(request).await?))
        }
        (ARTIFACT_SERVICE, "GetSignedArtifactURL") => {
            let request = parse(body)?;
            Ok(json!(caller.artifact_url(request).await?))
        }
        (ARTIFACT_SERVICE, "DeleteArtifact") => {
            let request = parse(body)?;
            Ok(json!(caller.delete_artifact(request).await?))
        }
        _ => Err(TwirpError::new(
            "bad_route",
            format!("no such method: {service}/{method}"),
        )),
    }
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, TwirpError> {
    serde_json::from_slice(body)
        .map_err(|error| TwirpError::new("malformed", format!("invalid request body: {error}")))
}

/// Los `int64` de protobuf llegan en JSON como cadena o como número.
fn int64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Int64 {
        Number(i64),
        Text(String),
    }
    match Int64::deserialize(deserializer)? {
        Int64::Number(number) => Ok(number),
        Int64::Text(text) => text.parse().map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Deserialize)]
struct GetCacheEntryDownloadUrlRequest {
    key: String,
    #[serde(default, alias = "restoreKeys")]
    restore_keys: Vec<String>,
    version: String,
}

#[derive(Debug, Serialize)]
struct GetCacheEntryDownloadUrlResponse {
    ok: bool,
    signed_download_url: String,
    matched_key: String,
}

#[derive(Debug, Deserialize)]
struct CreateCacheEntryRequest {
    key: String,
    version: String,
}

#[derive(Debug, Serialize)]
struct CreateCacheEntryResponse {
    ok: bool,
    signed_upload_url: String,
    message: String,
}

#[derive(Debug, Deserialize)]
struct FinalizeCacheEntryUploadRequest {
    key: String,
    version: String,
    #[serde(alias = "sizeBytes", deserialize_with = "int64")]
    size_bytes: i64,
}

#[derive(Debug, Serialize)]
struct FinalizeCacheEntryUploadResponse {
    ok: bool,
    /// `int64` va como cadena en el JSON de protobuf.
    entry_id: String,
    message: String,
}

fn check_key(key: &str) -> Result<(), TwirpError> {
    if key.is_empty() || key.len() > MAX_KEY_LENGTH || key.contains(',') {
        return Err(TwirpError::new(
            "invalid_argument",
            format!("invalid cache key `{key}`: 1 to {MAX_KEY_LENGTH} characters, no commas"),
        ));
    }
    Ok(())
}

fn check_version(version: &str) -> Result<(), TwirpError> {
    if version.is_empty() {
        return Err(TwirpError::new("invalid_argument", "missing cache version"));
    }
    Ok(())
}

/// Una llamada ya autenticada.
struct Caller {
    token: String,
    grant: Grant,
    shared: Arc<Shared>,
}

impl Caller {
    fn write_ref(&self) -> &str {
        self.grant.refs.first().map_or("", String::as_str)
    }

    fn entry_id(&self, key: &str, version: &str) -> EntryId {
        EntryId {
            repository: self.grant.repository.clone(),
            git_ref: self.write_ref().to_owned(),
            key: key.to_owned(),
            version: version.to_owned(),
        }
    }

    async fn cache_download_url(
        &self,
        request: GetCacheEntryDownloadUrlRequest,
    ) -> Result<GetCacheEntryDownloadUrlResponse, TwirpError> {
        let mut keys = vec![request.key];
        keys.extend(request.restore_keys);
        if keys.len() > MAX_KEYS {
            return Err(TwirpError::new(
                "invalid_argument",
                format!("at most {MAX_KEYS} keys can be looked up"),
            ));
        }
        for key in &keys {
            check_key(key)?;
        }
        check_version(&request.version)?;
        let shared = Arc::clone(&self.shared);
        let grant = self.grant.clone();
        let found = tokio::task::spawn_blocking(move || {
            shared
                .cache
                .find(&grant.repository, &grant.refs, &keys, &request.version)
        })
        .await
        .map_err(TwirpError::internal)?
        .map_err(TwirpError::internal)?;
        let Some(found) = found else {
            return Ok(GetCacheEntryDownloadUrlResponse {
                ok: false,
                signed_download_url: String::new(),
                matched_key: String::new(),
            });
        };
        let id = random_hex(16).map_err(TwirpError::internal)?;
        self.shared.lock()?.blobs.insert(
            id.clone(),
            Blob::Download(Download {
                token: self.token.clone(),
                path: found.archive,
                content_type: "application/octet-stream".to_owned(),
                file_name: None,
            }),
        );
        Ok(GetCacheEntryDownloadUrlResponse {
            ok: true,
            signed_download_url: self.shared.blob_url(&id),
            matched_key: found.entry.key,
        })
    }

    async fn create_cache_entry(
        &self,
        request: CreateCacheEntryRequest,
    ) -> Result<CreateCacheEntryResponse, TwirpError> {
        check_key(&request.key)?;
        check_version(&request.version)?;
        let refused = |message: &str| CreateCacheEntryResponse {
            ok: false,
            signed_upload_url: String::new(),
            message: message.to_owned(),
        };
        let entry = self.entry_id(&request.key, &request.version);
        if self.shared.lock()?.reservations.contains_key(&entry) {
            return Ok(refused(
                "another job is already uploading a cache entry with this key and version",
            ));
        }
        if self.shared.cache.contains(
            &entry.repository,
            &entry.git_ref,
            &entry.key,
            &entry.version,
        ) {
            return Ok(refused(
                "a cache entry with this key and version already exists",
            ));
        }
        let dir = self
            .shared
            .cache
            .new_upload()
            .map_err(TwirpError::internal)?;
        let id = random_hex(16).map_err(TwirpError::internal)?;
        let mut inner = self.shared.lock()?;
        // Otra reserva pudo colarse mientras se creaba la carpeta.
        if inner.reservations.contains_key(&entry) {
            drop(inner);
            discard(&dir);
            return Ok(refused(
                "another job is already uploading a cache entry with this key and version",
            ));
        }
        inner.reservations.insert(entry, id.clone());
        inner.blobs.insert(
            id.clone(),
            Blob::Upload(Upload {
                token: self.token.clone(),
                dir,
                committed: false,
            }),
        );
        Ok(CreateCacheEntryResponse {
            ok: true,
            signed_upload_url: self.shared.blob_url(&id),
            message: String::new(),
        })
    }

    async fn finalize_cache_entry(
        &self,
        request: FinalizeCacheEntryUploadRequest,
    ) -> Result<FinalizeCacheEntryUploadResponse, TwirpError> {
        check_key(&request.key)?;
        check_version(&request.version)?;
        let refused = |message: String| FinalizeCacheEntryUploadResponse {
            ok: false,
            entry_id: String::new(),
            message,
        };
        let entry_id = self.entry_id(&request.key, &request.version);
        let upload = {
            let mut inner = self.shared.lock()?;
            let Some(blob_id) = inner.reservations.get(&entry_id).cloned() else {
                return Ok(refused(
                    "no upload was reserved for this key and version".to_owned(),
                ));
            };
            let upload = match inner.blobs.get(&blob_id) {
                Some(Blob::Upload(upload)) if upload.token == self.token => upload.clone(),
                _ => {
                    return Ok(refused(
                        "the upload for this key and version belongs to another job".to_owned(),
                    ));
                }
            };
            if !upload.committed {
                return Ok(refused(
                    "nothing was uploaded for this key and version".to_owned(),
                ));
            }
            inner.reservations.remove(&entry_id);
            inner.blobs.remove(&blob_id);
            upload
        };
        let archive = CacheStore::upload_archive(&upload.dir);
        let size = tokio::fs::metadata(&archive)
            .await
            .map_err(TwirpError::internal)?
            .len();
        if u64::try_from(request.size_bytes).ok() != Some(size) {
            discard(&upload.dir);
            return Ok(refused(format!(
                "the upload has {size} bytes but the request says {}",
                request.size_bytes
            )));
        }
        let created_at = now_millis();
        let entry = CacheEntry {
            id: i64::try_from(created_at).unwrap_or(i64::MAX),
            key: request.key,
            version: request.version,
            size_bytes: size,
            created_at,
            git_ref: entry_id.git_ref,
        };
        let shared = Arc::clone(&self.shared);
        let repository = entry_id.repository;
        let stored = entry.clone();
        let published = tokio::task::spawn_blocking(move || {
            shared.cache.publish(&upload.dir, &repository, &stored)
        })
        .await
        .map_err(TwirpError::internal)?
        .map_err(TwirpError::internal)?;
        if !published {
            return Ok(refused(
                "a cache entry with this key and version already exists".to_owned(),
            ));
        }
        Ok(FinalizeCacheEntryUploadResponse {
            ok: true,
            entry_id: entry.id.to_string(),
            message: String::new(),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Artefactos

/// `google.protobuf.StringValue` en JSON es la cadena sin envolver; se acepta también envuelta.
fn wrapped_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Wrapped {
        Plain(String),
        Object { value: String },
    }
    Ok(
        Option::<Wrapped>::deserialize(deserializer)?.map(|wrapped| match wrapped {
            Wrapped::Plain(value) | Wrapped::Object { value } => value,
        }),
    )
}

/// `google.protobuf.Int64Value`: número o cadena, sin envolver o envuelto.
fn wrapped_int64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Wrapped {
        Number(i64),
        Text(String),
        Object { value: serde_json::Value },
    }
    let Some(wrapped) = Option::<Wrapped>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let parsed = match wrapped {
        Wrapped::Number(number) => Some(number),
        Wrapped::Text(text) => text.parse().ok(),
        Wrapped::Object { value } => match value {
            serde_json::Value::Number(number) => number.as_i64(),
            serde_json::Value::String(text) => text.parse().ok(),
            _ => None,
        },
    };
    parsed
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("expected an int64"))
}

#[derive(Debug, Deserialize)]
struct CreateArtifactRequest {
    #[serde(alias = "workflowRunBackendId")]
    workflow_run_backend_id: String,
    #[serde(alias = "workflowJobRunBackendId")]
    workflow_job_run_backend_id: String,
    name: String,
    #[serde(default, alias = "expiresAt")]
    expires_at: Option<String>,
    #[serde(default, alias = "mimeType", deserialize_with = "wrapped_string")]
    mime_type: Option<String>,
}

#[derive(Debug, Serialize)]
struct CreateArtifactResponse {
    ok: bool,
    signed_upload_url: String,
}

#[derive(Debug, Deserialize)]
struct FinalizeArtifactRequest {
    #[serde(alias = "workflowRunBackendId")]
    workflow_run_backend_id: String,
    #[serde(alias = "workflowJobRunBackendId")]
    workflow_job_run_backend_id: String,
    name: String,
    #[serde(deserialize_with = "int64")]
    size: i64,
    #[serde(default, deserialize_with = "wrapped_string")]
    hash: Option<String>,
}

#[derive(Debug, Serialize)]
struct FinalizeArtifactResponse {
    ok: bool,
    artifact_id: String,
}

#[derive(Debug, Deserialize)]
struct ListArtifactsRequest {
    #[serde(alias = "workflowRunBackendId")]
    workflow_run_backend_id: String,
    #[serde(default, alias = "nameFilter", deserialize_with = "wrapped_string")]
    name_filter: Option<String>,
    #[serde(default, alias = "idFilter", deserialize_with = "wrapped_int64")]
    id_filter: Option<i64>,
}

#[derive(Debug, Serialize)]
struct ListArtifactsResponse {
    artifacts: Vec<MonolithArtifact>,
}

#[derive(Debug, Serialize)]
struct MonolithArtifact {
    workflow_run_backend_id: String,
    workflow_job_run_backend_id: String,
    database_id: String,
    name: String,
    size: String,
    created_at: String,
    digest: String,
}

/// `GetSignedArtifactURL` y `DeleteArtifact` piden lo mismo.
#[derive(Debug, Deserialize)]
struct NamedArtifactRequest {
    #[serde(alias = "workflowRunBackendId")]
    workflow_run_backend_id: String,
    name: String,
}

#[derive(Debug, Serialize)]
struct GetSignedArtifactUrlResponse {
    signed_url: String,
}

#[derive(Debug, Serialize)]
struct DeleteArtifactResponse {
    ok: bool,
    artifact_id: String,
}

fn run_backend_id(run_id: u64) -> String {
    format!("lcr-{run_id}")
}

/// Los nombres los valida ya `upload-artifact`; aquí basta con que no estén vacíos ni rompan la
/// cabecera de la bajada. En disco nunca se usan: las carpetas van por id.
fn check_artifact_name(name: &str) -> Result<(), TwirpError> {
    if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
        return Err(TwirpError::new(
            "invalid_argument",
            format!("invalid artifact name `{name}`"),
        ));
    }
    Ok(())
}

impl Caller {
    /// Los artefactos son de la ejecución del token: otra ejecución no se puede ni nombrar.
    fn check_run(&self, run_backend_id: &str) -> Result<(), TwirpError> {
        if run_backend_id != run_backend_id_of(&self.grant) {
            return Err(TwirpError::new(
                "permission_denied",
                format!(
                    "this job can only use the artifacts of its own run ({}), not `{run_backend_id}`",
                    run_backend_id_of(&self.grant)
                ),
            ));
        }
        Ok(())
    }

    fn check_job(&self, job_backend_id: &str) -> Result<(), TwirpError> {
        if job_backend_id != self.grant.job_backend_id {
            return Err(TwirpError::new(
                "permission_denied",
                "an artifact can only be uploaded by the job the token belongs to",
            ));
        }
        Ok(())
    }

    async fn stored_artifacts(&self) -> Result<Vec<Artifact>, TwirpError> {
        let shared = Arc::clone(&self.shared);
        let run_id = self.grant.run_id;
        tokio::task::spawn_blocking(move || shared.artifacts.list(run_id, now_millis()))
            .await
            .map_err(TwirpError::internal)?
            .map_err(TwirpError::internal)
    }

    async fn create_artifact(
        &self,
        request: CreateArtifactRequest,
    ) -> Result<CreateArtifactResponse, TwirpError> {
        self.check_run(&request.workflow_run_backend_id)?;
        self.check_job(&request.workflow_job_run_backend_id)?;
        check_artifact_name(&request.name)?;
        let created_at = now_millis();
        let requested_expiry = match request.expires_at.as_deref() {
            Some(text) => Some(parse_rfc3339(text).ok_or_else(|| {
                TwirpError::new("invalid_argument", format!("invalid expires_at `{text}`"))
            })?),
            None => None,
        };
        let already_exists = || {
            TwirpError::new(
                "already_exists",
                format!(
                    "an artifact named `{}` already exists in this run; \
                     use a different name or `overwrite: true`",
                    request.name
                ),
            )
        };
        let key = (self.grant.run_id, request.name.clone());
        if self.shared.lock()?.artifact_uploads.contains_key(&key) {
            return Err(already_exists());
        }
        if self
            .stored_artifacts()
            .await?
            .iter()
            .any(|artifact| artifact.name == request.name)
        {
            return Err(already_exists());
        }
        let dir = self
            .shared
            .cache
            .new_upload()
            .map_err(TwirpError::internal)?;
        let id = random_hex(16).map_err(TwirpError::internal)?;
        let mut inner = self.shared.lock()?;
        if inner.artifact_uploads.contains_key(&key) {
            drop(inner);
            discard(&dir);
            return Err(already_exists());
        }
        inner.artifact_uploads.insert(
            key,
            PendingArtifact {
                blob: id.clone(),
                mime_type: request
                    .mime_type
                    .filter(|mime| !mime.trim().is_empty())
                    .unwrap_or_else(|| ZIP_MIME.to_owned()),
                expires_at: expiry(created_at, requested_expiry),
            },
        );
        inner.blobs.insert(
            id.clone(),
            Blob::Upload(Upload {
                token: self.token.clone(),
                dir,
                committed: false,
            }),
        );
        Ok(CreateArtifactResponse {
            ok: true,
            signed_upload_url: self.shared.blob_url(&id),
        })
    }

    async fn finalize_artifact(
        &self,
        request: FinalizeArtifactRequest,
    ) -> Result<FinalizeArtifactResponse, TwirpError> {
        self.check_run(&request.workflow_run_backend_id)?;
        self.check_job(&request.workflow_job_run_backend_id)?;
        let key = (self.grant.run_id, request.name.clone());
        let (pending, upload) = {
            let inner = self.shared.lock()?;
            let Some(pending) = inner.artifact_uploads.get(&key).cloned() else {
                return Err(TwirpError::new(
                    "failed_precondition",
                    format!("no upload was started for artifact `{}`", request.name),
                ));
            };
            let upload = match inner.blobs.get(&pending.blob) {
                Some(Blob::Upload(upload)) if upload.token == self.token => upload.clone(),
                _ => {
                    return Err(TwirpError::new(
                        "permission_denied",
                        "the upload of this artifact belongs to another job",
                    ));
                }
            };
            if !upload.committed {
                return Err(TwirpError::new(
                    "failed_precondition",
                    format!("nothing was uploaded for artifact `{}`", request.name),
                ));
            }
            (pending, upload)
        };
        // A partir de aquí la subida se publica o se tira: en ningún caso se puede reintentar.
        {
            let mut inner = self.shared.lock()?;
            inner.artifact_uploads.remove(&key);
            inner.blobs.remove(&pending.blob);
        }
        let content = ArtifactStore::upload_content(&upload.dir);
        let hashed = content.clone();
        let (size, digest) = tokio::task::spawn_blocking(move || file_digest(&hashed))
            .await
            .map_err(TwirpError::internal)?
            .map_err(TwirpError::internal)?;
        let rejected = |message: String| {
            discard(&upload.dir);
            TwirpError::new("invalid_argument", message)
        };
        if u64::try_from(request.size).ok() != Some(size) {
            return Err(rejected(format!(
                "artifact `{}` has {size} bytes but the request says {}",
                request.name, request.size
            )));
        }
        if let Some(hash) = request.hash.as_deref().filter(|hash| !hash.is_empty())
            && !hash.eq_ignore_ascii_case(&digest)
        {
            return Err(rejected(format!(
                "artifact `{}` arrived with digest {digest}, not {hash}: the upload was corrupted",
                request.name
            )));
        }
        let new = NewArtifact {
            name: request.name.clone(),
            job_backend_id: self.grant.job_backend_id.clone(),
            size_bytes: size,
            digest,
            mime_type: pending.mime_type,
            created_at: now_millis(),
            expires_at: pending.expires_at,
        };
        let shared = Arc::clone(&self.shared);
        let run_id = self.grant.run_id;
        let dir = upload.dir.clone();
        let published =
            tokio::task::spawn_blocking(move || shared.artifacts.publish(&dir, run_id, new))
                .await
                .map_err(TwirpError::internal)?
                .map_err(TwirpError::internal)?;
        match published {
            Some(artifact) => Ok(FinalizeArtifactResponse {
                ok: true,
                artifact_id: artifact.id.to_string(),
            }),
            None => Err(TwirpError::new(
                "already_exists",
                format!(
                    "an artifact named `{}` already exists in this run",
                    request.name
                ),
            )),
        }
    }

    async fn list_artifacts(
        &self,
        request: ListArtifactsRequest,
    ) -> Result<ListArtifactsResponse, TwirpError> {
        self.check_run(&request.workflow_run_backend_id)?;
        let run_backend_id = run_backend_id_of(&self.grant);
        let artifacts = self
            .stored_artifacts()
            .await?
            .into_iter()
            .filter(|artifact| {
                request
                    .name_filter
                    .as_deref()
                    .is_none_or(|name| artifact.name == name)
                    && request.id_filter.is_none_or(|id| artifact.id == id)
            })
            .map(|artifact| MonolithArtifact {
                workflow_run_backend_id: run_backend_id.clone(),
                workflow_job_run_backend_id: artifact.job_backend_id,
                database_id: artifact.id.to_string(),
                name: artifact.name,
                size: artifact.size_bytes.to_string(),
                created_at: format_rfc3339(artifact.created_at),
                digest: artifact.digest,
            })
            .collect();
        Ok(ListArtifactsResponse { artifacts })
    }

    async fn artifact_url(
        &self,
        request: NamedArtifactRequest,
    ) -> Result<GetSignedArtifactUrlResponse, TwirpError> {
        self.check_run(&request.workflow_run_backend_id)?;
        let artifact = self
            .stored_artifacts()
            .await?
            .into_iter()
            .find(|artifact| artifact.name == request.name)
            .ok_or_else(|| artifact_not_found(&request.name))?;
        let id = random_hex(16).map_err(TwirpError::internal)?;
        let file_name = artifact.file_name();
        self.shared.lock()?.blobs.insert(
            id.clone(),
            Blob::Download(Download {
                token: self.token.clone(),
                path: self
                    .shared
                    .artifacts
                    .content_path(self.grant.run_id, artifact.id),
                content_type: artifact.mime_type,
                file_name: Some(file_name),
            }),
        );
        Ok(GetSignedArtifactUrlResponse {
            signed_url: self.shared.blob_url(&id),
        })
    }

    async fn delete_artifact(
        &self,
        request: NamedArtifactRequest,
    ) -> Result<DeleteArtifactResponse, TwirpError> {
        self.check_run(&request.workflow_run_backend_id)?;
        let shared = Arc::clone(&self.shared);
        let run_id = self.grant.run_id;
        let name = request.name.clone();
        let deleted = tokio::task::spawn_blocking(move || shared.artifacts.delete(run_id, &name))
            .await
            .map_err(TwirpError::internal)?
            .map_err(TwirpError::internal)?
            .ok_or_else(|| artifact_not_found(&request.name))?;
        Ok(DeleteArtifactResponse {
            ok: true,
            artifact_id: deleted.to_string(),
        })
    }
}

fn run_backend_id_of(grant: &Grant) -> String {
    run_backend_id(grant.run_id)
}

fn artifact_not_found(name: &str) -> TwirpError {
    TwirpError::new(
        "not_found",
        format!("artifact `{name}` does not exist in this run (or it has expired)"),
    )
}

/// Tamaño y `sha256:<hex>` de un fichero, leyéndolo por trozos.
fn file_digest(path: &Path) -> Result<(u64, String), ResultsError> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file = std::fs::File::open(path).map_err(ResultsError::io(path))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut size: u64 = 0;
    loop {
        let read = file.read(&mut buffer).map_err(ResultsError::io(path))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((size, format!("sha256:{}", hex(&hasher.finalize()))))
}

// ---------------------------------------------------------------------------------------------
// Blobs

/// Error de blob con el cuerpo XML de Azure, que el SDK convierte en un error legible.
#[derive(Debug)]
struct BlobError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl BlobError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "BlobNotFound",
            "the blob does not exist or its URL has expired",
        )
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalError",
            error.to_string(),
        )
    }
}

impl From<Poisoned> for BlobError {
    fn from(error: Poisoned) -> Self {
        Self::internal(error.message)
    }
}

impl IntoResponse for BlobError {
    fn into_response(self) -> Response {
        let message = self
            .message
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><Error><Code>{}</Code>\
             <Message>{message}</Message></Error>",
            self.code
        );
        let mut response = (
            self.status,
            [(header::CONTENT_TYPE, "application/xml")],
            body,
        )
            .into_response();
        if let Ok(code) = HeaderValue::from_str(self.code) {
            response.headers_mut().insert("x-ms-error-code", code);
        }
        response
    }
}

#[derive(Debug, Deserialize)]
struct BlobQuery {
    comp: Option<String>,
    blockid: Option<String>,
}

async fn download_blob(
    State(shared): State<Arc<Shared>>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let download = match shared.lock() {
        Ok(inner) => match inner.blobs.get(&id) {
            Some(Blob::Download(download)) => Some(download.clone()),
            _ => None,
        },
        Err(error) => return BlobError::from(error).into_response(),
    };
    let Some(download) = download else {
        return BlobError::not_found().into_response();
    };
    let file = match tokio::fs::File::open(&download.path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return BlobError::not_found().into_response();
        }
        Err(error) => return BlobError::internal(error).into_response(),
    };
    let length = match file.metadata().await {
        Ok(metadata) => metadata.len(),
        Err(error) => return BlobError::internal(error).into_response(),
    };
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, download.content_type),
            (header::CONTENT_LENGTH, length.to_string()),
        ],
        Body::from_stream(ReaderStream::new(file)),
    )
        .into_response();
    if let Some(name) = download.file_name
        && let Ok(value) = HeaderValue::from_str(&content_disposition(&name))
    {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

/// `attachment; filename*=UTF-8''…` (RFC 5987), que `download-artifact` prefiere y decodifica.
fn content_disposition(name: &str) -> String {
    let mut encoded = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("attachment; filename*=UTF-8''{encoded}")
}

async fn upload_blob(
    State(shared): State<Arc<Shared>>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<BlobQuery>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match upload(shared, &id, query, &headers, body).await {
        Ok(()) => {
            let mut response = StatusCode::CREATED.into_response();
            let headers = response.headers_mut();
            if let Ok(Ok(request_id)) = random_hex(16).map(HeaderValue::try_from) {
                headers.insert("x-ms-request-id", request_id);
            }
            headers.insert("x-ms-version", HeaderValue::from_static("2024-11-04"));
            headers.insert(
                "x-ms-request-server-encrypted",
                HeaderValue::from_static("false"),
            );
            response
        }
        Err(error) => error.into_response(),
    }
}

async fn upload(
    shared: Arc<Shared>,
    id: &str,
    query: BlobQuery,
    headers: &HeaderMap,
    body: Body,
) -> Result<(), BlobError> {
    let dir = match shared.lock()?.blobs.get(id) {
        Some(Blob::Upload(upload)) => upload.dir.clone(),
        _ => return Err(BlobError::not_found()),
    };
    match query.comp.as_deref() {
        None => {
            let blob_type = headers
                .get("x-ms-blob-type")
                .and_then(|value| value.to_str().ok());
            if blob_type != Some("BlockBlob") {
                return Err(BlobError::new(
                    StatusCode::BAD_REQUEST,
                    "InvalidHeaderValue",
                    "only block blobs (x-ms-blob-type: BlockBlob) can be uploaded",
                ));
            }
            let partial = dir.join("archive.part");
            write_body(body, &partial, MAX_ENTRY_BYTES).await?;
            tokio::fs::rename(&partial, CacheStore::upload_archive(&dir))
                .await
                .map_err(BlobError::internal)?;
        }
        Some("block") => {
            let block_id = query.blockid.filter(|id| !id.is_empty()).ok_or_else(|| {
                BlobError::new(
                    StatusCode::BAD_REQUEST,
                    "MissingRequiredQueryParameter",
                    "Put Block needs a blockid",
                )
            })?;
            let blocks = dir.join("blocks");
            tokio::fs::create_dir_all(&blocks)
                .await
                .map_err(BlobError::internal)?;
            write_body(
                body,
                &blocks.join(hex(block_id.as_bytes())),
                MAX_ENTRY_BYTES,
            )
            .await?;
            // Un bloque nuevo no cambia el contenido confirmado: en Azure solo lo hace la lista.
            return Ok(());
        }
        Some("blocklist") => {
            let bytes = axum::body::to_bytes(body, MAX_BLOCK_LIST_BYTES)
                .await
                .map_err(|error| {
                    BlobError::new(StatusCode::BAD_REQUEST, "InvalidInput", error.to_string())
                })?;
            let xml = String::from_utf8(bytes.to_vec()).map_err(|_| {
                BlobError::new(
                    StatusCode::BAD_REQUEST,
                    "InvalidXmlDocument",
                    "the block list is not UTF-8",
                )
            })?;
            let blocks = parse_block_list(&xml).map_err(|reason| {
                BlobError::new(StatusCode::BAD_REQUEST, "InvalidXmlDocument", reason)
            })?;
            let target = dir.clone();
            tokio::task::spawn_blocking(move || commit_blocks(&target, &blocks))
                .await
                .map_err(BlobError::internal)??;
        }
        Some(other) => {
            return Err(BlobError::new(
                StatusCode::BAD_REQUEST,
                "InvalidQueryParameterValue",
                format!("comp={other} is not supported"),
            ));
        }
    }
    if let Some(Blob::Upload(upload)) = shared.lock()?.blobs.get_mut(id) {
        upload.committed = true;
    }
    Ok(())
}

/// Escribe el cuerpo en `path` sin pasar de `limit` bytes; si pasa, borra lo escrito.
async fn write_body(body: Body, path: &Path, limit: u64) -> Result<u64, BlobError> {
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(BlobError::internal)?;
    let mut stream = body.into_data_stream();
    let mut total: u64 = 0;
    let result = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                BlobError::new(StatusCode::BAD_REQUEST, "InvalidInput", error.to_string())
            })?;
            total += chunk.len() as u64;
            if total > limit {
                return Err(BlobError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "RequestBodyTooLarge",
                    format!("an upload can have at most {limit} bytes"),
                ));
            }
            file.write_all(&chunk).await.map_err(BlobError::internal)?;
        }
        file.flush().await.map_err(BlobError::internal)
    }
    .await;
    if let Err(error) = result {
        drop(file);
        let _ = tokio::fs::remove_file(path).await;
        return Err(error);
    }
    Ok(total)
}

/// `Put Block List`: junta los bloques en orden en el archivo de la subida.
fn commit_blocks(dir: &Path, blocks: &[BlockRef]) -> Result<(), BlobError> {
    let partial = dir.join("archive.part");
    let mut output = std::fs::File::create(&partial).map_err(BlobError::internal)?;
    let mut total: u64 = 0;
    for block in blocks {
        if let BlockRef::Committed(id) = block {
            return Err(BlobError::new(
                StatusCode::BAD_REQUEST,
                "InvalidBlockList",
                format!("block `{id}` was never committed here"),
            ));
        }
        let path = dir.join("blocks").join(hex(block.id().as_bytes()));
        let mut input = match std::fs::File::open(&path) {
            Ok(input) => input,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(BlobError::new(
                    StatusCode::BAD_REQUEST,
                    "InvalidBlockList",
                    format!("block `{}` was not uploaded", block.id()),
                ));
            }
            Err(error) => return Err(BlobError::internal(error)),
        };
        total += std::io::copy(&mut input, &mut output).map_err(BlobError::internal)?;
        if total > MAX_ENTRY_BYTES {
            return Err(BlobError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "RequestBodyTooLarge",
                format!("an upload can have at most {MAX_ENTRY_BYTES} bytes"),
            ));
        }
    }
    output.sync_all().map_err(BlobError::internal)?;
    drop(output);
    std::fs::rename(&partial, CacheStore::upload_archive(dir)).map_err(BlobError::internal)
}

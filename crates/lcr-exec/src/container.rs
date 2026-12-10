//! Ciclo de vida de los contenedores de los jobs: crear, arrancar y borrar siempre.
//!
//! Cada job tiene su contenedor desechable, creado desde la imagen que da [`crate::ImageMap`], con
//! límites de CPU, memoria y procesos, sin privilegios ni socket de Docker y con el workspace del
//! repo montado. Los pasos se ejecutan después dentro de él con `exec`, así que el contenedor solo
//! tiene que quedarse vivo sin hacer nada.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use bollard::Docker;
use bollard::body_full;
use bollard::container::LogOutput;
use bollard::errors::Error as DockerError;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{ContainerCreateBody, HostConfig, Mount, MountType, VolumeCreateRequest};
use bollard::query_parameters::{
    BuildImageOptionsBuilder, CreateContainerOptionsBuilder, CreateImageOptionsBuilder,
    DataUsageOptions, DownloadFromContainerOptionsBuilder, InspectContainerOptions,
    ListContainersOptionsBuilder, LogsOptionsBuilder, RemoveContainerOptionsBuilder,
    RemoveVolumeOptions, UploadToContainerOptionsBuilder,
};
use futures_util::StreamExt;
use thiserror::Error;

use crate::context::RUNNER_TEMP_DIR;
use crate::dep_cache::{
    CacheVolume, DEP_CACHE_LABEL, DependencyCache, UsageMarks, VolumeUsage, image_home,
    select_evictions,
};
use crate::docker_action::ACTION_HOME_DIR;

/// Etiqueta que marca un contenedor como de `lcr`; la limpieza nunca toca otros.
pub const MANAGED_LABEL: &str = "lcr.managed";
/// PID del proceso `lcr` dueño del contenedor, para no borrar los de otra ejecución viva.
pub const OWNER_PID_LABEL: &str = "lcr.owner-pid";
/// Nombre del job, solo para reconocerlo en `docker ps`.
pub const JOB_LABEL: &str = "lcr.job";
/// Dónde ve el job el checkout del repo (el mismo sitio que usa GitHub en las acciones de Docker).
pub const WORKSPACE_DIR: &str = "/github/workspace";
/// Dónde ve el job el código de las acciones remotas, de solo lectura.
pub const ACTIONS_DIR: &str = "/github/actions";
/// Contenedor del job del que cuelga el de una acción de Docker: se borra con él.
pub const PARENT_LABEL: &str = "lcr.parent";
/// Hueco del paso (ver [`crate::StepPhase::slot`]) que lanzó el contenedor de una acción.
pub const SLOT_LABEL: &str = "lcr.slot";
/// Carpetas del job que van en volúmenes anónimos en vez de en su capa, para que los
/// contenedores de las acciones de Docker las vean en la misma ruta: scripts y ficheros de
/// comandos (`RUNNER_TEMP`), el JSON del evento y el `HOME` de esas acciones.
pub const SHARED_DIRS: [&str; 3] = [RUNNER_TEMP_DIR, "/github/workflow", ACTION_HOME_DIR];

/// Capacidades de root que Docker da por defecto y que se le quitan a todo contenedor de `lcr`
/// (ADR 0024). `NET_RAW` permite fabricar paquetes a mano (suplantar ARP o DNS en la red del
/// PC); `ping` no la necesita porque Docker abre `net.ipv4.ping_group_range`. `MKNOD` crea
/// ficheros de dispositivo, que un build no usa.
pub const DROPPED_CAPABILITIES: [&str; 2] = ["NET_RAW", "MKNOD"];

fn dropped_capabilities() -> Vec<String> {
    DROPPED_CAPABILITIES
        .iter()
        .map(|capability| (*capability).to_owned())
        .collect()
}

/// Rutas habituales del socket de Docker (normal y rootless) que un workspace nunca puede contener.
const DOCKER_SOCKETS: [&str; 2] = ["/var/run/docker.sock", "/run/docker.sock"];

#[derive(Debug, Error)]
pub enum ExecError {
    #[error("cannot connect to the Docker daemon: {0}")]
    Connect(#[source] DockerError),
    #[error("invalid resource limits: {0}")]
    InvalidLimits(String),
    #[error("workspace `{path}` cannot be mounted: {reason}")]
    InvalidWorkspace { path: PathBuf, reason: String },
    #[error("pulling image `{image}` failed: {message}")]
    Pull { image: String, message: String },
    #[error("building image `{image}` failed: {message}")]
    Build { image: String, message: String },
    #[error("cannot write `{path}` into the container: {reason}")]
    WriteFile { path: String, reason: String },
    #[error("cannot read `{path}` from the container: {reason}")]
    ReadFile { path: String, reason: String },
    #[error("docker did not report the exit code of `{0}`")]
    MissingExitCode(String),
    /// El nombre va fijo en el mensaje: es [`crate::network::JOB_NETWORK`].
    #[error("the Docker network `lcr-jobs` for jobs cannot be used: {0}")]
    JobNetwork(String),
    #[error("docker could not {action}: {source}")]
    Docker {
        action: String,
        #[source]
        source: DockerError,
    },
}

impl ExecError {
    /// Si el fallo es de la imagen de un paso (no se puede bajar o construir), que hace fallar
    /// el paso, y no del demonio, que corta el job.
    pub fn is_image_error(&self) -> bool {
        matches!(self, ExecError::Pull { .. } | ExecError::Build { .. })
    }

    fn docker(action: impl Into<String>, source: DockerError) -> Self {
        Self::Docker {
            action: action.into(),
            source,
        }
    }
}

/// Recursos máximos de un job. Por defecto, las 4 CPU de un runner Linux público de GitHub y la
/// mitad de su memoria (16 GB): con menos CPU, herramientas que se fían del número de núcleos
/// (Playwright, Jest) agotaban sus tiempos donde en GitHub pasan. Que el PC siga siendo de uso
/// diario lo controla cuántos jobs van a la vez, no lo que tiene cada uno.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceLimits {
    /// Milésimas de CPU (`2000` son dos núcleos).
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    /// Tope de procesos, para que una bomba de `fork` no tumbe el PC.
    pub pids: u32,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            cpu_millis: 4_000,
            memory_bytes: 8 * 1024 * 1024 * 1024,
            pids: 4_096,
        }
    }
}

impl ResourceLimits {
    fn validate(&self) -> Result<(), ExecError> {
        if self.cpu_millis == 0 {
            return Err(ExecError::InvalidLimits(
                "cpu must be above zero".to_owned(),
            ));
        }
        // Docker rechaza menos de 6 MiB; con menos tampoco arranca nada útil.
        if self.memory_bytes < 64 * 1024 * 1024 {
            return Err(ExecError::InvalidLimits(
                "memory must be at least 64 MiB".to_owned(),
            ));
        }
        if i64::try_from(self.memory_bytes).is_err() {
            return Err(ExecError::InvalidLimits("memory is too large".to_owned()));
        }
        if self.pids == 0 {
            return Err(ExecError::InvalidLimits(
                "process limit must be above zero".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Lo necesario para crear el contenedor de un job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSpec {
    pub image: String,
    pub job: String,
    /// Directorio del checkout en el host; se monta en [`WORKSPACE_DIR`].
    pub workspace: PathBuf,
    pub limits: ResourceLimits,
    /// `uid:gid` a quien se devuelve el workspace al acabar el job. Los pasos corren como root y
    /// lo que crean en el checkout es de root: sin esto, el usuario del host no podría borrarlo.
    pub workspace_owner: Option<(u32, u32)>,
    /// Carpetas del host que el job ve de solo lectura (el código de las acciones).
    pub read_only_mounts: Vec<ReadOnlyMount>,
    /// Cachés de dependencias del repo que se piden para el job (ADR 0011); [`crate::run_job`]
    /// las convierte en [`ContainerSpec::cache_volumes`] según el `HOME` de la imagen.
    pub dependency_cache: Option<DependencyCache>,
    /// Volúmenes con nombre que se montan de lectura y escritura y sobreviven al contenedor.
    pub cache_volumes: Vec<CacheVolume>,
}

/// Una carpeta del host montada de solo lectura dentro del contenedor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOnlyMount {
    pub source: PathBuf,
    /// Ruta absoluta dentro del contenedor.
    pub target: String,
}

impl ContainerSpec {
    pub fn new(image: impl Into<String>, job: impl Into<String>, workspace: PathBuf) -> Self {
        Self {
            image: image.into(),
            job: job.into(),
            workspace,
            limits: ResourceLimits::default(),
            workspace_owner: None,
            read_only_mounts: Vec::new(),
            dependency_cache: None,
            cache_volumes: Vec::new(),
        }
    }

    /// Cuerpo de la petición de creación. Recibe el workspace ya comprobado y el PID dueño para
    /// poder probarlo sin Docker.
    fn create_body(
        &self,
        workspace: &Path,
        extra: &[ReadOnlyMount],
        owner_pid: u32,
    ) -> Result<ContainerCreateBody, ExecError> {
        self.limits.validate()?;
        check_cache_volumes(&self.cache_volumes, workspace)?;
        let memory = i64::try_from(self.limits.memory_bytes)
            .map_err(|_| ExecError::InvalidLimits("memory is too large".to_owned()))?;
        let labels = HashMap::from([
            (MANAGED_LABEL.to_owned(), "true".to_owned()),
            (OWNER_PID_LABEL.to_owned(), owner_pid.to_string()),
            (JOB_LABEL.to_owned(), self.job.clone()),
        ]);
        let host_config = HostConfig {
            privileged: Some(false),
            // La imagen de `act` corre como root, así que esto no rompe `sudo`, pero impide que un
            // binario setuid gane lo que el contenedor no tiene.
            security_opt: Some(vec!["no-new-privileges".to_owned()]),
            nano_cpus: Some(i64::from(self.limits.cpu_millis) * 1_000_000),
            memory: Some(memory),
            // Igual que la memoria: sin swap extra, el job no puede comerse el disco del PC.
            memory_swap: Some(memory),
            pids_limit: Some(i64::from(self.limits.pids)),
            // `init` recoge los procesos huérfanos que dejan los pasos y hace que `tail` muera con
            // la señal de parada en vez de esperar al SIGKILL.
            init: Some(true),
            // El borrado lo hace `lcr` explícitamente; con auto_remove competirían los dos.
            auto_remove: Some(false),
            cap_drop: Some(dropped_capabilities()),
            network_mode: Some(crate::network::JOB_NETWORK.to_owned()),
            mounts: Some(
                std::iter::once(Mount {
                    target: Some(WORKSPACE_DIR.to_owned()),
                    source: Some(workspace.to_string_lossy().into_owned()),
                    typ: Some(MountType::BIND),
                    read_only: Some(false),
                    ..Default::default()
                })
                .chain(extra.iter().map(|mount| Mount {
                    target: Some(mount.target.clone()),
                    source: Some(mount.source.to_string_lossy().into_owned()),
                    typ: Some(MountType::BIND),
                    read_only: Some(true),
                    ..Default::default()
                }))
                // Sin `source` Docker crea un volumen anónimo, que se va con el contenedor.
                .chain(SHARED_DIRS.iter().map(|dir| Mount {
                    target: Some((*dir).to_owned()),
                    typ: Some(MountType::VOLUME),
                    read_only: Some(false),
                    ..Default::default()
                }))
                .chain(self.cache_volumes.iter().map(|volume| Mount {
                    target: Some(volume.target.clone()),
                    source: Some(volume.name.clone()),
                    typ: Some(MountType::VOLUME),
                    read_only: Some(false),
                    ..Default::default()
                }))
                .collect(),
            ),
            ..Default::default()
        };
        Ok(ContainerCreateBody {
            image: Some(self.image.clone()),
            entrypoint: Some(vec!["tail".to_owned()]),
            cmd: Some(vec!["-f".to_owned(), "/dev/null".to_owned()]),
            working_dir: Some(WORKSPACE_DIR.to_owned()),
            labels: Some(labels),
            host_config: Some(host_config),
            ..Default::default()
        })
    }
}

/// Comprueba los montajes de solo lectura igual que el workspace: el socket de Docker no se ve
/// ni de solo lectura, porque con él se habla con el demonio igual. Los destinos tienen que ser
/// absolutos y no pisar el workspace.
fn checked_mounts(mounts: &[ReadOnlyMount]) -> Result<Vec<ReadOnlyMount>, ExecError> {
    mounts
        .iter()
        .map(|mount| {
            let invalid = |reason: String| ExecError::InvalidWorkspace {
                path: mount.source.clone(),
                reason,
            };
            let target = Path::new(&mount.target);
            if !target.is_absolute()
                || target
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
            {
                return Err(invalid(format!(
                    "mount target `{}` must be an absolute path",
                    mount.target
                )));
            }
            if target.starts_with(WORKSPACE_DIR) || Path::new(WORKSPACE_DIR).starts_with(target) {
                return Err(invalid(format!(
                    "mount target `{}` overlaps the workspace",
                    mount.target
                )));
            }
            Ok(ReadOnlyMount {
                source: checked_workspace(&mount.source)?,
                target: mount.target.clone(),
            })
        })
        .collect()
}

/// Los volúmenes de caché van en rutas absolutas que no pisan las carpetas que pone `lcr`
/// (workspace, acciones y las compartidas): si no, una caché taparía el checkout.
fn check_cache_volumes(volumes: &[CacheVolume], workspace: &Path) -> Result<(), ExecError> {
    let reserved: Vec<&Path> = [WORKSPACE_DIR, ACTIONS_DIR]
        .into_iter()
        .chain(SHARED_DIRS)
        .map(Path::new)
        .collect();
    for volume in volumes {
        let target = Path::new(&volume.target);
        let invalid = |reason: &str| ExecError::InvalidWorkspace {
            path: workspace.to_owned(),
            reason: format!(
                "cache volume `{}` at `{}` {reason}",
                volume.name, volume.target
            ),
        };
        if !target.is_absolute()
            || target
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(invalid("must be mounted at an absolute path"));
        }
        if reserved
            .iter()
            .any(|dir| target.starts_with(dir) || dir.starts_with(target))
        {
            return Err(invalid("overlaps a directory of the runner"));
        }
    }
    Ok(())
}

/// Comprueba que el workspace existe, es un directorio y no deja ver el socket de Docker.
fn checked_workspace(path: &Path) -> Result<PathBuf, ExecError> {
    let invalid = |reason: String| ExecError::InvalidWorkspace {
        path: path.to_owned(),
        reason,
    };
    let canonical = path
        .canonicalize()
        .map_err(|error| invalid(error.to_string()))?;
    if !canonical.is_dir() {
        return Err(invalid("it is not a directory".to_owned()));
    }
    for socket in docker_sockets() {
        if socket.starts_with(&canonical) {
            return Err(invalid(format!(
                "it contains the Docker socket `{}`",
                socket.display()
            )));
        }
    }
    Ok(canonical)
}

fn docker_sockets() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = DOCKER_SOCKETS.iter().map(PathBuf::from).collect();
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        candidates.push(PathBuf::from(runtime_dir).join("docker.sock"));
    }
    if let Some(host) = std::env::var("DOCKER_HOST").ok()
        && let Some(path) = host.strip_prefix("unix://")
    {
        candidates.push(PathBuf::from(path));
    }
    // Se comparan las rutas reales: `/var/run` suele ser un enlace a `/run`.
    let mut sockets = Vec::new();
    for candidate in candidates {
        if let Ok(real) = candidate.canonicalize() {
            sockets.push(real);
        }
        sockets.push(candidate);
    }
    sockets
}

/// Nombre legible y único del contenedor: `lcr-<job>-<sello>`.
fn container_name(job: &str) -> String {
    let slug: String = job
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let slug = slug.trim_matches(|c| c == '-' || c == '.' || c == '_');
    let slug = if slug.is_empty() { "job" } else { slug };
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("lcr-{slug}-{}-{stamp:x}", std::process::id())
}

/// Si un contenedor de `lcr` está abandonado: su dueño ya no vive o la etiqueta no se entiende.
/// Un PID reutilizado por otro proceso hace que se salte una vez; se limpia en el siguiente arranque.
fn is_orphan(labels: &HashMap<String, String>, own_pid: u32, alive: impl Fn(u32) -> bool) -> bool {
    match labels
        .get(OWNER_PID_LABEL)
        .and_then(|pid| pid.parse::<u32>().ok())
    {
        Some(pid) if pid == own_pid => false,
        Some(pid) => !alive(pid),
        None => true,
    }
}

fn process_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

/// Núcleos para el job número `slot` (`"4,5"`), tantos como CPU enteras le da su límite y por
/// turnos para que jobs a la vez no se pisen. Con solo `nano_cpus` el job veía todos los núcleos
/// del PC y `nproc`, `make -j` o `cargo` lanzaban un proceso por núcleo. El runner de GitHub ve
/// las CPU que tiene de verdad. (Node cuenta los núcleos con `os.cpus()`, que no mira esto: por
/// eso el límite de CPU es el de GitHub.)
/// `None` si el job puede usar todo el PC de todas formas.
pub fn cpu_set(slot: usize, cpu_millis: u32, host_cpus: usize) -> Option<String> {
    let cores = usize::try_from(cpu_millis.div_ceil(1000))
        .unwrap_or(usize::MAX)
        .max(1);
    if host_cpus == 0 || cores >= host_cpus {
        return None;
    }
    let first = slot.wrapping_mul(cores) % host_cpus;
    let list: Vec<String> = (0..cores)
        .map(|offset| ((first + offset) % host_cpus).to_string())
        .collect();
    Some(list.join(","))
}

/// Si hizo falta descargar o construir la imagen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageStatus {
    Present,
    Pulled,
    /// Una imagen de lcr ([`crate::image::builtin_dockerfile`]), construida por primera vez.
    Built,
}

/// Conexión con el demonio de Docker.
#[derive(Debug, Clone)]
pub struct Engine {
    docker: Docker,
    /// Contador de jobs arrancados, para repartirles núcleos ([`cpu_set`]).
    started_jobs: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Engine {
    /// Se conecta al Docker local (respeta `DOCKER_HOST`) y comprueba que responde.
    pub async fn connect() -> Result<Self, ExecError> {
        let docker = Docker::connect_with_defaults().map_err(ExecError::Connect)?;
        docker.ping().await.map_err(ExecError::Connect)?;
        Ok(Self {
            docker,
            started_jobs: Default::default(),
        })
    }

    /// Se asegura de que existe la red propia de los jobs (ADR 0024), creándola si falta, y
    /// devuelve su pasarela IPv4: ahí está el PC visto desde los jobs y ahí escucha el servicio
    /// de resultados (ADR 0007) sin abrir nada a la red de casa.
    pub async fn job_network(&self) -> Result<Ipv4Addr, ExecError> {
        let inspect = || async {
            self.docker
                .inspect_network(
                    crate::network::JOB_NETWORK,
                    None::<bollard::query_parameters::InspectNetworkOptions>,
                )
                .await
        };
        let network = match inspect().await {
            Ok(network) => network,
            Err(DockerError::DockerResponseServerError {
                status_code: 404, ..
            }) => {
                match self
                    .docker
                    .create_network(crate::network::network_request())
                    .await
                {
                    Ok(_) => {}
                    // Otro proceso `lcr` la ha creado a la vez: vale la suya si está bien hecha.
                    Err(DockerError::DockerResponseServerError {
                        status_code: 409, ..
                    }) => {}
                    Err(error) => {
                        return Err(ExecError::docker(
                            format!("create the `{}` network", crate::network::JOB_NETWORK),
                            error,
                        ));
                    }
                }
                inspect().await.map_err(|error| {
                    ExecError::docker(
                        format!("inspect the `{}` network", crate::network::JOB_NETWORK),
                        error,
                    )
                })?
            }
            Err(error) => {
                return Err(ExecError::docker(
                    format!("inspect the `{}` network", crate::network::JOB_NETWORK),
                    error,
                ));
            }
        };
        crate::network::check_network(&network).map_err(ExecError::JobNetwork)
    }

    /// Descarga la imagen solo si no está ya en el PC.
    pub async fn ensure_image(&self, image: &str) -> Result<ImageStatus, ExecError> {
        match self
            .docker
            .inspect_image(
                image,
                None::<bollard::query_parameters::InspectImageOptions>,
            )
            .await
        {
            Ok(_) => return Ok(ImageStatus::Present),
            Err(DockerError::DockerResponseServerError {
                status_code: 404, ..
            }) => {}
            Err(error) => return Err(ExecError::docker(format!("inspect image `{image}`"), error)),
        }
        if let Some(dockerfile) = crate::image::builtin_dockerfile(image) {
            self.build_from_dockerfile(dockerfile, image).await?;
            return Ok(ImageStatus::Built);
        }
        let options = CreateImageOptionsBuilder::default()
            .from_image(image)
            .build();
        let mut progress = self.docker.create_image(Some(options), None, None);
        while let Some(item) = progress.next().await {
            let info = item.map_err(|error| ExecError::Pull {
                image: image.to_owned(),
                message: error.to_string(),
            })?;
            if let Some(detail) = info.error_detail {
                return Err(ExecError::Pull {
                    image: image.to_owned(),
                    message: detail.message.unwrap_or_else(|| "unknown error".to_owned()),
                });
            }
        }
        Ok(ImageStatus::Pulled)
    }

    /// Si la imagen ya está en el PC.
    pub async fn has_image(&self, image: &str) -> Result<bool, ExecError> {
        match self
            .docker
            .inspect_image(
                image,
                None::<bollard::query_parameters::InspectImageOptions>,
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(DockerError::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(false),
            Err(error) => Err(ExecError::docker(format!("inspect image `{image}`"), error)),
        }
    }

    /// `HOME` de los pasos en `image` (ya presente), según su configuración (ver
    /// [`image_home`]).
    pub async fn image_home(&self, image: &str) -> Result<Option<String>, ExecError> {
        let inspect = self
            .docker
            .inspect_image(
                image,
                None::<bollard::query_parameters::InspectImageOptions>,
            )
            .await
            .map_err(|error| ExecError::docker(format!("inspect image `{image}`"), error))?;
        let config = inspect.config.unwrap_or_default();
        Ok(image_home(
            config.user.as_deref(),
            &config.env.unwrap_or_default(),
        ))
    }

    /// Crea los volúmenes de caché que falten. Crear uno que ya existe devuelve el existente,
    /// así que dos jobs del mismo repo a la vez no chocan.
    pub async fn ensure_volumes(&self, volumes: &[CacheVolume]) -> Result<(), ExecError> {
        for volume in volumes {
            let request = VolumeCreateRequest {
                name: Some(volume.name.clone()),
                labels: Some(volume.labels.clone()),
                ..Default::default()
            };
            self.docker.create_volume(request).await.map_err(|error| {
                ExecError::docker(format!("create volume `{}`", volume.name), error)
            })?;
        }
        Ok(())
    }

    /// Tamaño, uso y montaje de los volúmenes de caché de dependencias de `lcr`. El tamaño lo
    /// calcula Docker recorriendo cada volumen: no es una llamada barata.
    pub async fn dependency_volumes(
        &self,
        marks: Option<&UsageMarks>,
    ) -> Result<Vec<VolumeUsage>, ExecError> {
        // Sin filtrar por tipo: `bollard` 0.22 no sabe codificar la lista de `type` en la URL
        // («unsupported value»). Docker mide entonces también imágenes y contenedores.
        let options = DataUsageOptions {
            _type: None,
            verbose: true,
        };
        let usage = self
            .docker
            .df(Some(options))
            .await
            .map_err(|error| ExecError::docker("measure the volumes", error))?;
        let items = usage
            .volume_usage
            .and_then(|usage| usage.items)
            .unwrap_or_default();
        let mut volumes = Vec::new();
        for item in items {
            // Los elementos llegan sin tipar en esta versión de la API; uno que no se entiende
            // no es una caché nuestra que se pueda medir, así que se deja en paz.
            let Ok(volume) = serde_json::from_value::<DfVolume>(item) else {
                continue;
            };
            let ours = volume.labels.as_ref().is_some_and(|labels| {
                labels.get(MANAGED_LABEL).map(String::as_str) == Some("true")
                    && labels.contains_key(DEP_CACHE_LABEL)
            });
            if !ours {
                continue;
            }
            // Sin marca (se borró la carpeta, o falló al apuntarla) no se sabe cuándo se usó:
            // es el primero en irse, y si hace falta se vuelve a llenar.
            let last_used = marks
                .and_then(|marks| marks.last_used(&volume.name))
                .unwrap_or(UNIX_EPOCH);
            let data = volume.usage_data.unwrap_or_default();
            volumes.push(VolumeUsage {
                name: volume.name,
                // Docker da -1 si no lo ha podido medir: cuenta como vacío.
                size_bytes: u64::try_from(data.size).unwrap_or(0),
                last_used,
                in_use: data.ref_count > 0,
            });
        }
        Ok(volumes)
    }

    /// Borra los volúmenes de caché usados hace más tiempo hasta que el total quepa en
    /// `max_bytes` ([`select_evictions`]). Uno que se monta entre la medida y el borrado lo
    /// rechaza Docker y se queda.
    pub async fn prune_dependency_volumes(
        &self,
        marks: Option<&UsageMarks>,
        max_bytes: u64,
    ) -> Result<PruneReport, ExecError> {
        let volumes = self.dependency_volumes(marks).await?;
        let sizes: HashMap<&str, u64> = volumes
            .iter()
            .map(|volume| (volume.name.as_str(), volume.size_bytes))
            .collect();
        let mut report = PruneReport {
            total_bytes: volumes.iter().map(|volume| volume.size_bytes).sum(),
            ..Default::default()
        };
        for name in select_evictions(&volumes, max_bytes) {
            let options = RemoveVolumeOptions { force: false };
            match self.docker.remove_volume(&name, Some(options)).await {
                Ok(())
                | Err(DockerError::DockerResponseServerError {
                    status_code: 404, ..
                }) => {
                    let size = sizes.get(name.as_str()).copied().unwrap_or(0);
                    report.total_bytes = report.total_bytes.saturating_sub(size);
                    report.freed_bytes += size;
                    if let Some(marks) = marks
                        && let Err(error) = marks.forget(&name)
                    {
                        report
                            .warnings
                            .push(format!("cannot forget the use of `{name}`: {error}"));
                    }
                    report.removed.push(name);
                }
                Err(DockerError::DockerResponseServerError {
                    status_code: 409, ..
                }) => report.in_use.push(name),
                Err(error) => {
                    return Err(ExecError::docker(format!("remove volume `{name}`"), error));
                }
            }
        }
        Ok(report)
    }

    /// Construye la imagen `tag` con el `dockerfile` de la carpeta `context` del host. Los
    /// enlaces simbólicos del contexto van como enlaces, sin seguirlos, igual que en
    /// [`JobContainer::copy_dir`]. La salida del constructor llega por `on_line`.
    pub async fn build_image(
        &self,
        context: &Path,
        dockerfile: &str,
        tag: &str,
        on_line: impl FnMut(OutputLine),
    ) -> Result<(), ExecError> {
        let build_error = |message: String| ExecError::Build {
            image: tag.to_owned(),
            message,
        };
        let source = context.to_path_buf();
        let archive = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            let mut builder = tar::Builder::new(Vec::new());
            builder.follow_symlinks(false);
            builder.append_dir_all(".", &source)?;
            builder.into_inner()
        })
        .await
        .map_err(|error| build_error(error.to_string()))?
        .map_err(|error| build_error(format!("cannot read `{}`: {error}", context.display())))?;
        self.build_archive(archive, dockerfile, tag, on_line).await
    }

    /// Construye `tag` con un contexto que solo tiene el `Dockerfile` dado. La salida del
    /// constructor no se enseña: si falla, el error lleva el mensaje de Docker.
    async fn build_from_dockerfile(&self, dockerfile: &str, tag: &str) -> Result<(), ExecError> {
        let build_error = |message: String| ExecError::Build {
            image: tag.to_owned(),
            message,
        };
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(dockerfile.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "Dockerfile", dockerfile.as_bytes())
            .map_err(|error| build_error(error.to_string()))?;
        let archive = builder
            .into_inner()
            .map_err(|error| build_error(error.to_string()))?;
        self.build_archive(archive, "Dockerfile", tag, |_| {}).await
    }

    async fn build_archive(
        &self,
        archive: Vec<u8>,
        dockerfile: &str,
        tag: &str,
        mut on_line: impl FnMut(OutputLine),
    ) -> Result<(), ExecError> {
        let build_error = |message: String| ExecError::Build {
            image: tag.to_owned(),
            message,
        };
        let labels = HashMap::from([(MANAGED_LABEL, "true")]);
        let options = BuildImageOptionsBuilder::default()
            .dockerfile(dockerfile)
            .t(tag)
            .rm(true)
            .forcerm(true)
            .labels(&labels)
            .build();
        let mut progress = self
            .docker
            .build_image(options, None, Some(body_full(archive.into())));
        let mut lines = LineSplitter::default();
        while let Some(item) = progress.next().await {
            let info = match item {
                Ok(info) => info,
                Err(DockerError::DockerStreamError { error }) => return Err(build_error(error)),
                Err(error) => return Err(build_error(error.to_string())),
            };
            if let Some(detail) = info.error_detail {
                lines.finish(&mut on_line);
                return Err(build_error(
                    detail.message.unwrap_or_else(|| "unknown error".to_owned()),
                ));
            }
            if let Some(text) = info.stream {
                lines.push(OutputStream::Stdout, text.as_bytes(), &mut on_line);
            }
        }
        lines.finish(&mut on_line);
        Ok(())
    }

    /// Crea y arranca el contenedor del job. Si falla el arranque, lo borra antes de devolver
    /// el error: nunca queda un contenedor a medias.
    pub async fn start(&self, spec: &ContainerSpec) -> Result<JobContainer, ExecError> {
        let workspace = checked_workspace(&spec.workspace)?;
        // Barato (una inspección) y evita que el job acabe en otra red si alguien la ha borrado.
        self.job_network().await?;
        let mounts = checked_mounts(&spec.read_only_mounts)?;
        let mut body = spec.create_body(&workspace, &mounts, std::process::id())?;
        let host_cpus = std::thread::available_parallelism().map_or(1, usize::from);
        let slot = self
            .started_jobs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cpuset = cpu_set(slot, spec.limits.cpu_millis, host_cpus);
        if let Some(host_config) = body.host_config.as_mut() {
            host_config.cpuset_cpus = cpuset.clone();
        }
        let name = container_name(&spec.job);
        let options = CreateContainerOptionsBuilder::default().name(&name).build();
        let created = self
            .docker
            .create_container(Some(options), body)
            .await
            .map_err(|error| {
                ExecError::docker(format!("create container for `{}`", spec.job), error)
            })?;
        let container = JobContainer {
            docker: self.docker.clone(),
            id: created.id,
            name,
            removed: false,
            limits: spec.limits,
            cpuset,
            job: spec.job.clone(),
            built_images: Default::default(),
        };
        if let Err(error) = self
            .docker
            .start_container(
                &container.id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
        {
            let start_error =
                ExecError::docker(format!("start container `{}`", container.name), error);
            // El error del arranque es el que importa; si el borrado también falla, lo recoge
            // la limpieza de huérfanos del siguiente arranque.
            let _cleanup = container.remove().await;
            return Err(start_error);
        }
        Ok(container)
    }

    /// Borra los contenedores de `lcr` cuyo dueño ya no existe (proceso muerto, apagón,
    /// `kill -9`). Devuelve cuántos ha borrado.
    pub async fn remove_orphans(&self) -> Result<usize, ExecError> {
        let filters = HashMap::from([("label", vec![format!("{MANAGED_LABEL}=true")])]);
        let options = ListContainersOptionsBuilder::default()
            .all(true)
            .filters(&filters)
            .build();
        let containers = self
            .docker
            .list_containers(Some(options))
            .await
            .map_err(|error| ExecError::docker("list lcr containers", error))?;
        let own_pid = std::process::id();
        let mut removed = 0;
        for summary in containers {
            let labels = summary.labels.unwrap_or_default();
            let Some(id) = summary.id else { continue };
            if !is_orphan(&labels, own_pid, process_alive) {
                continue;
            }
            remove_tree(&self.docker, &id).await?;
            removed += 1;
        }
        Ok(removed)
    }
}

/// Borra los contenedores de acciones que cuelgan de `parent`; con `slot`, solo los de ese paso.
async fn remove_children(
    docker: &Docker,
    parent: &str,
    slot: Option<usize>,
) -> Result<(), ExecError> {
    let mut labels = vec![format!("{PARENT_LABEL}={parent}")];
    if let Some(slot) = slot {
        labels.push(format!("{SLOT_LABEL}={slot}"));
    }
    let filters = HashMap::from([("label", labels)]);
    let options = ListContainersOptionsBuilder::default()
        .all(true)
        .filters(&filters)
        .build();
    let children = docker
        .list_containers(Some(options))
        .await
        .map_err(|error| ExecError::docker("list action containers", error))?;
    for child in children {
        if let Some(id) = child.id {
            force_remove(docker, &id).await?;
        }
    }
    Ok(())
}

/// Borra un contenedor y antes los de las acciones que cuelgan de él: mientras vivan, sus
/// volúmenes compartidos siguen en uso y no se podrían borrar.
async fn remove_tree(docker: &Docker, id: &str) -> Result<(), ExecError> {
    remove_children(docker, id, None).await?;
    force_remove(docker, id).await
}

async fn force_remove(docker: &Docker, id: &str) -> Result<(), ExecError> {
    let options = RemoveContainerOptionsBuilder::default()
        .force(true)
        .v(true)
        .build();
    match docker.remove_container(id, Some(options)).await {
        // Ya no existe, o ya lo está borrando otro (el `Drop` de un paso cortado mientras
        // `kill_step` lo mata): el objetivo, que no quede, está cumplido.
        Ok(())
        | Err(DockerError::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(()),
        Err(DockerError::DockerResponseServerError {
            status_code: 409,
            message,
        }) if message.contains("already in progress") => Ok(()),
        Err(error) => Err(ExecError::docker(format!("remove container `{id}`"), error)),
    }
}

/// Lo que hizo una limpieza de volúmenes de caché.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub removed: Vec<String>,
    /// Elegidos para borrar pero montados en otro job en ese momento.
    pub in_use: Vec<String>,
    pub freed_bytes: u64,
    /// Lo que ocupan los que quedan.
    pub total_bytes: u64,
    pub warnings: Vec<String>,
}

/// Un elemento de `VolumeUsage.Items` de `GET /system/df`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DfVolume {
    name: String,
    labels: Option<HashMap<String, String>>,
    usage_data: Option<DfUsageData>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DfUsageData {
    size: i64,
    ref_count: i64,
}

/// Contenedor de un job en marcha. Hay que llamar a [`JobContainer::remove`]; si se suelta sin
/// hacerlo (error con `?`, cancelación de la tarea), el `Drop` lanza el borrado en segundo plano.
#[derive(Debug)]
pub struct JobContainer {
    docker: Docker,
    id: String,
    name: String,
    removed: bool,
    /// Los mismos límites valen para los contenedores de las acciones de Docker del job.
    limits: ResourceLimits,
    /// Núcleos del job ([`cpu_set`]); las acciones de Docker comparten los mismos.
    cpuset: Option<String>,
    job: String,
    /// Imágenes de acciones locales ya construidas en este job: el `post` de una acción usa la
    /// imagen de su paso en vez de construirla otra vez.
    built_images: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl JobContainer {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Devuelve todo el workspace montado a `uid:gid`. Devuelve el código de salida de `chown`.
    pub async fn chown_workspace(&self, uid: u32, gid: u32) -> Result<i64, ExecError> {
        let argv = [
            "chown".to_owned(),
            "-R".to_owned(),
            format!("{uid}:{gid}"),
            WORKSPACE_DIR.to_owned(),
        ];
        self.exec(
            &ExecRequest {
                argv: &argv,
                env: &[],
                working_dir: "/",
            },
            |_| {},
        )
        .await
    }

    /// Para el contenedor y lo borra junto con sus volúmenes anónimos y los contenedores de
    /// acciones que sigan colgando de él.
    pub async fn remove(mut self) -> Result<(), ExecError> {
        self.removed = true;
        remove_tree(&self.docker, &self.id).await
    }

    /// Mata y borra el contenedor de acción del paso del hueco `slot`, si sigue ahí.
    pub async fn remove_step_containers(&self, slot: usize) -> Result<(), ExecError> {
        remove_children(&self.docker, &self.id, Some(slot)).await
    }

    /// Si la imagen `tag` ya se construyó en este job.
    pub fn was_built(&self, tag: &str) -> bool {
        self.built_images
            .lock()
            .is_ok_and(|built| built.contains(tag))
    }

    /// Apunta que la imagen `tag` ya está construida para el resto del job.
    pub fn mark_built(&self, tag: &str) {
        if let Ok(mut built) = self.built_images.lock() {
            built.insert(tag.to_owned());
        }
    }

    /// Conexión con el mismo demonio, para preparar imágenes de los pasos.
    pub fn engine(&self) -> Engine {
        Engine {
            docker: self.docker.clone(),
            started_jobs: Default::default(),
        }
    }
}

impl JobContainer {
    /// Escribe un fichero dentro del contenedor (creando los directorios que falten). Va por la
    /// API de copia de Docker y no por el workspace montado, así que no ensucia el checkout.
    pub async fn write_file(
        &self,
        path: &str,
        contents: &[u8],
        mode: u32,
    ) -> Result<(), ExecError> {
        self.write_files(&[FileToWrite {
            path,
            contents,
            mode,
        }])
        .await
    }

    /// Escribe varios ficheros en una sola subida (un tar con todos).
    pub async fn write_files(&self, files: &[FileToWrite<'_>]) -> Result<(), ExecError> {
        let Some(first) = files.first() else {
            return Ok(());
        };
        let archive = files_tar(files)?;
        let options = UploadToContainerOptionsBuilder::default().path("/").build();
        self.docker
            .upload_to_container(&self.id, Some(options), body_full(archive.into()))
            .await
            .map_err(|error| ExecError::docker(format!("write `{}`", first.path), error))
    }

    /// Copia la carpeta `source` del host en `target` (ruta absoluta) dentro del contenedor.
    /// Los enlaces simbólicos se copian como enlaces, sin seguirlos: uno que apunte fuera de la
    /// carpeta no puede meter en el contenedor ficheros del host.
    pub async fn copy_dir(&self, source: &Path, target: &str) -> Result<(), ExecError> {
        let write_error = |reason: String| ExecError::WriteFile {
            path: target.to_owned(),
            reason,
        };
        let relative = target.trim_start_matches('/').trim_end_matches('/');
        if relative.is_empty() || !target.starts_with('/') {
            return Err(write_error(
                "the path must be absolute and not `/`".to_owned(),
            ));
        }
        let mut builder = tar::Builder::new(Vec::new());
        builder.follow_symlinks(false);
        builder
            .append_dir_all(relative, source)
            .map_err(|error| write_error(error.to_string()))?;
        let archive = builder
            .into_inner()
            .map_err(|error| write_error(error.to_string()))?;
        let options = UploadToContainerOptionsBuilder::default().path("/").build();
        self.docker
            .upload_to_container(&self.id, Some(options), body_full(archive.into()))
            .await
            .map_err(|error| ExecError::docker(format!("copy into `{target}`"), error))
    }

    /// Lee los ficheros normales que hay directamente en la carpeta `dir` (nombre → contenido).
    /// Si en total pasan de `max_bytes`, es un error: un paso no puede llenar la memoria del
    /// runner escribiendo un fichero enorme.
    pub async fn read_dir_files(
        &self,
        dir: &str,
        max_bytes: usize,
    ) -> Result<Vec<(String, Vec<u8>)>, ExecError> {
        let read_error = |reason: String| ExecError::ReadFile {
            path: dir.to_owned(),
            reason,
        };
        let options = DownloadFromContainerOptionsBuilder::default()
            .path(dir)
            .build();
        let mut stream = self.docker.download_from_container(&self.id, Some(options));
        let mut archive = Vec::new();
        // El tar lleva cabeceras de 512 bytes por fichero: se deja margen sobre el contenido.
        let archive_limit = max_bytes.saturating_add(64 * 1024);
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| ExecError::docker(format!("read `{dir}`"), error))?;
            archive.extend_from_slice(&chunk);
            if archive.len() > archive_limit {
                return Err(read_error(format!("more than {max_bytes} bytes")));
            }
        }
        let files = files_in_tar(&archive).map_err(read_error)?;
        let total: usize = files.iter().map(|(_, contents)| contents.len()).sum();
        if total > max_bytes {
            return Err(read_error(format!("more than {max_bytes} bytes")));
        }
        Ok(files)
    }

    /// `PATH` con el que arranca el contenedor (el de la imagen), para anteponerle las rutas de
    /// `GITHUB_PATH`. `None` si la imagen no lo define.
    pub async fn default_path(&self) -> Result<Option<String>, ExecError> {
        let inspected = self
            .docker
            .inspect_container(&self.id, None::<InspectContainerOptions>)
            .await
            .map_err(|error| {
                ExecError::docker(format!("inspect container `{}`", self.name), error)
            })?;
        Ok(inspected
            .config
            .and_then(|config| config.env)
            .unwrap_or_default()
            .into_iter()
            .find_map(|entry| entry.strip_prefix("PATH=").map(str::to_owned)))
    }

    /// Corre una acción de Docker en un contenedor hermano del job: ve las mismas carpetas
    /// (workspace, acciones, [`SHARED_DIRS`]) y comparte su red, con los mismos límites y sin
    /// privilegios. Devuelve su código de salida; su salida llega línea a línea a `on_line`. El
    /// contenedor se borra siempre al acabar (si se suelta el futuro, en segundo plano).
    pub async fn run_action(
        &self,
        request: &ActionContainerRequest<'_>,
        mut on_line: impl FnMut(OutputLine),
    ) -> Result<i64, ExecError> {
        let body = self.action_body(request)?;
        let name = format!("{}-step{}", self.name, request.slot);
        let options = CreateContainerOptionsBuilder::default().name(&name).build();
        let created = self
            .docker
            .create_container(Some(options), body)
            .await
            .map_err(|error| {
                ExecError::docker(format!("create container for `{}`", request.image), error)
            })?;
        let action = JobContainer {
            docker: self.docker.clone(),
            id: created.id,
            name,
            removed: false,
            limits: self.limits,
            cpuset: self.cpuset.clone(),
            job: self.job.clone(),
            built_images: Default::default(),
        };
        let exit_code = action.run_to_end(&mut on_line).await;
        let removed = action.remove().await;
        let exit_code = exit_code?;
        removed?;
        Ok(exit_code)
    }

    fn action_body(
        &self,
        request: &ActionContainerRequest<'_>,
    ) -> Result<ContainerCreateBody, ExecError> {
        self.limits.validate()?;
        let memory = i64::try_from(self.limits.memory_bytes)
            .map_err(|_| ExecError::InvalidLimits("memory is too large".to_owned()))?;
        let labels = HashMap::from([
            (MANAGED_LABEL.to_owned(), "true".to_owned()),
            (OWNER_PID_LABEL.to_owned(), std::process::id().to_string()),
            (JOB_LABEL.to_owned(), self.job.clone()),
            (PARENT_LABEL.to_owned(), self.id.clone()),
            (SLOT_LABEL.to_owned(), request.slot.to_string()),
        ]);
        let host_config = HostConfig {
            privileged: Some(false),
            security_opt: Some(vec!["no-new-privileges".to_owned()]),
            nano_cpus: Some(i64::from(self.limits.cpu_millis) * 1_000_000),
            cpuset_cpus: self.cpuset.clone(),
            memory: Some(memory),
            memory_swap: Some(memory),
            pids_limit: Some(i64::from(self.limits.pids)),
            init: Some(true),
            auto_remove: Some(false),
            cap_drop: Some(dropped_capabilities()),
            // Hereda los montajes ya comprobados del job (con su modo, así que el código de las
            // acciones sigue siendo de solo lectura) y nada más: ni socket ni carpetas nuevas.
            volumes_from: Some(vec![self.id.clone()]),
            // Misma red que el job, como en GitHub: lo que escuche un paso en `localhost` lo
            // ve la acción.
            network_mode: Some(format!("container:{}", self.id)),
            ..Default::default()
        };
        Ok(ContainerCreateBody {
            image: Some(request.image.to_owned()),
            entrypoint: request
                .entrypoint
                .filter(|entrypoint| !entrypoint.is_empty())
                .map(|entrypoint| vec![entrypoint.to_owned()]),
            cmd: (!request.args.is_empty()).then(|| request.args.to_vec()),
            env: Some(
                request
                    .env
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect(),
            ),
            working_dir: Some(WORKSPACE_DIR.to_owned()),
            labels: Some(labels),
            host_config: Some(host_config),
            tty: Some(false),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            ..Default::default()
        })
    }

    /// Arranca un contenedor ya creado, sigue su salida y espera su código de salida. Si no
    /// arranca (un `entrypoint` que no existe), lo dice por la salida de error y vuelve 127,
    /// como `docker run`: es un fallo del paso, no del runner.
    async fn run_to_end(&self, on_line: &mut impl FnMut(OutputLine)) -> Result<i64, ExecError> {
        if let Err(error) = self
            .docker
            .start_container(
                &self.id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
        {
            return match error {
                DockerError::DockerResponseServerError {
                    status_code: 400..=500,
                    message,
                } => {
                    on_line(OutputLine {
                        stream: OutputStream::Stderr,
                        text: format!("docker could not start the action container: {message}"),
                    });
                    Ok(127)
                }
                error => Err(ExecError::docker(format!("start `{}`", self.name), error)),
            };
        }
        let options = LogsOptionsBuilder::default()
            .follow(true)
            .stdout(true)
            .stderr(true)
            .build();
        let mut output = self.docker.logs(&self.id, Some(options));
        let mut lines = LineSplitter::default();
        while let Some(chunk) = output.next().await {
            let chunk = chunk.map_err(|error| {
                ExecError::docker(format!("read output of `{}`", self.name), error)
            })?;
            match chunk {
                LogOutput::StdOut { message } | LogOutput::Console { message } => {
                    lines.push(OutputStream::Stdout, &message, on_line);
                }
                LogOutput::StdErr { message } => {
                    lines.push(OutputStream::Stderr, &message, on_line);
                }
                LogOutput::StdIn { .. } => {}
            }
        }
        lines.finish(on_line);
        let mut waited = self.docker.wait_container(
            &self.id,
            None::<bollard::query_parameters::WaitContainerOptions>,
        );
        match waited.next().await {
            Some(Ok(response)) => Ok(response.status_code),
            // bollard convierte un código distinto de 0 en este error.
            Some(Err(DockerError::DockerContainerWaitError { code, .. })) => Ok(code),
            Some(Err(error)) => Err(ExecError::docker(
                format!("wait for `{}`", self.name),
                error,
            )),
            None => Err(ExecError::MissingExitCode(self.name.clone())),
        }
    }

    /// Ejecuta una orden dentro del contenedor y devuelve su código de salida. La salida llega
    /// línea a línea a `on_line` mientras se produce.
    pub async fn exec(
        &self,
        request: &ExecRequest<'_>,
        mut on_line: impl FnMut(OutputLine),
    ) -> Result<i64, ExecError> {
        let command = request.argv.first().cloned().unwrap_or_default();
        let options = CreateExecOptions {
            cmd: Some(request.argv.to_vec()),
            env: Some(
                request
                    .env
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect(),
            ),
            working_dir: Some(request.working_dir.to_owned()),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            attach_stdin: Some(false),
            // Sin TTY Docker separa stdout y stderr, y los colores ANSI siguen llegando igual
            // si el programa los fuerza.
            tty: Some(false),
            ..Default::default()
        };
        let created = self
            .docker
            .create_exec(&self.id, options)
            .await
            .map_err(|error| ExecError::docker(format!("create exec `{command}`"), error))?;
        let started = self
            .docker
            .start_exec(
                &created.id,
                Some(StartExecOptions {
                    detach: false,
                    tty: false,
                    // Líneas largas (JSON minificado, barras de progreso) no se cortan en trozos.
                    output_capacity: Some(1024 * 1024),
                }),
            )
            .await
            .map_err(|error| ExecError::docker(format!("start exec `{command}`"), error))?;
        if let StartExecResults::Attached { mut output, .. } = started {
            let mut lines = LineSplitter::default();
            while let Some(chunk) = output.next().await {
                let chunk = chunk.map_err(|error| {
                    ExecError::docker(format!("read output of `{command}`"), error)
                })?;
                match chunk {
                    LogOutput::StdOut { message } | LogOutput::Console { message } => {
                        lines.push(OutputStream::Stdout, &message, &mut on_line);
                    }
                    LogOutput::StdErr { message } => {
                        lines.push(OutputStream::Stderr, &message, &mut on_line);
                    }
                    LogOutput::StdIn { .. } => {}
                }
            }
            lines.finish(&mut on_line);
        }
        self.exit_code(&created.id, &command).await
    }

    /// El flujo de salida se cierra un instante antes de que Docker apunte el código de salida;
    /// se espera un poco a que deje de figurar como en marcha.
    async fn exit_code(&self, exec_id: &str, command: &str) -> Result<i64, ExecError> {
        for _ in 0..100 {
            let inspected =
                self.docker.inspect_exec(exec_id).await.map_err(|error| {
                    ExecError::docker(format!("inspect exec `{command}`"), error)
                })?;
            if inspected.running != Some(true) {
                return inspected
                    .exit_code
                    .ok_or_else(|| ExecError::MissingExitCode(command.to_owned()));
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Err(ExecError::MissingExitCode(command.to_owned()))
    }
}

/// Un fichero para [`JobContainer::write_files`], con ruta absoluta dentro del contenedor.
#[derive(Debug, Clone, Copy)]
pub struct FileToWrite<'a> {
    pub path: &'a str,
    pub contents: &'a [u8],
    pub mode: u32,
}

/// Un contenedor de acción para [`JobContainer::run_action`].
#[derive(Debug, Clone, Copy)]
pub struct ActionContainerRequest<'a> {
    pub image: &'a str,
    pub entrypoint: Option<&'a str>,
    pub args: &'a [String],
    pub env: &'a [(String, String)],
    /// Hueco del paso, para poder matarlo con [`JobContainer::remove_step_containers`].
    pub slot: usize,
}

/// Una orden para [`JobContainer::exec`].
#[derive(Debug, Clone, Copy)]
pub struct ExecRequest<'a> {
    pub argv: &'a [String],
    pub env: &'a [(String, String)],
    pub working_dir: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// Una línea de la salida de un proceso, sin el salto final.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLine {
    pub stream: OutputStream,
    pub text: String,
}

/// Junta los trozos que manda Docker en líneas completas, por separado para cada flujo.
#[derive(Debug, Default)]
struct LineSplitter {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl LineSplitter {
    fn push(&mut self, stream: OutputStream, bytes: &[u8], on_line: &mut impl FnMut(OutputLine)) {
        let buffer = match stream {
            OutputStream::Stdout => &mut self.stdout,
            OutputStream::Stderr => &mut self.stderr,
        };
        buffer.extend_from_slice(bytes);
        while let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=newline).collect();
            on_line(OutputLine {
                stream,
                text: decode_line(&line[..newline]),
            });
        }
    }

    fn finish(&mut self, on_line: &mut impl FnMut(OutputLine)) {
        for (stream, buffer) in [
            (OutputStream::Stdout, &mut self.stdout),
            (OutputStream::Stderr, &mut self.stderr),
        ] {
            if !buffer.is_empty() {
                on_line(OutputLine {
                    stream,
                    text: decode_line(buffer),
                });
                buffer.clear();
            }
        }
    }
}

/// Texto de una línea: bytes no UTF-8 se sustituyen y se quita el `\r` de los finales Windows.
fn decode_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.strip_suffix('\r').unwrap_or(&text).to_owned()
}

/// Un tar con los ficheros en sus rutas absolutas, para subirlo a `/`.
fn files_tar(files: &[FileToWrite<'_>]) -> Result<Vec<u8>, ExecError> {
    let mtime = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let mut builder = tar::Builder::new(Vec::new());
    for file in files {
        let write_error = |reason: String| ExecError::WriteFile {
            path: file.path.to_owned(),
            reason,
        };
        let relative = file.path.trim_start_matches('/');
        if relative.is_empty() || !file.path.starts_with('/') {
            return Err(write_error("the path must be absolute".to_owned()));
        }
        let mut header = tar::Header::new_gnu();
        header.set_size(file.contents.len() as u64);
        header.set_mode(file.mode);
        header.set_mtime(mtime);
        builder
            .append_data(&mut header, relative, file.contents)
            .map_err(|error| write_error(error.to_string()))?;
    }
    builder.into_inner().map_err(|error| ExecError::WriteFile {
        path: files
            .first()
            .map(|file| file.path.to_owned())
            .unwrap_or_default(),
        reason: error.to_string(),
    })
}

/// Ficheros normales del primer nivel de un tar de Docker (que mete la carpeta pedida como
/// raíz: `carpeta/fichero`). Lo demás (subcarpetas, enlaces) se ignora.
fn files_in_tar(archive: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut reader = tar::Archive::new(archive);
    let mut files = Vec::new();
    for entry in reader.entries().map_err(|error| error.to_string())? {
        let mut entry = entry.map_err(|error| error.to_string())?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path().map_err(|error| error.to_string())?;
        let mut components = path.components();
        let (Some(_root), Some(name), None) =
            (components.next(), components.next(), components.next())
        else {
            continue;
        };
        let name = name.as_os_str().to_string_lossy().into_owned();
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).map_err(|error| error.to_string())?;
        files.push((name, contents));
    }
    Ok(files)
}

impl Drop for JobContainer {
    fn drop(&mut self) {
        if self.removed {
            return;
        }
        // Sin runtime (el proceso está cerrando) no se puede hacer nada aquí: lo borra la
        // limpieza de huérfanos del siguiente arranque.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let docker = self.docker.clone();
            let id = std::mem::take(&mut self.id);
            runtime.spawn(async move {
                let _cleanup = remove_tree(&docker, &id).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ContainerSpec {
        ContainerSpec::new("alpine:3", "Build (ubuntu-latest)", PathBuf::from("/tmp"))
    }

    #[test]
    fn body_is_unprivileged_limited_and_labelled() {
        let body = spec()
            .create_body(Path::new("/home/juan/repo"), &[], 4242)
            .expect("valid body");
        let host = body.host_config.expect("host config");
        assert_eq!(host.privileged, Some(false));
        assert_eq!(host.nano_cpus, Some(4_000_000_000));
        // Los núcleos los reparte `Engine::start`, no el cuerpo.
        assert_eq!(host.cpuset_cpus, None);
        assert_eq!(host.memory, Some(8 * 1024 * 1024 * 1024));
        assert_eq!(host.memory_swap, host.memory);
        assert_eq!(host.pids_limit, Some(4_096));
        assert_eq!(host.auto_remove, Some(false));
        assert_eq!(host.network_mode.as_deref(), Some("lcr-jobs"));
        assert_eq!(
            host.cap_drop,
            Some(vec!["NET_RAW".to_owned(), "MKNOD".to_owned()])
        );
        assert_eq!(
            host.security_opt,
            Some(vec!["no-new-privileges".to_owned()])
        );
        assert_eq!(host.binds, None);
        let mounts = host.mounts.expect("mounts");
        assert_eq!(mounts.len(), 1 + SHARED_DIRS.len());
        assert_eq!(mounts[0].source.as_deref(), Some("/home/juan/repo"));
        assert_eq!(mounts[0].target.as_deref(), Some(WORKSPACE_DIR));
        // Las carpetas compartidas con las acciones de Docker van en volúmenes anónimos.
        for (mount, dir) in mounts[1..].iter().zip(SHARED_DIRS) {
            assert_eq!(mount.typ, Some(MountType::VOLUME));
            assert_eq!(mount.source, None);
            assert_eq!(mount.target.as_deref(), Some(dir));
        }
        let labels = body.labels.expect("labels");
        assert_eq!(labels[MANAGED_LABEL], "true");
        assert_eq!(labels[OWNER_PID_LABEL], "4242");
        assert_eq!(labels[JOB_LABEL], "Build (ubuntu-latest)");
        assert_eq!(body.working_dir.as_deref(), Some(WORKSPACE_DIR));
    }

    #[test]
    fn invalid_limits_are_rejected() {
        for limits in [
            ResourceLimits {
                cpu_millis: 0,
                ..ResourceLimits::default()
            },
            ResourceLimits {
                memory_bytes: 1024,
                ..ResourceLimits::default()
            },
            ResourceLimits {
                memory_bytes: u64::MAX,
                ..ResourceLimits::default()
            },
            ResourceLimits {
                pids: 0,
                ..ResourceLimits::default()
            },
        ] {
            let mut spec = spec();
            spec.limits = limits;
            assert!(matches!(
                spec.create_body(Path::new("/tmp"), &[], 1),
                Err(ExecError::InvalidLimits(_))
            ));
        }
    }

    #[test]
    fn read_only_mounts_are_added_after_the_workspace() {
        let mounts = [ReadOnlyMount {
            source: PathBuf::from("/cache/actions/checkout"),
            target: "/github/actions/checkout".to_owned(),
        }];
        let body = spec()
            .create_body(Path::new("/home/juan/repo"), &mounts, 1)
            .expect("valid body");
        let mounts = body
            .host_config
            .and_then(|host| host.mounts)
            .expect("mounts");
        assert_eq!(mounts.len(), 2 + SHARED_DIRS.len());
        assert_eq!(mounts[0].read_only, Some(false));
        assert_eq!(mounts[1].read_only, Some(true));
        assert_eq!(
            mounts[1].target.as_deref(),
            Some("/github/actions/checkout")
        );
    }

    #[test]
    fn cache_volumes_are_named_writable_mounts_that_avoid_runner_dirs() {
        let cache = DependencyCache::new("juanmmm21/moneywatcher").expect("valid repo");
        let mut spec = spec();
        spec.cache_volumes = cache.volumes("/root");
        let body = spec
            .create_body(Path::new("/home/juan/repo"), &[], 1)
            .expect("valid body");
        let mounts = body
            .host_config
            .and_then(|host| host.mounts)
            .expect("mounts");
        let cached = &mounts[1 + SHARED_DIRS.len()..];
        assert_eq!(cached.len(), spec.cache_volumes.len());
        for (mount, volume) in cached.iter().zip(&spec.cache_volumes) {
            assert_eq!(mount.typ, Some(MountType::VOLUME));
            assert_eq!(mount.source.as_deref(), Some(volume.name.as_str()));
            assert_eq!(mount.target.as_deref(), Some(volume.target.as_str()));
            assert_eq!(mount.read_only, Some(false));
        }

        for home in ["/github/home", "/github/workspace", "relative", "/a/../b"] {
            let mut spec = self::spec();
            spec.cache_volumes = cache.volumes(home);
            assert!(
                matches!(
                    spec.create_body(Path::new("/tmp"), &[], 1),
                    Err(ExecError::InvalidWorkspace { .. })
                ),
                "HOME {home} should be rejected"
            );
        }
    }

    #[test]
    fn read_only_mounts_are_checked() {
        let tmp = std::env::temp_dir();
        let mount = |target: &str| ReadOnlyMount {
            source: tmp.clone(),
            target: target.to_owned(),
        };
        assert!(checked_mounts(&[mount("/github/actions/x")]).is_ok());
        for target in [
            "relative",
            "/github/workspace/x",
            "/github",
            "/a/../github/workspace",
        ] {
            assert!(
                matches!(
                    checked_mounts(&[mount(target)]),
                    Err(ExecError::InvalidWorkspace { .. })
                ),
                "{target} should be rejected"
            );
        }
        assert!(
            checked_mounts(&[ReadOnlyMount {
                source: PathBuf::from("/definitely/not/here"),
                target: "/github/actions/x".to_owned(),
            }])
            .is_err()
        );
    }

    #[test]
    fn workspace_must_be_an_existing_directory() {
        assert!(matches!(
            checked_workspace(Path::new("/definitely/not/here")),
            Err(ExecError::InvalidWorkspace { .. })
        ));
        assert!(checked_workspace(&std::env::temp_dir()).is_ok());
    }

    #[test]
    fn workspace_cannot_expose_the_docker_socket() {
        for path in ["/", "/run", "/var"] {
            if DOCKER_SOCKETS
                .iter()
                .any(|socket| Path::new(socket).exists())
            {
                assert!(
                    matches!(
                        checked_workspace(Path::new(path)),
                        Err(ExecError::InvalidWorkspace { .. })
                    ),
                    "{path} should be rejected"
                );
            }
        }
    }

    #[test]
    fn container_names_are_docker_safe() {
        let name = container_name("Build (ubuntu-latest, 3.12)");
        assert!(
            name.starts_with("lcr-build--ubuntu-latest--3.12-"),
            "{name}"
        );
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        );
        assert!(container_name("¿¿??").starts_with("lcr-job-"));
    }

    #[test]
    fn output_is_split_into_lines_per_stream() {
        let mut splitter = LineSplitter::default();
        let mut lines = Vec::new();
        let mut collect = |line: OutputLine| lines.push((line.stream, line.text));
        splitter.push(OutputStream::Stdout, b"hel", &mut collect);
        splitter.push(OutputStream::Stderr, b"oops\r\n", &mut collect);
        splitter.push(OutputStream::Stdout, b"lo\nwor", &mut collect);
        splitter.push(OutputStream::Stdout, b"ld \xff", &mut collect);
        splitter.finish(&mut collect);
        assert_eq!(
            lines,
            [
                (OutputStream::Stderr, "oops".to_owned()),
                (OutputStream::Stdout, "hello".to_owned()),
                (OutputStream::Stdout, "world \u{fffd}".to_owned()),
            ]
        );
    }

    #[test]
    fn files_are_packed_with_their_absolute_path() {
        let archive = files_tar(&[
            FileToWrite {
                path: "/github/runner_temp/step-0.sh",
                contents: b"echo hi",
                mode: 0o755,
            },
            FileToWrite {
                path: "/github/runner_temp/_runner_file_commands/0/env",
                contents: b"",
                mode: 0o666,
            },
        ])
        .expect("archive");
        let mut reader = tar::Archive::new(archive.as_slice());
        let entries: Vec<(String, u64, u32)> = reader
            .entries()
            .expect("entries")
            .map(|entry| {
                let entry = entry.expect("entry");
                (
                    entry.path().expect("path").display().to_string(),
                    entry.header().size().expect("size"),
                    entry.header().mode().expect("mode"),
                )
            })
            .collect();
        assert_eq!(
            entries,
            [
                ("github/runner_temp/step-0.sh".to_owned(), 7, 0o755),
                (
                    "github/runner_temp/_runner_file_commands/0/env".to_owned(),
                    0,
                    0o666
                ),
            ]
        );
        let relative = FileToWrite {
            path: "relative",
            contents: b"",
            mode: 0o644,
        };
        assert!(files_tar(&[relative]).is_err());
    }

    #[test]
    fn only_top_level_files_are_read_from_a_docker_archive() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut add = |path: &str, contents: &[u8], kind: tar::EntryType| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, path, contents)
                .expect("append");
        };
        add("3/", b"", tar::EntryType::Directory);
        add("3/env", b"A=1\n", tar::EntryType::Regular);
        add("3/nested/deep", b"x", tar::EntryType::Regular);
        add("3/output", b"", tar::EntryType::Regular);
        let archive = builder.into_inner().expect("archive");
        assert_eq!(
            files_in_tar(&archive).expect("files"),
            [
                ("env".to_owned(), b"A=1\n".to_vec()),
                ("output".to_owned(), Vec::new()),
            ]
        );
    }

    #[test]
    fn orphans_are_containers_whose_owner_is_gone() {
        let labels = |pid: &str| HashMap::from([(OWNER_PID_LABEL.to_owned(), pid.to_owned())]);
        assert!(!is_orphan(&labels("10"), 10, |_| false));
        assert!(!is_orphan(&labels("20"), 10, |_| true));
        assert!(is_orphan(&labels("20"), 10, |_| false));
        assert!(is_orphan(&labels("not-a-pid"), 10, |_| true));
        assert!(is_orphan(&HashMap::new(), 10, |_| true));
    }

    #[test]
    fn jobs_get_their_own_cores_in_turns() {
        assert_eq!(cpu_set(0, 2_000, 16).as_deref(), Some("0,1"));
        assert_eq!(cpu_set(1, 2_000, 16).as_deref(), Some("2,3"));
        assert_eq!(cpu_set(7, 2_000, 16).as_deref(), Some("14,15"));
        assert_eq!(cpu_set(8, 2_000, 16).as_deref(), Some("0,1"));
        // Medio núcleo sigue siendo un núcleo a la vista; 1,5 son dos.
        assert_eq!(cpu_set(3, 500, 16).as_deref(), Some("3"));
        assert_eq!(cpu_set(0, 1_500, 16).as_deref(), Some("0,1"));
        // Da la vuelta sin salirse de los núcleos del PC.
        assert_eq!(cpu_set(1, 3_000, 4).as_deref(), Some("3,0,1"));
        // Si el límite cubre todo el PC, no se fija nada.
        assert_eq!(cpu_set(0, 16_000, 16), None);
        assert_eq!(cpu_set(0, 2_000, 2), None);
    }
}

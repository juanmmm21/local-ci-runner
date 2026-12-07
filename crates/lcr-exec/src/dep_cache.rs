//! Caché de dependencias en volúmenes con nombre de Docker, uno por repositorio y por gestor de
//! paquetes (ADR 0011).
//!
//! Cada job de un repositorio monta en el `HOME` de la imagen las carpetas de caché de cargo,
//! npm, pip y Go en volúmenes que sobreviven al contenedor, así que la segunda ejecución ya no
//! baja lo que bajó la primera. Solo se guardan cachés que los propios gestores validan por
//! contenido y que aguantan varios procesos a la vez; nada de binarios instalados ni
//! toolchains. La limpieza borra los volúmenes usados hace más tiempo hasta caber en el tope.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use thiserror::Error;

/// Etiqueta con el gestor de paquetes del volumen ([`DepCacheKind::id`]); marca además que el
/// volumen es una caché de `lcr` que la limpieza puede borrar.
pub const DEP_CACHE_LABEL: &str = "lcr.dep-cache";
/// Repositorio dueño del volumen (`owner/repo`, en minúsculas).
pub const REPO_LABEL: &str = "lcr.repo";
/// Prefijo del nombre de los volúmenes, para reconocerlos en `docker volume ls`.
const VOLUME_PREFIX: &str = "lcr-deps";
/// Longitud máxima de la parte legible del nombre; la unicidad la da el hash.
const MAX_SLUG: usize = 60;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DepCacheError {
    #[error("`{0}` is not a repository name (expected `owner/repo`)")]
    InvalidRepository(String),
}

/// Las cachés que se guardan. Todas son de contenido direccionado o verificado por el propio
/// gestor y admiten varios procesos a la vez, así que compartirlas entre jobs del mismo repo no
/// cambia lo que se instala, solo de dónde se saca.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DepCacheKind {
    /// Índice y `.crate` descargados (`~/.cargo/registry`).
    CargoRegistry,
    /// Dependencias de git (`~/.cargo/git`).
    CargoGit,
    /// Caché de `npm` (`~/.npm`), la que usa `setup-node` con `cache: npm`.
    Npm,
    /// Caché de `pip` (`~/.cache/pip`).
    Pip,
    /// Módulos de Go (`~/go/pkg/mod`, el `GOMODCACHE` por defecto).
    GoModules,
    /// Caché de compilación de Go (`~/.cache/go-build`).
    GoBuild,
}

impl DepCacheKind {
    pub const ALL: [Self; 6] = [
        Self::CargoRegistry,
        Self::CargoGit,
        Self::Npm,
        Self::Pip,
        Self::GoModules,
        Self::GoBuild,
    ];

    /// Nombre corto, el de la etiqueta y el final del nombre del volumen.
    pub fn id(self) -> &'static str {
        match self {
            Self::CargoRegistry => "cargo-registry",
            Self::CargoGit => "cargo-git",
            Self::Npm => "npm",
            Self::Pip => "pip",
            Self::GoModules => "go-mod",
            Self::GoBuild => "go-build",
        }
    }

    /// Ruta relativa al `HOME` de la imagen.
    pub fn home_path(self) -> &'static str {
        match self {
            Self::CargoRegistry => ".cargo/registry",
            Self::CargoGit => ".cargo/git",
            Self::Npm => ".npm",
            Self::Pip => ".cache/pip",
            Self::GoModules => "go/pkg/mod",
            Self::GoBuild => ".cache/go-build",
        }
    }
}

/// Un volumen con nombre que se monta en el contenedor del job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheVolume {
    pub name: String,
    /// Ruta absoluta dentro del contenedor.
    pub target: String,
    pub kind: DepCacheKind,
    pub labels: HashMap<String, String>,
}

/// Las cachés de dependencias de un repositorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyCache {
    repo: String,
    marks: Option<UsageMarks>,
}

impl DependencyCache {
    /// `repo` es `owner/repo`. GitHub no distingue mayúsculas en los nombres, así que el mismo
    /// repo escrito de dos formas comparte volúmenes.
    pub fn new(repo: &str) -> Result<Self, DepCacheError> {
        let valid = repo.split_once('/').is_some_and(|(owner, name)| {
            !owner.is_empty() && !name.is_empty() && !name.contains('/')
        }) && !repo.chars().any(char::is_control);
        if !valid {
            return Err(DepCacheError::InvalidRepository(repo.to_owned()));
        }
        Ok(Self {
            repo: repo.to_lowercase(),
            marks: None,
        })
    }

    /// Dónde se apunta cuándo se usó cada volumen, para limpiar por antigüedad de uso.
    pub fn with_marks(mut self, marks: UsageMarks) -> Self {
        self.marks = Some(marks);
        self
    }

    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub fn marks(&self) -> Option<&UsageMarks> {
        self.marks.as_ref()
    }

    /// `lcr-deps.<owner>.<repo>.<hash>.<tipo>`: legible en `docker volume ls` y único aunque
    /// dos repos den el mismo nombre saneado (los nombres de Docker no admiten `/`).
    pub fn volume_name(&self, kind: DepCacheKind) -> String {
        let slug: String = self
            .repo
            .chars()
            .map(|c| match c {
                '/' => '.',
                c if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' => c,
                _ => '-',
            })
            .take(MAX_SLUG)
            .collect();
        let hash = crate::docker_action::fnv1a(self.repo.as_bytes()) & 0xffff_ffff;
        format!("{VOLUME_PREFIX}.{slug}.{hash:08x}.{}", kind.id())
    }

    /// Los volúmenes de todas las cachés, montados bajo `home` (absoluto).
    pub fn volumes(&self, home: &str) -> Vec<CacheVolume> {
        let home = home.trim_end_matches('/');
        DepCacheKind::ALL
            .iter()
            .map(|&kind| CacheVolume {
                name: self.volume_name(kind),
                target: format!("{home}/{}", kind.home_path()),
                kind,
                labels: HashMap::from([
                    (
                        crate::container::MANAGED_LABEL.to_owned(),
                        "true".to_owned(),
                    ),
                    (DEP_CACHE_LABEL.to_owned(), kind.id().to_owned()),
                    (REPO_LABEL.to_owned(), self.repo.clone()),
                ]),
            })
            .collect()
    }
}

/// `HOME` de los pasos según la configuración de la imagen: el `HOME` de su `Env` o, si corre
/// como root sin decirlo, `/root`. Con otro usuario no se sabe sin leer su `/etc/passwd`, y
/// montar en un sitio equivocado no serviría de nada: `None`, sin caché.
pub fn image_home(user: Option<&str>, env: &[String]) -> Option<String> {
    if let Some(home) = env
        .iter()
        .rev()
        .find_map(|entry| entry.strip_prefix("HOME="))
    {
        return home.starts_with('/').then(|| home.to_owned());
    }
    match user.map(str::trim) {
        None | Some("" | "root" | "0") => Some("/root".to_owned()),
        Some(user) if user.starts_with("root:") || user.starts_with("0:") => {
            Some("/root".to_owned())
        }
        Some(_) => None,
    }
}

/// Fecha del último uso de cada volumen, como la fecha de modificación de un fichero vacío por
/// volumen: Docker no guarda cuándo se montó un volumen por última vez, y su carpeta en
/// `/var/lib/docker` es de root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageMarks {
    dir: PathBuf,
}

impl UsageMarks {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// `$XDG_CACHE_HOME/lcr/dep-volumes` o `~/.cache/lcr/dep-volumes`.
    pub fn default_dir() -> Option<PathBuf> {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
            .map(|cache| cache.join("lcr").join("dep-volumes"))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Apunta que `volume` se usa ahora.
    pub fn touch(&self, volume: &str) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(volume))?;
        file.set_modified(SystemTime::now())
    }

    /// Último uso apuntado; `None` si no hay marca (volumen de antes de las marcas o de otra
    /// máquina).
    pub fn last_used(&self, volume: &str) -> Option<SystemTime> {
        std::fs::metadata(self.dir.join(volume))
            .and_then(|meta| meta.modified())
            .ok()
    }

    /// Quita la marca de un volumen borrado; que no exista no es un error.
    pub fn forget(&self, volume: &str) -> io::Result<()> {
        match std::fs::remove_file(self.dir.join(volume)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

/// Lo que la limpieza sabe de un volumen de caché.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeUsage {
    pub name: String,
    pub size_bytes: u64,
    /// Último uso; sin marca, `UNIX_EPOCH`.
    pub last_used: SystemTime,
    /// Montado en algún contenedor: no se puede borrar (Docker lo rechaza) y cuenta igual.
    pub in_use: bool,
}

/// Volúmenes que hay que borrar para que el total quepa en `max_bytes`: los usados hace más
/// tiempo primero (a igual fecha, los más grandes), saltando los que están montados. Si ni
/// borrando todos los libres se llega, se borran todos los libres.
pub fn select_evictions(volumes: &[VolumeUsage], max_bytes: u64) -> Vec<String> {
    let mut total: u64 = volumes.iter().map(|volume| volume.size_bytes).sum();
    let mut candidates: Vec<&VolumeUsage> =
        volumes.iter().filter(|volume| !volume.in_use).collect();
    candidates.sort_by(|a, b| {
        a.last_used
            .cmp(&b.last_used)
            .then(b.size_bytes.cmp(&a.size_bytes))
            .then(a.name.cmp(&b.name))
    });
    let mut evicted = Vec::new();
    for volume in candidates {
        if total <= max_bytes {
            break;
        }
        total = total.saturating_sub(volume.size_bytes);
        evicted.push(volume.name.clone());
    }
    evicted
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn usage(name: &str, size: u64, age_secs: u64, in_use: bool) -> VolumeUsage {
        VolumeUsage {
            name: name.to_owned(),
            size_bytes: size,
            last_used: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 - age_secs),
            in_use,
        }
    }

    #[test]
    fn repository_names_are_validated_and_lowercased() {
        let cache = DependencyCache::new("JuanMMM21/MoneyWatcher").unwrap();
        assert_eq!(cache.repo(), "juanmmm21/moneywatcher");
        for bad in ["", "solo", "/repo", "owner/", "a/b/c", "a/b\nc"] {
            assert_eq!(
                DependencyCache::new(bad),
                Err(DepCacheError::InvalidRepository(bad.to_owned())),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn volume_names_are_valid_for_docker_and_unique() {
        let a = DependencyCache::new("juanmmm21/rv.scope").unwrap();
        let b = DependencyCache::new("juanmmm21.rv/scope").unwrap();
        let name = a.volume_name(DepCacheKind::CargoRegistry);
        assert!(name.starts_with("lcr-deps.juanmmm21.rv.scope."), "{name}");
        assert!(name.ends_with(".cargo-registry"), "{name}");
        // Mismo nombre saneado, distinto repo: el hash los separa.
        assert_ne!(name, b.volume_name(DepCacheKind::CargoRegistry));
        // Mayúsculas aparte, es el mismo repo.
        assert_eq!(
            name,
            DependencyCache::new("JuanMMM21/RV.scope")
                .unwrap()
                .volume_name(DepCacheKind::CargoRegistry)
        );
        let odd = DependencyCache::new("local/mi carpeta ñ").unwrap();
        let odd_name = odd.volume_name(DepCacheKind::Npm);
        assert!(
            odd_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)),
            "{odd_name}"
        );
        let long = DependencyCache::new(&format!("o/{}", "x".repeat(300))).unwrap();
        assert!(long.volume_name(DepCacheKind::GoBuild).len() < 100);
    }

    #[test]
    fn volumes_cover_every_kind_under_home() {
        let cache = DependencyCache::new("o/r").unwrap();
        let volumes = cache.volumes("/root/");
        assert_eq!(volumes.len(), DepCacheKind::ALL.len());
        let targets: Vec<&str> = volumes
            .iter()
            .map(|volume| volume.target.as_str())
            .collect();
        assert_eq!(
            targets,
            [
                "/root/.cargo/registry",
                "/root/.cargo/git",
                "/root/.npm",
                "/root/.cache/pip",
                "/root/go/pkg/mod",
                "/root/.cache/go-build",
            ]
        );
        let npm = &volumes[2];
        assert_eq!(npm.labels[DEP_CACHE_LABEL], "npm");
        assert_eq!(npm.labels[REPO_LABEL], "o/r");
        assert_eq!(npm.labels[crate::container::MANAGED_LABEL], "true");
    }

    #[test]
    fn image_home_comes_from_env_or_root() {
        let env = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(image_home(None, &[]), Some("/root".to_owned()));
        assert_eq!(image_home(Some(""), &[]), Some("/root".to_owned()));
        assert_eq!(image_home(Some("0:0"), &[]), Some("/root".to_owned()));
        assert_eq!(image_home(Some("runner"), &[]), None);
        assert_eq!(
            image_home(Some("runner"), &env(&["PATH=/bin", "HOME=/home/runner"])),
            Some("/home/runner".to_owned())
        );
        assert_eq!(image_home(None, &env(&["HOME=relative"])), None);
    }

    #[test]
    fn marks_record_and_forget_usage() {
        let dir = std::env::temp_dir().join(format!("lcr-marks-{}", std::process::id()));
        let marks = UsageMarks::new(dir.clone());
        assert_eq!(marks.last_used("v"), None);
        marks.touch("v").unwrap();
        let first = marks.last_used("v").unwrap();
        marks.touch("v").unwrap();
        assert!(marks.last_used("v").unwrap() >= first);
        marks.forget("v").unwrap();
        marks.forget("v").unwrap();
        assert_eq!(marks.last_used("v"), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn evictions_take_least_recently_used_until_under_the_limit() {
        let volumes = [
            usage("new", 4, 10, false),
            usage("old", 3, 1_000, false),
            usage("older-busy", 5, 5_000, true),
            usage("mid", 2, 500, false),
        ];
        // Total 14: sale «old» (11), luego «mid» (9) y ya cabe en 10.
        assert_eq!(select_evictions(&volumes, 10), ["old", "mid"]);
        assert!(select_evictions(&volumes, 14).is_empty());
        // Ni borrando todo lo libre cabe: se borra todo lo libre, nunca el montado.
        assert_eq!(select_evictions(&volumes, 1), ["old", "mid", "new"]);
        assert!(select_evictions(&[], 0).is_empty());
    }

    #[test]
    fn evictions_prefer_bigger_volumes_on_ties() {
        let volumes = [usage("small", 1, 100, false), usage("big", 9, 100, false)];
        assert_eq!(select_evictions(&volumes, 5), ["big"]);
    }
}

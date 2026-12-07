//! Entradas de caché en disco, por repositorio y por ref, con las reglas de búsqueda de GitHub.
//!
//! ```text
//! <raíz>/cache/<owner>/<repo>/<sha256 de la ref>/<sha256 de clave y versión>/{entry.json,archive}
//! <raíz>/uploads/<pid>-<aleatorio>/<subida>/{archive,blocks/}
//! ```
//!
//! Una subida se escribe entera en `uploads` y se publica con un `rename` de la carpeta: nadie ve
//! nunca una entrada a medias, y si dos procesos de `lcr` publican la misma gana el primero.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ResultsError;
use crate::token::{hex, random_hex};

/// Tope de una entrada, el mismo que GitHub.
pub const MAX_ENTRY_BYTES: u64 = 10 * 1024 * 1024 * 1024;

const ENTRY_FILE: &str = "entry.json";
const ARCHIVE_FILE: &str = "archive";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntry {
    pub id: i64,
    pub key: String,
    /// Huella de rutas y compresión que calcula `@actions/cache`: solo vale la misma.
    pub version: String,
    pub size_bytes: u64,
    /// Milisegundos desde 1970, para elegir la más nueva entre las que casan por prefijo.
    pub created_at: u64,
    /// Ref donde se guardó (solo informativo: la carpeta ya lo dice).
    pub git_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundEntry {
    pub entry: CacheEntry,
    pub archive: PathBuf,
}

/// La entrada que GitHub daría en una ref: cada clave en orden (la principal y luego las
/// `restore-keys`), primero exacta y después como prefijo, la más nueva. La versión tiene que
/// coincidir siempre.
pub fn select_entry<'a>(
    entries: &'a [CacheEntry],
    keys: &[String],
    version: &str,
) -> Option<&'a CacheEntry> {
    let candidates: Vec<&CacheEntry> = entries
        .iter()
        .filter(|entry| entry.version == version)
        .collect();
    keys.iter().find_map(|key| {
        candidates
            .iter()
            .find(|entry| entry.key == *key)
            .or_else(|| {
                candidates
                    .iter()
                    .filter(|entry| entry.key.starts_with(key.as_str()))
                    .max_by_key(|entry| (entry.created_at, entry.id))
            })
            .copied()
    })
}

#[derive(Debug)]
pub struct CacheStore {
    cache_dir: PathBuf,
    /// Carpeta de subidas de este almacén; se borra al soltarlo.
    uploads_dir: PathBuf,
}

impl CacheStore {
    /// Abre (o crea) el almacén en `root` y borra las subidas que dejaron procesos que ya no
    /// existen.
    pub fn open(root: &Path) -> Result<Self, ResultsError> {
        let cache_dir = root.join("cache");
        let uploads_root = root.join("uploads");
        fs::create_dir_all(&cache_dir).map_err(ResultsError::io(&cache_dir))?;
        fs::create_dir_all(&uploads_root).map_err(ResultsError::io(&uploads_root))?;
        remove_dead_uploads(&uploads_root)?;
        let uploads_dir = uploads_root.join(format!("{}-{}", std::process::id(), random_hex(8)?));
        fs::create_dir(&uploads_dir).map_err(ResultsError::io(&uploads_dir))?;
        Ok(Self {
            cache_dir,
            uploads_dir,
        })
    }

    fn ref_dir(&self, repository: &str, git_ref: &str) -> PathBuf {
        let mut dir = self.cache_dir.clone();
        for part in repository.split('/') {
            dir.push(path_part(part));
        }
        dir.join(&sha256_hex(git_ref.as_bytes())[..32])
    }

    fn entry_dir(&self, repository: &str, git_ref: &str, key: &str, version: &str) -> PathBuf {
        let mut identity = key.as_bytes().to_vec();
        identity.push(0);
        identity.extend_from_slice(version.as_bytes());
        self.ref_dir(repository, git_ref)
            .join(sha256_hex(&identity))
    }

    fn entries(&self, repository: &str, git_ref: &str) -> Result<Vec<CacheEntry>, ResultsError> {
        let dir = self.ref_dir(repository, git_ref);
        let listing = match fs::read_dir(&dir) {
            Ok(listing) => listing,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(ResultsError::io(&dir)(error)),
        };
        let mut entries = Vec::new();
        for item in listing {
            let item = item.map_err(ResultsError::io(&dir))?;
            let path = item.path().join(ENTRY_FILE);
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                // Otro proceso puede estar borrándola; si no está, no existe.
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(ResultsError::io(&path)(error)),
            };
            let entry = serde_json::from_str(&text).map_err(|error| ResultsError::BadEntry {
                path: path.clone(),
                reason: error.to_string(),
            })?;
            entries.push(entry);
        }
        Ok(entries)
    }

    /// Busca en cada ref por orden (la del job, la base, la rama por defecto) y toca la fecha
    /// del archivo encontrado, para que la limpieza futura sea por uso.
    pub fn find(
        &self,
        repository: &str,
        refs: &[String],
        keys: &[String],
        version: &str,
    ) -> Result<Option<FoundEntry>, ResultsError> {
        for git_ref in refs {
            let entries = self.entries(repository, git_ref)?;
            if let Some(entry) = select_entry(&entries, keys, version) {
                let archive = self
                    .entry_dir(repository, git_ref, &entry.key, &entry.version)
                    .join(ARCHIVE_FILE);
                touch(&archive)?;
                return Ok(Some(FoundEntry {
                    entry: entry.clone(),
                    archive,
                }));
            }
        }
        Ok(None)
    }

    pub fn contains(&self, repository: &str, git_ref: &str, key: &str, version: &str) -> bool {
        self.entry_dir(repository, git_ref, key, version)
            .join(ENTRY_FILE)
            .is_file()
    }

    /// Carpeta vacía para una subida nueva.
    pub fn new_upload(&self) -> Result<PathBuf, ResultsError> {
        let dir = self.uploads_dir.join(random_hex(16)?);
        fs::create_dir(&dir).map_err(ResultsError::io(&dir))?;
        Ok(dir)
    }

    /// Ruta del contenido de una subida.
    pub fn upload_archive(upload: &Path) -> PathBuf {
        upload.join(ARCHIVE_FILE)
    }

    /// Publica la subida como entrada. `Ok(false)` si la entrada ya existía (la subida se
    /// descarta): las entradas son inmutables.
    pub fn publish(
        &self,
        upload: &Path,
        repository: &str,
        entry: &CacheEntry,
    ) -> Result<bool, ResultsError> {
        let target = self.entry_dir(repository, &entry.git_ref, &entry.key, &entry.version);
        if target.exists() {
            discard(upload);
            return Ok(false);
        }
        let entry_file = upload.join(ENTRY_FILE);
        let json = serde_json::to_vec_pretty(entry).map_err(|error| ResultsError::BadEntry {
            path: entry_file.clone(),
            reason: error.to_string(),
        })?;
        fs::write(&entry_file, json).map_err(ResultsError::io(&entry_file))?;
        let blocks = upload.join("blocks");
        if blocks.exists() {
            fs::remove_dir_all(&blocks).map_err(ResultsError::io(&blocks))?;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(ResultsError::io(parent))?;
        }
        match fs::rename(upload, &target) {
            Ok(()) => Ok(true),
            // Otro proceso la publicó entre la comprobación y el `rename`.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                discard(upload);
                Ok(false)
            }
            Err(error) => Err(ResultsError::io(&target)(error)),
        }
    }
}

/// Lo que hizo [`CacheStore::prune`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CachePrune {
    pub removed: usize,
    pub freed_bytes: u64,
    /// Lo que ocupan las entradas que quedan.
    pub total_bytes: u64,
}

/// Una entrada publicada vista desde el disco, para la limpieza.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredEntry {
    dir: PathBuf,
    size_bytes: u64,
    /// Fecha del archivo: la de la subida o la del último acierto ([`CacheStore::find`]).
    last_used: SystemTime,
}

impl CacheStore {
    /// Borra las entradas usadas hace más tiempo, de cualquier repo, hasta que todas juntas
    /// quepan en `max_bytes`. Cada una sale primero de la caché con un `rename` a la carpeta de
    /// subidas (nadie la encuentra a medio borrar) y luego se borra.
    pub fn prune(&self, max_bytes: u64) -> Result<CachePrune, ResultsError> {
        let mut entries = self.stored_entries()?;
        let mut report = CachePrune {
            total_bytes: entries.iter().map(|entry| entry.size_bytes).sum(),
            ..Default::default()
        };
        entries.sort_by(|a, b| {
            a.last_used
                .cmp(&b.last_used)
                .then(b.size_bytes.cmp(&a.size_bytes))
                .then(a.dir.cmp(&b.dir))
        });
        for entry in entries {
            if report.total_bytes <= max_bytes {
                break;
            }
            let doomed = self.uploads_dir.join(format!("pruned-{}", random_hex(16)?));
            match fs::rename(&entry.dir, &doomed) {
                Ok(()) => discard(&doomed),
                // Otro proceso de `lcr` la ha borrado ya: cuenta como hecho.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(ResultsError::io(&entry.dir)(error)),
            }
            report.removed += 1;
            report.freed_bytes += entry.size_bytes;
            report.total_bytes = report.total_bytes.saturating_sub(entry.size_bytes);
        }
        Ok(report)
    }

    /// Las entradas publicadas: `<cache>/<owner>/<repo>/<ref>/<entrada>/archive`.
    fn stored_entries(&self) -> Result<Vec<StoredEntry>, ResultsError> {
        let mut dirs = vec![self.cache_dir.clone()];
        for _ in 0..4 {
            let mut next = Vec::new();
            for dir in dirs {
                next.extend(subdirs(&dir)?);
            }
            dirs = next;
        }
        let mut entries = Vec::new();
        for dir in dirs {
            let archive = dir.join(ARCHIVE_FILE);
            let meta = match fs::metadata(&archive) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(ResultsError::io(&archive)(error)),
            };
            entries.push(StoredEntry {
                size_bytes: meta.len(),
                last_used: meta.modified().unwrap_or(UNIX_EPOCH),
                dir,
            });
        }
        Ok(entries)
    }
}

/// Subcarpetas de `dir`; si desaparece mientras se lee (otra limpieza), ninguna.
fn subdirs(dir: &Path) -> Result<Vec<PathBuf>, ResultsError> {
    let listing = match fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(ResultsError::io(dir)(error)),
    };
    let mut dirs = Vec::new();
    for item in listing {
        let item = item.map_err(ResultsError::io(dir))?;
        if item.file_type().map_err(ResultsError::io(dir))?.is_dir() {
            dirs.push(item.path());
        }
    }
    Ok(dirs)
}

impl Drop for CacheStore {
    fn drop(&mut self) {
        discard(&self.uploads_dir);
    }
}

/// Borra una subida que ya no sirve. Si no se puede, la limpia el siguiente `open` cuando este
/// proceso ya no exista.
pub(crate) fn discard(dir: &Path) {
    if let Err(error) = fs::remove_dir_all(dir)
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!(
            "warning: could not remove the upload {}: {error}",
            dir.display()
        );
    }
}

fn remove_dead_uploads(uploads_root: &Path) -> Result<(), ResultsError> {
    let listing = fs::read_dir(uploads_root).map_err(ResultsError::io(uploads_root))?;
    for item in listing {
        let item = item.map_err(ResultsError::io(uploads_root))?;
        let name = item.file_name().to_string_lossy().into_owned();
        let alive = name
            .split_once('-')
            .and_then(|(pid, _)| pid.parse::<u32>().ok())
            .is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists());
        if !alive {
            discard(&item.path());
        }
    }
    Ok(())
}

fn touch(path: &Path) -> Result<(), ResultsError> {
    let file = fs::File::options()
        .write(true)
        .open(path)
        .map_err(ResultsError::io(path))?;
    file.set_modified(SystemTime::now())
        .map_err(ResultsError::io(path))
}

/// Un tramo de `owner/repo` como carpeta: los nombres de GitHub ya son seguros, el resto (un
/// repo `local/…` con nombre raro) se pasa a hexadecimal.
fn path_part(part: &str) -> String {
    let safe = !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if safe {
        part.to_owned()
    } else {
        format!("x{}", hex(part.as_bytes()))
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str, version: &str, created_at: u64) -> CacheEntry {
        CacheEntry {
            id: i64::try_from(created_at).expect("small"),
            key: key.to_owned(),
            version: version.to_owned(),
            size_bytes: 1,
            created_at,
            git_ref: "refs/heads/main".to_owned(),
        }
    }

    fn keys(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|key| (*key).to_owned()).collect()
    }

    #[test]
    fn exact_key_first_then_newest_prefix_then_restore_keys() {
        let entries = vec![
            entry("linux-cargo-aaa", "v1", 10),
            entry("linux-cargo-bbb", "v1", 30),
            entry("linux-cargo", "v1", 5),
            entry("linux-npm-ccc", "v1", 50),
            entry("linux-cargo-ddd", "v2", 99),
        ];
        let pick = |wanted: &[&str], version: &str| {
            select_entry(&entries, &keys(wanted), version).map(|entry| entry.key.as_str())
        };
        assert_eq!(pick(&["linux-cargo-aaa"], "v1"), Some("linux-cargo-aaa"));
        // La clave principal también casa por prefijo, y la exacta gana a una más nueva.
        assert_eq!(pick(&["linux-cargo"], "v1"), Some("linux-cargo"));
        assert_eq!(pick(&["linux-cargo-"], "v1"), Some("linux-cargo-bbb"));
        assert_eq!(
            pick(&["linux-cargo-zzz", "linux-npm-"], "v1"),
            Some("linux-npm-ccc")
        );
        // Otra versión (otras rutas o compresión) nunca vale.
        assert_eq!(pick(&["linux-cargo-ddd"], "v1"), None);
        assert_eq!(pick(&["linux-cargo-"], "v2"), Some("linux-cargo-ddd"));
        assert_eq!(pick(&["windows-"], "v1"), None);
    }

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lcr-results-{name}-{}-{}",
            std::process::id(),
            random_hex(4).expect("random")
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn publish(store: &CacheStore, git_ref: &str, key: &str, content: &[u8]) -> bool {
        let upload = store.new_upload().expect("upload");
        fs::write(CacheStore::upload_archive(&upload), content).expect("write");
        let entry = CacheEntry {
            git_ref: git_ref.to_owned(),
            size_bytes: content.len() as u64,
            ..entry(key, "v1", now_millis())
        };
        let published = store
            .publish(&upload, "juanmmm21/lcr", &entry)
            .expect("publish");
        assert!(!upload.exists());
        published
    }

    fn age(store: &CacheStore, git_ref: &str, key: &str, secs_ago: u64) {
        let archive = store
            .entry_dir("juanmmm21/lcr", git_ref, key, "v1")
            .join(ARCHIVE_FILE);
        let file = fs::File::options()
            .write(true)
            .open(archive)
            .expect("archive");
        file.set_modified(SystemTime::now() - std::time::Duration::from_secs(secs_ago))
            .expect("mtime");
    }

    #[test]
    fn prune_removes_least_recently_used_entries_until_under_the_limit() {
        let root = temp_root("prune");
        let store = CacheStore::open(&root).expect("open");
        assert!(publish(&store, "refs/heads/main", "old", &[0; 40]));
        assert!(publish(&store, "refs/heads/main", "hit", &[0; 30]));
        assert!(publish(&store, "refs/heads/dev", "new", &[0; 20]));
        age(&store, "refs/heads/main", "old", 3_000);
        age(&store, "refs/heads/main", "hit", 2_000);
        age(&store, "refs/heads/dev", "new", 1_000);
        // Un acierto la rejuvenece: ahora la más vieja es «new».
        let found = store
            .find(
                "juanmmm21/lcr",
                &["refs/heads/main".to_owned()],
                &keys(&["hit"]),
                "v1",
            )
            .expect("find");
        assert!(found.is_some());

        assert_eq!(
            store.prune(90).expect("prune"),
            CachePrune {
                removed: 0,
                freed_bytes: 0,
                total_bytes: 90
            }
        );
        assert_eq!(
            store.prune(35).expect("prune"),
            CachePrune {
                removed: 2,
                freed_bytes: 60,
                total_bytes: 30
            }
        );
        assert!(store.contains("juanmmm21/lcr", "refs/heads/main", "hit", "v1"));
        assert!(!store.contains("juanmmm21/lcr", "refs/heads/main", "old", "v1"));
        assert!(!store.contains("juanmmm21/lcr", "refs/heads/dev", "new", "v1"));
        assert_eq!(store.prune(0).expect("prune").total_bytes, 0);
        drop(store);
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn entries_are_immutable_and_searched_ref_by_ref() {
        let root = temp_root("store");
        let store = CacheStore::open(&root).expect("open");
        assert!(publish(&store, "refs/heads/main", "deps-1", b"main"));
        assert!(!publish(&store, "refs/heads/main", "deps-1", b"again"));
        assert!(publish(&store, "refs/heads/feature", "deps-2", b"feature"));
        assert!(store.contains("juanmmm21/lcr", "refs/heads/main", "deps-1", "v1"));
        assert!(!store.contains("juanmmm21/lcr", "refs/heads/feature", "deps-1", "v1"));

        let refs = keys(&["refs/heads/feature", "refs/heads/main"]);
        let found = |wanted: &[&str]| {
            store
                .find("juanmmm21/lcr", &refs, &keys(wanted), "v1")
                .expect("find")
                .map(|found| fs::read(found.archive).expect("archive"))
        };
        // La rama del job gana aunque la clave de la otra sea exacta.
        assert_eq!(found(&["deps-"]), Some(b"feature".to_vec()));
        assert_eq!(found(&["deps-1"]), Some(b"main".to_vec()));
        assert_eq!(found(&["other"]), None);
        assert_eq!(
            store
                .find("someone/else", &refs, &keys(&["deps-"]), "v1")
                .expect("find"),
            None
        );
        drop(store);
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn uploads_of_dead_processes_are_removed_and_own_ones_on_drop() {
        let root = temp_root("uploads");
        let stale = root.join("uploads").join("999999999-dead");
        fs::create_dir_all(stale.join("x")).expect("stale");
        let store = CacheStore::open(&root).expect("open");
        assert!(!stale.exists());
        let upload = store.new_upload().expect("upload");
        assert!(upload.exists());
        drop(store);
        assert!(!upload.exists());
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn odd_repository_names_stay_inside_the_store() {
        assert_eq!(path_part("local-ci_runner.rs"), "local-ci_runner.rs");
        assert_eq!(path_part(".."), "x2e2e");
        assert_eq!(path_part("a b"), "x612062");
        assert_eq!(path_part(""), "x");
    }
}

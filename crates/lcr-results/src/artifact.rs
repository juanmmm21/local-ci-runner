//! Artefactos en disco, por ejecución, como los guarda GitHub para `upload-artifact` y
//! `download-artifact` v4 o más nuevas.
//!
//! ```text
//! <raíz>/runs/<ejecución>/{last-id,<id del artefacto>/{artifact.json,archive}}
//! ```
//!
//! El contenido se sube a una carpeta de `uploads` (la misma que usan las cachés) y se publica con
//! un `rename`: un artefacto a medias nunca aparece en la lista. Dentro de una ejecución el nombre
//! es único y los ids crecen, que es lo que usa `download-artifact` para quedarse con el último.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::ResultsError;
use crate::cache::discard;

const ARTIFACT_FILE: &str = "artifact.json";
/// El mismo nombre con el que la subida de blobs deja el contenido (`CacheStore::upload_archive`).
const CONTENT_FILE: &str = "archive";
const LAST_ID_FILE: &str = "last-id";
/// Caducidad cuando el paso no pide `retention-days`: la de GitHub por defecto.
pub const DEFAULT_RETENTION_DAYS: u64 = 90;
const MILLIS_PER_DAY: u64 = 86_400_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    /// `database_id` de GitHub: único y creciente dentro de la ejecución.
    pub id: i64,
    pub name: String,
    /// Job que lo subió (su id de backend, el del token).
    pub job_backend_id: String,
    pub size_bytes: u64,
    /// `sha256:<hex>` del contenido tal como se subió, el que comprueba `download-artifact`.
    pub digest: String,
    /// `application/zip` salvo con `archive: false`, que sube el fichero tal cual.
    pub mime_type: String,
    /// Milisegundos desde 1970.
    pub created_at: u64,
    pub expires_at: u64,
}

impl Artifact {
    pub fn is_zip(&self) -> bool {
        is_zip_mime(&self.mime_type)
    }

    /// Nombre con el que se descarga: el que `download-artifact` usa para los que no son zip.
    pub fn file_name(&self) -> String {
        if self.is_zip() && !self.name.to_ascii_lowercase().ends_with(".zip") {
            format!("{}.zip", self.name)
        } else {
            self.name.clone()
        }
    }
}

/// Los mismos tipos que `download-artifact` trata como zip y descomprime.
pub fn is_zip_mime(mime_type: &str) -> bool {
    let essence = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        essence.as_str(),
        "application/zip" | "application/x-zip-compressed" | "application/zip-compressed"
    )
}

/// Caducidad de un artefacto nuevo: la pedida o la de por defecto.
pub fn expiry(created_at: u64, requested: Option<u64>) -> u64 {
    requested.unwrap_or(created_at.saturating_add(DEFAULT_RETENTION_DAYS * MILLIS_PER_DAY))
}

/// Lo que pide `FinalizeArtifact` una vez el contenido está subido.
#[derive(Debug, Clone)]
pub struct NewArtifact {
    pub name: String,
    pub job_backend_id: String,
    pub size_bytes: u64,
    pub digest: String,
    pub mime_type: String,
    pub created_at: u64,
    pub expires_at: u64,
}

#[derive(Debug)]
pub struct ArtifactStore {
    runs_dir: PathBuf,
    /// Asignar el id y publicar tiene que ser una sola operación dentro del proceso.
    publishing: Mutex<()>,
}

impl ArtifactStore {
    /// Abre (o crea) el almacén en `root` y borra los artefactos caducados en `now`.
    pub fn open(root: &Path, now: u64) -> Result<Self, ResultsError> {
        let runs_dir = root.join("runs");
        fs::create_dir_all(&runs_dir).map_err(ResultsError::io(&runs_dir))?;
        let store = Self {
            runs_dir,
            publishing: Mutex::new(()),
        };
        store.remove_expired(now)?;
        Ok(store)
    }

    pub fn run_dir(&self, run_id: u64) -> PathBuf {
        self.runs_dir.join(run_id.to_string())
    }

    fn artifact_dir(&self, run_id: u64, id: i64) -> PathBuf {
        self.run_dir(run_id).join(id.to_string())
    }

    pub fn content_path(&self, run_id: u64, id: i64) -> PathBuf {
        self.artifact_dir(run_id, id).join(CONTENT_FILE)
    }

    /// Ruta del contenido de una subida en curso.
    pub fn upload_content(upload: &Path) -> PathBuf {
        upload.join(CONTENT_FILE)
    }

    /// Artefactos de la ejecución por id, sin los caducados en `now`.
    pub fn list(&self, run_id: u64, now: u64) -> Result<Vec<Artifact>, ResultsError> {
        let mut artifacts: Vec<Artifact> = self
            .read_run(&self.run_dir(run_id))?
            .into_iter()
            .map(|(artifact, _)| artifact)
            .filter(|artifact| artifact.expires_at > now)
            .collect();
        artifacts.sort_by_key(|artifact| artifact.id);
        Ok(artifacts)
    }

    pub fn find(
        &self,
        run_id: u64,
        name: &str,
        now: u64,
    ) -> Result<Option<Artifact>, ResultsError> {
        Ok(self
            .list(run_id, now)?
            .into_iter()
            .find(|artifact| artifact.name == name))
    }

    /// Publica la subida como artefacto con el id siguiente. `Ok(None)` si ya hay uno con ese
    /// nombre en la ejecución (la subida se descarta).
    pub fn publish(
        &self,
        upload: &Path,
        run_id: u64,
        new: NewArtifact,
    ) -> Result<Option<Artifact>, ResultsError> {
        let _publishing = self
            .publishing
            .lock()
            .map_err(|error| ResultsError::Stopped(error.to_string()))?;
        let run_dir = self.run_dir(run_id);
        let existing = self.read_run(&run_dir)?;
        if existing
            .iter()
            .any(|(artifact, _)| artifact.name == new.name)
        {
            discard(upload);
            return Ok(None);
        }
        // Los ids no se reutilizan aunque se borre el último (como en GitHub): el último dado se
        // guarda aparte, y así `download-artifact` nunca confunde uno borrado con el nuevo.
        fs::create_dir_all(&run_dir).map_err(ResultsError::io(&run_dir))?;
        let counter = run_dir.join(LAST_ID_FILE);
        let last_id = match fs::read_to_string(&counter) {
            Ok(text) => text.trim().parse::<i64>().unwrap_or(0),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(ResultsError::io(&counter)(error)),
        };
        let next_id = existing
            .iter()
            .map(|(artifact, _)| artifact.id)
            .fold(last_id, i64::max)
            + 1;
        fs::write(&counter, next_id.to_string()).map_err(ResultsError::io(&counter))?;
        let artifact = Artifact {
            id: next_id,
            name: new.name,
            job_backend_id: new.job_backend_id,
            size_bytes: new.size_bytes,
            digest: new.digest,
            mime_type: new.mime_type,
            created_at: new.created_at,
            expires_at: new.expires_at,
        };
        let file = upload.join(ARTIFACT_FILE);
        let json =
            serde_json::to_vec_pretty(&artifact).map_err(|error| ResultsError::BadEntry {
                path: file.clone(),
                reason: error.to_string(),
            })?;
        fs::write(&file, json).map_err(ResultsError::io(&file))?;
        let blocks = upload.join("blocks");
        if blocks.exists() {
            fs::remove_dir_all(&blocks).map_err(ResultsError::io(&blocks))?;
        }
        let target = self.artifact_dir(run_id, artifact.id);
        fs::rename(upload, &target).map_err(ResultsError::io(&target))?;
        Ok(Some(artifact))
    }

    /// Borra el artefacto con ese nombre y devuelve su id, o `None` si no existe.
    pub fn delete(&self, run_id: u64, name: &str) -> Result<Option<i64>, ResultsError> {
        let _publishing = self
            .publishing
            .lock()
            .map_err(|error| ResultsError::Stopped(error.to_string()))?;
        let found = self
            .read_run(&self.run_dir(run_id))?
            .into_iter()
            .find(|(artifact, _)| artifact.name == name);
        let Some((artifact, dir)) = found else {
            return Ok(None);
        };
        remove_artifact_dir(&dir)?;
        Ok(Some(artifact.id))
    }

    fn remove_expired(&self, now: u64) -> Result<(), ResultsError> {
        let listing = fs::read_dir(&self.runs_dir).map_err(ResultsError::io(&self.runs_dir))?;
        for run in listing {
            let run = run.map_err(ResultsError::io(&self.runs_dir))?.path();
            if !run.is_dir() {
                continue;
            }
            let mut kept = 0;
            for (artifact, dir) in self.read_run(&run)? {
                if artifact.expires_at <= now {
                    remove_artifact_dir(&dir)?;
                } else {
                    kept += 1;
                }
            }
            // Una ejecución sin artefactos vivos ya no puede recibir más: sobra entera.
            if kept == 0 {
                fs::remove_dir_all(&run).map_err(ResultsError::io(&run))?;
            }
        }
        Ok(())
    }

    fn read_run(&self, run_dir: &Path) -> Result<Vec<(Artifact, PathBuf)>, ResultsError> {
        let listing = match fs::read_dir(run_dir) {
            Ok(listing) => listing,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(ResultsError::io(run_dir)(error)),
        };
        let mut artifacts = Vec::new();
        for item in listing {
            let dir = item.map_err(ResultsError::io(run_dir))?.path();
            if !dir.is_dir() {
                continue;
            }
            let path = dir.join(ARTIFACT_FILE);
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(ResultsError::io(&path)(error)),
            };
            let artifact = serde_json::from_str(&text).map_err(|error| ResultsError::BadEntry {
                path: path.clone(),
                reason: error.to_string(),
            })?;
            artifacts.push((artifact, dir));
        }
        Ok(artifacts)
    }
}

/// Primero se quita el `artifact.json`, para que nadie lo liste a medio borrar.
fn remove_artifact_dir(dir: &Path) -> Result<(), ResultsError> {
    let file = dir.join(ARTIFACT_FILE);
    match fs::remove_file(&file) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(ResultsError::io(&file)(error)),
    }
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(ResultsError::io(dir)(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .subsec_nanos();
        let dir = std::env::temp_dir().join(format!(
            "lcr-artifacts-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn upload(root: &Path, content: &[u8]) -> PathBuf {
        let dir = root.join("uploads").join(format!(
            "{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("blocks")).expect("upload dir");
        fs::write(ArtifactStore::upload_content(&dir), content).expect("content");
        dir
    }

    fn new(name: &str, expires_at: u64) -> NewArtifact {
        NewArtifact {
            name: name.to_owned(),
            job_backend_id: "job".to_owned(),
            size_bytes: 3,
            digest: "sha256:x".to_owned(),
            mime_type: "application/zip".to_owned(),
            created_at: 10,
            expires_at,
        }
    }

    #[test]
    fn names_are_unique_per_run_and_ids_never_come_back() {
        let root = temp_root("unique");
        let store = ArtifactStore::open(&root, 0).expect("store");
        let first = store
            .publish(&upload(&root, b"one"), 1, new("dist", 100))
            .expect("publish")
            .expect("new");
        assert_eq!(first.id, 1);
        assert!(
            store
                .publish(&upload(&root, b"two"), 1, new("dist", 100))
                .expect("publish")
                .is_none()
        );
        let other_run = store
            .publish(&upload(&root, b"two"), 2, new("dist", 100))
            .expect("publish")
            .expect("new");
        assert_eq!(other_run.id, 1);
        let logs = store
            .publish(&upload(&root, b"log"), 1, new("logs", 100))
            .expect("publish")
            .expect("new");
        assert_eq!(logs.id, 2);
        assert_eq!(fs::read(store.content_path(1, 2)).expect("content"), b"log");
        assert!(!store.artifact_dir(1, 2).join("blocks").exists());

        assert_eq!(store.delete(1, "logs").expect("delete"), Some(2));
        assert_eq!(store.delete(1, "logs").expect("delete"), None);
        let again = store
            .publish(&upload(&root, b"log2"), 1, new("logs", 100))
            .expect("publish")
            .expect("new");
        assert_eq!(again.id, 3);
        let names: Vec<(i64, String)> = store
            .list(1, 0)
            .expect("list")
            .into_iter()
            .map(|artifact| (artifact.id, artifact.name))
            .collect();
        assert_eq!(names, vec![(1, "dist".to_owned()), (3, "logs".to_owned())]);
        fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn expired_artifacts_are_hidden_and_removed_on_open() {
        let root = temp_root("expiry");
        let store = ArtifactStore::open(&root, 0).expect("store");
        store
            .publish(&upload(&root, b"old"), 5, new("old", 50))
            .expect("publish");
        store
            .publish(&upload(&root, b"new"), 5, new("new", 500))
            .expect("publish");
        store
            .publish(&upload(&root, b"gone"), 6, new("gone", 50))
            .expect("publish");
        let names = |store: &ArtifactStore, now| -> Vec<String> {
            store
                .list(5, now)
                .expect("list")
                .into_iter()
                .map(|artifact| artifact.name)
                .collect()
        };
        assert_eq!(names(&store, 10), vec!["old", "new"]);
        assert_eq!(names(&store, 100), vec!["new"]);
        assert!(store.find(5, "old", 100).expect("find").is_none());
        drop(store);

        let store = ArtifactStore::open(&root, 100).expect("reopen");
        assert_eq!(names(&store, 0), vec!["new"]);
        assert!(!store.run_dir(6).exists());
        fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn zip_detection_and_download_names_follow_download_artifact() {
        let mut artifact = Artifact {
            id: 1,
            name: "dist".to_owned(),
            job_backend_id: "job".to_owned(),
            size_bytes: 0,
            digest: String::new(),
            mime_type: "application/zip".to_owned(),
            created_at: 0,
            expires_at: 0,
        };
        assert!(artifact.is_zip());
        assert_eq!(artifact.file_name(), "dist.zip");
        artifact.mime_type = "Application/X-Zip-Compressed; charset=binary".to_owned();
        assert!(artifact.is_zip());
        artifact.name = "report.html".to_owned();
        artifact.mime_type = "text/html".to_owned();
        assert!(!artifact.is_zip());
        assert_eq!(artifact.file_name(), "report.html");
        assert_eq!(expiry(10, Some(20)), 20);
        assert_eq!(expiry(10, None), 10 + 90 * MILLIS_PER_DAY);
    }
}

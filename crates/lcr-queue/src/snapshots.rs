//! Las fotos del sondeo de cada repo (ADR 0013), para que el demonio retome tras un reinicio y
//! vea lo que se empujó mientras estaba parado. Aquí son texto opaco: `lcr-github` las serializa
//! y este crate no sabe qué hay dentro.

use rusqlite::{OptionalExtension, params};

use crate::error::QueueError;
use crate::store::{Store, now_ms};

impl Store {
    /// Guarda (o sustituye) la foto de `repository`. El nombre se guarda en minúsculas: GitHub
    /// no distingue `Juanmmm21/Demo` de `juanmmm21/demo`.
    pub fn save_poll_snapshot(&self, repository: &str, snapshot: &str) -> Result<(), QueueError> {
        self.conn().execute(
            "INSERT INTO poll_snapshots (repository, snapshot, saved_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (repository) DO UPDATE SET snapshot = ?2, saved_at = ?3",
            params![repository.to_ascii_lowercase(), snapshot, now_ms()],
        )?;
        Ok(())
    }

    /// La última foto guardada de `repository`, si hay.
    pub fn poll_snapshot(&self, repository: &str) -> Result<Option<String>, QueueError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT snapshot FROM poll_snapshots WHERE repository = ?1",
                params![repository.to_ascii_lowercase()],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Olvida la foto de un repo que ya no se vigila: si vuelve, empieza con foto nueva en vez
    /// de lanzar todo lo que cambió mientras tanto.
    pub fn forget_poll_snapshot(&self, repository: &str) -> Result<bool, QueueError> {
        let removed = self.conn().execute(
            "DELETE FROM poll_snapshots WHERE repository = ?1",
            params![repository.to_ascii_lowercase()],
        )?;
        Ok(removed > 0)
    }
}

#[cfg(test)]
mod tests {
    use crate::{QueueError, Store};

    #[test]
    fn snapshots_are_saved_replaced_and_forgotten_by_repository() -> Result<(), QueueError> {
        let store = Store::open_in_memory()?;
        assert_eq!(store.poll_snapshot("juanmmm21/demo")?, None);

        store.save_poll_snapshot("Juanmmm21/Demo", r#"{"v":1}"#)?;
        store.save_poll_snapshot("juanmmm21/other", r#"{"v":9}"#)?;
        assert_eq!(
            store.poll_snapshot("juanmmm21/demo")?.as_deref(),
            Some(r#"{"v":1}"#)
        );

        store.save_poll_snapshot("juanmmm21/demo", r#"{"v":2}"#)?;
        assert_eq!(
            store.poll_snapshot("JUANMMM21/DEMO")?.as_deref(),
            Some(r#"{"v":2}"#)
        );

        assert!(store.forget_poll_snapshot("juanmmm21/demo")?);
        assert!(!store.forget_poll_snapshot("juanmmm21/demo")?);
        assert_eq!(store.poll_snapshot("juanmmm21/demo")?, None);
        assert_eq!(
            store.poll_snapshot("juanmmm21/other")?.as_deref(),
            Some(r#"{"v":9}"#)
        );
        Ok(())
    }
}

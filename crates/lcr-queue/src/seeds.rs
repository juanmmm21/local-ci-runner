//! Con qué se lanzó cada ejecución del demonio, para repetirla cuando se pide un «Re-run» desde
//! GitHub (ADR 0018). Como las fotos del sondeo, aquí es texto opaco: lo escribe y lo lee el
//! demonio, y este crate no sabe qué hay dentro.

use rusqlite::{OptionalExtension, params};

use crate::error::QueueError;
use crate::model::RunId;
use crate::store::Store;

/// Una semilla guardada, con cuándo se creó su ejecución.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSeed {
    pub run: RunId,
    /// Milisegundos desde la época Unix.
    pub created_at: i64,
    pub seed: String,
}

impl Store {
    /// Guarda (o sustituye) la semilla de una ejecución que ya existe.
    pub fn save_run_seed(&self, run: RunId, seed: &str) -> Result<(), QueueError> {
        self.conn().execute(
            "INSERT INTO run_seeds (run_id, seed) VALUES (?1, ?2)
             ON CONFLICT (run_id) DO UPDATE SET seed = ?2",
            params![run.0, seed],
        )?;
        Ok(())
    }

    pub fn run_seed(&self, run: RunId) -> Result<Option<String>, QueueError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT seed FROM run_seeds WHERE run_id = ?1",
                [run.0],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Las semillas de las ejecuciones de `repository` creadas desde `since_ms` (milisegundos
    /// Unix), de la más vieja a la más nueva: al arrancar, el demonio vuelve a vigilar sus
    /// commits por si alguien pide un «Re-run».
    pub fn run_seeds_since(
        &self,
        repository: &str,
        since_ms: i64,
    ) -> Result<Vec<StoredSeed>, QueueError> {
        let seeds = self
            .conn()
            .prepare(
                "SELECT runs.id, runs.created_at, run_seeds.seed FROM run_seeds JOIN runs ON runs.id = run_seeds.run_id
                 WHERE lower(runs.repository) = ?1 AND runs.created_at >= ?2
                 ORDER BY runs.id",
            )?
            .query_map(
                params![repository.to_ascii_lowercase(), since_ms],
                |row| {
                    Ok(StoredSeed {
                        run: RunId(row.get(0)?),
                        created_at: row.get(1)?,
                        seed: row.get(2)?,
                    })
                },
            )?
            .collect::<Result<_, _>>()?;
        Ok(seeds)
    }
}

#[cfg(test)]
mod tests {
    use crate::{NewRun, QueueError, Store};

    fn new_run(repository: &str) -> NewRun {
        NewRun {
            repository: repository.to_owned(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
            workflow_name: "CI".to_owned(),
            event: "push".to_owned(),
            git_ref: "refs/heads/main".to_owned(),
            sha: "a".repeat(40),
            tied_to_process: true,
        }
    }

    #[test]
    fn seeds_are_kept_per_run_and_listed_by_repository() -> Result<(), QueueError> {
        let store = Store::open_in_memory()?;
        let first = store.create_run(&new_run("juanmmm21/demo"))?;
        let other = store.create_run(&new_run("juanmmm21/other"))?;
        let second = store.create_run(&new_run("Juanmmm21/Demo"))?;
        assert_eq!(store.run_seed(first)?, None);

        store.save_run_seed(first, r#"{"a":1}"#)?;
        store.save_run_seed(other, r#"{"o":1}"#)?;
        store.save_run_seed(second, r#"{"b":1}"#)?;
        store.save_run_seed(first, r#"{"a":2}"#)?;
        assert_eq!(store.run_seed(first)?.as_deref(), Some(r#"{"a":2}"#));

        let listed: Vec<_> = store
            .run_seeds_since("juanmmm21/demo", 0)?
            .into_iter()
            .map(|stored| (stored.run, stored.seed))
            .collect();
        assert_eq!(
            listed,
            vec![
                (first, r#"{"a":2}"#.to_owned()),
                (second, r#"{"b":1}"#.to_owned())
            ]
        );
        assert!(
            store
                .run_seeds_since("juanmmm21/demo", i64::MAX)?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn a_seed_needs_its_run() -> Result<(), QueueError> {
        let store = Store::open_in_memory()?;
        assert!(store.save_run_seed(crate::RunId(99), "{}").is_err());
        Ok(())
    }
}

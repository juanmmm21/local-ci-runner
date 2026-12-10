//! Hasta cuándo ha mirado el demonio cada `cron` de cada workflow (ADR 0027): si el PC estaba
//! apagado a la hora de un `schedule`, al volver se ve que esa hora quedó atrás sin correr.

use rusqlite::params;

use crate::error::QueueError;
use crate::store::Store;

/// Un `cron` de un workflow y el último instante (segundos Unix) ya atendido: las horas que
/// tocaban hasta ahí o se lanzaron o no hacía falta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleMark {
    pub workflow_path: String,
    pub cron: String,
    pub checked_until: u64,
}

impl Store {
    /// Las marcas guardadas de `repository` (sin distinguir mayúsculas), ordenadas.
    pub fn schedule_marks(&self, repository: &str) -> Result<Vec<ScheduleMark>, QueueError> {
        let mut statement = self.conn().prepare(
            "SELECT workflow_path, cron, checked_until FROM schedule_marks
             WHERE repository = ?1 ORDER BY workflow_path, cron",
        )?;
        let rows = statement.query_map(params![repository.to_ascii_lowercase()], |row| {
            let until: i64 = row.get(2)?;
            Ok(ScheduleMark {
                workflow_path: row.get(0)?,
                cron: row.get(1)?,
                checked_until: u64::try_from(until).unwrap_or(0),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Sustituye todas las marcas de `repository` por `marks`, de una vez: los `cron` que ya no
    /// están en sus workflows desaparecen.
    pub fn replace_schedule_marks(
        &self,
        repository: &str,
        marks: &[ScheduleMark],
    ) -> Result<(), QueueError> {
        let repository = repository.to_ascii_lowercase();
        let tx = self.conn().unchecked_transaction()?;
        tx.execute(
            "DELETE FROM schedule_marks WHERE repository = ?1",
            params![repository],
        )?;
        for mark in marks {
            tx.execute(
                "INSERT INTO schedule_marks (repository, workflow_path, cron, checked_until)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    repository,
                    mark.workflow_path,
                    mark.cron,
                    i64::try_from(mark.checked_until).unwrap_or(i64::MAX)
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{QueueError, ScheduleMark, Store};

    fn mark(path: &str, cron: &str, until: u64) -> ScheduleMark {
        ScheduleMark {
            workflow_path: path.to_owned(),
            cron: cron.to_owned(),
            checked_until: until,
        }
    }

    #[test]
    fn marks_are_replaced_per_repository() -> Result<(), QueueError> {
        let store = Store::open_in_memory()?;
        assert!(store.schedule_marks("juanmmm21/portfolio")?.is_empty());

        let deploy = ".github/workflows/deploy.yml";
        store.replace_schedule_marks(
            "Juanmmm21/Portfolio",
            &[
                mark(deploy, "17 5 * * *", 100),
                mark(deploy, "0 0 * * 1", 90),
            ],
        )?;
        store.replace_schedule_marks("juanmmm21/other", &[mark(deploy, "0 * * * *", 7)])?;
        assert_eq!(
            store.schedule_marks("juanmmm21/portfolio")?,
            [
                mark(deploy, "0 0 * * 1", 90),
                mark(deploy, "17 5 * * *", 100)
            ]
        );

        store.replace_schedule_marks("juanmmm21/portfolio", &[mark(deploy, "17 5 * * *", 200)])?;
        assert_eq!(
            store.schedule_marks("JUANMMM21/PORTFOLIO")?,
            [mark(deploy, "17 5 * * *", 200)]
        );
        store.replace_schedule_marks("juanmmm21/portfolio", &[])?;
        assert!(store.schedule_marks("juanmmm21/portfolio")?.is_empty());
        assert_eq!(
            store.schedule_marks("juanmmm21/other")?,
            [mark(deploy, "0 * * * *", 7)]
        );
        Ok(())
    }
}

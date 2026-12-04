//! Contexto `needs` de un job y el estado que ven `success()`, `failure()` y `cancelled()` en su
//! `if:`, a partir de cómo acabaron los jobs de los que depende.

use indexmap::IndexMap;

use crate::expr::{ExprValue, JobStatus};

/// Resultado de un job tal como lo ve `needs.<job>.result`. En un job con matriz es el de todas
/// sus combinaciones juntas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedResult {
    Success,
    Failure,
    Cancelled,
    Skipped,
}

impl NeedResult {
    pub fn as_str(self) -> &'static str {
        match self {
            NeedResult::Success => "success",
            NeedResult::Failure => "failure",
            NeedResult::Cancelled => "cancelled",
            NeedResult::Skipped => "skipped",
        }
    }
}

/// Cómo acabó un job del que se depende.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedOutcome {
    pub result: NeedResult,
    pub outputs: IndexMap<String, String>,
}

/// Lo que un job sabe de los que necesita al arrancar.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Needs {
    /// Solo los de su `needs:` directo, que es lo que enseña el contexto.
    pub direct: IndexMap<String, NeedOutcome>,
    /// Estado de todos los anteriores (también los indirectos) para las funciones de estado.
    pub status: JobStatus,
}

impl Needs {
    /// Junta los resultados de todos los jobs anteriores, directos e indirectos, y si la
    /// ejecución se ha cancelado. Cancelar manda; luego cualquier fallo; un job saltado o
    /// cancelado (por `fail-fast`, por ejemplo) deja a `success()` en falso sin ser un fallo.
    pub fn status_from<'a>(
        all_previous: impl IntoIterator<Item = &'a NeedResult>,
        run_cancelled: bool,
    ) -> JobStatus {
        if run_cancelled {
            return JobStatus::Cancelled;
        }
        let mut status = JobStatus::Success;
        for result in all_previous {
            match result {
                NeedResult::Failure => return JobStatus::Failure,
                NeedResult::Skipped | NeedResult::Cancelled => status = JobStatus::Skipped,
                NeedResult::Success => {}
            }
        }
        status
    }

    /// `needs.<job>.result` y `needs.<job>.outputs.<nombre>`.
    pub fn context(&self) -> ExprValue {
        ExprValue::Object(
            self.direct
                .iter()
                .map(|(job, outcome)| {
                    let outputs = outcome
                        .outputs
                        .iter()
                        .map(|(key, value)| (key.clone(), ExprValue::string(value.clone())))
                        .collect();
                    (
                        job.clone(),
                        ExprValue::Object(IndexMap::from([
                            (
                                "result".to_owned(),
                                ExprValue::string(outcome.result.as_str()),
                            ),
                            ("outputs".to_owned(), ExprValue::Object(outputs)),
                        ])),
                    )
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_puts_cancelled_before_failure_and_failure_before_skipped() {
        use NeedResult::*;
        assert_eq!(Needs::status_from(&[], false), JobStatus::Success);
        assert_eq!(
            Needs::status_from(&[Success, Success], false),
            JobStatus::Success
        );
        assert_eq!(
            Needs::status_from(&[Skipped, Success], false),
            JobStatus::Skipped
        );
        assert_eq!(
            Needs::status_from(&[Cancelled, Success], false),
            JobStatus::Skipped
        );
        assert_eq!(
            Needs::status_from(&[Skipped, Failure], false),
            JobStatus::Failure
        );
        assert_eq!(Needs::status_from(&[Failure], true), JobStatus::Cancelled);
    }

    #[test]
    fn context_has_result_and_outputs_of_direct_needs() {
        let needs = Needs {
            direct: IndexMap::from([(
                "build".to_owned(),
                NeedOutcome {
                    result: NeedResult::Success,
                    outputs: IndexMap::from([("version".to_owned(), "1.2.0".to_owned())]),
                },
            )]),
            status: JobStatus::Success,
        };
        assert_eq!(
            needs.context().to_json(),
            serde_json::json!({
                "build": { "result": "success", "outputs": { "version": "1.2.0" } }
            })
        );
    }
}

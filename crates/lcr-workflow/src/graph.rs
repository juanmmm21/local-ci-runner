//! Orden de los jobs según `needs`.

use indexmap::{IndexMap, IndexSet};
use thiserror::Error;

use crate::model::Workflow;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum GraphError {
    #[error("jobs.{job}.needs: unknown job `{needed}`")]
    UnknownJob { job: String, needed: String },
    #[error("jobs.{0}.needs: a job cannot depend on itself")]
    SelfDependency(String),
    #[error("jobs depend on each other in a cycle: {}", .0.join(" -> "))]
    Cycle(Vec<String>),
}

/// Agrupa los jobs en etapas: cada etapa solo depende de las anteriores, así que sus jobs pueden
/// correr a la vez. Dentro de cada etapa se respeta el orden del YAML, para que el plan sea
/// siempre el mismo.
pub fn job_stages(workflow: &Workflow) -> Result<Vec<Vec<String>>, GraphError> {
    let mut pending: IndexMap<&str, IndexSet<&str>> = IndexMap::new();
    for (id, job) in &workflow.jobs {
        let mut needs = IndexSet::new();
        for needed in &job.needs {
            if needed == id {
                return Err(GraphError::SelfDependency(id.clone()));
            }
            if !workflow.jobs.contains_key(needed) {
                return Err(GraphError::UnknownJob {
                    job: id.clone(),
                    needed: needed.clone(),
                });
            }
            needs.insert(needed.as_str());
        }
        pending.insert(id.as_str(), needs);
    }

    let mut stages = Vec::new();
    let mut done: IndexSet<&str> = IndexSet::new();
    while !pending.is_empty() {
        let ready: Vec<&str> = pending
            .iter()
            .filter(|(_, needs)| needs.iter().all(|needed| done.contains(needed)))
            .map(|(id, _)| *id)
            .collect();
        if ready.is_empty() {
            return Err(GraphError::Cycle(find_cycle(&pending)));
        }
        for id in &ready {
            pending.shift_remove(id);
            done.insert(id);
        }
        stages.push(ready.into_iter().map(str::to_owned).collect());
    }
    Ok(stages)
}

/// Todos los jobs que quedan están en un ciclo o dependen de uno: se sigue la primera dependencia
/// pendiente hasta repetir un job, y lo recorrido desde esa repetición es el ciclo.
fn find_cycle(pending: &IndexMap<&str, IndexSet<&str>>) -> Vec<String> {
    let Some(start) = pending.keys().next() else {
        return Vec::new();
    };
    let mut path: Vec<&str> = vec![start];
    loop {
        let current = path[path.len() - 1];
        let next = pending
            .get(current)
            .and_then(|needs| needs.iter().find(|needed| pending.contains_key(*needed)));
        let Some(next) = next else {
            return path.into_iter().map(str::to_owned).collect();
        };
        if let Some(position) = path.iter().position(|id| id == next) {
            let mut cycle: Vec<String> =
                path[position..].iter().map(|id| (*id).to_owned()).collect();
            cycle.push((*next).to_owned());
            return cycle;
        }
        path.push(next);
    }
}

/// Todos los jobs de los que depende `job`, directa o indirectamente (lo que necesita el contexto
/// `needs` es solo lo directo, pero para saltar jobs tras un fallo hace falta todo).
pub fn transitive_needs(workflow: &Workflow, job: &str) -> IndexSet<String> {
    let mut result = IndexSet::new();
    let mut stack: Vec<&str> = vec![job];
    while let Some(current) = stack.pop() {
        if let Some(definition) = workflow.jobs.get(current) {
            for needed in &definition.needs {
                if result.insert(needed.clone()) {
                    stack.push(needed);
                }
            }
        }
    }
    result
}

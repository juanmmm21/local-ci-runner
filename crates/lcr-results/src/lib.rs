//! Servicio de resultados propio (ADR 0007): lo que `actions/cache`, `Swatinem/rust-cache` y las
//! acciones de artefactos esperan encontrar en `ACTIONS_RESULTS_URL`, servido por `lcr` en la
//! pasarela de Docker. Twirp con JSON para las llamadas y un almacén de blobs compatible con lo
//! que usa el SDK de Azure para subir y bajar el contenido.

mod artifact;
mod blob;
mod cache;
mod error;
mod server;
mod time;
mod token;

pub use artifact::{Artifact, ArtifactStore, DEFAULT_RETENTION_DAYS, NewArtifact, is_zip_mime};
pub use blob::{BlockRef, parse_block_list};
pub use cache::{CacheEntry, CachePrune, CacheStore, FoundEntry, MAX_ENTRY_BYTES, select_entry};
pub use error::ResultsError;
pub use server::{JobAccess, JobGrant, RESULTS_PORTS, ResultsServer};
pub use time::{format_rfc3339, parse_rfc3339};
pub use token::{backend_ids, issue_token};

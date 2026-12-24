//! Query functions on top of `Db::call`'s `&Connection`.
//!
//! Names carry the family: writers lead with a verb (`upsert_*`, `record_*`,
//! `mark_*`), dense per-day readers are `dense_*`, export readers `export_*`.
//!
//! One file per family of queries, all re-exported here, so callers write
//! `queries::name` and never name the file.

mod changes;
mod downloads;
mod events;
mod export;
mod popular;
mod repos;
mod series;
mod settings;
#[cfg(test)]
mod test_support;
mod write;

pub use changes::*;
pub use downloads::*;
pub use events::*;
pub use export::*;
pub use popular::*;
pub use repos::*;
pub use series::*;
pub use settings::*;
pub use write::*;

pub mod bitmap;
pub mod carrier;
mod catalog;
pub mod dupe;
pub mod index;
pub mod interchange;
mod names;
pub mod persistence;
mod records;
pub use bitmap::ChunkedBitmap;
pub use carrier::{
    format_carrier_badge, list_carriers, register_carrier_from_dir, remove_carrier,
    CarrierDocSummary, CarrierKind, CarrierManifest, CarrierStore,
};
pub use dupe::{find_duplicates, DupeGroup, DupeReport, DupeStrategy};
pub use index::{
    CatalogMetadata, FileProperties, FileRecord, Index, IndexBuilder, JournalCheckpoint, RecordKey,
    SearchHit, SearchOptions, SearchResponse,
};

pub mod operations;
pub mod service;

pub mod changes;

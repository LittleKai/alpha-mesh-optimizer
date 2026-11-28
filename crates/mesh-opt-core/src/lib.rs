pub mod analyze;
pub mod glb_writer;
pub mod ingest;
pub mod meshopt_facade;
pub mod pipeline;
pub mod texture;
pub mod types;
pub mod weld;

pub fn core_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

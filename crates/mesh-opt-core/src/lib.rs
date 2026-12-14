pub mod analyze;
pub mod glb_writer;
pub mod ingest;
pub mod ledstudio;
pub mod merge;
pub mod meshopt_facade;
pub mod pipeline;
pub mod texture;
pub mod types;
pub mod video;
pub mod weld;

pub fn core_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

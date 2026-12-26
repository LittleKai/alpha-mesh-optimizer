pub mod analyze;
#[cfg(feature = "bridge")]
pub mod bridge;
pub mod glb_writer;
pub mod ingest;
pub mod instancing;
pub mod ledstudio;
pub mod merge;
pub mod meshopt_facade;
pub mod pipeline;
pub mod protocol;
pub mod quality;
pub mod texture;
pub mod types;
pub mod video;
pub mod weld;
pub mod world_error;

pub fn core_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

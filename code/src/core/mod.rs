//! Application state, image loading, orchestration, worker management
//! (AGENTS.md architecture).

mod app_state;
pub mod collections;
pub mod dng;
pub mod edit_thumb_worker;
pub mod export;
pub mod export_encode;
pub mod export_metadata;
pub mod export_presets;
pub mod fingerprint;
pub mod fs_watch;
pub mod gps;
pub mod import;
pub mod import_history;
pub mod index_worker;
pub mod ir_profiles;
pub mod lens_db;
pub mod library_groups;
pub mod library_index;
pub mod library_query;
pub mod loader;
pub mod map_tiles;
pub mod pipeline_bridge;
pub mod preset_worker;
pub mod presets;
pub mod settings;
pub mod sidecar;
pub mod sidecar_worker;
pub mod stack_worker;
pub mod thumb_worker;
pub mod trash;
mod worker;

pub use app_state::{AppState, LoadStatus, PollOutcome};
pub use worker::{PresetThumbJob, RenderMode, WbSampleSource};

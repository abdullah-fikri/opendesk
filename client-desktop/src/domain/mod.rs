//! Domain layer: the client's data types and rules. Nothing here performs I/O, touches the UI or builds
//! wire messages, so every function is unit-testable.

pub mod bulk;
pub mod capability;
pub mod clip_image;
pub mod desk_id;
pub mod edition;
pub mod file_browser;
pub mod file_channel;
pub mod file_pacing;
pub mod file_route;
pub mod file_squeeze;
pub mod frame_rate;
pub mod history;
pub mod keyboard;
pub mod latency;
pub mod link_quality;
pub mod list_search;
pub mod mcp;
pub mod monitor;
#[cfg(feature = "admin")]
pub mod monitor_wall;
pub mod nack;
pub mod pacing;
pub mod perf_stats;
pub mod performance;
pub mod received_files;
pub mod resolution;
pub mod settings;
pub mod text_focus;
pub mod transfer;
pub mod udp_window;
pub mod whats_new;

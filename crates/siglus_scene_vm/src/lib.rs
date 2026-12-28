//! Siglus BG stage: g00 decoding + Siglus-like resource lookup + wgpu rendering.
//!
//! Code comments are intentionally in English.

pub mod xfile;

#[cfg(feature = "host-storage")]
pub use game_network as storage;

#[cfg(feature = "runtime")]
pub mod app_path;
#[cfg(feature = "g00")]
pub mod platform_time;

#[cfg(feature = "g00")]
pub mod assets;
#[cfg(feature = "runtime")]
pub mod audio;
#[cfg(feature = "runtime")]
pub mod emote;
#[cfg(feature = "runtime")]
pub mod emote_backend;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[cfg(feature = "runtime")]
pub mod emote_key;
#[cfg(feature = "runtime")]
pub mod font_fallback;
#[cfg(feature = "runtime")]
pub mod glyph_atlas;
#[cfg(feature = "runtime")]
pub mod image_manager;
#[cfg(feature = "runtime")]
pub mod layer;
#[cfg(feature = "runtime")]
pub mod mesh3d;
#[cfg(feature = "runtime")]
pub mod movie;
#[cfg(feature = "runtime")]
pub mod original_save;
#[cfg(feature = "runtime")]
pub mod render_math;
#[cfg(feature = "runtime")]
pub mod resource;
#[cfg(feature = "runtime")]
pub mod runtime;
#[cfg(feature = "runtime")]
pub mod text_render;
#[cfg(feature = "runtime")]
pub mod text_layout;
#[cfg(target_arch = "wasm32")]
#[cfg(feature = "runtime")]
pub mod wasm_entry;
#[cfg(target_arch = "wasm32")]
#[cfg(feature = "runtime")]
pub mod wasm_vfs;

#[cfg(feature = "runtime")]
pub mod elm_code;

#[cfg(feature = "runtime")]
pub mod scene_stream;
#[cfg(feature = "runtime")]
pub mod vm;

// Re-export the format-first asset crate so higher layers (VM/app) can share
// parsers/decoders without wiring a second direct dependency.
#[cfg(feature = "g00")]
pub use siglus_assets as formats;

#[cfg(feature = "runtime")]
pub mod render;

#[cfg(feature = "runtime")]
pub mod input;

#[cfg(target_os = "android")]
#[cfg(feature = "runtime")]
pub mod android_host;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
#[cfg(feature = "runtime")]
pub mod desktop_controller;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
#[cfg(feature = "runtime")]
pub mod desktop_messagebox;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
#[cfg(feature = "runtime")]
pub mod desktop_twitter;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
#[cfg(feature = "runtime")]
mod desktop_viewport;
#[cfg(feature = "runtime")]
pub mod host;
#[cfg(target_os = "ios")]
#[cfg(feature = "runtime")]
pub mod ios_host;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
#[cfg(feature = "runtime")]
pub mod pump_host;

#[cfg(feature = "runtime")]
pub mod display_ffi;

#[cfg(feature = "runtime")]
pub use aether_pcm as aether_audio_bridge;
#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "linux",
    target_os = "ios",
    target_os = "android"
))]
#[cfg(feature = "runtime")]
pub mod aether_host;
#[cfg(feature = "g00")]
pub mod jpeg_backend;
#[cfg(feature = "runtime")]
pub mod lang_variant;
#[cfg(feature = "runtime")]
pub(crate) mod perf_flags;
#[cfg(feature = "g00")]
pub(crate) mod perf_trace;

/// Dump per-op counters collected by the env-gated profiler (SIGLUS_OP_PROF).
#[cfg(feature = "runtime")]
pub fn dump_op_counts() {
    crate::runtime::opd::dump_counts();
}

/// Dump per-op timing table (env SIGLUS_OP_PROF).
#[cfg(feature = "runtime")]
pub fn dump_op_timings() {
    crate::runtime::opd::dump_timings();
}

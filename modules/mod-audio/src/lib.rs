pub mod autoeq;
pub mod autoeq_catalog;
pub mod cue;
pub mod metadata;
pub mod signal_path;
pub mod waveform;

use std::path::Path;

pub use autoeq::{parse_autoeq_txt, AutoEqProfile, ParametricBand, ParametricFilterKind};
pub use autoeq_catalog::{
    parse_autoeq_index_md, search_autoeq_entries, AutoEqCatalogCache, AutoEqCatalogEntry,
    AUTOEQ_CACHE_FORMAT_VERSION, AUTOEQ_INDEX_URL, AUTOEQ_MAX_SEARCH_RESULTS,
};
pub use cue::{parse_cue_bytes, parse_cue_file, CueSheet, CueTrack};
pub use metadata::{
    extract_ambient_rgb, find_folder_cover, read_audio_cover_only, read_audio_metadata,
    AudioMetadata, CoverArt, ReplayGainInfo,
};
pub use signal_path::{
    build_signal_path, is_hires_audio, is_lossless_codec, SignalPath, SignalPathInput,
    SignalQualityTier, SignalStage,
};
pub use waveform::{
    compute_waveform, recommended_bins_for_duration, render_waveform_rgba, WaveformBin,
    WaveformCache, WaveformCacheStats, WaveformData, DEFAULT_WAVEFORM_BINS,
};

pub const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "wav", "ogg", "opus", "m4a", "aac", "alac", "aiff", "aif", "ape", "wv", "mpc",
    "wma", "dsf", "dff",
];

pub fn is_audio_extension(ext: &str) -> bool {
    let lower = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    AUDIO_EXTENSIONS.iter().any(|&e| e == lower)
}

pub fn is_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(is_audio_extension)
        .unwrap_or(false)
}

pub fn is_cue_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cue"))
        .unwrap_or(false)
}

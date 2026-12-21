//! Core data models for soundboard clips, filters, updates, and import options.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Default number of waveform peak buckets stored in [`SoundClip::waveform_peaks`].
pub const DEFAULT_WAVEFORM_BUCKETS: usize = 96;

/// Default category assigned to newly imported clips when none is specified.
pub const DEFAULT_CATEGORY: &str = "General";

/// Persistent metadata for a single soundboard clip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundClip {
    pub id: Uuid,
    pub name: String,
    pub file_path: PathBuf,
    pub category: String,
    pub tags: Vec<String>,
    pub volume: f32,
    pub normalize: bool,
    pub normalization_gain: f32,
    pub hotkey: Option<String>,
    pub duration_secs: f32,
    pub waveform_peaks: Vec<f32>,
}

impl Default for SoundClip {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            name: String::new(),
            file_path: PathBuf::new(),
            category: DEFAULT_CATEGORY.to_string(),
            tags: Vec::new(),
            volume: 1.0,
            normalize: true,
            normalization_gain: 1.0,
            hotkey: None,
            duration_secs: 0.0,
            waveform_peaks: Vec::new(),
        }
    }
}

impl SoundClip {
    /// Returns the effective linear playback gain taking both `volume` and `normalize` into account.
    pub fn effective_gain(&self) -> f32 {
        let vol = if self.volume.is_finite() {
            self.volume.max(0.0)
        } else {
            1.0
        };
        if self.normalize {
            let norm = if self.normalization_gain.is_finite() {
                self.normalization_gain.max(0.0)
            } else {
                1.0
            };
            vol * norm
        } else {
            vol
        }
    }
}

/// Filter criteria for searching soundboard clips.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipFilter {
    /// Case-insensitive substring query matched against clip name, category, and tags.
    pub query: Option<String>,
    /// Exact case-insensitive category filter (`None` or `"All"` matches all categories).
    pub category: Option<String>,
    /// Required tags (clip must contain every tag in this list, case-insensitive).
    pub tags: Vec<String>,
}

impl ClipFilter {
    /// Returns `true` if `clip` matches all active filter constraints.
    pub fn matches(&self, clip: &SoundClip) -> bool {
        if let Some(cat) = self
            .category
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            && !cat.eq_ignore_ascii_case("all")
            && !clip.category.trim().eq_ignore_ascii_case(cat)
        {
            return false;
        }

        for req_tag in &self.tags {
            let req = req_tag.trim();
            if req.is_empty() {
                continue;
            }
            let has_tag = clip.tags.iter().any(|t| t.trim().eq_ignore_ascii_case(req));
            if !has_tag {
                return false;
            }
        }

        if let Some(q) = self
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let q_lower = q.to_lowercase();
            let in_name = clip.name.to_lowercase().contains(&q_lower);
            let in_cat = clip.category.to_lowercase().contains(&q_lower);
            let in_tags = clip
                .tags
                .iter()
                .any(|t| t.to_lowercase().contains(&q_lower));
            if !(in_name || in_cat || in_tags) {
                return false;
            }
        }

        true
    }
}

/// Patch object for updating editable clip metadata.
///
/// Fields set to `None` are left unchanged. For `hotkey`, `None` leaves the hotkey unchanged,
/// `Some(None)` clears the hotkey, and `Some(Some(binding))` sets a new hotkey binding.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClipUpdate {
    pub name: Option<String>,
    pub category: Option<String>,
    pub tags: Option<Vec<String>>,
    pub volume: Option<f32>,
    pub normalize: Option<bool>,
    pub hotkey: Option<Option<String>>,
}

/// How local audio files are stored when imported into [`crate::LocalLibraryProvider`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImportMode {
    /// Copy the audio file into the managed local clips directory with collision-safe naming.
    #[default]
    CopyToLibrary,
    /// Reference the audio file at its current path without copying it.
    ReferenceInPlace,
}

/// Options controlling how a local audio file is imported into the library.
#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// Optional display name. Defaults to the source file stem if `None` or blank.
    pub name: Option<String>,
    /// Clip category. Defaults to `"General"`.
    pub category: String,
    /// Initial tags attached to the clip.
    pub tags: Vec<String>,
    /// Initial playback volume multiplier (default `1.0`).
    pub volume: f32,
    /// Whether loudness normalization is enabled by default (`true`).
    pub normalize: bool,
    /// Optional global hotkey string (e.g. `"ctrl+alt+Digit1"`).
    pub hotkey: Option<String>,
    /// Whether to copy the file into the managed clips directory or reference it in place.
    pub mode: ImportMode,
    /// Number of waveform peak buckets to precompute (default [`DEFAULT_WAVEFORM_BUCKETS`]).
    pub waveform_buckets: usize,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            name: None,
            category: DEFAULT_CATEGORY.to_string(),
            tags: Vec::new(),
            volume: 1.0,
            normalize: true,
            hotkey: None,
            mode: ImportMode::CopyToLibrary,
            waveform_buckets: DEFAULT_WAVEFORM_BUCKETS,
        }
    }
}

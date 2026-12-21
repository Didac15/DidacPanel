//! Extensible [`SoundProvider`] trait and local disk-backed [`LocalLibraryProvider`].

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::{AppPaths, atomic_write};
use crate::decoder::{DecodedClip, decode_audio_file};
use crate::error::{LibraryError, Result};
use crate::model::{
    ClipFilter, ClipUpdate, DEFAULT_CATEGORY, DEFAULT_WAVEFORM_BUCKETS, ImportMode, ImportOptions,
    SoundClip,
};
use crate::waveform::compute_waveform_peaks;

const LIBRARY_SCHEMA_VERSION: u32 = 1;

/// Extensible abstraction over a soundboard clip catalog and audio loader.
///
/// Implemented by [`LocalLibraryProvider`] for 100% offline local libraries, and designed so
/// future remote/cloud providers can be added without modifying the UI or DSP engine.
pub trait SoundProvider: Send + Sync {
    /// Stable identifier for this provider (e.g., `"local"`).
    fn provider_id(&self) -> &str;

    /// Human-readable display name for UI source selectors.
    fn display_name(&self) -> &str;

    /// Whether this provider supports mutating clips (import, update, remove).
    fn is_mutable(&self) -> bool {
        true
    }

    /// List all clips in the provider.
    fn list_clips(&self) -> Result<Vec<SoundClip>>;

    /// Search and filter clips by text query, category, and/or tags.
    fn search_clips(&self, filter: &ClipFilter) -> Result<Vec<SoundClip>>;

    /// Fetch a single clip's metadata by ID.
    fn get_clip(&self, id: Uuid) -> Result<Option<SoundClip>>;

    /// Import a local audio file, decoding and analyzing it into a new [`SoundClip`].
    fn import_file(&mut self, source_path: &Path, options: ImportOptions) -> Result<SoundClip>;

    /// Update editable metadata on an existing clip.
    fn update_clip(&mut self, id: Uuid, update: ClipUpdate) -> Result<SoundClip>;

    /// Remove a clip from the library, returning the removed clip metadata.
    fn remove_clip(&mut self, id: Uuid) -> Result<SoundClip>;

    /// List all distinct categories currently present in the library (sorted).
    fn list_categories(&self) -> Result<Vec<String>>;

    /// List all distinct tags currently present in the library (sorted).
    fn list_tags(&self) -> Result<Vec<String>>;

    /// Load (or retrieve from in-memory cache) the decoded 48 kHz mono audio for a clip.
    fn load_audio(&mut self, id: Uuid) -> Result<Arc<DecodedClip>>;
}

#[derive(Debug, Serialize, Deserialize)]
struct LibraryManifest {
    version: u32,
    clips: Vec<SoundClip>,
}

/// Offline local soundboard library backed by `library.json` and a managed `clips/` directory.
#[derive(Debug)]
pub struct LocalLibraryProvider {
    paths: AppPaths,
    clips: Vec<SoundClip>,
    audio_cache: HashMap<Uuid, Arc<DecodedClip>>,
    delete_managed_files_on_remove: bool,
}

impl LocalLibraryProvider {
    /// Open (or initialize) the local library in the platform's default application directories.
    pub fn open_default() -> Result<Self> {
        let paths = AppPaths::resolve_default()?;
        Self::open(paths)
    }

    /// Open (or initialize) an isolated local library rooted at `root`.
    ///
    /// Useful for automated tests or portable installations so user AppData is never touched.
    pub fn open_in_dir(root: impl Into<PathBuf>) -> Result<Self> {
        Self::open(AppPaths::from_root(root))
    }

    /// Open (or initialize) the local library using explicit [`AppPaths`].
    pub fn open(paths: AppPaths) -> Result<Self> {
        paths.ensure_dirs()?;
        let clips = load_manifest(&paths)?;
        Ok(Self {
            paths,
            clips,
            audio_cache: HashMap::new(),
            delete_managed_files_on_remove: true,
        })
    }

    /// Configure whether removing a clip also deletes its copied file inside `clips_dir`.
    /// External files imported with [`ImportMode::ReferenceInPlace`] are never deleted.
    pub fn set_delete_managed_files_on_remove(&mut self, enabled: bool) {
        self.delete_managed_files_on_remove = enabled;
    }

    /// Returns the resolved directory layout for this library.
    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    /// Persist `library.json` atomically to disk.
    pub fn save(&self) -> Result<()> {
        self.paths.ensure_dirs()?;
        let manifest = LibraryManifest {
            version: LIBRARY_SCHEMA_VERSION,
            clips: self.clips.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&manifest)?;
        atomic_write(&self.paths.library_file, &bytes)
    }

    /// Reload `library.json` from disk, evicting cached audio for clips that no longer exist.
    pub fn reload(&mut self) -> Result<()> {
        let clips = load_manifest(&self.paths)?;
        let valid_ids: BTreeSet<Uuid> = clips.iter().map(|c| c.id).collect();
        self.audio_cache.retain(|id, _| valid_ids.contains(id));
        self.clips = clips;
        Ok(())
    }

    /// Non-mutating cache lookup for a clip's decoded audio.
    pub fn cached_audio(&self, id: Uuid) -> Option<Arc<DecodedClip>> {
        self.audio_cache.get(&id).cloned()
    }

    /// Preload a clip's decoded audio into the in-memory cache.
    pub fn preload_audio(&mut self, id: Uuid) -> Result<Arc<DecodedClip>> {
        self.load_audio(id)
    }

    /// Evict all cached decoded audio buffers from memory (metadata remains intact).
    pub fn clear_audio_cache(&mut self) {
        self.audio_cache.clear();
    }

    /// Resolve a clip's `file_path` to an absolute path on disk.
    pub fn resolve_clip_path(&self, clip: &SoundClip) -> PathBuf {
        if clip.file_path.is_absolute() {
            clip.file_path.clone()
        } else {
            self.paths.data_dir.join(&clip.file_path)
        }
    }

    fn is_inside_clips_dir(&self, path: &Path) -> bool {
        let Ok(canon_clips) = fs::canonicalize(&self.paths.clips_dir) else {
            return path.starts_with(&self.paths.clips_dir);
        };
        match fs::canonicalize(path) {
            Ok(canon_path) => canon_path.starts_with(&canon_clips),
            Err(_) => path.starts_with(&self.paths.clips_dir),
        }
    }
}

impl SoundProvider for LocalLibraryProvider {
    fn provider_id(&self) -> &str {
        "local"
    }

    fn display_name(&self) -> &str {
        "Local Library"
    }

    fn list_clips(&self) -> Result<Vec<SoundClip>> {
        Ok(self.clips.clone())
    }

    fn search_clips(&self, filter: &ClipFilter) -> Result<Vec<SoundClip>> {
        Ok(self
            .clips
            .iter()
            .filter(|clip| filter.matches(clip))
            .cloned()
            .collect())
    }

    fn get_clip(&self, id: Uuid) -> Result<Option<SoundClip>> {
        Ok(self.clips.iter().find(|c| c.id == id).cloned())
    }

    fn import_file(&mut self, source_path: &Path, options: ImportOptions) -> Result<SoundClip> {
        if !source_path.is_file() {
            return Err(LibraryError::InvalidPath(source_path.to_path_buf()));
        }

        self.paths.ensure_dirs()?;

        let (stored_path, copied) = match options.mode {
            ImportMode::CopyToLibrary => {
                let dest = copy_with_collision_safe_name(source_path, &self.paths.clips_dir)?;
                (dest, true)
            }
            ImportMode::ReferenceInPlace => {
                let abs =
                    fs::canonicalize(source_path).unwrap_or_else(|_| source_path.to_path_buf());
                (abs, false)
            }
        };

        let decoded = match decode_audio_file(&stored_path) {
            Ok(clip) => clip,
            Err(err) => {
                if copied {
                    let _ = fs::remove_file(&stored_path);
                }
                return Err(err);
            }
        };

        let default_name = source_path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Untitled Clip")
            .to_string();

        let name = options
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or(default_name);

        let category = normalize_category(&options.category);
        let tags = normalize_tags(options.tags);
        let volume = sanitize_volume(options.volume);
        let hotkey = options
            .hotkey
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty());

        let buckets = if options.waveform_buckets == 0 {
            DEFAULT_WAVEFORM_BUCKETS
        } else {
            options.waveform_buckets
        };
        let waveform_peaks = compute_waveform_peaks(&decoded.samples, buckets);

        let clip = SoundClip {
            id: Uuid::new_v4(),
            name,
            file_path: stored_path,
            category,
            tags,
            volume,
            normalize: options.normalize,
            normalization_gain: decoded.normalization_gain,
            hotkey,
            duration_secs: decoded.duration_secs,
            waveform_peaks,
        };

        self.clips.push(clip.clone());
        self.audio_cache.insert(clip.id, Arc::new(decoded));

        if let Err(err) = self.save() {
            // Roll back in-memory state if persistence fails.
            self.clips.pop();
            self.audio_cache.remove(&clip.id);
            if copied {
                let _ = fs::remove_file(&clip.file_path);
            }
            return Err(err);
        }

        Ok(clip)
    }

    fn update_clip(&mut self, id: Uuid, update: ClipUpdate) -> Result<SoundClip> {
        let idx = self
            .clips
            .iter()
            .position(|c| c.id == id)
            .ok_or(LibraryError::ClipNotFound(id))?;

        let previous = self.clips[idx].clone();
        let clip = &mut self.clips[idx];

        if let Some(name) = update.name {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                clip.name = trimmed.to_string();
            }
        }
        if let Some(category) = update.category {
            clip.category = normalize_category(&category);
        }
        if let Some(tags) = update.tags {
            clip.tags = normalize_tags(tags);
        }
        if let Some(volume) = update.volume {
            clip.volume = sanitize_volume(volume);
        }
        if let Some(normalize) = update.normalize {
            clip.normalize = normalize;
        }
        if let Some(hotkey) = update.hotkey {
            clip.hotkey = hotkey
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty());
        }

        let updated = clip.clone();
        if let Err(err) = self.save() {
            self.clips[idx] = previous;
            return Err(err);
        }

        Ok(updated)
    }

    fn remove_clip(&mut self, id: Uuid) -> Result<SoundClip> {
        let idx = self
            .clips
            .iter()
            .position(|c| c.id == id)
            .ok_or(LibraryError::ClipNotFound(id))?;

        let removed = self.clips.remove(idx);
        let removed_cache = self.audio_cache.remove(&id);

        if let Err(err) = self.save() {
            self.clips.insert(idx, removed);
            if let Some(cached) = removed_cache {
                self.audio_cache.insert(id, cached);
            }
            return Err(err);
        }

        if self.delete_managed_files_on_remove {
            let target = self.resolve_clip_path(&removed);
            let still_referenced = self
                .clips
                .iter()
                .any(|other| self.resolve_clip_path(other) == target);

            if !still_referenced
                && self.is_inside_clips_dir(&target)
                && target.is_file()
                && let Err(err) = fs::remove_file(&target)
            {
                tracing::warn!(
                    "failed to remove managed clip file {}: {err}",
                    target.display()
                );
            }
        }

        Ok(removed)
    }

    fn list_categories(&self) -> Result<Vec<String>> {
        let mut categories = BTreeSet::new();
        for clip in &self.clips {
            let trimmed = clip.category.trim();
            if !trimmed.is_empty() {
                categories.insert(trimmed.to_string());
            }
        }
        Ok(categories.into_iter().collect())
    }

    fn list_tags(&self) -> Result<Vec<String>> {
        let mut tags = BTreeSet::new();
        for clip in &self.clips {
            for tag in &clip.tags {
                let trimmed = tag.trim();
                if !trimmed.is_empty() {
                    tags.insert(trimmed.to_string());
                }
            }
        }
        Ok(tags.into_iter().collect())
    }

    fn load_audio(&mut self, id: Uuid) -> Result<Arc<DecodedClip>> {
        if let Some(cached) = self.audio_cache.get(&id) {
            return Ok(Arc::clone(cached));
        }

        let clip = self
            .clips
            .iter()
            .find(|c| c.id == id)
            .ok_or(LibraryError::ClipNotFound(id))?;

        let path = self.resolve_clip_path(clip);
        let decoded = Arc::new(decode_audio_file(&path)?);
        self.audio_cache.insert(id, Arc::clone(&decoded));
        Ok(decoded)
    }
}

fn load_manifest(paths: &AppPaths) -> Result<Vec<SoundClip>> {
    if !paths.library_file.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&paths.library_file)?;
    let manifest: LibraryManifest = serde_json::from_str(&raw)?;
    Ok(manifest.clips)
}

fn normalize_category(category: &str) -> String {
    let trimmed = category.trim();
    if trimmed.is_empty() {
        DEFAULT_CATEGORY.to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    let mut seen_lower = BTreeSet::new();
    let mut cleaned = Vec::new();
    for tag in tags {
        let trimmed = tag.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if seen_lower.insert(lower) {
            cleaned.push(trimmed.to_string());
        }
    }
    cleaned
}

fn sanitize_volume(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(0.0, 4.0)
    } else {
        1.0
    }
}

fn sanitize_file_stem(stem: &str) -> String {
    let mut out = String::with_capacity(stem.len());
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else if ch.is_whitespace() {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "clip".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

/// Copy `source_path` into `clips_dir` using atomic `create_new(true)` collision-safe naming.
fn copy_with_collision_safe_name(source_path: &Path, clips_dir: &Path) -> Result<PathBuf> {
    let raw_stem = source_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let stem = sanitize_file_stem(raw_stem);
    let ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| !e.is_empty());

    let mut source_file = fs::File::open(source_path)?;

    for attempt in 0..10_000_u32 {
        let candidate_name = match (attempt, &ext) {
            (0, Some(e)) => format!("{stem}.{e}"),
            (0, None) => stem.clone(),
            (n, Some(e)) => format!("{stem}_{n}.{e}"),
            (n, None) => format!("{stem}_{n}"),
        };
        let dest_path = clips_dir.join(candidate_name);

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest_path)
        {
            Ok(mut dest_file) => {
                if let Err(err) = io::copy(&mut source_file, &mut dest_file) {
                    let _ = fs::remove_file(&dest_path);
                    return Err(LibraryError::Io(err));
                }
                dest_file.sync_all()?;
                return Ok(dest_path);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(LibraryError::Io(err)),
        }
    }

    // Fallback with UUID suffix if 10,000 collisions occurred.
    let fallback_name = match &ext {
        Some(e) => format!("{stem}_{}.{e}", Uuid::new_v4()),
        None => format!("{stem}_{}", Uuid::new_v4()),
    };
    let dest_path = clips_dir.join(fallback_name);
    let mut dest_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dest_path)?;
    if let Err(err) = io::copy(&mut source_file, &mut dest_file) {
        let _ = fs::remove_file(&dest_path);
        return Err(LibraryError::Io(err));
    }
    dest_file.sync_all()?;
    Ok(dest_path)
}

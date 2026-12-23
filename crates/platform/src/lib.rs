//! Strictly OS-isolated platform abstraction layer for audio I/O, device hotplug
//! notifications, and global hotkeys.
//!
//! # Stream Sample Format & Channel Contract
//!
//! All [`AudioBackend`] streams exchange normalized `f32` PCM samples in `[-1.0, 1.0]`
//! through lock-free [`rtrb`] ring buffers:
//!
//! - **Sample Rate**: Streams request [`StreamConfig::target_sample_rate`] (default `48_000` Hz)
//!   with OS shared-mode format conversion enabled where available. The actual negotiated sample
//!   rate is exposed live via [`StreamHandle::sample_rate`], which callers (`dsp-core`) can feed
//!   into an adaptive resampler if a driver declines conversion and falls back to its native rate.
//! - **Channels**: By default ([`StreamConfig::channels`] `== 1`), capture and loopback streams
//!   downmix the endpoint's native channel count (mono, stereo, 5.1, 7.1, etc.) to **mono `f32`**
//!   before pushing into `rtrb::Producer<f32>`, and render streams duplicate **mono `f32`** from
//!   `rtrb::Consumer<f32>` across all channels of the target output device (e.g., stereo VB-Cable
//!   or speakers). If `config.channels > 1`, interleaved `f32` frames matching
//!   [`StreamHandle::channels`] are produced/consumed instead.
//! - **Loopback Silence Continuity**: System loopback capture pushes exact silence (`0.0_f32`)
//!   when no application is playing audio so downstream AEC3 and instant-replay clocks never stall.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "linux")]
pub mod linux;

// Compile-verify the Linux stub under `cargo test` on non-Linux hosts so it never rots.
#[cfg(all(test, not(target_os = "linux")))]
#[path = "linux.rs"]
mod linux_stub_verify;

/// Errors returned by platform audio and global hotkey backends.
#[derive(Debug, Error)]
pub enum PlatformError {
    /// Operation is not implemented on the current operating system.
    #[error("unsupported platform: {0}")]
    UnsupportedPlatform(&'static str),

    /// Failed to initialize an OS subsystem (e.g. COM, WASAPI, Win32 window/thread).
    #[error("platform initialization failed: {0}")]
    InitializationFailed(String),

    /// Requested audio endpoint was not found or is no longer active.
    #[error("audio device not found: {0}")]
    DeviceNotFound(String),

    /// No active audio devices are available for the requested direction.
    #[error("no active {0:?} audio devices available")]
    NoAudioDevices(AudioDeviceDirection),

    /// Failed to open, configure, or start an audio stream.
    #[error("audio stream error: {0}")]
    StreamFailed(String),

    /// Hotkey binding string could not be parsed or is unsupported.
    #[error("invalid hotkey binding: {0}")]
    InvalidHotkey(String),

    /// Failed to register or unregister a global hotkey with the OS.
    #[error("hotkey registration failed: {0}")]
    HotkeyRegistrationFailed(String),

    /// Generic backend failure.
    #[error("platform backend error: {0}")]
    Backend(String),
}

/// Direction of an audio endpoint or stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioDeviceDirection {
    /// Physical or virtual audio input (microphone).
    Capture,
    /// Audio output (speakers, headphones, virtual cable input endpoint).
    Render,
    /// System loopback capture tapped from a render endpoint.
    Loopback,
}

/// Metadata describing an active OS audio endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    /// Stable OS endpoint identifier (WASAPI endpoint ID on Windows, PipeWire node name on Linux).
    pub id: String,
    /// Human-readable friendly device name.
    pub name: String,
    /// Endpoint direction (`Capture` or `Render`).
    pub direction: AudioDeviceDirection,
    /// Whether this device is currently the OS default endpoint for its direction.
    pub is_default: bool,
    /// Whether this device is recognized as a VB-Cable / virtual audio cable endpoint.
    pub is_virtual_cable: bool,
    /// Endpoint mix-format sample rate in Hz.
    pub sample_rate: u32,
    /// Endpoint mix-format channel count.
    pub channels: u16,
}

/// Snapshot of currently active OS audio endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInventory {
    /// Active capture (microphone) endpoints.
    pub capture_devices: Vec<AudioDeviceInfo>,
    /// Active render (speaker / virtual cable input) endpoints.
    pub render_devices: Vec<AudioDeviceInfo>,
    /// Automatically detected VB-Cable render endpoint (`"CABLE Input (VB-Audio Virtual Cable)"`
    /// or variant) suitable as the virtual microphone output sink.
    pub detected_vb_cable: Option<AudioDeviceInfo>,
}

impl DeviceInventory {
    /// Returns the default capture device, if any.
    pub fn default_capture(&self) -> Option<&AudioDeviceInfo> {
        self.capture_devices.iter().find(|d| d.is_default)
    }

    /// Returns the default render device, if any.
    pub fn default_render(&self) -> Option<&AudioDeviceInfo> {
        self.render_devices.iter().find(|d| d.is_default)
    }
}

/// Returns `true` if `name` matches a known VB-Audio Virtual Cable endpoint name.
///
/// Recognizes standard `"CABLE Input (VB-Audio Virtual Cable)"`, `"CABLE Output (VB-Audio Virtual Cable)"`,
/// VB-Cable A/B/C/D variants, `"CABLE In 16ch (VB-Audio Virtual Cable)"`, `"VB-Audio Hi-Fi Cable"`,
/// and `"VB-Cable"` / `"VBCable"` naming without false-matching unrelated USB or headset cables.
pub fn is_vb_cable_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("vb-audio virtual cable")
        || lower.contains("vb-audio cable")
        || lower.contains("vb-audio hi-fi cable")
        || lower.contains("vb-cable")
        || lower.contains("vbcable")
        || (lower.contains("vb-audio") && lower.contains("cable"))
}

/// Selects the preferred VB-Cable render endpoint from a slice of render devices.
pub fn select_vb_cable_render_device(
    render_devices: &[AudioDeviceInfo],
) -> Option<AudioDeviceInfo> {
    // Prefer the primary "CABLE Input" render endpoint when multiple VB-Cable variants exist.
    if let Some(primary) = render_devices
        .iter()
        .find(|dev| dev.is_virtual_cable && dev.name.to_ascii_lowercase().contains("cable input"))
    {
        return Some(primary.clone());
    }
    render_devices
        .iter()
        .find(|dev| dev.is_virtual_cable)
        .cloned()
}

/// Configuration for opening an audio capture, loopback, or render stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamConfig {
    /// Specific OS device ID, or `None` to track the system default device for that direction.
    pub device_id: Option<String>,
    /// Desired sample rate in Hz (default `48_000`).
    pub target_sample_rate: u32,
    /// Number of channels exchanged over the `rtrb` ring buffer (default `1` = mono `f32`).
    pub channels: u16,
    /// Desired buffer duration in milliseconds (default `10`).
    pub buffer_ms: u32,
    /// When `device_id` is `Some(_)`, whether recovery should fall back to the system default
    /// device if the requested device remains unavailable. Set `false` for dedicated virtual
    /// microphone render streams (VB-Cable) to avoid accidentally routing mic audio to speakers.
    pub fallback_to_default: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            device_id: None,
            target_sample_rate: 48_000,
            channels: 1,
            buffer_ms: 10,
            fallback_to_default: true,
        }
    }
}

/// Runtime lifecycle state of an active [`StreamHandle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum StreamStatus {
    /// Stream is actively transferring audio frames.
    Running = 0,
    /// Stream encountered a device change or error and is attempting automatic recovery.
    Recovering = 1,
    /// Stream has been cleanly stopped.
    Stopped = 2,
    /// Stream encountered an unrecoverable error.
    Error = 3,
}

impl StreamStatus {
    fn from_u8(val: u8) -> Self {
        match val {
            0 => Self::Running,
            1 => Self::Recovering,
            2 => Self::Stopped,
            _ => Self::Error,
        }
    }
}

/// Asynchronous device hotplug and stream recovery notifications emitted by [`AudioBackend`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlatformEvent {
    /// An audio endpoint became active or was added (endpoint ID).
    DeviceAdded(String),
    /// An audio endpoint was removed, unplugged, or disabled (endpoint ID).
    DeviceRemoved(String),
    /// The OS default endpoint changed for the given direction.
    DefaultDeviceChanged {
        direction: AudioDeviceDirection,
        device_id: Option<String>,
    },
    /// A stream recovered from disconnect, default-device change, or sleep/resume.
    StreamRecovered {
        direction: AudioDeviceDirection,
        sample_rate: u32,
        channels: u16,
    },
    /// A stream reported an error (may enter automatic recovery afterwards).
    StreamError(String),
}

/// Shared atomic telemetry updated by a running platform audio stream.
#[derive(Debug, Clone)]
pub(crate) struct StreamSharedState {
    pub(crate) sample_rate: Arc<AtomicU32>,
    pub(crate) status: Arc<AtomicU8>,
    pub(crate) stop_flag: Arc<AtomicBool>,
}

impl StreamSharedState {
    pub(crate) fn new(initial_sample_rate: u32) -> Self {
        Self {
            sample_rate: Arc::new(AtomicU32::new(initial_sample_rate)),
            status: Arc::new(AtomicU8::new(StreamStatus::Running as u8)),
            stop_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn set_status(&self, status: StreamStatus) {
        self.status.store(status as u8, Ordering::Release);
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn set_sample_rate(&self, sample_rate: u32) {
        self.sample_rate.store(sample_rate, Ordering::Release);
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn should_stop(&self) -> bool {
        self.stop_flag.load(Ordering::Relaxed)
    }
}

/// Handle owning a running OS audio stream thread.
///
/// Dropping the handle signals the audio thread to stop cleanly and joins it.
#[derive(Debug)]
pub struct StreamHandle {
    direction: AudioDeviceDirection,
    device_id: String,
    device_name: String,
    channels: u16,
    device_channels: u16,
    shared: StreamSharedState,
    join_handle: Option<JoinHandle<()>>,
}

impl StreamHandle {
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn new(
        direction: AudioDeviceDirection,
        device_id: String,
        device_name: String,
        channels: u16,
        device_channels: u16,
        shared: StreamSharedState,
        join_handle: JoinHandle<()>,
    ) -> Self {
        Self {
            direction,
            device_id,
            device_name,
            channels,
            device_channels,
            shared,
            join_handle: Some(join_handle),
        }
    }

    /// Direction of this audio stream.
    pub fn direction(&self) -> AudioDeviceDirection {
        self.direction
    }

    /// Actual negotiated sample rate (in Hz) of the samples flowing through the `rtrb` ring buffer.
    ///
    /// Updated atomically if the stream recovers on a new device with a different sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.shared.sample_rate.load(Ordering::Acquire)
    }

    /// Channel count of the samples flowing through the `rtrb` ring buffer (`1` = mono `f32`).
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Native hardware / mix-format channel count of the underlying OS endpoint.
    pub fn device_channels(&self) -> u16 {
        self.device_channels
    }

    /// Endpoint ID initially opened by this stream.
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Friendly name of the endpoint initially opened by this stream.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Current runtime status of the stream.
    pub fn status(&self) -> StreamStatus {
        StreamStatus::from_u8(self.shared.status.load(Ordering::Acquire))
    }

    /// Returns `true` if the stream is currently [`StreamStatus::Running`].
    pub fn is_running(&self) -> bool {
        self.status() == StreamStatus::Running
    }

    /// Signals the audio thread to stop cleanly and waits for it to exit.
    pub fn stop(&mut self) {
        self.shared.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
        self.shared
            .status
            .store(StreamStatus::Stopped as u8, Ordering::Release);
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// OS-agnostic interface for audio endpoint enumeration, real-time streaming, and hotplug events.
pub trait AudioBackend: Send + Sync {
    /// Enumerates all active capture and render audio endpoints and detects VB-Cable.
    fn enumerate_devices(&self) -> Result<DeviceInventory, PlatformError>;

    /// Starts a microphone capture stream pushing `f32` PCM into `producer`.
    fn start_capture_stream(
        &self,
        config: StreamConfig,
        producer: rtrb::Producer<f32>,
    ) -> Result<StreamHandle, PlatformError>;

    /// Starts a system speaker loopback capture stream pushing `f32` PCM into `producer`.
    ///
    /// Automatically pushes silence when the render endpoint is idle so downstream DSP never stalls.
    fn start_loopback_stream(
        &self,
        config: StreamConfig,
        producer: rtrb::Producer<f32>,
    ) -> Result<StreamHandle, PlatformError>;

    /// Starts a playback/render stream pulling `f32` PCM from `consumer`.
    fn start_render_stream(
        &self,
        config: StreamConfig,
        consumer: rtrb::Consumer<f32>,
    ) -> Result<StreamHandle, PlatformError>;

    /// Drains all pending hotplug and stream recovery events without blocking.
    fn poll_events(&self) -> Vec<PlatformEvent>;
}

/// Logical application actions that can be bound to OS-wide global hotkeys.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HotkeyAction {
    /// Trigger playback of the soundboard clip with the given clip ID.
    PlayClip(String),
    /// Immediately stop all currently playing soundboard clips.
    StopAll,
    /// Freeze and save the 30-second instant replay buffer.
    SaveInstantReplay,
    /// Toggle microphone quick-mute.
    ToggleMute,
}

/// OS-agnostic interface for registering and polling system-wide global hotkeys.
pub trait HotkeyBackend: Send {
    /// Registers `binding` (e.g., `"Ctrl+Alt+1"`, `"Shift+F9"`) for `action`.
    ///
    /// Re-registering an existing `action` cleanly replaces its previous binding.
    fn register(&mut self, binding: &str, action: HotkeyAction) -> Result<(), PlatformError>;

    /// Unregisters any binding currently associated with `action`.
    fn unregister_action(&mut self, action: &HotkeyAction) -> Result<(), PlatformError>;

    /// Unregisters all hotkeys managed by this backend.
    fn clear(&mut self);

    /// Drains all triggered hotkey actions since the last poll without blocking.
    fn poll_events(&self) -> Vec<HotkeyAction>;

    /// Validates and canonicalizes a hotkey binding string (e.g., `"ctrl + alt + 1"` -> `"Ctrl+Alt+1"`).
    fn parse_binding(binding: &str) -> Result<String, PlatformError>
    where
        Self: Sized;
}

/// Validates and canonicalizes a hotkey binding string into a portable representation
/// accepted by OS hotkey backends (e.g., `"ctrl + shift + 1"` -> `"Ctrl+Shift+1"`).
///
/// Format rules:
/// - `+`-separated tokens; modifiers must precede the single main key.
/// - Supported modifiers: `Ctrl`/`Control`, `Alt`/`Option`, `Shift`, `Super`/`Win`/`Meta`/`Cmd`.
/// - Supported keys: `A`-`Z` (`KeyA`-`KeyZ`), `0`-`9` (`Digit0`-`Digit9`), `F1`-`F24`,
///   `Numpad0`-`Numpad9` (`Num0`-`Num9`), numpad operators, navigation/editing keys,
///   punctuation keys, and standard media/volume keys.
pub fn parse_hotkey_binding(binding: &str) -> Result<String, PlatformError> {
    let trimmed = binding.trim();
    if trimmed.is_empty() {
        return Err(PlatformError::InvalidHotkey(
            "hotkey binding cannot be empty".to_string(),
        ));
    }

    let mut has_ctrl = false;
    let mut has_alt = false;
    let mut has_shift = false;
    let mut has_super = false;
    let mut main_key: Option<&'static str> = None;

    for raw in trimmed.split('+') {
        let token = raw.trim();
        if token.is_empty() {
            return Err(PlatformError::InvalidHotkey(format!(
                "empty token in hotkey binding \"{binding}\""
            )));
        }

        if main_key.is_some() {
            return Err(PlatformError::InvalidHotkey(format!(
                "invalid hotkey order or extra key in \"{binding}\": modifiers must come before a single main key"
            )));
        }

        let upper = token.to_ascii_uppercase();
        match upper.as_str() {
            "CTRL" | "CONTROL" | "CMDORCTRL" | "COMMANDORCONTROL" | "COMMANDORCTRL"
            | "CMDORCONTROL" => has_ctrl = true,
            "ALT" | "OPTION" => has_alt = true,
            "SHIFT" => has_shift = true,
            "SUPER" | "WIN" | "META" | "CMD" | "COMMAND" => has_super = true,
            _ => {
                let canonical = canonicalize_key_token(&upper).ok_or_else(|| {
                    PlatformError::InvalidHotkey(format!(
                        "unsupported key \"{token}\" in hotkey binding \"{binding}\""
                    ))
                })?;
                main_key = Some(canonical);
            }
        }
    }

    let Some(key) = main_key else {
        return Err(PlatformError::InvalidHotkey(format!(
            "hotkey binding \"{binding}\" must include a non-modifier main key"
        )));
    };

    let mut parts = Vec::with_capacity(5);
    if has_ctrl {
        parts.push("Ctrl");
    }
    if has_alt {
        parts.push("Alt");
    }
    if has_shift {
        parts.push("Shift");
    }
    if has_super {
        parts.push("Super");
    }
    parts.push(key);
    Ok(parts.join("+"))
}

fn canonicalize_key_token(upper: &str) -> Option<&'static str> {
    Some(match upper {
        "A" | "KEYA" => "A",
        "B" | "KEYB" => "B",
        "C" | "KEYC" => "C",
        "D" | "KEYD" => "D",
        "E" | "KEYE" => "E",
        "F" | "KEYF" => "F",
        "G" | "KEYG" => "G",
        "H" | "KEYH" => "H",
        "I" | "KEYI" => "I",
        "J" | "KEYJ" => "J",
        "K" | "KEYK" => "K",
        "L" | "KEYL" => "L",
        "M" | "KEYM" => "M",
        "N" | "KEYN" => "N",
        "O" | "KEYO" => "O",
        "P" | "KEYP" => "P",
        "Q" | "KEYQ" => "Q",
        "R" | "KEYR" => "R",
        "S" | "KEYS" => "S",
        "T" | "KEYT" => "T",
        "U" | "KEYU" => "U",
        "V" | "KEYV" => "V",
        "W" | "KEYW" => "W",
        "X" | "KEYX" => "X",
        "Y" | "KEYY" => "Y",
        "Z" | "KEYZ" => "Z",
        "0" | "DIGIT0" => "0",
        "1" | "DIGIT1" => "1",
        "2" | "DIGIT2" => "2",
        "3" | "DIGIT3" => "3",
        "4" | "DIGIT4" => "4",
        "5" | "DIGIT5" => "5",
        "6" | "DIGIT6" => "6",
        "7" | "DIGIT7" => "7",
        "8" | "DIGIT8" => "8",
        "9" | "DIGIT9" => "9",
        "F1" => "F1",
        "F2" => "F2",
        "F3" => "F3",
        "F4" => "F4",
        "F5" => "F5",
        "F6" => "F6",
        "F7" => "F7",
        "F8" => "F8",
        "F9" => "F9",
        "F10" => "F10",
        "F11" => "F11",
        "F12" => "F12",
        "F13" => "F13",
        "F14" => "F14",
        "F15" => "F15",
        "F16" => "F16",
        "F17" => "F17",
        "F18" => "F18",
        "F19" => "F19",
        "F20" => "F20",
        "F21" => "F21",
        "F22" => "F22",
        "F23" => "F23",
        "F24" => "F24",
        "NUMPAD0" | "NUM0" => "Numpad0",
        "NUMPAD1" | "NUM1" => "Numpad1",
        "NUMPAD2" | "NUM2" => "Numpad2",
        "NUMPAD3" | "NUM3" => "Numpad3",
        "NUMPAD4" | "NUM4" => "Numpad4",
        "NUMPAD5" | "NUM5" => "Numpad5",
        "NUMPAD6" | "NUM6" => "Numpad6",
        "NUMPAD7" | "NUM7" => "Numpad7",
        "NUMPAD8" | "NUM8" => "Numpad8",
        "NUMPAD9" | "NUM9" => "Numpad9",
        "NUMPADADD" | "NUMADD" | "NUMPADPLUS" | "NUMPLUS" => "NumpadAdd",
        "NUMPADSUBTRACT" | "NUMSUBTRACT" => "NumpadSubtract",
        "NUMPADMULTIPLY" | "NUMMULTIPLY" => "NumpadMultiply",
        "NUMPADDIVIDE" | "NUMDIVIDE" => "NumpadDivide",
        "NUMPADDECIMAL" | "NUMDECIMAL" => "NumpadDecimal",
        "NUMPADENTER" | "NUMENTER" => "NumpadEnter",
        "SPACE" => "Space",
        "ENTER" => "Enter",
        "TAB" => "Tab",
        "BACKSPACE" => "Backspace",
        "ESC" | "ESCAPE" => "Escape",
        "INSERT" => "Insert",
        "DELETE" => "Delete",
        "HOME" => "Home",
        "END" => "End",
        "PAGEUP" => "PageUp",
        "PAGEDOWN" => "PageDown",
        "UP" | "ARROWUP" => "ArrowUp",
        "DOWN" | "ARROWDOWN" => "ArrowDown",
        "LEFT" | "ARROWLEFT" => "ArrowLeft",
        "RIGHT" | "ARROWRIGHT" => "ArrowRight",
        "PRINTSCREEN" => "PrintScreen",
        "PAUSE" | "PAUSEBREAK" => "Pause",
        "SCROLLLOCK" => "ScrollLock",
        "MINUS" | "-" => "Minus",
        "EQUAL" | "=" => "Equal",
        "BRACKETLEFT" | "[" => "BracketLeft",
        "BRACKETRIGHT" | "]" => "BracketRight",
        "BACKSLASH" | "\\" => "Backslash",
        "SEMICOLON" | ";" => "Semicolon",
        "QUOTE" | "'" => "Quote",
        "BACKQUOTE" | "`" => "Backquote",
        "COMMA" | "," => "Comma",
        "PERIOD" | "." => "Period",
        "SLASH" | "/" => "Slash",
        "MEDIAPLAYPAUSE" => "MediaPlayPause",
        "MEDIASTOP" => "MediaStop",
        "MEDIATRACKNEXT" => "MediaTrackNext",
        "MEDIATRACKPREV" | "MEDIATRACKPREVIOUS" => "MediaTrackPrevious",
        "AUDIOVOLUMEUP" | "VOLUMEUP" => "AudioVolumeUp",
        "AUDIOVOLUMEDOWN" | "VOLUMEDOWN" => "AudioVolumeDown",
        "AUDIOVOLUMEMUTE" | "VOLUMEMUTE" => "AudioVolumeMute",
        _ => return None,
    })
}

/// Supported wire PCM sample encodings converted in the RT audio path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PcmEncoding {
    Float32,
    Int16,
    Int32,
}

impl PcmEncoding {
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) const fn bytes_per_sample(self) -> usize {
        match self {
            Self::Float32 | Self::Int32 => 4,
            Self::Int16 => 2,
        }
    }
}

/// Zero-allocation conversion from interleaved wire PCM bytes to stream `f32` samples.
///
/// When `stream_channels == 1`, all `device_channels` are averaged into mono `f32`.
/// Returns the number of `f32` samples written to `out`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn pcm_bytes_to_stream_f32(
    raw: &[u8],
    encoding: PcmEncoding,
    device_channels: usize,
    stream_channels: usize,
    out: &mut [f32],
) -> usize {
    if device_channels == 0 || stream_channels == 0 {
        return 0;
    }
    let bps = encoding.bytes_per_sample();
    let frame_bytes = device_channels.saturating_mul(bps);
    if frame_bytes == 0 {
        return 0;
    }
    let available_frames = raw.len() / frame_bytes;
    let max_out_frames = out.len() / stream_channels;
    let frames = available_frames.min(max_out_frames);

    if stream_channels == 1 {
        let inv_ch = 1.0_f32 / (device_channels as f32);
        for (frame_idx, out_slot) in out.iter_mut().enumerate().take(frames) {
            let base = frame_idx * frame_bytes;
            let mut sum = 0.0_f32;
            for ch in 0..device_channels {
                sum += decode_sample(raw, base + ch * bps, encoding);
            }
            let sample = sum * inv_ch;
            *out_slot = if sample.is_finite() { sample } else { 0.0 };
        }
        return frames;
    }

    for frame_idx in 0..frames {
        let base = frame_idx * frame_bytes;
        let out_base = frame_idx * stream_channels;
        for ch in 0..stream_channels {
            let src_ch = ch.min(device_channels - 1);
            let sample = decode_sample(raw, base + src_ch * bps, encoding);
            out[out_base + ch] = if sample.is_finite() { sample } else { 0.0 };
        }
    }
    frames * stream_channels
}

/// Zero-allocation conversion from stream `f32` samples to interleaved wire PCM bytes.
///
/// When `stream_channels == 1`, the mono sample is duplicated across all `device_channels`.
/// Non-finite values are replaced with `0.0` and samples are clamped to `[-1.0, 1.0]`.
/// Returns the number of bytes written to `out`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn stream_f32_to_pcm_bytes(
    input: &[f32],
    encoding: PcmEncoding,
    stream_channels: usize,
    device_channels: usize,
    out: &mut [u8],
) -> usize {
    if device_channels == 0 || stream_channels == 0 {
        return 0;
    }
    let bps = encoding.bytes_per_sample();
    let frame_bytes = device_channels.saturating_mul(bps);
    if frame_bytes == 0 {
        return 0;
    }
    let input_frames = input.len() / stream_channels;
    let max_out_frames = out.len() / frame_bytes;
    let frames = input_frames.min(max_out_frames);

    if stream_channels == 1 {
        for (frame_idx, &sample_in) in input.iter().enumerate().take(frames) {
            let s = sanitize_sample(sample_in);
            let base = frame_idx * frame_bytes;
            for ch in 0..device_channels {
                encode_sample(
                    s,
                    encoding,
                    &mut out[base + ch * bps..base + (ch + 1) * bps],
                );
            }
        }
        return frames * frame_bytes;
    }

    for frame_idx in 0..frames {
        let in_base = frame_idx * stream_channels;
        let out_base = frame_idx * frame_bytes;
        for ch in 0..device_channels {
            let src_ch = ch.min(stream_channels - 1);
            let s = sanitize_sample(input[in_base + src_ch]);
            encode_sample(
                s,
                encoding,
                &mut out[out_base + ch * bps..out_base + (ch + 1) * bps],
            );
        }
    }
    frames * frame_bytes
}

#[inline]
fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn decode_sample(raw: &[u8], offset: usize, encoding: PcmEncoding) -> f32 {
    match encoding {
        PcmEncoding::Float32 => {
            if offset + 4 <= raw.len() {
                f32::from_le_bytes([
                    raw[offset],
                    raw[offset + 1],
                    raw[offset + 2],
                    raw[offset + 3],
                ])
            } else {
                0.0
            }
        }
        PcmEncoding::Int16 => {
            if offset + 2 <= raw.len() {
                let v = i16::from_le_bytes([raw[offset], raw[offset + 1]]);
                (v as f32) / 32768.0
            } else {
                0.0
            }
        }
        PcmEncoding::Int32 => {
            if offset + 4 <= raw.len() {
                let v = i32::from_le_bytes([
                    raw[offset],
                    raw[offset + 1],
                    raw[offset + 2],
                    raw[offset + 3],
                ]);
                (v as f32) / 2_147_483_648.0
            } else {
                0.0
            }
        }
    }
}

#[inline]
fn encode_sample(sample: f32, encoding: PcmEncoding, dst: &mut [u8]) {
    match encoding {
        PcmEncoding::Float32 => {
            if dst.len() >= 4 {
                dst[..4].copy_from_slice(&sample.to_le_bytes());
            }
        }
        PcmEncoding::Int16 => {
            if dst.len() >= 2 {
                let scaled = (sample * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
                dst[..2].copy_from_slice(&scaled.to_le_bytes());
            }
        }
        PcmEncoding::Int32 => {
            if dst.len() >= 4 {
                let scaled = (sample as f64 * 2_147_483_647.0)
                    .round()
                    .clamp(i32::MIN as f64, i32::MAX as f64) as i32;
                dst[..4].copy_from_slice(&scaled.to_le_bytes());
            }
        }
    }
}

/// Creates the native OS [`AudioBackend`] for the current target platform.
pub fn create_audio_backend() -> Result<Box<dyn AudioBackend>, PlatformError> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WinAudioBackend::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(linux::LinuxAudioBackend::new()))
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        Err(PlatformError::UnsupportedPlatform(
            "audio backend is only implemented for Windows and Linux targets",
        ))
    }
}

/// Creates the native OS [`HotkeyBackend`] for the current target platform.
pub fn create_hotkey_backend() -> Result<Box<dyn HotkeyBackend>, PlatformError> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WinHotkeyBackend::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(linux::LinuxHotkeyBackend::new()))
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        Err(PlatformError::UnsupportedPlatform(
            "hotkey backend is only implemented for Windows and Linux targets",
        ))
    }
}

/// Attaches to the parent process console when running a GUI-subsystem executable from a
/// terminal (such as PowerShell or `cmd.exe`), without clobbering redirected/piped stdout.
///
/// On non-Windows platforms this is a no-op.
pub fn attach_parent_console_if_available() {
    #[cfg(target_os = "windows")]
    {
        windows::attach_parent_console_if_available();
    }
    #[cfg(target_os = "linux")]
    {
        linux::attach_parent_console_if_available();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vb_cable_detection_handles_variants_and_rejects_false_positives() {
        let positives = [
            "CABLE Input (VB-Audio Virtual Cable)",
            "CABLE Output (VB-Audio Virtual Cable)",
            "CABLE In 16ch (VB-Audio Virtual Cable)",
            "CABLE-A Input (VB-Audio Cable A)",
            "CABLE-B Input (VB-Audio Cable B)",
            "Hi-Fi Cable Input (VB-Audio Hi-Fi Cable)",
            "VB-Cable Input",
            "VBCable Virtual Audio",
            "vb-audio virtual cable",
        ];
        for name in positives {
            assert!(
                is_vb_cable_name(name),
                "expected VB-Cable positive match for \"{name}\""
            );
        }

        let negatives = [
            "Speakers (Realtek(R) Audio)",
            "Headphones (USB Audio Cable)",
            "Microphone (HyperX QuadCast)",
            "Line In (Auxiliary Cable)",
            "Digital Audio (S/PDIF)",
            "",
        ];
        for name in negatives {
            assert!(
                !is_vb_cable_name(name),
                "expected VB-Cable negative match for \"{name}\""
            );
        }
    }

    #[test]
    fn select_vb_cable_prefers_cable_input_render_endpoint() {
        let devices = vec![
            AudioDeviceInfo {
                id: "1".into(),
                name: "Speakers (Realtek Audio)".into(),
                direction: AudioDeviceDirection::Render,
                is_default: true,
                is_virtual_cable: false,
                sample_rate: 48_000,
                channels: 2,
            },
            AudioDeviceInfo {
                id: "2".into(),
                name: "CABLE In 16ch (VB-Audio Virtual Cable)".into(),
                direction: AudioDeviceDirection::Render,
                is_default: false,
                is_virtual_cable: true,
                sample_rate: 48_000,
                channels: 2,
            },
            AudioDeviceInfo {
                id: "3".into(),
                name: "CABLE Input (VB-Audio Virtual Cable)".into(),
                direction: AudioDeviceDirection::Render,
                is_default: false,
                is_virtual_cable: true,
                sample_rate: 48_000,
                channels: 2,
            },
        ];

        let selected = select_vb_cable_render_device(&devices).expect("should detect VB-Cable");
        assert_eq!(selected.id, "3");
    }

    #[test]
    fn hotkey_binding_parser_accepts_valid_and_rejects_invalid_bindings() {
        assert_eq!(parse_hotkey_binding("ctrl+alt+1").unwrap(), "Ctrl+Alt+1");
        assert_eq!(
            parse_hotkey_binding("SHIFT + ctrl + f9").unwrap(),
            "Ctrl+Shift+F9"
        );
        assert_eq!(
            parse_hotkey_binding("Win + Shift + KeyR").unwrap(),
            "Shift+Super+R"
        );
        assert_eq!(parse_hotkey_binding("Alt + num1").unwrap(), "Alt+Numpad1");
        assert_eq!(parse_hotkey_binding("F12").unwrap(), "F12");
        assert_eq!(
            parse_hotkey_binding("Control + Option + Space").unwrap(),
            "Ctrl+Alt+Space"
        );
        assert_eq!(parse_hotkey_binding("Ctrl + Digit0").unwrap(), "Ctrl+0");

        let invalid = [
            "",
            "   ",
            "Ctrl+Shift",
            "Ctrl++A",
            "Ctrl+A+B",
            "Ctrl+A+Shift",
            "Ctrl+UnknownKey",
            "F25",
            "+A",
            "A+",
        ];
        for bad in invalid {
            assert!(
                parse_hotkey_binding(bad).is_err(),
                "expected invalid hotkey error for \"{bad}\""
            );
        }
    }

    #[test]
    fn pcm_downmix_and_upmix_are_accurate_and_sanitized() {
        // Stereo f32 -> Mono f32
        let stereo_samples = [0.5_f32, -0.1_f32, 0.25_f32, 0.75_f32];
        let mut raw = Vec::new();
        for s in stereo_samples {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let mut mono = [0.0_f32; 2];
        let written = pcm_bytes_to_stream_f32(&raw, PcmEncoding::Float32, 2, 1, &mut mono);
        assert_eq!(written, 2);
        assert!((mono[0] - 0.2).abs() < 1e-6);
        assert!((mono[1] - 0.5).abs() < 1e-6);

        // Mono f32 (with NaN & >1.0) -> Stereo f32
        let mono_in = [f32::NAN, 1.5_f32, -2.0_f32];
        let mut out_bytes = [0u8; 3 * 2 * 4];
        let byte_count =
            stream_f32_to_pcm_bytes(&mono_in, PcmEncoding::Float32, 1, 2, &mut out_bytes);
        assert_eq!(byte_count, 24);
        let decoded: Vec<f32> = out_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| f32::from_le_bytes(c))
            .collect();
        assert_eq!(decoded, vec![0.0, 0.0, 1.0, 1.0, -1.0, -1.0]);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn linux_stub_implements_traits_cleanly() {
        let audio = linux_stub_verify::LinuxAudioBackend::new();
        assert!(matches!(
            audio.enumerate_devices(),
            Err(PlatformError::UnsupportedPlatform(_))
        ));
        assert!(audio.poll_events().is_empty());

        let (prod, cons) = rtrb::RingBuffer::<f32>::new(64);
        assert!(matches!(
            audio.start_capture_stream(StreamConfig::default(), prod),
            Err(PlatformError::UnsupportedPlatform(_))
        ));
        assert!(matches!(
            audio.start_render_stream(StreamConfig::default(), cons),
            Err(PlatformError::UnsupportedPlatform(_))
        ));

        let (loop_prod, _loop_cons) = rtrb::RingBuffer::<f32>::new(64);
        assert!(matches!(
            audio.start_loopback_stream(StreamConfig::default(), loop_prod),
            Err(PlatformError::UnsupportedPlatform(_))
        ));

        let mut hotkeys = linux_stub_verify::LinuxHotkeyBackend::new();
        assert_eq!(
            linux_stub_verify::LinuxHotkeyBackend::parse_binding("ctrl+alt+1").unwrap(),
            "Ctrl+Alt+1"
        );
        assert!(matches!(
            hotkeys.register("Ctrl+Alt+1", HotkeyAction::ToggleMute),
            Err(PlatformError::UnsupportedPlatform(_))
        ));
        assert!(matches!(
            hotkeys.unregister_action(&HotkeyAction::ToggleMute),
            Err(PlatformError::UnsupportedPlatform(_))
        ));
        hotkeys.clear();
        assert!(hotkeys.poll_events().is_empty());
        linux_stub_verify::attach_parent_console_if_available();
    }
}

//! Linux platform backend stub (`PipeWire` audio + `Wayland/X11` global hotkeys).
//!
//! # Architecture Plan for Future Linux Implementation
//!
//! ## 1. Audio Backend via PipeWire (`pipewire-rs`)
//!
//! Linux replaces WASAPI + VB-Cable with native **PipeWire** graph integration:
//!
//! - **Runtime Thread**: Spawn a dedicated PipeWire thread loop (`pipewire::thread_loop::ThreadLoop`)
//!   managing a `Context`, `Core`, and `Registry` so `LinuxAudioBackend` remains `Send + Sync`
//!   and decoupled from the UI event loop.
//! - **Device Enumeration & Hotplug**:
//!   - Subscribe to `Registry` `global` and `global_remove` callbacks filtering `ObjectType::Node`.
//!   - Map `media.class == "Audio/Source"` to [`AudioDeviceDirection::Capture`] and
//!     `media.class == "Audio/Sink"` to [`AudioDeviceDirection::Render`].
//!   - Inspect `Metadata` (`default.audio.source` / `default.audio.sink`) to populate
//!     [`AudioDeviceInfo::is_default`] and emit [`PlatformEvent::DefaultDeviceChanged`].
//! - **Native Virtual Microphone (Zero Third-Party Driver Required)**:
//!   - Unlike Windows (which needs VB-Audio Virtual Cable), PipeWire allows creating a virtual
//!     microphone node directly at startup using `pw_stream` / `Core::create_object("adapter", ...)`
//!     with properties:
//!     - `factory.name = "support.null-audio-sink"` or `media.class = "Audio/Source/Virtual"`
//!     - `node.name = "soundboard_virtual_mic"`
//!     - `node.description = "Soundboard Virtual Microphone"`
//!     - `audio.channels = 1`, `audio.rate = 48000`
//!   - Applications such as Discord, OBS, and Zoom immediately discover this virtual source node
//!     as a standard microphone. Populate [`DeviceInventory::detected_vb_cable`] with this virtual
//!     sink/source pair so `app-ui` can route into it automatically with the exact same UI flow.
//! - **Capture, Loopback & Render Streams**:
//!   - Use `pipewire::stream::Stream` with `StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS`.
//!   - Request `SPA_AUDIO_FORMAT_F32` at `config.target_sample_rate` (48 kHz).
//!   - **System Loopback**: Create a `Direction::Input` stream with `stream.capture.sink = "true"`
//!     and `target.object` set to the selected render sink (or default sink). PipeWire connects
//!     automatically to the sink's `monitor_FL`/`monitor_FR` ports. If the sink suspends while
//!     idle, schedule a 10 ms fallback timer or keep the node active (`node.pause-on-idle = false`)
//!     to push exact silence (`0.0_f32`) into `rtrb::Producer<f32>` so AEC3 never stalls.
//!   - **RT-Safety**: Inside PipeWire's `process` callback, read/write `rtrb::Producer<f32>` /
//!     `rtrb::Consumer<f32>` directly using pre-allocated buffers (zero locks, zero allocations,
//!     zero panics).
//!
//! ## 2. Global Hotkeys on Linux (Wayland & X11)
//!
//! - **Wayland Primary Path — XDG Desktop Portal (`GlobalShortcuts`)**:
//!   - Wayland compositors prohibit arbitrary applications from sniffing global keyboard input.
//!   - Connect to the session D-Bus via `ashpd` (or `zbus`) and create a session on
//!     `org.freedesktop.portal.GlobalShortcuts` (`CreateSession` -> `BindShortcuts`).
//!   - Map each [`HotkeyAction`] to a deterministic portal shortcut ID (e.g., `play_clip:<id>`,
//!     `stop_all`, `save_instant_replay`, `toggle_mute`) with preferred trigger strings from
//!     [`crate::parse_hotkey_binding`].
//!   - Listen for `Activated` D-Bus signals on a background async/blocking thread and forward
//!     [`HotkeyAction`] values to a lock-free/mpsc queue drained by [`HotkeyBackend::poll_events`].
//! - **X11 Fallback**:
//!   - When `DISPLAY` is set and Wayland portal is unavailable (detected via `XDG_SESSION_TYPE`),
//!     spawn a dedicated X11 event thread using `x11rb` (`GrabKey` across combinations of
//!     NumLock/CapsLock masks) or `global-hotkey`'s X11 backend.
//! - **Optional `evdev` Fallback**:
//!   - For minimal Wayland compositors without `xdg-desktop-portal` GlobalShortcuts support,
//!     optionally read `/dev/input/event*` via `evdev` when the user belongs to the `input` group
//!     (with explicit UI warning and opt-in).

use crate::{
    AudioBackend, DeviceInventory, HotkeyAction, HotkeyBackend, PlatformError, PlatformEvent,
    StreamConfig, StreamHandle, parse_hotkey_binding,
};

const LINUX_AUDIO_UNSUPPORTED: &str =
    "Linux PipeWire audio backend is not yet implemented (see crates/platform/src/linux.rs)";
const LINUX_HOTKEY_UNSUPPORTED: &str = "Linux Wayland/X11 global hotkey backend is not yet implemented (see crates/platform/src/linux.rs)";

/// Compilable Linux [`AudioBackend`] stub pending PipeWire implementation.
#[derive(Debug, Default)]
pub struct LinuxAudioBackend;

impl LinuxAudioBackend {
    /// Creates a new Linux audio backend stub.
    pub fn new() -> Self {
        Self
    }
}

impl AudioBackend for LinuxAudioBackend {
    fn enumerate_devices(&self) -> Result<DeviceInventory, PlatformError> {
        Err(PlatformError::UnsupportedPlatform(LINUX_AUDIO_UNSUPPORTED))
    }

    fn start_capture_stream(
        &self,
        _config: StreamConfig,
        _producer: rtrb::Producer<f32>,
    ) -> Result<StreamHandle, PlatformError> {
        Err(PlatformError::UnsupportedPlatform(LINUX_AUDIO_UNSUPPORTED))
    }

    fn start_loopback_stream(
        &self,
        _config: StreamConfig,
        _producer: rtrb::Producer<f32>,
    ) -> Result<StreamHandle, PlatformError> {
        Err(PlatformError::UnsupportedPlatform(LINUX_AUDIO_UNSUPPORTED))
    }

    fn start_render_stream(
        &self,
        _config: StreamConfig,
        _consumer: rtrb::Consumer<f32>,
    ) -> Result<StreamHandle, PlatformError> {
        Err(PlatformError::UnsupportedPlatform(LINUX_AUDIO_UNSUPPORTED))
    }

    fn poll_events(&self) -> Vec<PlatformEvent> {
        Vec::new()
    }
}

/// Compilable Linux [`HotkeyBackend`] stub pending XDG GlobalShortcuts Portal / X11 implementation.
#[derive(Debug, Default)]
pub struct LinuxHotkeyBackend;

impl LinuxHotkeyBackend {
    /// Creates a new Linux global hotkey backend stub.
    pub fn new() -> Self {
        Self
    }
}

impl HotkeyBackend for LinuxHotkeyBackend {
    fn register(&mut self, binding: &str, _action: HotkeyAction) -> Result<(), PlatformError> {
        let _ = Self::parse_binding(binding)?;
        Err(PlatformError::UnsupportedPlatform(LINUX_HOTKEY_UNSUPPORTED))
    }

    fn unregister_action(&mut self, _action: &HotkeyAction) -> Result<(), PlatformError> {
        Err(PlatformError::UnsupportedPlatform(LINUX_HOTKEY_UNSUPPORTED))
    }

    fn clear(&mut self) {}

    fn poll_events(&self) -> Vec<HotkeyAction> {
        Vec::new()
    }

    fn parse_binding(binding: &str) -> Result<String, PlatformError> {
        parse_hotkey_binding(binding)
    }
}

/// No-op on Linux: terminals attach standard streams directly without a Windows GUI subsystem.
pub fn attach_parent_console_if_available() {}

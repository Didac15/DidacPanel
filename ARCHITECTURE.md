# Architecture — DidacPanel

This document describes the Cargo workspace layout, strict OS-isolation boundaries, real-time audio dataflow, RT-safety invariants, and the developer roadmap for implementing the Linux (`PipeWire` + `Wayland/X11`) backend in `crates/platform/src/linux.rs`.

---

## 1. Cargo Workspace & OS-Isolation Boundaries

The repository is structured as a 4-crate Cargo workspace (Rust Edition 2024) designed so **~85–90% of the codebase is 100% OS-agnostic** and compiles unchanged on Windows and Linux:

| Crate | OS-Agnostic? | Responsibility | Key Dependencies |
| :--- | :---: | :--- | :--- |
| **`crates/dsp-core`** | **Yes (100%)** | Real-time 48 kHz / 480-sample (10 ms) DSP engine: WebRTC AEC3, RNNoise, Noise Gate, smoothed gain, brickwall limiter, adaptive clock-drift resampler, lock-free post-AEC soundboard mixer, 30 s dual-track Instant Replay buffer, 5 s A/B capture, atomic VU meters. | `aec3 0.5.0`, `nnnoiseless 0.5.2`, `rubato 5.1.1`, `rtrb 0.4.1`, `hound 3.5.1` |
| **`crates/library`** | **Yes (100%)** | Extensible `SoundProvider` trait + offline `LocalLibraryProvider`, audio decoding (`MP3`/`WAV`/`OGG`/`FLAC` -> mono 48 kHz `f32`), ITU-R BS.1770-4 K-weighted LUFS normalization analysis, waveform peak/min-max generator, `directories`-based cross-platform paths, atomic `config.toml` & `library.json` persistence. | `symphonia 0.6.1`, `rubato 5.1.1`, `directories 6.0.0`, `serde`, `toml`, `serde_json` |
| **`crates/platform`** | **Isolated** | Public OS-agnostic `AudioBackend` & `HotkeyBackend` traits (`src/lib.rs`). OS-specific code lives strictly behind `#[cfg(target_os = "...")]`: Windows WASAPI + Win32 hotkeys (`src/windows.rs`) and Linux PipeWire + Wayland/X11 stub (`src/linux.rs`). | `[target.'cfg(windows)'.dependencies]`: `wasapi 0.28.0`, `windows 0.62.2`, `global-hotkey 0.11.0`; shared: `rtrb 0.4.1` |
| **`crates/app-ui`** | **Yes (100%)** | Desktop executable (`DidacPanel` / `DidacPanel.exe`): CLI diagnostics (`--list-devices`, `--self-test`), RT audio worker orchestrator, native `eframe`/`egui` (`glow`) dark UI, system tray (`tray-icon 0.28.0`), hotkey dispatch, drag-and-drop import. Zero Win32/WASAPI imports. | `eframe 0.38.1` (`glow` only, no `wgpu`), `egui 0.38.1`, `tray-icon 0.28.0`, `clap 4.6.10`, `rtrb 0.4.1` |

### Key Isolation Guarantees
- Root `Cargo.toml` isolates `wasapi`, `windows`, `windows-core`, and `global-hotkey` so only `crates/platform` pulls them under `[target.'cfg(windows)'.dependencies]`.
- `crates/platform/src/linux.rs` is compile-verified on non-Linux hosts inside `crates/platform`'s test suite (`#[cfg(all(test, not(target_os = "linux")))]`), ensuring the Linux stub never drifts out of sync with the traits.
- `crates/library` exposes `pub trait SoundProvider: Send + Sync`, allowing future cloud/community sound packs to be plugged in alongside `LocalLibraryProvider` without touching `dsp-core` or `app-ui` audio routing.

---

## 2. Real-Time Audio Dataflow

All inter-thread audio transport uses single-producer single-consumer lock-free ring buffers (`rtrb::RingBuffer<f32>`) carrying normalized mono `f32` PCM in `[-1.0, 1.0]`. Internally, `dsp-core` processes fixed **10 ms frames (`480` samples @ `48,000 Hz`)**.

```mermaid
flowchart LR
    subgraph OS_IN["Platform Audio Capture (OS Threads)"]
        MIC["Physical Mic<br/>WASAPI Capture<br/>(Native Rate -> Mono f32)"]
        LOOP["Speakers Reference<br/>WASAPI Loopback<br/>(10ms Silence Fallback -> Mono f32)"]
    end

    MIC -->|"rtrb::RingBuffer&lt;f32&gt;"| R_MIC["AdaptiveResampler<br/>(PI Clock Drift -> 48kHz / 480)"]
    LOOP -->|"rtrb::RingBuffer&lt;f32&gt;"| R_REF["AdaptiveResampler<br/>(PI Clock Drift -> 48kHz / 480)"]

    subgraph RT_DSP["Dedicated RT Audio Worker Thread (DspEngine - Zero Locks, Zero Alloc)"]
        R_MIC --> GAIN_IN["Input Gain<br/>(Smoothed)"]
        R_REF --> AEC["WebRTC AEC3<br/>LinearPipeline<br/>(Render + Capture)"]
        GAIN_IN --> AEC
        AEC --> RNN["RNNoise<br/>(nnnoiseless, x32768 / 32768)"]
        RNN --> GATE["Noise Gate<br/>(Hysteresis + Attack/Release)"]
        GATE --> GAIN_OUT["Output Gain + Quick Mute"]
        GAIN_OUT --> REPLAY_TAP["Instant Replay Tap<br/>(Ref + Clean Mic -> rtrb)"]
        GAIN_OUT --> AB_TAP["5s A/B Tap<br/>(Raw + Clean Mic -> rtrb)"]
        GAIN_OUT --> MIX["Post-AEC Lock-Free<br/>Soundboard Mixer<br/>(16 Pre-allocated Voices)"]
        MIX --> LIM_VMIC["Brickwall Limiter [-1, 1]<br/>(Virtual Mic Bus)"]
        MIX --> LIM_MON["Brickwall Limiter [-1, 1]<br/>(Local Monitor Bus)"]
    end

    subgraph UI_NON_RT["UI / Control Thread (Non-RT)"]
        LIB["LocalLibraryProvider<br/>(symphonia + rubato + LUFS)"] -->|"MixerCommand::Play(Arc&lt;ClipSamples&gt;)"| MIX
        MIX -->|"Retired Arc&lt;ClipSamples&gt; rtrb<br/>(Off-RT Drop)"| UI_RECLAIM["MixerHandle::reclaim_retired()"]
        REPLAY_TAP -->|"rtrb::Consumer"| REPLAY_BUF["InstantReplayBuffer<br/>(30s = 1.44M samples/track)"]
        AB_TAP -->|"rtrb::Consumer"| AB_REC["AbTestRecorder (5s)"]
        RT_DSP -.->|"AtomicU32 Peak/RMS dBFS"| METERS["AtomicMeters (UI VU)"]
    end

    LIM_VMIC -->|"rtrb::RingBuffer&lt;f32&gt;"| R_VMIC["AdaptiveResampler<br/>(48kHz -> Output Rate)"]
    LIM_MON -->|"rtrb::RingBuffer&lt;f32&gt;"| R_MON["AdaptiveResampler<br/>(48kHz -> Output Rate)"]

    subgraph OS_OUT["Platform Audio Render (OS Threads)"]
        R_VMIC --> VMIC["Virtual Mic Render<br/>VB-Cable Input<br/>(fallback_to_default = false)"]
        R_MON --> MON["Optional Local Monitor<br/>Physical Speakers<br/>(Bleed cancelled by AEC3)"]
    end
```

### Why the Soundboard Mixer Sits **Post-AEC**
1. Soundboard clips are mixed **after** `WebRTC AEC3` and `RNNoise` on the Virtual Mic bus.
2. When **Local Monitor** is enabled, the clip plays on the user's physical speakers AND is simultaneously mixed into the Virtual Mic bus.
3. Any acoustic bleed of the clip from the speakers back into the physical microphone is captured by WASAPI Loopback as part of the far-end reference and **cancelled by AEC3**, preventing echo/flanging while keeping the direct Post-AEC soundboard signal untouched (`1.000` energy preservation verified in `dsp-core` tests).

### WASAPI Loopback Silence Continuity & Clock Drift
- **Loopback Silence**: On Windows, WASAPI Loopback stops signaling its event handle when no application is playing audio. `crates/platform/src/windows.rs` waits on the event handle with a `10 ms` timeout; on timeout or `AUDCLNT_BUFFERFLAGS_SILENT`, it pushes exact silence (`0.0_f32`) into the loopback `rtrb::Producer<f32>` so the AEC3 reference stream and Instant Replay clock never stall.
- **Sample Rate Mismatch & Clock Drift**: Physical USB microphones, motherboard speakers, and VB-Cable run on independent quartz crystals (and may run at 44.1 kHz, 48 kHz, or 96 kHz). Each ring-buffer boundary uses `dsp_core::AdaptiveResampler` (`rubato::Async<f32>` with pre-allocated scratch buffers and a proportional-integral fill-level controller) that smoothly nudges the resampling ratio within safe bounds to eliminate buffer drift over multi-hour sessions without audible pitch artifacts or glitches.
- **Hotplug & Recovery**: `WinAudioBackend` registers `IMMNotificationClient` (`DeviceEventCallbacks`) on a dedicated COM MTA thread. If a device disconnects, changes default, or recovers from Windows sleep/hibernate (`AUDCLNT_E_DEVICE_INVALIDATED` / `AUDCLNT_E_SERVICE_NOT_RUNNING`), the stream thread stops cleanly, retries with backoff, re-opens the endpoint (never falling back to speakers for VB-Cable when `fallback_to_default: false`), emits `PlatformEvent::StreamRecovered`, and resumes seamlessly.

---

## 3. Strict Real-Time (RT-Safety) Guarantees

Every function executed on the WASAPI capture/loopback/render threads and on the `DspEngine` RT worker thread adheres strictly to hard real-time audio rules:

1. **Zero Locks**: No `Mutex`, `RwLock`, or `Condvar` anywhere on the RT audio path. All communication uses lock-free `rtrb` SPSC queues (audio frames, `DspCommand`, `MixerCommand`, `ReplayFrame`, `AbTestFrame`, retired `Arc<ClipSamples>`) and `AtomicU32` / `AtomicBool` / `AtomicU64` (`AtomicMeters`, stream status/rates, stop flags).
2. **Zero Heap Allocations & Zero Deallocations**:
   - All `[f32; 480]` frame arrays, resampler scratch buffers, WASAPI byte/sample buffers, and the 16-voice mixer pool are pre-allocated prior to entering the RT loop.
   - When a soundboard voice finishes or is stopped, its `Arc<ClipSamples>` is pushed onto a lock-free return `rtrb` ring buffer and dropped on the UI thread inside `MixerHandle::reclaim_retired()`—guaranteeing `free()` never runs on the RT thread.
3. **Zero Panics**: No `.unwrap()`, `.expect()`, `panic!()`, or unchecked panicking slices in the RT processing loop. Non-finite samples (`NaN` / `Inf`) are sanitized before hitting DSP filters and at the final brickwall limiter.
4. **`!Send` Thread Affinity (`aec3::LinearPipeline`)**: `aec3::LinearPipeline` contains internal `!Send` state. `dsp_core::create_dsp_channels()` creates `Send` UI handles (`DspUiHandles`) and `Send` RT endpoints (`DspRtEndpoints`); `app-ui` moves `DspRtEndpoints` to the RT worker thread and constructs `DspEngine::from_endpoints(rt_endpoints)` **inside** that thread.
5. **Measured Release Performance**: Full pipeline (WebRTC AEC3 + RNNoise + Noise Gate + Gain + Limiter + 30 s Instant Replay tap + 4-voice Post-AEC Mixer + A/B tap + Atomic Meters) measures **`~0.43 ms` per `10 ms` frame** in `--release` (`< 5%` of one CPU core, well under the `2.5 ms/frame` budget).

---

## 4. UI & Threading Model (`crates/app-ui`)

- **UI Renderer**: `eframe 0.38.1` / `egui 0.38.1` compiled with `glow` only (`wgpu` excluded) for fast startup and `< 60 MB` RAM footprint.
- **`App::logic()` vs `App::ui()`**: `eframe 0.38.1` invokes `App::logic()` even while the window is hidden in the system tray (`ViewportCommand::Visible(false)`). `logic()` drains `InstantReplayBuffer`, `AbTestRecorder`, `MixerHandle::reclaim_retired()`, `AudioBackend::poll_events()`, `HotkeyBackend::poll_events()`, and tray menu events at a low idle cadence (~5 Hz hidden, ~25 Hz visible for smooth VU meters), keeping background CPU and GPU usage near zero.
- **Global Hotkeys**: `WinHotkeyBackend` runs its own Win32 message-pump thread (`global-hotkey 0.11.0`), decoupled from `eframe`'s window loop so hotkeys remain responsive over fullscreen games and while minimized to tray.

---

## 5. Developer Guide: Implementing Linux Support (`crates/platform/src/linux.rs`)

Because `dsp-core`, `library`, and `app-ui` are 100% OS-agnostic, porting DidacPanel to Linux requires implementing only two traits inside `crates/platform/src/linux.rs` (`LinuxAudioBackend: AudioBackend` and `LinuxHotkeyBackend: HotkeyBackend`) and adding `[target.'cfg(target_os = "linux")'.dependencies]` in `crates/platform/Cargo.toml`.

### 5.1 Audio Backend with PipeWire (`pipewire-rs`)

Unlike Windows (which requires installing VB-Audio Virtual Cable), **PipeWire can create a native virtual microphone directly in software** with zero third-party drivers.

1. **Dependencies (`crates/platform/Cargo.toml`)**:
   ```toml
   [target.'cfg(target_os = "linux")'.dependencies]
   pipewire = "0.8" # (or latest stable pipewire-rs)
   ashpd = "0.10"   # XDG Desktop Portal GlobalShortcuts for Wayland
   ```
2. **Dedicated PipeWire Thread Loop**:
   - Start a `pipewire::thread_loop::ThreadLoop` owning the `Context`, `Core`, and `Registry`.
   - Keep `LinuxAudioBackend` `Send + Sync` by communicating control commands (open/close stream, enumerate snapshot) to the PipeWire thread loop via channels/atomics.
3. **Device Enumeration & Hotplug (`Registry`)**:
   - Listen to `registry.add_listener_local().global(...)` and `.global_remove(...)` for `ObjectType::Node`.
   - Map `media.class == "Audio/Source"` -> `AudioDeviceDirection::Capture` and `media.class == "Audio/Sink"` -> `AudioDeviceDirection::Render`.
   - Watch PipeWire `Metadata` (`default.audio.source`, `default.audio.sink`) to set `AudioDeviceInfo::is_default` and push `PlatformEvent::DeviceAdded`, `DeviceRemoved`, and `DefaultDeviceChanged`.
4. **Native Virtual Microphone Node**:
   - At backend startup, create a PipeWire virtual source (or null-sink + monitor pair) via `core.create_object::<pipewire::node::Node>("adapter", ...)` or a `Stream` with properties:
     - `media.class = "Audio/Source/Virtual"` (or `factory.name = "support.null-audio-sink"`)
     - `node.name = "didacpanel_virtual_mic"`
     - `node.description = "DidacPanel Virtual Microphone"`
     - `audio.channels = "1"`, `audio.rate = "48000"`
   - Expose this node in `DeviceInventory::detected_vb_cable` so `app-ui` selects it automatically with zero UI changes. Discord, OBS, and browsers will immediately list *"DidacPanel Virtual Microphone"* as a microphone input.
5. **Capture, Loopback, and Render Streams (`pw_stream`)**:
   - Create `pipewire::stream::Stream` instances with `StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS` and `SPA_AUDIO_FORMAT_F32` at `config.target_sample_rate` (48,000 Hz).
   - **System Loopback**: Create a `Direction::Input` stream with properties:
     - `stream.capture.sink = "true"`
     - `target.object = "<selected_sink_node_name>"` (or omit for default sink)
     - `node.pause-on-idle = "false"` (prevents PipeWire from suspending the monitor stream during silence; additionally attach a 10 ms fallback timer to push `0.0_f32` into `rtrb::Producer<f32>` if the sink ever enters `Suspended` state so AEC3 never stalls).
   - **RT-Safety**: Inside PipeWire's `process` callback, read/write `rtrb::Producer<f32>` / `rtrb::Consumer<f32>` directly (downmixing multi-channel capture/loopback to mono `f32`, duplicating mono `f32` to stereo/N-ch on render) with pre-allocated scratch buffers, zero locks, zero heap allocations, and zero panics.

### 5.2 Global Hotkeys on Wayland & X11

Wayland intentionally blocks applications from globally sniffing keyboard events for security. Implement `LinuxHotkeyBackend` with a clean runtime fallback chain:

1. **Primary (Wayland) — XDG Desktop Portal (`GlobalShortcuts`)**:
   - Use `ashpd::desktop::global_shortcuts::GlobalShortcuts` over session D-Bus (`org.freedesktop.portal.GlobalShortcuts`).
   - Call `create_session()` -> `bind_shortcuts(...)`, assigning deterministic shortcut IDs (`play_clip:<uuid>`, `stop_all`, `save_instant_replay`, `toggle_mute`) and passing preferred triggers parsed from `platform::parse_hotkey_binding`.
   - Spawn a background task listening to `receive_activated()` D-Bus signals and push the corresponding `HotkeyAction` into a queue drained by `HotkeyBackend::poll_events()`.
2. **Fallback 1 (X11 / XWayland with `XDG_SESSION_TYPE=x11`)**:
   - Use `x11rb` (`GrabKey` across NumLock/CapsLock modifier masks) or `global-hotkey`'s X11 backend on a dedicated X11 event thread.
3. **Fallback 2 (Optional `evdev` for minimal wlroots compositors without portal support)**:
   - Only when explicitly enabled by the user and permitted by `/dev/input/event*` group membership (`input`), read key events via `evdev` and map them to registered `HotkeyAction`s.

### 5.3 Cross-Platform Verification Checklist for Linux
- `cargo test --workspace` and `cargo test --workspace --release` pass on `x86_64-unknown-linux-gnu`.
- `DidacPanel --list-devices` enumerates PipeWire sources, sinks, and the virtual microphone node.
- `DidacPanel --self-test` completes with exit code `0` and release DSP frame time `< 2.5 ms`.

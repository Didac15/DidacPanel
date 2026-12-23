//! Windows platform backend (`WASAPI` event-driven audio + `Win32` global hotkeys).
//!
//! # Architecture & Real-Time Guarantees
//!
//! - **COM Apartment Isolation**: [`WinAudioBackend`] runs a dedicated COM MTA manager thread
//!   for `IMMDeviceEnumerator` and `IMMNotificationClient` hotplug callbacks, and each active
//!   audio stream runs on its own COM MTA thread. This makes [`WinAudioBackend`] `Send + Sync`
//!   and completely safe to call from an STA GUI thread (`eframe` / `winit`).
//! - **RT-Safe Audio Loops**: All scratch buffers (`raw_bytes`, `stream_scratch`, `silence_chunk`)
//!   are pre-allocated before entering the inner capture/loopback/render loops. Inside the RT
//!   loops there are zero mutexes, zero heap allocations, zero logging calls, and zero panics.
//! - **WASAPI Loopback Silence Handling**: Windows stops signaling loopback event handles when
//!   no application is playing audio. The loopback thread waits with a 10 ms timeout and pushes
//!   exact 10 ms silence frames (`0.0_f32`) into `rtrb::Producer<f32>` on timeout or
//!   `AUDCLNT_BUFFERFLAGS_SILENT`, keeping downstream AEC3 and instant-replay clocks running.
//! - **Automatic Recovery**: Device disconnect (`AUDCLNT_E_DEVICE_INVALIDATED`), audio service
//!   restart (`AUDCLNT_E_SERVICE_NOT_RUNNING`), sleep/hibernate resume, or default-device change
//!   cleanly tears down the invalidated client, retries with capped backoff, and emits
//!   [`PlatformEvent::StreamRecovered`].
//! - **Global Hotkeys (`WinHotkeyBackend`)**: Spawns a dedicated Win32 message-pump thread
//!   owning `global_hotkey::GlobalHotKeyManager`, decoupled from `eframe`'s window loop so
//!   hotkeys work reliably even when minimized to the system tray or while playing borderless /
//!   fullscreen games (note: Windows UIPI prevents non-elevated processes from intercepting
//!   hotkeys while an elevated/Administrator window has foreground focus).

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tracing::{debug, info, warn};
use wasapi::{
    AudioCaptureClient, AudioClient, AudioRenderClient, BufferFlags, Device, DeviceEnumerator,
    DeviceEventCallbacks, DeviceState, Direction, Handle, Role, SampleType, StreamMode,
    WasapiError, WaveFormat,
};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    TranslateMessage, WM_APP, WM_QUIT,
};

use crate::{
    AudioBackend, AudioDeviceDirection, AudioDeviceInfo, DeviceInventory, HotkeyAction,
    HotkeyBackend, PcmEncoding, PlatformError, PlatformEvent, StreamConfig, StreamHandle,
    StreamSharedState, StreamStatus, is_vb_cable_name, parse_hotkey_binding,
    pcm_bytes_to_stream_f32, select_vb_cable_render_device, stream_f32_to_pcm_bytes,
};

const LOOPBACK_SILENCE_TIMEOUT_MS: u32 = 10;
const STREAM_EVENT_TIMEOUT_MS: u32 = 50;
const RECOVERY_INITIAL_BACKOFF_MS: u64 = 100;
const RECOVERY_MAX_BACKOFF_MS: u64 = 1_000;
const RECOVERY_SLEEP_SLICE_MS: u64 = 20;
const FALLBACK_AFTER_ATTEMPTS: u32 = 3;
const WM_HOTKEY_WAKEUP: u32 = WM_APP + 1;

/// RAII guard initializing COM in Multithreaded Apartment (MTA) mode on the current thread.
///
/// Always declare this as the first local in a spawned thread so all COM wrappers are dropped
/// before `CoUninitialize` executes.
struct ComMtaGuard {
    should_uninit: bool,
}

impl ComMtaGuard {
    fn init() -> Result<Self, PlatformError> {
        let hr = wasapi::initialize_mta();
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else {
            Err(PlatformError::InitializationFailed(format!(
                "COM MTA initialization failed: {hr:?}"
            )))
        }
    }
}

impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Balances the successful initialize_mta() on this thread after all COM
            // objects created later in this thread scope have been dropped.
            unsafe { wasapi::deinitialize() };
        }
    }
}

enum AudioManagerCommand {
    Enumerate(mpsc::SyncSender<Result<DeviceInventory, PlatformError>>),
    Shutdown,
}

#[derive(Clone)]
struct HotplugTrackers {
    capture_default_gen: Arc<AtomicU64>,
    render_default_gen: Arc<AtomicU64>,
    device_change_gen: Arc<AtomicU64>,
}

/// Windows WASAPI implementation of [`AudioBackend`].
pub struct WinAudioBackend {
    mgr_tx: Mutex<mpsc::Sender<AudioManagerCommand>>,
    mgr_thread: Mutex<Option<JoinHandle<()>>>,
    event_tx: Mutex<mpsc::Sender<PlatformEvent>>,
    event_rx: Mutex<mpsc::Receiver<PlatformEvent>>,
    trackers: HotplugTrackers,
}

impl std::fmt::Debug for WinAudioBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinAudioBackend").finish_non_exhaustive()
    }
}

impl WinAudioBackend {
    /// Initializes the Windows WASAPI backend, spawning its dedicated COM MTA manager thread
    /// and registering OS endpoint hotplug notifications (`IMMNotificationClient`).
    pub fn new() -> Result<Self, PlatformError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioManagerCommand>();
        let (event_tx, event_rx) = mpsc::channel::<PlatformEvent>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), PlatformError>>(1);

        let trackers = HotplugTrackers {
            capture_default_gen: Arc::new(AtomicU64::new(0)),
            render_default_gen: Arc::new(AtomicU64::new(0)),
            device_change_gen: Arc::new(AtomicU64::new(0)),
        };

        let thread_events = event_tx.clone();
        let thread_trackers = trackers.clone();

        let join = thread::Builder::new()
            .name("platform-win-audio-mgr".to_string())
            .spawn(move || {
                audio_manager_thread(cmd_rx, thread_events, thread_trackers, init_tx);
            })
            .map_err(|e| {
                PlatformError::InitializationFailed(format!(
                    "failed to spawn WASAPI manager thread: {e}"
                ))
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                mgr_tx: Mutex::new(cmd_tx),
                mgr_thread: Mutex::new(Some(join)),
                event_tx: Mutex::new(event_tx),
                event_rx: Mutex::new(event_rx),
                trackers,
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                Err(PlatformError::InitializationFailed(
                    "WASAPI manager thread exited unexpectedly during startup".to_string(),
                ))
            }
        }
    }

    fn clone_event_tx(&self) -> mpsc::Sender<PlatformEvent> {
        match self.event_tx.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn start_input_stream(
        &self,
        direction: AudioDeviceDirection,
        config: StreamConfig,
        producer: rtrb::Producer<f32>,
    ) -> Result<StreamHandle, PlatformError> {
        let (start_tx, start_rx) =
            mpsc::sync_channel::<Result<StreamStartupInfo, PlatformError>>(1);
        let shared = StreamSharedState::new(config.target_sample_rate.max(8_000));
        let thread_shared = shared.clone();
        let event_tx = self.clone_event_tx();
        let default_gen = match direction {
            AudioDeviceDirection::Capture => self.trackers.capture_default_gen.clone(),
            AudioDeviceDirection::Loopback | AudioDeviceDirection::Render => {
                self.trackers.render_default_gen.clone()
            }
        };

        let thread_name = match direction {
            AudioDeviceDirection::Capture => "platform-win-capture",
            AudioDeviceDirection::Loopback => "platform-win-loopback",
            AudioDeviceDirection::Render => "platform-win-render",
        };

        let join = thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                run_capture_stream_thread(
                    direction,
                    config,
                    producer,
                    thread_shared,
                    event_tx,
                    default_gen,
                    start_tx,
                );
            })
            .map_err(|e| {
                PlatformError::StreamFailed(format!("failed to spawn {thread_name} thread: {e}"))
            })?;

        match start_rx.recv() {
            Ok(Ok(info)) => Ok(StreamHandle::new(
                direction,
                info.device_id,
                info.device_name,
                info.stream_channels,
                info.device_channels,
                shared,
                join,
            )),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                Err(PlatformError::StreamFailed(format!(
                    "{thread_name} exited unexpectedly during startup"
                )))
            }
        }
    }
}

impl Drop for WinAudioBackend {
    fn drop(&mut self) {
        if let Ok(tx) = self.mgr_tx.lock() {
            let _ = tx.send(AudioManagerCommand::Shutdown);
        }
        if let Ok(mut guard) = self.mgr_thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

impl AudioBackend for WinAudioBackend {
    fn enumerate_devices(&self) -> Result<DeviceInventory, PlatformError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let tx = self.mgr_tx.lock().map_err(|_| {
                PlatformError::Backend("WASAPI manager command channel lock poisoned".to_string())
            })?;
            tx.send(AudioManagerCommand::Enumerate(reply_tx))
                .map_err(|_| {
                    PlatformError::Backend("WASAPI manager thread is no longer running".to_string())
                })?;
        }
        reply_rx.recv().map_err(|_| {
            PlatformError::Backend("WASAPI manager thread failed to reply".to_string())
        })?
    }

    fn start_capture_stream(
        &self,
        config: StreamConfig,
        producer: rtrb::Producer<f32>,
    ) -> Result<StreamHandle, PlatformError> {
        self.start_input_stream(AudioDeviceDirection::Capture, config, producer)
    }

    fn start_loopback_stream(
        &self,
        config: StreamConfig,
        producer: rtrb::Producer<f32>,
    ) -> Result<StreamHandle, PlatformError> {
        self.start_input_stream(AudioDeviceDirection::Loopback, config, producer)
    }

    fn start_render_stream(
        &self,
        config: StreamConfig,
        consumer: rtrb::Consumer<f32>,
    ) -> Result<StreamHandle, PlatformError> {
        let (start_tx, start_rx) =
            mpsc::sync_channel::<Result<StreamStartupInfo, PlatformError>>(1);
        let shared = StreamSharedState::new(config.target_sample_rate.max(8_000));
        let thread_shared = shared.clone();
        let event_tx = self.clone_event_tx();
        let default_gen = self.trackers.render_default_gen.clone();

        let join = thread::Builder::new()
            .name("platform-win-render".to_string())
            .spawn(move || {
                run_render_stream_thread(
                    config,
                    consumer,
                    thread_shared,
                    event_tx,
                    default_gen,
                    start_tx,
                );
            })
            .map_err(|e| {
                PlatformError::StreamFailed(format!("failed to spawn render thread: {e}"))
            })?;

        match start_rx.recv() {
            Ok(Ok(info)) => Ok(StreamHandle::new(
                AudioDeviceDirection::Render,
                info.device_id,
                info.device_name,
                info.stream_channels,
                info.device_channels,
                shared,
                join,
            )),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                Err(PlatformError::StreamFailed(
                    "platform-win-render exited unexpectedly during startup".to_string(),
                ))
            }
        }
    }

    fn poll_events(&self) -> Vec<PlatformEvent> {
        let mut events = Vec::new();
        let rx = match self.event_rx.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        events
    }
}

fn audio_manager_thread(
    cmd_rx: mpsc::Receiver<AudioManagerCommand>,
    event_tx: mpsc::Sender<PlatformEvent>,
    trackers: HotplugTrackers,
    init_tx: mpsc::SyncSender<Result<(), PlatformError>>,
) {
    let _com = match ComMtaGuard::init() {
        Ok(guard) => guard,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let enumerator = match DeviceEnumerator::new() {
        Ok(en) => en,
        Err(err) => {
            let _ = init_tx.send(Err(PlatformError::InitializationFailed(format!(
                "failed to create WASAPI DeviceEnumerator: {err}"
            ))));
            return;
        }
    };

    // Keep registration alive for the entire lifetime of this manager thread.
    let _notification_guard = register_hotplug_callbacks(&enumerator, event_tx, trackers);

    let _ = init_tx.send(Ok(()));

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            AudioManagerCommand::Enumerate(reply_tx) => {
                let res = enumerate_devices_on_mta(&enumerator);
                let _ = reply_tx.send(res);
            }
            AudioManagerCommand::Shutdown => break,
        }
    }
}

fn register_hotplug_callbacks(
    enumerator: &DeviceEnumerator,
    event_tx: mpsc::Sender<PlatformEvent>,
    trackers: HotplugTrackers,
) -> Option<wasapi::DeviceEventRegistration> {
    let mut callbacks = DeviceEventCallbacks::new();
    let tx_shared = Arc::new(Mutex::new(event_tx));

    {
        let tx = tx_shared.clone();
        let change_gen = trackers.device_change_gen.clone();
        callbacks.set_device_added_callback(move |id| {
            change_gen.fetch_add(1, Ordering::Release);
            if let Ok(guard) = tx.lock() {
                let _ = guard.send(PlatformEvent::DeviceAdded(id));
            }
        });
    }

    {
        let tx = tx_shared.clone();
        let change_gen = trackers.device_change_gen.clone();
        callbacks.set_device_removed_callback(move |id| {
            change_gen.fetch_add(1, Ordering::Release);
            if let Ok(guard) = tx.lock() {
                let _ = guard.send(PlatformEvent::DeviceRemoved(id));
            }
        });
    }

    {
        let tx = tx_shared.clone();
        let change_gen = trackers.device_change_gen.clone();
        callbacks.set_device_state_callback(move |id, state| {
            change_gen.fetch_add(1, Ordering::Release);
            if let Ok(guard) = tx.lock() {
                let ev = match state {
                    DeviceState::Active => PlatformEvent::DeviceAdded(id),
                    DeviceState::Disabled | DeviceState::NotPresent | DeviceState::Unplugged => {
                        PlatformEvent::DeviceRemoved(id)
                    }
                };
                let _ = guard.send(ev);
            }
        });
    }

    {
        let tx = tx_shared;
        let cap_gen = trackers.capture_default_gen;
        let ren_gen = trackers.render_default_gen;
        callbacks.set_default_device_callback(move |dir, role, device_id| {
            // Track Console role (matches DeviceEnumerator::get_default_device).
            if role != Role::Console {
                return;
            }
            let mapped = match dir {
                Direction::Capture => {
                    cap_gen.fetch_add(1, Ordering::Release);
                    AudioDeviceDirection::Capture
                }
                Direction::Render => {
                    ren_gen.fetch_add(1, Ordering::Release);
                    AudioDeviceDirection::Render
                }
            };
            if let Ok(guard) = tx.lock() {
                let _ = guard.send(PlatformEvent::DefaultDeviceChanged {
                    direction: mapped,
                    device_id,
                });
            }
        });
    }

    match enumerator.register_notification_callback(callbacks) {
        Ok(reg) => Some(reg),
        Err(err) => {
            warn!("failed to register WASAPI IMMNotificationClient hotplug callbacks: {err}");
            None
        }
    }
}

fn enumerate_devices_on_mta(
    enumerator: &DeviceEnumerator,
) -> Result<DeviceInventory, PlatformError> {
    let capture_devices = enumerate_direction(enumerator, Direction::Capture);
    let render_devices = enumerate_direction(enumerator, Direction::Render);
    let detected_vb_cable = select_vb_cable_render_device(&render_devices);

    Ok(DeviceInventory {
        capture_devices,
        render_devices,
        detected_vb_cable,
    })
}

fn enumerate_direction(enumerator: &DeviceEnumerator, dir: Direction) -> Vec<AudioDeviceInfo> {
    let default_id = enumerator
        .get_default_device(dir)
        .ok()
        .and_then(|dev| dev.get_id().ok());

    let collection = match enumerator.get_device_collection(dir) {
        Ok(col) => col,
        Err(err) => {
            debug!("failed to enumerate {dir:?} audio endpoints (may be zero devices): {err}");
            return Vec::new();
        }
    };

    let mapped_dir = match dir {
        Direction::Capture => AudioDeviceDirection::Capture,
        Direction::Render => AudioDeviceDirection::Render,
    };

    let mut out = Vec::new();
    for dev_res in &collection {
        let dev = match dev_res {
            Ok(d) => d,
            Err(err) => {
                debug!("skipping unreadable {dir:?} endpoint during enumeration: {err}");
                continue;
            }
        };

        let id = match dev.get_id() {
            Ok(id) => id,
            Err(_) => continue,
        };

        let name = dev
            .get_friendlyname()
            .or_else(|_| dev.get_description())
            .unwrap_or_else(|_| id.clone());

        let (sample_rate, channels) = query_device_format(&dev);
        let is_default = default_id.as_deref() == Some(id.as_str());
        let is_virtual_cable = is_vb_cable_name(&name);

        out.push(AudioDeviceInfo {
            id,
            name,
            direction: mapped_dir,
            is_default,
            is_virtual_cable,
            sample_rate,
            channels,
        });
    }

    out
}

fn query_device_format(dev: &Device) -> (u32, u16) {
    if let Ok(fmt) = dev.get_device_format() {
        return (fmt.get_samplespersec(), fmt.get_nchannels());
    }
    if let Ok(client) = dev.get_iaudioclient()
        && let Ok(fmt) = client.get_mixformat()
    {
        return (fmt.get_samplespersec(), fmt.get_nchannels());
    }
    (48_000, 2)
}

struct StreamStartupInfo {
    device_id: String,
    device_name: String,
    stream_channels: u16,
    device_channels: u16,
}

struct OpenedStream {
    client: AudioClient,
    event_handle: Option<Handle>,
    sample_rate: u32,
    device_channels: usize,
    stream_channels: usize,
    bytes_per_frame: usize,
    encoding: PcmEncoding,
    buffer_frames: usize,
    device_id: String,
    device_name: String,
}

fn open_stream_client(
    enumerator: &DeviceEnumerator,
    direction: AudioDeviceDirection,
    config: &StreamConfig,
    allow_fallback: bool,
) -> Result<OpenedStream, PlatformError> {
    let (endpoint_dir, stream_dir) = match direction {
        AudioDeviceDirection::Capture => (Direction::Capture, Direction::Capture),
        AudioDeviceDirection::Loopback => (Direction::Render, Direction::Capture),
        AudioDeviceDirection::Render => (Direction::Render, Direction::Render),
    };

    let device = resolve_device(enumerator, direction, endpoint_dir, config, allow_fallback)?;
    let device_id = device
        .get_id()
        .unwrap_or_else(|_| config.device_id.clone().unwrap_or_default());
    let device_name = device
        .get_friendlyname()
        .or_else(|_| device.get_description())
        .unwrap_or_else(|_| device_id.clone());

    let probe_client = device.get_iaudioclient().map_err(|e| {
        PlatformError::StreamFailed(format!(
            "failed to activate IAudioClient for '{device_name}': {e}"
        ))
    })?;
    let mix_format = probe_client.get_mixformat().map_err(|e| {
        PlatformError::StreamFailed(format!(
            "failed to query mix format for '{device_name}': {e}"
        ))
    })?;
    drop(probe_client);

    let device_channels = usize::from(mix_format.get_nchannels().max(1));
    let stream_channels = usize::from(config.channels.max(1));
    let target_rate = if config.target_sample_rate == 0 {
        mix_format.get_samplespersec().max(8_000)
    } else {
        config.target_sample_rate
    };
    let buffer_duration_hns = i64::from(config.buffer_ms.clamp(5, 100)) * 10_000;

    let preferred_format = WaveFormat::new(
        32,
        32,
        SampleType::Float,
        target_rate as usize,
        device_channels,
        Some(mix_format.get_dwchannelmask()),
    );

    let attempts: [(StreamMode, &WaveFormat); 4] = [
        (
            StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns,
            },
            &preferred_format,
        ),
        (
            StreamMode::EventsShared {
                autoconvert: false,
                buffer_duration_hns,
            },
            &mix_format,
        ),
        (
            StreamMode::PollingShared {
                autoconvert: true,
                buffer_duration_hns,
            },
            &preferred_format,
        ),
        (
            StreamMode::PollingShared {
                autoconvert: false,
                buffer_duration_hns,
            },
            &mix_format,
        ),
    ];

    let mut last_err: Option<WasapiError> = None;
    let mut initialized: Option<(AudioClient, WaveFormat, bool)> = None;

    for (mode, fmt) in attempts {
        let mut client = match device.get_iaudioclient() {
            Ok(c) => c,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        match client.initialize_client(fmt, stream_dir, mode, None) {
            Ok(()) => {
                let is_events = matches!(mode, StreamMode::EventsShared { .. });
                initialized = Some((client, fmt.clone(), is_events));
                break;
            }
            Err(e) => {
                debug!(
                    "WASAPI initialize_client attempt ({mode:?}, {fmt}) failed on '{device_name}': {e}"
                );
                last_err = Some(e);
            }
        }
    }

    let (client, active_fmt, is_events) = initialized.ok_or_else(|| {
        PlatformError::StreamFailed(format!(
            "failed to initialize WASAPI stream on '{device_name}': {}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".to_string())
        ))
    })?;

    let encoding = parse_pcm_encoding(&active_fmt)?;
    let event_handle = if is_events {
        Some(client.set_get_eventhandle().map_err(|e| {
            PlatformError::StreamFailed(format!(
                "failed to bind WASAPI event handle on '{device_name}': {e}"
            ))
        })?)
    } else {
        None
    };

    let buffer_frames = client
        .get_buffer_size()
        .map(|f| f as usize)
        .unwrap_or_else(|_| (active_fmt.get_samplespersec() as usize / 50).max(480));
    let actual_device_channels = usize::from(active_fmt.get_nchannels().max(1));
    let bytes_per_frame = (active_fmt.get_blockalign() as usize)
        .max(actual_device_channels * encoding.bytes_per_sample());

    Ok(OpenedStream {
        client,
        event_handle,
        sample_rate: active_fmt.get_samplespersec(),
        device_channels: actual_device_channels,
        stream_channels,
        bytes_per_frame,
        encoding,
        buffer_frames,
        device_id,
        device_name,
    })
}

fn resolve_device(
    enumerator: &DeviceEnumerator,
    requested_dir: AudioDeviceDirection,
    endpoint_dir: Direction,
    config: &StreamConfig,
    allow_fallback: bool,
) -> Result<Device, PlatformError> {
    if let Some(ref wanted_id) = config.device_id {
        match enumerator.get_device(wanted_id) {
            Ok(dev) => {
                let dir_ok = dev.get_direction() == endpoint_dir;
                let active_ok = matches!(dev.get_state(), Ok(DeviceState::Active));
                if dir_ok && active_ok {
                    return Ok(dev);
                }
                if !allow_fallback || !config.fallback_to_default {
                    return Err(PlatformError::DeviceNotFound(format!(
                        "device '{wanted_id}' is inactive or wrong direction"
                    )));
                }
            }
            Err(err) => {
                if !allow_fallback || !config.fallback_to_default {
                    return Err(PlatformError::DeviceNotFound(format!(
                        "device '{wanted_id}' unavailable: {err}"
                    )));
                }
            }
        }
    }

    enumerator
        .get_default_device(endpoint_dir)
        .map_err(|_| PlatformError::NoAudioDevices(requested_dir))
}

fn parse_pcm_encoding(fmt: &WaveFormat) -> Result<PcmEncoding, PlatformError> {
    let sample_type = fmt
        .get_subformat()
        .map_err(|e| PlatformError::StreamFailed(format!("unsupported WASAPI subformat: {e}")))?;
    let bits = fmt.get_bitspersample();
    match (sample_type, bits) {
        (SampleType::Float, 32) => Ok(PcmEncoding::Float32),
        (SampleType::Int, 16) => Ok(PcmEncoding::Int16),
        (SampleType::Int, 32) => Ok(PcmEncoding::Int32),
        _ => Err(PlatformError::StreamFailed(format!(
            "unsupported WASAPI sample layout: {sample_type:?} {bits}-bit"
        ))),
    }
}

enum LoopExit {
    Stopped,
    DefaultChanged,
    WasapiErr(WasapiError),
}

struct RtBuffers {
    raw_bytes: Vec<u8>,
    stream_scratch: Vec<f32>,
    silence_chunk: Vec<f32>,
    max_frames: usize,
}

impl RtBuffers {
    fn allocate_for(opened: &OpenedStream) -> Self {
        let max_frames = opened
            .buffer_frames
            .saturating_mul(2)
            .max((opened.sample_rate as usize / 5).max(960));
        let silence_frames = (opened.sample_rate as usize / 100).max(1);
        Self {
            raw_bytes: vec![0u8; max_frames * opened.bytes_per_frame],
            stream_scratch: vec![0.0_f32; max_frames * opened.stream_channels],
            silence_chunk: vec![0.0_f32; silence_frames * opened.stream_channels],
            max_frames,
        }
    }

    fn ensure_capacity_for(&mut self, opened: &OpenedStream) {
        let needed_frames = opened
            .buffer_frames
            .saturating_mul(2)
            .max((opened.sample_rate as usize / 5).max(960));
        let needed_bytes = needed_frames * opened.bytes_per_frame;
        let needed_samples = needed_frames * opened.stream_channels;
        let silence_samples = (opened.sample_rate as usize / 100).max(1) * opened.stream_channels;

        if self.raw_bytes.len() < needed_bytes {
            self.raw_bytes.resize(needed_bytes, 0);
        }
        if self.stream_scratch.len() < needed_samples {
            self.stream_scratch.resize(needed_samples, 0.0);
        }
        if self.silence_chunk.len() != silence_samples {
            self.silence_chunk.resize(silence_samples, 0.0);
            self.silence_chunk.fill(0.0);
        }
        self.max_frames = needed_frames;
    }
}

fn run_capture_stream_thread(
    direction: AudioDeviceDirection,
    config: StreamConfig,
    mut producer: rtrb::Producer<f32>,
    shared: StreamSharedState,
    event_tx: mpsc::Sender<PlatformEvent>,
    default_gen: Arc<AtomicU64>,
    start_tx: mpsc::SyncSender<Result<StreamStartupInfo, PlatformError>>,
) {
    let _com = match ComMtaGuard::init() {
        Ok(g) => g,
        Err(err) => {
            shared.set_status(StreamStatus::Error);
            let _ = start_tx.send(Err(err));
            return;
        }
    };

    let enumerator = match DeviceEnumerator::new() {
        Ok(en) => en,
        Err(err) => {
            shared.set_status(StreamStatus::Error);
            let _ = start_tx.send(Err(PlatformError::InitializationFailed(format!(
                "failed to create WASAPI DeviceEnumerator on stream thread: {err}"
            ))));
            return;
        }
    };

    let track_default = config.device_id.is_none();
    let mut last_default_gen = default_gen.load(Ordering::Acquire);

    let mut opened = match open_stream_client(&enumerator, direction, &config, false) {
        Ok(s) => s,
        Err(err) => {
            shared.set_status(StreamStatus::Error);
            let _ = start_tx.send(Err(err));
            return;
        }
    };

    let mut capture_client = match opened.client.get_audiocaptureclient() {
        Ok(c) => c,
        Err(err) => {
            shared.set_status(StreamStatus::Error);
            let _ = start_tx.send(Err(PlatformError::StreamFailed(format!(
                "failed to acquire IAudioCaptureClient: {err}"
            ))));
            return;
        }
    };

    if let Err(err) = opened.client.start_stream() {
        shared.set_status(StreamStatus::Error);
        let _ = start_tx.send(Err(PlatformError::StreamFailed(format!(
            "failed to start WASAPI capture stream: {err}"
        ))));
        return;
    }

    shared.set_sample_rate(opened.sample_rate);
    shared.set_status(StreamStatus::Running);

    let mut buffers = RtBuffers::allocate_for(&opened);

    info!(
        direction = ?direction,
        device = %opened.device_name,
        sample_rate = opened.sample_rate,
        device_channels = opened.device_channels,
        stream_channels = opened.stream_channels,
        "started WASAPI capture stream"
    );

    let _ = start_tx.send(Ok(StreamStartupInfo {
        device_id: opened.device_id.clone(),
        device_name: opened.device_name.clone(),
        stream_channels: opened.stream_channels as u16,
        device_channels: opened.device_channels as u16,
    }));

    let is_loopback = direction == AudioDeviceDirection::Loopback;

    loop {
        let exit = capture_rt_loop(
            is_loopback,
            &opened,
            &capture_client,
            &mut producer,
            &mut buffers,
            &shared,
            track_default,
            &default_gen,
            last_default_gen,
        );

        let _ = opened.client.stop_stream();

        match exit {
            LoopExit::Stopped => break,
            LoopExit::DefaultChanged => {
                info!(
                    direction = ?direction,
                    "default audio device changed; recovering WASAPI stream"
                );
            }
            LoopExit::WasapiErr(err) => {
                let msg = format!(
                    "{direction:?} stream interrupted on '{}': {err}",
                    opened.device_name
                );
                warn!("{msg}");
                let _ = event_tx.send(PlatformEvent::StreamError(msg));
            }
        }

        // Drop invalidated COM interfaces before attempting recovery.
        drop(capture_client);
        drop(opened);

        shared.set_status(StreamStatus::Recovering);

        let Some((reopened, new_cap)) = recover_capture_stream(
            &enumerator,
            direction,
            &config,
            &shared,
            is_loopback,
            &mut producer,
            &buffers.silence_chunk,
        ) else {
            break;
        };

        opened = reopened;
        capture_client = new_cap;
        last_default_gen = default_gen.load(Ordering::Acquire);
        buffers.ensure_capacity_for(&opened);
        shared.set_sample_rate(opened.sample_rate);
        shared.set_status(StreamStatus::Running);

        info!(
            direction = ?direction,
            device = %opened.device_name,
            sample_rate = opened.sample_rate,
            "recovered WASAPI capture stream"
        );
        let _ = event_tx.send(PlatformEvent::StreamRecovered {
            direction,
            sample_rate: opened.sample_rate,
            channels: opened.stream_channels as u16,
        });
    }

    shared.set_status(StreamStatus::Stopped);
}

/// Real-time inner capture/loopback loop: ZERO mutexes, ZERO heap allocations, ZERO panics.
#[allow(clippy::too_many_arguments)]
fn capture_rt_loop(
    is_loopback: bool,
    opened: &OpenedStream,
    capture_client: &AudioCaptureClient,
    producer: &mut rtrb::Producer<f32>,
    buffers: &mut RtBuffers,
    shared: &StreamSharedState,
    track_default: bool,
    default_gen: &AtomicU64,
    last_default_gen: u64,
) -> LoopExit {
    let wait_ms = if is_loopback {
        LOOPBACK_SILENCE_TIMEOUT_MS
    } else {
        STREAM_EVENT_TIMEOUT_MS
    };
    let silence_interval = Duration::from_millis(u64::from(LOOPBACK_SILENCE_TIMEOUT_MS));
    let mut last_push = Instant::now();

    loop {
        if shared.should_stop() {
            return LoopExit::Stopped;
        }
        if track_default && default_gen.load(Ordering::Acquire) != last_default_gen {
            return LoopExit::DefaultChanged;
        }

        let timed_out = match &opened.event_handle {
            Some(handle) => match handle.wait_for_event(wait_ms) {
                Ok(()) => false,
                Err(WasapiError::EventTimeout) => true,
                Err(err) => return LoopExit::WasapiErr(err),
            },
            None => {
                thread::sleep(Duration::from_millis(u64::from(wait_ms)));
                false
            }
        };

        if shared.should_stop() {
            return LoopExit::Stopped;
        }
        if track_default && default_gen.load(Ordering::Acquire) != last_default_gen {
            return LoopExit::DefaultChanged;
        }

        let mut pushed_any = false;

        loop {
            if shared.should_stop() {
                return LoopExit::Stopped;
            }
            let next_frames = match capture_client.get_next_packet_size() {
                Ok(Some(n)) => n as usize,
                Ok(None) => 0,
                Err(err) => return LoopExit::WasapiErr(err),
            };
            if next_frames == 0 {
                break;
            }

            let read_bytes = next_frames.saturating_mul(opened.bytes_per_frame);
            if read_bytes == 0 || read_bytes > buffers.raw_bytes.len() {
                // Drain/reset via recovery if WASAPI ever reports a malformed packet size.
                return LoopExit::WasapiErr(WasapiError::DataLengthTooShort {
                    received: buffers.raw_bytes.len(),
                    expected: read_bytes,
                });
            }

            let (frames_read, info) =
                match capture_client.read_from_device(&mut buffers.raw_bytes[..read_bytes]) {
                    Ok(res) => res,
                    Err(err) => return LoopExit::WasapiErr(err),
                };

            let frames_read = frames_read as usize;
            if frames_read == 0 {
                break;
            }

            let out_samples = frames_read
                .saturating_mul(opened.stream_channels)
                .min(buffers.stream_scratch.len());

            if info.flags.silent {
                buffers.stream_scratch[..out_samples].fill(0.0_f32);
                let _ = producer.push_partial_slice(&buffers.stream_scratch[..out_samples]);
            } else {
                let actual_bytes = frames_read
                    .saturating_mul(opened.bytes_per_frame)
                    .min(buffers.raw_bytes.len());
                let written = pcm_bytes_to_stream_f32(
                    &buffers.raw_bytes[..actual_bytes],
                    opened.encoding,
                    opened.device_channels,
                    opened.stream_channels,
                    &mut buffers.stream_scratch[..out_samples],
                );
                let _ = producer.push_partial_slice(&buffers.stream_scratch[..written]);
            }

            pushed_any = true;
            last_push = Instant::now();
        }

        if is_loopback && !pushed_any && (timed_out || last_push.elapsed() >= silence_interval) {
            let _ = producer.push_partial_slice(&buffers.silence_chunk);
            last_push = Instant::now();
        }
    }
}

fn recover_capture_stream(
    enumerator: &DeviceEnumerator,
    direction: AudioDeviceDirection,
    config: &StreamConfig,
    shared: &StreamSharedState,
    is_loopback: bool,
    producer: &mut rtrb::Producer<f32>,
    silence_chunk: &[f32],
) -> Option<(OpenedStream, AudioCaptureClient)> {
    let mut backoff_ms = RECOVERY_INITIAL_BACKOFF_MS;
    let mut attempts: u32 = 0;

    while !shared.should_stop() {
        sleep_with_stop_check(
            backoff_ms,
            shared,
            is_loopback.then_some((producer, silence_chunk)),
        );
        if shared.should_stop() {
            return None;
        }

        attempts = attempts.saturating_add(1);
        let allow_fallback = attempts >= FALLBACK_AFTER_ATTEMPTS;

        if let Ok(opened) = open_stream_client(enumerator, direction, config, allow_fallback)
            && let Ok(cap) = opened.client.get_audiocaptureclient()
            && opened.client.start_stream().is_ok()
        {
            return Some((opened, cap));
        }

        backoff_ms = (backoff_ms.saturating_mul(2)).min(RECOVERY_MAX_BACKOFF_MS);
    }

    None
}

fn run_render_stream_thread(
    config: StreamConfig,
    mut consumer: rtrb::Consumer<f32>,
    shared: StreamSharedState,
    event_tx: mpsc::Sender<PlatformEvent>,
    default_gen: Arc<AtomicU64>,
    start_tx: mpsc::SyncSender<Result<StreamStartupInfo, PlatformError>>,
) {
    let _com = match ComMtaGuard::init() {
        Ok(g) => g,
        Err(err) => {
            shared.set_status(StreamStatus::Error);
            let _ = start_tx.send(Err(err));
            return;
        }
    };

    let enumerator = match DeviceEnumerator::new() {
        Ok(en) => en,
        Err(err) => {
            shared.set_status(StreamStatus::Error);
            let _ = start_tx.send(Err(PlatformError::InitializationFailed(format!(
                "failed to create WASAPI DeviceEnumerator on render thread: {err}"
            ))));
            return;
        }
    };

    let track_default = config.device_id.is_none();
    let mut last_default_gen = default_gen.load(Ordering::Acquire);

    let mut opened =
        match open_stream_client(&enumerator, AudioDeviceDirection::Render, &config, false) {
            Ok(s) => s,
            Err(err) => {
                shared.set_status(StreamStatus::Error);
                let _ = start_tx.send(Err(err));
                return;
            }
        };

    let mut render_client = match opened.client.get_audiorenderclient() {
        Ok(c) => c,
        Err(err) => {
            shared.set_status(StreamStatus::Error);
            let _ = start_tx.send(Err(PlatformError::StreamFailed(format!(
                "failed to acquire IAudioRenderClient: {err}"
            ))));
            return;
        }
    };

    let mut buffers = RtBuffers::allocate_for(&opened);

    if let Err(err) = prefill_and_start_render(&opened, &render_client, &mut buffers) {
        shared.set_status(StreamStatus::Error);
        let _ = start_tx.send(Err(PlatformError::StreamFailed(format!(
            "failed to start WASAPI render stream: {err}"
        ))));
        return;
    }

    shared.set_sample_rate(opened.sample_rate);
    shared.set_status(StreamStatus::Running);

    info!(
        device = %opened.device_name,
        sample_rate = opened.sample_rate,
        device_channels = opened.device_channels,
        stream_channels = opened.stream_channels,
        "started WASAPI render stream"
    );

    let _ = start_tx.send(Ok(StreamStartupInfo {
        device_id: opened.device_id.clone(),
        device_name: opened.device_name.clone(),
        stream_channels: opened.stream_channels as u16,
        device_channels: opened.device_channels as u16,
    }));

    loop {
        let exit = render_rt_loop(
            &opened,
            &render_client,
            &mut consumer,
            &mut buffers,
            &shared,
            track_default,
            &default_gen,
            last_default_gen,
        );

        let _ = opened.client.stop_stream();

        match exit {
            LoopExit::Stopped => break,
            LoopExit::DefaultChanged => {
                info!("default render device changed; recovering WASAPI render stream");
            }
            LoopExit::WasapiErr(err) => {
                let msg = format!(
                    "Render stream interrupted on '{}': {err}",
                    opened.device_name
                );
                warn!("{msg}");
                let _ = event_tx.send(PlatformEvent::StreamError(msg));
            }
        }

        drop(render_client);
        drop(opened);

        shared.set_status(StreamStatus::Recovering);

        let Some((reopened, new_ren)) =
            recover_render_stream(&enumerator, &config, &shared, &mut buffers)
        else {
            break;
        };

        opened = reopened;
        render_client = new_ren;
        last_default_gen = default_gen.load(Ordering::Acquire);
        shared.set_sample_rate(opened.sample_rate);
        shared.set_status(StreamStatus::Running);

        info!(
            device = %opened.device_name,
            sample_rate = opened.sample_rate,
            "recovered WASAPI render stream"
        );
        let _ = event_tx.send(PlatformEvent::StreamRecovered {
            direction: AudioDeviceDirection::Render,
            sample_rate: opened.sample_rate,
            channels: opened.stream_channels as u16,
        });
    }

    shared.set_status(StreamStatus::Stopped);
}

fn prefill_and_start_render(
    opened: &OpenedStream,
    render_client: &AudioRenderClient,
    buffers: &mut RtBuffers,
) -> Result<(), WasapiError> {
    let avail = opened.client.get_available_space_in_frames()? as usize;
    let frames = avail.min(buffers.max_frames);
    if frames > 0 {
        let bytes = frames * opened.bytes_per_frame;
        if bytes <= buffers.raw_bytes.len() {
            buffers.raw_bytes[..bytes].fill(0);
            let silent = BufferFlags {
                silent: true,
                ..BufferFlags::none()
            };
            render_client.write_to_device(&buffers.raw_bytes[..bytes], Some(silent))?;
        }
    }
    opened.client.start_stream()
}

/// Real-time inner render loop: ZERO mutexes, ZERO heap allocations, ZERO panics.
#[allow(clippy::too_many_arguments)]
fn render_rt_loop(
    opened: &OpenedStream,
    render_client: &AudioRenderClient,
    consumer: &mut rtrb::Consumer<f32>,
    buffers: &mut RtBuffers,
    shared: &StreamSharedState,
    track_default: bool,
    default_gen: &AtomicU64,
    last_default_gen: u64,
) -> LoopExit {
    loop {
        if shared.should_stop() {
            return LoopExit::Stopped;
        }
        if track_default && default_gen.load(Ordering::Acquire) != last_default_gen {
            return LoopExit::DefaultChanged;
        }

        match &opened.event_handle {
            Some(handle) => match handle.wait_for_event(STREAM_EVENT_TIMEOUT_MS) {
                Ok(()) | Err(WasapiError::EventTimeout) => {}
                Err(err) => return LoopExit::WasapiErr(err),
            },
            None => thread::sleep(Duration::from_millis(u64::from(
                LOOPBACK_SILENCE_TIMEOUT_MS,
            ))),
        }

        if shared.should_stop() {
            return LoopExit::Stopped;
        }
        if track_default && default_gen.load(Ordering::Acquire) != last_default_gen {
            return LoopExit::DefaultChanged;
        }

        let avail_frames = match opened.client.get_available_space_in_frames() {
            Ok(f) => f as usize,
            Err(err) => return LoopExit::WasapiErr(err),
        };
        let frames = avail_frames.min(buffers.max_frames);
        if frames == 0 {
            continue;
        }

        let needed_samples = frames.saturating_mul(opened.stream_channels);
        if needed_samples > buffers.stream_scratch.len() {
            continue;
        }

        let (_popped, remainder) =
            consumer.pop_partial_slice(&mut buffers.stream_scratch[..needed_samples]);
        remainder.fill(0.0_f32);

        let written_bytes = stream_f32_to_pcm_bytes(
            &buffers.stream_scratch[..needed_samples],
            opened.encoding,
            opened.stream_channels,
            opened.device_channels,
            &mut buffers.raw_bytes,
        );

        if written_bytes > 0
            && let Err(err) =
                render_client.write_to_device(&buffers.raw_bytes[..written_bytes], None)
        {
            return LoopExit::WasapiErr(err);
        }
    }
}

fn recover_render_stream(
    enumerator: &DeviceEnumerator,
    config: &StreamConfig,
    shared: &StreamSharedState,
    buffers: &mut RtBuffers,
) -> Option<(OpenedStream, AudioRenderClient)> {
    let mut backoff_ms = RECOVERY_INITIAL_BACKOFF_MS;
    let mut attempts: u32 = 0;

    while !shared.should_stop() {
        sleep_with_stop_check(backoff_ms, shared, None);
        if shared.should_stop() {
            return None;
        }

        attempts = attempts.saturating_add(1);
        let allow_fallback = attempts >= FALLBACK_AFTER_ATTEMPTS;

        if let Ok(opened) = open_stream_client(
            enumerator,
            AudioDeviceDirection::Render,
            config,
            allow_fallback,
        ) && let Ok(ren) = opened.client.get_audiorenderclient()
        {
            buffers.ensure_capacity_for(&opened);
            if prefill_and_start_render(&opened, &ren, buffers).is_ok() {
                return Some((opened, ren));
            }
        }

        backoff_ms = (backoff_ms.saturating_mul(2)).min(RECOVERY_MAX_BACKOFF_MS);
    }

    None
}

fn sleep_with_stop_check(
    total_ms: u64,
    shared: &StreamSharedState,
    mut loopback_silence: Option<(&mut rtrb::Producer<f32>, &[f32])>,
) {
    let mut remaining = total_ms;
    while remaining > 0 && !shared.should_stop() {
        let slice = remaining.min(RECOVERY_SLEEP_SLICE_MS);
        thread::sleep(Duration::from_millis(slice));
        remaining -= slice;

        // Keep loopback pipeline clock alive with silence during brief device switches.
        if let Some((ref mut prod, silence)) = loopback_silence {
            let _ = prod.push_partial_slice(silence);
        }
    }
}

// ============================================================================
// Global Hotkeys (Win32 dedicated message-pump thread)
// ============================================================================

enum HotkeyCommand {
    Register {
        hotkey: HotKey,
        canonical: String,
        action: HotkeyAction,
        reply: mpsc::SyncSender<Result<(), PlatformError>>,
    },
    UnregisterAction {
        action: HotkeyAction,
        reply: mpsc::SyncSender<Result<(), PlatformError>>,
    },
    Clear {
        reply: mpsc::SyncSender<()>,
    },
    Shutdown,
}

/// Windows global hotkey backend running a dedicated Win32 message-pump thread.
///
/// Decoupled from `eframe`'s main window loop so global hotkeys remain active even when the
/// application window is minimized to the system tray.
pub struct WinHotkeyBackend {
    cmd_tx: mpsc::Sender<HotkeyCommand>,
    action_rx: Mutex<mpsc::Receiver<HotkeyAction>>,
    pump_thread_id: u32,
    pump_handle: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for WinHotkeyBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinHotkeyBackend")
            .field("pump_thread_id", &self.pump_thread_id)
            .finish_non_exhaustive()
    }
}

impl WinHotkeyBackend {
    /// Spawns the dedicated Win32 hotkey message-pump thread and initializes
    /// [`GlobalHotKeyManager`].
    pub fn new() -> Result<Self, PlatformError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<HotkeyCommand>();
        let (action_tx, action_rx) = mpsc::channel::<HotkeyAction>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<u32, PlatformError>>(1);

        let handle = thread::Builder::new()
            .name("platform-win-hotkeys".to_string())
            .spawn(move || {
                hotkey_pump_thread(cmd_rx, action_tx, init_tx);
            })
            .map_err(|e| {
                PlatformError::InitializationFailed(format!(
                    "failed to spawn Win32 hotkey pump thread: {e}"
                ))
            })?;

        match init_rx.recv() {
            Ok(Ok(pump_thread_id)) => Ok(Self {
                cmd_tx,
                action_rx: Mutex::new(action_rx),
                pump_thread_id,
                pump_handle: Some(handle),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(PlatformError::InitializationFailed(
                    "Win32 hotkey pump thread exited unexpectedly during startup".to_string(),
                ))
            }
        }
    }

    fn wake_pump(&self) {
        // SAFETY: Posting WM_APP+1 to a live Win32 thread with a message queue is thread-safe.
        let _ = unsafe {
            PostThreadMessageW(self.pump_thread_id, WM_HOTKEY_WAKEUP, WPARAM(0), LPARAM(0))
        };
    }
}

impl Drop for WinHotkeyBackend {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(HotkeyCommand::Shutdown);
        self.wake_pump();
        // SAFETY: Posting WM_QUIT exits GetMessageW cleanly on the pump thread.
        let _ = unsafe { PostThreadMessageW(self.pump_thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(handle) = self.pump_handle.take() {
            let _ = handle.join();
        }
    }
}

impl HotkeyBackend for WinHotkeyBackend {
    fn register(&mut self, binding: &str, action: HotkeyAction) -> Result<(), PlatformError> {
        let canonical = Self::parse_binding(binding)?;
        let hotkey = HotKey::from_str(&canonical).map_err(|e| {
            PlatformError::InvalidHotkey(format!("failed to parse hotkey \"{binding}\": {e}"))
        })?;

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(HotkeyCommand::Register {
                hotkey,
                canonical,
                action,
                reply: reply_tx,
            })
            .map_err(|_| {
                PlatformError::HotkeyRegistrationFailed(
                    "hotkey pump thread is no longer running".to_string(),
                )
            })?;
        self.wake_pump();

        reply_rx.recv().map_err(|_| {
            PlatformError::HotkeyRegistrationFailed(
                "hotkey pump thread failed to reply".to_string(),
            )
        })?
    }

    fn unregister_action(&mut self, action: &HotkeyAction) -> Result<(), PlatformError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(HotkeyCommand::UnregisterAction {
                action: action.clone(),
                reply: reply_tx,
            })
            .map_err(|_| {
                PlatformError::HotkeyRegistrationFailed(
                    "hotkey pump thread is no longer running".to_string(),
                )
            })?;
        self.wake_pump();

        reply_rx.recv().map_err(|_| {
            PlatformError::HotkeyRegistrationFailed(
                "hotkey pump thread failed to reply".to_string(),
            )
        })?
    }

    fn clear(&mut self) {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .cmd_tx
            .send(HotkeyCommand::Clear { reply: reply_tx })
            .is_ok()
        {
            self.wake_pump();
            let _ = reply_rx.recv();
        }
    }

    fn poll_events(&self) -> Vec<HotkeyAction> {
        let mut actions = Vec::new();
        let rx = match self.action_rx.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        while let Ok(action) = rx.try_recv() {
            actions.push(action);
        }
        actions
    }

    fn parse_binding(binding: &str) -> Result<String, PlatformError> {
        let canonical = parse_hotkey_binding(binding)?;
        // Verify global-hotkey's parser also accepts our canonical form.
        HotKey::from_str(&canonical).map_err(|e| {
            PlatformError::InvalidHotkey(format!("unsupported hotkey \"{binding}\": {e}"))
        })?;
        Ok(canonical)
    }
}

fn hotkey_pump_thread(
    cmd_rx: mpsc::Receiver<HotkeyCommand>,
    action_tx: mpsc::Sender<HotkeyAction>,
    init_tx: mpsc::SyncSender<Result<u32, PlatformError>>,
) {
    let manager = match GlobalHotKeyManager::new() {
        Ok(m) => m,
        Err(err) => {
            let _ = init_tx.send(Err(PlatformError::InitializationFailed(format!(
                "failed to create GlobalHotKeyManager: {err}"
            ))));
            return;
        }
    };

    // Ensure the Win32 message queue is instantiated before publishing our thread ID.
    let mut peek_msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut peek_msg, None, 0, 0, PM_NOREMOVE);
    }
    let thread_id = unsafe { GetCurrentThreadId() };

    let mut by_id: HashMap<u32, (HotKey, HotkeyAction)> = HashMap::new();
    let mut by_action: HashMap<HotkeyAction, u32> = HashMap::new();

    let _ = init_tx.send(Ok(thread_id));

    let mut msg = MSG::default();
    loop {
        if process_hotkey_commands(&cmd_rx, &manager, &mut by_id, &mut by_action) {
            break;
        }
        drain_global_hotkey_events(&by_id, &action_tx);

        // SAFETY: Standard Win32 message loop for the thread owning GlobalHotKeyManager's HWND.
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            // 0 = WM_QUIT, -1 = error.
            break;
        }

        if msg.message != WM_HOTKEY_WAKEUP {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        drain_global_hotkey_events(&by_id, &action_tx);
    }

    // Unregister every hotkey cleanly on the owning thread before dropping GlobalHotKeyManager.
    for (_, (hk, _)) in by_id.drain() {
        let _ = manager.unregister(hk);
    }
    drop(manager);
}

/// Processes all pending commands. Returns `true` if `Shutdown` was received.
fn process_hotkey_commands(
    cmd_rx: &mpsc::Receiver<HotkeyCommand>,
    manager: &GlobalHotKeyManager,
    by_id: &mut HashMap<u32, (HotKey, HotkeyAction)>,
    by_action: &mut HashMap<HotkeyAction, u32>,
) -> bool {
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            HotkeyCommand::Register {
                hotkey,
                canonical,
                action,
                reply,
            } => {
                let res =
                    handle_register_hotkey(manager, by_id, by_action, hotkey, &canonical, action);
                let _ = reply.send(res);
            }
            HotkeyCommand::UnregisterAction { action, reply } => {
                if let Some(id) = by_action.remove(&action)
                    && let Some((hk, _)) = by_id.remove(&id)
                {
                    let res = manager.unregister(hk).map_err(|e| {
                        PlatformError::HotkeyRegistrationFailed(format!(
                            "failed to unregister hotkey: {e}"
                        ))
                    });
                    let _ = reply.send(res);
                } else {
                    let _ = reply.send(Ok(()));
                }
            }
            HotkeyCommand::Clear { reply } => {
                for (_, (hk, _)) in by_id.drain() {
                    let _ = manager.unregister(hk);
                }
                by_action.clear();
                let _ = reply.send(());
            }
            HotkeyCommand::Shutdown => return true,
        }
    }
    false
}

fn handle_register_hotkey(
    manager: &GlobalHotKeyManager,
    by_id: &mut HashMap<u32, (HotKey, HotkeyAction)>,
    by_action: &mut HashMap<HotkeyAction, u32>,
    hotkey: HotKey,
    canonical: &str,
    action: HotkeyAction,
) -> Result<(), PlatformError> {
    let new_id = hotkey.id();

    // Idempotent if this exact action already owns this exact hotkey.
    if by_action.get(&action) == Some(&new_id) {
        return Ok(());
    }

    // Prevent silently stealing a binding owned by a different action.
    if let Some((_, existing_action)) = by_id.get(&new_id)
        && existing_action != &action
    {
        return Err(PlatformError::HotkeyRegistrationFailed(format!(
            "hotkey \"{canonical}\" is already bound to {existing_action:?}"
        )));
    }

    // If this action previously had a different binding, unregister the old one first.
    let previous = by_action
        .remove(&action)
        .and_then(|old_id| by_id.remove(&old_id));
    if let Some((old_hk, _)) = previous {
        let _ = manager.unregister(old_hk);
    }

    if let Err(err) = manager.register(hotkey) {
        // Restore previous binding if new registration failed.
        if let Some((old_hk, old_action)) = previous
            && manager.register(old_hk).is_ok()
        {
            by_action.insert(old_action.clone(), old_hk.id());
            by_id.insert(old_hk.id(), (old_hk, old_action));
        }
        return Err(PlatformError::HotkeyRegistrationFailed(format!(
            "failed to register global hotkey \"{canonical}\": {err}"
        )));
    }

    by_action.insert(action.clone(), new_id);
    by_id.insert(new_id, (hotkey, action));
    Ok(())
}

fn drain_global_hotkey_events(
    by_id: &HashMap<u32, (HotKey, HotkeyAction)>,
    action_tx: &mpsc::Sender<HotkeyAction>,
) {
    let receiver = GlobalHotKeyEvent::receiver();
    while let Ok(ev) = receiver.try_recv() {
        if ev.state() == HotKeyState::Pressed
            && let Some((_, action)) = by_id.get(&ev.id())
        {
            let _ = action_tx.send(action.clone());
        }
    }
}

/// Attaches to the parent process's console if stdout is not already backed by a valid handle
/// (such as a pipe or redirected file).
///
/// Intended for `windows_subsystem = "windows"` binaries invoked with CLI flags from PowerShell
/// or `cmd.exe`. Silently ignores errors (for example, when launched from Windows Explorer with
/// no parent console).
pub fn attach_parent_console_if_available() {
    const STD_OUTPUT_HANDLE: u32 = (-11_i32) as u32;
    const FILE_TYPE_UNKNOWN: u32 = 0;
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const INVALID_HANDLE_VALUE: *mut core::ffi::c_void = (-1_isize) as *mut core::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut core::ffi::c_void;
        fn GetFileType(h_file: *mut core::ffi::c_void) -> u32;
        fn AttachConsole(dw_process_id: u32) -> i32;
    }

    // SAFETY: Standard Win32 kernel32 calls taking primitive integer/handle arguments.
    // Checking GetFileType ensures piped/redirected stdout (FILE_TYPE_PIPE / FILE_TYPE_DISK /
    // FILE_TYPE_CHAR) is preserved and never clobbered by AttachConsole.
    unsafe {
        let stdout_handle = GetStdHandle(STD_OUTPUT_HANDLE);
        let needs_attach = stdout_handle.is_null()
            || stdout_handle == INVALID_HANDLE_VALUE
            || GetFileType(stdout_handle) == FILE_TYPE_UNKNOWN;
        if needs_attach {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{create_audio_backend, create_hotkey_backend};

    #[test]
    fn windows_enumerate_devices_executes_without_panicking() {
        let backend = create_audio_backend().expect("WinAudioBackend should initialize cleanly");
        let inventory = backend
            .enumerate_devices()
            .expect("enumerate_devices should succeed even on hosts with zero devices");

        // Structural invariants on every discovered endpoint.
        for dev in &inventory.capture_devices {
            assert_eq!(dev.direction, AudioDeviceDirection::Capture);
            assert!(!dev.id.is_empty());
            assert!(dev.sample_rate > 0);
            assert!(dev.channels > 0);
        }
        for dev in &inventory.render_devices {
            assert_eq!(dev.direction, AudioDeviceDirection::Render);
            assert!(!dev.id.is_empty());
            assert!(dev.sample_rate > 0);
            assert!(dev.channels > 0);
        }
        if let Some(ref vb) = inventory.detected_vb_cable {
            assert!(vb.is_virtual_cable);
            assert_eq!(vb.direction, AudioDeviceDirection::Render);
        }
        let _events = backend.poll_events();
    }

    #[test]
    fn windows_hotkey_backend_lifecycle_and_validation() {
        // Validate WinHotkeyBackend::parse_binding agrees with global-hotkey's parser.
        let valid_samples = [
            "Ctrl+Alt+1",
            "Shift+F12",
            "Ctrl+Shift+F24",
            "Alt+Numpad0",
            "Win+Shift+R",
            "Ctrl+Space",
            "Ctrl+Alt+MediaPlayPause",
        ];
        for sample in valid_samples {
            let canonical = WinHotkeyBackend::parse_binding(sample)
                .unwrap_or_else(|e| panic!("expected valid hotkey for '{sample}': {e}"));
            assert!(
                HotKey::from_str(&canonical).is_ok(),
                "global-hotkey should parse canonical '{canonical}'"
            );
        }

        assert!(WinHotkeyBackend::parse_binding("Ctrl+Shift").is_err());
        assert!(WinHotkeyBackend::parse_binding("InvalidKey").is_err());

        // Verify WinHotkeyBackend spawns its Win32 pump thread, registers/unregisters a safe
        // uncommon chord (Ctrl+Alt+Shift+F23), and shuts down cleanly on Drop.
        let mut hotkeys = create_hotkey_backend().expect("WinHotkeyBackend should initialize");
        let action = HotkeyAction::PlayClip("test-clip-1".to_string());
        hotkeys
            .register("Ctrl+Alt+Shift+F23", action.clone())
            .expect("registering uncommon hotkey chord should succeed");
        // Re-registering same action with same chord is idempotent.
        hotkeys
            .register("Ctrl+Alt+Shift+F23", action.clone())
            .expect("idempotent re-registration should succeed");
        // Binding a different action to the same chord should fail cleanly.
        assert!(
            hotkeys
                .register("Ctrl+Alt+Shift+F23", HotkeyAction::StopAll)
                .is_err()
        );
        // Rebinding the same action to a different chord replaces cleanly.
        hotkeys
            .register("Ctrl+Alt+Shift+F24", action.clone())
            .expect("rebinding action should succeed");
        hotkeys
            .unregister_action(&action)
            .expect("unregistering action should succeed");
        hotkeys.clear();
        assert!(hotkeys.poll_events().is_empty());
    }
}

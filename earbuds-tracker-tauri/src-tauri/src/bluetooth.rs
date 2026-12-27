// bluetooth.rs – Bluetooth connection monitor
//
// Detection strategy (in priority order):
//
// Strategy 1: WASAPI – enumerate only ACTIVE audio endpoints.
//             A BT device only becomes an active WASAPI endpoint when it is
//             physically connected and the audio stack has claimed it.
//             This is the most reliable signal.
//
// Strategy 2: MMDEVAPI PnP presence – look for a SWD\MMDEVAPI entry with
//             FriendlyName matching the target AND Present = True.
//             When earbuds disconnect, Windows marks all their SWD\MMDEVAPI
//             entries as Present = False immediately (confirmed via testing).
//             All other BTHENUM entries (transport, avrcp, handsfree) stay
//             Present = True / Status = OK even when device is OFF, so we
//             explicitly exclude them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use log::{debug, info, warn};

#[cfg(target_os = "windows")]
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};

const POLL_INTERVAL_CONNECTED: Duration = Duration::from_millis(1000);
const POLL_INTERVAL_DISCONNECTED: Duration = Duration::from_millis(2000);

use parking_lot::RwLock;

pub struct BluetoothMonitor {
    device_name: Arc<RwLock<String>>,
    connected: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
}

impl BluetoothMonitor {
    pub fn new(device_name: Arc<RwLock<String>>) -> Self {
        Self {
            device_name,
            connected: Arc::new(AtomicBool::new(false)),
            stop_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn reset_connection_state(&self) {
        self.connected.store(false, Ordering::SeqCst);
    }

    /// Spawn background polling thread.
    pub fn start(
        &self,
        on_connect: impl Fn() + Send + 'static,
        on_disconnect: impl Fn() + Send + 'static,
        on_auto_switch: impl Fn(Option<&str>, &[String], bool) -> bool + Send + 'static,
    ) {
        let device_name_lock = Arc::clone(&self.device_name);
        let connected = Arc::clone(&self.connected);
        let stop_flag = Arc::clone(&self.stop_flag);

        std::thread::Builder::new()
            .name("BTMonitor".into())
            .spawn(move || {
                #[cfg(target_os = "windows")]
                let enumerator: Option<windows::Win32::Media::Audio::IMMDeviceEnumerator> = unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    CoCreateInstance(&windows::Win32::Media::Audio::MMDeviceEnumerator, None, CLSCTX_ALL).ok()
                };

                let mut last: Option<bool> = None;
                let mut last_dev_name = String::new();
                let mut auto_switch_ticks: u32 = 0;

                while !stop_flag.load(Ordering::SeqCst) {
                    let dev_name = device_name_lock.read().clone();

                    if dev_name != last_dev_name {
                        last_dev_name = dev_name.clone();
                        last = None;
                        connected.store(false, Ordering::SeqCst);
                        auto_switch_ticks = 0;
                    }

                    if dev_name.is_empty() || dev_name == "No Profile Found" {
                        #[cfg(target_os = "windows")]
                        {
                            auto_switch_ticks += 1;
                            if auto_switch_ticks >= 2 {
                                auto_switch_ticks = 0;
                                let def_out = get_default_audio_output_name(enumerator.as_ref());
                                let active_eps = get_active_wasapi_endpoint_names(enumerator.as_ref());
                                if on_auto_switch(def_out.as_deref(), &active_eps, false) {
                                    last = None;
                                    last_dev_name.clear();
                                    continue;
                                }
                            }
                        }
                        std::thread::sleep(POLL_INTERVAL_DISCONNECTED);
                        continue;
                    }

                    let dev_name_lower = dev_name.to_lowercase();

                    // Check WASAPI active endpoints first (fast, native COM), then fall back
                    // to native SetupAPI SWD\MMDEVAPI Present check (no PowerShell subprocess).
                    #[cfg(target_os = "windows")]
                    let now_connected = match check_wasapi(enumerator.as_ref(), &dev_name_lower) {
                        Some(true) => true,
                        _ => crate::pnp::is_mmdevapi_present(&dev_name_lower).unwrap_or(false),
                    };
                    #[cfg(not(target_os = "windows"))]
                    let now_connected = false;

                    if Some(now_connected) != last {
                        let prev = last; // capture before updating
                        last = Some(now_connected);
                        connected.store(now_connected, Ordering::SeqCst);
                        if now_connected {
                            info!("Bluetooth CONNECTED");
                            on_connect();
                        } else if prev.is_some() {
                            // Only fire disconnect on a genuine connected→disconnected
                            // transition. Skip the initial unknown→false on startup.
                            info!("Bluetooth DISCONNECTED");
                            on_disconnect();
                        } else {
                            info!("Bluetooth startup state: disconnected (no callback)");
                        }
                    }

                    // Periodically (~3-4s) check if another saved profile is the active audio
                    // output (handover) or connected while this profile is disconnected.
                    #[cfg(target_os = "windows")]
                    {
                        auto_switch_ticks += 1;
                        let threshold = if now_connected { 3 } else { 2 };
                        if auto_switch_ticks >= threshold {
                            auto_switch_ticks = 0;
                            let def_out = get_default_audio_output_name(enumerator.as_ref());
                            let active_eps = get_active_wasapi_endpoint_names(enumerator.as_ref());
                            if on_auto_switch(def_out.as_deref(), &active_eps, now_connected) {
                                last = None;
                                last_dev_name.clear();
                                continue;
                            }
                        }
                    }

                    std::thread::sleep(if now_connected {
                        POLL_INTERVAL_CONNECTED
                    } else {
                        POLL_INTERVAL_DISCONNECTED
                    });
                }
            })
            .expect("Failed to spawn BTMonitor thread");
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }
}

// ── Main detection logic ──────────────────────────────────────────────────────

#[cfg(target_os = "windows")]
fn check_connected(target: &str) -> bool {
    // Strategy 1: WASAPI active audio endpoints — most precise signal
    match check_wasapi(None, target) {
        Some(true) => {
            debug!("Strategy 1 (WASAPI active endpoint): connected");
            return true;
        }
        Some(false) => {
            // WASAPI returned definitively false — device is not an active audio endpoint.
            // Fall through to Strategy 2 (e.g. connected but no audio app open yet).
        }
        None => {
            // WASAPI enumeration itself failed — skip to fallback.
            warn!("Strategy 1 (WASAPI): enumeration failed, falling back");
        }
    }

    // Strategy 2: MMDEVAPI PnP presence.
    // Windows marks SWD\MMDEVAPI entries as Present=False the moment earbuds
    // disconnect, even when BTHENUM entries linger as Present=True.
    match crate::pnp::is_mmdevapi_present(target) {
        Some(true) => {
            debug!("Strategy 2 (MMDEVAPI Present): connected");
            true
        }
        _ => {
            debug!("All strategies: disconnected");
            false
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn check_connected(_target: &str) -> bool { false }

// ── Strategy 1: WASAPI active endpoints ──────────────────────────────────────

#[cfg(target_os = "windows")]
fn check_wasapi(
    enumerator: Option<&windows::Win32::Media::Audio::IMMDeviceEnumerator>,
    target: &str,
) -> Option<bool> {
    use windows::{
        Win32::{
            Media::Audio::{
                IMMDeviceCollection, IMMDeviceEnumerator,
                MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
                eRender, eCapture,
            },
            System::Com::{CoTaskMemFree, STGM_READ},
            System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
            Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        },
    };

    let directions = [eRender, eCapture];

    unsafe {
        let owned;
        let enumerator: &IMMDeviceEnumerator = match enumerator {
            Some(e) => e,
            None => {
                owned = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
                &owned
            }
        };

        for direction in directions {
            let collection: IMMDeviceCollection = match enumerator
                .EnumAudioEndpoints(direction, DEVICE_STATE_ACTIVE) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let count = match collection.GetCount() {
                Ok(n) => n,
                Err(_) => continue,
            };
            for i in 0..count {
                let device = match collection.Item(i) {
                    Ok(d) => d,
                    Err(_) => continue,
                };
                let store = match device.OpenPropertyStore(STGM_READ) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let mut prop = match store.GetValue(&PKEY_Device_FriendlyName) {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                let psz_out = PropVariantToStringAlloc(&prop);
                let _ = PropVariantClear(&mut prop);
                let Ok(psz_out) = psz_out else { continue };
                let name = psz_out.to_string().unwrap_or_default().to_lowercase();
                CoTaskMemFree(Some(psz_out.0 as *const _));
                debug!("WASAPI active endpoint: {name}");
                if name.contains(target) {
                    return Some(true);
                }
            }
        }
        Some(false)
    }
}

// ── Strategy 2: MMDEVAPI PnP Present flag ────────────────────────────────────
//
// When earbuds disconnect, Windows immediately sets Present=False on all their
// SWD\MMDEVAPI audio endpoint entries. We look exclusively for those entries
// (InstanceId starts with "SWD\MMDEVAPI") and check Present=True.
// BTHENUM entries (transport, AVRCP, HFP) are intentionally excluded because
// they remain Present=True / Status=OK even when the device is powered off.

#[cfg(not(target_os = "windows"))]
fn check_wasapi(_enumerator: Option<&()>, _target: &str) -> Option<bool> { None }

#[cfg(target_os = "windows")]
fn get_default_audio_output_name(
    enumerator: Option<&windows::Win32::Media::Audio::IMMDeviceEnumerator>,
) -> Option<String> {
    use windows::Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Media::Audio::{eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator},
        System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
        System::Com::{CoTaskMemFree, STGM_READ},
    };
    unsafe {
        let owned;
        let enumerator: &IMMDeviceEnumerator = match enumerator {
            Some(e) => e,
            None => {
                owned = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
                &owned
            }
        };
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia).ok()?;
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let mut prop = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let psz_out = PropVariantToStringAlloc(&prop);
        let _ = PropVariantClear(&mut prop);
        let psz_out = psz_out.ok()?;
        let name = psz_out.to_string().unwrap_or_default().to_lowercase();
        CoTaskMemFree(Some(psz_out.0 as *const _));
        if name.is_empty() { None } else { Some(name) }
    }
}

#[cfg(target_os = "windows")]
fn get_active_wasapi_endpoint_names(
    enumerator: Option<&windows::Win32::Media::Audio::IMMDeviceEnumerator>,
) -> Vec<String> {
    use windows::Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Media::Audio::{
            eCapture, eRender, IMMDeviceCollection, IMMDeviceEnumerator, MMDeviceEnumerator,
            DEVICE_STATE_ACTIVE,
        },
        System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
        System::Com::{CoTaskMemFree, STGM_READ},
    };
    let mut names = Vec::new();
    let directions = [eRender, eCapture];
    unsafe {
        let owned;
        let enumerator: &IMMDeviceEnumerator = match enumerator {
            Some(e) => e,
            None => {
                let Ok(e) = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
                    return names;
                };
                owned = e;
                &owned
            }
        };
        for direction in directions {
            let Ok(collection): Result<IMMDeviceCollection, _> =
                enumerator.EnumAudioEndpoints(direction, DEVICE_STATE_ACTIVE)
            else {
                continue;
            };
            let Ok(count) = collection.GetCount() else {
                continue;
            };
            for i in 0..count {
                let Ok(device) = collection.Item(i) else { continue };
                let Ok(store) = device.OpenPropertyStore(STGM_READ) else { continue };
                let Ok(mut prop) = store.GetValue(&PKEY_Device_FriendlyName) else { continue };
                let psz_out = PropVariantToStringAlloc(&prop);
                let _ = PropVariantClear(&mut prop);
                let Ok(psz_out) = psz_out else { continue };
                let name = psz_out.to_string().unwrap_or_default().to_lowercase();
                CoTaskMemFree(Some(psz_out.0 as *const _));
                if !name.is_empty() {
                    names.push(name);
                }
            }
        }
    }
    names
}

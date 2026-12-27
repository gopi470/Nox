// pnp.rs – Native Windows SetupAPI helpers replacing PowerShell Get-PnpDevice subprocesses.

#[cfg(target_os = "windows")]
mod win {
    use windows::core::{w, GUID};
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiClassGuidsFromNameW, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
        SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW,
        SetupDiGetDeviceRegistryPropertyW, DIGCF_ALLCLASSES, DIGCF_PRESENT, HDEVINFO,
        SETUP_DI_GET_CLASS_DEVS_FLAGS, SPDRP_FRIENDLYNAME, SP_DEVINFO_DATA,
    };
    use windows::Win32::Devices::Properties::{DEVPROPKEY, DEVPROPTYPE, DEVPROP_TYPE_BYTE, DEVPROP_TYPE_UINT32};
    use windows::Win32::Foundation::ERROR_NO_MORE_ITEMS;

    struct DevInfoSet(HDEVINFO);

    impl Drop for DevInfoSet {
        fn drop(&mut self) {
            unsafe {
                let _ = SetupDiDestroyDeviceInfoList(self.0);
            }
        }
    }

    fn utf16_buf_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn get_friendly_name(hdev: HDEVINFO, dev_data: &SP_DEVINFO_DATA) -> Option<String> {
        let mut buf = [0u16; 512];
        let byte_slice = unsafe {
            std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * 2)
        };
        let ok = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                hdev,
                dev_data,
                SPDRP_FRIENDLYNAME,
                None,
                Some(byte_slice),
                None,
            )
        };
        if ok.is_ok() {
            let s = utf16_buf_to_string(&buf).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
        None
    }

    fn get_instance_id(hdev: HDEVINFO, dev_data: &SP_DEVINFO_DATA) -> Option<String> {
        let mut buf = [0u16; 512];
        let ok = unsafe { SetupDiGetDeviceInstanceIdW(hdev, dev_data, Some(&mut buf), None) };
        if ok.is_ok() {
            Some(utf16_buf_to_string(&buf))
        } else {
            None
        }
    }

    pub fn extract_mac_from_instance_id(instance_id: &str) -> Option<String> {
        let upper = instance_id.to_ascii_uppercase();
        let idx = upper.find("DEV_")?;
        let rest = &upper[idx + 4..];
        if rest.len() >= 12 && rest[..12].chars().all(|c| c.is_ascii_hexdigit()) {
            Some(rest[..12].to_string())
        } else {
            None
        }
    }

    /// Checks if any present SWD\MMDEVAPI device has a FriendlyName containing `target_lower`.
    pub fn is_mmdevapi_present(target_lower: &str) -> Option<bool> {
        let raw = unsafe {
            SetupDiGetClassDevsW(
                None,
                w!("SWD"),
                None,
                DIGCF_ALLCLASSES | DIGCF_PRESENT,
            )
        }
        .ok()?;
        let _guard = DevInfoSet(raw);

        let mut dev_data = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        let mut idx = 0u32;
        loop {
            let res = unsafe { SetupDiEnumDeviceInfo(raw, idx, &mut dev_data) };
            if let Err(e) = res {
                if e.code() == ERROR_NO_MORE_ITEMS.to_hresult() {
                    break;
                }
                break;
            }
            idx += 1;

            let Some(id) = get_instance_id(raw, &dev_data) else {
                continue;
            };
            if !id.to_ascii_uppercase().starts_with("SWD\\MMDEVAPI") {
                continue;
            }

            if let Some(name) = get_friendly_name(raw, &dev_data) {
                if name.to_lowercase().contains(target_lower) {
                    return Some(true);
                }
            }
        }
        Some(false)
    }

    /// Lists all Bluetooth-class PnP devices as `(friendly_name, mac_hex)`.
    pub fn list_bluetooth_devices() -> Vec<(String, String)> {
        let mut guids = [GUID::default(); 4];
        let mut req_size = 0u32;
        let ok = unsafe { SetupDiClassGuidsFromNameW(w!("Bluetooth"), &mut guids, &mut req_size) };
        if ok.is_err() || req_size == 0 {
            return vec![];
        }

        let raw = match unsafe {
            SetupDiGetClassDevsW(
                Some(&guids[0]),
                None,
                None,
                SETUP_DI_GET_CLASS_DEVS_FLAGS(0),
            )
        } {
            Ok(h) => h,
            Err(_) => return vec![],
        };
        let _guard = DevInfoSet(raw);

        let mut out = Vec::new();
        let mut dev_data = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        let mut idx = 0u32;
        loop {
            let res = unsafe { SetupDiEnumDeviceInfo(raw, idx, &mut dev_data) };
            if res.is_err() {
                break;
            }
            idx += 1;

            let Some(name) = get_friendly_name(raw, &dev_data) else {
                continue;
            };
            let mac = get_instance_id(raw, &dev_data)
                .and_then(|id| extract_mac_from_instance_id(&id))
                .unwrap_or_default();
            out.push((name, mac));
        }
        out
    }

    /// Reads the standard Windows Bluetooth HFP/PnP battery level property
    /// (`{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2`) for any present device matching `target_lower`.
    pub fn read_battery_pnp(target_lower: &str) -> Option<u8> {
        const BATTERY_PROP_KEY: DEVPROPKEY = DEVPROPKEY {
            fmtid: GUID::from_u128(0x104EA319_6EE2_4701_BD47_8DDBF425BBE5),
            pid: 2,
        };

        let raw = unsafe {
            SetupDiGetClassDevsW(None, None, None, DIGCF_ALLCLASSES | DIGCF_PRESENT)
        }
        .ok()?;
        let _guard = DevInfoSet(raw);

        let mut dev_data = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        let mut idx = 0u32;
        loop {
            let res = unsafe { SetupDiEnumDeviceInfo(raw, idx, &mut dev_data) };
            if res.is_err() {
                break;
            }
            idx += 1;

            let Some(name) = get_friendly_name(raw, &dev_data) else {
                continue;
            };
            if !name.to_lowercase().contains(target_lower) {
                continue;
            }

            let mut prop_type = DEVPROPTYPE::default();
            let mut buf = [0u8; 16];
            let mut req_size = 0u32;
            let ok = unsafe {
                SetupDiGetDevicePropertyW(
                    raw,
                    &dev_data,
                    &BATTERY_PROP_KEY,
                    &mut prop_type,
                    Some(&mut buf),
                    Some(&mut req_size),
                    0,
                )
            };
            if ok.is_ok() {
                if prop_type == DEVPROP_TYPE_BYTE && req_size >= 1 && buf[0] <= 100 {
                    return Some(buf[0]);
                }
                if prop_type == DEVPROP_TYPE_UINT32 && req_size >= 4 {
                    let val = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
                    if val <= 100 {
                        return Some(val as u8);
                    }
                }
            }
        }
        None
    }
}

#[cfg(target_os = "windows")]
pub use win::{is_mmdevapi_present, list_bluetooth_devices, read_battery_pnp};

#[cfg(not(target_os = "windows"))]
pub fn is_mmdevapi_present(_target_lower: &str) -> Option<bool> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn list_bluetooth_devices() -> Vec<(String, String)> {
    vec![]
}

#[cfg(not(target_os = "windows"))]
pub fn read_battery_pnp(_target_lower: &str) -> Option<u8> {
    None
}

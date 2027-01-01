//! Enumerate present Windows USB device interfaces and detect WinUSB readiness.
use crate::HostLibrary;
use fyrun_types::VmmError;
use serde::Serialize;
use std::ffi::c_void;
use std::ptr;
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};

const DIGCF_PRESENT: u32 = 0x0000_0002;
const DIGCF_DEVICEINTERFACE: u32 = 0x0000_0010;
const SPDRP_DEVICEDESC: u32 = 0x0000_0000;
const SPDRP_SERVICE: u32 = 0x0000_0004;
const SPDRP_MFG: u32 = 0x0000_000B;
const SPDRP_FRIENDLYNAME: u32 = 0x0000_000C;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

// GUID_DEVINTERFACE_USB_DEVICE {A5DCBF10-6530-11D2-901F-00C04FB951ED}
const GUID_DEVINTERFACE_USB_DEVICE: Guid = Guid {
    data1: 0xA5DC_BF10,
    data2: 0x6530,
    data3: 0x11D2,
    data4: [0x90, 0x1F, 0x00, 0xC0, 0x4F, 0xB9, 0x51, 0xED],
};

#[repr(C)]
struct SpDeviceInterfaceData {
    cb_size: u32,
    interface_class_guid: Guid,
    flags: u32,
    reserved: usize,
}

#[repr(C)]
struct SpDevinfoData {
    cb_size: u32,
    class_guid: Guid,
    dev_inst: u32,
    reserved: usize,
}

struct SetupApi {
    get_class_devs: unsafe extern "system" fn(*const Guid, *const u16, HANDLE, u32) -> HANDLE,
    destroy_list: unsafe extern "system" fn(HANDLE) -> i32,
    enum_interfaces: unsafe extern "system" fn(
        HANDLE,
        *const c_void,
        *const Guid,
        u32,
        *mut SpDeviceInterfaceData,
    ) -> i32,
    get_interface_detail: unsafe extern "system" fn(
        HANDLE,
        *mut SpDeviceInterfaceData,
        *mut u8,
        u32,
        *mut u32,
        *mut SpDevinfoData,
    ) -> i32,
    get_reg_prop: unsafe extern "system" fn(
        HANDLE,
        *mut SpDevinfoData,
        u32,
        *mut u32,
        *mut u8,
        u32,
        *mut u32,
    ) -> i32,
    _library: HostLibrary,
}

impl SetupApi {
    fn load() -> Result<Self, VmmError> {
        let lib = HostLibrary::open("setupapi.dll")?;
        // SAFETY: Signatures match setupapi.h on Windows x64; library stays alive in Self.
        unsafe {
            Ok(Self {
                get_class_devs: lib.symbol("SetupDiGetClassDevsW")?,
                destroy_list: lib.symbol("SetupDiDestroyDeviceInfoList")?,
                enum_interfaces: lib.symbol("SetupDiEnumDeviceInterfaces")?,
                get_interface_detail: lib.symbol("SetupDiGetDeviceInterfaceDetailW")?,
                get_reg_prop: lib.symbol("SetupDiGetDeviceRegistryPropertyW")?,
                _library: lib,
            })
        }
    }

    fn reg_string(&self, list: HANDLE, info: &mut SpDevinfoData, prop: u32) -> Option<String> {
        let mut required = 0u32;
        // SAFETY: Query required byte length with null buffer.
        unsafe {
            (self.get_reg_prop)(
                list,
                info,
                prop,
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                &mut required,
            );
        }
        if !(2..=4096).contains(&required) {
            return None;
        }
        let mut buf = vec![0u8; required as usize];
        let mut reg_type = 0u32;
        // SAFETY: Buffer has `required` bytes allocated for UTF-16 registry string.
        let ok = unsafe {
            (self.get_reg_prop)(
                list,
                info,
                prop,
                &mut reg_type,
                buf.as_mut_ptr(),
                required,
                &mut required,
            )
        };
        if ok == 0 {
            return None;
        }
        let units: Vec<u16> = buf
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        let text = String::from_utf16_lossy(&units).trim().to_owned();
        (!text.is_empty()).then_some(text)
    }
}

struct DevInfoList<'a> {
    api: &'a SetupApi,
    handle: HANDLE,
}

impl Drop for DevInfoList<'_> {
    fn drop(&mut self) {
        // SAFETY: Valid HDEVINFO obtained from SetupDiGetClassDevsW.
        unsafe {
            (self.api.destroy_list)(self.handle);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WinUsbDeviceInfo {
    pub id: String,
    pub name: String,
    pub manufacturer: String,
    pub service: String,
    pub path: String,
    pub winusb_ready: bool,
}

pub fn parse_vid_pid(path: &str) -> Option<String> {
    let lower = path.to_ascii_lowercase();
    let vid_pos = lower.find("vid_")?;
    let vid = lower.get(vid_pos + 4..vid_pos + 8)?;
    let pid_pos = lower.find("pid_")?;
    let pid = lower.get(pid_pos + 4..pid_pos + 8)?;
    if vid.bytes().all(|b| b.is_ascii_hexdigit()) && pid.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(format!("{vid}:{pid}"))
    } else {
        None
    }
}

pub fn enumerate_usb_devices() -> Result<Vec<WinUsbDeviceInfo>, VmmError> {
    let api = SetupApi::load()?;
    // SAFETY: Valid GUID pointer and flags; non-INVALID_HANDLE_VALUE is freed by DevInfoList.
    let handle = unsafe {
        (api.get_class_devs)(
            &GUID_DEVINTERFACE_USB_DEVICE,
            ptr::null(),
            ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(VmmError::Device(format!(
            "SetupDiGetClassDevsW failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let list = DevInfoList { api: &api, handle };
    let mut devices = Vec::new();
    let mut index = 0u32;
    loop {
        let mut iface = SpDeviceInterfaceData {
            cb_size: size_of::<SpDeviceInterfaceData>() as u32,
            interface_class_guid: GUID_DEVINTERFACE_USB_DEVICE,
            flags: 0,
            reserved: 0,
        };
        // SAFETY: Valid list and properly sized SP_DEVICE_INTERFACE_DATA.
        let ok = unsafe {
            (api.enum_interfaces)(
                list.handle,
                ptr::null(),
                &GUID_DEVINTERFACE_USB_DEVICE,
                index,
                &mut iface,
            )
        };
        if ok == 0 {
            break;
        }
        index = index.saturating_add(1);
        let mut required = 0u32;
        // SAFETY: First call queries required detail buffer size.
        unsafe {
            (api.get_interface_detail)(
                list.handle,
                &mut iface,
                ptr::null_mut(),
                0,
                &mut required,
                ptr::null_mut(),
            );
        }
        if !(8..=8192).contains(&required) {
            continue;
        }
        let mut detail = vec![0u8; required as usize];
        // On x64 Windows, sizeof(SP_DEVICE_INTERFACE_DETAIL_DATA_W) is 8.
        detail[..4].copy_from_slice(&8u32.to_le_bytes());
        let mut devinfo = SpDevinfoData {
            cb_size: size_of::<SpDevinfoData>() as u32,
            class_guid: Guid {
                data1: 0,
                data2: 0,
                data3: 0,
                data4: [0; 8],
            },
            dev_inst: 0,
            reserved: 0,
        };
        // SAFETY: `detail` has `required` bytes and cbSize=8; `devinfo` has matching cbSize.
        let got = unsafe {
            (api.get_interface_detail)(
                list.handle,
                &mut iface,
                detail.as_mut_ptr(),
                required,
                ptr::null_mut(),
                &mut devinfo,
            )
        };
        if got == 0 {
            continue;
        }
        let units: Vec<u16> = detail[4..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        let path = String::from_utf16_lossy(&units);
        let Some(id) = parse_vid_pid(&path) else {
            continue;
        };
        let service = api
            .reg_string(list.handle, &mut devinfo, SPDRP_SERVICE)
            .unwrap_or_default();
        let name = api
            .reg_string(list.handle, &mut devinfo, SPDRP_FRIENDLYNAME)
            .or_else(|| api.reg_string(list.handle, &mut devinfo, SPDRP_DEVICEDESC))
            .unwrap_or_else(|| format!("USB Device {id}"));
        let manufacturer = api
            .reg_string(list.handle, &mut devinfo, SPDRP_MFG)
            .unwrap_or_default();
        let winusb_ready =
            service.eq_ignore_ascii_case("winusb") && super::winusb::WinUsb::open(&path).is_ok();
        devices.push(WinUsbDeviceInfo {
            id,
            name,
            manufacturer,
            service,
            path,
            winusb_ready,
        });
    }
    Ok(devices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vid_pid_from_device_interface_path() {
        assert_eq!(
            parse_vid_pid(r"\\?\usb#vid_05AC&pid_12A8#0001#{a5dcbf10-6530-11d2-901f-00c04fb951ed}"),
            Some("05ac:12a8".to_owned())
        );
        assert_eq!(parse_vid_pid(r"\\?\usb#root_hub30#4&1234"), None);
    }
}

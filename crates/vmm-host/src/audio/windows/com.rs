//! COM prefixes checked against Windows SDK 10.0.22621.0 mmdeviceapi.h and audioclient.h.
use super::super::recovery::Fault;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::{NonNull, null_mut};
use std::rc::Rc;
use vmm_contracts::VmmError;
use windows_sys::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows_sys::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
};
use windows_sys::Win32::Media::Audio::{WAVEFORMATEX, eConsole};
use windows_sys::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows_sys::core::{GUID, HRESULT, IUnknown_Vtbl as Unknown};

const CLSID_MMDEVICE_ENUMERATOR: GUID = GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
const IID_IMMDEVICE_ENUMERATOR: GUID = GUID::from_u128(0xa95664d2_9614_4f35_a746_de8db63617e6);
const IID_IMMDEVICE: GUID = GUID::from_u128(0xd666063f_1587_4e43_81f1_b948e807363f);
const IID_IAUDIO_CLIENT: GUID = GUID::from_u128(0x1cb9ad4c_dbfa_4c32_b178_c2f568a703b2);
pub(super) const IID_RENDER: GUID = GUID::from_u128(0xf294acfc_3146_4483_a7bf_addca7c260e2);
pub(super) const IID_CAPTURE: GUID = GUID::from_u128(0xc8adbd64_e71e_48a0_a4de_185c395cd317);

pub(crate) fn check(op: &str, hr: HRESULT) -> Result<(), Fault> {
    if hr < 0 {
        let error = VmmError::Device(format!("{op}: HRESULT 0x{hr:08X}"));
        const NO_ENDPOINT: HRESULT = 0x80070490u32 as i32;
        return Err(match hr {
            AUDCLNT_E_DEVICE_INVALIDATED
            | AUDCLNT_E_SERVICE_NOT_RUNNING
            | AUDCLNT_E_RESOURCES_INVALIDATED
            | NO_ENDPOINT => Fault::Lost(error),
            _ => Fault::Fatal(error),
        });
    }
    Ok(())
}

pub(crate) struct ComApartment(PhantomData<Rc<()>>);

impl ComApartment {
    pub(crate) fn init() -> Result<Self, VmmError> {
        // SAFETY: Reserved pointer is null. A non-Send guard balances each successful call.
        match unsafe { CoInitializeEx(null_mut(), COINIT_MULTITHREADED as u32) } {
            S_OK | S_FALSE => Ok(Self(PhantomData)),
            RPC_E_CHANGED_MODE => Err(VmmError::Device(
                "CoInitializeEx: RPC_E_CHANGED_MODE".into(),
            )),
            hr => Err(VmmError::Device(format!(
                "CoInitializeEx: HRESULT 0x{hr:08X}"
            ))),
        }
    }

    pub(crate) fn enumerator(&self) -> Result<ComPtr<Enumerator>, Fault> {
        let mut out = null_mut();
        // SAFETY: Initialized apartment, no aggregation, writable out slot and matching IID.
        unsafe {
            check(
                "CoCreateInstance(MMDeviceEnumerator)",
                CoCreateInstance(
                    &CLSID_MMDEVICE_ENUMERATOR,
                    null_mut(),
                    CLSCTX_ALL,
                    &IID_IMMDEVICE_ENUMERATOR,
                    &mut out,
                ),
            )?;
            Ok(ComPtr::owned(out)?)
        }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: This guard owns exactly one successful initialization on this thread.
        unsafe { CoUninitialize() }
    }
}

type Raw = *mut c_void;
type Slot = *const c_void;

#[repr(C)]
pub(crate) struct Enumerator {
    base: Unknown,
    enum_endpoints: Slot,
    default_endpoint: unsafe extern "system" fn(Raw, i32, i32, *mut Raw) -> HRESULT,
}

#[repr(C)]
pub(super) struct Endpoint {
    base: Unknown,
    activate: unsafe extern "system" fn(Raw, *const GUID, u32, Raw, *mut Raw) -> HRESULT,
    open_property_store: Slot,
    get_id: unsafe extern "system" fn(Raw, *mut *mut u16) -> HRESULT,
}

#[repr(C)]
pub(super) struct Client {
    base: Unknown,
    pub initialize: unsafe extern "system" fn(
        Raw,
        i32,
        u32,
        i64,
        i64,
        *const WAVEFORMATEX,
        *const GUID,
    ) -> HRESULT,
    pub buffer_size: unsafe extern "system" fn(Raw, *mut u32) -> HRESULT,
    latency: Slot,
    pub padding: unsafe extern "system" fn(Raw, *mut u32) -> HRESULT,
    pub supported:
        unsafe extern "system" fn(Raw, i32, *const WAVEFORMATEX, *mut *mut WAVEFORMATEX) -> HRESULT,
    mix_format: Slot,
    period: Slot,
    pub start: unsafe extern "system" fn(Raw) -> HRESULT,
    pub stop: unsafe extern "system" fn(Raw) -> HRESULT,
    reset: Slot,
    set_event: Slot,
    pub service: unsafe extern "system" fn(Raw, *const GUID, *mut Raw) -> HRESULT,
}

#[repr(C)]
pub(super) struct Render {
    base: Unknown,
    pub get: unsafe extern "system" fn(Raw, u32, *mut *mut u8) -> HRESULT,
    pub release: unsafe extern "system" fn(Raw, u32, u32) -> HRESULT,
}

#[repr(C)]
pub(super) struct Capture {
    base: Unknown,
    pub get: unsafe extern "system" fn(
        Raw,
        *mut *mut u8,
        *mut u32,
        *mut u32,
        *mut u64,
        *mut u64,
    ) -> HRESULT,
    pub release: unsafe extern "system" fn(Raw, u32) -> HRESULT,
    pub next: unsafe extern "system" fn(Raw, *mut u32) -> HRESULT,
}

/// One owned interface reference. NonNull prevents cross-thread transfer.
pub(crate) struct ComPtr<T>(NonNull<*const T>);

impl<T> ComPtr<T> {
    /// Caller must supply a COM reference with vtable prefix T starting with IUnknown.
    pub(super) unsafe fn owned(raw: Raw) -> Result<Self, VmmError> {
        NonNull::new(raw.cast())
            .map(Self)
            .ok_or_else(|| VmmError::Device("null COM interface".into()))
    }

    pub(super) fn raw(&self) -> Raw {
        self.0.as_ptr().cast()
    }

    pub(super) fn vt(&self) -> &T {
        // SAFETY: The owned COM reference keeps its immutable aligned vtable alive.
        unsafe { &**self.0.as_ptr() }
    }
}

impl<T> Drop for ComPtr<T> {
    fn drop(&mut self) {
        // SAFETY: Every owned vtable begins with IUnknown. Consume the sole owned reference.
        unsafe { ((*self.0.as_ptr().read().cast::<Unknown>()).Release)(self.raw()) };
    }
}

impl ComPtr<Enumerator> {
    pub(super) fn default_device(&self, flow: i32) -> Result<ComPtr<Endpoint>, Fault> {
        let mut out = null_mut();
        // SAFETY: The enumerator is live and GetDefaultAudioEndpoint returns an owned IMMDevice.
        let endpoint = unsafe {
            check(
                "GetDefaultAudioEndpoint",
                (self.vt().default_endpoint)(self.raw(), flow, eConsole, &mut out),
            )?;
            ComPtr::<Endpoint>::owned(out).map_err(|e| {
                VmmError::Device(format!("IMMDevice ({:08X}…): {e}", IID_IMMDEVICE.data1))
            })?
        };
        Ok(endpoint)
    }
}

impl ComPtr<Endpoint> {
    pub(super) fn id(&self) -> Result<Vec<u16>, Fault> {
        let mut id = null_mut();
        // SAFETY: GetId returns a COM-allocated NUL-terminated wide string on success.
        unsafe {
            check("IMMDevice::GetId", (self.vt().get_id)(self.raw(), &mut id))?;
            if id.is_null() {
                return Err(VmmError::Device("null endpoint id".into()).into());
            }
            let mut len = 0;
            while *id.add(len) != 0 {
                len += 1;
            }
            let value = std::slice::from_raw_parts(id, len).to_vec();
            windows_sys::Win32::System::Com::CoTaskMemFree(id.cast());
            Ok(value)
        }
    }
    pub(super) fn activate(&self) -> Result<ComPtr<Client>, Fault> {
        let mut client = null_mut();
        // SAFETY: Live endpoint, no activation parameters. The requested IID matches Client.
        unsafe {
            check(
                "IMMDevice::Activate",
                (self.vt().activate)(
                    self.raw(),
                    &IID_IAUDIO_CLIENT,
                    CLSCTX_ALL,
                    null_mut(),
                    &mut client,
                ),
            )?;
            Ok(ComPtr::owned(client)?)
        }
    }
}

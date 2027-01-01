// SPDX-License-Identifier: GPL-3.0-only
// FyRun Rootstock Monitor host wiring (adapted from local lab commit
// be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc; lab prototype referenced
// qemu-reims-vgpu accel/rootstock commit c1e550be190bddbf69fcaed5217f54ed2223f513,
// original SPDX: GPL-2.0-or-later; no QEMU source copied).

//! Windows Hypervisor Platform partition, low-memory backing, registers, interrupts, and cancellation.

#![allow(non_upper_case_globals)]

use crate::abi::{AT_SHARED, shared};
use fyrun_types::VmmError;
use std::ffi::c_void;
use std::io;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Acquire};
use windows_sys::Win32::System::Hypervisor::*;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};

fn hv_ok(op: &'static str, hr: i32) -> Result<(), VmmError> {
    if hr < 0 {
        Err(VmmError::HypervisorOp {
            op,
            detail: format!("HRESULT 0x{hr:08x}"),
        })
    } else {
        Ok(())
    }
}

#[repr(C, align(16))]
struct Aligned<T>(T);

pub(crate) type Exit = WHV_RUN_VP_EXIT_CONTEXT;

pub(crate) struct Partition {
    handle: RwLock<Option<WHV_PARTITION_HANDLE>>,
    #[cfg(test)]
    close_hook: Option<fn(WHV_PARTITION_HANDLE) -> Result<(), VmmError>>,
}

/// Verifies that the Windows Hypervisor Platform is enabled on this host.
pub(crate) fn check_present() -> Result<(), VmmError> {
    let mut value = WHV_CAPABILITY::default();
    // SAFETY: `value` is a live, writable `WHV_CAPABILITY` buffer of `size_of::<WHV_CAPABILITY>()` bytes.
    let hr = unsafe {
        WHvGetCapability(
            WHvCapabilityCodeHypervisorPresent,
            (&raw mut value).cast(),
            size_of::<WHV_CAPABILITY>() as u32,
            std::ptr::null_mut(),
        )
    };
    if hr < 0 {
        return Err(VmmError::HypervisorUnavailable(format!(
            "WHvGetCapability(HypervisorPresent) failed: 0x{hr:08x}"
        )));
    }
    // SAFETY: `HypervisorPresent` is the active union member for `WHvCapabilityCodeHypervisorPresent`.
    if unsafe { value.HypervisorPresent } == 0 {
        return Err(VmmError::HypervisorUnavailable(
            "Windows Hypervisor Platform is not enabled on this host".into(),
        ));
    }
    Ok(())
}

pub(crate) fn capability_u64(code: WHV_CAPABILITY_CODE) -> Result<u64, VmmError> {
    let mut value = WHV_CAPABILITY::default();
    // SAFETY: `value` is a live, writable `WHV_CAPABILITY` buffer; callers pass clock-frequency
    // capability codes whose active union member is a `u64`.
    unsafe {
        hv_ok(
            "WHvGetCapability",
            WHvGetCapability(
                code,
                (&raw mut value).cast(),
                size_of::<WHV_CAPABILITY>() as u32,
                std::ptr::null_mut(),
            ),
        )?;
        Ok(value.ProcessorClockFrequency)
    }
}

/// Host backing allocation for the monitor's low GPA window (`0..low_size`).
pub(crate) struct Low {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: `Low` outlives its `Partition`. Shared-page fields are accessed exclusively through
// atomic references (`word`, `irq_cpu`), and the log ring is read under the host's log mutex.
unsafe impl Send for Low {}
unsafe impl Sync for Low {}

impl Low {
    pub(crate) fn ptr(&self) -> *mut u8 {
        self.ptr
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn word(&self, at: u64) -> &AtomicU64 {
        debug_assert!(at.is_multiple_of(8) && at <= shared::SIZE - 8);
        let offset = (AT_SHARED + at) as usize;
        debug_assert!(offset + size_of::<AtomicU64>() <= self.len);
        // SAFETY: `Low` is page-aligned (`VirtualAlloc`) and sized at least `AT_SHARED + shared::SIZE`.
        // `AT_SHARED + at` is 8-byte aligned and in-bounds for an `AtomicU64` shared with the partition.
        unsafe { AtomicU64::from_ptr(self.ptr.add(offset).cast()) }
    }

    pub(crate) fn irq_cpu(&self) -> u32 {
        let offset = (AT_SHARED + shared::IRQ_CPU) as usize;
        debug_assert!(offset + size_of::<AtomicU32>() <= self.len);
        // SAFETY: `AT_SHARED + shared::IRQ_CPU` is 4-byte aligned and within the shared block.
        unsafe { AtomicU32::from_ptr(self.ptr.add(offset).cast()) }.load(Acquire)
    }
}

impl Drop for Low {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was returned by `VirtualAlloc` with `MEM_RESERVE | MEM_COMMIT`,
        // and the `Partition` mapping it is dropped before `Low`.
        if unsafe { VirtualFree(self.ptr.cast(), 0, MEM_RELEASE) } == 0 {
            eprintln!(
                "[fyrun] monitor VirtualFree failed: {}",
                io::Error::last_os_error()
            );
        }
    }
}

pub(crate) fn allocate_low(size: u64) -> Result<Low, VmmError> {
    let len = usize::try_from(size)
        .map_err(|_| VmmError::MemoryMap(format!("monitor low size {size} exceeds usize")))?;
    if len < (AT_SHARED + shared::SIZE) as usize {
        return Err(VmmError::MemoryMap(format!(
            "monitor low size {size} is smaller than shared block"
        )));
    }
    // SAFETY: Fresh read-write virtual allocation chosen by Windows; non-null checked immediately.
    let at = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            len,
            MEM_RESERVE | MEM_COMMIT,
            PAGE_READWRITE,
        )
    };
    if at.is_null() {
        return Err(VmmError::MemoryMap(format!(
            "VirtualAlloc({size} bytes) for monitor failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(Low {
        ptr: at.cast(),
        len,
    })
}

impl Partition {
    pub(crate) fn new(cpus: u32) -> Result<Self, VmmError> {
        let mut handle: WHV_PARTITION_HANDLE = 0;
        // Propagate host invariant-TSC CPUID leaf 0x8000_0007 into the partition.
        let steady = std::arch::x86_64::__cpuid(0x8000_0007);
        let leaf = WHV_X64_CPUID_RESULT {
            Function: 0x8000_0007,
            Eax: steady.eax,
            Ebx: steady.ebx,
            Ecx: steady.ecx,
            Edx: steady.edx,
            ..Default::default()
        };
        let apic: i32 = WHvX64LocalApicEmulationModeX2Apic;
        // SAFETY: All property pointers reference live stack values matching the byte sizes passed.
        unsafe {
            hv_ok("WHvCreatePartition", WHvCreatePartition(&mut handle))?;
        }
        let partition = Self {
            handle: RwLock::new(Some(handle)),
            #[cfg(test)]
            close_hook: None,
        };
        let setup = (|| {
            // SAFETY: `handle` is a live partition handle; each pointer matches its property size.
            unsafe {
                let set = |code, value: *const c_void, size: usize, op: &'static str| {
                    hv_ok(
                        op,
                        WHvSetPartitionProperty(handle, code, value, size as u32),
                    )
                };
                set(
                    WHvPartitionPropertyCodeProcessorCount,
                    (&raw const cpus).cast(),
                    size_of_val(&cpus),
                    "WHvSetPartitionProperty(ProcessorCount)",
                )?;
                set(
                    WHvPartitionPropertyCodeLocalApicEmulationMode,
                    (&raw const apic).cast(),
                    size_of_val(&apic),
                    "WHvSetPartitionProperty(LocalApicEmulationMode)",
                )?;
                set(
                    WHvPartitionPropertyCodeCpuidResultList,
                    (&raw const leaf).cast(),
                    size_of_val(&leaf),
                    "WHvSetPartitionProperty(CpuidResultList)",
                )?;
                hv_ok("WHvSetupPartition", WHvSetupPartition(handle))
            }
        })();
        if let Err(err) = setup {
            if let Err(close_err) = partition.close() {
                return Err(VmmError::HypervisorOp {
                    op: "WHvDeletePartition",
                    detail: format!("{err}; partition close also failed: {close_err}"),
                });
            }
            return Err(err);
        }
        Ok(partition)
    }

    #[cfg(test)]
    pub(crate) fn set_close_hook(
        &mut self,
        hook: fn(WHV_PARTITION_HANDLE) -> Result<(), VmmError>,
    ) {
        self.close_hook = Some(hook);
    }

    fn with_handle<T>(
        &self,
        op: &'static str,
        f: impl FnOnce(WHV_PARTITION_HANDLE) -> Result<T, VmmError>,
    ) -> Result<T, VmmError> {
        let guard = self.handle.read().unwrap_or_else(|p| p.into_inner());
        let Some(raw) = *guard else {
            return Err(VmmError::HypervisorOp {
                op,
                detail: "partition closed".into(),
            });
        };
        f(raw)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.handle
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .is_none()
    }

    /// Explicitly deletes the WHP partition and checks the HRESULT.
    /// Acquires the exclusive write lock so no concurrent vCPU or IRQ callback can race with it.
    pub(crate) fn close(&self) -> Result<(), VmmError> {
        let mut guard = self.handle.write().unwrap_or_else(|p| p.into_inner());
        let Some(raw) = guard.take() else {
            return Ok(());
        };
        #[cfg(test)]
        if let Some(hook) = self.close_hook {
            return hook(raw);
        }
        // SAFETY: `raw` is exclusively owned under the write lock; all vCPU threads have joined.
        hv_ok("WHvDeletePartition", unsafe { WHvDeletePartition(raw) })
    }

    /// Maps `[host, host + size)` into guest physical address `at`.
    ///
    /// # Safety
    /// `host` must point to at least `size` bytes of valid memory that remains alive until this
    /// range is unmapped or the `Partition` is closed successfully.
    pub(crate) unsafe fn map(
        &self,
        host: *mut u8,
        at: u64,
        size: u64,
        readonly: bool,
    ) -> Result<(), VmmError> {
        let mut flags = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagExecute;
        if !readonly {
            flags |= WHvMapGpaRangeFlagWrite;
        }
        self.with_handle("WHvMapGpaRange", |raw| {
            // SAFETY: Guaranteed by caller's safety contract while handle read lock is held.
            hv_ok("WHvMapGpaRange", unsafe {
                WHvMapGpaRange(raw, host.cast(), at, size, flags)
            })
        })
    }

    pub(crate) fn unmap(&self, at: u64, size: u64) -> Result<(), VmmError> {
        self.with_handle("WHvUnmapGpaRange", |raw| {
            // SAFETY: `raw` is live under the read lock and caller owns the GPA range being unmapped.
            hv_ok("WHvUnmapGpaRange", unsafe {
                WHvUnmapGpaRange(raw, at, size)
            })
        })
    }

    pub(crate) fn create_vcpu(&self, index: u32) -> Result<(), VmmError> {
        self.with_handle("WHvCreateVirtualProcessor", |raw| {
            // SAFETY: `raw` is a live, setup partition handle under the read lock.
            hv_ok("WHvCreateVirtualProcessor", unsafe {
                WHvCreateVirtualProcessor(raw, index, 0)
            })
        })
    }

    pub(crate) fn run(&self, index: u32) -> Result<Exit, VmmError> {
        let mut out = Aligned(Exit::default());
        self.with_handle("WHvRunVirtualProcessor", |raw| {
            // SAFETY: `out.0` is a 16-byte aligned, writable `WHV_RUN_VP_EXIT_CONTEXT` buffer.
            hv_ok("WHvRunVirtualProcessor", unsafe {
                WHvRunVirtualProcessor(
                    raw,
                    index,
                    (&raw mut out.0).cast(),
                    size_of::<Exit>() as u32,
                )
            })
        })?;
        Ok(out.0)
    }

    pub(crate) fn cancel(&self, index: u32) -> Result<(), VmmError> {
        self.with_handle("WHvCancelRunVirtualProcessor", |raw| {
            // SAFETY: `raw` is live under the read lock with vCPU `index` created.
            hv_ok("WHvCancelRunVirtualProcessor", unsafe {
                WHvCancelRunVirtualProcessor(raw, index, 0)
            })
        })
    }

    pub(crate) fn interrupt(&self, index: u32, vector: u32) -> Result<(), VmmError> {
        let what = WHV_INTERRUPT_CONTROL {
            Destination: index,
            Vector: vector,
            ..Default::default()
        };
        self.with_handle("WHvRequestInterrupt", |raw| {
            // SAFETY: `what` is a live `WHV_INTERRUPT_CONTROL` matching `size_of_val(&what)`.
            hv_ok("WHvRequestInterrupt", unsafe {
                WHvRequestInterrupt(raw, &what, size_of_val(&what) as u32)
            })
        })
    }

    pub(crate) fn get<const N: usize>(
        &self,
        index: u32,
        names: [i32; N],
    ) -> Result<[u64; N], VmmError> {
        let mut values = Aligned([WHV_REGISTER_VALUE::default(); N]);
        self.with_handle("WHvGetVirtualProcessorRegisters", |raw| {
            // SAFETY: `names` and `values.0` both have `N` elements; callers query 64-bit GPRs.
            hv_ok("WHvGetVirtualProcessorRegisters", unsafe {
                WHvGetVirtualProcessorRegisters(
                    raw,
                    index,
                    names.as_ptr(),
                    N as u32,
                    values.0.as_mut_ptr(),
                )
            })
        })?;
        // SAFETY: Callers only query 64-bit integer registers whose active union member is `Reg64`.
        Ok(values.0.map(|v| unsafe { v.Reg64 }))
    }

    pub(crate) fn set<const N: usize>(
        &self,
        index: u32,
        all: [(i32, WHV_REGISTER_VALUE); N],
    ) -> Result<(), VmmError> {
        let names = all.map(|x| x.0);
        let values = Aligned(all.map(|x| x.1));
        self.with_handle("WHvSetVirtualProcessorRegisters", |raw| {
            // SAFETY: `names` and `values.0` both have `N` elements of matching register types.
            hv_ok("WHvSetVirtualProcessorRegisters", unsafe {
                WHvSetVirtualProcessorRegisters(
                    raw,
                    index,
                    names.as_ptr(),
                    N as u32,
                    values.0.as_ptr(),
                )
            })
        })
    }
}

impl Drop for Partition {
    fn drop(&mut self) {
        if let Err(e) = self.close() {
            eprintln!("[fyrun] monitor WHvDeletePartition failed on drop: {e}");
        }
    }
}

pub(crate) fn reg(value: u64) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE {
        Reg128: WHV_UINT128 {
            Anonymous: WHV_UINT128_0 {
                Low64: value,
                High64: 0,
            },
        },
    }
}

pub(crate) fn segment(selector: u16, attributes: u16, limit: u32) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE {
        Segment: WHV_X64_SEGMENT_REGISTER {
            Base: 0,
            Limit: limit,
            Selector: selector,
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 {
                Attributes: attributes,
            },
        },
    }
}

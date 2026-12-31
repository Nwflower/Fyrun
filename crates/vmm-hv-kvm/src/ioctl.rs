//! KVM ioctl encoding on x86-64. Bind pointer requests to their exact buffer type.
use crate::ffi::*;
use std::{
    fs::File,
    io,
    os::fd::{AsRawFd, FromRawFd},
};
use vmm_contracts::VmmError;

pub fn error(op: &'static str, detail: impl ToString) -> VmmError {
    VmmError::HypervisorOp {
        op,
        detail: detail.to_string(),
    }
}

const fn io(nr: u64) -> u64 {
    0xae00 | nr
}
const fn iow<T>(nr: u64) -> u64 {
    (1 << 30) | ((size_of::<T>() as u64) << 16) | io(nr)
}
const fn ior<T>(nr: u64) -> u64 {
    (2 << 30) | ((size_of::<T>() as u64) << 16) | io(nr)
}
const fn iowr<T>(nr: u64) -> u64 {
    ior::<T>(nr) | iow::<T>(nr)
}

fn result(op: &'static str, rc: i32) -> Result<i32, VmmError> {
    if rc < 0 {
        Err(error(op, io::Error::last_os_error()))
    } else {
        Ok(rc)
    }
}

macro_rules! scalar {
    ($name:ident,$nr:literal) => {
        pub fn $name(fd: &File, arg: u64) -> Result<i32, VmmError> {
            // SAFETY: This _IO command takes a scalar argument, never a pointer.
            result(stringify!($name), unsafe {
                ioctl(fd.as_raw_fd(), io($nr), arg)
            })
        }
    };
}
scalar!(api_version, 0x00);
scalar!(extension, 0x03);
scalar!(run_size, 0x04);
scalar!(set_tss, 0x47);

pub fn create_vm(system: &File) -> Result<File, VmmError> {
    // SAFETY: KVM_CREATE_VM takes a machine type and returns a new owned VM fd.
    let fd = result("KVM_CREATE_VM", unsafe {
        ioctl(system.as_raw_fd(), io(0x01), 0u64)
    })?;
    // SAFETY: The successful ioctl transferred ownership of this descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub fn create_vcpu(vm: &File, id: u32) -> Result<File, VmmError> {
    // SAFETY: KVM_CREATE_VCPU takes an APIC id and returns a new owned vCPU fd.
    let fd = result("KVM_CREATE_VCPU", unsafe {
        ioctl(vm.as_raw_fd(), io(0x41), u64::from(id))
    })?;
    // SAFETY: The successful ioctl transferred ownership of this descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

macro_rules! pointer {
    ($name:ident,$code:expr,$ty:ty) => {
        pub fn $name(fd: &File, arg: &mut $ty) -> Result<i32, VmmError> {
            // SAFETY: The encoded UAPI request matches this live, exclusive buffer.
            result(stringify!($name), unsafe {
                ioctl(fd.as_raw_fd(), $code, arg as *mut $ty)
            })
        }
    };
}

pointer!(identity_map, iow::<u64>(0x48), u64);
pointer!(enable, iow::<EnableCap>(0xa3), EnableCap);
pointer!(map, iow::<Region>(0x46), Region);
pointer!(prefault, iowr::<Prefault>(0xd5), Prefault);
pointer!(signal_msi, iow::<Msi>(0xa5), Msi);
pointer!(irqfd, iow::<IrqFd>(0x76), IrqFd);
pub fn ioeventfd(fd: &File, arg: &mut IoEventFd) -> Result<(), VmmError> {
    // SAFETY: The request takes one initialized kvm_ioeventfd for this call.
    let rc = unsafe {
        ioctl(
            fd.as_raw_fd(),
            iow::<IoEventFd>(0x79),
            arg as *mut IoEventFd,
        )
    };
    if rc < 0 {
        return Err(ioevent_error(
            io::Error::last_os_error(),
            arg.flags & 4 == 0,
        ));
    }
    Ok(())
}

fn ioevent_error(e: io::Error, assign: bool) -> VmmError {
    if assign && e.kind() == io::ErrorKind::AlreadyExists {
        VmmError::InvalidConfig("KVM_IOEVENTFD: overlapping doorbell (EEXIST)".into())
    } else {
        error("KVM_IOEVENTFD", e)
    }
}

#[test]
fn only_duplicate_assignments_are_config_errors() {
    for (errno, assign, duplicate) in [(17, true, true), (17, false, false), (22, true, false)] {
        assert_eq!(
            matches!(
                ioevent_error(io::Error::from_raw_os_error(errno), assign),
                VmmError::InvalidConfig(_)
            ),
            duplicate
        );
    }
}
pointer!(interrupt, iow::<u32>(0x86), u32);
pointer!(get_regs, ior::<Regs>(0x81), Regs);
pointer!(set_regs, iow::<Regs>(0x82), Regs);
pointer!(get_sregs, ior::<Sregs>(0x83), Sregs);
pointer!(set_sregs, iow::<Sregs>(0x84), Sregs);
pointer!(get_lapic, ior::<Lapic>(0x8e), Lapic);
pointer!(set_lapic, iow::<Lapic>(0x8f), Lapic);
pointer!(get_mp, ior::<MpState>(0x98), MpState);
pointer!(set_mp, iow::<MpState>(0x99), MpState);
pointer!(get_events, ior::<Events>(0x9f), Events);
pointer!(set_events, iow::<Events>(0xa0), Events);
pointer!(get_xcrs, ior::<Xcrs>(0xa6), Xcrs);
pointer!(set_xcrs, iow::<Xcrs>(0xa7), Xcrs);

macro_rules! batch {
    ($name:ident,$code:expr,$ty:ty) => {
        pub fn $name(fd: &File, arg: &mut $ty) -> Result<i32, VmmError> {
            if arg.count() > arg.entries().len() {
                return Err(error(stringify!($name), "UAPI array too small"));
            }
            // SAFETY: Count was bounded by the contiguous, initialized array following the header.
            result(stringify!($name), unsafe {
                ioctl(fd.as_raw_fd(), $code, arg.as_mut_ptr())
            })
        }
    };
}
batch!(get_msrs, iowr::<Header>(0x88), Msrs);
batch!(set_msrs, iow::<Header>(0x89), Msrs);
pub fn supported_cpuid(fd: &File, table: &mut Cpuids) -> io::Result<()> {
    if table.count() > table.entries().len() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: nent fits the contiguous CPUID entry storage following the header.
    if unsafe { ioctl(fd.as_raw_fd(), iowr::<Header>(0x05), table.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
batch!(set_cpuid, iow::<Header>(0x90), Cpuids);
batch!(routing, iow::<Header>(0x6a), Routes);

pub fn run(fd: &File) -> io::Result<()> {
    // SAFETY: KVM_RUN operates on the vCPU's shared mapping and takes no pointer.
    if unsafe { ioctl(fd.as_raw_fd(), io(0x80), 0_u64) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn dirty(fd: &File, region: &Region, words: &mut [u64]) -> Result<(), VmmError> {
    if words.len() < (region.size as usize).div_ceil(4096 * 64) {
        return Err(error("KVM_GET_DIRTY_LOG", "short slot buffer"));
    }
    let arg = DirtyLog {
        slot: region.slot,
        pad: 0,
        bitmap: words.as_mut_ptr() as u64,
    };
    // SAFETY: Slot remains locked and unchanged, words covers its entire bitmap.
    result("KVM_GET_DIRTY_LOG", unsafe {
        ioctl(fd.as_raw_fd(), iow::<DirtyLog>(0x42), &raw const arg)
    })?;
    Ok(())
}

pub fn xsave(fd: &File, size: usize, blob: Option<&[u8]>) -> Result<Vec<u8>, VmmError> {
    let (code, mut buf) = match blob {
        Some(data) if data.len() == size.max(4096) => (iow::<Xsave>(0xa5), data.to_vec()),
        Some(_) => return Err(error("KVM_SET_XSAVE", "incorrect XSAVE length")),
        None if size == 0 => (ior::<Xsave>(0xa4), vec![0; 4096]),
        None => (ior::<Xsave>(0xcf), vec![0; size.max(4096)]),
    };
    // SAFETY: size is the VM's fixed XSAVE2 byte count, or zero for legacy XSAVE.
    result("KVM_XSAVE", unsafe {
        ioctl(fd.as_raw_fd(), code, buf.as_mut_ptr())
    })?;
    Ok(buf)
}

const _: () = {
    assert!(iow::<Region>(0x46) == 0x4020ae46);
    assert!(iowr::<Header>(0x05) == 0xc008ae05);
    assert!(ior::<Sregs>(0x83) == 0x8138ae83);
    assert!(iowr::<Prefault>(0xd5) == 0xc040aed5);
};

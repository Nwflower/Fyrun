//! x86-64 Linux UAPI. Each row checks sizeof and selected offsetof values.
use std::ffi::{c_int, c_long, c_void};
use std::mem::{offset_of, size_of};

macro_rules! abi {
    ($name:ident, $size:literal, { $($field:ident: $ty:ty),* }, $($member:ident = $off:literal),+) => {
        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct $name { $(pub $field: $ty),* }
        impl Default for $name {
            fn default() -> Self {
                // SAFETY: All members are integers, arrays of integers or zero-valid UAPI records.
                unsafe { std::mem::zeroed() }
            }
        }
        const _: () = {
            assert!(size_of::<$name>() == $size);
            $(assert!(offset_of!($name, $member) == $off);)+
        };
    };
}

abi!(Region, 32, {slot:u32, flags:u32, gpa:u64, size:u64, host:u64}, gpa=8, host=24);
abi!(DirtyLog, 16, {slot:u32, pad:u32, bitmap:u64}, bitmap=8);
abi!(Prefault, 64, {gpa:u64, size:u64, flags:u64, pad:[u64;5]}, flags=16);
abi!(EnableCap, 104, {cap:u32, flags:u32, args:[u64;4], pad:[u8;64]}, args=8);

abi!(Run, 2352, {
    request_interrupt_window:u8, immediate_exit:u8, pad:[u8;6], reason:u32,
    ready:u8, if_flag:u8, flags:u16, cr8:u64, apic_base:u64,
    exit:[u64;32], valid:u64, dirty:u64, sync:[u64;256]
}, immediate_exit=1, reason=8, exit=32, valid=288, sync=304);
abi!(Io, 16, {direction:u8, size:u8, port:u16, count:u32, offset:u64}, count=4, offset=8);
abi!(Mmio, 24, {gpa:u64, data:[u8;8], len:u32, write:u8}, data=8, len=16, write=20);
abi!(MsrExit, 24, {error:u8, pad:[u8;7], reason:u32, index:u32, data:u64}, index=12, data=16);

abi!(Regs, 144, {
    rax:u64, rbx:u64, rcx:u64, rdx:u64, rsi:u64, rdi:u64, rsp:u64, rbp:u64,
    r8:u64, r9:u64, r10:u64, r11:u64, r12:u64, r13:u64, r14:u64, r15:u64, rip:u64, rflags:u64
}, rsp=48, rbp=56, rip=128, rflags=136);
abi!(Segment, 24, {
    base:u64, limit:u32, selector:u16, kind:u8, present:u8, dpl:u8, db:u8,
    s:u8, l:u8, g:u8, avl:u8, unusable:u8, pad:u8
}, kind=14, present=15, unusable=22);
abi!(Dtable, 16, {base:u64, limit:u16, pad:[u16;3]}, limit=8);
abi!(Sregs, 312, {
    cs:Segment, ds:Segment, es:Segment, fs:Segment, gs:Segment, ss:Segment, tr:Segment, ldt:Segment,
    gdt:Dtable, idt:Dtable, cr0:u64, cr2:u64, cr3:u64, cr4:u64, cr8:u64, efer:u64,
    apic_base:u64, interrupt_bitmap:[u64;4]
}, tr=144, gdt=192, cr0=224, apic_base=272, interrupt_bitmap=280);
abi!(Msr, 16, {index:u32, reserved:u32, data:u64}, data=8);
abi!(MpState, 4, {value:u32}, value=0);
abi!(Xsave, 4096, {region:[u32;1024]}, region=0);
abi!(Lapic, 1024, {regs:[u8;1024]}, regs=0);
abi!(Events, 64, {
    exception:u8, vector:u8, has_error:u8, pending:u8, error:u32,
    interrupt:u8, irq:u8, soft:u8, shadow:u8, nmi:u8, nmi_pending:u8, masked:u8, pad:u8,
    sipi:u32, flags:u32, smi:[u8;4], triple:u8, reserved:[u8;26], has_payload:u8, payload:u64
}, interrupt=8, nmi=12, flags=20, has_payload=55, payload=56);
abi!(Xcr, 16, {index:u32, reserved:u32, value:u64}, value=8);
abi!(Xcrs, 392, {count:u32, flags:u32, entries:[Xcr;16], pad:[u64;16]}, entries=8, pad=264);
abi!(Cpuid, 40, {
    function:u32, index:u32, flags:u32, eax:u32, ebx:u32, ecx:u32, edx:u32, pad:[u32;3]
}, flags=8, eax=12, pad=28);

abi!(Route, 48, {gsi:u32, kind:u32, flags:u32, pad:u32, data:[u32;8]}, data=16);
abi!(Msi, 32, {lo:u32, hi:u32, data:u32, flags:u32, devid:u32, pad:[u8;12]}, devid=16);
abi!(IrqFd, 32, {fd:u32, gsi:u32, flags:u32, resamplefd:u32, pad:[u8;16]}, flags=8);
abi!(IoEventFd, 64, {
    value:u64, addr:u64, len:u32, fd:i32, flags:u32, pad:[u8;36]
}, addr=8, fd=20, flags=24);

// kvm_msrs, kvm_cpuid2 and kvm_irq_routing share an 8-byte flexible-array header.
abi!(Header, 8, {count:u32, flags:u32}, flags=4);
// Each entry is an integer-only UAPI record with no padding holes. Storage
// stays u64-aligned and the header count is never trusted as a slice bound.
macro_rules! batch {
    ($name:ident, $entry:ty) => {
        pub struct $name(Vec<u64>);
        impl $name {
            pub fn new(capacity: usize) -> Result<Self, vmm_contracts::VmmError> {
                const WORDS: usize = size_of::<$entry>() / 8;
                const _: () = assert!(size_of::<$entry>() % 8 == 0 && align_of::<$entry>() <= 8);
                let count =
                    u32::try_from(capacity).map_err(|e| crate::ioctl::error("KVM batch", e))?;
                let mut buf = Vec::new();
                let words = 1 + capacity * WORDS;
                buf.try_reserve_exact(words)
                    .map_err(|e| crate::ioctl::error("KVM batch", e))?;
                buf.resize(words, 0);
                buf[0] = u64::from(count);
                Ok(Self(buf))
            }

            pub fn count(&self) -> usize {
                self.0[0] as u32 as usize
            }

            pub fn entries(&mut self) -> &mut [$entry] {
                let len = (self.0.len() - 1) / (size_of::<$entry>() / 8);
                // SAFETY: aligned, initialized, exclusive storage after the header.
                unsafe { std::slice::from_raw_parts_mut(self.0.as_mut_ptr().add(1).cast(), len) }
            }

            pub fn as_mut_ptr(&mut self) -> *mut Header {
                self.0.as_mut_ptr().cast()
            }
        }
    };
}
batch!(Msrs, Msr);
batch!(Cpuids, Cpuid);
batch!(Routes, Route);

abi!(SigSet, 128, {words:[u64;16]}, words=0);
abi!(SigAction, 152, {handler:usize, mask:SigSet, flags:i32, restorer:usize}, flags=136, restorer=144);

unsafe extern "C" {
    pub fn ioctl(fd: c_int, request: u64, ...) -> c_int;
    pub fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: i64,
    ) -> *mut c_void;
    pub fn munmap(addr: *mut c_void, len: usize) -> c_int;
    pub fn __libc_current_sigrtmin() -> c_int;
    pub fn __libc_current_sigrtmax() -> c_int;
    pub fn sigaction(sig: c_int, action: *const SigAction, old: *mut SigAction) -> c_int;
    pub fn pthread_sigmask(how: c_int, set: *const SigSet, old: *mut SigSet) -> c_int;
    pub fn gettid() -> c_int;
    pub fn getpid() -> c_int;
    pub fn syscall(number: c_long, ...) -> c_long;
    pub fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
}

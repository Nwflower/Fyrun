//! Each KVM I/O batch is exposed one element at a time. Do not hold any
//! mapping references or locks across the exit callback.
use crate::{ffi, ioctl as k, vcpu::KvmVcpu};
use fyrun_hypervisor::HypervisorVcpu;
use fyrun_types::{
    ExitCompletion as Done, Gpa, IoAccess,
    IoDirection::{Read, Write},
    MmioAccess, MsrExit, VcpuExitHandler, VcpuExitReason as Exit, VcpuRunControl as Control,
    VmmError, X86PendingEvent,
};
use std::ptr;

#[derive(Clone, Copy)]
pub(crate) enum Pending {
    Canceled,
    Simple(Exit),
    Port(ffi::Io),
    Mmio(ffi::Mmio),
    Msr(ffi::MsrExit, bool),
}

fn bad(msg: &str) -> VmmError {
    k::error("KVM_RUN exit", msg)
}

impl KvmVcpu {
    pub(crate) fn decode(&mut self) -> Result<(), VmmError> {
        let run = self.state.run_ptr();
        // SAFETY: kvm_run is mapped and idle. Read only the exit reason and its
        // matching UAPI union member, never the concurrently written kick byte.
        let exit = unsafe {
            let data = (&raw const (*run).exit).cast::<u8>();
            match (*run).reason {
                2 => Pending::Port(data.cast::<ffi::Io>().read()),
                5 => Pending::Simple(Exit::Halt),
                6 => Pending::Mmio(data.cast::<ffi::Mmio>().read()),
                7 => {
                    (*run).request_interrupt_window = 0;
                    Pending::Simple(Exit::InterruptWindow)
                }
                8 => Pending::Simple(Exit::Shutdown),
                10 => {
                    self.pending = None;
                    return Ok(());
                }
                26 => Pending::Simple(Exit::IoapicEoi {
                    vector: data.read(),
                }),
                r @ (29 | 30) => Pending::Msr(data.cast::<ffi::MsrExit>().read(), r == 30),
                r @ (9 | 17) => return Err(fatal_exit(r, &(*run).exit)),
                r => Pending::Simple(Exit::Unknown(r)),
            }
        };
        self.pending = Some(exit);
        Ok(())
    }

    fn port_data(&self, io: ffi::Io) -> Result<*mut u8, VmmError> {
        let end = io
            .offset
            .checked_add(u64::from(io.count) * u64::from(io.size));
        if io.count == 0
            || !matches!(io.size, 1 | 2 | 4)
            || io.direction > 1
            || io.offset < size_of::<ffi::Run>() as u64
            || end.is_none_or(|e| e > self.state.len as u64)
        {
            return Err(bad("malformed port I/O"));
        }
        // SAFETY: The whole batch is within the mapped PIO area, beyond the run header.
        Ok(unsafe { self.state.run_ptr().cast::<u8>().add(io.offset as usize) })
    }

    fn describe(&self, p: Pending) -> Result<Exit, VmmError> {
        Ok(match p {
            Pending::Canceled => Exit::Canceled,
            Pending::Simple(e) => e,
            Pending::Port(io) => {
                let data = self.port_data(io)?;
                let mut value = [0; 4];
                if io.direction == 1 {
                    // SAFETY: port_data validated width and mapping. The stack array is separate.
                    unsafe {
                        ptr::copy_nonoverlapping(data, value.as_mut_ptr(), io.size as usize);
                    }
                }
                Exit::IoPort(IoAccess {
                    port: io.port,
                    size: io.size,
                    direction: if io.direction == 1 { Write } else { Read },
                    data: u32::from_le_bytes(value),
                    instruction_len: 0,
                })
            }
            Pending::Mmio(m) => {
                if !matches!(m.len, 1 | 2 | 4 | 8) || m.write > 1 {
                    return Err(bad("malformed MMIO"));
                }
                let mut bytes = [0; 8];
                if m.write == 1 {
                    bytes[..m.len as usize].copy_from_slice(&m.data[..m.len as usize]);
                }
                Exit::Mmio(MmioAccess {
                    gpa: Gpa(m.gpa),
                    size: m.len as u8,
                    direction: if m.write == 1 { Write } else { Read },
                    data: u64::from_le_bytes(bytes),
                    instruction_len: 0,
                })
            }
            Pending::Msr(m, is_write) => Exit::Msr(MsrExit {
                index: m.index,
                is_write,
                value: m.data,
                instruction_len: 0,
            }),
        })
    }

    pub(crate) fn dispatch(
        &mut self,
        handler: &dyn VcpuExitHandler,
    ) -> Result<Option<Control>, VmmError> {
        let p = self.pending.ok_or_else(|| bad("missing pending exit"))?;
        let exit = self.describe(p)?;
        let action = handler.on_exit(self.id, exit)?;
        let stop = match action {
            Done::Control(c) if c != Control::Continue => Some(c),
            _ => None,
        };
        let read = matches!(
            p,
            Pending::Port(ffi::Io { direction: 0, .. })
                | Pending::Mmio(ffi::Mmio { write: 0, .. })
                | Pending::Msr(_, false)
        );
        if read && stop.is_some() {
            // Re-deliver this exact read on resume. No dummy read and no KVM_RUN.
            return Ok(stop);
        }
        let mut next = None;
        match p {
            Pending::Port(mut io) => {
                match action {
                    Done::IoRead { value } if read => {
                        let dest = self.port_data(io)?;
                        // SAFETY: Checked PIO range, copying at most four bytes while idle.
                        unsafe {
                            ptr::copy_nonoverlapping(
                                value.to_le_bytes().as_ptr(),
                                dest,
                                io.size as usize,
                            );
                        }
                    }
                    Done::Continue | Done::Control(_) if !read => {}
                    _ => return Err(bad("wrong port completion")),
                }
                io.count -= 1;
                io.offset += u64::from(io.size);
                if io.count != 0 {
                    next = Some(Pending::Port(io));
                }
            }
            Pending::Mmio(m) => match action {
                Done::MmioRead { value } if read => {
                    // SAFETY: Matching MMIO union member. Only the runner writes these bytes.
                    unsafe {
                        let dst = (&raw mut (*self.state.run_ptr()).exit).cast::<ffi::Mmio>();
                        ptr::copy_nonoverlapping(
                            value.to_le_bytes().as_ptr(),
                            (&raw mut (*dst).data).cast(),
                            m.len as usize,
                        );
                    }
                }
                Done::Continue | Done::Control(_) if !read => {}
                _ => return Err(bad("wrong MMIO completion")),
            },
            Pending::Msr(mut m, write) => {
                m.error = 0;
                match action {
                    Done::MsrRead { value } if read => m.data = value,
                    Done::Continue | Done::Control(_) if write => {}
                    Done::InjectException { vector: 13, .. } => m.error = 1,
                    _ => return Err(bad("wrong MSR completion")),
                }
                // SAFETY: The vCPU is stopped at this MSR union member until the next KVM_RUN.
                unsafe {
                    (&raw mut (*self.state.run_ptr()).exit)
                        .cast::<ffi::MsrExit>()
                        .write(m);
                }
            }
            Pending::Canceled | Pending::Simple(_) => self.simple(exit, action)?,
        }
        self.pending = next;
        self.deferred = next.is_none() && !matches!(p, Pending::Canceled | Pending::Simple(_));
        if stop.is_some() && next.is_none() {
            self.quiesce_pending_exit()?;
        }
        Ok(stop)
    }

    fn simple(&mut self, exit: Exit, action: Done) -> Result<(), VmmError> {
        match action {
            Done::Control(c) if c != Control::Continue => {}
            _ if exit == Exit::Shutdown => return Err(bad("shutdown requires control")),
            Done::Continue | Done::Control(Control::Continue) => {}
            Done::InjectInterrupt { vector } if exit == Exit::InterruptWindow => {
                k::interrupt(&self.fd, &mut u32::from(vector))?;
            }
            Done::InjectException {
                vector,
                error_code,
                payload,
            } => {
                self.set_pending_event(X86PendingEvent::Exception {
                    vector,
                    error_code,
                    payload,
                })?;
            }
            Done::AdvanceRip(n) if (1..=15).contains(&n) => {
                let mut r = self.get_x86_regs()?;
                r.rip = r.rip.wrapping_add(n.into());
                self.set_x86_regs(&r)?;
            }
            _ => return Err(bad("incompatible completion")),
        }
        Ok(())
    }
}

fn fatal_exit(reason: u32, words: &[u64; 32]) -> VmmError {
    let detail = if reason == 9 {
        format!(
            "KVM_EXIT_FAIL_ENTRY hardware_entry_failure_reason={:#x} cpu={}",
            words[0], words[1] as u32
        )
    } else {
        let ndata = (words[0] >> 32) as usize;
        format!(
            "KVM_EXIT_INTERNAL_ERROR suberror={} ndata={ndata} data={:#x?}",
            words[0] as u32,
            &words[1..1 + ndata.min(16)]
        )
    };
    k::error("KVM_RUN", detail)
}

#[test]
fn fatal_exit_includes_cpu_and_bounded_internal_data() {
    let mut words = [0; 32];
    words[0] = 2 << 32 | 3;
    words[1..4].copy_from_slice(&[41, 42, 43]);
    let fail = fatal_exit(9, &words).to_string();
    assert!(fail.contains("cpu=41") && fail.contains("0x200000003"));
    let err = fatal_exit(17, &words).to_string();
    assert!(err.contains("suberror=3 ndata=2") && err.contains("0x2a") && !err.contains("0x2b"));
    words[0] = u64::MAX;
    words[17] = 0xabcd;
    assert!(!fatal_exit(17, &words).to_string().contains("0xabcd"));
}

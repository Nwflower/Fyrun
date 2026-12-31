use crate::{
    caps::Host,
    ffi::{self, IoEventFd, IrqFd, Msi, Routes},
    ioctl as k,
};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    os::fd::{AsRawFd, FromRawFd},
};
use vmm_contracts::{
    DoorbellMatch, DoorbellToken, GsiRoute, GsiTarget, IrqFdToken, MsiMessage, NotifierHandle,
    VmmError,
};

fn invalid(msg: &str) -> VmmError {
    VmmError::InvalidConfig(msg.into())
}

fn notifier(handle: NotifierHandle) -> Result<File, VmmError> {
    let NotifierHandle::LinuxEventFd(fd) = handle else {
        return Err(invalid("expected Linux eventfd"));
    };
    if fd < 0 {
        return Err(invalid("negative eventfd"));
    }
    // SAFETY: F_DUPFD_CLOEXEC takes an integer and returns an independent descriptor.
    let dup = unsafe { ffi::fcntl(fd, 1030, 0) };
    if dup < 0 {
        return Err(k::error(
            "duplicate eventfd",
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: Successful fcntl transferred ownership to this function.
    Ok(unsafe { File::from_raw_fd(dup) })
}

fn msi(h: &Host, msg: MsiMessage) -> Result<Msi, VmmError> {
    let hi = (msg.address >> 32) as u32;
    if msg.address as u32 & 0xfff0_0000 != 0xfee0_0000
        || hi & 0xff != 0
        || (hi != 0 && !h.x2apic_active)
    {
        return Err(invalid("MSI outside 0xFEEx_xxxx"));
    }
    Ok(Msi {
        lo: msg.address as u32,
        hi,
        data: msg.data,
        ..Default::default()
    })
}

pub fn signal(h: &Host, msg: MsiMessage) -> Result<(), VmmError> {
    if !h.msi {
        return Err(VmmError::Unsupported("KVM_SIGNAL_MSI"));
    }
    k::signal_msi(&h.vm, &mut msi(h, msg)?)?;
    Ok(())
}

/// Build a split-irqchip route from an IOAPIC physical destination.
/// The legacy IoapicPin variant carries no destination, so use this builder
/// when decoding a redirection entry with a specific xAPIC ID.
pub fn ioapic_route(
    pin: u8,
    vector: u8,
    level_triggered: bool,
    destination: u8,
) -> Result<GsiRoute, VmmError> {
    Ok(GsiRoute {
        gsi: u32::from(pin),
        target: GsiTarget::Msi(ioapic_message(pin, vector, level_triggered, destination)?),
    })
}

fn ioapic_message(
    pin: u8,
    vector: u8,
    level_triggered: bool,
    destination: u8,
) -> Result<MsiMessage, VmmError> {
    if pin >= 24 || vector < 16 {
        return Err(invalid("invalid IOAPIC pin or vector"));
    }
    Ok(MsiMessage {
        address: 0xfee0_0000 | u64::from(destination) << 12,
        data: u32::from(vector) | if level_triggered { 3 << 14 } else { 0 },
    })
}

pub fn routes(h: &Host, routes: &[GsiRoute]) -> Result<(), VmmError> {
    if !h.caps.split_irqchip {
        return Err(VmmError::Unsupported("split GSI routing"));
    }
    if routes.len() > h.gsis.min(4096) as usize {
        return Err(invalid("too many routes"));
    }
    let mut table = Routes::new(routes.len())?;
    let mut used = HashSet::new();
    for (dst, r) in table.entries().iter_mut().zip(routes) {
        if r.gsi >= h.gsis || !used.insert(r.gsi) {
            return Err(invalid("duplicate or invalid GSI"));
        }
        // Split irqchip accepts only MSI routes. The first 24 GSIs are IOAPIC pins.
        let msg = match r.target {
            GsiTarget::Msi(m) => m,
            GsiTarget::IoapicPin {
                pin,
                vector,
                level_triggered,
            } => {
                if u32::from(pin) != r.gsi {
                    return Err(invalid("pin does not match GSI"));
                }
                ioapic_message(pin, vector, level_triggered, 0)?
            }
        };
        let payload = msi(h, msg)?;
        dst.gsi = r.gsi;
        dst.kind = 2;
        dst.data[..3].copy_from_slice(&[payload.lo, payload.hi, payload.data]);
    }
    k::routing(&h.vm, &mut table)?;
    Ok(())
}

#[derive(Default)]
pub(crate) struct Registrations {
    next: u64,
    irqs: HashMap<IrqFdToken, (File, Option<File>, IrqFd)>,
    bells: HashMap<DoorbellToken, (File, IoEventFd)>,
}
impl Registrations {
    fn token(&mut self) -> Result<u64, VmmError> {
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| invalid("registration tokens exhausted"))?;
        Ok(self.next)
    }
    pub fn irq(
        &mut self,
        h: &Host,
        gsi: u32,
        handle: NotifierHandle,
        resample: Option<NotifierHandle>,
    ) -> Result<Option<IrqFdToken>, VmmError> {
        // x86 kvm_arch_irqfd_allowed requires the full kernel irqchip for
        // RESAMPLE. Split IOAPIC EOIs go to userspace even with cap 82.
        if resample.is_some() && (h.caps.split_irqchip || !h.resample) {
            return Ok(None);
        }
        if !h.irqfd || !h.caps.local_apic_emulation {
            return Ok(None);
        }
        let fd = notifier(handle)?;
        let resample = resample.map(notifier).transpose()?;
        if gsi >= h.gsis {
            return Err(invalid("GSI out of range"));
        }
        let token = IrqFdToken(self.token()?);
        let mut arg = irq_request(
            gsi,
            fd.as_raw_fd(),
            resample.as_ref().map(AsRawFd::as_raw_fd),
        );
        k::irqfd(&h.vm, &mut arg)?;
        self.irqs.insert(token, (fd, resample, arg));
        Ok(Some(token))
    }
    pub fn remove_irq(&mut self, vm: &File, t: IrqFdToken) -> Result<(), VmmError> {
        let (_, _, arg) = self.irqs.get(&t).ok_or_else(|| invalid("unknown irqfd"))?;
        k::irqfd(
            vm,
            &mut IrqFd {
                flags: 1,
                resamplefd: 0,
                ..*arg
            },
        )?;
        self.irqs.remove(&t);
        Ok(())
    }

    pub fn bell(
        &mut self,
        h: &Host,
        m: DoorbellMatch,
        handle: NotifierHandle,
    ) -> Result<Option<DoorbellToken>, VmmError> {
        let fd = notifier(handle)?;
        if !matches!(m.length, 0 | 1 | 2 | 4 | 8)
            || (m.length == 0 && m.match_value.is_some())
            || (m.length < 8 && m.match_value.is_some_and(|v| v >= (1u64 << (8 * m.length))))
            || m.gpa.0.checked_add(m.length as u64).is_none()
        {
            return Err(invalid("invalid ioeventfd range or datamatch"));
        }
        if !h.doorbells || (m.length == 0 && !h.any_length) {
            return Ok(None);
        }
        let token = DoorbellToken(self.token()?);
        let mut arg = IoEventFd {
            fd: fd.as_raw_fd(),
            addr: m.gpa.0,
            len: m.length,
            flags: u32::from(m.match_value.is_some()),
            value: m.match_value.unwrap_or_default(),
            ..Default::default()
        };
        k::ioeventfd(&h.vm, &mut arg)?;
        self.bells.insert(token, (fd, arg));
        Ok(Some(token))
    }

    pub fn remove_bell(&mut self, vm: &File, t: DoorbellToken) -> Result<(), VmmError> {
        let (_, arg) = self
            .bells
            .get(&t)
            .ok_or_else(|| invalid("unknown doorbell"))?;
        k::ioeventfd(
            vm,
            &mut IoEventFd {
                flags: arg.flags | 4,
                ..*arg
            },
        )?;
        self.bells.remove(&t);
        Ok(())
    }

    pub fn clear(&mut self, fd: &File) {
        for t in self.irqs.keys().copied().collect::<Vec<_>>() {
            if let Err(e) = self.remove_irq(fd, t) {
                eprintln!("KVM teardown: {e}");
            }
        }
        for t in self.bells.keys().copied().collect::<Vec<_>>() {
            if let Err(e) = self.remove_bell(fd, t) {
                eprintln!("KVM teardown: {e}");
            }
        }
    }
}

fn irq_request(gsi: u32, fd: i32, resample: Option<i32>) -> IrqFd {
    const KVM_IRQFD_FLAG_RESAMPLE: u32 = 1 << 1;
    IrqFd {
        gsi,
        fd: fd as u32,
        flags: if resample.is_some() {
            KVM_IRQFD_FLAG_RESAMPLE
        } else {
            0
        },
        resamplefd: resample.unwrap_or_default() as u32,
        ..Default::default()
    }
}

#[test]
fn resampling_uses_a_second_fd_only_on_request() {
    assert_eq!(std::mem::offset_of!(IrqFd, resamplefd), 12);
    let edge = irq_request(5, 61, None);
    let level = irq_request(5, 61, Some(62));
    assert_eq!((edge.flags, edge.resamplefd), (0, 0));
    assert_eq!(
        (level.gsi, level.fd, level.flags, level.resamplefd),
        (5, 61, 2, 62)
    );
}

#[test]
fn irqchip_mode_gates_assignment_and_failed_ioctls_release_fds() -> std::io::Result<()> {
    use std::{io::Read, os::unix::net::UnixStream};

    // Any KVM_IRQFD submitted to this VM fd must fail with ENOTTY.
    let mut host = Host {
        system: File::open("/dev/null")?,
        vm: File::open("/dev/null")?,
        caps: crate::baseline_kvm_caps(),
        run_size: 0,
        xsave2: 0,
        slots: 0,
        gsis: 24,
        irqfd: true,
        resample: true,
        userspace_msr: false,
        doorbells: false,
        any_length: false,
        msi: false,
        readonly: false,
        x2apic_active: false,
    };
    let mut regs = Registrations::default();
    // Socket peers let us observe whether either duplicate was leaked.
    let (trigger, trigger_peer) = UnixStream::pair()?;
    let (resample, resample_peer) = UnixStream::pair()?;
    let fd = NotifierHandle::LinuxEventFd(trigger.as_raw_fd());
    let ack = Some(NotifierHandle::LinuxEventFd(resample.as_raw_fd()));
    assert_eq!(regs.irq(&host, 7, fd, ack), Ok(None));
    assert_eq!(regs.next, 0);
    assert!(matches!(
        regs.irq(&host, 7, fd, None),
        Err(VmmError::HypervisorOp { op: "irqfd", .. })
    ));

    // Model a full kernel irqchip, then the userspace-only probe VM.
    host.caps.split_irqchip = false;
    assert!(matches!(
        regs.irq(&host, 7, fd, ack),
        Err(VmmError::HypervisorOp { op: "irqfd", .. })
    ));
    host.resample = false;
    assert_eq!(regs.irq(&host, 7, fd, ack), Ok(None));
    host.resample = true;
    host.caps.local_apic_emulation = false;
    assert_eq!(regs.irq(&host, 7, fd, ack), Ok(None));
    assert_eq!(regs.irq(&host, 7, fd, None), Ok(None));
    assert!(regs.irqs.is_empty());
    drop((trigger, resample));
    for mut peer in [trigger_peer, resample_peer] {
        peer.set_nonblocking(true)?;
        assert_eq!(peer.read(&mut [0])?, 0);
    }
    Ok(())
}

use crate::{ffi::*, ioctl as k};
use std::fs::File;
use vmm_contracts::{
    VmmError, X86CoreRegs, X86PendingEvent as Event, X86SegmentReg, X86SpecialRegs, X86TableReg,
    X86VcpuRunState as State,
};

macro_rules! copy_gprs{
    ($dst:ident,$src:ident,$($reg:ident),+)=>{ $($dst.$reg=$src.$reg;)+ };
    ($dst:ident,$src:ident)=>{copy_gprs!($dst,$src,rax,rbx,rcx,rdx,rsi,rdi,rbp,rsp,r8,r9,r10,r11,r12,r13,r14,r15,rip,rflags);};
}
pub fn get(fd: &File) -> Result<X86CoreRegs, VmmError> {
    let mut r = Regs::default();
    k::get_regs(fd, &mut r)?;
    let mut result = X86CoreRegs::default();
    copy_gprs!(result, r);
    Ok(result)
}
pub fn set(fd: &File, regs: &X86CoreRegs) -> Result<(), VmmError> {
    let mut r = Regs::default();
    copy_gprs!(r, regs);
    r.rflags |= 2;
    k::set_regs(fd, &mut r)?;
    Ok(())
}

impl From<Segment> for X86SegmentReg {
    fn from(s: Segment) -> Self {
        let mut attributes = u16::from(s.kind & 15) | (u16::from(s.dpl & 3) << 5);
        for (bit, v) in [
            (4, s.s),
            (7, s.present & !s.unusable),
            (12, s.avl),
            (13, s.l),
            (14, s.db),
            (15, s.g),
        ] {
            attributes |= u16::from(v & 1) << bit;
        }
        Self {
            base: s.base,
            limit: s.limit,
            selector: s.selector,
            attributes,
        }
    }
}
impl From<X86SegmentReg> for Segment {
    fn from(s: X86SegmentReg) -> Self {
        let bit = |n: u32| ((s.attributes >> n) & 1) as u8;
        Self {
            base: s.base,
            limit: s.limit,
            selector: s.selector,
            kind: (s.attributes & 15) as u8,
            present: bit(7),
            unusable: bit(7) ^ 1,
            dpl: ((s.attributes >> 5) & 3) as u8,
            s: bit(4),
            avl: bit(12),
            l: bit(13),
            db: bit(14),
            g: bit(15),
            pad: 0,
        }
    }
}
impl From<Dtable> for X86TableReg {
    fn from(t: Dtable) -> Self {
        Self {
            base: t.base,
            limit: t.limit,
        }
    }
}
impl From<X86TableReg> for Dtable {
    fn from(t: X86TableReg) -> Self {
        Self {
            base: t.base,
            limit: t.limit,
            pad: [0; 3],
        }
    }
}

fn read_sregs(fd: &File) -> Result<Sregs, VmmError> {
    let mut s = Sregs::default();
    k::get_sregs(fd, &mut s)?;
    Ok(s)
}
fn xcr0_value(x: &mut Xcrs) -> Result<&mut u64, VmmError> {
    x.entries
        .get_mut(..x.count as usize)
        .ok_or_else(|| k::error("KVM_GET_XCRS", "invalid XCR count"))?
        .iter_mut()
        .find(|r| r.index == 0)
        .map(|r| &mut r.value)
        .ok_or_else(|| k::error("KVM_GET_XCRS", "missing XCR0"))
}

pub fn special(fd: &File) -> Result<X86SpecialRegs, VmmError> {
    let s = read_sregs(fd)?;
    let mut x = Xcrs::default();
    k::get_xcrs(fd, &mut x)?;
    let xcr0 = *xcr0_value(&mut x)?;
    Ok(X86SpecialRegs {
        cs: s.cs.into(),
        ds: s.ds.into(),
        es: s.es.into(),
        fs: s.fs.into(),
        gs: s.gs.into(),
        ss: s.ss.into(),
        tr: s.tr.into(),
        ldtr: s.ldt.into(),
        gdtr: s.gdt.into(),
        idtr: s.idt.into(),
        cr0: s.cr0,
        cr2: s.cr2,
        cr3: s.cr3,
        cr4: s.cr4,
        cr8: s.cr8,
        efer: s.efer,
        apic_base: s.apic_base,
        xcr0,
    })
}
pub fn set_special(fd: &File, s: &X86SpecialRegs) -> Result<(), VmmError> {
    if s.xcr0 & 1 == 0 {
        return Err(VmmError::InvalidConfig("XCR0 must enable x87".into()));
    }
    let mut old = read_sregs(fd)?;
    let mut raw = Sregs {
        cs: s.cs.into(),
        ds: s.ds.into(),
        es: s.es.into(),
        fs: s.fs.into(),
        gs: s.gs.into(),
        ss: s.ss.into(),
        tr: s.tr.into(),
        ldt: s.ldtr.into(),
        gdt: s.gdtr.into(),
        idt: s.idtr.into(),
        cr0: s.cr0,
        cr2: s.cr2,
        cr3: s.cr3,
        cr4: s.cr4,
        cr8: s.cr8,
        efer: s.efer,
        apic_base: s.apic_base,
        interrupt_bitmap: old.interrupt_bitmap,
    };
    let mut x = Xcrs::default();
    k::get_xcrs(fd, &mut x)?;
    *xcr0_value(&mut x)? = s.xcr0;
    k::set_sregs(fd, &mut raw)?;
    if let Err(e) = k::set_xcrs(fd, &mut x) {
        k::set_sregs(fd, &mut old)
            .map_err(|undo| k::error("restore SREGS", format!("{e}, rollback: {undo}")))?;
        return Err(e);
    }
    Ok(())
}
pub fn state(fd: &File) -> Result<State, VmmError> {
    let mut s = MpState::default();
    k::get_mp(fd, &mut s)?;
    match s.value {
        0 => Ok(State::Runnable),
        1 => Ok(State::WaitForInit),
        2 => Ok(State::WaitForSipi),
        3 => Ok(State::Halted),
        value => Err(k::error(
            "KVM_GET_MP_STATE",
            format!("unrepresentable state {value}"),
        )),
    }
}
pub fn set_state(fd: &File, s: State) -> Result<(), VmmError> {
    let value = match s {
        State::Runnable => 0,
        State::WaitForInit => 1,
        State::WaitForSipi => 2,
        State::Halted => 3,
    };
    k::set_mp(fd, &mut MpState { value })?;
    Ok(())
}
pub fn lapic(fd: &File) -> Result<Vec<u8>, VmmError> {
    let mut l = Lapic::default();
    k::get_lapic(fd, &mut l)?;
    Ok(l.regs.to_vec())
}
pub fn set_lapic(fd: &File, data: &[u8]) -> Result<(), VmmError> {
    let regs = data
        .try_into()
        .map_err(|_| VmmError::InvalidConfig("LAPIC state requires 1024 bytes".into()))?;
    k::set_lapic(fd, &mut Lapic { regs })?;
    Ok(())
}
fn events(fd: &File) -> Result<Events, VmmError> {
    let mut e = Events::default();
    k::get_events(fd, &mut e)?;
    Ok(e)
}
pub fn pending(fd: &File) -> Result<Event, VmmError> {
    let e = events(fd)?;
    Ok(if e.exception | e.pending != 0 {
        Event::Exception {
            vector: e.vector,
            error_code: (e.has_error != 0).then_some(e.error),
            payload: if e.has_payload != 0 {
                e.payload
            } else if e.vector == 14 {
                read_sregs(fd)?.cr2
            } else {
                0
            },
        }
    } else if e.nmi | e.nmi_pending != 0 {
        Event::Nmi
    } else if e.interrupt != 0 {
        Event::Interrupt { vector: e.irq }
    } else {
        Event::None
    })
}
pub fn set_pending(fd: &File, event: Event) -> Result<(), VmmError> {
    let mut e = events(fd)?;
    e.exception = 0;
    e.pending = 0;
    e.interrupt = 0;
    e.soft = 0;
    e.nmi = 0;
    e.nmi_pending = 0;
    e.has_payload = 0;
    e.has_error = 0;
    e.flags |= 1; // KVM_VCPUEVENT_VALID_NMI_PENDING
    let mut rollback = None;
    match event {
        Event::None => {}
        Event::Nmi => e.nmi_pending = 1,
        Event::Interrupt { vector } => {
            e.interrupt = 1;
            e.irq = vector;
        }
        Event::Exception {
            vector,
            error_code,
            payload,
        } => {
            if vector >= 32 || vector == 2 {
                return Err(VmmError::InvalidConfig("invalid exception vector".into()));
            }
            e.exception = 1;
            e.vector = vector;
            e.has_error = u8::from(error_code.is_some());
            e.error = error_code.unwrap_or_default();
            if vector == 14 {
                let old = read_sregs(fd)?;
                k::set_sregs(
                    fd,
                    &mut Sregs {
                        cr2: payload,
                        ..old
                    },
                )?;
                rollback = Some(old);
            }
        }
    }
    if let Err(err) = k::set_events(fd, &mut e) {
        if let Some(mut old) = rollback {
            k::set_sregs(fd, &mut old)
                .map_err(|undo| k::error("restore CR2", format!("{err}, rollback: {undo}")))?;
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn xcr0_update_preserves_extended_entries() {
    let mut x = Xcrs {
        count: 2,
        ..Default::default()
    };
    x.entries[0].index = 3;
    x.entries[0].value = 42;
    *xcr0_value(&mut x).unwrap() = 7;
    assert_eq!(
        (x.count, x.entries[0].value, x.entries[1].value),
        (2, 42, 7)
    );
    x.count = 1;
    assert!(xcr0_value(&mut x).is_err());
    x.count = 17;
    assert!(xcr0_value(&mut x).is_err());
}

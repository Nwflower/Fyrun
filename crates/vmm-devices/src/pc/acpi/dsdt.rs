use super::{aml::*, darwin, encode::table, pci, prt};
use crate::pc::PlatformConfig;
use vmm_contracts::VmmError;

#[derive(PartialEq, Eq)]
pub(super) enum Mode {
    Direct,
    Firmware,
    Apple,
}

pub(super) fn build(c: &PlatformConfig, mode: Mode) -> Result<Vec<u8>, VmmError> {
    let mut aml = name(b"PICF", integer(0));
    aml.extend(method(b"_PIC", 1, b"\x70\x68PICF".to_vec()));
    let mut sleep = vec![4];
    sleep.extend(integer(c.pm.s5.into()));
    sleep.extend([0, 0, 0]);
    aml.extend(name(b"_S5_", block(&[0x12], sleep)));

    let mut root = pci::root(c)?;
    let mut lpc = name(b"_ADR", integer(0x001f_0000));
    lpc.extend(prt::fields());
    if mode == Mode::Direct {
        let mut com = name(b"_HID", string("PNP0501"));
        let mut resources = io(0x3f8, 8);
        resources.extend([0x22, 1 << 4, 0]); // IRQ 4
        com.extend(name(b"_CRS", resource(resources)));
        lpc.extend(device(b"COM1", com));
    }
    let mut rtc = name(b"_HID", string("PNP0B00"));
    rtc.extend(name(b"_CRS", resource(io(0x70, 2))));
    lpc.extend(device(b"RTC_", rtc));
    if c.smc_present {
        // EISAID("APP0001") = 06 10 00 01 in AML byte order.
        let mut smc = name(b"_HID", integer(0x0100_1006));
        smc.extend(name(b"_STA", integer(11)));
        let mut resources = io(0x300, 32);
        resources.extend([0x22, 0x40, 0]);
        smc.extend(name(b"_CRS", resource(resources)));
        lpc.extend(device(b"SMC_", smc));
    }
    let mut fw = name(b"_HID", string("QEMU0002"));
    // Firmware discovers DMA at offset four within the fw_cfg I/O resource.
    fw.extend(name(b"_CRS", resource(io(0x510, 12))));
    lpc.extend(device(b"FWCF", fw));
    if mode == Mode::Apple {
        lpc.extend(darwin::ec());
    }
    root.extend(device(b"LPCB", lpc));
    root.extend(prt::tables()?);
    let mut scope = b"_SB_".to_vec();
    scope.extend(device(b"PCI0", root));
    if mode == Mode::Apple {
        for id in 0..c.cpu.count()? {
            scope.extend(darwin::cpu(id as u8));
        }
    }
    aml.extend(block(&[0x10], scope));
    let mut t = table(b"DSDT", 2, 36 + aml.len());
    t[36..].copy_from_slice(&aml);
    Ok(t)
}

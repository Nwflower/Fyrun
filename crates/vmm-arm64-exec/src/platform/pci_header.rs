//! Side-effect-free standard PCI header snapshot used by ECAM rollback and VMState.
use super::pcie::PciEndpoint;
use vmm_contracts::VmmError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PciHeader {
    pub(crate) command: u16,
    pub(crate) bars: [u32; 6],
    pub(crate) line: u8,
}

pub(crate) fn read_header(endpoint: &dyn PciEndpoint) -> Result<PciHeader, VmmError> {
    let command = (endpoint.config_read(0x04, 4)? & 0xffff) as u16;
    let mut bars = [0u32; 6];
    for (index, bar) in bars.iter_mut().enumerate() {
        *bar = endpoint.config_read(0x10 + 4 * index as u16, 4)?;
    }
    let line = (endpoint.config_read(0x3c, 4)? & 0xff) as u8;
    Ok(PciHeader {
        command,
        bars,
        line,
    })
}

pub(crate) fn write_header(endpoint: &dyn PciEndpoint, header: &PciHeader) -> Result<(), VmmError> {
    endpoint.config_write(0x04, 4, u32::from(header.command))?;
    for (index, &bar) in header.bars.iter().enumerate() {
        endpoint.config_write(0x10 + 4 * index as u16, 4, bar)?;
    }
    endpoint.config_write(0x3c, 4, u32::from(header.line))
}

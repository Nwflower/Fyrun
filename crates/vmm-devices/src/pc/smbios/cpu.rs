use super::encode::{Tables, word};
use crate::pc::CpuTopology;
use vmm_contracts::VmmError;

pub(super) fn build(cpu: CpuTopology, t: &mut Tables, apple: bool) -> Result<(), VmmError> {
    for socket in 0..cpu.sockets {
        let mut r = vec![0; 42];
        r[4..8].copy_from_slice(&[1, 3, 2, 2]);
        r[16] = 3;
        if apple {
            word(&mut r, 18, 100);
            word(&mut r, 20, 3200);
            word(&mut r, 22, 3200);
        }
        r[24] = 0x41; // populated, enabled
        r[25] = 2;
        for offset in [26, 28, 30] {
            word(&mut r, offset, 0xffff);
        }
        r[35..38].copy_from_slice(&[cpu.cores, cpu.cores, cpu.cores * cpu.threads]);
        word(
            &mut r,
            38,
            4 | if cpu.cores > 1 { 8 } else { 0 } | if cpu.threads > 1 { 16 } else { 0 },
        );
        word(&mut r, 40, 2);
        t.add(
            4,
            0x400 + u16::from(socket),
            r,
            &[&format!("CPU{socket}"), "Reims", "Virtual x86-64"],
        )?;
    }
    Ok(())
}

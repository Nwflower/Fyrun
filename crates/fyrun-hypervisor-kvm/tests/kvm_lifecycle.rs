#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

#[allow(dead_code)]
mod common;

use common::*;
use fyrun_hypervisor_kvm::{HypervisorVm, KvmVm, ioapic_route};
use fyrun_types::*;

#[test]
fn physical_pin_routes_encode_apic_id_and_asserted_level() {
    for destination in [0, 1, 127, 255] {
        for level in [false, true] {
            let route = ioapic_route(7, 0x41, level, destination).unwrap();
            assert_eq!(route.gsi, 7);
            assert_eq!(
                route.target,
                GsiTarget::Msi(MsiMessage {
                    address: 0xfee0_0000 + u64::from(destination) * 4096,
                    data: if level { 0xc041 } else { 0x41 },
                })
            );
        }
    }
    assert!(ioapic_route(24, 0x41, false, 1).is_err());
    assert!(ioapic_route(7, 15, true, 1).is_err());
}

#[test]
fn live_pflash_and_surviving_vcpu() {
    #[derive(Clone)]
    #[repr(align(4096))]
    struct Page([u8; 4096]);
    let mut flash = vec![Page([0; 4096]); 1024];
    flash[1].0[..2].copy_from_slice(&[0xe6, 0xe9]);
    let vm = KvmVm::new(config()).unwrap();
    let mapping = HostMapping {
        host_ptr: flash.as_mut_ptr() as usize,
        byte_len: 0x400000,
        backing: HostRegionKind::Anonymous,
        backing_offset: 0,
        prot: MemoryProt::RWX,
        track_dirty: false,
    };
    // SAFETY: flash outlives both the VM and its surviving vCPU.
    let token = unsafe { vm.map_region(Gpa(0xffc0_0000), mapping) }.unwrap();
    vm.unmap_region(token).unwrap();
    // SAFETY: same backing now holds the real-mode guest until its vCPU drops.
    unsafe { vm.map_region(Gpa(0), mapping) }.unwrap();
    let mut cpu = Machine::cpu(&vm, 0);
    drop(vm);
    run(&mut cpu, |exit| {
        assert!(matches!(exit, VcpuExitReason::IoPort(io) if io.port == 0xe9));
        STOP
    });
}

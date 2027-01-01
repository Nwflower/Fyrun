mod common;

mod q35_core {
    mod devices_irq;
    mod direct;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mod kvm;
    mod lifecycle;
    mod media;
    mod platform;
    mod stdio;
    mod topology_pci;
}

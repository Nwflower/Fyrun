#![cfg(all(windows, target_arch = "x86_64"))]

mod common;

mod whp_core {
    mod cpuid_x2apic;
    mod hardening;
    mod probe;
}

mod common;

mod platform {
    mod boot;
    mod clock;
    mod cpu_migration;
    mod cpu_snapshot;
    mod endpoints;
    mod fiq;
    mod gic;
    mod its_rollback;
    mod pending_interrupts;
    mod psci;
    mod rtc_pci_restore;
    mod snapshot_rollback;
    mod topology;
    mod uart_rtc;
    mod vmstate;
}

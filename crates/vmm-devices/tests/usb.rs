mod support;
use support::wireless as wireless_support;

mod usb {
    use crate::support::usb as support;

    mod erst_sg;
    mod uac_trackpad;
    mod xhci_concurrency;
    mod xhci_core;
    mod xhci_faults_vmstate;
    mod xhci_hid;
    mod xhci_transfers;
}

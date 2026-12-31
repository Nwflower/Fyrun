mod support;
use support::usb as usb_support;

mod wireless {
    use crate::support::wireless as support;
    use crate::support::wireless::wlan as harness;

    mod bt_clock;
    mod bt_usb;
    mod records;
    mod vmstate;
    mod wlan;
}

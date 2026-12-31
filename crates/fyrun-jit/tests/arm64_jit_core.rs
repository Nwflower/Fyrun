use fyrun_testkit::arm64::fixtures as common;

mod jit_core {
    mod arm64e;
    mod crypto_acceleration;
    mod crypto_native;
    mod exclusive_loops;
    mod exit_profile;
    mod floating_point;
    mod integer;
    mod parity;
    mod registers;
    mod sysreg_barriers;
}

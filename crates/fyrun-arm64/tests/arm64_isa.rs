use fyrun_testkit::arm64::fixtures as common;

mod isa {
    mod arm64e;
    mod decoder;
    mod differential;
    mod fp_and_atomics;
    mod mmu;
    mod neon_lse;
    mod neon_shift;
    mod pauth;
    mod sysregs;
}

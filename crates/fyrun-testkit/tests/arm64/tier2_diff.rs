use fyrun_testkit::arm64::{
    SmpWorkload, Tier2Workload, check_smp_parity, check_tier2_parity, check_tier2_qemu_parity,
};
use fyrun_types::{PauthPolicy, VmmError};

const POLICIES: [PauthPolicy; 3] = [
    PauthPolicy::FullQarma5,
    PauthPolicy::ImpdefFast,
    PauthPolicy::NullCompat,
];

#[test]
fn all_images_bit_exact() -> Result<(), VmmError> {
    let mut cases = 0;
    for policy in POLICIES {
        for kind in Tier2Workload::ALL {
            let retired = check_tier2_parity(kind, policy, 5)?;
            println!("{kind:?} {policy:?} retired={retired}");
            assert!(retired > 0);
            cases += 1;
        }
    }
    assert_eq!(cases, 33);
    Ok(())
}

#[test]
fn smp_differential() -> Result<(), VmmError> {
    let mut cases = 0;
    for policy in POLICIES {
        for kind in [SmpWorkload::LseAtomicsSmp, SmpWorkload::IndependentCompute] {
            for cores in [1, 2, 4] {
                check_smp_parity(kind, policy, cores, 64)?;
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 18);
    Ok(())
}

#[test]
fn invalid_inputs_do_not_count_as_cases() {
    assert!(check_tier2_parity(Tier2Workload::IntAlu, PauthPolicy::FullQarma3, 1).is_err());
    assert!(check_tier2_parity(Tier2Workload::IntAlu, POLICIES[0], 0).is_err());
    assert!(check_smp_parity(SmpWorkload::LseAtomicsSmp, POLICIES[0], 0, 1).is_err());
    assert!(check_tier2_qemu_parity(0).is_err());
}

#[test]
#[ignore = "live QEMU TCG 33-case Tier2 external UART differential"]
fn tier2_qemu_differential() -> Result<(), VmmError> {
    let cases = check_tier2_qemu_parity(5)?;
    assert_eq!(cases, 33);
    println!("EXECUTED={cases}");
    Ok(())
}

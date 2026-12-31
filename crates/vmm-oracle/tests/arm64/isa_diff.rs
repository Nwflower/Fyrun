use vmm_contracts::VmmError;
use vmm_oracle::arm64::isa_probes::{check_isa, qemu_available};

#[test]
fn isa_differential() -> Result<(), VmmError> {
    let live = qemu_available();
    let (local, tcg) = check_isa(live)?;
    assert_eq!(local, 18);
    assert_eq!(tcg, if live { 17 } else { 0 });
    println!("EXECUTED={local} QEMU={tcg}");
    Ok(())
}

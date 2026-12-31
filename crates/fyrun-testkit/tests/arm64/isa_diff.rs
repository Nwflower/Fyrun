use fyrun_testkit::arm64::isa_probes::{check_isa, qemu_available};
use fyrun_types::VmmError;

#[test]
fn isa_differential() -> Result<(), VmmError> {
    let live = qemu_available();
    let (local, tcg) = check_isa(live)?;
    assert_eq!(local, 18);
    assert_eq!(tcg, if live { 17 } else { 0 });
    println!("EXECUTED={local} QEMU={tcg}");
    Ok(())
}

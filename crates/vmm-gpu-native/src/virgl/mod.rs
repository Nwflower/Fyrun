//! Windows x64 VirGL renderer and migration eligibility.
mod backend;
pub use backend::create;

fn migration_ready(live: bool) -> crate::Result<()> {
    if live {
        Err(vmm_contracts::VmmError::VmState(
            "VirGL live 3D state".into(),
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn check_save_ready_rejects_live_3d() {
        assert!(matches!(
            migration_ready(true),
            Err(vmm_contracts::VmmError::VmState(_))
        ));
        assert!(migration_ready(false).is_ok());
    }
}

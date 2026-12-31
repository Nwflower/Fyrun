use vmm_oracle::soak;

#[test]
fn soak_oracle() -> soak::Result<()> {
    soak::run()
}

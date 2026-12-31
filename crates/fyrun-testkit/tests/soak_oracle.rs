use fyrun_testkit::soak;

#[test]
fn soak_oracle() -> soak::Result<()> {
    soak::run()
}

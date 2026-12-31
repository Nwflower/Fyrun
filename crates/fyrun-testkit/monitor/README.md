# Standalone WHP monitor

Run on Windows x64 with WHP enabled and the Rust bare-metal target installed.

```powershell
rustup target add x86_64-unknown-none
cargo test --locked -p fyrun-testkit --test arm64_oracle standalone_monitor -- --ignored --nocapture
```

The test builds a flat image from source, checks its header and exercises
failed entry followed by fresh partitions. A scoped watchdog cancels a run
after five seconds. The vCPU is dropped before unmapping RAM on success or
error. Each writable and read-only case compares with the original WHP
probe and the uncached ARM interpreter for both page sizes.

## ABI v1

All fields are little-endian 64-bit words. See [abi.rs](abi.rs) for the
boot record and entry registers. The image starts with magic, version and
exact byte length. The host sets up one long-mode vCPU, ring stacks, IDT
and supervisor mappings. Entry at image + 24 checks the boot record and
returns to ring 3. Gates at +0x40, +0x80 and +0xc0 handle page faults,
remapping and completion. The result words hold fault count, reserved,
last ARM PC, denied flag, FAR, ESR and status. A successful run requires
COMPLETE and a single OUT of 0x5a to port 0xe9. Port 0xef indicates failure.
Only trusted test images built from this source are supported.

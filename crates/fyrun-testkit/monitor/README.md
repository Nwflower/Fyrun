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

## ABI v2

The caller builds the image and translation together. v1 images and records
are rejected before vCPU entry. All fields are little-endian 64-bit words.
The image starts with magic, version and exact byte length. The host sets
up one long-mode vCPU, ring stacks, IDT and supervisor mappings. RDI carries
the remap address. Entry at image + 24 checks the boot record and returns
to ring 3. Gates at +0x40, +0x80, +0xc0 and +0x100 handle page faults,
remapping, completion and unsupported accesses.

[abi.rs](abi.rs) defines the fixed boot prefix and its validation. The
read-only boot page contains up to 64 sorted fault records after the prefix.
Each record has the exact x86 offset from USER, ARM PC, write bit and abort
stub offset. Only a matching RIP and access type can trigger a refill.
On success IRETQ retries the same MOV. An architectural abort redirects
IRETQ to a per-site spill stub that materializes the live GPRs preceding
the faulting operation and exits. NZCV is materialized after each flag
producer. No writeback occurs until the memory operation succeeds.

The original six-word comparison uses its original register pins and a
common completion stub. Mixed blocks reuse the software JIT allocator and
integer emitter. R10 points to an isolated ring-3 page at 0xc000. The host
reads and writes only scalar slots at offsets supplied by the same JIT
build. No host handles or pointers cross the interface.

The result words hold fault count, remap count, last ARM PC, denied flag,
FAR, ESR, status and unsupported access count. Success requires COMPLETE
and a single OUT of 0x5a to port 0xe9. Port 0xef indicates failure.
Only trusted test images built from this source are supported.

## Scope and checks

* The live monitor uses one TTBR0 regime, EL0 data, 32-bit physical
  addresses, 4 or 16 KiB granules and a 16 MiB shadow aperture. Table
  reads are restricted to separate supervisor RAM. Only Normal data pages
  backed by guest RAM can populate the shadow. A remap invalidates every
  4 KiB subpage. The experiment changes one page descriptor per run.
* The mixed test varies root, backing frames, virtual address and depth
  (2, 3, 4). It touches all subpages before and after the remap and checks
  every X register, NZCV, both full frames, shadow entries and abort state
  against the uncached interpreter. Hardware tests never fall back.
* Host-only tests cover EL0/EL1, PAN, UAO, read/write/fetch, descriptor
  faults and table restrictions. Block mappings and memory attributes have
  separate policy tests. ASID tags do not imply live context switching.
  Device, misaligned and cross-page accesses increment the unsupported
  counter and stop the probe. These paths do not emulate the operation.
  Negative WHP tests also reject missing fault sites and page tables
  pointing into the monitor, with no shadow mapping or store committed.
  This harness has no device emulation or full-machine backend selection.

```powershell
cargo test --locked -p fyrun-testkit --lib hw_mmu_probe
cargo test --locked -p fyrun-jit --lib hardware::
```

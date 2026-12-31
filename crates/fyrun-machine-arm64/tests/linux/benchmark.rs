#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use super::workload;

#[test]
#[ignore = "release timing on one host with a cold code cache"]
fn release_e003() -> Result<(), &'static str> {
    if cfg!(debug_assertions) {
        return Err("use --release");
    }
    for (kind, (name, _)) in workload::KINDS.into_iter().enumerate() {
        for (p, policy) in workload::POLICIES.into_iter().enumerate() {
            let (a, b, n, s) = workload::compare(kind, p, 256);
            let a = a.as_secs_f64() * 1e3;
            let b = b.as_secs_f64() * 1e3;
            let rate = 100. * s.fast_hits as f64 / (s.fast_hits + s.fast_misses) as f64;
            println!(
                "{name} {policy:?} retired={n} interp={a:.6}ms {:.3}ns/insn jit={b:.6}ms {:.3}ns/insn fast={}/{} ({rate:.3}%) compiled={} chained={} speedup={:.4}x",
                a * 1e6 / n as f64,
                b * 1e6 / n as f64,
                s.fast_hits,
                s.fast_hits + s.fast_misses,
                s.compiled_blocks,
                s.chained_transitions,
                a / b
            );
        }
    }
    Ok(())
}

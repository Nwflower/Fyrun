"""Stable public row IDs. Changing the protocol requires a catalog revision."""
from dataclasses import dataclass

USER = "card1_user"
HYPERVISOR = "card2_hypervisor"
HIGH = "higher_is_better"
LOW = "lower_is_better"
TITLES = {USER: "User performance", HYPERVISOR: "Hypervisor engineering"}


@dataclass(frozen=True)
class Metric:
    label: str
    unit: str
    direction: str
    wall_budget_s: int
    card: str
    pareto_group: str | None = None

    def __post_init__(self):
        if self.direction not in (HIGH, LOW) or self.card not in TITLES:
            raise ValueError("invalid metric direction or card")
        if type(self.wall_budget_s) is not int or not 0 < self.wall_budget_s < 180:
            raise ValueError("wall budget must be between 1 and 179 s")

    @property
    def arrow(self):
        return "↑" if self.direction == HIGH else "↓"


METRICS = {
    "cpu_single_7z": Metric("7-Zip · single", "MIPS", HIGH, 30, USER),
    "cpu_multi_7z": Metric("7-Zip · multi", "MIPS", HIGH, 30, USER),
    "gpu_gemm_fp32": Metric("FP32 GEMM · 2048²", "GFLOPS", HIGH, 30, USER, "gpu"),
    "browser_motionmark": Metric("MotionMark 1.3.1", "score", HIGH, 150, USER),
    "display_fps_p99": Metric("Frame pacing · P99", "fps", HIGH, 30, USER),
    "disk_4k_rand_iops": Metric("4 KiB mixed · QD32", "IOPS", HIGH, 15, USER),
    "cold_boot_login_s": Metric("Cold boot to login", "s", LOW, 150, USER),
    "whp_vmexit_ns": Metric("VM exit · round trip", "ns", LOW, 30, HYPERVISOR),
    "arm64_jit_gm_vs_tcg": Metric("ARM64 · E005 GM / TCG", "×", HIGH, 150, HYPERVISOR, "jit"),
    "arm64_jit_4k_tlb_cpi": Metric("MmuTlbWalk4K", "CPI", LOW, 30, HYPERVISOR),
    "arm64_jit_smp_4c_scaling": Metric("LseAtomicsSmp · 4c/1c", "×", HIGH, 30, HYPERVISOR),
    "vram_idle_mib": Metric("Idle VRAM", "MiB", LOW, 15, HYPERVISOR, "gpu"),
    "snapshot_restore_ms": Metric("Snapshot · save + restore", "ms", LOW, 120, HYPERVISOR),
}

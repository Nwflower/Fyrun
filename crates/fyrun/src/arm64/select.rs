//! Pure ARM64 execution-engine selection and default monitor image lookup.
use super::args::Arm64Args;
use fyrun_machine_arm64::{PauthPolicy, SmpEngineKind};
#[cfg(any(all(windows, target_arch = "x86_64", feature = "rootstock"), test))]
use std::path::{Path, PathBuf};

/// Default ARM64 `auto` selection prefers Rootstock Monitor on Windows x86-64 when WHP and a
/// valid monitor image are available, falling back to JIT otherwise.
pub(crate) const PREFER_MONITOR_DEFAULT: bool = true;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EngineRequest {
    Auto,
    Jit,
    Interp,
    Whp,
    Monitor,
}

impl EngineRequest {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Jit => "jit",
            Self::Interp => "interp",
            Self::Whp => "whp",
            Self::Monitor => "monitor",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectedEngine {
    Smp(SmpEngineKind),
    Monitor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Each variant is produced under a specific platform/feature cfg.
pub(crate) enum MonitorProbe {
    Ready,
    FeatureDisabled,
    UnsupportedPlatform,
    WhpUnavailable,
    ImageMissing,
    ImageInvalid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SelectionInput {
    pub(crate) request: EngineRequest,
    pub(crate) prefer_monitor: bool,
    pub(crate) monitor_probe: MonitorProbe,
    pub(crate) explicit_monitor_path: bool,
    pub(crate) jit_supported: bool,
    pub(crate) sse2_on_avx2_host: bool,
    pub(crate) monitor_blocker: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SelectionDecision {
    pub(crate) engine: SelectedEngine,
    pub(crate) reason: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SelectionError {
    Cli(String),
    WhpUnavailable(String),
    Runtime(String),
}

fn fallback_smp(jit_supported: bool, sse2_on_avx2_host: bool) -> SelectedEngine {
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    {
        if jit_supported && !sse2_on_avx2_host {
            SelectedEngine::Smp(SmpEngineKind::Jit)
        } else {
            SelectedEngine::Smp(SmpEngineKind::Interpreter)
        }
    }
    #[cfg(not(all(target_arch = "x86_64", any(windows, target_os = "linux"))))]
    {
        let _ = (jit_supported, sse2_on_avx2_host);
        SelectedEngine::Smp(SmpEngineKind::Interpreter)
    }
}

fn monitor_probe_error(prefix: &str, probe: MonitorProbe, detail: Option<&str>) -> SelectionError {
    let suffix = detail
        .filter(|s| !s.is_empty())
        .map(|s| format!(": {s}"))
        .unwrap_or_default();
    match probe {
        MonitorProbe::FeatureDisabled => SelectionError::Cli(format!(
            "{prefix} requires Cargo feature 'rootstock'{suffix}"
        )),
        MonitorProbe::UnsupportedPlatform => {
            SelectionError::Cli(format!("{prefix} requires Windows x86-64{suffix}"))
        }
        MonitorProbe::WhpUnavailable => SelectionError::WhpUnavailable(format!(
            "{prefix} requires Windows Hypervisor Platform{suffix}"
        )),
        MonitorProbe::ImageMissing => SelectionError::Runtime(format!(
            "{prefix}: monitor image not found (pass --monitor <path> or place rootstock.bin beside executable){suffix}"
        )),
        MonitorProbe::ImageInvalid => SelectionError::Runtime(format!(
            "{prefix}: invalid or incompatible monitor image{suffix}"
        )),
        MonitorProbe::Ready => SelectionError::Runtime(format!("{prefix}: ready")),
    }
}

/// Pure engine selection function covering explicit requests, `auto`, blockers, and fallbacks.
pub(crate) fn select_arm64_engine(
    input: SelectionInput,
    probe_detail: Option<&str>,
) -> Result<SelectionDecision, SelectionError> {
    match input.request {
        EngineRequest::Monitor => {
            if let Some(blocker) = input.monitor_blocker {
                return Err(SelectionError::Cli(format!(
                    "--engine monitor does not support {blocker}"
                )));
            }
            if input.monitor_probe == MonitorProbe::Ready {
                Ok(SelectionDecision {
                    engine: SelectedEngine::Monitor,
                    reason: "explicit --engine monitor",
                })
            } else {
                Err(monitor_probe_error(
                    "--engine monitor",
                    input.monitor_probe,
                    probe_detail,
                ))
            }
        }
        EngineRequest::Jit => {
            if input.explicit_monitor_path {
                return Err(SelectionError::Cli(
                    "--monitor cannot be combined with --engine jit".into(),
                ));
            }
            if !input.jit_supported {
                return Err(SelectionError::Cli(
                    "--engine jit requires x86_64 Windows or Linux".into(),
                ));
            }
            if input.sse2_on_avx2_host {
                return Err(SelectionError::Runtime(
                    "ARM64 requested_engine=jit actual_engine=none: SSE2 profile on AVX2 host requires --engine interp".into(),
                ));
            }
            Ok(SelectionDecision {
                engine: fallback_smp(true, false),
                reason: "explicit --engine jit",
            })
        }
        EngineRequest::Interp => {
            if input.explicit_monitor_path {
                return Err(SelectionError::Cli(
                    "--monitor cannot be combined with --engine interp".into(),
                ));
            }
            Ok(SelectionDecision {
                engine: SelectedEngine::Smp(SmpEngineKind::Interpreter),
                reason: "explicit --engine interp",
            })
        }
        EngineRequest::Whp => {
            if input.explicit_monitor_path {
                return Err(SelectionError::Cli(
                    "--monitor cannot be combined with --engine whp".into(),
                ));
            }
            Ok(SelectionDecision {
                engine: SelectedEngine::Smp(SmpEngineKind::Whp),
                reason: "explicit --engine whp",
            })
        }
        EngineRequest::Auto => {
            if input.explicit_monitor_path {
                if let Some(blocker) = input.monitor_blocker {
                    return Err(SelectionError::Cli(format!(
                        "--monitor cannot be combined with {blocker}"
                    )));
                }
                if input.monitor_probe == MonitorProbe::Ready {
                    return Ok(SelectionDecision {
                        engine: SelectedEngine::Monitor,
                        reason: "explicit --monitor image",
                    });
                }
                return Err(monitor_probe_error(
                    "--monitor",
                    input.monitor_probe,
                    probe_detail,
                ));
            }
            if input.prefer_monitor {
                if input.monitor_blocker.is_none() && input.monitor_probe == MonitorProbe::Ready {
                    return Ok(SelectionDecision {
                        engine: SelectedEngine::Monitor,
                        reason: "auto: WHP and monitor image available",
                    });
                }
                let reason = if let Some(blocker) = input.monitor_blocker {
                    blocker_fallback_reason(blocker)
                } else {
                    match input.monitor_probe {
                        MonitorProbe::FeatureDisabled => "auto: rootstock feature disabled",
                        MonitorProbe::UnsupportedPlatform => "auto: host is not Windows x86-64",
                        MonitorProbe::WhpUnavailable => "auto: WHP unavailable",
                        MonitorProbe::ImageMissing => "auto: monitor image not found",
                        MonitorProbe::ImageInvalid => "auto: monitor image invalid",
                        MonitorProbe::Ready => "auto: default JIT",
                    }
                };
                let engine = fallback_smp(input.jit_supported, input.sse2_on_avx2_host);
                return Ok(SelectionDecision { engine, reason });
            }
            let engine = fallback_smp(input.jit_supported, input.sse2_on_avx2_host);
            let reason = if input.jit_supported && input.sse2_on_avx2_host {
                "auto: SSE2 profile on AVX2 host requires interp"
            } else if input.jit_supported {
                "auto: default JIT"
            } else {
                "auto: default interpreter"
            };
            Ok(SelectionDecision { engine, reason })
        }
    }
}

fn blocker_fallback_reason(blocker: &'static str) -> &'static str {
    match blocker {
        "--load-state" => "auto: --load-state requires JIT/interpreter",
        "--save-state-on-exit" => "auto: --save-state-on-exit requires JIT/interpreter",
        "--xnu-boot" => "auto: --xnu-boot requires JIT/interpreter",
        "--trace-pc" => "auto: --trace-pc requires JIT/interpreter",
        "--trace-el0-svc" => "auto: --trace-el0-svc requires JIT/interpreter",
        "--emit-jit-stats" => "auto: --emit-jit-stats requires JIT/interpreter",
        "--telemetry-log" => "auto: --telemetry-log requires JIT/interpreter",
        "--budget" => "auto: --budget requires JIT/interpreter",
        "--slice-budget" => "auto: --slice-budget requires JIT/interpreter",
        "non-full --pauth" => "auto: non-full --pauth requires JIT/interpreter",
        "--profile" => "auto: --profile requires JIT/interpreter",
        "--plugin-spec" => "auto: --plugin-spec requires JIT/interpreter",
        _ => "auto: option requires JIT/interpreter",
    }
}

/// Returns the first CLI option that prevents Monitor execution, if any.
pub(crate) fn monitor_blocker(args: &Arm64Args<'_>) -> Option<&'static str> {
    if args.load_state.is_some() {
        Some("--load-state")
    } else if args.save_state.is_some() {
        Some("--save-state-on-exit")
    } else if args.xnu {
        Some("--xnu-boot")
    } else if !args.boot.watch_pcs.is_empty() {
        Some("--trace-pc")
    } else if args.boot.trace_el0_svc.is_some() {
        Some("--trace-el0-svc")
    } else if args.explicit_jit_stats {
        Some("--emit-jit-stats")
    } else if args.telemetry_log.is_some() {
        Some("--telemetry-log")
    } else if args.explicit_budget {
        Some("--budget")
    } else if args.explicit_slice_budget {
        Some("--slice-budget")
    } else if args.config.exec_config.pauth_policy != PauthPolicy::FullQarma5 {
        Some("non-full --pauth")
    } else if args.profile.is_some() {
        Some("--profile")
    } else if args.plugin.is_some() {
        Some("--plugin-spec")
    } else {
        None
    }
}

/// Default search locations for `rootstock.bin` relative to the running `fyrun` executable.
#[cfg(any(all(windows, target_arch = "x86_64", feature = "rootstock"), test))]
pub(crate) fn candidate_monitor_paths(exe_path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(2);
    let Some(dir) = exe_path.parent() else {
        return out;
    };
    if let Some(parent) = dir.parent() {
        out.push(parent.join("share").join("rootstock.bin"));
    }
    out.push(dir.join("rootstock.bin"));
    out
}

pub(crate) fn sse2_on_avx2_host(a: &Arm64Args<'_>) -> bool {
    #[cfg(target_arch = "x86_64")]
    let host_avx2 = is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let host_avx2 = false;
    host_avx2
        && a.profile
            .as_ref()
            .is_some_and(|p| p.host_simd_cap == fyrun_types::HostSimdCap::Sse2)
}

pub(crate) fn resolve_runtime(
    a: &Arm64Args<'_>,
) -> Result<
    (
        SelectedEngine,
        Option<super::monitor::OpenedMonitor>,
        &'static str,
    ),
    crate::shared::cli_args::AppError,
> {
    let should_probe = a.engine == EngineRequest::Monitor
        || (a.engine == EngineRequest::Auto && (a.monitor.is_some() || PREFER_MONITOR_DEFAULT));
    let (monitor_probe, opened_monitor, probe_detail) = if should_probe {
        super::monitor::probe_monitor(a.monitor)
    } else {
        (MonitorProbe::ImageMissing, None, None)
    };
    let decision = select_arm64_engine(
        SelectionInput {
            request: a.engine,
            prefer_monitor: PREFER_MONITOR_DEFAULT,
            monitor_probe,
            explicit_monitor_path: a.monitor.is_some(),
            jit_supported: cfg!(all(
                target_arch = "x86_64",
                any(windows, target_os = "linux")
            )),
            sse2_on_avx2_host: sse2_on_avx2_host(a),
            monitor_blocker: monitor_blocker(a),
        },
        probe_detail.as_deref(),
    )
    .map_err(|e| match e {
        SelectionError::Cli(msg) => crate::shared::cli_args::AppError::Cli(msg),
        SelectionError::WhpUnavailable(msg) => {
            crate::shared::cli_args::AppError::WhpUnavailable(msg)
        }
        SelectionError::Runtime(msg) => crate::shared::cli_args::AppError::Runtime(msg),
    })?;
    Ok((decision.engine, opened_monitor, decision.reason))
}

#[cfg(test)]
mod tests;

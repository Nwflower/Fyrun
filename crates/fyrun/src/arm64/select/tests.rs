#![cfg(test)]
use super::*;

fn smp_jit() -> SelectedEngine {
    fallback_smp(true, false)
}

#[test]
fn table_driven_engine_selection() {
    struct Case {
        name: &'static str,
        input: SelectionInput,
        expected: Result<SelectedEngine, &'static str>,
        reason_contains: Option<&'static str>,
    }
    let base = SelectionInput {
        request: EngineRequest::Auto,
        monitor_probe: MonitorProbe::Ready,
        explicit_monitor_path: false,
        jit_supported: true,
        sse2_on_avx2_host: false,
        monitor_blocker: None,
    };
    let cases = [
        Case {
            name: "auto_prefers_monitor_when_ready",
            input: base,
            expected: Ok(SelectedEngine::Monitor),
            reason_contains: Some("WHP and monitor image available"),
        },
        Case {
            name: "auto_falls_back_when_whp_missing",
            input: SelectionInput {
                monitor_probe: MonitorProbe::WhpUnavailable,
                ..base
            },
            expected: Ok(smp_jit()),
            reason_contains: Some("WHP unavailable"),
        },
        Case {
            name: "auto_falls_back_when_image_missing",
            input: SelectionInput {
                monitor_probe: MonitorProbe::ImageMissing,
                ..base
            },
            expected: Ok(smp_jit()),
            reason_contains: Some("monitor image not found"),
        },
        Case {
            name: "auto_falls_back_when_image_invalid",
            input: SelectionInput {
                monitor_probe: MonitorProbe::ImageInvalid,
                ..base
            },
            expected: Ok(smp_jit()),
            reason_contains: Some("monitor image invalid"),
        },
        Case {
            name: "auto_falls_back_when_feature_disabled",
            input: SelectionInput {
                monitor_probe: MonitorProbe::FeatureDisabled,
                ..base
            },
            expected: Ok(smp_jit()),
            reason_contains: Some("rootstock feature disabled"),
        },
        Case {
            name: "auto_falls_back_on_non_windows_x64",
            input: SelectionInput {
                monitor_probe: MonitorProbe::UnsupportedPlatform,
                ..base
            },
            expected: Ok(smp_jit()),
            reason_contains: Some("not Windows x86-64"),
        },
        Case {
            name: "auto_falls_back_on_load_state",
            input: SelectionInput {
                monitor_blocker: Some("--load-state"),
                ..base
            },
            expected: Ok(smp_jit()),
            reason_contains: Some("--load-state"),
        },
        Case {
            name: "auto_with_explicit_monitor_and_load_state_selects_jit",
            input: SelectionInput {
                explicit_monitor_path: true,
                monitor_blocker: Some("--load-state"),
                ..base
            },
            expected: Ok(smp_jit()),
            reason_contains: Some("--load-state"),
        },
        Case {
            name: "auto_with_explicit_monitor_and_load_state_ignores_missing_image",
            input: SelectionInput {
                explicit_monitor_path: true,
                monitor_probe: MonitorProbe::ImageMissing,
                monitor_blocker: Some("--load-state"),
                ..base
            },
            expected: Ok(smp_jit()),
            reason_contains: Some("--load-state"),
        },
        Case {
            name: "auto_falls_back_on_trace_pc",
            input: SelectionInput {
                monitor_blocker: Some("--trace-pc"),
                ..base
            },
            expected: Ok(smp_jit()),
            reason_contains: Some("--trace-pc"),
        },
        Case {
            name: "auto_falls_back_to_interp_on_sse2_avx2_with_profile",
            input: SelectionInput {
                monitor_blocker: Some("--profile"),
                sse2_on_avx2_host: true,
                ..base
            },
            expected: Ok(SelectedEngine::Smp(SmpEngineKind::Interpreter)),
            reason_contains: Some("--profile"),
        },
        Case {
            name: "auto_with_explicit_monitor_path_uses_monitor",
            input: SelectionInput {
                explicit_monitor_path: true,
                ..base
            },
            expected: Ok(SelectedEngine::Monitor),
            reason_contains: Some("explicit --monitor"),
        },
        Case {
            name: "auto_with_explicit_monitor_path_errors_on_bad_image",
            input: SelectionInput {
                explicit_monitor_path: true,
                monitor_probe: MonitorProbe::ImageInvalid,
                ..base
            },
            expected: Err("invalid or incompatible monitor image"),
            reason_contains: None,
        },
        Case {
            name: "explicit_monitor_succeeds_when_ready",
            input: SelectionInput {
                request: EngineRequest::Monitor,
                ..base
            },
            expected: Ok(SelectedEngine::Monitor),
            reason_contains: Some("explicit --engine monitor"),
        },
        Case {
            name: "explicit_monitor_never_falls_back_on_missing_whp",
            input: SelectionInput {
                request: EngineRequest::Monitor,
                monitor_probe: MonitorProbe::WhpUnavailable,
                ..base
            },
            expected: Err("Windows Hypervisor Platform"),
            reason_contains: None,
        },
        Case {
            name: "explicit_monitor_never_falls_back_on_missing_image",
            input: SelectionInput {
                request: EngineRequest::Monitor,
                monitor_probe: MonitorProbe::ImageMissing,
                ..base
            },
            expected: Err("monitor image not found"),
            reason_contains: None,
        },
        Case {
            name: "explicit_monitor_never_falls_back_on_disabled_feature",
            input: SelectionInput {
                request: EngineRequest::Monitor,
                monitor_probe: MonitorProbe::FeatureDisabled,
                ..base
            },
            expected: Err("rootstock"),
            reason_contains: None,
        },
        Case {
            name: "explicit_monitor_rejects_snapshot_blocker",
            input: SelectionInput {
                request: EngineRequest::Monitor,
                monitor_blocker: Some("--load-state"),
                ..base
            },
            expected: Err("--load-state"),
            reason_contains: None,
        },
        Case {
            name: "explicit_jit_never_switches_to_monitor",
            input: SelectionInput {
                request: EngineRequest::Jit,
                ..base
            },
            expected: Ok(smp_jit()),
            reason_contains: Some("explicit --engine jit"),
        },
        Case {
            name: "explicit_jit_rejects_explicit_monitor_path",
            input: SelectionInput {
                request: EngineRequest::Jit,
                explicit_monitor_path: true,
                ..base
            },
            expected: Err("--monitor cannot be combined"),
            reason_contains: None,
        },
        Case {
            name: "explicit_jit_rejects_sse2_on_avx2",
            input: SelectionInput {
                request: EngineRequest::Jit,
                sse2_on_avx2_host: true,
                ..base
            },
            expected: Err("actual_engine=none"),
            reason_contains: None,
        },
        Case {
            name: "explicit_whp_rejects_monitor_path",
            input: SelectionInput {
                request: EngineRequest::Whp,
                explicit_monitor_path: true,
                ..base
            },
            expected: Err("--monitor cannot be combined"),
            reason_contains: None,
        },
        Case {
            name: "explicit_interp_rejects_monitor_path",
            input: SelectionInput {
                request: EngineRequest::Interp,
                explicit_monitor_path: true,
                ..base
            },
            expected: Err("--monitor cannot be combined"),
            reason_contains: None,
        },
    ];

    for case in cases {
        let result = select_arm64_engine(case.input, None);
        match case.expected {
            Ok(expected_engine) => {
                let decision = result.unwrap_or_else(|e| panic!("{}: {e:?}", case.name));
                assert_eq!(decision.engine, expected_engine, "{}", case.name);
                if let Some(needle) = case.reason_contains {
                    assert!(
                        decision.reason.contains(needle),
                        "{}: reason {:?} missing {:?}",
                        case.name,
                        decision.reason,
                        needle
                    );
                }
            }
            Err(needle) => {
                let err = result.expect_err(case.name);
                let msg = match err {
                    SelectionError::Cli(s)
                    | SelectionError::WhpUnavailable(s)
                    | SelectionError::Runtime(s) => s,
                };
                assert!(
                    msg.contains(needle),
                    "{}: error {:?} missing {:?}",
                    case.name,
                    msg,
                    needle
                );
            }
        }
    }
}

#[test]
fn default_monitor_candidates_check_share_then_exe_dir() {
    let exe = Path::new("/opt/fyrun/bin/fyrun");
    assert_eq!(
        candidate_monitor_paths(exe),
        vec![
            PathBuf::from("/opt/fyrun/share/rootstock.bin"),
            PathBuf::from("/opt/fyrun/bin/rootstock.bin"),
        ]
    );
}

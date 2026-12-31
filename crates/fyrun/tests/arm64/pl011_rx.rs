//! Scripted PL011 input through both public ARM64 entry points.
use fyrun_testkit::process::ManagedChild;
use std::{
    fs::{self, File},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

struct Rig(PathBuf);
impl Drop for Rig {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn tx(words: &mut Vec<u32>, text: &str) {
    for byte in text.bytes() {
        words.extend([0x52800002 | (u32::from(byte) << 5), 0x39000002]); // mov w2; strb w2,[x0]
    }
}

fn guest(prompts: &[&str]) -> Vec<u8> {
    let mut words = vec![0xd2a12000]; // x0 = PL011_BASE
    for prompt in prompts {
        tx(&mut words, prompt);
        // Poll FR.RXFE and read DR. Keep the first byte in w1 across the prefix.
        let read = [0xb9401801, 0x3727ffe1, 0x39400001]; // ldr; tbnz w1,#4,-4; ldrb
        words.extend(read);
        tx(&mut words, "GOT:");
        words.extend([
            0x39000001, // strb w1,[x0]
            0x7100283f, // cmp w1,#10
            0x540000a0, // b.eq +20
        ]);
        words.extend(read);
        words.push(0x17fffffa); // b -24 to echo
    }
    words.extend([0x52800100, 0x72b08000, 0xd4000002]); // PSCI SYSTEM_OFF
    words.into_iter().flat_map(u32::to_le_bytes).collect()
}

fn run(entry: &[&str], prompts: &[&str], args: &[&str], code: i32) -> (Vec<u8>, String) {
    static ID: AtomicUsize = AtomicUsize::new(0);
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(format!(
            ".debug/tmp/pl011-rx-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
    fs::create_dir_all(&dir).unwrap();
    let rig = Rig(dir);
    let path = &rig.0;
    fs::write(path.join("probe"), guest(prompts)).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
    cmd.current_dir(path)
        .args(entry)
        .args([
            "--engine",
            "interp",
            "--image",
            "probe",
            "--memory-mib",
            "16",
            "--timeout-secs",
            "5",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(File::create(path.join("out")).unwrap())
        .stderr(File::create(path.join("err")).unwrap());
    let end = ManagedChild::spawn(&mut cmd)
        .unwrap()
        .wait_or_terminate(Duration::from_secs(15))
        .unwrap();
    let err = fs::read_to_string(path.join("err")).unwrap();
    assert!(
        end.confirmed_dead_after_drop && !end.timed_out,
        "{args:?}: {err}"
    );
    assert_eq!(end.exit_code, Some(code), "{args:?}: {err}");
    (fs::read(path.join("out")).unwrap(), err)
}

const ARM: &[&str] = &["arm64"];
const ALIAS: &[&str] = &["run", "--arch", "arm64"];

#[test]
fn signed_hex_is_not_a_byte_escape() {
    for entry in [ARM, ALIAS] {
        run(entry, &[], &["--send", r"\x+1"], 2);
        run(entry, &[], &["--send-after", r"A=\x+1"], 2);
    }
}

#[test]
fn help_is_only_an_option_in_flag_position() {
    for entry in [ARM, ALIAS] {
        for flag in ["--help", "-h"] {
            let (_, usage) = run(entry, &[], &[flag], 0);
            assert!(usage.contains("Usage: fyrun arm64"), "{usage}");
            run(entry, &[], &["--send-delay-ms", flag], 2);
            let (out, _) = run(
                entry,
                &["?"],
                &["--send", flag, "--send", r"\n", "--send-delay-ms", "0"],
                0,
            );
            assert_eq!(out, format!("?GOT:{flag}\n").as_bytes());
        }
    }
}

#[test]
fn invalid_script_is_a_cli_error() {
    for args in [
        ["--send-after", "missing"],
        ["--send-after", "=empty"],
        ["--send-after", r"p=\x1"],
        ["--send", r"\xGG"],
        ["--send-delay-ms", "-1"],
        ["--send-delay-ms", "+1"],
        ["--send-delay-ms", "1s"],
        ["--send-delay-ms", "60001"],
        ["--send-delay-ms", ""],
    ] {
        run(ARM, &[], &args, 2);
    }
    run(ARM, &[], &["--send"], 2);
}

#[test]
fn prompt_echo() {
    let (out, err) = run(
        ARM,
        &["PROMPT> "],
        &[
            "--send-after",
            r"PROMPT> =hello\n",
            "--send-delay-ms",
            "0",
            "--expect",
            "GOT:hello",
        ],
        0,
    );
    assert!(err.contains("matched=true"), "{err}");
    assert!(out.starts_with(b"PROMPT> GOT:hello"), "{out:?}");
}

#[test]
fn immediate_input_via_run_alias() {
    let (_, err) = run(
        ALIAS,
        &["PROMPT> "],
        &[
            "--send",
            r"hi\n",
            "--send-delay-ms",
            "0",
            "--expect",
            "GOT:hi",
            "--quiet-serial",
        ],
        0,
    );
    assert!(err.contains("matched=true"), "{err}");
}

#[test]
fn identical_prompts_consume_distinct_matches() {
    let (out, err) = run(
        ARM,
        &["# ", "# "],
        &[
            "--send-after",
            r"# =one\n",
            "--send-after",
            r"# =two\n",
            "--send-delay-ms",
            "1",
        ],
        0,
    );
    assert_eq!(out, b"# GOT:one\n# GOT:two\n");
    assert!(err.contains("SystemOff"), "{err}");
}

#[test]
fn queued_prompts_empty_payloads_and_escapes() {
    let (out, _) = run(
        ARM,
        &["AABB"],
        &[
            "--send",
            "",
            "--send-after",
            "AA=",
            "--send-after",
            r"BB=a=b\t\e\\\r\x21",
            "--send",
            r"\n",
            "--send-delay-ms",
            "10",
        ],
        0,
    );
    assert_eq!(out, b"AABBGOT:a=b\t\x1b\\\r!\n");
}

#[test]
fn stop_interrupts_delay_and_unmatched_wait() {
    for step in ["PROMPT> =later", "absent=never"] {
        let (_, err) = run(
            ARM,
            &["PROMPT> "],
            &[
                "--send-after",
                step,
                "--send-delay-ms",
                "60000",
                "--expect",
                "PROMPT> ",
            ],
            0,
        );
        assert!(err.contains("matched=true"), "{err}");
    }
}

#[test]
fn overlapping_prompt_cannot_reuse_last_matched_byte() {
    let (out, err) = run(
        ARM,
        &["ababa", ""],
        &[
            "--send-after",
            r"aba=one\n",
            "--send-after",
            r"aba=two\n",
            "--send-delay-ms",
            "0",
            "--budget",
            "100000",
        ],
        0,
    );
    assert_eq!(out, b"ababaGOT:one\n");
    assert!(err.contains("Budget"), "{err}");
}

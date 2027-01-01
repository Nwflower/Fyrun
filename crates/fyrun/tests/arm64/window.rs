//! Stop at a deliberately absent library after CLI validation. No GPU is needed.
use fyrun_testkit::process::ManagedChild;
use std::{
    fs::{self, File},
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};

struct Rig(PathBuf);
impl Rig {
    fn new(name: &str) -> Self {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!(".debug/tmp/k5-{}-{name}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("probe"), 0xd503201fu32.to_le_bytes()).unwrap();
        Self(path)
    }

    fn run(&self, args: &[&str], lib: bool, expected: i32) -> String {
        self.launch(&["arm64"], args, lib, expected, "1")
    }

    fn launch(
        &self,
        mode: &[&str],
        args: &[&str],
        lib: bool,
        expected: i32,
        budget: &str,
    ) -> String {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&self.0)
            .args(mode)
            .args(["--image", "probe", "--memory-mib", "16", "--budget", budget])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(self.0.join("err")).unwrap());
        if lib {
            cmd.args(["--reims-gpu-lib", "absent-k5-lib"]);
        }
        let result = ManagedChild::spawn(&mut cmd)
            .unwrap()
            .wait_or_terminate(Duration::from_secs(15))
            .unwrap();
        let err = fs::read_to_string(self.0.join("err")).unwrap();
        assert!(
            result.confirmed_dead_after_drop && !result.timed_out,
            "{err}"
        );
        assert_eq!(result.exit_code, Some(expected), "{args:?}: {err}");
        err
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn native_options_require_a_library_and_reach_the_loader() {
    let rig = Rig::new("native");
    for args in [
        &["--window"][..],
        &["--native-fullscreen"],
        &["--exit-hotkey", "Ctrl+F12"],
        &["--display", "1600x900"],
        &[
            "--window",
            "--native-fullscreen",
            "--exit-hotkey",
            "Ctrl+Shift+F",
            "--display",
            "1280X720",
        ],
    ] {
        assert!(rig.run(args, false, 2).contains("--reims-gpu-lib"));
        assert!(rig.run(args, true, 1).contains("absent-k5-lib"));
    }
}

#[test]
fn rejects_invalid_options_before_loading() {
    let rig = Rig::new("invalid");
    for args in [
        &["--window", "--window"][..],
        &["--display", "0x720"],
        &["--display", "1920x"],
        &["--display", "320x65536"],
        &["--display", "1280x720x3"],
        &["--display"],
        &["--exit-hotkey"],
        &["--exit-hotkey", "Ctrl+Ctrl+F"],
        &["--exit-hotkey", "F"],
    ] {
        assert!(rig.run(args, true, 2).contains(args[0]));
    }
}

#[test]
fn xnu_boot_video_validation() {
    let rig = Rig::new("boot-video-validation");
    for mode in [&["arm64"][..], &["run", "--arch", "arm64"]] {
        for args in [
            &["--boot-fb-ppm", "bad.ppm"][..],
            &["--xnu-boot", "--boot-fb-ppm", ""],
            &["--xnu-boot", "--boot-fb-ppm", "a", "--serial-log", "a"],
        ] {
            assert!(
                rig.launch(mode, args, false, 2, "1")
                    .contains("--boot-fb-ppm")
            );
        }
        assert!(
            rig.launch(
                mode,
                &["--xnu-boot", "--machine-profile", "linux-virt", "--window"],
                false,
                2,
                "1"
            )
            .contains("vmapple")
        );
        // Stop before the UI starts, after parsing and output validation.
        assert!(
            rig.launch(
                mode,
                &["--xnu-boot", "--window", "--serial-log", "probe"],
                false,
                1,
                "1"
            )
            .contains("serial log")
        );
    }
}

#[test]
fn xnu_guest_writes_exact_ppm_through_both_entry_points() {
    let rig = Rig::new("guest-pixels");
    let words = [
        0xf940_1401u32, // ldr x1, [x0, #40] (BootArgs.Video.v_baseAddr)
        0x5284_4662,    // movz w2, #0x2233
        0x72a0_0222,    // movk w2, #0x11, lsl #16
        0xb900_0022,    // str w2, [x1]
    ];
    fs::write(rig.0.join("probe"), words.map(u32::to_le_bytes).concat()).unwrap();
    for (mode, file) in [
        (&["arm64"][..], "first.ppm"),
        (&["run", "--arch", "arm64"][..], "second.ppm"),
    ] {
        let args = ["--xnu-boot", "--boot-fb-ppm", file];
        rig.launch(mode, &args, false, 0, "4");
        let ppm = fs::read(rig.0.join(file)).unwrap();
        let header = b"P6\n640 1136\n255\n";
        assert_eq!(ppm.len(), header.len() + 640 * 1136 * 3);
        assert!(ppm.starts_with(header));
        assert_eq!(&ppm[header.len()..header.len() + 3], &[0x11, 0x22, 0x33]);
        assert!(ppm[header.len() + 3..].iter().all(|&b| b == 0));
        rig.launch(mode, &args, false, 1, "4");
        assert_eq!(fs::read(rig.0.join(file)).unwrap(), ppm);
    }
}

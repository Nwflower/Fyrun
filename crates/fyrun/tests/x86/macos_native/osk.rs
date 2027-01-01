use super::Rig;

#[test]
fn osk_file_length_and_conflicts() {
    let r = Rig::new();
    r.write("empty", []);
    r.write("osk-raw", "a".repeat(64));
    r.write("osk-lf", format!("{}\n", "b".repeat(64)));
    r.write("osk-crlf", format!("{}\r\n", "c".repeat(64)));
    r.write("osk-short", "d".repeat(63));
    r.write("osk-long", "e".repeat(65));
    r.write("osk-utf8", "é".repeat(32));
    for valid in ["osk-raw", "osk-lf", "osk-crlf"] {
        r.parse_run(&["--applesmc-osk-file", valid], 1);
    }
    for bad in ["osk-short", "osk-long", "osk-utf8", "empty", "missing", "."] {
        let err = r.parse_run(&["--applesmc-osk-file", bad], 2);
        assert!(!err.contains(&"d".repeat(32)) && !err.contains(&"e".repeat(32)));
    }
    r.parse_run(
        &[
            "--applesmc-osk",
            &"x".repeat(64),
            "--applesmc-osk-file",
            "osk-raw",
        ],
        2,
    );
    r.parse_run(
        &[
            "--applesmc-osk-file",
            "osk-raw",
            "--applesmc-osk",
            &"x".repeat(64),
        ],
        2,
    );
}

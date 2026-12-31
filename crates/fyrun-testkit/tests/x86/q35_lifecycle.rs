//! OwnedTempDir exclusive ownership and cleanup regressions.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;

use fyrun_testkit::x86::OwnedTempDir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

fn tmp_root() -> PathBuf {
    repo_root().join(".debug/tmp")
}

#[test]
fn owned_temp_dir_collision_preserves_preexisting_files() {
    let parent = OwnedTempDir::create(&tmp_root(), "q35_owned_collision").expect("parent");
    let existing = parent
        .path()
        .join(format!("collide_{}_0", std::process::id()));
    std::fs::create_dir(&existing).expect("precreate dir");
    let keep = existing.join("keep.txt");
    std::fs::write(&keep, b"do-not-delete").expect("write keep");

    let owned = OwnedTempDir::create(parent.path(), "collide").expect("owned after collision");
    assert_ne!(owned.path(), existing.as_path());
    assert!(
        owned
            .path()
            .ends_with(format!("collide_{}_1", std::process::id()))
    );
    assert_eq!(std::fs::read(&keep).expect("read keep"), b"do-not-delete");

    let owned_path = owned.path().to_path_buf();
    drop(owned);
    assert!(!owned_path.exists());
    assert_eq!(
        std::fs::read(&keep).expect("read keep after drop"),
        b"do-not-delete"
    );
}

#[test]
fn owned_temp_dir_creation_failure_does_not_delete_existing_file() {
    let parent = OwnedTempDir::create(&tmp_root(), "q35_owned_fail").expect("parent");
    let blocking = parent.path().join("blocker");
    std::fs::write(&blocking, b"keep").expect("write blocker");
    assert!(OwnedTempDir::create(&blocking, "child").is_err());
    assert_eq!(std::fs::read(&blocking).expect("read blocker"), b"keep");
}

#[test]
fn owned_temp_dir_drop_on_panic_removes_only_owned_tree() {
    let parent = OwnedTempDir::create(&tmp_root(), "q35_owned_panic").expect("parent");
    let sibling = parent.path().join("sibling.txt");
    std::fs::write(&sibling, b"keep").expect("write sibling");
    let owned_path = parent
        .path()
        .join(format!("inner_{}_0", std::process::id()));
    let result = catch_unwind(AssertUnwindSafe(|| {
        let owned = OwnedTempDir::create(parent.path(), "inner").expect("inner");
        std::fs::write(owned.path().join("payload.txt"), b"temp").expect("payload");
        panic!("simulated unwind");
    }));
    assert!(result.is_err());
    assert!(!owned_path.exists());
    assert_eq!(std::fs::read(&sibling).expect("read sibling"), b"keep");
}

//! One playr at a time.

use playr_app::instance::{claim_at, ALREADY_RUNNING};

#[test]
fn a_second_claim_is_refused_until_the_first_ends() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("playr/instance.lock");
    let first = claim_at(&path).unwrap();
    assert_eq!(claim_at(&path).unwrap_err(), ALREADY_RUNNING);
    drop(first);
    assert!(claim_at(&path).is_ok(), "the lock outlived its holder");
}

/// A lock file that cannot be created lets playr start, and says why.
#[test]
fn an_unwritable_lock_starts_unlocked_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    // A file where the lock's directory should be.
    let blocker = dir.path().join("playr");
    std::fs::write(&blocker, "").unwrap();
    let instance = claim_at(&blocker.join("instance.lock")).unwrap();
    let why = instance.unlocked().expect("no reason given");
    assert!(why.contains("instance.lock"), "{why}");

    let held = claim_at(&dir.path().join("instance.lock")).unwrap();
    assert_eq!(held.unlocked(), None);
}

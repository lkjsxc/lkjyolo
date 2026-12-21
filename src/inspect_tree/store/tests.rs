//! Store-level fixtures exercise request-local state without timing races.
use super::*;
use std::fs;

fn repo() -> tempfile::TempDir {
    let dir = crate::inspect_tree::tests::grant_tempdir();
    fs::create_dir_all(dir.path().join("objects/pack")).unwrap();
    fs::write(dir.path().join("HEAD"), "a".repeat(40)).unwrap();
    dir
}

#[test]
fn deadline_and_lookup_budget_include_ancestry_and_pack_probes() {
    let root = repo();
    let mut store = Store::open(root.path(), None).unwrap();
    store.lookups = 1;
    assert!(matches!(store.resolve("HEAD"), Err(Limit)));
    store.lookups = 10;
    store.deadline = Instant::now();
    assert!(matches!(store.resolve("HEAD"), Err(Limit)));
    assert!(matches!(store.blob(&"a".repeat(40), 1), Err(Limit)));

    let pack = root.path().join("objects/pack");
    for i in 0..256 {
        fs::write(pack.join(format!("pack-{i:040x}.idx")), []).unwrap();
    }
    let mut store = Store::open(root.path(), None).unwrap();
    store.lookups = 1;
    assert!(matches!(store.blob(&"a".repeat(40), 1), Err(Limit)));
    fs::write(pack.join(format!("pack-{}.idx", "f".repeat(40))), []).unwrap();
    assert!(matches!(Store::open(root.path(), None), Err(Limit)));
}

#[test]
fn cumulative_byte_budget_includes_overhead() {
    let root = repo();
    let mut store = Store::open(root.path(), None).unwrap();
    store.budget = 2 * (3 + 64) - 1;
    assert_eq!(store.inflate(&mut &b"abc"[..], 3, 3).unwrap(), b"abc");
    assert!(matches!(store.inflate(&mut &b"abc"[..], 3, 3), Err(Limit)));
}

#[test]
fn a_miss_refreshes_only_once() {
    let root = repo();
    let mut store = Store::open(root.path(), None).unwrap();
    assert!(!store.refreshed);
    for _ in 0..2 {
        assert!(matches!(store.blob(&"a".repeat(40), 1), Err(Unavailable)));
        assert!(store.refreshed);
        // A second enumeration would exhaust this exact object budget.
        store.lookups = 1;
    }
}

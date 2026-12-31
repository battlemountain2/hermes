// SPDX-License-Identifier: GPL-3.0-or-later

use std::{path::PathBuf, time::Duration};

use super::*;

#[test]
fn tags_toggle_persist_and_relocate() {
    let dir = std::env::temp_dir().join(format!("hermes-tags-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let file = dir.join("tags-v1.json");
    let item = PathBuf::from("/synthetic/alpha.rs");
    let renamed = PathBuf::from("/synthetic/beta.rs");

    let store = Store::start(Some(file.clone()));
    store
        .toggle(item.clone(), TagColor::Sage)
        .expect("add sage");
    store
        .toggle(item.clone(), TagColor::Rose)
        .expect("add rose");
    store.flush(Duration::from_secs(2)).expect("flush");
    assert_eq!(store.get(&item), vec![TagColor::Sage, TagColor::Rose]);

    // Toggle existing color off.
    store
        .toggle(item.clone(), TagColor::Sage)
        .expect("remove sage");
    store.flush(Duration::from_secs(2)).expect("flush");
    assert_eq!(store.get(&item), vec![TagColor::Rose]);

    // Relocate moves tags with renamed/moved paths.
    store
        .relocate(item.clone(), renamed.clone())
        .expect("relocate");
    store.flush(Duration::from_secs(2)).expect("flush");
    assert!(store.get(&item).is_empty());
    assert_eq!(store.get(&renamed), vec![TagColor::Rose]);

    // Reload from disk verifies atomic persistence.
    let reloaded = Store::start(Some(file));
    let _ = reloaded.flush(Duration::from_secs(2));
    assert_eq!(reloaded.get(&renamed), vec![TagColor::Rose]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn toggle_many_adds_missing_then_clears_when_all_tagged() {
    let a = PathBuf::from("/synthetic/a.txt");
    let b = PathBuf::from("/synthetic/b.txt");
    let store = Store::start(None);
    store.toggle(a.clone(), TagColor::Clay).expect("tag a");
    store
        .toggle_many(vec![a.clone(), b.clone()], TagColor::Clay)
        .expect("tag both");
    store.flush(Duration::from_secs(2)).expect("flush");
    assert_eq!(store.get(&a), vec![TagColor::Clay]);
    assert_eq!(store.get(&b), vec![TagColor::Clay]);

    store
        .toggle_many(vec![a.clone(), b.clone()], TagColor::Clay)
        .expect("untag both");
    store.flush(Duration::from_secs(2)).expect("flush");
    assert!(store.get(&a).is_empty());
    assert!(store.get(&b).is_empty());
}

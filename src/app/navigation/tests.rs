// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::OsString;

use super::*;
use crate::app::music_order::tests::entry as track_entry;

#[test]
fn search_relevance_survives_snapshots_hydration_and_preserves_selection() {
    let mut state = NavigationState::default();
    let request_id = RequestId(101);
    state.navigate(Location::uri("search://song"), request_id);
    let first = track_entry("z exact.flac", Some(1), Some(1));
    let second = track_entry("a fuzzy.flac", Some(1), Some(2));
    state.apply_snapshot(request_id, vec![first.clone(), second.clone()]);
    assert_eq!(
        state.columns[0].entries,
        vec![first.clone(), second.clone()]
    );
    state.select(0, 0);
    state.apply_snapshot(request_id, vec![second.clone(), first.clone()]);
    assert_eq!(state.columns[0].selected, Some(1));
    let mut enriched = first.clone();
    std::rc::Rc::make_mut(&mut enriched.0)
        .music_tags
        .as_mut()
        .expect(
            "expected test value from std::rc::Rc::make_mut(&mut enriched.0).music_tags.as_mut()",
        )
        .title = Some("Updated".into());
    state.apply_music_metadata(request_id, &[enriched.clone()]);
    assert_eq!(state.columns[0].entries, vec![second, enriched]);
    assert_eq!(state.columns[0].selected, Some(1));
}

#[test]
fn explicit_search_sort_is_preserved_across_new_snapshots() {
    let mut state = NavigationState::default();
    let request_id = RequestId(101);
    state.navigate(Location::uri("search://song"), request_id);
    let first = track_entry("z exact.flac", Some(1), Some(1));
    let second = track_entry("a fuzzy.flac", Some(1), Some(2));
    state.apply_snapshot(request_id, vec![first.clone(), second.clone()]);
    let preferences = ViewPreferences {
        sort_key: SortKey::Name,
        ..ViewPreferences::default()
    };
    state.set_column_preferences(0, preferences);
    state.apply_snapshot(request_id, vec![first.clone(), second.clone()]);
    assert_eq!(state.columns[0].entries, vec![second, first]);
}

#[test]
fn search_notices_are_independent_of_ready_results_and_clear_on_reload() {
    let mut state = NavigationState::default();
    let request_id = RequestId(101);
    state.navigate(Location::uri("search://song"), request_id);
    state.apply_snapshot(request_id, vec![track_entry("song.flac", Some(1), Some(1))]);
    assert_eq!(state.set_notice(RequestId(100), Some("stale".into())), None);
    assert_eq!(
        state.set_notice(request_id, Some("Partial index".into())),
        Some(0)
    );
    state.finish(request_id);
    assert_eq!(state.columns[0].load_state, LoadState::Ready);
    assert_eq!(state.columns[0].notice.as_deref(), Some("Partial index"));
    state.reload_column(0, RequestId(102));
    assert!(state.columns[0].notice.is_none());
    assert_eq!(state.set_notice(request_id, Some("stale".into())), None);
}

#[test]
fn restarted_streams_preserve_selection_until_fresh_entries_arrive() {
    let mut state = NavigationState::default();
    let request = RequestId(101);
    state.navigate(location("/album"), request);
    let first = track_entry("1. First.flac", Some(1), Some(1));
    let second = track_entry("2. Second.flac", Some(1), Some(2));
    let third = track_entry("3. Removed.flac", Some(1), Some(3));
    state.apply_batch(request, vec![first.clone(), second.clone(), third.clone()]);
    state.set_selection(0, &[0, 1, 2], Some(1));
    assert_eq!(state.restart(RequestId(100)), None);
    assert_eq!(state.restart(request), Some(0));
    assert_eq!(state.restart(request), Some(0));
    assert_eq!(state.columns[0].load_state, LoadState::Loading);
    state.apply_batch(request, vec![first.clone()]);
    assert_eq!(state.selected_positions(0), vec![0]);
    state.apply_batch(request, vec![second.clone()]);
    assert_eq!(state.columns[0].selected, Some(1));
    assert_eq!(state.selected_positions(0), vec![0, 1]);
    state.finish(request);
    assert_eq!(state.columns[0].load_state, LoadState::Ready);
    assert!(state.columns[0].selection_target.is_none());
    state.apply_batch(request, vec![third]);
    assert_eq!(state.selected_positions(0), vec![0, 1]);
}

#[test]
fn restarting_a_peek_discards_partial_cached_entries_and_rejects_stale_ids() {
    let mut state = NavigationState::default();
    state.navigate(location("/album"), RequestId(101));
    state.begin_peek(0, location("/album/child"), RequestId(102));
    let first = track_entry("1. First.flac", Some(1), Some(1));
    let second = track_entry("2. Second.flac", Some(1), Some(2));
    state.apply_peek_batch(RequestId(102), &[first]);
    assert!(!state.restart_peek(RequestId(101)));
    assert_eq!(state.peek_entries().len(), 1);
    assert!(state.restart_peek(RequestId(102)));
    assert!(state.peek_entries().is_empty());
    assert_eq!(
        state
            .peek
            .as_ref()
            .expect("expected test value from state.peek.as_ref()")
            .load_state,
        LoadState::Loading
    );
    state.apply_peek_batch(RequestId(102), std::slice::from_ref(&second));
    state.finish_peek(RequestId(102));
    assert_eq!(state.peek_entries(), vec![second]);
}

#[test]
fn album_hydration_preserves_selection_and_manual_sorting() {
    let mut state = NavigationState::default();
    state.navigate(location("/album"), RequestId(101));
    let first = track_entry("9. First.flac", Some(1), Some(1));
    let second = track_entry("1. Second.flac", Some(1), Some(2));
    let mut initial_first = first.clone();
    let mut initial_second = second.clone();
    std::rc::Rc::make_mut(&mut initial_first.0).music_tags = None;
    std::rc::Rc::make_mut(&mut initial_second.0).music_tags = None;
    state.apply_batch(RequestId(101), vec![initial_first, initial_second]);
    state.select(0, 0);
    assert_eq!(
        state.apply_music_metadata(RequestId(100), std::slice::from_ref(&first)),
        None
    );
    assert_eq!(
        state.apply_music_metadata(RequestId(101), &[first.clone(), second.clone()]),
        Some(0)
    );
    assert_eq!(state.columns[0].entries[0].location, first.location);
    assert_eq!(state.columns[0].selected, Some(1));
    assert_eq!(state.selected_positions(0), vec![1]);
    assert_eq!(
        state
            .column_preferences(0)
            .expect("expected test value from state.column_preferences(0)")
            .sort_key,
        SortKey::Track
    );
    let mut preferences = state
        .column_preferences(0)
        .expect("expected test value from state.column_preferences(0)");
    preferences.sort_key = SortKey::Name;
    state.set_column_preferences(0, preferences);
    state.apply_music_metadata(RequestId(101), &[]);
    assert_eq!(state.columns[0].entries[0].location, second.location);
    assert_eq!(
        state
            .column_preferences(0)
            .expect("expected test value from state.column_preferences(0)")
            .sort_key,
        SortKey::Name
    );
}

#[test]
fn descending_album_order_keeps_artwork_after_tracks() {
    let preferences = ViewPreferences {
        sort_key: SortKey::Track,
        sort_direction: SortDirection::Descending,
        ..ViewPreferences::default()
    };
    let mut entries = [
        track_entry("cover.jpg", None, None),
        track_entry("first.flac", Some(1), Some(1)),
        track_entry("second.flac", Some(1), Some(2)),
    ];
    entries.sort_by(|left, right| compare_entries(left, right, preferences));
    assert_eq!(entries[0].display_name, "second.flac");
    assert_eq!(entries[2].display_name, "cover.jpg");
}

#[test]
fn peeks_and_columns_share_metadata_order_across_batches() {
    let mut state = NavigationState::default();
    state.navigate(location("/music"), RequestId(1));
    state.begin_peek(0, location("/album"), RequestId(2));
    let first = track_entry("9. First.flac", Some(1), Some(1));
    let second = track_entry("1. Second.flac", Some(1), Some(2));
    let mut initial_first = first.clone();
    let mut initial_second = second.clone();
    std::rc::Rc::make_mut(&mut initial_first.0).music_tags = None;
    std::rc::Rc::make_mut(&mut initial_second.0).music_tags = None;
    state.apply_peek_batch(RequestId(2), &[initial_second]);
    state.apply_peek_batch(RequestId(2), &[initial_first]);
    assert_eq!(state.peek_entries()[0].location, second.location);
    assert!(!state.apply_peek_music_metadata(RequestId(3), std::slice::from_ref(&first)));
    assert!(state.apply_peek_music_metadata(RequestId(2), &[first.clone(), second]));
    assert_eq!(state.peek_entries()[0].location, first.location);
}

#[test]
fn album_auto_sort_is_local_and_reverts_for_conflicting_albums() {
    let mut state = NavigationState::default();
    state.navigate(location("/album"), RequestId(1));
    let first = track_entry("first.flac", Some(1), Some(1));
    let mut second = track_entry("second.flac", Some(1), Some(2));
    state.apply_batch(RequestId(1), vec![first, second.clone()]);
    assert_eq!(state.apply_music_metadata(RequestId(1), &[]), Some(0));
    assert_eq!(
        state
            .column_preferences(0)
            .expect("expected test value from state.column_preferences(0)")
            .sort_key,
        SortKey::Track
    );
    std::rc::Rc::make_mut(&mut second.0)
        .music_tags
        .as_mut()
        .expect("expected test value from std::rc::Rc::make_mut(&mut second.0).music_tags.as_mut()")
        .album = Some("Other".into());
    state.apply_music_metadata(RequestId(1), &[second]);
    assert_eq!(
        state
            .column_preferences(0)
            .expect("expected test value from state.column_preferences(0)")
            .sort_key,
        SortKey::Name
    );
    state.navigate(location("/documents"), RequestId(2));
    assert_eq!(
        state
            .column_preferences(0)
            .expect("expected test value from state.column_preferences(0)")
            .sort_key,
        SortKey::Name
    );
}

#[test]
fn metadata_does_not_overwrite_changed_or_removed_entries() {
    let mut state = NavigationState::default();
    state.navigate(location("/album"), RequestId(1));
    let original = track_entry("first.flac", Some(1), Some(1));
    let mut changed = original.clone();
    std::rc::Rc::make_mut(&mut changed.0).music_tags = None;
    std::rc::Rc::make_mut(&mut changed.0).size = MetadataValue::Known(2);
    state.apply_batch(RequestId(1), vec![changed]);
    state.apply_music_metadata(
        RequestId(1),
        &[original, track_entry("removed.flac", None, Some(2))],
    );
    assert_eq!(state.columns[0].entries.len(), 1);
    assert!(state.columns[0].entries[0].music_tags.is_none());
}
use crate::{
    model::{EntryKind, MetadataValue},
    services::DirectoryChange,
};

fn location(path: &str) -> Location {
    Location::local(path)
}

fn entry(path: &str) -> FileEntry {
    named_entry(path, "child")
}

#[test]
fn search_snapshots_replace_entries_and_preserve_selection_by_location() {
    let mut state = NavigationState::default();
    state.navigate(location("/search"), RequestId(10));
    state.apply_snapshot(
        RequestId(10),
        vec![
            named_entry("/a", "a"),
            named_entry("/b", "b"),
            named_entry("/c", "c"),
        ],
    );
    state.select(0, 0);
    state.set_selection(0, &[0, 1], Some(1));
    assert_eq!(state.apply_snapshot(RequestId(9), vec![]), None);
    assert_eq!(
        state.apply_snapshot(
            RequestId(10),
            vec![named_entry("/b", "b"), named_entry("/d", "d")]
        ),
        Some(0)
    );
    assert_eq!(state.columns[0].entries.len(), 2);
    assert_eq!(state.columns[0].selected, Some(0));
    assert_eq!(state.selected_positions(0), vec![0]);
    assert!(state.columns[0].selection_anchor.is_none());
    state.apply_snapshot(RequestId(10), vec![]);
    assert!(state.columns[0].selected.is_none());
    assert!(state.selected_positions(0).is_empty());
}

#[test]
fn search_snapshots_do_not_accumulate_superseded_top_results() {
    let mut state = NavigationState::default();
    state.navigate(location("/search"), RequestId(10));
    for batch in 0..4 {
        let entries = (0..100)
            .map(|number| entry(&format!("/result-{batch}-{number}")))
            .collect();
        state.apply_snapshot(RequestId(10), entries);
        assert_eq!(state.columns[0].entries.len(), 100);
    }
}

fn named_entry(path: &str, name: &str) -> FileEntry {
    crate::model::FileEntry(std::rc::Rc::new(crate::model::FileEntryInner {
        music_tags: None,
        trash_info: None,
        location: location(path),
        native_name: OsString::from(name),
        display_name: name.into(),
        kind: EntryKind::Directory,
        size: MetadataValue::Unknown,
        modified_unix_seconds: MetadataValue::Unknown,
    }))
}

#[test]
fn multi_selection_tracks_entries_and_replaces_cleanly() {
    let mut state = NavigationState::default();
    state.navigate(location("/fixture"), RequestId(1));
    state.apply_batch(
        RequestId(1),
        vec![
            named_entry("/fixture/alpha", "alpha"),
            named_entry("/fixture/bravo", "bravo"),
            named_entry("/fixture/charlie", "charlie"),
        ],
    );

    assert!(state.set_selection(0, &[0, 2], Some(2)));
    assert_eq!(
        state
            .selected_entries()
            .iter()
            .map(|entry| entry.display_name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "charlie"]
    );
    assert_eq!(
        state.focused_entry().map(|(_, position, _)| position),
        Some(2)
    );

    assert!(state.select(0, 1));
    assert_eq!(
        state
            .selected_entries()
            .iter()
            .map(|entry| entry.display_name.as_str())
            .collect::<Vec<_>>(),
        ["bravo"]
    );
}

#[test]
fn keyboard_range_selection_extends_and_contracts_from_its_anchor() {
    let mut state = NavigationState::default();
    state.navigate(location("/fixture"), RequestId(1));
    state.apply_batch(
        RequestId(1),
        vec![
            named_entry("/fixture/alpha", "alpha"),
            named_entry("/fixture/bravo", "bravo"),
            named_entry("/fixture/charlie", "charlie"),
        ],
    );
    assert!(state.select(0, 0));

    assert_eq!(
        state.extend_selection(1).map(|(_, _, range)| range),
        Some(vec![0, 1])
    );
    assert_eq!(
        state.extend_selection(1).map(|(_, _, range)| range),
        Some(vec![0, 1, 2])
    );
    assert_eq!(
        state.extend_selection(-1).map(|(_, _, range)| range),
        Some(vec![0, 1])
    );
    assert_eq!(state.selected_entries().len(), 2);
}

#[test]
fn active_path_is_independent_from_the_parent_highlight() {
    let mut state = NavigationState::default();
    state.navigate(location("/fixture"), RequestId(1));
    state.apply_batch(
        RequestId(1),
        vec![
            named_entry("/fixture/active", "active"),
            named_entry("/fixture/hovered", "hovered"),
        ],
    );
    assert!(state.select(0, 0));
    assert!(state.descend(0, location("/fixture/active"), RequestId(2)));

    assert!(state.select(0, 1));

    assert_eq!(state.active_child_position(0), Some(0));
    assert_eq!(state.columns[0].selected, Some(1));
}

#[test]
fn monitor_insertions_follow_the_active_sort_order() {
    let mut state = NavigationState::default();
    let watched = location("/home");
    state.navigate(watched.clone(), RequestId(1));
    state.apply_batch(
        RequestId(1),
        vec![
            named_entry("/home/alpha", "alpha"),
            named_entry("/home/charlie", "charlie"),
        ],
    );

    let (splices, _) = state
        .apply_directory_change(
            0,
            &watched,
            DirectoryChange::Upsert(named_entry("/home/bravo", "bravo")),
        )
        .expect("the new entry should change the column");

    assert_eq!(splices.len(), 1);
    assert_eq!(splices[0].position, 1);
    assert_eq!(splices[0].removed, 0);
    assert_eq!(splices[0].entries[0].display_name, "bravo");
}

#[test]
fn monitor_updates_reposition_only_the_changed_entry() {
    let mut state = NavigationState::default();
    let watched = location("/home");
    state.navigate(watched.clone(), RequestId(1));
    state.apply_batch(
        RequestId(1),
        vec![
            named_entry("/home/alpha", "alpha"),
            named_entry("/home/bravo", "bravo"),
            named_entry("/home/charlie", "charlie"),
        ],
    );

    let (splices, _) = state
        .apply_directory_change(
            0,
            &watched,
            DirectoryChange::Upsert(named_entry("/home/alpha", "zulu")),
        )
        .expect("renaming an entry should change the column");

    assert_eq!(splices.len(), 2);
    assert_eq!(splices[0].removed, 1);
    assert_eq!(splices[1].entries.len(), 1);
    assert_eq!(state.columns[0].entries[2].display_name, "zulu");
}

#[test]
fn monitor_removals_preserve_selection_by_native_location() {
    let mut state = NavigationState::default();
    let watched = location("/home");
    state.navigate(watched.clone(), RequestId(1));
    state.apply_batch(
        RequestId(1),
        vec![
            named_entry("/home/alpha", "alpha"),
            named_entry("/home/bravo", "bravo"),
        ],
    );
    assert!(state.select(0, 1));

    let (_, selected) = state
        .apply_directory_change(
            0,
            &watched,
            DirectoryChange::Remove(location("/home/alpha")),
        )
        .expect("removing an entry should change the column");

    assert_eq!(selected, Some(0));
    assert_eq!(state.columns[0].entries[0].display_name, "bravo");
}

#[test]
fn removing_the_selected_entry_focuses_its_nearest_neighbor() {
    let mut state = NavigationState::default();
    let watched = location("/home");
    state.navigate(watched.clone(), RequestId(1));
    state.apply_batch(
        RequestId(1),
        vec![
            named_entry("/home/alpha", "alpha"),
            named_entry("/home/bravo", "bravo"),
            named_entry("/home/charlie", "charlie"),
        ],
    );
    assert!(state.select(0, 1));

    let (_, selected) = state
        .apply_directory_change(
            0,
            &watched,
            DirectoryChange::Remove(location("/home/bravo")),
        )
        .expect("removing the selected entry should change the column");

    assert_eq!(selected, Some(1));
    assert_eq!(state.columns[0].entries[1].display_name, "charlie");
}

#[test]
fn monitor_moves_follow_the_selected_entry() {
    let mut state = NavigationState::default();
    let watched = location("/home");
    state.navigate(watched.clone(), RequestId(1));
    state.apply_batch(RequestId(1), vec![named_entry("/home/old", "old")]);
    assert!(state.select(0, 0));

    let (_, selected) = state
        .apply_directory_change(
            0,
            &watched,
            DirectoryChange::Move {
                from: location("/home/old"),
                entry: named_entry("/home/new", "new"),
            },
        )
        .expect("moving an entry should change the column");

    assert_eq!(selected, Some(0));
    assert_eq!(state.columns[0].entries[0].location, location("/home/new"));
}

#[test]
fn external_moves_rebase_open_descendant_locations() {
    let mut state = NavigationState::default();
    state.navigate(location("/home"), RequestId(1));
    assert!(state.descend(0, location("/home/old"), RequestId(2)));
    assert!(state.descend(1, location("/home/old/deep"), RequestId(3)));

    let path = state
        .path_after_external_change(
            0,
            &DirectoryChange::Move {
                from: location("/home/old"),
                entry: named_entry("/home/new", "new"),
            },
        )
        .expect("the open path should be rebased");

    assert_eq!(
        path.locations(),
        &[
            location("/home"),
            location("/home/new"),
            location("/home/new/deep"),
        ]
    );
}

#[test]
fn external_removals_close_affected_descendant_columns() {
    let mut state = NavigationState::default();
    state.navigate(location("/home"), RequestId(1));
    assert!(state.descend(0, location("/home/removed"), RequestId(2)));

    let path = state
        .path_after_external_change(0, &DirectoryChange::Remove(location("/home/removed")))
        .expect("the removed open path should be closed");

    assert_eq!(path.locations(), &[location("/home")]);
}

#[test]
fn selecting_a_sibling_replaces_deeper_columns() {
    let mut state = NavigationState::default();
    state.navigate(location("/home"), RequestId(1));
    assert!(state.descend(0, location("/home/one"), RequestId(2)));
    assert!(state.descend(1, location("/home/one/deep"), RequestId(3)));

    assert!(state.descend(0, location("/home/two"), RequestId(4)));

    assert_eq!(state.columns.len(), 2);
    assert_eq!(state.columns[1].location, location("/home/two"));
}

#[test]
fn stale_batches_are_rejected() {
    let mut state = NavigationState::default();
    state.navigate(location("/home"), RequestId(1));
    state.navigate(location("/tmp"), RequestId(2));

    assert!(
        state
            .apply_batch(RequestId(1), vec![entry("/home/child")])
            .is_none()
    );
    assert!(state.columns[0].entries.is_empty());
}

#[test]
fn empty_is_distinct_from_loading_and_error() {
    let mut state = NavigationState::default();
    state.navigate(location("/empty"), RequestId(1));
    assert_eq!(state.columns[0].load_state, LoadState::Loading);

    assert_eq!(state.finish(RequestId(1)), Some(0));
    assert_eq!(state.columns[0].load_state, LoadState::Empty);
}

#[test]
fn navigation_availability_tracks_history_and_parent() {
    let mut state = NavigationState::default();
    assert!(!state.can_go_back());
    assert!(!state.can_go_forward());
    assert!(!state.can_go_parent());

    state.navigate(location("/"), RequestId(1));
    assert!(!state.can_go_parent());
    state.navigate(location("/home"), RequestId(2));
    assert!(state.can_go_back());
    assert!(state.can_go_parent());
    assert!(!state.can_go_forward());

    let back = state.go_back().expect("back history should be available");
    state.restore(back, [RequestId(3)]);
    assert!(!state.can_go_back());
    assert!(state.can_go_forward());
}

#[test]
fn back_and_forward_restore_committed_paths() {
    let mut state = NavigationState::default();
    state.navigate(location("/home"), RequestId(1));
    assert!(state.descend(0, location("/home/projects"), RequestId(2)));

    let back = state
        .go_back()
        .expect("a committed path should be available");
    assert_eq!(back.locations(), &[location("/home")]);
    state.restore(back, [RequestId(3)]);

    let forward = state
        .go_forward()
        .expect("the descended path should be available");
    assert_eq!(
        forward.locations(),
        &[location("/home"), location("/home/projects")]
    );
}

#[test]
fn back_locations_and_go_back_to_steps() {
    let mut state = NavigationState::default();
    state.navigate(location("/a"), RequestId(1));
    state.navigate(location("/b"), RequestId(2));
    state.navigate(location("/c"), RequestId(3));
    state.navigate(location("/d"), RequestId(4));

    let history = state.back_locations();
    assert_eq!(
        history,
        vec![location("/c"), location("/b"), location("/a")]
    );

    // Jump back 2 steps to /b
    let target = state.go_back_to(2).expect("target path");
    assert_eq!(target.locations(), &[location("/b")]);
    assert_eq!(state.back_locations(), vec![location("/a")]);
    assert!(state.can_go_forward());
}

#[test]
fn parent_removes_the_deepest_committed_column() {
    let mut state = NavigationState::default();
    state.navigate(location("/home"), RequestId(1));
    assert!(state.descend(0, location("/home/projects"), RequestId(2)));

    let parent = state.go_parent().expect("the path has a parent");
    assert_eq!(parent.locations(), &[location("/home")]);
}

#[test]
fn keyboard_selection_is_bounded_and_tracks_the_active_column() {
    let mut state = NavigationState::default();
    state.navigate(location("/home"), RequestId(1));
    state.apply_batch(RequestId(1), vec![entry("/home/one"), entry("/home/two")]);

    assert_eq!(state.move_selection(1), Some((0, 0)));
    assert_eq!(state.move_selection(1), Some((0, 1)));
    assert_eq!(state.move_selection(1), Some((0, 1)));
    assert_eq!(state.move_selection(-1), Some((0, 0)));
    assert_eq!(state.move_selection(-1), Some((0, 0)));
}

#[test]
fn moving_to_the_parent_column_restores_its_selection() {
    let mut state = NavigationState::default();
    state.navigate(location("/home"), RequestId(1));
    state.apply_batch(RequestId(1), vec![entry("/home/projects")]);
    assert!(state.select(0, 0));
    assert!(state.descend(0, location("/home/projects"), RequestId(2)));

    assert_eq!(state.focus_parent(), Some((0, Some(0))));
    let (depth, position, focused) = state.focused_entry().expect("parent entry remains focused");
    assert_eq!((depth, position), (0, 0));
    assert_eq!(focused.location, location("/home/projects"));
}

#[test]
fn closing_the_deepest_column_preserves_the_parent_selection() {
    let mut state = NavigationState::default();
    state.navigate(location("/home"), RequestId(1));
    state.apply_batch(RequestId(1), vec![entry("/home/projects")]);
    assert!(state.select(0, 0));
    assert!(state.descend(0, location("/home/projects"), RequestId(2)));

    assert_eq!(state.close_deepest(), Some((0, Some(0))));
    assert_eq!(state.columns.len(), 1);
    assert_eq!(state.close_deepest(), None);
}

#[test]
fn closing_a_middle_column_removes_it_and_its_descendants() {
    let mut state = NavigationState::default();
    state.navigate(location("/home"), RequestId(1));
    state.apply_batch(RequestId(1), vec![entry("/home/projects")]);
    assert!(state.select(0, 0));
    assert!(state.descend(0, location("/home/projects"), RequestId(2)));
    state.apply_batch(RequestId(2), vec![entry("/home/projects/strata")]);
    assert!(state.select(1, 0));
    assert!(state.descend(1, location("/home/projects/strata"), RequestId(3)));

    assert_eq!(state.close_from(1), Some((0, Some(0))));
    assert_eq!(state.columns.len(), 1);
    assert_eq!(state.close_from(0), None);
}

#[test]
fn batches_are_merged_into_one_global_sort_order() {
    let mut state = NavigationState::default();
    state.navigate(location("/fixture"), RequestId(1));
    state.apply_batch(RequestId(1), vec![named_entry("/fixture/z", "z")]);
    assert!(state.select(0, 0));

    let (_, insertions) = state
        .apply_batch(RequestId(1), vec![named_entry("/fixture/a", "a")])
        .expect("the request is current");

    assert_eq!(insertions.len(), 1);
    assert_eq!(insertions[0].position, 0);
    assert_eq!(state.columns[0].entries[0].display_name, "a");
    assert_eq!(state.columns[0].entries[1].display_name, "z");
    assert_eq!(state.columns[0].selected, Some(1));
}

#[test]
fn ordered_batches_reuse_storage_and_emit_only_new_splices() {
    let preferences = ViewPreferences::default();
    let mut existing = Vec::with_capacity(8);
    existing.extend([
        named_entry("/fixture/a", "a"),
        named_entry("/fixture/b", "b"),
    ]);
    let storage = existing.as_ptr();
    let (merged, insertions) = merge_entries(
        existing,
        vec![
            named_entry("/fixture/d", "d"),
            named_entry("/fixture/c", "c"),
        ],
        preferences,
    );
    assert_eq!(merged.as_ptr(), storage);
    assert_eq!(
        merged
            .iter()
            .map(|entry| entry.display_name.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b", "c", "d"]
    );
    assert_eq!(insertions.len(), 1);
    assert_eq!(insertions[0].position, 2);
    assert_eq!(insertions[0].entries.len(), 2);
    let storage = merged.as_ptr();
    let (unchanged, insertions) = merge_entries(merged, Vec::new(), preferences);
    assert_eq!(unchanged.as_ptr(), storage);
    assert!(insertions.is_empty());
}

#[test]
#[ignore = "Synthetic model-only timing; no filesystem reads or desktop interaction"]
fn profile_ordered_directory_merges() {
    let entries: Vec<_> = (0..100_000)
        .map(|index| {
            let name = format!("entry-{index:06}.txt");
            named_entry(&format!("/fixture/{name}"), &name)
        })
        .collect();
    let started = std::time::Instant::now();
    let mut merged = Vec::new();
    for batch in entries.chunks(128) {
        merged = merge_entries(merged, batch.to_vec(), ViewPreferences::default()).0;
    }
    assert_eq!(merged.len(), entries.len());
    assert!(
        merged
            .windows(2)
            .all(|pair| pair[0].display_name <= pair[1].display_name)
    );
    eprintln!(
        "100k ordered entries / 128-entry batches: {:?}",
        started.elapsed()
    );
}

#[test]
fn changing_sort_preferences_preserves_the_selected_entry() {
    let mut state = NavigationState::default();
    state.navigate(location("/fixture"), RequestId(1));
    state.apply_batch(
        RequestId(1),
        vec![
            named_entry("/fixture/a", "a"),
            named_entry("/fixture/z", "z"),
        ],
    );
    assert!(state.select(0, 0));

    assert!(
        state
            .set_column_preferences(
                0,
                ViewPreferences {
                    sort_direction: SortDirection::Descending,
                    ..ViewPreferences::default()
                },
            )
            .is_some()
    );

    assert_eq!(state.columns[0].entries[0].display_name, "z");
    assert_eq!(state.columns[0].selected, Some(1));
    assert_eq!(
        state
            .focused_entry()
            .map(|(_, _, entry)| entry.display_name.clone()),
        Some("a".into())
    );
}

#[test]
fn changed_sort_preferences_are_inherited_by_new_columns() {
    let mut state = NavigationState::default();
    state.navigate(location("/fixture"), RequestId(1));
    let preferences = ViewPreferences {
        folders_first: false,
        sort_key: SortKey::Modified,
        sort_direction: SortDirection::Descending,
        ..ViewPreferences::default()
    };

    assert!(state.set_column_preferences(0, preferences).is_some());
    assert!(state.descend(0, location("/fixture/child"), RequestId(2)));

    assert_eq!(state.column_preferences(1), Some(preferences));
}

#[test]
fn changing_sort_preferences_only_reorders_the_target_column() {
    let mut state = NavigationState::default();
    state.navigate(location("/fixture"), RequestId(1));
    state.apply_batch(
        RequestId(1),
        vec![
            named_entry("/fixture/a", "a"),
            named_entry("/fixture/z", "z"),
        ],
    );
    assert!(state.descend(0, location("/fixture/child"), RequestId(2)));
    state.apply_batch(
        RequestId(2),
        vec![
            named_entry("/fixture/child/a", "a"),
            named_entry("/fixture/child/z", "z"),
        ],
    );

    assert!(
        state
            .set_column_preferences(
                1,
                ViewPreferences {
                    sort_direction: SortDirection::Descending,
                    ..ViewPreferences::default()
                },
            )
            .is_some()
    );

    assert_eq!(state.columns[0].entries[0].display_name, "a");
    assert_eq!(state.columns[1].entries[0].display_name, "z");
}

fn named_file_entry(path: &str, name: &str) -> FileEntry {
    crate::model::FileEntry(std::rc::Rc::new(crate::model::FileEntryInner {
        music_tags: None,
        trash_info: None,
        location: location(path),
        native_name: OsString::from(name),
        display_name: name.into(),
        kind: EntryKind::File,
        size: MetadataValue::Unknown,
        modified_unix_seconds: MetadataValue::Unknown,
    }))
}

#[test]
fn natural_name_sorting_orders_numerals_and_groups_case_insensitively() {
    let preferences = ViewPreferences {
        sort_key: SortKey::Name,
        sort_direction: SortDirection::Ascending,
        ..ViewPreferences::default()
    };
    let mut entries = [
        named_file_entry("/file10.txt", "file10.txt"),
        named_file_entry("/file2.txt", "file2.txt"),
        named_file_entry("/apple.txt", "apple.txt"),
        named_file_entry("/Apple.txt", "Apple.txt"),
        named_file_entry("/banana.txt", "banana.txt"),
    ];
    entries.sort_by(|left, right| compare_entries(left, right, preferences));
    let names: Vec<&str> = entries.iter().map(|e| e.display_name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "Apple.txt",
            "apple.txt",
            "banana.txt",
            "file2.txt",
            "file10.txt"
        ]
    );
}

#[test]
fn sort_by_type_groups_extensions_case_insensitively_with_natural_name_tie_breaker() {
    let preferences = ViewPreferences {
        sort_key: SortKey::Type,
        sort_direction: SortDirection::Ascending,
        ..ViewPreferences::default()
    };
    let mut entries = [
        named_file_entry("/notes10.txt", "notes10.txt"),
        named_file_entry("/track.flac", "track.flac"),
        named_file_entry("/notes2.txt", "notes2.txt"),
        named_file_entry("/image.png", "image.png"),
        named_file_entry("/document.pdf", "document.pdf"),
        named_file_entry("/code.rs", "code.rs"),
    ];
    entries.sort_by(|left, right| compare_entries(left, right, preferences));
    let names: Vec<&str> = entries.iter().map(|e| e.display_name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "track.flac",
            "document.pdf",
            "image.png",
            "code.rs",
            "notes2.txt",
            "notes10.txt"
        ]
    );
}

#[test]
fn parallel_sort_matches_direct_comparator_on_large_directory() {
    let mut direct: Vec<FileEntry> = (0..1500)
        .rev()
        .map(|i| {
            let ext = match i % 5 {
                0 => "png",
                1 => "rs",
                2 => "csv",
                3 => "json",
                _ => "md",
            };
            named_file_entry(&format!("/dir/file{i}.{ext}"), &format!("file{i}.{ext}"))
        })
        .collect();
    let mut parallel = direct.clone();
    for key in [
        SortKey::Name,
        SortKey::Type,
        SortKey::Size,
        SortKey::Modified,
    ] {
        for dir in [SortDirection::Ascending, SortDirection::Descending] {
            let prefs = ViewPreferences {
                sort_key: key,
                sort_direction: dir,
                ..ViewPreferences::default()
            };
            direct.sort_unstable_by(|a, b| compare_entries(a, b, prefs));
            sort_entries_with_keys(&mut parallel, prefs);
            let direct_names: Vec<&str> = direct.iter().map(|e| e.display_name.as_str()).collect();
            let parallel_names: Vec<&str> =
                parallel.iter().map(|e| e.display_name.as_str()).collect();
            assert_eq!(direct_names, parallel_names, "mismatch for {key:?} {dir:?}");
        }
    }
}

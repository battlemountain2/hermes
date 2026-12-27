// SPDX-License-Identifier: GPL-3.0-or-later

//! Maps rows between a directory's full model and the filtered model a view
//! shows. Filters keep the order, so the match is almost always at or next to
//! the hint. Searching outwards from there makes the usual lookup constant
//! time and a whole selection linear, instead of a full scan per row.

use gtk::{gio, glib, prelude::*};

fn find_near(model: &impl IsA<gio::ListModel>, target: &glib::Object, hint: u32) -> Option<u32> {
    let model = model.upcast_ref::<gio::ListModel>();
    let count = model.n_items();
    let hint = hint.min(count);
    let hit = |position: u32| model.item(position).as_ref() == Some(target);
    (0..=count).find_map(|distance| {
        let after = hint.checked_add(distance).filter(|p| *p < count && hit(*p));
        after.or_else(|| hint.checked_sub(distance + 1).filter(|p| hit(*p)))
    })
}

/// Where the row at `position` in `from` sits in `to`.
pub(super) fn translate(
    from: &impl IsA<gio::ListModel>,
    to: &impl IsA<gio::ListModel>,
    position: u32,
) -> Option<u32> {
    find_near(to, &from.upcast_ref::<gio::ListModel>().item(position)?, position)
}

/// `translate` for ascending positions. Rows missing from `to` are skipped.
pub(super) fn translate_all(
    from: &impl IsA<gio::ListModel>,
    to: &impl IsA<gio::ListModel>,
    positions: impl IntoIterator<Item = u32>,
) -> Vec<u32> {
    let from = from.upcast_ref::<gio::ListModel>();
    // A narrow filter hides most rows. Walking its few rows beats searching
    // for every hidden one.
    let wanted: Vec<u32> = positions.into_iter().collect();
    let to = to.upcast_ref::<gio::ListModel>();
    if (to.n_items() as usize) < wanted.len() / 2 {
        let wanted: std::collections::HashSet<_> = wanted.into_iter().collect();
        let mut next = 0;
        return (0..to.n_items())
            .filter(|row| {
                let found = to.item(*row).and_then(|item| find_near(from, &item, next));
                next = found.map_or(next, |position| position + 1);
                found.is_some_and(|position| wanted.contains(&position))
            })
            .collect();
    }
    let mut next = None::<u32>;
    wanted
        .into_iter()
        .filter_map(|position| {
            let found = find_near(to, &from.item(position)?, next.unwrap_or(position))?;
            next = Some(found + 1);
            Some(found)
        })
        .collect()
}

/// Replaces a selection in one change instead of one signal per row.
pub(super) fn replace_selection(selection: &gtk::MultiSelection, positions: &[u32]) {
    let selected = gtk::Bitset::new_empty();
    for position in positions {
        selected.add(*position);
    }
    selection.set_selection(&selected, &gtk::Bitset::new_range(0, selection.n_items()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(rows: impl IntoIterator<Item = glib::Object>) -> gio::ListStore {
        rows.into_iter().collect()
    }

    // Plain GObjects, so this runs without a display.
    #[test]
    fn rows_map_both_ways_through_filters_and_placeholders() {
        let rows: Vec<glib::Object> =
            (0..500).map(|i| glib::BoxedAnyObject::new(i % 7).upcast()).collect();
        let source = store(rows.clone());
        let kept: Vec<u32> = (0..500).filter(|i| i % 3 == 0).collect();
        let placeholder = glib::BoxedAnyObject::new(-1).upcast();
        let shown = store(
            std::iter::once(placeholder).chain(kept.iter().map(|p| rows[*p as usize].clone())),
        );
        assert_eq!(translate(&shown, &source, 0), None);
        assert_eq!(translate(&shown, &source, 5), Some(12));
        assert_eq!(translate(&source, &shown, 12), Some(5));
        assert_eq!(translate(&source, &shown, 13), None);
        assert_eq!(translate(&source, &shown, 900), None);
        assert_eq!(translate_all(&shown, &source, 0..shown.n_items()), kept);
        let shown_rows: Vec<u32> = (1..shown.n_items()).collect();
        assert_eq!(translate_all(&source, &shown, 0..500), shown_rows);
        let few = store([rows[40].clone(), rows[400].clone()]);
        assert_eq!(translate_all(&source, &few, 0..100), vec![0]);
    }
}

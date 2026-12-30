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
    find_near(
        to,
        &from.upcast_ref::<gio::ListModel>().item(position)?,
        position,
    )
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
mod tests;

use super::*;

fn store(rows: impl IntoIterator<Item = glib::Object>) -> gio::ListStore {
    rows.into_iter().collect()
}

// Plain GObjects, so this runs without a display.
#[test]
fn rows_map_both_ways_through_filters_and_placeholders() {
    let rows: Vec<glib::Object> = (0..500)
        .map(|i| glib::BoxedAnyObject::new(i % 7).upcast())
        .collect();
    let source = store(rows.clone());
    let kept: Vec<u32> = (0..500).filter(|i| i % 3 == 0).collect();
    let placeholder = glib::BoxedAnyObject::new(-1).upcast();
    let shown =
        store(std::iter::once(placeholder).chain(kept.iter().map(|p| rows[*p as usize].clone())));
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

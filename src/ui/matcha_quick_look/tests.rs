use super::*;

#[test]
fn huge_folders_keep_the_rows_around_the_focus() {
    let paths: Vec<PathBuf> = (0..50_000)
        .map(|i| PathBuf::from(format!("/x/{i}")))
        .collect();
    for at in [0, 25_000, 49_999] {
        let mut context = Context {
            paths: paths.clone(),
            start: paths[at].clone(),
            follow: None,
        };
        context.trim();
        assert_eq!(context.paths.len(), MAX_ITEMS);
        assert!(context.paths.contains(&paths[at]));
    }
}

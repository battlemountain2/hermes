// SPDX-License-Identifier: GPL-3.0-or-later

//! Opens Matcha Quick Look on the current selection or view, and moves the
//! selection here as the user browses there.

use std::{
    cell::RefCell,
    io::{BufRead, BufReader, Write},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use gtk::glib;

use crate::model::Location;

use super::browser::{BrowserView, WeakBrowserView};

/// Quick Look's own list limit. Larger folders send the rows around the focus.
const MAX_ITEMS: usize = 20_000;

/// What Quick Look may browse, in the order the view shows it.
pub(super) struct Context {
    pub paths: Vec<PathBuf>,
    pub start: PathBuf,
    /// The column to keep in step. `None` when browsing a multiple selection,
    /// which must survive the preview.
    pub follow: Option<usize>,
}

impl Context {
    fn trim(&mut self) {
        if self.paths.len() > MAX_ITEMS {
            let at = self.paths.iter().position(|path| *path == self.start).unwrap_or(0);
            let first = at.saturating_sub(MAX_ITEMS / 2).min(self.paths.len() - MAX_ITEMS);
            self.paths = self.paths.split_off(first);
            self.paths.truncate(MAX_ITEMS);
        }
    }
}

thread_local! {
    /// One preview at a time, across every window of this process.
    static OPEN: RefCell<Option<Preview>> = const { RefCell::new(None) };
}

struct Preview {
    child: Child,
    follow: Option<(WeakBrowserView, usize, Location)>,
}

fn close_open_preview() {
    if let Some(Preview { mut child, .. }) = OPEN.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub(super) fn is_open() -> bool {
    OPEN.with_borrow(Option::is_some)
}

pub(super) fn close() {
    close_open_preview();
}

/// The Matcha Shell installs Quick Look under ~/.local/lib/matcha, which is
/// not on PATH, so resolve it explicitly before falling back to PATH.
fn quicklook_program() -> PathBuf {
    if let Some(program) = std::env::var_os("MATCHA_QUICKLOOK")
        && !program.is_empty()
    {
        return PathBuf::from(program);
    }
    let home = glib::home_dir();
    for candidate in [
        home.join(".local/lib/matcha/matcha-quicklook"),
        home.join(".local/bin/matcha-quicklook"),
    ] {
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("matcha-quicklook")
}

/// Runs on the main thread for each file preview `id` shows.
fn follow(id: u32, path: &Path) {
    let target = OPEN.with_borrow(|open| {
        open.as_ref().filter(|preview| preview.child.id() == id)?.follow.clone()
    });
    if let Some((view, depth, folder)) = target
        && let Some(view) = view.upgrade()
        && view.browser().location_at(depth) == Some(folder)
    {
        view.reveal_path(depth, path);
    }
}

/// Returns false when there is nothing local to show or Quick Look is not
/// installed, so the caller can use the built-in preview.
pub(super) fn open(view: &BrowserView) -> bool {
    let Some(mut context) = view.quick_look_context() else { return false };
    context.trim();
    let spawned = Command::new(quicklook_program())
        .args(["--report", "--files0-from", "-", "--"])
        .arg(&context.start)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn();
    let Ok(mut child) = spawned else { return false };
    close_open_preview();
    let (Some(mut list), Some(shown)) = (child.stdin.take(), child.stdout.take()) else { return false };
    let id = child.id();
    let follow_target = context.follow.and_then(|depth| {
        Some((view.downgrade(), depth, view.browser().location_at(depth)?))
    });
    OPEN.set(Some(Preview { child, follow: follow_target }));

    let paths = std::mem::take(&mut context.paths);
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        for path in paths {
            bytes.extend_from_slice(path.as_os_str().as_bytes());
            bytes.push(0);
        }
        // A closed pipe only means the preview was dismissed early.
        let _ = list.write_all(&bytes);
    });

    std::thread::spawn(move || {
        for path in BufReader::new(shown).split(0).map_while(Result::ok) {
            let path = PathBuf::from(std::ffi::OsString::from_vec(path));
            glib::MainContext::default().invoke(move || follow(id, &path));
        }
        // End of output means the preview closed. Collect its exit status.
        glib::MainContext::default().invoke(move || {
            if OPEN.with_borrow(|open| open.as_ref().is_some_and(|preview| preview.child.id() == id)) {
                close_open_preview();
            }
        });
    });
    true
}


#[test]
fn huge_folders_keep_the_rows_around_the_focus() {
    let paths: Vec<PathBuf> = (0..50_000).map(|i| PathBuf::from(format!("/x/{i}"))).collect();
    for at in [0, 25_000, 49_999] {
        let mut context = Context { paths: paths.clone(), start: paths[at].clone(), follow: None };
        context.trim();
        assert_eq!(context.paths.len(), MAX_ITEMS);
        assert!(context.paths.contains(&paths[at]));
    }
}

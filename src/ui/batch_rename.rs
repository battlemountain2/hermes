// SPDX-License-Identifier: GPL-3.0-or-later

use std::{cell::RefCell, collections::HashSet};

use gtk::{glib, prelude::*, subclass::prelude::*};

use crate::model::FileEntry;

type RenameCallback = Box<dyn Fn(Vec<(FileEntry, String)>)>;

glib::wrapper! {
    pub struct BatchRenameDialog(ObjectSubclass<imp::BatchRenameDialog>)
        @extends gtk::Widget, gtk::Window,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Native, gtk::Root, gtk::ShortcutManager;
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct BatchRenameDialog {
        pub entries: RefCell<Vec<FileEntry>>,
        pub callback: RefCell<Option<RenameCallback>>,
        pub list_box: gtk::ListBox,
        pub find_entry: gtk::Entry,
        pub replace_entry: gtk::Entry,
        pub keep_extension: gtk::CheckButton,
        pub status_label: gtk::Label,
        pub apply_button: gtk::Button,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for BatchRenameDialog {
        const NAME: &'static str = "HermesBatchRenameDialog";
        type Type = super::BatchRenameDialog;
        type ParentType = gtk::Window;
    }

    impl ObjectImpl for BatchRenameDialog {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();

            obj.set_title(Some("Batch Rename"));
            obj.set_default_size(520, 380);
            obj.set_modal(true);
            obj.add_css_class("batch-rename-dialog");

            let main_box = gtk::Box::new(gtk::Orientation::Vertical, 12);
            main_box.set_margin_top(16);
            main_box.set_margin_bottom(16);
            main_box.set_margin_start(16);
            main_box.set_margin_end(16);
            obj.set_child(Some(&main_box));

            let grid = gtk::Grid::new();
            grid.set_column_spacing(10);
            grid.set_row_spacing(8);

            let find_label = gtk::Label::new(Some("Find"));
            find_label.set_xalign(0.0);
            self.find_entry.set_hexpand(true);
            self.find_entry.set_placeholder_text(Some("Text to find…"));
            grid.attach(&find_label, 0, 0, 1, 1);
            grid.attach(&self.find_entry, 1, 0, 1, 1);

            let replace_label = gtk::Label::new(Some("Replace"));
            replace_label.set_xalign(0.0);
            self.replace_entry.set_hexpand(true);
            self.replace_entry
                .set_placeholder_text(Some("Replacement text…"));
            grid.attach(&replace_label, 0, 1, 1, 1);
            grid.attach(&self.replace_entry, 1, 1, 1, 1);

            self.keep_extension.set_label(Some("Keep file extension"));
            self.keep_extension.set_active(true);
            grid.attach(&self.keep_extension, 1, 2, 1, 1);

            main_box.append(&grid);

            let scrolled_window = gtk::ScrolledWindow::builder()
                .vexpand(true)
                .min_content_height(200)
                .hscrollbar_policy(gtk::PolicyType::Automatic)
                .child(&self.list_box)
                .build();
            self.list_box.set_selection_mode(gtk::SelectionMode::None);
            main_box.append(&scrolled_window);

            self.status_label.set_xalign(0.0);
            self.status_label.set_wrap(true);
            main_box.append(&self.status_label);

            let action_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            action_box.set_halign(gtk::Align::End);

            let cancel_button = gtk::Button::with_label("Cancel");
            self.apply_button.set_label("Rename");
            self.apply_button.add_css_class("suggested-action");
            self.apply_button.set_sensitive(false);

            action_box.append(&cancel_button);
            action_box.append(&self.apply_button);
            main_box.append(&action_box);

            let weak_for_find = obj.downgrade();
            self.find_entry.connect_changed(move |_| {
                if let Some(dialog) = weak_for_find.upgrade() {
                    dialog.refresh_preview();
                }
            });
            let weak_for_replace = obj.downgrade();
            self.replace_entry.connect_changed(move |_| {
                if let Some(dialog) = weak_for_replace.upgrade() {
                    dialog.refresh_preview();
                }
            });
            let weak_for_ext = obj.downgrade();
            self.keep_extension.connect_toggled(move |_| {
                if let Some(dialog) = weak_for_ext.upgrade() {
                    dialog.refresh_preview();
                }
            });

            let weak_obj = obj.downgrade();
            self.apply_button.connect_clicked(move |_| {
                if let Some(dialog) = weak_obj.upgrade() {
                    dialog.submit();
                }
            });

            let weak_enter_find = obj.downgrade();
            self.find_entry.connect_activate(move |_| {
                if let Some(dialog) = weak_enter_find.upgrade()
                    && dialog.imp().apply_button.is_sensitive()
                {
                    dialog.submit();
                }
            });
            let weak_enter_replace = obj.downgrade();
            self.replace_entry.connect_activate(move |_| {
                if let Some(dialog) = weak_enter_replace.upgrade()
                    && dialog.imp().apply_button.is_sensitive()
                {
                    dialog.submit();
                }
            });

            let weak_obj_cancel = obj.downgrade();
            cancel_button.connect_clicked(move |_| {
                if let Some(dialog) = weak_obj_cancel.upgrade() {
                    dialog.close();
                }
            });

            let keys = gtk::EventControllerKey::new();
            let weak_escape = obj.downgrade();
            keys.connect_key_pressed(move |_, key, _, _| {
                if key == gtk::gdk::Key::Escape
                    && let Some(dialog) = weak_escape.upgrade()
                {
                    dialog.close();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            obj.add_controller(keys);
        }
    }

    impl WidgetImpl for BatchRenameDialog {}
    impl WindowImpl for BatchRenameDialog {}
}

pub(super) fn compute_new_name(
    old_name: &str,
    find: &str,
    replace: &str,
    keep_extension: bool,
    is_directory: bool,
) -> String {
    if find.is_empty() {
        return old_name.to_owned();
    }
    if keep_extension && !is_directory {
        let dot = old_name.rfind('.').filter(|position| *position > 0);
        if let Some(dot) = dot {
            let (stem, ext) = old_name.split_at(dot);
            return format!("{}{}", stem.replace(find, replace), ext);
        }
    }
    old_name.replace(find, replace)
}

fn plan_renames(
    entries: &[FileEntry],
    find: &str,
    replace: &str,
    keep_extension: bool,
) -> (Vec<(FileEntry, String)>, Option<String>) {
    let mut seen = HashSet::new();
    let mut changes = Vec::new();
    for entry in entries {
        let old_name = &entry.display_name;
        let new_name = compute_new_name(
            old_name,
            find,
            replace,
            keep_extension,
            entry.is_directory(),
        );
        if let Err(error) = crate::services::validate_basename(&new_name) {
            return (
                Vec::new(),
                Some(format!("\"{old_name}\" -> \"{new_name}\": {error}")),
            );
        }
        let parent_key = entry
            .location
            .parent()
            .map(|parent| parent.display_path())
            .unwrap_or_default();
        if !seen.insert((parent_key, new_name.clone())) {
            return (
                Vec::new(),
                Some(format!("Duplicate target filename: \"{new_name}\"")),
            );
        }
        if old_name != &new_name {
            changes.push((entry.clone(), new_name));
        }
    }
    (changes, None)
}

impl BatchRenameDialog {
    pub fn new(
        parent: Option<&impl IsA<gtk::Window>>,
        entries: Vec<FileEntry>,
        callback: impl Fn(Vec<(FileEntry, String)>) + 'static,
    ) -> Self {
        let obj: Self = glib::Object::builder().build();
        if let Some(parent) = parent {
            obj.set_transient_for(Some(parent));
        }
        let imp = obj.imp();
        *imp.entries.borrow_mut() = entries;
        *imp.callback.borrow_mut() = Some(Box::new(callback));
        obj.refresh_preview();
        imp.find_entry.grab_focus();
        obj
    }

    fn refresh_preview(&self) {
        let imp = self.imp();
        let find_text = imp.find_entry.text().to_string();
        let replace_text = imp.replace_entry.text().to_string();
        let keep_ext = imp.keep_extension.is_active();
        let entries = imp.entries.borrow();

        while let Some(child) = imp.list_box.first_child() {
            imp.list_box.remove(&child);
        }

        let (changes, error) = plan_renames(&entries, &find_text, &replace_text, keep_ext);
        for entry in entries.iter() {
            let old_name = &entry.display_name;
            let new_name = compute_new_name(
                old_name,
                &find_text,
                &replace_text,
                keep_ext,
                entry.is_directory(),
            );
            let changed = old_name != &new_name;

            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.set_margin_top(4);
            row.set_margin_bottom(4);
            row.set_margin_start(8);
            row.set_margin_end(8);

            let old_label = gtk::Label::new(Some(old_name));
            old_label.set_xalign(0.0);
            old_label.set_hexpand(true);
            old_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);

            let arrow = crate::assets::text_icon(crate::assets::icons::ARROW_RIGHT, 14);
            arrow.set_opacity(0.55);
            let new_label = gtk::Label::new(Some(&new_name));
            new_label.set_xalign(0.0);
            new_label.set_hexpand(true);
            new_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            if changed {
                new_label.add_css_class("batch-rename-changed");
            } else {
                new_label.set_opacity(0.55);
            }

            row.append(&old_label);
            row.append(&arrow);
            row.append(&new_label);
            imp.list_box.append(&row);
        }

        if let Some(error) = error {
            imp.status_label.set_text(&error);
            imp.status_label.add_css_class("batch-rename-error");
            imp.apply_button.set_sensitive(false);
        } else {
            imp.status_label.remove_css_class("batch-rename-error");
            let count = changes.len();
            if count == 0 {
                imp.status_label.set_text(&format!(
                    "{} items selected · no changes yet",
                    entries.len()
                ));
                imp.apply_button.set_sensitive(false);
            } else {
                imp.status_label.set_text(&format!(
                    "{count} of {} item{} will be renamed",
                    entries.len(),
                    if entries.len() == 1 { "" } else { "s" }
                ));
                imp.apply_button.set_sensitive(true);
            }
        }
    }

    fn submit(&self) {
        let imp = self.imp();
        let find_text = imp.find_entry.text().to_string();
        let replace_text = imp.replace_entry.text().to_string();
        let keep_ext = imp.keep_extension.is_active();
        let (changes, error) =
            plan_renames(&imp.entries.borrow(), &find_text, &replace_text, keep_ext);
        if error.is_some() || changes.is_empty() {
            return;
        }
        if let Some(cb) = imp.callback.borrow_mut().take() {
            cb(changes);
        }
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_extension_for_files_by_default() {
        assert_eq!(
            compute_new_name("photo_old.old.png", "old", "new", true, false),
            "photo_new.new.png"
        );
        assert_eq!(
            compute_new_name("photo_old.png", "old", "new", false, false),
            "photo_new.png"
        );
        assert_eq!(
            compute_new_name("dir.old", "old", "new", true, true),
            "dir.new"
        );
    }

    #[test]
    fn hidden_files_without_extension_still_rename() {
        assert_eq!(
            compute_new_name(".oldconfig", "old", "new", true, false),
            ".newconfig"
        );
    }
}

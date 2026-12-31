// SPDX-License-Identifier: GPL-3.0-or-later

//! Alternate browser presentations.
//!
//! This module is deliberately isolated from the Miller-column implementation. It consumes the
//! same application events and emits the same navigation/selection intents, so adding another
//! presentation does not require scattering mode checks throughout the main browser view.

#[cfg(test)]
pub(super) mod tests;

use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

use gtk::{gio, glib, prelude::*};

use super::browser::loading::LoadingTransition;
use super::positions;
use crate::{
    app::{Browser, BrowserColumnSnapshot, BrowserEvent},
    model::{FileEntry, Location, SortDirection, SortKey},
};

const EXPLORER_COLUMN_WIDTHS: [i32; 4] = [320, 90, 120, 150];
const DEFAULT_GRID_THUMBNAIL_SIZE: i32 = 64;
const GRID_THUMBNAIL_SIZES: [i32; 8] = [48, 64, 80, 96, 128, 160, 192, 256];
pub(super) const LIST_ICON_SIZES: [i32; 7] = [14, 18, 22, 26, 32, 40, 48];
pub(super) const DEFAULT_LIST_ICON_SIZE: i32 = 18;

pub(super) fn stepped_icon_size(sizes: &[i32], current: i32, steps: i32) -> i32 {
    let index = sizes
        .iter()
        .enumerate()
        .min_by_key(|(_, candidate)| (i64::from(**candidate) - i64::from(current)).abs())
        .map(|(index, _)| index as i32)
        .unwrap_or(0);
    sizes[(index + steps).clamp(0, sizes.len() as i32 - 1) as usize]
}

pub(super) fn explorer_preview_reservation() -> i32 {
    EXPLORER_COLUMN_WIDTHS.iter().sum::<i32>() + 4
}

fn thumbnail_size_index(size: i32) -> usize {
    GRID_THUMBNAIL_SIZES
        .iter()
        .enumerate()
        .min_by_key(|(_, candidate)| (i64::from(**candidate) - i64::from(size)).abs())
        .map(|(index, _)| index)
        .unwrap_or(1)
}

#[derive(Clone)]
struct ExplorerColumnLayout {
    widths: Rc<Vec<Cell<i32>>>,
    cells: Rc<Vec<RefCell<Vec<glib::WeakRef<gtk::Widget>>>>>,
}

impl ExplorerColumnLayout {
    fn new() -> Self {
        Self {
            widths: Rc::new(EXPLORER_COLUMN_WIDTHS.into_iter().map(Cell::new).collect()),
            cells: Rc::new((0..4).map(|_| RefCell::new(Vec::new())).collect()),
        }
    }
}

type TransferHandler = Rc<dyn Fn(Location, Vec<Location>, bool)>;
type TransferHandlerSlot = Rc<RefCell<Option<TransferHandler>>>;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BrowserMode {
    #[default]
    Columns,
    Grid,
    Explorer,
}

impl BrowserMode {
    pub(super) fn action_name(self) -> &'static str {
        match self {
            Self::Columns => "list",
            Self::Grid => "grid",
            Self::Explorer => "explorer",
        }
    }

    pub(super) fn from_action_name(name: &str) -> Option<Self> {
        match name {
            "list" | "columns" => Some(Self::Columns),
            "grid" => Some(Self::Grid),
            "explorer" => Some(Self::Explorer),
            _ => None,
        }
    }
}

pub(super) fn view_options_content(popover: &gtk::Popover) -> gtk::Box {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.add_css_class("appearance-menu");
    let heading = gtk::Label::new(Some("VIEW"));
    heading.add_css_class("menu-heading");
    heading.set_xalign(0.0);
    content.append(&heading);
    let mut checks = Vec::new();
    for (mode, label, icon) in [
        (BrowserMode::Columns, "List", crate::assets::icons::LIST),
        (BrowserMode::Grid, "Grid", crate::assets::icons::GRID),
        (
            BrowserMode::Explorer,
            "Explorer",
            crate::assets::icons::ROWS,
        ),
    ] {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&crate::assets::primary_icon(icon, 16));
        let label = gtk::Label::new(Some(label));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        row.append(&label);
        let check = crate::assets::primary_icon(crate::assets::icons::CHECK, 16);
        row.append(&check);
        let button = gtk::Button::builder().child(&row).has_frame(false).build();
        button.add_css_class("appearance-option");
        let weak_popover = popover.downgrade();
        button.connect_clicked(move |button| {
            let _ = button.activate_action("win.view-mode", Some(&mode.action_name().to_variant()));
            if let Some(popover) = weak_popover.upgrade() {
                popover.popdown();
            }
        });
        checks.push((mode, check));
        content.append(&button);
    }
    popover.connect_show(move |popover| {
        let state = popover
            .root()
            .and_downcast::<gtk::ApplicationWindow>()
            .and_then(|window| window.lookup_action("view-mode"))
            .and_then(|action| action.state())
            .and_then(|state| state.get::<String>());
        for (mode, check) in &checks {
            check.set_visible(state.as_deref() == Some(mode.action_name()));
        }
    });
    content
}

pub(super) fn view_options_button() -> gtk::MenuButton {
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_child(Some(&view_options_content(&popover)));
    popover.add_css_class("appearance-popover");
    let button = gtk::MenuButton::builder()
        .tooltip_text("View options")
        .popover(&popover)
        .build();
    button.set_child(Some(&crate::assets::text_icon(
        crate::assets::icons::GRID,
        16,
    )));
    button.add_css_class("column-header-action");
    button
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BrowserDensity {
    #[default]
    Compact,
    Airy,
}

struct ActiveModeRename {
    field: gtk::Entry,
    label: gtk::Label,
}

struct ActiveModeNewFolder {
    field: gtk::Entry,
    placeholder: Option<gio::ListStore>,
    stack: Option<gtk::Stack>,
    source_model: Option<gio::ListStore>,
    view: gtk::Widget,
}

struct BoundModeItem {
    item: glib::WeakRef<gtk::ListItem>,
    widget: glib::WeakRef<gtk::Widget>,
}

#[derive(Clone)]
struct Pane {
    depth: usize,
    shell: gtk::Box,
    model: gio::ListStore,
    selection: gtk::MultiSelection,
    filtered_model: Option<gio::ListModel>,
    syncing_selection: Rc<Cell<bool>>,
    stack: gtk::Stack,
    transition: LoadingTransition,
    loading: Cell<bool>,
    status: gtk::Label,
    notice: gtk::Label,
    spinner: gtk::Spinner,
    view: gtk::Widget,
    bound_items: Rc<RefCell<Vec<BoundModeItem>>>,
    filter_entry: Option<gtk::Entry>,
    filter_button: Option<gtk::ToggleButton>,
    new_folder_placeholder: Option<gio::ListStore>,
    thumbnail_scale: Option<gtk::Scale>,
    thumbnail_value: Option<gtk::Label>,
    /// The grouped Grid overview's tiles, which sit outside `view`.
    tiles: Option<GridTiles>,
}

type GridTiles = Rc<RefCell<Vec<(Location, glib::WeakRef<gtk::ToggleButton>)>>>;

pub struct ModeViews {
    stack: gtk::Stack,
    grid_root: gtk::Box,
    explorer_root: gtk::Box,
    grid_panes: Vec<Pane>,
    explorer_pane: Option<Pane>,
    browser: Rc<Browser>,
    single_click_previews: Rc<Cell<bool>>,
    transfer_handler: TransferHandlerSlot,
    cut_locations: Rc<RefCell<Vec<Location>>>,
    context_state: RefCell<Option<Weak<super::browser::ViewState>>>,
    active_rename: Rc<RefCell<Option<ActiveModeRename>>>,
    active_new_folder: Rc<RefCell<Option<ActiveModeNewFolder>>>,
    mode: BrowserMode,
    density: BrowserDensity,
    grid_thumbnail_size: Rc<Cell<i32>>,
    list_icon_size: Rc<Cell<i32>>,
    load_errors: Vec<(usize, String)>,
}

impl ModeViews {
    pub(super) fn configure_empty(&mut self, mode: BrowserMode, density: BrowserDensity) {
        self.mode = mode;
        self.set_density(density);
        self.stack.set_visible_child_name(match mode {
            BrowserMode::Columns => "columns",
            BrowserMode::Grid => "grid",
            BrowserMode::Explorer => "explorer",
        });
    }

    pub(super) fn empty_presentation(&self, columns: &gtk::ScrolledWindow) -> Self {
        let mut presentation = Self::new(columns, self.browser.clone());
        presentation.single_click_previews = self.single_click_previews.clone();
        presentation.transfer_handler = self.transfer_handler.clone();
        presentation.cut_locations = self.cut_locations.clone();
        presentation
            .context_state
            .replace(self.context_state.borrow().clone());
        presentation.grid_thumbnail_size = self.grid_thumbnail_size.clone();
        presentation.list_icon_size = self.list_icon_size.clone();
        presentation.mode = self.mode;
        presentation.set_density(self.density);
        presentation.stack.set_visible_child_name(match self.mode {
            BrowserMode::Columns => "columns",
            BrowserMode::Grid => "grid",
            BrowserMode::Explorer => "explorer",
        });
        presentation
    }

    pub fn new(columns: &gtk::ScrolledWindow, browser: Rc<Browser>) -> Self {
        let grid_root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        grid_root.add_css_class("mode-grid-columns");
        grid_root.set_halign(gtk::Align::Fill);
        grid_root.set_hexpand(true);
        grid_root.set_vexpand(true);
        let grid_scroll = gtk::ScrolledWindow::builder()
            .child(&grid_root)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hexpand(true)
            .vexpand(true)
            .build();

        let explorer_root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        explorer_root.add_css_class("mode-explorer");
        explorer_root.set_hexpand(true);
        explorer_root.set_vexpand(true);

        let stack = gtk::Stack::builder().hexpand(true).vexpand(true).build();
        stack.add_named(columns, Some("columns"));
        stack.add_named(&grid_scroll, Some("grid"));
        stack.add_named(&explorer_root, Some("explorer"));
        stack.set_visible_child_name("columns");

        Self {
            stack,
            grid_root,
            explorer_root,
            grid_panes: Vec::new(),
            explorer_pane: None,
            browser,
            single_click_previews: Rc::new(Cell::new(true)),
            transfer_handler: Rc::new(RefCell::new(None)),
            cut_locations: Rc::new(RefCell::new(Vec::new())),
            context_state: RefCell::new(None),
            active_rename: Rc::new(RefCell::new(None)),
            active_new_folder: Rc::new(RefCell::new(None)),
            mode: BrowserMode::Columns,
            density: BrowserDensity::Compact,
            grid_thumbnail_size: Rc::new(Cell::new(DEFAULT_GRID_THUMBNAIL_SIZE)),
            list_icon_size: Rc::new(Cell::new(DEFAULT_LIST_ICON_SIZE)),
            load_errors: Vec::new(),
        }
    }

    pub fn widget(&self) -> gtk::Stack {
        self.stack.clone()
    }

    pub fn mode(&self) -> BrowserMode {
        self.mode
    }

    pub fn density(&self) -> BrowserDensity {
        self.density
    }

    pub fn grid_thumbnail_size(&self) -> i32 {
        self.grid_thumbnail_size.get()
    }

    pub(super) fn scroll_to_source_position(&self, depth: usize, position: usize) {
        for pane in self.panes_at(depth) {
            if let Some(row) =
                view_position_for_source(&pane.model, pane.filtered_model.as_ref(), position)
            {
                if let Ok(grid) = pane.view.clone().downcast::<gtk::GridView>() {
                    grid.scroll_to(row, gtk::ListScrollFlags::FOCUS, None);
                } else if let Ok(list) = pane.view.clone().downcast::<gtk::ListView>() {
                    list.scroll_to(row, gtk::ListScrollFlags::FOCUS, None);
                }
            }
        }
    }

    pub(super) fn refresh_tags(&self) {
        for pane in self.grid_panes.iter().chain(self.explorer_pane.iter()) {
            for bound in pane.bound_items.borrow().iter() {
                let (Some(item), Some(widget)) = (bound.item.upgrade(), bound.widget.upgrade())
                else {
                    continue;
                };
                let class = if pane.tiles.is_some() {
                    "tag-dots-card"
                } else {
                    "tag-dots-inline"
                };
                let Some(tags) = descendant_with_class(&widget, class).and_downcast::<gtk::Box>()
                else {
                    continue;
                };
                let path = source_position_for_view(
                    &pane.model,
                    pane.filtered_model.as_ref(),
                    item.position(),
                )
                .and_then(|pos| self.browser.entry_at(pane.depth, pos))
                .and_then(|entry| {
                    entry
                        .location
                        .native_path()
                        .map(std::path::Path::to_path_buf)
                });
                super::browser::update_tag_dots(&tags, path.as_deref());
            }
            if let Some(tiles) = &pane.tiles {
                for (location, tile) in tiles.borrow().iter() {
                    if let Some(tile) = tile.upgrade()
                        && let Some(tags) =
                            descendant_with_class(tile.upcast_ref(), "tag-dots-card")
                                .and_downcast::<gtk::Box>()
                    {
                        super::browser::update_tag_dots(&tags, location.native_path());
                    }
                }
            }
        }
    }

    pub(super) fn list_icon_size(&self) -> Rc<Cell<i32>> {
        self.list_icon_size.clone()
    }

    /// Ctrl+scroll / Ctrl+plus/minus icon zoom for the visible mode.
    pub(super) fn zoom_icons(&self, steps: i32) {
        if steps == 0 {
            return;
        }
        match self.mode {
            BrowserMode::Grid => {
                let size =
                    stepped_icon_size(&GRID_THUMBNAIL_SIZES, self.grid_thumbnail_size.get(), steps);
                self.set_grid_thumbnail_size(size);
            }
            BrowserMode::Explorer | BrowserMode::Columns => {
                let size = stepped_icon_size(&LIST_ICON_SIZES, self.list_icon_size.get(), steps);
                self.set_list_icon_size(size);
            }
        }
    }

    pub(super) fn reset_icon_zoom(&self) {
        match self.mode {
            BrowserMode::Grid => self.set_grid_thumbnail_size(DEFAULT_GRID_THUMBNAIL_SIZE),
            BrowserMode::Explorer | BrowserMode::Columns => {
                self.set_list_icon_size(DEFAULT_LIST_ICON_SIZE)
            }
        }
    }

    fn set_grid_thumbnail_size(&self, size: i32) {
        self.grid_thumbnail_size.set(size);
        for pane in &self.grid_panes {
            if let Some(scale) = &pane.thumbnail_scale {
                scale.set_value(thumbnail_size_index(size) as f64);
            }
            if let Some(value) = &pane.thumbnail_value {
                value.set_label(&format!("{size} px"));
            }
            if let Some(filtered) = &pane.filtered_model {
                refresh_grid_thumbnail_size(
                    &Rc::downgrade(&self.browser),
                    pane.depth,
                    &pane.model,
                    filtered,
                    &pane.bound_items,
                    size,
                );
            }
            refresh_grid_tiles(pane, &self.browser, size);
        }
    }

    pub(super) fn set_list_icon_size(&self, size: i32) {
        self.list_icon_size.set(size);
        if let Some(pane) = &self.explorer_pane {
            refresh_explorer_icon_size(pane, &self.browser, size);
        }
    }

    pub fn selected_positions(&self) -> Option<(usize, Vec<usize>)> {
        let pane = match self.mode {
            BrowserMode::Columns => return None,
            BrowserMode::Grid => self.grid_panes.first(),
            BrowserMode::Explorer => self.explorer_pane.as_ref(),
        }?;
        let selected = bitset_positions(&pane.selection.selection())
            .into_iter()
            .map(|p| p as u32);
        let positions =
            source_positions_for_view(&pane.model, pane.filtered_model.as_ref(), selected);
        Some((
            pane.depth,
            positions.into_iter().map(|p| p as usize).collect(),
        ))
    }

    fn active_pane(&self, depth: usize) -> Option<&Pane> {
        match self.mode {
            BrowserMode::Columns => None,
            BrowserMode::Grid => self.grid_panes.iter().find(|pane| pane.depth == depth),
            BrowserMode::Explorer => self
                .explorer_pane
                .as_ref()
                .filter(|pane| pane.depth == depth),
        }
    }

    /// Entry positions in the order the current view shows them.
    pub(super) fn shown_positions(&self, depth: usize, entries: &[FileEntry]) -> Option<Vec<u32>> {
        let pane = self.active_pane(depth)?;
        if self.mode == BrowserMode::Grid && !pane.view.is_mapped() {
            // The grouped overview lists folders, then images, then the rest.
            let mut order: Vec<u32> = (0..entries.len() as u32).collect();
            order.sort_by_key(|position| GridGroup::of(&entries[*position as usize]) as u8);
            return Some(order);
        }
        let model = pane.filtered_model.as_ref()?;
        Some(positions::translate_all(
            model,
            &pane.model,
            0..model.n_items(),
        ))
    }

    /// Scrolls to an item that was selected from outside this view.
    pub(super) fn reveal(&self, depth: usize, position: usize, path: &std::path::Path) {
        let Some(pane) = self.active_pane(depth) else {
            return;
        };
        if let Some(tiles) = pane.tiles.as_ref().filter(|_| !pane.view.is_mapped()) {
            for (location, tile) in tiles.borrow().iter() {
                if let Some(tile) = tile.upgrade() {
                    tile.set_active(location.native_path() == Some(path));
                }
            }
            return;
        }
        let Some(row) =
            view_position_for_source(&pane.model, pane.filtered_model.as_ref(), position)
        else {
            return;
        };
        if let Some(grid) = pane.view.downcast_ref::<gtk::GridView>() {
            grid.scroll_to(row, gtk::ListScrollFlags::FOCUS, None);
        } else if let Some(list) = pane.view.downcast_ref::<gtk::ListView>() {
            list.scroll_to(row, gtk::ListScrollFlags::FOCUS, None);
        }
    }

    pub fn rename_is_active(&self) -> bool {
        self.active_rename.borrow().is_some()
    }

    pub fn new_folder_is_active(&self) -> bool {
        self.active_new_folder.borrow().is_some()
    }

    pub fn cancel_new_folder(&self) -> bool {
        let Some(active) = self.active_new_folder.take() else {
            return false;
        };
        active.field.set_text("");
        active.field.remove_css_class("error");
        active.field.set_tooltip_text(None);
        finish_mode_new_folder(&active);
        true
    }

    pub fn begin_new_folder(&self, depth: usize) -> bool {
        self.cancel_new_folder();
        self.cancel_rename();
        let pane = match self.mode {
            BrowserMode::Columns => return false,
            BrowserMode::Grid => self.grid_panes.iter().find(|pane| pane.depth == depth),
            BrowserMode::Explorer => self
                .explorer_pane
                .as_ref()
                .filter(|pane| pane.depth == depth),
        };
        let Some(pane) = pane else {
            return false;
        };
        let Some(placeholder) = pane.new_folder_placeholder.as_ref() else {
            return false;
        };
        placeholder.splice(
            0,
            placeholder.n_items(),
            &[super::browser::entry_row::EntryRowObject::placeholder()],
        );
        pane.stack.set_visible_child_name("content");
        let bound_items = pane.bound_items.clone();
        let active = self.active_new_folder.clone();
        let placeholder = placeholder.clone();
        let stack = pane.stack.clone();
        let source_model = pane.model.clone();
        let view = pane.view.clone();
        view.add_css_class("creating-folder");
        if let Ok(grid) = view.clone().downcast::<gtk::GridView>() {
            grid.scroll_to(0, gtk::ListScrollFlags::FOCUS, None);
        } else if let Ok(list) = view.clone().downcast::<gtk::ListView>() {
            list.scroll_to(0, gtk::ListScrollFlags::FOCUS, None);
        }
        glib::idle_add_local_once(move || {
            let field = bound_items.borrow().iter().find_map(|bound| {
                let item = bound.item.upgrade()?;
                if item.position() != 0 {
                    return None;
                }
                let widget = bound.widget.upgrade()?;
                descendant_with_class(&widget, "inline-rename")?
                    .downcast::<gtk::Entry>()
                    .ok()
            });
            let Some(field) = field else {
                placeholder.remove_all();
                view.remove_css_class("creating-folder");
                return;
            };
            field.set_text("");
            active.replace(Some(ActiveModeNewFolder {
                field: field.clone(),
                placeholder: Some(placeholder),
                stack: Some(stack),
                source_model: Some(source_model),
                view,
            }));
            field.grab_focus();
        });
        true
    }

    pub fn cancel_rename(&self) -> bool {
        let Some(rename) = self.active_rename.take() else {
            return false;
        };
        rename.label.set_visible(true);
        rename.field.unparent();
        true
    }

    pub fn submit_rename(&self) -> bool {
        let field = self
            .active_rename
            .borrow()
            .as_ref()
            .map(|r| r.field.clone());
        if let Some(field) = field {
            field.activate();
            true
        } else {
            false
        }
    }

    pub fn begin_rename(&self, depth: usize, source_position: usize, entry: &FileEntry) -> bool {
        self.cancel_rename();
        let pane = match self.mode {
            BrowserMode::Columns => return false,
            BrowserMode::Grid => self.grid_panes.iter().find(|pane| pane.depth == depth),
            BrowserMode::Explorer => self
                .explorer_pane
                .as_ref()
                .filter(|pane| pane.depth == depth),
        };
        let Some(pane) = pane else {
            return false;
        };
        let Some(position) =
            view_position_for_source(&pane.model, pane.filtered_model.as_ref(), source_position)
        else {
            return false;
        };
        let widget = pane.bound_items.borrow().iter().find_map(|bound| {
            let item = bound.item.upgrade()?;
            (item.position() == position).then(|| bound.widget.upgrade())?
        });
        let Some(widget) = widget else {
            return false;
        };
        let Some(label) =
            descendant_with_class(&widget, "alternate-rename-label").and_downcast::<gtk::Label>()
        else {
            return false;
        };
        let Some(parent) = label.parent().and_downcast::<gtk::Box>() else {
            return false;
        };
        let field = gtk::Entry::new();
        field.add_css_class("inline-rename");
        field.set_width_chars(12);
        field.set_text(&entry.display_name);
        field.connect_changed(|field| {
            super::browser::update_basename_validation(field);
        });
        label.set_visible(false);
        parent.append(&field);
        let browser = Rc::downgrade(&self.browser);
        let renamed_entry = entry.clone();
        let active = self.active_rename.clone();
        field.connect_activate(move |field| {
            let name = field.text().to_string();
            if name == renamed_entry.display_name {
                if let Some(rename) = active.take() {
                    rename.label.set_visible(true);
                    rename.field.unparent();
                }
            } else if let Some(browser) = browser.upgrade() {
                field.set_sensitive(false);
                browser.rename(renamed_entry.clone(), name);
            }
        });
        field.grab_focus();
        field.select_region(0, super::browser::rename_stem_end(&entry.display_name));
        self.active_rename
            .replace(Some(ActiveModeRename { field, label }));
        true
    }

    pub fn filter_has_focus(&self) -> bool {
        let focused = self.stack.root().and_then(|root| root.focus());
        self.grid_panes
            .iter()
            .chain(self.explorer_pane.iter())
            .filter_map(|pane| pane.filter_entry.as_ref())
            .any(|entry| widget_has_focus(entry, focused.as_ref()))
    }

    pub fn show_filter(&self) -> bool {
        let pane = match self.mode {
            BrowserMode::Columns => None,
            BrowserMode::Grid => self.grid_panes.first(),
            BrowserMode::Explorer => self.explorer_pane.as_ref(),
        };
        let Some(pane) = pane else {
            return false;
        };
        let (Some(entry), Some(button)) = (pane.filter_entry.as_ref(), pane.filter_button.as_ref())
        else {
            return false;
        };
        button.set_active(true);
        entry.grab_focus();
        true
    }

    pub fn dismiss_focused_filter(&self) -> bool {
        let focused = self.stack.root().and_then(|root| root.focus());
        let Some(pane) = self
            .grid_panes
            .iter()
            .chain(self.explorer_pane.iter())
            .find(|pane| {
                pane.filter_entry
                    .as_ref()
                    .is_some_and(|entry| widget_has_focus(entry, focused.as_ref()))
            })
        else {
            return false;
        };
        if let Some(button) = pane.filter_button.as_ref() {
            button.set_active(false);
        }
        pane.view.grab_focus();
        true
    }

    pub fn set_mode(&mut self, mode: BrowserMode) {
        if self.mode == mode {
            return;
        }
        self.cancel_new_folder();
        self.cancel_rename();
        self.mode = mode;
        if mode != BrowserMode::Grid {
            clear_box(&self.grid_root);
            self.grid_panes.clear();
        }
        if mode != BrowserMode::Explorer {
            clear_box(&self.explorer_root);
            self.explorer_pane = None;
        }
        if mode == BrowserMode::Grid {
            self.rebuild_grid();
        } else if mode == BrowserMode::Explorer {
            self.rebuild_explorer();
        }
        self.stack.set_visible_child_name(match mode {
            BrowserMode::Columns => "columns",
            BrowserMode::Grid => "grid",
            BrowserMode::Explorer => "explorer",
        });
        if let Some(depth) = self.browser.active_depth() {
            self.focus_visible_pane(depth);
        }
    }

    pub fn set_single_click_previews(&self, enabled: bool) {
        self.single_click_previews.set(enabled);
    }

    pub fn set_transfer_handler(&self, handler: TransferHandler) {
        self.transfer_handler.replace(Some(handler));
    }

    pub fn set_context_state(&self, state: Weak<super::browser::ViewState>) {
        self.context_state.replace(Some(state));
    }

    pub fn set_cut_locations(&self, locations: &[Location]) {
        self.cut_locations.replace(locations.to_vec());
        for pane in self.grid_panes.iter().chain(self.explorer_pane.iter()) {
            refresh_cut_pane(pane, &self.browser, locations);
        }
    }

    pub fn set_density(&mut self, density: BrowserDensity) {
        self.density = density;
        for pane in &self.grid_panes {
            configure_grid_density(pane, density);
        }
        for root in [&self.grid_root, &self.explorer_root] {
            root.remove_css_class("density-compact");
            root.remove_css_class("density-airy");
            root.add_css_class(match density {
                BrowserDensity::Compact => "density-compact",
                BrowserDensity::Airy => "density-airy",
            });
        }
    }

    pub fn step_zoom(&mut self, direction: i32) {
        if self.mode == BrowserMode::Grid
            && let Some(pane) = self.grid_panes.last()
            && let Some(scale) = &pane.thumbnail_scale
        {
            let current = scale.value();
            let new_val =
                (current + direction as f64).clamp(0.0, (GRID_THUMBNAIL_SIZES.len() - 1) as f64);
            scale.set_value(new_val);
            return;
        }
        let new_density = if direction > 0 {
            BrowserDensity::Airy
        } else {
            BrowserDensity::Compact
        };
        self.set_density(new_density);
    }

    #[cfg(test)]
    pub fn reset_zoom(&mut self) {
        if self.mode == BrowserMode::Grid
            && let Some(pane) = self.grid_panes.last()
            && let Some(scale) = &pane.thumbnail_scale
        {
            let default_idx = thumbnail_size_index(DEFAULT_GRID_THUMBNAIL_SIZE);
            scale.set_value(default_idx as f64);
        }
        self.set_density(BrowserDensity::Compact);
    }

    pub fn handle(&mut self, event: &BrowserEvent) {
        match event {
            BrowserEvent::Reset => self.load_errors.clear(),
            BrowserEvent::ColumnsTruncated { len } => {
                self.load_errors.retain(|(depth, _)| depth < len);
            }
            BrowserEvent::ColumnAdded { depth, .. } => {
                self.load_errors
                    .retain(|(error_depth, _)| error_depth < depth);
            }
            BrowserEvent::ColumnReloaded { depth } | BrowserEvent::LoadFinished { depth } => {
                self.load_errors
                    .retain(|(error_depth, _)| error_depth != depth);
            }
            BrowserEvent::LoadFailed { depth, message } => {
                self.load_errors
                    .retain(|(error_depth, _)| error_depth != depth);
                self.load_errors.push((*depth, message.clone()));
            }
            _ => {}
        }
        if matches!(
            event,
            BrowserEvent::Reset
                | BrowserEvent::ColumnsTruncated { .. }
                | BrowserEvent::ColumnAdded { .. }
        ) {
            self.cancel_new_folder();
        }
        match event {
            BrowserEvent::Reset => {
                clear_box(&self.grid_root);
                self.grid_panes.clear();
                clear_box(&self.explorer_root);
                self.explorer_pane = None;
            }
            BrowserEvent::ColumnsTruncated { len } => {
                while self.grid_panes.len() > *len {
                    if let Some(pane) = self.grid_panes.pop() {
                        self.grid_root.remove(&pane.shell);
                    }
                }
                if self
                    .browser
                    .active_depth()
                    .is_some_and(|depth| depth < *len)
                {
                    self.rebuild_grid();
                    self.rebuild_explorer();
                } else {
                    clear_box(&self.grid_root);
                    self.grid_panes.clear();
                    clear_box(&self.explorer_root);
                    self.explorer_pane = None;
                }
            }
            BrowserEvent::ColumnAdded { depth, location } => {
                clear_box(&self.grid_root);
                self.grid_panes.clear();
                if self.mode == BrowserMode::Grid {
                    let pane = build_grid_pane(
                        self.browser.clone(),
                        self.single_click_previews.clone(),
                        self.transfer_handler.clone(),
                        self.cut_locations.clone(),
                        GridOptions {
                            peek_state: self.context_state.borrow().clone(),
                            thumbnail_size: self.grid_thumbnail_size.clone(),
                            active_new_folder: self.active_new_folder.clone(),
                        },
                        *depth,
                        &location.display_name(),
                    );
                    configure_grid_density(&pane, self.density);
                    self.install_context_menu(&pane);
                    self.grid_root.append(&pane.shell);
                    self.grid_panes.push(pane);
                }

                clear_box(&self.explorer_root);
                self.explorer_pane = None;
                if self.mode == BrowserMode::Explorer {
                    let pane = build_explorer_pane(
                        self.browser.clone(),
                        self.single_click_previews.clone(),
                        self.transfer_handler.clone(),
                        self.cut_locations.clone(),
                        self.active_new_folder.clone(),
                        self.list_icon_size.clone(),
                        *depth,
                        &location.display_name(),
                    );
                    self.install_context_menu(&pane);
                    self.explorer_root.append(&pane.shell);
                    self.explorer_pane = Some(pane);
                }
            }
            BrowserEvent::EntriesInserted { depth, insertions } => {
                for pane in self.panes_at(*depth) {
                    for insertion in insertions {
                        let values: Vec<_> = insertion
                            .entries
                            .iter()
                            .map(super::browser::entry_row::EntryRowObject::from_entry)
                            .collect();
                        pane.model.splice(insertion.position as u32, 0, &values);
                    }
                    show_count(pane);
                }
            }
            BrowserEvent::EntriesReplaced { depth, entries } => {
                for pane in self.panes_at(*depth) {
                    super::browser::sync_sort_direction_header(&pane.shell, &self.browser, *depth);
                    replace_entries(pane, entries);
                }
            }
            BrowserEvent::SortingStarted { depth } => {
                for pane in self.panes_at(*depth) {
                    pane.spinner.set_tooltip_text(Some("Sorting…"));
                    pane.spinner.set_visible(true);
                    pane.spinner.start();
                }
            }
            BrowserEvent::SortingFinished { depth } => {
                for pane in self.panes_at(*depth) {
                    pane.spinner.stop();
                    pane.spinner.set_visible(false);
                    pane.spinner.set_tooltip_text(None);
                }
            }
            BrowserEvent::EntriesSpliced { depth, splices, .. } => {
                for pane in self.panes_at(*depth) {
                    for splice in splices {
                        let values: Vec<_> = splice
                            .entries
                            .iter()
                            .map(super::browser::entry_row::EntryRowObject::from_entry)
                            .collect();
                        pane.model
                            .splice(splice.position as u32, splice.removed as u32, &values);
                    }
                    show_count(pane);
                }
            }
            BrowserEvent::ColumnReloaded { depth } => {
                for pane in self.panes_at(*depth) {
                    pane.notice.set_visible(false);
                    pane.loading.set(true);
                    pane.transition.begin();
                    pane.model.remove_all();
                }
            }
            BrowserEvent::LoadNotice { depth, message } => {
                for pane in self.panes_at(*depth) {
                    set_search_notice(&pane.notice, message.as_deref());
                }
            }
            BrowserEvent::LoadFinished { depth } => {
                for pane in self.panes_at(*depth) {
                    pane.loading.set(false);
                    show_count(pane);
                    // Early batches arrive unsorted, and the list stays with
                    // whichever row it saw first. Start at the real top.
                    if pane.selection.selection().is_empty() && pane.selection.n_items() > 0 {
                        if let Some(grid) = pane.view.downcast_ref::<gtk::GridView>() {
                            grid.scroll_to(0, gtk::ListScrollFlags::NONE, None);
                        } else if let Some(list) = pane.view.downcast_ref::<gtk::ListView>() {
                            list.scroll_to(0, gtk::ListScrollFlags::NONE, None);
                        }
                    }
                }
            }
            BrowserEvent::LoadFailed { depth, message } => {
                for pane in self.panes_at(*depth) {
                    show_load_error(pane, message);
                }
            }
            BrowserEvent::SelectionSetChanged {
                depth, positions, ..
            } => {
                for pane in self.panes_at(*depth) {
                    set_selections(pane, positions);
                }
                self.focus_visible_pane(*depth);
            }
            BrowserEvent::FocusChanged { depth, position } => {
                for pane in self.panes_at(*depth) {
                    set_selections(pane, &position.iter().copied().collect::<Vec<_>>());
                }
                self.focus_visible_pane(*depth);
            }
            BrowserEvent::SelectionEdited => {
                for tiles in self
                    .grid_panes
                    .iter()
                    .filter_map(|pane| pane.tiles.as_ref())
                {
                    self.sync_tiles(tiles);
                }
            }
            BrowserEvent::RenameCompleted => {
                self.cancel_rename();
            }
            BrowserEvent::RenameFailed { message } => {
                if let Some(rename) = self.active_rename.borrow().as_ref() {
                    rename.field.set_sensitive(true);
                    rename.field.add_css_class("error");
                    rename.field.set_tooltip_text(Some(message));
                    rename.field.grab_focus();
                }
            }
            _ => {}
        }
    }

    fn focus_visible_pane(&self, depth: usize) {
        match self.mode {
            BrowserMode::Columns => {}
            BrowserMode::Grid => {
                if let Some(pane) = self.grid_panes.iter().find(|pane| pane.depth == depth) {
                    // Until the tiles are built the file view holds their focus.
                    let tiles = pane
                        .tiles
                        .as_ref()
                        .filter(|tiles| !pane.view.is_mapped() && !tiles.borrow().is_empty());
                    match tiles {
                        Some(tiles) => self.focus_tile(tiles),
                        None => {
                            pane.view.grab_focus();
                        }
                    }
                }
            }
            BrowserMode::Explorer => {
                if let Some(pane) = self
                    .explorer_pane
                    .as_ref()
                    .filter(|pane| pane.depth == depth)
                {
                    pane.view.grab_focus();
                }
            }
        }
    }

    /// Highlights the grouped tile of the focused item and returns it.
    fn sync_tiles(&self, tiles: &GridTiles) -> Option<gtk::ToggleButton> {
        let selected = self.browser.selected_entries();
        let focused = self
            .browser
            .focused_item()
            .map(|(_, _, entry)| entry)
            .filter(|entry| selected.iter().any(|item| item.location == entry.location));
        // Changing a tile notifies the browser, which may come back here.
        let tiles = tiles.borrow().clone();
        let mut current = None;
        for (location, tile) in tiles {
            let Some(tile) = tile.upgrade() else {
                continue;
            };
            let active = focused.as_ref().is_some_and(|e| e.location == location);
            tile.set_active(active);
            if active {
                current = Some(tile);
            }
        }
        current
    }

    /// Focuses the grouped tile of the focused item. The file view behind the
    /// overview is hidden, and keys sent to a hidden widget are lost.
    fn focus_tile(&self, tiles: &GridTiles) {
        let current = self.sync_tiles(tiles);
        let shown: Vec<_> = tiles
            .borrow()
            .iter()
            .filter_map(|(_, tile)| tile.upgrade())
            .collect();
        if let Some(tile) = current {
            tile.grab_focus();
        } else if !shown.iter().any(|tile| tile.has_focus())
            && let Some(tile) = shown.first()
        {
            tile.grab_focus();
        }
    }

    fn panes_at(&self, depth: usize) -> Vec<&Pane> {
        match self.mode {
            BrowserMode::Columns => Vec::new(),
            BrowserMode::Grid => self
                .grid_panes
                .iter()
                .find(|pane| pane.depth == depth)
                .into_iter()
                .collect(),
            BrowserMode::Explorer => self
                .explorer_pane
                .as_ref()
                .filter(|pane| pane.depth == depth)
                .into_iter()
                .collect(),
        }
    }

    fn install_context_menu(&self, pane: &Pane) {
        let Some(state) = self.context_state.borrow().as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let items = pane.bound_items.clone();
        let tiles = pane.tiles.clone();
        let tile_browser = Rc::downgrade(&self.browser);
        let depth = pane.depth;
        let model = pane.model.downgrade();
        let filtered = pane.filtered_model.as_ref().map(|model| model.downgrade());
        let models = move || {
            let filtered = match &filtered {
                Some(filtered) => Some(filtered.upgrade()?),
                None => None,
            };
            Some((model.upgrade()?, filtered))
        };
        let tile_models = models.clone();
        let tile_position = move |widget: &gtk::Widget| {
            let tiles = tiles.as_ref()?.borrow();
            let (location, _) = tiles.iter().find(|(_, tile)| {
                tile.upgrade()
                    .is_some_and(|tile| tile.upcast_ref::<gtk::Widget>() == widget)
            })?;
            let position = grid_position(&*tile_browser.upgrade()?, depth, location)?;
            let (model, filtered) = tile_models()?;
            view_position_for_source(&model, filtered.as_ref(), position)
        };
        let pick_position = Rc::new(move |picked: &gtk::Widget| {
            let mut candidate = Some(picked.clone());
            while let Some(widget) = candidate {
                if let Some(position) = tile_position(&widget) {
                    return Some(position);
                }
                let position = items.borrow().iter().find_map(|bound| {
                    let bound_widget = bound.widget.upgrade()?;
                    let item = bound.item.upgrade()?;
                    (bound_widget == widget).then_some(item.position())
                });
                if position.is_some() {
                    return position;
                }
                candidate = widget.parent();
            }
            None
        });
        let source_position = Rc::new(move |position| {
            let (model, filtered) = models()?;
            source_position_for_view(&model, filtered.as_ref(), position)
        });
        if let Some(location) = self.browser.location_at(pane.depth) {
            let item_position = pick_position.clone();
            super::browser::install_folder_context_menu(
                &state,
                pane.stack.upcast_ref(),
                &pane.selection,
                Rc::new(move |picked| item_position(picked).is_some()),
                pane.depth,
                location,
            );
        }
        // Grid's grouped tiles sit beside the file view, so its menu covers both.
        // It cannot hang off `stack`: a GtkStack with a popover never finishes disposing.
        let menu_area = if pane.tiles.is_some() {
            pane.shell.upcast_ref()
        } else {
            &pane.view
        };
        super::browser::install_item_context_menu(
            &state,
            menu_area,
            &pane.selection,
            pick_position,
            source_position,
            pane.depth,
        );
    }

    fn rebuild_grid(&mut self) {
        if self.mode != BrowserMode::Grid {
            return;
        }
        let Some(depth) = self.browser.active_depth() else {
            return;
        };
        let Some(snapshot) = self.browser.column_snapshot(depth) else {
            return;
        };
        clear_box(&self.grid_root);
        self.grid_panes.clear();
        let pane = build_grid_pane(
            self.browser.clone(),
            self.single_click_previews.clone(),
            self.transfer_handler.clone(),
            self.cut_locations.clone(),
            GridOptions {
                peek_state: self.context_state.borrow().clone(),
                thumbnail_size: self.grid_thumbnail_size.clone(),
                active_new_folder: self.active_new_folder.clone(),
            },
            depth,
            &snapshot.location.display_name(),
        );
        configure_grid_density(&pane, self.density);
        apply_snapshot(
            &pane,
            &snapshot,
            self.load_errors
                .iter()
                .find(|(error_depth, _)| *error_depth == depth)
                .map(|(_, message)| message.as_str()),
        );
        self.install_context_menu(&pane);
        self.grid_root.append(&pane.shell);
        self.grid_panes.push(pane);
    }

    fn rebuild_explorer(&mut self) {
        if self.mode != BrowserMode::Explorer {
            return;
        }
        let Some(depth) = self.browser.active_depth() else {
            return;
        };
        let Some(snapshot) = self.browser.column_snapshot(depth) else {
            return;
        };
        clear_box(&self.explorer_root);
        let pane = build_explorer_pane(
            self.browser.clone(),
            self.single_click_previews.clone(),
            self.transfer_handler.clone(),
            self.cut_locations.clone(),
            self.active_new_folder.clone(),
            self.list_icon_size.clone(),
            depth,
            &snapshot.location.display_name(),
        );
        apply_snapshot(
            &pane,
            &snapshot,
            self.load_errors
                .iter()
                .find(|(error_depth, _)| *error_depth == depth)
                .map(|(_, message)| message.as_str()),
        );
        self.install_context_menu(&pane);
        self.explorer_root.append(&pane.shell);
        self.explorer_pane = Some(pane);
    }
}

fn widget_has_focus(widget: &impl IsA<gtk::Widget>, focused: Option<&gtk::Widget>) -> bool {
    widget.has_focus()
        || focused.is_some_and(|focused| {
            focused == widget.as_ref() || focused.is_ancestor(widget.as_ref())
        })
}

#[derive(Clone)]
struct GridOptions {
    peek_state: Option<Weak<super::browser::ViewState>>,
    thumbnail_size: Rc<Cell<i32>>,
    active_new_folder: Rc<RefCell<Option<ActiveModeNewFolder>>>,
}

fn submit_mode_new_folder(
    active: &RefCell<Option<ActiveModeNewFolder>>,
    browser: &Weak<Browser>,
    location: &Option<Location>,
    field: &gtk::Entry,
) {
    if !active
        .borrow()
        .as_ref()
        .is_some_and(|active| active.field == *field)
    {
        return;
    }
    let name = field.text().to_string();
    if !super::browser::update_basename_validation(field) {
        field.grab_focus();
        return;
    }
    let Some(active) = active.take() else {
        return;
    };
    finish_mode_new_folder(&active);
    if let (Some(browser), Some(location)) = (browser.upgrade(), location.clone()) {
        browser.create_directory(location, name);
    }
}

fn finish_mode_new_folder(active: &ActiveModeNewFolder) {
    active.field.set_text("");
    active.field.remove_css_class("error");
    active.field.set_tooltip_text(None);
    active.view.remove_css_class("creating-folder");
    if let Some(placeholder) = active.placeholder.as_ref() {
        placeholder.remove_all();
    }
    if active
        .source_model
        .as_ref()
        .is_some_and(|model| model.n_items() == 0)
        && let Some(stack) = active.stack.as_ref()
    {
        stack.set_visible_child_name("status");
    }
}

struct GridControls {
    leading: gtk::Box,
    actions: gtk::Box,
    filter_entry: gtk::Entry,
    filter_revealer: gtk::Revealer,
    filter_button: gtk::ToggleButton,
    thumbnail_scale: gtk::Scale,
    thumbnail_value: gtk::Label,
}

fn filter_controls(tooltip: &str) -> (gtk::Entry, gtk::Revealer, gtk::ToggleButton) {
    let entry = gtk::Entry::builder()
        .placeholder_text("Filter items…")
        .has_frame(false)
        .hexpand(true)
        .build();
    entry.add_css_class("column-filter-entry");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 7);
    row.add_css_class("column-filter");
    row.append(&crate::assets::primary_icon(
        crate::assets::icons::FUNNEL,
        16,
    ));
    row.append(&entry);
    let revealer = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::SlideDown)
        .child(&row)
        .build();
    let button = gtk::ToggleButton::builder().tooltip_text(tooltip).build();
    button.set_child(Some(&crate::assets::text_icon(
        crate::assets::icons::FUNNEL,
        16,
    )));
    button.add_css_class("column-header-action");
    let shown_filter = revealer.clone();
    let focused_filter = entry.clone();
    button.connect_toggled(move |button| {
        shown_filter.set_reveal_child(button.is_active());
        if button.is_active() {
            focused_filter.grab_focus();
        } else {
            focused_filter.set_text("");
        }
    });
    (entry, revealer, button)
}

fn grid_controls(browser: &Rc<Browser>, depth: usize, thumbnail_size: i32) -> GridControls {
    let leading = explorer_navigation(browser);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    actions.add_css_class("grid-header-actions");

    let thumbnail_popover = gtk::Popover::new();
    thumbnail_popover.set_has_arrow(false);
    thumbnail_popover.add_css_class("grid-thumbnail-popover");
    let thumbnail_content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    thumbnail_content.append(&view_options_content(&thumbnail_popover));
    thumbnail_content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let thumbnail_heading = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let thumbnail_title = gtk::Label::new(Some("Thumbnail size"));
    thumbnail_title.add_css_class("grid-thumbnail-title");
    thumbnail_title.set_xalign(0.0);
    thumbnail_title.set_hexpand(true);
    let thumbnail_index = thumbnail_size_index(thumbnail_size);
    let thumbnail_value = gtk::Label::new(Some(&format!(
        "{} px",
        GRID_THUMBNAIL_SIZES[thumbnail_index]
    )));
    thumbnail_value.add_css_class("grid-thumbnail-value");
    thumbnail_heading.append(&thumbnail_title);
    thumbnail_heading.append(&thumbnail_value);
    let thumbnail_scale = gtk::Scale::with_range(
        gtk::Orientation::Horizontal,
        0.0,
        (GRID_THUMBNAIL_SIZES.len() - 1) as f64,
        1.0,
    );
    thumbnail_scale.add_css_class("grid-thumbnail-scale");
    thumbnail_scale.set_draw_value(false);
    thumbnail_scale.set_value(thumbnail_index as f64);
    thumbnail_scale.set_size_request(220, -1);
    let thumbnail_extremes = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    thumbnail_extremes.add_css_class("grid-thumbnail-extremes");
    let small = gtk::Label::new(Some("Small"));
    small.set_xalign(0.0);
    small.set_hexpand(true);
    let large = gtk::Label::new(Some("Large"));
    large.set_xalign(1.0);
    thumbnail_extremes.append(&small);
    thumbnail_extremes.append(&large);
    thumbnail_content.append(&thumbnail_heading);
    thumbnail_content.append(&thumbnail_scale);
    thumbnail_content.append(&thumbnail_extremes);
    thumbnail_popover.set_child(Some(&thumbnail_content));
    let thumbnail_menu = gtk::MenuButton::builder()
        .tooltip_text("View options and thumbnail size")
        .popover(&thumbnail_popover)
        .build();
    thumbnail_menu.add_css_class("column-header-action");
    thumbnail_menu.add_css_class("grid-thumbnail-menu");
    thumbnail_menu.set_child(Some(&crate::assets::text_icon(
        crate::assets::icons::PICTURES,
        16,
    )));
    actions.append(&thumbnail_menu);
    actions.append(&super::browser::column_sort_direction_toggle(
        browser, depth,
    ));
    actions.append(&super::browser::column_sort_menu(browser, depth));

    let (filter_entry, filter_revealer, filter_button) = filter_controls("Filter grid (Ctrl+F)");
    actions.append(&filter_button);
    GridControls {
        leading,
        actions,
        filter_entry,
        filter_revealer,
        filter_button,
        thumbnail_scale,
        thumbnail_value,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum GridGroup {
    Folders,
    Images,
    Videos,
    Other,
}

impl GridGroup {
    const ALL: [Self; 4] = [Self::Folders, Self::Images, Self::Videos, Self::Other];

    fn title(self) -> &'static str {
        match self {
            Self::Folders => "Folders",
            Self::Images => "Images",
            Self::Videos => "Videos",
            Self::Other => "Other",
        }
    }

    fn of(entry: &FileEntry) -> Self {
        if entry.is_directory() {
            return Self::Folders;
        }
        let extension = std::path::Path::new(&entry.native_name)
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default();
        match extension.to_ascii_lowercase().as_str() {
            "avif" | "bmp" | "gif" | "heic" | "heif" | "ico" | "jpeg" | "jpg" | "jxl" | "png"
            | "svg" | "tif" | "tiff" | "webp" => Self::Images,
            "3gp" | "avi" | "m2ts" | "m4v" | "mkv" | "mov" | "mp4" | "mpeg" | "mpg" | "mts"
            | "ogv" | "webm" | "wmv" => Self::Videos,
            _ => Self::Other,
        }
    }
}

/// Each section previews at most six entries. Show All expands the section
/// inline in the same pane (same icon size, scroll position preserved);
/// tiles beyond the first chunk are inserted on idle so large folders stay responsive.
#[expect(
    clippy::too_many_arguments,
    reason = "Sections share the grid's existing models, filter and pages"
)]
fn bind_grid_sections(
    browser: &Rc<Browser>,
    depth: usize,
    model: &gio::ListStore,
    sections: &gtk::Box,
    group: Rc<Cell<Option<GridGroup>>>,
    filter: gtk::CustomFilter,
    pages: gtk::Stack,
    group_title: gtk::Label,
    tiles: GridTiles,
    single_click_previews: Rc<Cell<bool>>,
    thumbnail_size: Rc<Cell<i32>>,
    transfer_handler: TransferHandlerSlot,
) {
    const PREVIEW_ITEMS: usize = 6;
    const EXPAND_CHUNK: usize = 90;
    let expanded = Rc::new(RefCell::new(std::collections::HashSet::<GridGroup>::new()));
    let generation = Rc::new(Cell::new(0_u64));
    // Set while a folder with one kind of file skips the overview.
    let skipped = Rc::new(Cell::new(false));
    type RebuildSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
    let rebuild_slot: RebuildSlot = Rc::new(RefCell::new(None));

    let rebuild: Rc<dyn Fn()> = {
        let browser = Rc::downgrade(browser);
        let sections = sections.downgrade();
        let pages = pages.downgrade();
        let filter = filter.downgrade();
        let group_title = group_title.downgrade();
        let (group, tiles, thumbnail_size, single_click_previews, expanded, generation, skipped) = (
            group.clone(),
            tiles.clone(),
            thumbnail_size.clone(),
            single_click_previews.clone(),
            expanded.clone(),
            generation.clone(),
            skipped.clone(),
        );
        let rebuild_slot = rebuild_slot.clone();
        let transfer_handler = transfer_handler.clone();
        Rc::new(move || {
            let (Some(browser), Some(sections), Some(pages), Some(filter), Some(_group_title)) = (
                browser.upgrade(),
                sections.upgrade(),
                pages.upgrade(),
                filter.upgrade(),
                group_title.upgrade(),
            ) else {
                return;
            };
            let generation_now = generation.get().wrapping_add(1);
            generation.set(generation_now);
            let adjustment = sections
                .ancestor(gtk::ScrolledWindow::static_type())
                .and_downcast::<gtk::ScrolledWindow>()
                .map(|scroll| scroll.vadjustment());
            let scroll_value = adjustment.as_ref().map(|adj| adj.value());
            clear_box(&sections);
            tiles.borrow_mut().clear();
            let Some(entries) = browser.column_entries(depth) else {
                return;
            };
            let one_kind = entries
                .first()
                .map(GridGroup::of)
                .is_some_and(|first| entries.iter().all(|entry| GridGroup::of(entry) == first));
            let on_overview = pages.visible_child_name().as_deref() == Some("groups");
            if one_kind && on_overview {
                skipped.set(true);
                pages.set_visible_child_name("files");
            } else if !one_kind && skipped.replace(false) && group.get().is_none() {
                pages.set_visible_child_name("groups");
            }
            let first_button: Rc<RefCell<Option<gtk::ToggleButton>>> = Rc::new(RefCell::new(None));
            let selected = browser
                .column_snapshot(depth)
                .and_then(|snapshot| snapshot.selected_positions.first().copied());
            for kind in GridGroup::ALL {
                let in_group: Vec<(usize, FileEntry)> = entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| GridGroup::of(entry) == kind)
                    .map(|(index, entry)| (index, entry.clone()))
                    .collect();
                if in_group.is_empty() {
                    continue;
                }
                let count = in_group.len();
                let is_expanded = expanded.borrow().contains(&kind);
                let heading = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                heading.add_css_class("grid-section-heading");
                let title = gtk::Label::new(Some(kind.title()));
                title.set_hexpand(true);
                title.set_xalign(0.0);
                heading.append(&title);
                if count > PREVIEW_ITEMS {
                    let more_label = if is_expanded {
                        "Show Less".to_owned()
                    } else {
                        format!("Show All ({count})")
                    };
                    let more = gtk::Button::with_label(&more_label);
                    more.add_css_class("flat");
                    let (expanded, rebuild_slot) = (expanded.clone(), rebuild_slot.clone());
                    more.connect_clicked(move |_| {
                        {
                            let mut expanded = expanded.borrow_mut();
                            if !expanded.remove(&kind) {
                                expanded.insert(kind);
                            }
                        }
                        if let Some(rebuild) = rebuild_slot.borrow().as_ref() {
                            rebuild();
                        }
                    });
                    heading.append(&more);
                }
                sections.append(&heading);

                let items = gtk::FlowBox::new();
                items.set_selection_mode(gtk::SelectionMode::None);
                items.set_homogeneous(true);
                items.set_max_children_per_line(PREVIEW_ITEMS as u32);
                items.set_column_spacing(6);
                items.set_row_spacing(6);
                items.set_halign(gtk::Align::Start);
                sections.append(&items);

                let shown = if is_expanded {
                    count
                } else {
                    PREVIEW_ITEMS.min(count)
                };
                let mut queue: std::collections::VecDeque<(usize, FileEntry)> =
                    in_group.into_iter().take(shown).collect();
                let insert_chunk = {
                    let browser = Rc::downgrade(&browser);
                    let items = items.downgrade();
                    let tiles = tiles.clone();
                    let thumbnail_size = thumbnail_size.clone();
                    let single_click_previews = single_click_previews.clone();
                    let first_button = first_button.clone();
                    let transfer_handler = transfer_handler.clone();
                    Rc::new(RefCell::new(
                        move |queue: &mut std::collections::VecDeque<(usize, FileEntry)>| {
                            let (Some(browser), Some(items)) = (browser.upgrade(), items.upgrade())
                            else {
                                return;
                            };
                            for (index, entry) in queue.drain(..EXPAND_CHUNK.min(queue.len())) {
                                let button = make_section_tile(
                                    &browser,
                                    depth,
                                    &entry,
                                    index,
                                    selected,
                                    &first_button,
                                    &single_click_previews,
                                    thumbnail_size.get(),
                                    &transfer_handler,
                                );
                                tiles
                                    .borrow_mut()
                                    .push((entry.location.clone(), button.downgrade()));
                                items.insert(&button, -1);
                            }
                        },
                    ))
                };
                (insert_chunk.borrow_mut())(&mut queue);
                if !queue.is_empty() {
                    let queue = Rc::new(RefCell::new(queue));
                    let generation = generation.clone();
                    glib::idle_add_local(move || {
                        if generation.get() != generation_now {
                            return glib::ControlFlow::Break;
                        }
                        let mut queue = queue.borrow_mut();
                        (insert_chunk.borrow_mut())(&mut queue);
                        if queue.is_empty() {
                            glib::ControlFlow::Break
                        } else {
                            glib::ControlFlow::Continue
                        }
                    });
                }
            }
            if let (Some(adjustment), Some(value)) = (adjustment, scroll_value) {
                glib::idle_add_local_once(move || {
                    let max = (adjustment.upper() - adjustment.page_size()).max(0.0);
                    adjustment.set_value(value.min(max));
                });
            }
            let _ = &filter;
            // Rebuilding drops the focused tile, and keys sent to nothing are lost.
            let lost_focus = sections
                .root()
                .is_some_and(|root| root.focus().is_none_or(|focused| !focused.is_mapped()));
            if lost_focus {
                let tiles: Vec<_> = tiles
                    .borrow()
                    .iter()
                    .filter_map(|t| t.1.upgrade())
                    .collect();
                if let Some(tile) = tiles.iter().find(|t| t.is_active()).or(tiles.first()) {
                    tile.grab_focus();
                }
            }
        })
    };
    *rebuild_slot.borrow_mut() = Some(rebuild.clone());

    let pending = Rc::new(Cell::new(false));
    model.connect_items_changed(move |_, _, _, _| {
        if pending.replace(true) {
            return;
        }
        let (pending, rebuild) = (pending.clone(), rebuild.clone());
        glib::idle_add_local_once(move || {
            pending.set(false);
            rebuild();
        });
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "section tile wires shared browser state directly"
)]
fn make_section_tile(
    browser: &Rc<Browser>,
    depth: usize,
    entry: &FileEntry,
    index: usize,
    selected: Option<usize>,
    first_button: &Rc<RefCell<Option<gtk::ToggleButton>>>,
    single_click_previews: &Rc<Cell<bool>>,
    tile_size: i32,
    transfer_handler: &TransferHandlerSlot,
) -> gtk::ToggleButton {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
    card.set_size_request(tile_size + 44, tile_size + 26);
    card.set_valign(gtk::Align::Center);
    let icon = gtk::Image::new();
    super::thumbnail::set_thumbnail_or_icon(
        &icon,
        entry,
        super::browser::entry_icon(entry),
        (tile_size * 34 / 64).max(18),
        tile_size,
    );
    card.append(&icon);
    let label = gtk::Label::new(Some(&entry.display_name));
    label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    label.set_max_width_chars(13);
    card.append(&label);
    let tags = super::browser::tag_dots_container("tag-dots-card");
    super::browser::update_tag_dots(&tags, entry.location.native_path());
    card.append(&tags);
    let button = gtk::ToggleButton::builder()
        .child(&card)
        .tooltip_text(&entry.display_name)
        .build();
    {
        let mut first = first_button.borrow_mut();
        if let Some(first) = first.as_ref() {
            button.set_group(Some(first));
        } else {
            *first = Some(button.clone());
        }
    }
    button.set_active(selected == Some(index));
    button.add_css_class("flat");
    button.add_css_class("grid-section-tile");
    let weak_browser = Rc::downgrade(browser);
    let location = entry.location.clone();
    let select_browser = weak_browser.clone();
    let select_location = location.clone();
    button.connect_toggled(move |button| {
        if button.is_active()
            && let Some(browser) = select_browser.upgrade()
            && !matches!(
                browser.selected_entries().as_slice(),
                [entry] if entry.location == select_location
            )
            && let Some(position) = grid_position(&browser, depth, &select_location)
        {
            browser.select(depth, position);
        }
    });
    if !entry.is_directory() && super::browser::entry_supports_quick_preview(entry) {
        let browser = weak_browser.clone();
        let location = location.clone();
        let enabled = single_click_previews.clone();
        button.connect_clicked(move |_| {
            if enabled.get()
                && let Some(browser) = browser.upgrade()
                && let Some(position) = grid_position(&browser, depth, &location)
            {
                browser.preview(depth, position);
            }
        });
    }
    let open = gtk::GestureClick::new();
    open.set_button(1);
    open.connect_pressed(move |gesture, count, _, _| {
        if count == 2
            && let Some(browser) = weak_browser.upgrade()
            && let Some(position) = grid_position(&browser, depth, &location)
        {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            browser.activate_in_place(depth, position);
        }
    });
    button.add_controller(open);
    if entry.is_directory() {
        install_tile_spring_drop(
            &button,
            browser,
            entry.location.clone(),
            transfer_handler.clone(),
        );
    }
    button
}

/// Arrow keys move through the grouped tiles, across sections.
fn install_tile_keys(sections: &gtk::Box, tiles: GridTiles) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let area = sections.downgrade();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        use gtk::gdk::{Key, ModifierType};
        let held = ModifierType::SHIFT_MASK | ModifierType::CONTROL_MASK | ModifierType::ALT_MASK;
        let Some(area) = area.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let focused = area.root().and_then(|root| root.focus());
        let tiles: Vec<_> = tiles
            .borrow()
            .iter()
            .filter_map(|(_, tile)| tile.upgrade())
            .collect();
        // "Show All" buttons keep their own keys.
        let Some(current) = tiles.iter().position(|tile| {
            focused.as_ref().is_some_and(|focused| {
                focused == tile.upcast_ref::<gtk::Widget>() || tile.is_ancestor(focused)
            })
        }) else {
            return glib::Propagation::Proceed;
        };
        if modifiers.intersects(held) {
            return glib::Propagation::Proceed;
        }
        let bounds: Vec<_> = tiles
            .iter()
            .map(|tile| tile.compute_bounds(&area))
            .collect();
        let row = |index: usize| bounds[index].as_ref().map_or(0.0, |b| b.y());
        let distance = |index: usize| {
            let column = |i: usize| bounds[i].as_ref().map_or(0.0, |b| b.x());
            (column(index) - column(current)).abs()
        };
        // The closest tile of the nearest row above or below.
        let vertical = |candidates: Vec<usize>| {
            candidates.into_iter().min_by(|&a, &b| {
                let rows = |i: usize| (row(i) - row(current)).abs();
                rows(a)
                    .total_cmp(&rows(b))
                    .then(distance(a).total_cmp(&distance(b)))
            })
        };
        let target = match key {
            // Nothing is selected yet, so the first press selects where focus waits.
            Key::Left | Key::Right | Key::Up | Key::Down if !tiles[current].is_active() => {
                Some(current)
            }
            Key::Left => current.checked_sub(1),
            Key::Right => Some(current + 1).filter(|next| *next < tiles.len()),
            Key::Up => vertical((0..current).filter(|i| row(*i) < row(current)).collect()),
            Key::Down => vertical(
                (current..tiles.len())
                    .filter(|i| row(*i) > row(current))
                    .collect(),
            ),
            _ => return glib::Propagation::Proceed,
        };
        if let Some(target) = target {
            tiles[target].set_active(true);
            tiles[target].grab_focus();
        }
        glib::Propagation::Stop
    });
    sections.add_controller(keys);
}

fn grid_position(browser: &Browser, depth: usize, location: &Location) -> Option<usize> {
    // Later directory batches may move an entry after the tile was built.
    browser
        .column_entries(depth)?
        .iter()
        .position(|entry| &entry.location == location)
}

fn build_grid_pane(
    browser: Rc<Browser>,
    single_click_previews: Rc<Cell<bool>>,
    transfer_handler: TransferHandlerSlot,
    cut_locations: Rc<RefCell<Vec<Location>>>,
    options: GridOptions,
    depth: usize,
    title: &str,
) -> Pane {
    let group = Rc::new(Cell::new(None::<GridGroup>));
    let group_members = Rc::new(RefCell::new(std::collections::HashMap::new()));
    let controls = grid_controls(&browser, depth, options.thumbnail_size.get());
    let thumbnail_size = options.thumbnail_size;
    let active_new_folder = options.active_new_folder;
    let (pane, content, model, stack, status, spinner, notice) = pane_base(
        title,
        "grid-pane",
        Some(controls.leading.clone().upcast()),
        Some(controls.actions.clone().upcast()),
        false,
    );
    if let Some(destination) = browser.location_at(depth) {
        install_mode_directory_drop_target(&stack, destination, transfer_handler.clone());
    }
    content.append(&controls.filter_revealer);
    let filter_query = Rc::new(RefCell::new(String::new()));
    let query = filter_query.clone();
    let selected_group = group.clone();
    let members = group_members.clone();
    let weak_browser = Rc::downgrade(&browser);
    let members_for_model = group_members.clone();
    let mut_items = Rc::new(RefCell::new(Vec::<glib::Object>::new()));
    model.connect_items_changed(move |model, position, removed, added| {
        let Some(browser) = weak_browser.upgrade() else {
            return;
        };
        let mut members = members_for_model.borrow_mut();
        let mut keys = mut_items.borrow_mut();
        for item in keys.drain(position as usize..(position + removed) as usize) {
            members.remove(&item);
        }
        let added_items: Vec<_> = (position..position + added)
            .filter_map(|index| model.item(index))
            .collect();
        keys.splice(
            position as usize..position as usize,
            added_items.iter().cloned(),
        );
        for index in position..position + added {
            if let (Some(item), Some(entry)) =
                (model.item(index), browser.entry_at(depth, index as usize))
            {
                members.insert(item, GridGroup::of(&entry));
            }
        }
    });
    let filter = gtk::CustomFilter::new(move |item| {
        if let Some(group) = selected_group.get()
            && members.borrow().get(item) != Some(&group)
        {
            return false;
        }
        let Some(item) = item.downcast_ref::<super::browser::entry_row::EntryRowObject>() else {
            return false;
        };
        let query = query.borrow();
        item.matches_query(query.as_str())
    });
    let filtered_model = gtk::FilterListModel::new(Some(model.clone()), Some(filter.clone()));
    let new_folder_placeholder = gio::ListStore::new::<super::browser::entry_row::EntryRowObject>();
    let flattened_models = gio::ListStore::new::<gio::ListModel>();
    flattened_models.append(&new_folder_placeholder.clone().upcast::<gio::ListModel>());
    flattened_models.append(&filtered_model.clone().upcast::<gio::ListModel>());
    let view_model = gtk::FlattenListModel::new(Some(flattened_models));
    let selection = gtk::MultiSelection::new(Some(view_model.clone()));
    let syncing_selection = Rc::new(Cell::new(false));
    let pages = gtk::Stack::builder().vexpand(true).hexpand(true).build();
    let mode_title = gtk::Label::new(Some("All files"));
    let sections = gtk::Box::new(gtk::Orientation::Vertical, 10);
    sections.add_css_class("grid-sections");
    let overview = gtk::ScrolledWindow::builder()
        .child(&sections)
        .vexpand(true)
        .build();
    let grid_mode = Rc::new(Cell::new(false));
    let filter_for_query = filter.clone();
    let weak_pages = pages.downgrade();
    let mode_for_query = grid_mode.clone();
    controls.filter_entry.connect_changed(move |entry| {
        *filter_query.borrow_mut() = entry.text().to_lowercase();
        filter_for_query.changed(gtk::FilterChange::Different);
        if let Some(pages) = weak_pages.upgrade() {
            pages.set_visible_child_name(if mode_for_query.get() || !entry.text().is_empty() {
                "files"
            } else {
                "groups"
            });
        }
    });
    let all = gtk::Button::with_label("All files");
    all.add_css_class("flat");
    all.add_css_class("grid-browse-all");
    all.set_tooltip_text(Some("Open the full file grid"));
    let (pages_for_all, group_for_all, filter_for_all, mode_for_all, title_for_all) = (
        pages.downgrade(),
        group.clone(),
        filter.clone(),
        grid_mode.clone(),
        mode_title.clone(),
    );
    all.connect_clicked(move |_| {
        group_for_all.set(None);
        filter_for_all.changed(gtk::FilterChange::Different);
        mode_for_all.set(true);
        title_for_all.set_label("All files");
        if let Some(pages) = pages_for_all.upgrade() {
            pages.set_visible_child_name("files");
        }
    });
    let groups = gtk::Button::with_label("Groups");
    groups.add_css_class("flat");
    let (pages_for_groups, filter_entry, group_for_groups, filter_for_groups) = (
        pages.downgrade(),
        controls.filter_entry.clone(),
        group.clone(),
        filter.clone(),
    );
    groups.connect_clicked(move |_| {
        grid_mode.set(false);
        group_for_groups.set(None);
        filter_entry.set_text("");
        filter_for_groups.changed(gtk::FilterChange::Different);
        if let Some(pages) = pages_for_groups.upgrade() {
            pages.set_visible_child_name("groups");
        }
    });
    controls.actions.prepend(&all);
    let factory = gtk::SignalListItemFactory::new();
    let bound_items: Rc<RefCell<Vec<BoundModeItem>>> = Rc::new(RefCell::new(Vec::new()));
    let bound_items_for_setup = bound_items.clone();
    let selection_for_setup = selection.clone();
    let selection_anchor = Rc::new(Cell::new(None::<u32>));
    let browser_for_setup = Rc::downgrade(&browser);
    let previews_for_setup = single_click_previews.clone();
    let source_for_setup = model.clone();
    let filtered_for_setup = view_model.clone().upcast::<gio::ListModel>();
    let transfers_for_setup = transfer_handler.clone();
    let peek_for_setup = options.peek_state.clone();
    let active_for_setup = active_new_folder.clone();
    let folder_location = browser.location_at(depth);
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
        card.add_css_class("grid-card");
        card.set_halign(gtk::Align::Center);
        card.set_valign(gtk::Align::Center);
        let centered = gtk::CenterBox::new();
        centered.set_orientation(gtk::Orientation::Vertical);
        centered.set_vexpand(true);
        let item_content = gtk::Box::new(gtk::Orientation::Vertical, 3);
        item_content.set_halign(gtk::Align::Center);
        item_content.set_valign(gtk::Align::Center);
        let icon = gtk::Image::new();
        icon.set_pixel_size(26);
        icon.add_css_class("grid-card-icon");
        let label = gtk::Label::new(None);
        label.add_css_class("grid-card-label");
        label.add_css_class("alternate-rename-label");
        label.set_justify(gtk::Justification::Center);
        label.set_width_chars(12);
        label.set_max_width_chars(16);
        label.set_wrap(true);
        label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        let field = gtk::Entry::new();
        field.add_css_class("inline-rename");
        field.set_width_chars(12);
        field.set_visible(false);
        field.connect_changed(|field| {
            super::browser::update_basename_validation(field);
        });
        let active_for_submit = active_for_setup.clone();
        let browser_for_submit = browser_for_setup.clone();
        let location_for_submit = folder_location.clone();
        field.connect_activate(move |field| {
            submit_mode_new_folder(
                &active_for_submit,
                &browser_for_submit,
                &location_for_submit,
                field,
            );
        });
        let focus = gtk::EventControllerFocus::new();
        let active_for_leave = active_for_setup.clone();
        let browser_for_leave = browser_for_setup.clone();
        let location_for_leave = folder_location.clone();
        focus.connect_leave(move |focus| {
            let Some(field) = focus.widget().and_downcast::<gtk::Entry>() else {
                return;
            };
            submit_mode_new_folder(
                &active_for_leave,
                &browser_for_leave,
                &location_for_leave,
                &field,
            );
        });
        field.add_controller(focus);
        item_content.append(&icon);
        item_content.append(&label);
        item_content.append(&field);
        let tags = super::browser::tag_dots_container("tag-dots-card");
        item_content.append(&tags);
        centered.set_center_widget(Some(&item_content));
        card.append(&centered);
        install_file_hover(
            &card,
            item,
            browser_for_setup.clone(),
            source_for_setup.clone(),
            filtered_for_setup.clone(),
            depth,
        );
        install_preview_click(
            &card,
            item,
            browser_for_setup.clone(),
            previews_for_setup.clone(),
            depth,
            Some((source_for_setup.clone(), filtered_for_setup.clone())),
        );
        install_modified_selection_click(
            &card,
            item,
            selection_for_setup.clone(),
            selection_anchor.clone(),
        );
        install_grid_peek(
            &card,
            item,
            peek_for_setup.clone(),
            browser_for_setup.clone(),
            source_for_setup.clone(),
            filtered_for_setup.clone(),
            depth,
        );
        install_explorer_drag_drop(
            &card,
            item,
            browser_for_setup.clone(),
            transfers_for_setup.clone(),
            depth,
            Some((source_for_setup.clone(), filtered_for_setup.clone())),
        );

        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&card));

        item.set_child(Some(&overlay));
        register_bound_mode_item(&bound_items_for_setup, item, &overlay);
    });
    let browser_for_bind = Rc::downgrade(&browser);
    let source_for_bind = model.clone();
    let filtered_for_bind = view_model.clone().upcast::<gio::ListModel>();
    let cuts_for_bind = cut_locations.clone();
    let thumbnail_size_for_bind = thumbnail_size.clone();
    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(overlay) = item.child().and_downcast::<gtk::Overlay>() else {
            return;
        };
        let Some(card) = overlay.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(centered) = card.first_child().and_downcast::<gtk::CenterBox>() else {
            return;
        };
        let Some(item_content) = centered.center_widget().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(icon) = item_content.first_child().and_downcast::<gtk::Image>() else {
            return;
        };
        let Some(label) = icon.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(field) = label.next_sibling().and_downcast::<gtk::Entry>() else {
            return;
        };
        let tags = field.next_sibling().and_downcast::<gtk::Box>();
        let source_position =
            source_position_for_view(&source_for_bind, Some(&filtered_for_bind), item.position());
        let entry = browser_for_bind.upgrade().and_then(|browser| {
            source_position.and_then(|position| browser.entry_at(depth, position))
        });
        if let Some(entry) = &entry {
            label.set_visible(true);
            field.set_visible(false);
            set_mode_cut_style(&card, cuts_for_bind.borrow().contains(&entry.location));
            label.set_label(&entry.display_name);
            label.set_tooltip_text(None);
            super::thumbnail::set_thumbnail_or_icon(
                &icon,
                entry,
                super::browser::entry_icon(entry),
                thumbnail_size_for_bind.get(),
                thumbnail_size_for_bind.get(),
            );
            icon.set_opacity(if entry.is_directory() { 1.0 } else { 0.72 });
            if let Some(tags) = tags.as_ref() {
                super::browser::update_tag_dots(tags, entry.location.native_path());
            }
        } else {
            card.remove_css_class("cut-item");
            crate::assets::set_primary_icon(&icon, crate::assets::icons::FOLDER);
            icon.set_opacity(1.0);
            label.set_visible(false);
            field.set_visible(true);
            if let Some(tags) = tags.as_ref() {
                tags.set_visible(false);
            }
        }
    });
    let view = gtk::GridView::new(Some(selection.clone()), Some(factory));
    view.add_css_class("file-grid");
    view.set_min_columns(1);
    view.set_max_columns(20);
    view.set_enable_rubberband(false);
    view.set_single_click_activate(false);

    let pending_thumbnail_resize = Rc::new(RefCell::new(None::<glib::SourceId>));
    let weak_browser_for_size = Rc::downgrade(&browser);
    let model_for_size = model.clone();
    let filtered_for_size = view_model.clone().upcast::<gio::ListModel>();
    let bound_for_size = bound_items.clone();
    let thumbnail_size_for_change = thumbnail_size.clone();
    let value_for_change = controls.thumbnail_value.clone();
    let tiles_for_change = Rc::new(RefCell::new(None::<GridTiles>));
    let tiles_for_cb = tiles_for_change.clone();
    let weak_state_for_change = options.peek_state.clone();
    controls
        .thumbnail_scale
        .connect_value_changed(move |scale| {
            let index = scale
                .value()
                .round()
                .clamp(0.0, (GRID_THUMBNAIL_SIZES.len() - 1) as f64)
                as usize;
            let size = GRID_THUMBNAIL_SIZES[index];
            thumbnail_size_for_change.set(size);
            value_for_change.set_label(&format!("{size} px"));
            if let Some(state) = weak_state_for_change.as_ref().and_then(|w| w.upgrade()) {
                state.notify_density_change();
            }
            if let Some(pending) = pending_thumbnail_resize.take() {
                pending.remove();
            }
            let pending_for_timeout = pending_thumbnail_resize.clone();
            let browser = weak_browser_for_size.clone();
            let model = model_for_size.clone();
            let filtered = filtered_for_size.clone();
            let bound = bound_for_size.clone();
            let size_state = thumbnail_size_for_change.clone();
            let tiles_for_timeout = tiles_for_cb.clone();
            let source =
                glib::timeout_add_local_once(std::time::Duration::from_millis(100), move || {
                    pending_for_timeout.take();
                    size_state.set(size);
                    refresh_grid_thumbnail_size(&browser, depth, &model, &filtered, &bound, size);
                    if let (Some(browser), Some(tiles)) =
                        (browser.upgrade(), tiles_for_timeout.borrow().as_ref())
                        && let Some(entries) = browser.column_entries(depth)
                    {
                        for (location, tile) in tiles.borrow().iter() {
                            let (Some(tile), Some(entry)) = (
                                tile.upgrade(),
                                entries.iter().find(|entry| &entry.location == location),
                            ) else {
                                continue;
                            };
                            let Some(card) = tile.child().and_downcast::<gtk::Box>() else {
                                continue;
                            };
                            card.set_size_request(size + 44, size + 26);
                            if let Some(icon) = card.first_child().and_downcast::<gtk::Image>() {
                                super::thumbnail::set_thumbnail_or_icon(
                                    &icon,
                                    entry,
                                    super::browser::entry_icon(entry),
                                    (size * 34 / 64).max(18),
                                    size,
                                );
                            }
                        }
                    }
                });
            pending_thumbnail_resize.replace(Some(source));
        });

    let weak_browser = Rc::downgrade(&browser);
    let source_for_activation = model.clone();
    let filtered_for_activation = view_model.clone().upcast::<gio::ListModel>();
    view.connect_activate(move |_, position| {
        if let Some(browser) = weak_browser.upgrade()
            && let Some(position) = source_position_for_view(
                &source_for_activation,
                Some(&filtered_for_activation),
                position,
            )
        {
            browser.activate_in_place(depth, position);
        }
    });
    connect_selection(
        &selection,
        &syncing_selection,
        browser.clone(),
        depth,
        model.clone(),
        Some(view_model.clone().upcast()),
    );
    let scroll = gtk::ScrolledWindow::builder()
        .child(&view)
        .vexpand(true)
        .build();
    let files = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    header.add_css_class("grid-section-heading");
    header.append(&groups);
    header.append(&mode_title);
    files.append(&header);
    files.append(&collection_with_marquee(
        view.upcast_ref(),
        scroll,
        &selection,
        bound_items.clone(),
        "grid-card",
    ));
    pages.add_named(&overview, Some("groups"));
    pages.add_named(&files, Some("files"));
    pages.set_visible_child_name("groups");
    content.append(&pages);
    let tiles = GridTiles::default();
    install_tile_keys(&sections, tiles.clone());
    bind_grid_sections(
        &browser,
        depth,
        &model,
        &sections,
        group,
        filter,
        pages,
        mode_title,
        tiles.clone(),
        single_click_previews,
        thumbnail_size.clone(),
        transfer_handler,
    );
    tiles_for_change.replace(Some(tiles.clone()));
    let shell = pane;
    let transition = LoadingTransition::new(&stack, &spinner);
    Pane {
        depth,
        shell,
        model,
        selection,
        filtered_model: Some(view_model.upcast()),
        syncing_selection,
        stack,
        transition,
        loading: Cell::new(true),
        status,
        notice,
        spinner,
        view: view.upcast(),
        bound_items,
        filter_entry: Some(controls.filter_entry),
        filter_button: Some(controls.filter_button),
        new_folder_placeholder: Some(new_folder_placeholder),
        thumbnail_scale: Some(controls.thumbnail_scale),
        thumbnail_value: Some(controls.thumbnail_value),
        tiles: Some(tiles),
    }
}

fn refresh_grid_thumbnail_size(
    browser: &Weak<Browser>,
    depth: usize,
    model: &gio::ListStore,
    filtered_model: &gio::ListModel,
    bound_items: &RefCell<Vec<BoundModeItem>>,
    size: i32,
) {
    let Some(browser) = browser.upgrade() else {
        return;
    };
    bound_items.borrow().iter().for_each(|bound| {
        let Some(item) = bound.item.upgrade() else {
            return;
        };
        let Some(widget) = bound.widget.upgrade() else {
            return;
        };
        let Some(icon) =
            descendant_with_class(&widget, "grid-card-icon").and_downcast::<gtk::Image>()
        else {
            return;
        };
        let Some(position) = source_position_for_view(model, Some(filtered_model), item.position())
        else {
            return;
        };
        let Some(entry) = browser.entry_at(depth, position) else {
            return;
        };
        super::thumbnail::set_thumbnail_or_icon(
            &icon,
            &entry,
            super::browser::entry_icon(&entry),
            size,
            size,
        );
        icon.set_opacity(if entry.is_directory() { 1.0 } else { 0.72 });
    });
}

fn refresh_grid_tiles(pane: &Pane, browser: &Rc<Browser>, size: i32) {
    let Some(tiles) = &pane.tiles else { return };
    let Some(entries) = browser.column_entries(pane.depth) else {
        return;
    };
    for (location, tile) in tiles.borrow().iter() {
        let (Some(tile), Some(entry)) = (
            tile.upgrade(),
            entries.iter().find(|entry| &entry.location == location),
        ) else {
            continue;
        };
        let Some(card) = tile.child().and_downcast::<gtk::Box>() else {
            continue;
        };
        card.set_size_request(size + 44, size + 26);
        if let Some(icon) = card.first_child().and_downcast::<gtk::Image>() {
            super::thumbnail::set_thumbnail_or_icon(
                &icon,
                entry,
                super::browser::entry_icon(entry),
                (size * 34 / 64).max(18),
                size,
            );
        }
    }
}

fn refresh_explorer_icon_size(pane: &Pane, browser: &Rc<Browser>, size: i32) {
    for bound in pane.bound_items.borrow().iter() {
        let (Some(item), Some(row)) = (
            bound.item.upgrade(),
            bound.widget.upgrade().and_downcast::<gtk::Box>(),
        ) else {
            continue;
        };
        let Some(icon) = row
            .first_child()
            .and_downcast::<gtk::Box>()
            .and_then(|name_cell| name_cell.first_child())
            .and_downcast::<gtk::Image>()
        else {
            continue;
        };
        let Some(position) =
            source_position_for_view(&pane.model, pane.filtered_model.as_ref(), item.position())
        else {
            continue;
        };
        let Some(entry) = browser.entry_at(pane.depth, position) else {
            continue;
        };
        super::thumbnail::set_thumbnail_or_icon(
            &icon,
            &entry,
            super::browser::entry_icon(&entry),
            size,
            size,
        );
    }
}

fn configure_grid_density(pane: &Pane, density: BrowserDensity) {
    let Ok(grid) = pane.view.clone().downcast::<gtk::GridView>() else {
        return;
    };
    match density {
        BrowserDensity::Compact => {
            grid.set_min_columns(1);
            grid.set_max_columns(20);
        }
        BrowserDensity::Airy => {
            grid.set_min_columns(1);
            grid.set_max_columns(16);
        }
    }
}

fn explorer_headings(
    browser: &Rc<Browser>,
    depth: usize,
    columns: ExplorerColumnLayout,
) -> gtk::Box {
    let headings = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    headings.add_css_class("explorer-headings");
    let preferences = browser.column_preferences(depth).unwrap_or_default();
    let sorting = Rc::new(Cell::new((
        preferences.sort_key,
        preferences.sort_direction,
    )));
    let arrows: Rc<RefCell<Vec<(SortKey, gtk::Image)>>> = Rc::new(RefCell::new(Vec::new()));

    let in_trash = browser
        .location_at(depth)
        .is_some_and(|loc| loc.uri_value().is_some_and(|uri| uri.starts_with("trash:")));
    let columns_spec = if in_trash {
        [
            ("Name", SortKey::Name, EXPLORER_COLUMN_WIDTHS[0]),
            ("Size", SortKey::Size, EXPLORER_COLUMN_WIDTHS[1]),
            (
                "Original location",
                SortKey::Type,
                EXPLORER_COLUMN_WIDTHS[2],
            ),
            ("Deleted", SortKey::Modified, EXPLORER_COLUMN_WIDTHS[3]),
        ]
    } else {
        [
            ("Name", SortKey::Name, EXPLORER_COLUMN_WIDTHS[0]),
            ("Size", SortKey::Size, EXPLORER_COLUMN_WIDTHS[1]),
            ("Type", SortKey::Type, EXPLORER_COLUMN_WIDTHS[2]),
            ("Modified", SortKey::Modified, EXPLORER_COLUMN_WIDTHS[3]),
        ]
    };

    for (index, (text, key, width)) in columns_spec.into_iter().enumerate() {
        let cell = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        cell.add_css_class("explorer-heading-cell");
        register_explorer_column_cell(&columns, index, &cell);

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        let label = gtk::Label::new(Some(text));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        let arrow = crate::assets::text_icon(
            if preferences.sort_direction == SortDirection::Ascending {
                crate::assets::icons::ARROW_UP
            } else {
                crate::assets::icons::ARROW_DOWN
            },
            12,
        );
        arrow.set_visible(preferences.sort_key == key);
        row.append(&label);
        row.append(&arrow);
        let button = gtk::Button::builder().child(&row).build();
        button.add_css_class("explorer-heading-button");
        button.set_hexpand(true);
        let weak_browser = Rc::downgrade(browser);
        let sorting_for_click = sorting.clone();
        let arrows_for_click = arrows.clone();
        button.connect_clicked(move |_| {
            let (current_key, current_direction) = sorting_for_click.get();
            let direction = if current_key == key {
                match current_direction {
                    SortDirection::Ascending => SortDirection::Descending,
                    SortDirection::Descending => SortDirection::Ascending,
                }
            } else {
                SortDirection::Ascending
            };
            sorting_for_click.set((key, direction));
            for (arrow_key, arrow) in arrows_for_click.borrow().iter() {
                arrow.set_visible(*arrow_key == key);
                if *arrow_key == key {
                    crate::assets::set_text_icon(
                        arrow,
                        if direction == SortDirection::Ascending {
                            crate::assets::icons::ARROW_UP
                        } else {
                            crate::assets::icons::ARROW_DOWN
                        },
                    );
                }
            }
            if let Some(browser) = weak_browser.upgrade() {
                browser.set_sort(depth, key, direction);
            }
        });
        let button_overlay = gtk::Overlay::new();
        button_overlay.set_child(Some(&button));
        button_overlay.set_hexpand(true);
        button_overlay.add_overlay(&column_resize_handle(columns.clone(), index, width));
        cell.append(&button_overlay);
        headings.append(&cell);
        arrows.borrow_mut().push((key, arrow));
    }
    headings
}

fn register_explorer_column_cell(
    columns: &ExplorerColumnLayout,
    index: usize,
    widget: &impl IsA<gtk::Widget>,
) {
    widget.set_width_request(columns.widths[index].get());
    widget.set_hexpand(false);
    let weak = glib::WeakRef::new();
    weak.set(Some(widget.upcast_ref()));
    columns.cells[index].borrow_mut().push(weak);
}

fn set_explorer_column_width(columns: &ExplorerColumnLayout, index: usize, width: i32) {
    columns.widths[index].set(width);
    columns.cells[index].borrow_mut().retain(|weak| {
        let Some(widget) = weak.upgrade() else {
            return false;
        };
        widget.set_width_request(width);
        true
    });
}

fn column_resize_handle(
    columns: ExplorerColumnLayout,
    index: usize,
    initial_width: i32,
) -> gtk::Box {
    let handle = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    handle.add_css_class("explorer-column-resize-handle");
    handle.set_width_request(7);
    handle.set_halign(gtk::Align::End);
    handle.set_valign(gtk::Align::Fill);
    handle.set_cursor_from_name(Some("col-resize"));
    let resize = gtk::GestureDrag::new();
    resize.set_button(1);
    let starting_width = Rc::new(Cell::new(initial_width));
    let pointer_start = Rc::new(Cell::new(None::<f64>));
    let starting_for_begin = starting_width.clone();
    let pointer_for_begin = pointer_start.clone();
    let columns_for_begin = columns.clone();
    resize.connect_drag_begin(move |gesture, _, _| {
        let width = columns_for_begin.cells[index]
            .borrow()
            .iter()
            .find_map(glib::WeakRef::upgrade)
            .map_or(initial_width, |widget| widget.width());
        starting_for_begin.set(width.max(64));
        pointer_for_begin.set(
            gesture
                .current_event()
                .and_then(|event| event.position())
                .map(|(pointer_x, _)| pointer_x),
        );
        gesture.set_state(gtk::EventSequenceState::Claimed);
    });
    resize.connect_drag_update(move |gesture, fallback_offset_x, _| {
        let pointer_x = gesture
            .current_event()
            .and_then(|event| event.position())
            .map(|(pointer_x, _)| pointer_x);
        let offset_x = pointer_start
            .get()
            .zip(pointer_x)
            .map_or(fallback_offset_x, |(start, current)| current - start);
        let width = (f64::from(starting_width.get()) + offset_x).round() as i32;
        set_explorer_column_width(&columns, index, width.max(64));
    });
    handle.add_controller(resize);
    handle
}

fn show_back_history_popover(button: &gtk::Button, browser: &Rc<Browser>) {
    let history = browser.back_locations();
    if history.is_empty() {
        return;
    }
    let popover = gtk::Popover::builder()
        .has_arrow(true)
        .autohide(true)
        .build();
    popover.add_css_class("back-history-popover");
    popover.set_parent(button);

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 2);
    vbox.add_css_class("back-history-list");
    vbox.set_margin_top(4);
    vbox.set_margin_bottom(4);
    vbox.set_margin_start(4);
    vbox.set_margin_end(4);

    for (index, location) in history.into_iter().take(12).enumerate() {
        let row = gtk::Button::builder().has_frame(false).build();
        row.add_css_class("back-history-row");
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        content.append(&crate::assets::primary_icon(
            crate::assets::icons::FOLDER,
            16,
        ));
        let label = gtk::Label::new(Some(&location.display_name()));
        label.set_xalign(0.0);
        label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        content.append(&label);
        row.set_child(Some(&content));

        let weak_browser = Rc::downgrade(browser);
        let weak_pop = popover.downgrade();
        let steps = index + 1;
        row.connect_clicked(move |_| {
            if let Some(pop) = weak_pop.upgrade() {
                pop.popdown();
            }
            if let Some(b) = weak_browser.upgrade() {
                b.back_to(steps);
            }
        });
        vbox.append(&row);
    }

    let scroll = gtk::ScrolledWindow::builder()
        .child(&vbox)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .max_content_height(320)
        .propagate_natural_height(true)
        .build();
    popover.set_child(Some(&scroll));
    popover.connect_closed(|p| p.unparent());
    popover.popup();
}

fn explorer_navigation(browser: &Rc<Browser>) -> gtk::Box {
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    actions.add_css_class("explorer-navigation");
    for (icon, tooltip, action, available) in [
        (
            crate::assets::icons::ARROW_LEFT,
            "Back (Alt+Left)",
            Browser::back as fn(&Rc<Browser>),
            browser.can_go_back(),
        ),
        (
            crate::assets::icons::ARROW_RIGHT,
            "Forward (Alt+Right)",
            Browser::forward as fn(&Rc<Browser>),
            browser.can_go_forward(),
        ),
        (
            crate::assets::icons::ARROW_UP,
            "Parent folder (Alt+Up)",
            Browser::parent as fn(&Rc<Browser>),
            browser.can_go_parent(),
        ),
    ] {
        let button = gtk::Button::builder()
            .tooltip_text(tooltip)
            .sensitive(available)
            .build();
        button.set_child(Some(&crate::assets::text_icon(icon, 16)));
        button.add_css_class("explorer-navigation-button");
        let weak_browser = Rc::downgrade(browser);
        button.connect_clicked(move |_| {
            if let Some(browser) = weak_browser.upgrade() {
                action(&browser);
            }
        });
        if icon == crate::assets::icons::ARROW_LEFT {
            let right_click = gtk::GestureClick::new();
            right_click.set_button(3);
            let weak_b = Rc::downgrade(browser);
            let weak_btn = button.downgrade();
            right_click.connect_pressed(move |gesture, _, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                if let (Some(b), Some(btn)) = (weak_b.upgrade(), weak_btn.upgrade()) {
                    show_back_history_popover(&btn, &b);
                }
            });
            button.add_controller(right_click);

            let long_press = gtk::GestureLongPress::new();
            let weak_b2 = Rc::downgrade(browser);
            let weak_btn2 = button.downgrade();
            long_press.connect_pressed(move |gesture, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                if let (Some(b), Some(btn)) = (weak_b2.upgrade(), weak_btn2.upgrade()) {
                    show_back_history_popover(&btn, &b);
                }
            });
            button.add_controller(long_press);
        }
        actions.append(&button);
    }
    actions
}

#[expect(
    clippy::too_many_arguments,
    reason = "explorer pane wires shared browser state slots directly"
)]
fn build_explorer_pane(
    browser: Rc<Browser>,
    single_click_previews: Rc<Cell<bool>>,
    transfer_handler: TransferHandlerSlot,
    cut_locations: Rc<RefCell<Vec<Location>>>,
    active_new_folder: Rc<RefCell<Option<ActiveModeNewFolder>>>,
    icon_size: Rc<Cell<i32>>,
    depth: usize,
    title: &str,
) -> Pane {
    let navigation = explorer_navigation(&browser);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    actions.add_css_class("grid-header-actions");
    let (filter_entry, filter_revealer, filter_button) =
        filter_controls("Filter explorer (Ctrl+F)");
    actions.append(&view_options_button());
    actions.append(&filter_button);
    let (shell, content, model, stack, status, spinner, notice) = pane_base(
        title,
        "explorer-pane",
        Some(navigation.upcast()),
        Some(actions.upcast()),
        true,
    );
    if let Some(destination) = browser.location_at(depth) {
        install_mode_directory_drop_target(&stack, destination, transfer_handler.clone());
    }
    content.append(&filter_revealer);
    let filter_query = Rc::new(RefCell::new(String::new()));
    let query = filter_query.clone();
    let filter = gtk::CustomFilter::new(move |item| {
        let Some(item) = item.downcast_ref::<super::browser::entry_row::EntryRowObject>() else {
            return false;
        };
        let query = query.borrow();
        item.matches_query(query.as_str())
    });
    let filtered_model = gtk::FilterListModel::new(Some(model.clone()), Some(filter.clone()));
    filter_entry.connect_changed(move |entry| {
        *filter_query.borrow_mut() = entry.text().to_lowercase();
        filter.changed(gtk::FilterChange::Different);
    });
    let new_folder_placeholder = gio::ListStore::new::<super::browser::entry_row::EntryRowObject>();
    let flattened_models = gio::ListStore::new::<gio::ListModel>();
    flattened_models.append(&new_folder_placeholder.clone().upcast::<gio::ListModel>());
    flattened_models.append(&filtered_model.upcast::<gio::ListModel>());
    let view_model = gtk::FlattenListModel::new(Some(flattened_models));
    let view_model_object = view_model.clone().upcast::<gio::ListModel>();
    let selection = gtk::MultiSelection::new(Some(view_model.clone()));
    let syncing_selection = Rc::new(Cell::new(false));

    let columns = ExplorerColumnLayout::new();
    content.append(&explorer_headings(&browser, depth, columns.clone()));

    let factory = gtk::SignalListItemFactory::new();
    let bound_items: Rc<RefCell<Vec<BoundModeItem>>> = Rc::new(RefCell::new(Vec::new()));
    let bound_items_for_setup = bound_items.clone();
    let selection_for_setup = selection.clone();
    let selection_anchor = Rc::new(Cell::new(None::<u32>));
    let browser_for_setup = Rc::downgrade(&browser);
    let previews_for_setup = single_click_previews.clone();
    let transfers_for_setup = transfer_handler.clone();
    let active_for_setup = active_new_folder.clone();
    let source_for_setup = model.clone();
    let view_model_for_setup = view_model_object.clone();
    let folder_location = browser.location_at(depth);
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        row.add_css_class("explorer-row");
        let name_cell = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        name_cell.add_css_class("explorer-name-cell");
        let icon = gtk::Image::new();
        icon.set_pixel_size(18);
        let name = gtk::Label::new(None);
        name.add_css_class("alternate-rename-label");
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let field = gtk::Entry::new();
        field.add_css_class("inline-rename");
        field.set_hexpand(true);
        field.set_visible(false);
        field.connect_changed(|field| {
            super::browser::update_basename_validation(field);
        });
        let active_for_submit = active_for_setup.clone();
        let browser_for_submit = browser_for_setup.clone();
        let location_for_submit = folder_location.clone();
        field.connect_activate(move |field| {
            submit_mode_new_folder(
                &active_for_submit,
                &browser_for_submit,
                &location_for_submit,
                field,
            );
        });
        let focus = gtk::EventControllerFocus::new();
        let active_for_leave = active_for_setup.clone();
        let browser_for_leave = browser_for_setup.clone();
        let location_for_leave = folder_location.clone();
        focus.connect_leave(move |focus| {
            let Some(field) = focus.widget().and_downcast::<gtk::Entry>() else {
                return;
            };
            submit_mode_new_folder(
                &active_for_leave,
                &browser_for_leave,
                &location_for_leave,
                &field,
            );
        });
        field.add_controller(focus);
        name_cell.append(&icon);
        name_cell.append(&name);
        name_cell.append(&field);
        let tags = super::browser::tag_dots_container("tag-dots-inline");
        name_cell.append(&tags);
        let size = explorer_metadata_label();
        let kind = explorer_metadata_label();
        let modified = explorer_metadata_label();
        for (index, widget) in [
            name_cell.clone().upcast::<gtk::Widget>(),
            size.clone().upcast(),
            kind.clone().upcast(),
            modified.clone().upcast(),
        ]
        .into_iter()
        .enumerate()
        {
            register_explorer_column_cell(&columns, index, &widget);
        }
        row.append(&name_cell);
        row.append(&size);
        row.append(&kind);
        row.append(&modified);
        install_file_hover(
            &row,
            item,
            browser_for_setup.clone(),
            source_for_setup.clone(),
            view_model_for_setup.clone(),
            depth,
        );
        install_preview_click(
            &row,
            item,
            browser_for_setup.clone(),
            previews_for_setup.clone(),
            depth,
            Some((source_for_setup.clone(), view_model_for_setup.clone())),
        );
        install_modified_selection_click(
            &row,
            item,
            selection_for_setup.clone(),
            selection_anchor.clone(),
        );
        install_explorer_drag_drop(
            &row,
            item,
            browser_for_setup.clone(),
            transfers_for_setup.clone(),
            depth,
            Some((source_for_setup.clone(), view_model_for_setup.clone())),
        );
        item.set_child(Some(&row));
        register_bound_mode_item(&bound_items_for_setup, item, &row);
    });
    let browser_for_bind = Rc::downgrade(&browser);
    let source_for_bind = model.clone();
    let view_model_for_bind = view_model_object.clone();
    let cuts_for_bind = cut_locations.clone();
    let icon_size_for_bind = icon_size.clone();
    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(row) = item.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(name_cell) = row.first_child().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(icon) = name_cell.first_child().and_downcast::<gtk::Image>() else {
            return;
        };
        let Some(name) = icon.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(field) = name.next_sibling().and_downcast::<gtk::Entry>() else {
            return;
        };
        let Some(size) = name_cell.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(kind) = size.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(modified) = kind.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        let source_position = source_position_for_view(
            &source_for_bind,
            Some(&view_model_for_bind),
            item.position(),
        );
        let entry = browser_for_bind.upgrade().and_then(|browser| {
            source_position.and_then(|position| browser.entry_at(depth, position))
        });
        if let Some(entry) = entry {
            name.set_visible(true);
            field.set_visible(false);
            set_mode_cut_style(&row, cuts_for_bind.borrow().contains(&entry.location));
            super::thumbnail::set_thumbnail_or_icon(
                &icon,
                &entry,
                super::browser::entry_icon(&entry),
                icon_size_for_bind.get(),
                icon_size_for_bind.get(),
            );
            name.set_label(&entry.display_name);
            name.set_tooltip_text(None);
            if let Some(tags) = field.next_sibling().and_downcast::<gtk::Box>() {
                super::browser::update_tag_dots(&tags, entry.location.native_path());
            }
            super::browser::bind_entry_size(&size, Some(&entry), "");
            if let Some(trash) = entry.trash_info.as_deref() {
                let compact = compact_trash_origin(&trash.original_path);
                kind.set_label(&compact);
                kind.set_tooltip_text(Some(&trash.original_path));
                if let Some(date) = trash.deletion_date.as_deref() {
                    super::formatting::clear(&modified, &format_trash_deletion_date(date));
                    modified.set_tooltip_text(Some(date));
                } else {
                    super::browser::bind_entry_modified(&modified, Some(&entry), "");
                    modified.set_tooltip_text(None);
                }
            } else {
                kind.set_label(entry_type(&entry));
                kind.set_tooltip_text(None);
                super::browser::bind_entry_modified(&modified, Some(&entry), "");
                modified.set_tooltip_text(None);
            }
        } else {
            row.remove_css_class("cut-item");
            crate::assets::set_primary_icon(&icon, crate::assets::icons::FOLDER);
            name.set_visible(false);
            field.set_visible(true);
            if let Some(tags) = field.next_sibling().and_downcast::<gtk::Box>() {
                tags.set_visible(false);
            }
            super::formatting::clear(&size, "");
            kind.set_label("");
            super::formatting::clear(&modified, "");
        }
    });
    factory.connect_unbind(|_, item| {
        let Some(row) = item
            .downcast_ref::<gtk::ListItem>()
            .and_then(|item| item.child())
        else {
            return;
        };
        if let Some(size) = row
            .first_child()
            .and_then(|name| name.next_sibling())
            .and_downcast::<gtk::Label>()
        {
            super::formatting::clear(&size, "");
        }
        if let Some(modified) = row.last_child().and_downcast::<gtk::Label>() {
            super::formatting::clear(&modified, "");
        }
    });
    let view = gtk::ListView::new(Some(selection.clone()), Some(factory));
    view.add_css_class("explorer-list");
    view.set_enable_rubberband(false);
    view.set_single_click_activate(false);
    let weak_browser = Rc::downgrade(&browser);
    let source_for_activation = model.clone();
    let view_model_for_activation = view_model_object.clone();
    view.connect_activate(move |_, position| {
        if let Some(browser) = weak_browser.upgrade()
            && let Some(position) = source_position_for_view(
                &source_for_activation,
                Some(&view_model_for_activation),
                position,
            )
        {
            browser.activate_in_place(depth, position);
        }
    });
    connect_selection(
        &selection,
        &syncing_selection,
        browser,
        depth,
        model.clone(),
        Some(view_model_object.clone()),
    );
    let scroll = gtk::ScrolledWindow::builder()
        .child(&view)
        .vexpand(true)
        .build();
    content.append(&collection_with_marquee(
        view.upcast_ref(),
        scroll,
        &selection,
        bound_items.clone(),
        "explorer-row",
    ));
    let transition = LoadingTransition::new(&stack, &spinner);
    Pane {
        depth,
        shell,
        model,
        selection,
        filtered_model: Some(view_model_object),
        syncing_selection,
        stack,
        transition,
        loading: Cell::new(true),
        status,
        notice,
        spinner,
        view: view.upcast(),
        bound_items,
        filter_entry: Some(filter_entry),
        filter_button: Some(filter_button),
        new_folder_placeholder: Some(new_folder_placeholder),
        thumbnail_scale: None,
        thumbnail_value: None,
        tiles: None,
    }
}

fn pane_base(
    title: &str,
    class: &str,
    header_leading: Option<gtk::Widget>,
    header_actions: Option<gtk::Widget>,
    scrollable_stack: bool,
) -> (
    gtk::Box,
    gtk::Box,
    gio::ListStore,
    gtk::Stack,
    gtk::Label,
    gtk::Spinner,
    gtk::Label,
) {
    let shell = gtk::Box::new(gtk::Orientation::Vertical, 0);
    shell.add_css_class(class);
    shell.set_hexpand(true);
    shell.set_vexpand(true);
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    header.add_css_class("mode-pane-header");
    let heading = gtk::Label::new(Some(title));
    heading.set_xalign(0.0);
    heading.set_hexpand(true);
    heading.set_ellipsize(gtk::pango::EllipsizeMode::End);
    heading.set_max_width_chars(1);
    let spinner = gtk::Spinner::new();
    spinner.set_visible(false);
    if let Some(leading) = header_leading {
        header.append(&leading);
    }
    header.append(&heading);
    header.append(&spinner);
    if let Some(actions) = header_actions {
        header.append(&actions);
    }
    shell.append(&header);
    let notice = search_notice_label();
    shell.append(&notice);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.set_hexpand(true);
    content.set_vexpand(true);
    let loading = gtk::Box::new(gtk::Orientation::Vertical, 0);
    loading.set_valign(gtk::Align::Center);
    loading.append(&gtk::Label::new(Some("Loading…")));
    let status = gtk::Label::new(Some("This directory is empty"));
    status.add_css_class("status-message");
    status.set_wrap(true);
    let stack = gtk::Stack::builder().hexpand(true).vexpand(true).build();
    stack.add_named(&content, Some("content"));
    stack.add_named(&loading, Some("loading"));
    stack.add_named(&status, Some("status"));
    stack.set_visible_child_name("content");
    if scrollable_stack {
        // Explorer columns have user-resizable fixed widths. Keep their leading edge visible when
        // the window is narrower than their combined width, and scroll the headings and rows as
        // one surface while keeping the pane header pinned to the visible window width.
        let scroll = gtk::ScrolledWindow::builder()
            .child(&stack)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hexpand(true)
            .vexpand(true)
            .build();
        shell.append(&scroll);
    } else {
        shell.append(&stack);
    }

    let model = gio::ListStore::new::<super::browser::entry_row::EntryRowObject>();
    (shell, content, model, stack, status, spinner, notice)
}

pub(super) fn search_notice_label() -> gtk::Label {
    let label = gtk::Label::new(None);
    label.add_css_class("search-coverage-notice");
    label.set_xalign(0.0);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_max_width_chars(1);
    label.set_visible(false);
    label
}

pub(super) fn set_search_notice(label: &gtk::Label, message: Option<&str>) {
    label.set_text(message.unwrap_or_default());
    label.set_tooltip_text(message);
    label.set_visible(message.is_some_and(|message| !message.is_empty()));
}

fn register_bound_mode_item(
    items: &Rc<RefCell<Vec<BoundModeItem>>>,
    item: &gtk::ListItem,
    widget: &impl IsA<gtk::Widget>,
) {
    let weak_item = glib::WeakRef::new();
    weak_item.set(Some(item));
    let weak_widget = glib::WeakRef::new();
    weak_widget.set(Some(widget.upcast_ref()));
    items.borrow_mut().push(BoundModeItem {
        item: weak_item,
        widget: weak_widget,
    });
}

fn collection_with_marquee(
    view: &gtk::Widget,
    scroll: gtk::ScrolledWindow,
    selection: &gtk::MultiSelection,
    bound_items: Rc<RefCell<Vec<BoundModeItem>>>,
    item_class: &'static str,
) -> gtk::Overlay {
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&scroll));
    overlay.set_hexpand(true);
    overlay.set_vexpand(true);
    let marquee_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    marquee_box.add_css_class("file-marquee");
    marquee_box.set_can_target(false);
    marquee_box.set_halign(gtk::Align::Start);
    marquee_box.set_valign(gtk::Align::Start);
    marquee_box.set_visible(false);
    overlay.add_overlay(&marquee_box);

    let active = Rc::new(Cell::new(false));
    let origin = Rc::new(Cell::new((0.0, 0.0)));
    let origin_scroll = Rc::new(Cell::new(scroll.vadjustment().value()));
    let last_offset = Rc::new(Cell::new((0.0, 0.0)));
    let initial = Rc::new(RefCell::new(gtk::Bitset::new_empty()));
    let last_selected = Rc::new(RefCell::new(gtk::Bitset::new_empty()));
    let modifiers = Rc::new(Cell::new((false, false)));
    let fade_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let scroll_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let marquee = gtk::GestureDrag::new();
    marquee.set_button(1);
    marquee.set_propagation_phase(gtk::PropagationPhase::Capture);
    let active_for_begin = active.clone();
    let origin_for_begin = origin.clone();
    let origin_scroll_for_begin = origin_scroll.clone();
    let last_offset_for_begin = last_offset.clone();
    let initial_for_begin = initial.clone();
    let last_selected_for_begin = last_selected.clone();
    let modifiers_for_begin = modifiers.clone();
    let selection_for_begin = selection.clone();
    let marquee_for_begin = marquee_box.clone();
    let fade_for_begin = fade_timer.clone();
    let scroll_for_begin = scroll.downgrade();
    marquee.connect_drag_begin(move |gesture, x, y| {
        let starts_on_item = gesture
            .widget()
            .and_then(|widget| widget.pick(x, y, gtk::PickFlags::DEFAULT))
            .is_some_and(|widget| widget_or_ancestor_has_class(&widget, item_class));
        let force_marquee = gesture
            .current_event_state()
            .contains(gtk::gdk::ModifierType::ALT_MASK);
        let can_start = force_marquee || !starts_on_item;
        active_for_begin.set(can_start);
        if !can_start {
            return;
        }
        if let Some(timer) = fade_for_begin.borrow_mut().take() {
            timer.remove();
        }
        marquee_for_begin.remove_css_class("fading");
        gesture.set_state(gtk::EventSequenceState::Claimed);
        marquee_for_begin.set_visible(true);
        origin_for_begin.set((x, y));
        if let Some(scroll) = scroll_for_begin.upgrade() {
            origin_scroll_for_begin.set(scroll.vadjustment().value());
        }
        last_offset_for_begin.set((0.0, 0.0));
        let snapshot = selection_for_begin.selection().copy();
        last_selected_for_begin.replace(snapshot.copy());
        initial_for_begin.replace(snapshot);
        let state = gesture.current_event_state();
        modifiers_for_begin.set((
            state.contains(gtk::gdk::ModifierType::CONTROL_MASK),
            state.contains(gtk::gdk::ModifierType::SHIFT_MASK),
        ));
    });

    let active_for_update = active.clone();
    let overlay_for_update = overlay.downgrade();
    let marquee_for_update = marquee_box.clone();
    let selection_for_update = selection.clone();
    let items_for_update = bound_items.clone();
    let last_selected_for_update = last_selected;
    let origin_scroll_for_update = origin_scroll;
    let last_offset_for_update = last_offset.clone();
    let scroll_for_update = scroll.downgrade();
    let scroll_timer_for_update = scroll_timer.clone();
    let apply_marquee = Rc::new({
        let active_for_update = active_for_update.clone();
        let origin = origin.clone();
        let initial = initial.clone();
        let modifiers = modifiers.clone();
        let view_weak = view.downgrade();
        move || {
            if !active_for_update.get() {
                return;
            }
            let (Some(view_for_update), Some(overlay_for_update)) =
                (view_weak.upgrade(), overlay_for_update.upgrade())
            else {
                return;
            };
            let (origin_x, origin_y) = origin.get();
            let scroll_delta = scroll_for_update.upgrade().map_or(0.0, |s| {
                s.vadjustment().value() - origin_scroll_for_update.get()
            });
            let (offset_x, offset_y) = last_offset_for_update.get();
            let current_x = origin_x + offset_x;
            let current_y = origin_y + offset_y + scroll_delta;
            let left = origin_x.min(current_x);
            let right = origin_x.max(current_x);
            let top = origin_y.min(current_y);
            let bottom = origin_y.max(current_y);
            if let Some(view_bounds) = view_for_update.compute_bounds(&overlay_for_update) {
                let ox = f64::from(view_bounds.x());
                let oy = f64::from(view_bounds.y());
                let clipped_left = (ox + left).max(0.0);
                let clipped_top = (oy + top).max(0.0);
                let max_w = f64::from(overlay_for_update.width());
                let max_h = f64::from(overlay_for_update.height());
                let clipped_right = if max_w > 0.0 {
                    (ox + right).min(max_w)
                } else {
                    ox + right
                };
                let clipped_bottom = if max_h > 0.0 {
                    (oy + bottom).min(max_h)
                } else {
                    oy + bottom
                };
                marquee_for_update.set_margin_start(clipped_left.round() as i32);
                marquee_for_update.set_margin_top(clipped_top.round() as i32);
                marquee_for_update.set_size_request(
                    (clipped_right - clipped_left).round().max(1.0) as i32,
                    (clipped_bottom - clipped_top).round().max(1.0) as i32,
                );
            }
            let initial = initial.borrow();
            let (control, shift) = modifiers.get();
            let selected = if control || shift {
                initial.copy()
            } else {
                gtk::Bitset::new_empty()
            };
            items_for_update.borrow_mut().retain(|bound| {
                let (Some(item), Some(widget)) = (bound.item.upgrade(), bound.widget.upgrade())
                else {
                    return false;
                };
                let Some(bounds) = widget.compute_bounds(&view_for_update) else {
                    return true;
                };
                let intersects = f64::from(bounds.x()) < right
                    && f64::from(bounds.x() + bounds.width()) > left
                    && f64::from(bounds.y()) < bottom
                    && f64::from(bounds.y() + bounds.height()) > top;
                let position = item.position();
                if intersects && position != gtk::INVALID_LIST_POSITION {
                    if control && initial.contains(position) {
                        selected.remove(position);
                    } else {
                        selected.add(position);
                    }
                }
                true
            });
            if !selected.equals(&last_selected_for_update.borrow()) {
                last_selected_for_update.replace(selected.copy());
                let mask = gtk::Bitset::new_range(0, selection_for_update.n_items());
                selection_for_update.set_selection(&selected, &mask);
            }
        }
    });
    let apply_for_update = apply_marquee.clone();
    let offset_for_drag = last_offset.clone();
    let scroll_for_drag = scroll.downgrade();
    let active_for_timer = active.clone();
    let origin_for_drag = origin;
    marquee.connect_drag_update(move |_, offset_x, offset_y| {
        if !active_for_update.get() {
            return;
        }
        offset_for_drag.set((offset_x, offset_y));
        apply_for_update();

        // Edge auto-scroll while dragging near top or bottom of the ScrolledWindow.
        let Some(scroll_live) = scroll_for_drag.upgrade() else {
            return;
        };
        let (_, origin_y) = origin_for_drag.get();
        let current_y = origin_y + offset_y;
        let height = f64::from(scroll_live.height());
        const EDGE_PX: f64 = 36.0;
        let step = if height > EDGE_PX * 2.0 && current_y < EDGE_PX {
            -(((EDGE_PX - current_y).min(EDGE_PX) / EDGE_PX) * 14.0).max(2.0)
        } else if height > EDGE_PX * 2.0 && current_y > height - EDGE_PX {
            (((current_y - (height - EDGE_PX)).min(EDGE_PX) / EDGE_PX) * 14.0).max(2.0)
        } else {
            0.0
        };
        if step == 0.0 {
            if let Some(timer) = scroll_timer_for_update.borrow_mut().take() {
                timer.remove();
            }
        } else if scroll_timer_for_update.borrow().is_none() {
            let active_tick = active_for_timer.clone();
            let timer_slot = scroll_timer_for_update.clone();
            let scroll_tick = scroll_for_drag.clone();
            let apply_tick = apply_for_update.clone();
            let origin_tick = origin_for_drag.clone();
            let offset_tick = offset_for_drag.clone();
            scroll_timer_for_update.replace(Some(glib::timeout_add_local(
                std::time::Duration::from_millis(16),
                move || {
                    if !active_tick.get() {
                        timer_slot.borrow_mut().take();
                        return glib::ControlFlow::Break;
                    }
                    let Some(scroll_tick) = scroll_tick.upgrade() else {
                        timer_slot.borrow_mut().take();
                        return glib::ControlFlow::Break;
                    };
                    let y = origin_tick.get().1 + offset_tick.get().1;
                    let h = f64::from(scroll_tick.height());
                    let delta = if h > EDGE_PX * 2.0 && y < EDGE_PX {
                        -(((EDGE_PX - y).min(EDGE_PX) / EDGE_PX) * 14.0).max(2.0)
                    } else if h > EDGE_PX * 2.0 && y > h - EDGE_PX {
                        (((y - (h - EDGE_PX)).min(EDGE_PX) / EDGE_PX) * 14.0).max(2.0)
                    } else {
                        timer_slot.borrow_mut().take();
                        return glib::ControlFlow::Break;
                    };
                    let adj = scroll_tick.vadjustment();
                    let next = (adj.value() + delta).clamp(
                        adj.lower(),
                        (adj.upper() - adj.page_size()).max(adj.lower()),
                    );
                    if (next - adj.value()).abs() > 0.1 {
                        adj.set_value(next);
                        apply_tick();
                    }
                    glib::ControlFlow::Continue
                },
            )));
        }
    });
    let active_for_end = active;
    let marquee_for_end = marquee_box;
    marquee.connect_drag_end(move |_, _, _| {
        active_for_end.set(false);
        if let Some(timer) = scroll_timer.borrow_mut().take() {
            timer.remove();
        }
        if let Some(timer) = fade_timer.borrow_mut().take() {
            timer.remove();
        }
        if super::motion::animations_enabled() {
            marquee_for_end.add_css_class("fading");
            let weak_box = marquee_for_end.downgrade();
            let fade_ref = fade_timer.clone();
            fade_timer.replace(Some(glib::timeout_add_local_once(
                std::time::Duration::from_millis(120),
                move || {
                    fade_ref.borrow_mut().take();
                    if let Some(b) = weak_box.upgrade() {
                        b.set_visible(false);
                        b.remove_css_class("fading");
                    }
                },
            )));
        } else {
            marquee_for_end.set_visible(false);
        }
    });
    view.add_controller(marquee);

    let clear = gtk::GestureClick::new();
    clear.set_button(1);
    let press = Rc::new(Cell::new((0.0, 0.0)));
    let press_for_start = press.clone();
    clear.connect_pressed(move |_, _, x, y| press_for_start.set((x, y)));
    let selection_for_clear = selection.clone();
    clear.connect_released(move |gesture, _, x, y| {
        let (start_x, start_y) = press.get();
        if (x - start_x).abs() > 3.0 || (y - start_y).abs() > 3.0 {
            return;
        }
        let target = gesture
            .widget()
            .and_then(|widget| widget.pick(x, y, gtk::PickFlags::DEFAULT));
        if !target.is_some_and(|widget| widget_or_ancestor_has_class(&widget, item_class)) {
            selection_for_clear.unselect_all();
        }
    });
    view.add_controller(clear);
    overlay
}

pub(super) fn descendant_with_class(widget: &gtk::Widget, class: &str) -> Option<gtk::Widget> {
    if widget.has_css_class(class) {
        return Some(widget.clone());
    }
    let mut child = widget.first_child();
    while let Some(widget) = child {
        if let Some(found) = descendant_with_class(&widget, class) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

fn widget_or_ancestor_has_class(widget: &gtk::Widget, class: &str) -> bool {
    let mut current = Some(widget.clone());
    while let Some(widget) = current {
        // A list row is padded around its content. That edge is still the row,
        // so a click there must not count as empty space.
        if widget.has_css_class(class) || widget.css_name() == "row" {
            return true;
        }
        current = widget.parent();
    }
    false
}

fn install_file_hover(
    anchor: &impl IsA<gtk::Widget>,
    item: &gtk::ListItem,
    browser: Weak<Browser>,
    source: gio::ListStore,
    filtered: gio::ListModel,
    depth: usize,
) {
    let hovered_item = item.downgrade();
    super::hover::install(
        anchor,
        item,
        Rc::new({
            move || {
                let item = hovered_item.upgrade()?;
                item.item()?;
                let position = source_position_for_view(&source, Some(&filtered), item.position())?;
                browser.upgrade()?.entry_at(depth, position)
            }
        }),
    );
}

fn install_grid_peek(
    card: &gtk::Box,
    item: &gtk::ListItem,
    state: Option<Weak<super::browser::ViewState>>,
    browser: Weak<Browser>,
    source: gio::ListStore,
    filtered: gio::ListModel,
    depth: usize,
) {
    let Some(state) = state else {
        return;
    };
    let motion = gtk::EventControllerMotion::new();
    let entered_item = item.downgrade();
    let state_for_enter = state.clone();
    motion.connect_enter(move |motion, _, _| {
        let (Some(entered_item), Some(entered_card)) = (entered_item.upgrade(), motion.widget())
        else {
            return;
        };
        let position = entered_item.position();
        if position == gtk::INVALID_LIST_POSITION {
            return;
        }
        let source_position = source_position_for_view(&source, Some(&filtered), position);
        let entry = browser.upgrade().and_then(|browser| {
            source_position.and_then(|position| browser.entry_at(depth, position))
        });
        if let (Some(state), Some(entry)) = (state_for_enter.upgrade(), entry)
            && entry.is_directory()
        {
            state.schedule_peek(depth, entry.location.clone(), entered_card.clone());
        }
    });
    motion.connect_leave(move |_| {
        if let Some(state) = state.upgrade() {
            state.schedule_close_peek();
        }
    });
    card.add_controller(motion);
}

fn install_tile_spring_drop(
    tile: &gtk::ToggleButton,
    browser: &Rc<Browser>,
    destination: Location,
    transfer_handler: TransferHandlerSlot,
) {
    let drop = gtk::DropTarget::new(
        gtk::gdk::FileList::static_type(),
        gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE,
    );
    drop.connect_accept(|_, offered| {
        offered
            .formats()
            .contains_type(gtk::gdk::FileList::static_type())
    });
    let spring_timer = Rc::new(RefCell::new(None::<glib::SourceId>));
    let weak_browser = Rc::downgrade(browser);
    let nav_loc = destination.clone();
    let timer_enter = spring_timer.clone();
    drop.connect_enter(move |target, _, _| {
        if let Some(widget) = target.widget() {
            widget.add_css_class("drop-destination");
            widget.add_css_class("spring-ready");
        }
        let weak_b = weak_browser.clone();
        let nav = nav_loc.clone();
        let timer_handle = timer_enter.clone();
        let source =
            glib::timeout_add_local_once(std::time::Duration::from_millis(750), move || {
                timer_handle.borrow_mut().take();
                if let Some(b) = weak_b.upgrade() {
                    b.navigate(nav);
                }
            });
        if let Some(prev) = timer_enter.borrow_mut().replace(source) {
            prev.remove();
        }
        super::browser::file_drop_action(target)
    });
    drop.connect_motion(|target, _, _| {
        if let Some(widget) = target.widget() {
            widget.add_css_class("drop-destination");
        }
        super::browser::file_drop_action(target)
    });
    let timer_leave = spring_timer.clone();
    drop.connect_leave(move |target| {
        if let Some(timer) = timer_leave.borrow_mut().take() {
            timer.remove();
        }
        if let Some(widget) = target.widget() {
            widget.remove_css_class("drop-destination");
            widget.remove_css_class("spring-ready");
        }
    });
    let drop_dest = destination;
    let timer_drop = spring_timer;
    drop.connect_drop(move |target, value, _, _| {
        if let Some(timer) = timer_drop.borrow_mut().take() {
            timer.remove();
        }
        if let Some(widget) = target.widget() {
            widget.remove_css_class("drop-destination");
            widget.remove_css_class("spring-ready");
        }
        let Some(sources) = super::browser::locations_from_file_list_value(value) else {
            return false;
        };
        if sources.iter().any(|source| source == &drop_dest) {
            return false;
        }
        let Some(handler) = transfer_handler.borrow().clone() else {
            return false;
        };
        handler(
            drop_dest.clone(),
            sources,
            super::browser::file_drop_action(target) == gtk::gdk::DragAction::MOVE,
        );
        true
    });
    tile.add_controller(drop);
}

fn install_mode_directory_drop_target(
    widget: &impl IsA<gtk::Widget>,
    destination: Location,
    transfer_handler: TransferHandlerSlot,
) {
    widget.add_css_class("file-drop-zone");
    let drop = gtk::DropTarget::new(
        gtk::gdk::FileList::static_type(),
        gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE,
    );
    drop.connect_enter(|target, _, _| super::browser::file_drop_action(target));
    drop.connect_motion(|target, _, _| super::browser::file_drop_action(target));
    drop.connect_drop(move |target, value, _, _| {
        let Some(sources) = super::browser::locations_from_file_list_value(value) else {
            return false;
        };
        let Some(handler) = transfer_handler.borrow().clone() else {
            return false;
        };
        handler(
            destination.clone(),
            sources,
            super::browser::file_drop_action(target) == gtk::gdk::DragAction::MOVE,
        );
        true
    });
    widget.add_controller(drop);
}

fn install_explorer_drag_drop(
    row: &gtk::Box,
    item: &gtk::ListItem,
    browser: Weak<Browser>,
    transfer_handler: TransferHandlerSlot,
    depth: usize,
    position_map: Option<(gio::ListStore, gio::ListModel)>,
) {
    let drag = gtk::DragSource::builder()
        .actions(gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE)
        .build();
    drag.set_propagation_phase(gtk::PropagationPhase::Capture);
    let dragged_item = item.downgrade();
    let browser_for_drag = browser.clone();
    let map_for_drag = position_map.clone();
    drag.connect_prepare(move |source, x, y| {
        let dragged_item = dragged_item.upgrade()?;
        let browser = browser_for_drag.upgrade()?;
        let position = dragged_item.position();
        if position == gtk::INVALID_LIST_POSITION {
            return None;
        }
        let position = map_for_drag
            .as_ref()
            .map_or(Some(position as usize), |(source, filtered)| {
                source_position_for_view(source, Some(filtered), position)
            })?;
        let entry = browser.entry_at(depth, position)?;
        let selected = browser.selected_entries();
        let entries = if selected
            .iter()
            .any(|selected| selected.location == entry.location)
        {
            selected
        } else {
            vec![entry.clone()]
        };
        let paintable = gtk::WidgetPaintable::new(source.widget().as_ref());
        source.set_icon(Some(&paintable), x.round() as i32, y.round() as i32);
        super::browser::file_drag_content(&entries)
    });
    drag.connect_drag_begin(|source, _| {
        if let Some(row) = source.widget() {
            row.add_css_class("dragging");
            row.set_cursor_from_name(Some("grabbing"));
        }
    });
    drag.connect_drag_end(|source, _, _| {
        if let Some(row) = source.widget() {
            row.remove_css_class("dragging");
            row.set_cursor_from_name(Some("pointer"));
        }
    });
    row.add_controller(drag);

    let drop = gtk::DropTarget::new(
        gtk::gdk::FileList::static_type(),
        gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE,
    );
    let spring_timer = Rc::new(RefCell::new(None::<glib::SourceId>));
    let spring_item = item.downgrade();
    let browser_for_spring = browser.clone();
    let map_for_spring = position_map.clone();
    let timer_enter = spring_timer.clone();
    drop.connect_enter(move |target, _, _| {
        if let Some(row) = target.widget() {
            row.add_css_class("drop-destination");
        }
        if let Some(accepted_item) = spring_item.upgrade()
            && let Some(browser) = browser_for_spring.upgrade()
        {
            let position = accepted_item.position();
            let position = map_for_spring.as_ref().map_or(
                (position != gtk::INVALID_LIST_POSITION).then_some(position as usize),
                |(source, filtered)| source_position_for_view(source, Some(filtered), position),
            );
            if let Some(entry) = position
                .and_then(|pos| browser.entry_at(depth, pos))
                .filter(|e| e.is_directory())
            {
                if let Some(row) = target.widget() {
                    row.add_css_class("spring-ready");
                }
                let weak_b = Rc::downgrade(&browser);
                let nav_loc = entry.location.clone();
                let timer_handle = timer_enter.clone();
                let source = glib::timeout_add_local_once(
                    std::time::Duration::from_millis(750),
                    move || {
                        timer_handle.borrow_mut().take();
                        if let Some(b) = weak_b.upgrade() {
                            b.navigate(nav_loc);
                        }
                    },
                );
                if let Some(prev) = timer_enter.borrow_mut().replace(source) {
                    prev.remove();
                }
            }
        }
        super::browser::file_drop_action(target)
    });
    drop.connect_motion(|target, _, _| {
        if let Some(row) = target.widget() {
            row.add_css_class("drop-destination");
        }
        super::browser::file_drop_action(target)
    });
    let timer_leave = spring_timer.clone();
    drop.connect_leave(move |target| {
        if let Some(timer) = timer_leave.borrow_mut().take() {
            timer.remove();
        }
        if let Some(row) = target.widget() {
            row.remove_css_class("drop-destination");
            row.remove_css_class("spring-ready");
        }
    });
    let accepted_item = item.downgrade();
    let browser_for_accept = browser.clone();
    let map_for_accept = position_map.clone();
    drop.connect_accept(move |_, offered| {
        let Some(accepted_item) = accepted_item.upgrade() else {
            return false;
        };
        let Some(browser) = browser_for_accept.upgrade() else {
            return false;
        };
        let position = accepted_item.position();
        let position = map_for_accept.as_ref().map_or(
            (position != gtk::INVALID_LIST_POSITION).then_some(position as usize),
            |(source, filtered)| source_position_for_view(source, Some(filtered), position),
        );
        position.is_some()
            && browser
                .entry_at(depth, position.unwrap_or_default())
                .is_some_and(|entry| entry.is_directory())
            && offered
                .formats()
                .contains_type(gtk::gdk::FileList::static_type())
    });
    let dropped_item = item.downgrade();
    let browser_for_drop = browser;
    let map_for_drop = position_map;
    let timer_drop = spring_timer.clone();
    drop.connect_drop(move |target, value, _, _| {
        if let Some(timer) = timer_drop.borrow_mut().take() {
            timer.remove();
        }
        if let Some(row) = target.widget() {
            row.remove_css_class("drop-destination");
            row.remove_css_class("spring-ready");
        }
        let Some(dropped_item) = dropped_item.upgrade() else {
            return false;
        };
        let Some(browser) = browser_for_drop.upgrade() else {
            return false;
        };
        let position = dropped_item.position();
        let position = map_for_drop.as_ref().map_or(
            (position != gtk::INVALID_LIST_POSITION).then_some(position as usize),
            |(source, filtered)| source_position_for_view(source, Some(filtered), position),
        );
        let Some(destination) = position
            .and_then(|position| browser.entry_at(depth, position))
            .filter(FileEntry::is_directory)
            .map(|entry| entry.location.clone())
        else {
            return false;
        };
        let Some(sources) = super::browser::locations_from_file_list_value(value) else {
            return false;
        };
        let Some(handler) = transfer_handler.borrow().clone() else {
            return false;
        };
        handler(
            destination,
            sources,
            super::browser::file_drop_action(target) == gtk::gdk::DragAction::MOVE,
        );
        true
    });
    row.add_controller(drop);
}

fn install_modified_selection_click(
    widget: &impl IsA<gtk::Widget>,
    item: &gtk::ListItem,
    selection: gtk::MultiSelection,
    anchor: Rc<Cell<Option<u32>>>,
) {
    let click = gtk::GestureClick::new();
    click.set_button(1);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let item = item.downgrade();
    click.connect_pressed(move |gesture, _, _, _| {
        let Some(item) = item.upgrade() else {
            return;
        };
        let position = item.position();
        if position == gtk::INVALID_LIST_POSITION {
            return;
        }
        let modifiers = gesture.current_event_state();
        let control = modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK);
        let shift = modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK);
        if shift {
            let anchor = anchor.get().unwrap_or(position);
            let start = anchor.min(position);
            let count = anchor.max(position).saturating_sub(start) + 1;
            selection.select_range(start, count, true);
        } else if control {
            anchor.set(Some(position));
            if selection.is_selected(position) {
                selection.unselect_item(position);
            } else {
                selection.select_item(position, false);
            }
        } else {
            anchor.set(Some(position));
            return;
        }
        gesture.set_state(gtk::EventSequenceState::Claimed);
    });
    widget.add_controller(click);
}

fn source_position_for_view(
    source: &gio::ListStore,
    filtered: Option<&gio::ListModel>,
    position: u32,
) -> Option<usize> {
    let position = match filtered {
        Some(filtered) => positions::translate(filtered, source, position)?,
        None => position,
    };
    Some(position as usize)
}

fn source_positions_for_view(
    source: &gio::ListStore,
    filtered: Option<&gio::ListModel>,
    positions: impl IntoIterator<Item = u32>,
) -> Vec<u32> {
    match filtered {
        Some(filtered) => positions::translate_all(filtered, source, positions),
        None => positions.into_iter().collect(),
    }
}

fn view_position_for_source(
    source: &gio::ListStore,
    filtered: Option<&gio::ListModel>,
    position: usize,
) -> Option<u32> {
    let position = u32::try_from(position).ok()?;
    match filtered {
        Some(filtered) => positions::translate(source, filtered, position),
        None => Some(position),
    }
}

fn install_preview_click(
    widget: &impl IsA<gtk::Widget>,
    item: &gtk::ListItem,
    browser: Weak<Browser>,
    enabled: Rc<Cell<bool>>,
    depth: usize,
    position_map: Option<(gio::ListStore, gio::ListModel)>,
) {
    let click = gtk::GestureClick::new();
    click.set_button(1);
    let item = item.downgrade();
    click.connect_released(move |gesture, press_count, _, _| {
        let Some(item) = item.upgrade() else {
            return;
        };
        if press_count != 1 || !enabled.get() {
            return;
        }
        let modifiers = gesture.current_event_state();
        if modifiers
            .intersects(gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::SHIFT_MASK)
        {
            return;
        }
        let position = item.position();
        if position == gtk::INVALID_LIST_POSITION {
            return;
        }
        let source_position = position_map
            .as_ref()
            .map_or(Some(position as usize), |(source, filtered)| {
                source_position_for_view(source, Some(filtered), position)
            });
        let Some(browser) = browser.upgrade() else {
            return;
        };
        let Some(position) = source_position else {
            return;
        };
        let Some(entry) = browser.entry_at(depth, position) else {
            return;
        };
        if !entry.is_directory() && super::browser::entry_supports_quick_preview(&entry) {
            browser.preview(depth, position);
        }
    });
    widget.add_controller(click);
}

fn connect_selection(
    selection: &gtk::MultiSelection,
    syncing: &Rc<Cell<bool>>,
    browser: Rc<Browser>,
    depth: usize,
    source: gio::ListStore,
    filtered: Option<gio::ListModel>,
) {
    let syncing = syncing.clone();
    let browser = Rc::downgrade(&browser);
    selection.connect_selection_changed(move |selection, _, _| {
        if syncing.get() {
            return;
        }
        let selected = bitset_positions(&selection.selection())
            .into_iter()
            .map(|p| p as u32);
        let positions = source_positions_for_view(&source, filtered.as_ref(), selected)
            .into_iter()
            .map(|position| position as usize)
            .collect::<Vec<_>>();
        let focused = positions.last().copied();
        if let Some(browser) = browser.upgrade() {
            browser.set_selection(depth, &positions, focused);
        }
    });
}

fn set_selections(pane: &Pane, positions: &[usize]) {
    pane.syncing_selection.set(true);
    let wanted = positions.iter().map(|position| *position as u32);
    let rows = match &pane.filtered_model {
        Some(filtered) => positions::translate_all(&pane.model, filtered, wanted),
        None => wanted.collect(),
    };
    positions::replace_selection(&pane.selection, &rows);
    pane.syncing_selection.set(false);
}

fn set_mode_cut_style(widget: &impl IsA<gtk::Widget>, cut: bool) {
    if cut {
        widget.add_css_class("cut");
    } else {
        widget.remove_css_class("cut");
    }
}

fn refresh_cut_pane(pane: &Pane, browser: &Browser, cuts: &[Location]) {
    pane.bound_items.borrow_mut().retain(|bound| {
        let (Some(item), Some(widget)) = (bound.item.upgrade(), bound.widget.upgrade()) else {
            return false;
        };
        let source =
            source_position_for_view(&pane.model, pane.filtered_model.as_ref(), item.position());
        let cut = source
            .and_then(|position| browser.entry_at(pane.depth, position))
            .is_some_and(|entry| cuts.contains(&entry.location));
        set_mode_cut_style(&widget, cut);
        true
    });
}

fn replace_entries(pane: &Pane, entries: &[FileEntry]) {
    let values: Vec<_> = entries
        .iter()
        .map(super::browser::entry_row::EntryRowObject::from_entry)
        .collect();
    let syncing = pane.syncing_selection.replace(true);
    pane.model.splice(0, pane.model.n_items(), &values);
    pane.syncing_selection.set(syncing);
    show_count(pane);
}

fn show_count(pane: &Pane) {
    if pane.model.n_items() == 0 {
        if pane.loading.get() {
            return;
        }
        pane.status.remove_css_class("error");
        pane.status.set_label("This directory is empty");
        pane.transition.show("status");
    } else {
        pane.transition.show("content");
    }
}

fn show_load_error(pane: &Pane, message: &str) {
    pane.loading.set(false);
    pane.status
        .set_label(&format!("Unable to read this directory\n{message}"));
    pane.status.add_css_class("error");
    pane.transition.show("status");
}

fn apply_snapshot(pane: &Pane, snapshot: &BrowserColumnSnapshot, error: Option<&str>) {
    set_search_notice(&pane.notice, snapshot.notice.as_deref());
    pane.loading.set(snapshot.loading);
    replace_entries(pane, &snapshot.entries);
    set_selections(pane, &snapshot.selected_positions);
    if let Some(message) = error {
        show_load_error(pane, message);
    }
}

fn clear_box(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn explorer_metadata_label() -> gtk::Label {
    let label = gtk::Label::new(None);
    label.add_css_class("explorer-metadata-cell");
    label.set_xalign(0.0);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label
}

fn compact_trash_origin(path: &str) -> String {
    let parent = std::path::Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned());
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && let Some(rest) = parent.strip_prefix(&home)
    {
        if rest.is_empty() {
            "~".to_owned()
        } else {
            format!("~{rest}")
        }
    } else {
        parent
    }
}

fn format_trash_deletion_date(raw: &str) -> String {
    // GVfs trash::deletion-date is ISO-8601, e.g. "2026-12-30T09:15:22".
    if let Some((date, time)) = raw.split_once('T') {
        let short_time = time.get(..5).unwrap_or(time);
        format!("{date} {short_time}")
    } else {
        raw.to_owned()
    }
}

fn entry_type(entry: &FileEntry) -> &'static str {
    super::browser::entry_type_label(entry)
}

fn bitset_positions(bitset: &gtk::Bitset) -> Vec<usize> {
    let Some((iterator, first)) = gtk::BitsetIter::init_first(bitset) else {
        return Vec::new();
    };
    std::iter::once(first)
        .chain(iterator)
        .map(|position| position as usize)
        .collect()
}

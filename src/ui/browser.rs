// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    cell::{Cell, RefCell},
    future::Future,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    pin::Pin,
    process::Command,
    rc::Rc,
    time::{Duration, Instant},
};

use gtk::{gio, glib, prelude::*};

use crate::{
    app::{Browser, BrowserEvent},
    model::{EntryKind, FileEntry, Location, SortDirection, SortKey, Trail, TrailId},
    services::{
        CustomAction, FileSource, FormatFamily, OperationProvider, classify_by_mime,
        classify_by_name, load_custom_actions, validate_basename,
    },
};

use super::{
    blur::BlurBin,
    browser_modes::{BrowserDensity, BrowserMode, ModeViews},
    formatting::{self, Value},
    motion::{animations_enabled, emphasized_deceleration},
    positions,
};

const COLUMN_WIDTH: i32 = 300;
const COLUMN_OFFSET: i32 = 24;
const COLUMN_TRANSITION: Duration = Duration::from_millis(220);

#[cfg(test)]
mod app_chooser;
mod conflicts;
pub(super) mod loading;
mod preview_menu;
mod retained;

use loading::LoadingTransition;

#[derive(Clone)]
struct LoadPresentation {
    stack: gtk::Stack,
    transition: LoadingTransition,
    skeleton: gtk::Box,
    feedback: gtk::Box,
    message: gtk::Label,
    retry: Option<gtk::Button>,
}

struct BoundRow {
    item: glib::WeakRef<gtk::ListItem>,
    row: glib::WeakRef<gtk::Box>,
}

#[derive(Clone)]
struct ColumnView {
    shell: gtk::Box,
    animation_generation: Rc<Cell<u64>>,
    presentation: LoadPresentation,
    model: gio::ListStore,
    filtered_model: gtk::FilterListModel,
    filter_entry: gtk::Entry,
    filter_button: gtk::ToggleButton,
    selection: gtk::MultiSelection,
    syncing_selection: Rc<Cell<bool>>,
    list: gtk::ListView,
    marquee: gtk::Box,
    bound_rows: Rc<RefCell<Vec<BoundRow>>>,
    entry_count: Rc<Cell<usize>>,
    spinner: gtk::Spinner,
    notice: gtk::Label,
    new_folder_row: gtk::Box,
    new_folder_entry: gtk::Entry,
}

struct ActiveRename {
    entry: FileEntry,
    field: gtk::Entry,
    label: gtk::Label,
    spacer: gtk::Box,
}

struct ActiveNewFolder {
    location: Location,
    row: gtk::Box,
    field: gtk::Entry,
}

struct DeleteProgressView {
    layer: gtk::Box,
    overlay: gtk::Overlay,
    blurred_root: Option<BlurBin>,
    progress: gtk::ProgressBar,
    status: gtk::Label,
    telemetry: Option<gtk::Label>,
    eta: Option<gtk::Label>,
    last_sample: RefCell<(Instant, u64)>,
    smoothed_speed: Cell<f64>,
    bytes_transferred: Cell<u64>,
    bytes_copied: Cell<u64>,
    total_bytes: Cell<Option<u64>>,
}

#[derive(Clone)]
struct PeekView {
    revealer: gtk::Revealer,
    location: Location,
    anchor: glib::WeakRef<gtk::Widget>,
    presentation: LoadPresentation,
    model: gio::ListStore,
    entry_count: Rc<Cell<usize>>,
    spinner: gtk::Spinner,
}

impl LoadPresentation {
    fn new(
        content: &impl IsA<gtk::Widget>,
        retry: Option<gtk::Button>,
        spinner: &gtk::Spinner,
    ) -> Self {
        let skeleton = gtk::Box::new(gtk::Orientation::Vertical, 9);
        skeleton.add_css_class("loading-skeleton");
        for width in [168, 124, 192, 148, 176, 112] {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            row.add_css_class("skeleton-row");
            row.set_size_request(width, 10);
            row.set_halign(gtk::Align::Start);
            skeleton.append(&row);
        }

        let feedback = gtk::Box::new(gtk::Orientation::Vertical, 8);
        feedback.add_css_class("directory-feedback");
        feedback.set_halign(gtk::Align::Center);
        feedback.set_valign(gtk::Align::Center);
        let message = gtk::Label::new(None);
        message.add_css_class("status-message");
        message.set_justify(gtk::Justification::Center);
        message.set_wrap(true);
        feedback.append(&message);
        if let Some(button) = retry.as_ref() {
            button.set_halign(gtk::Align::Center);
            feedback.append(button);
        }

        let stack = gtk::Stack::builder().hexpand(true).vexpand(true).build();
        stack.add_named(content, Some("content"));
        stack.add_named(&skeleton, Some("loading"));
        stack.add_named(&feedback, Some("feedback"));
        let transition = LoadingTransition::new(&stack, spinner);

        Self {
            stack,
            transition,
            skeleton,
            feedback,
            message,
            retry,
        }
    }

    fn show_loading(&self) {
        self.skeleton.set_visible(true);
        self.feedback.set_visible(true);
        if let Some(retry) = self.retry.as_ref() {
            retry.set_visible(false);
        }
        self.transition.begin();
    }

    fn show_content(&self) {
        self.transition.show("content");
    }

    fn show_empty(&self) {
        self.message.set_text("This directory is empty");
        self.message.remove_css_class("error");
        if let Some(retry) = self.retry.as_ref() {
            retry.set_visible(false);
        }
        self.transition.show("feedback");
    }

    fn show_error(&self, message: &str) {
        self.message.set_text(message);
        self.message.add_css_class("error");
        if let Some(retry) = self.retry.as_ref() {
            retry.set_visible(true);
        }
        self.transition.show("feedback");
    }
}

#[derive(Clone, Copy)]
pub struct PeekBehavior {
    pub open_delay: Duration,
    pub close_delay: Duration,
    pub fade_duration: Duration,
    pub item_limit: usize,
}

impl Default for PeekBehavior {
    fn default() -> Self {
        Self {
            open_delay: Duration::from_millis(250),
            close_delay: Duration::from_millis(80),
            fade_duration: Duration::from_millis(100),
            item_limit: 8,
        }
    }
}

type PinHandler = Rc<dyn Fn(Location, String)>;
type OpenHandler = Rc<dyn Fn(Location) -> bool>;
type DensityChangeHandler = Rc<dyn Fn(&str)>;

pub(super) struct ViewState {
    open_handler: RefCell<Option<OpenHandler>>,
    overlay: gtk::Overlay,
    location_stack: gtk::Stack,
    breadcrumbs: gtk::Box,
    location_entry: gtk::Entry,
    location_error: gtk::Label,
    columns_widget: RefCell<gtk::Box>,
    scroller: RefCell<gtk::ScrolledWindow>,
    presentations: gtk::Stack,
    mode_views: RefCell<ModeViews>,
    columns: RefCell<Vec<ColumnView>>,
    hovered_column: Cell<Option<usize>>,
    cut_locations: RefCell<Vec<Location>>,
    cut_clipboard: RefCell<Option<gtk::gdk::ContentProvider>>,
    cut_generation: Cell<u64>,
    pending_cut_generation: Cell<Option<u64>>,
    transfer_cut_generation: Cell<Option<u64>>,
    clipboard_indicator: gtk::Button,
    clipboard_popover: gtk::Popover,
    indicated_clipboard: RefCell<Option<gtk::gdk::ContentProvider>>,
    clipboard_list: gtk::Box,
    horizontal_scroll_generation: Rc<Cell<u64>>,
    peek: RefCell<Option<PeekView>>,
    pending_peek: RefCell<Option<glib::SourceId>>,
    pending_close: RefCell<Option<glib::SourceId>>,
    peek_anchor: RefCell<Option<gtk::Widget>>,
    peek_behavior: PeekBehavior,
    peek_enabled: Cell<bool>,
    single_click_previews: Cell<bool>,
    active_rename: RefCell<Option<ActiveRename>>,
    active_new_folder: RefCell<Option<ActiveNewFolder>>,
    delete_progress: RefCell<Option<DeleteProgressView>>,
    transfer_conflict: RefCell<Option<conflicts::ConflictView>>,
    pin_handler: RefCell<Option<PinHandler>>,
    browser: Rc<Browser>,
    retained_tabs: RefCell<Vec<(TrailId, retained::Presentation)>>,
    pending_tab_view: Cell<Option<(BrowserMode, BrowserDensity)>>,
    active_context_menu: RefCell<Option<Rc<dyn Fn() -> bool>>>,
    density_change_handler: RefCell<Option<DensityChangeHandler>>,
    list_icon_size: Rc<Cell<i32>>,
    type_jump_buffer: Rc<RefCell<String>>,
    type_jump_timer: Rc<RefCell<Option<glib::SourceId>>>,
}

#[derive(Clone)]
pub struct BrowserView {
    state: Rc<ViewState>,
}

#[derive(Clone)]
pub(super) struct WeakBrowserView(std::rc::Weak<ViewState>);

impl WeakBrowserView {
    pub(super) fn upgrade(&self) -> Option<BrowserView> {
        self.0.upgrade().map(|state| BrowserView { state })
    }
}

impl BrowserView {
    pub(super) fn downgrade(&self) -> WeakBrowserView {
        WeakBrowserView(Rc::downgrade(&self.state))
    }

    pub fn new(source: Rc<dyn FileSource>, peek_behavior: PeekBehavior) -> Self {
        let columns_widget = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        columns_widget.add_css_class("columns");
        columns_widget.set_halign(gtk::Align::Fill);
        columns_widget.set_hexpand(true);
        columns_widget.set_vexpand(true);

        let scroller = gtk::ScrolledWindow::builder()
            .child(&columns_widget)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hexpand(true)
            .vexpand(true)
            .build();
        let overlay = gtk::Overlay::new();
        overlay.add_css_class("density-compact");

        let location_entry = gtk::Entry::builder()
            .hexpand(true)
            .width_chars(48)
            .placeholder_text("Enter an absolute path")
            .tooltip_text("Location (Ctrl+L)")
            .build();
        location_entry.add_css_class("location-entry");
        let location_error = gtk::Label::new(None);
        location_error.add_css_class("location-error");
        location_error.set_visible(false);
        location_error.set_xalign(0.0);
        let confirm_location = gtk::Button::builder()
            .tooltip_text("Navigate (Enter)")
            .build();
        confirm_location.set_child(Some(&crate::assets::primary_icon(
            crate::assets::icons::CHECK,
            16,
        )));
        confirm_location.add_css_class("location-action");
        let cancel_location = gtk::Button::builder()
            .tooltip_text("Cancel (Escape)")
            .build();
        cancel_location.set_child(Some(&crate::assets::primary_icon(
            crate::assets::icons::X,
            16,
        )));
        cancel_location.add_css_class("location-action");
        let entry_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        entry_row.append(&location_entry);
        entry_row.append(&confirm_location);
        entry_row.append(&cancel_location);
        let entry_control = gtk::Box::new(gtk::Orientation::Vertical, 0);
        entry_control.append(&entry_row);
        entry_control.append(&location_error);

        let breadcrumbs = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        breadcrumbs.add_css_class("breadcrumbs");
        let breadcrumb_scroller = gtk::ScrolledWindow::builder()
            .child(&breadcrumbs)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hexpand(true)
            .build();
        // A path too long for the bar shows its end: the folder you are in.
        breadcrumb_scroller
            .hadjustment()
            .connect_changed(|adjustment| {
                let adjustment = adjustment.clone();
                glib::idle_add_local_once(move || {
                    adjustment.set_value(adjustment.upper() - adjustment.page_size());
                });
            });
        let location_stack = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .transition_type(gtk::StackTransitionType::Crossfade)
            .transition_duration(100)
            .build();
        location_stack.add_named(&breadcrumb_scroller, Some("breadcrumbs"));
        location_stack.add_named(&entry_control, Some("entry"));
        location_stack.set_visible_child_name("breadcrumbs");
        location_stack.add_css_class("location-control");
        location_stack.set_hexpand(true);
        location_stack.set_valign(gtk::Align::Center);

        let browser = Browser::new(source);
        browser.set_preferences(crate::model::ViewPreferences {
            show_hidden: super::theme::ThemeManager::shared().show_hidden_default(),
            ..crate::model::ViewPreferences::default()
        });
        let mode_views = ModeViews::new(&scroller, browser.clone());
        let list_icon_size = mode_views.list_icon_size();
        let presentations = gtk::Stack::builder()
            .hexpand(true)
            .vexpand(true)
            .hhomogeneous(false)
            .vhomogeneous(false)
            .build();
        presentations.add_child(&mode_views.widget());
        overlay.set_child(Some(&presentations));
        let clipboard_indicator = gtk::Button::new();
        clipboard_indicator.add_css_class("clipboard-indicator");
        clipboard_indicator.set_halign(gtk::Align::Start);
        clipboard_indicator.set_valign(gtk::Align::End);
        clipboard_indicator.set_margin_start(8);
        clipboard_indicator.set_margin_bottom(6);
        clipboard_indicator.set_visible(false);
        overlay.add_overlay(&clipboard_indicator);
        let clipboard_list = gtk::Box::new(gtk::Orientation::Vertical, 3);
        clipboard_list.add_css_class("clipboard-list");
        let clipboard_scroll = gtk::ScrolledWindow::builder()
            .child(&clipboard_list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .max_content_height(280)
            .propagate_natural_height(true)
            .build();
        let clipboard_popover = gtk::Popover::builder()
            .child(&clipboard_scroll)
            .autohide(true)
            .has_arrow(false)
            .build();
        clipboard_popover.add_css_class("clipboard-popover");
        clipboard_popover.set_parent(&clipboard_indicator);
        let destroyed_clipboard_popover = clipboard_popover.downgrade();
        clipboard_indicator.connect_destroy(move |_| {
            if let Some(popover) = destroyed_clipboard_popover.upgrade() {
                popover.unparent();
            }
        });
        let shown_clipboard = clipboard_popover.downgrade();
        clipboard_indicator.connect_clicked(move |_| {
            if let Some(popover) = shown_clipboard.upgrade() {
                if popover.is_visible() {
                    popover.popdown();
                } else {
                    popover.popup();
                }
            }
        });
        let state = Rc::new(ViewState {
            open_handler: RefCell::new(None),
            overlay,
            location_stack,
            breadcrumbs,
            location_entry,
            location_error,
            columns_widget: RefCell::new(columns_widget),
            scroller: RefCell::new(scroller),
            presentations,
            mode_views: RefCell::new(mode_views),
            columns: RefCell::new(Vec::new()),
            hovered_column: Cell::new(None),
            cut_locations: RefCell::new(Vec::new()),
            cut_clipboard: RefCell::new(None),
            cut_generation: Cell::new(0),
            pending_cut_generation: Cell::new(None),
            transfer_cut_generation: Cell::new(None),
            clipboard_indicator,
            clipboard_popover,
            indicated_clipboard: RefCell::new(None),
            clipboard_list,
            horizontal_scroll_generation: Rc::new(Cell::new(0)),
            peek: RefCell::new(None),
            pending_peek: RefCell::new(None),
            pending_close: RefCell::new(None),
            peek_anchor: RefCell::new(None),
            peek_behavior,
            peek_enabled: Cell::new(true),
            single_click_previews: Cell::new(true),
            active_rename: RefCell::new(None),
            active_new_folder: RefCell::new(None),
            delete_progress: RefCell::new(None),
            transfer_conflict: RefCell::new(None),
            pin_handler: RefCell::new(None),
            browser,
            retained_tabs: RefCell::new(Vec::new()),
            pending_tab_view: Cell::new(None),
            active_context_menu: RefCell::new(None),
            density_change_handler: RefCell::new(None),
            list_icon_size,
            type_jump_buffer: Rc::new(RefCell::new(String::new())),
            type_jump_timer: Rc::new(RefCell::new(None)),
        });

        if let Some(display) = gtk::gdk::Display::default() {
            let clipboard = display.clipboard();
            let weak_state = Rc::downgrade(&state);
            let changed = clipboard.connect_changed(move |clipboard| {
                if let Some(state) = weak_state.upgrade()
                    && state.indicated_clipboard.borrow().is_some()
                    && clipboard.content() != *state.indicated_clipboard.borrow()
                {
                    state.indicated_clipboard.borrow_mut().take();
                    state.clipboard_indicator.set_visible(false);
                    state.clipboard_popover.popdown();
                }
            });
            let changed = RefCell::new(Some(changed));
            state.overlay.connect_destroy(move |_| {
                if let Some(changed) = changed.borrow_mut().take() {
                    clipboard.disconnect(changed);
                }
            });
        }

        let weak_state = Rc::downgrade(&state);
        state.mode_views.borrow().set_transfer_handler(Rc::new(
            move |destination, sources, move_sources| {
                if let Some(state) = weak_state.upgrade() {
                    state.start_transfer(destination, sources, move_sources);
                }
            },
        ));
        state
            .mode_views
            .borrow()
            .set_context_state(Rc::downgrade(&state));

        // The observer owns the view state while its window is alive. The window clears
        // the observer on destruction to break this deliberate lifecycle cycle.
        let observer_state = state.clone();
        state
            .browser
            .observe(move |event| observer_state.handle(event));

        let scroll_input =
            gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        scroll_input.set_propagation_phase(gtk::PropagationPhase::Capture);
        let scroll_state = Rc::downgrade(&state);
        let scroll_accumulator = Rc::new(Cell::new(0.0_f64));
        scroll_input.connect_scroll(move |controller, _dx, dy| {
            let Some(state) = scroll_state.upgrade() else {
                return glib::Propagation::Proceed;
            };
            state
                .horizontal_scroll_generation
                .set(state.horizontal_scroll_generation.get().wrapping_add(1));
            // Ctrl+scroll resizes icons instead of scrolling, Finder-style.
            // Smooth trackpad deltas accumulate until they make a whole step.
            if controller
                .current_event_state()
                .contains(gtk::gdk::ModifierType::CONTROL_MASK)
                && dy != 0.0
            {
                let accumulated = scroll_accumulator.get() - dy;
                let steps = accumulated.trunc() as i32;
                scroll_accumulator.set(accumulated - f64::from(steps));
                if steps != 0 {
                    state.zoom_icons(steps);
                }
                return glib::Propagation::Stop;
            }
            scroll_accumulator.set(0.0);
            glib::Propagation::Proceed
        });
        state.overlay.add_controller(scroll_input);

        let zoom_keys = gtk::EventControllerKey::new();
        zoom_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let zoom_state = Rc::downgrade(&state);
        zoom_keys.connect_key_pressed(move |controller, key, _, modifiers| {
            if !modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                || modifiers.intersects(
                    gtk::gdk::ModifierType::ALT_MASK | gtk::gdk::ModifierType::SUPER_MASK,
                )
            {
                return glib::Propagation::Proceed;
            }
            if controller
                .widget()
                .and_then(|widget| widget.root())
                .and_then(|root| root.focus())
                .is_some_and(|focus| focus.is::<gtk::Editable>() || focus.is::<gtk::TextView>())
            {
                return glib::Propagation::Proceed;
            }
            let Some(state) = zoom_state.upgrade() else {
                return glib::Propagation::Proceed;
            };
            match key {
                gtk::gdk::Key::plus | gtk::gdk::Key::equal | gtk::gdk::Key::KP_Add => {
                    state.zoom_icons(1);
                }
                gtk::gdk::Key::minus | gtk::gdk::Key::underscore | gtk::gdk::Key::KP_Subtract => {
                    state.zoom_icons(-1);
                }
                gtk::gdk::Key::_0 | gtk::gdk::Key::KP_0 => {
                    state.reset_icon_zoom();
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        state.overlay.add_controller(zoom_keys);

        let weak_state = Rc::downgrade(&state);
        state.location_entry.connect_activate(move |_| {
            if let Some(state) = weak_state.upgrade() {
                state.submit_location();
            }
        });
        let weak_state = Rc::downgrade(&state);
        confirm_location.connect_clicked(move |_| {
            if let Some(state) = weak_state.upgrade() {
                state.submit_location();
            }
        });
        let weak_state = Rc::downgrade(&state);
        cancel_location.connect_clicked(move |_| {
            if let Some(state) = weak_state.upgrade() {
                state.cancel_location_edit();
            }
        });
        breadcrumb_scroller.set_cursor_from_name(Some("text"));
        let edit_location = gtk::GestureClick::new();
        let weak_state = Rc::downgrade(&state);
        edit_location.connect_released(move |gesture, _, x, y| {
            let clicked_button = gesture
                .widget()
                .and_then(|widget| widget.pick(x, y, gtk::PickFlags::DEFAULT))
                .is_some_and(is_breadcrumb_target);
            if !clicked_button && let Some(state) = weak_state.upgrade() {
                state.begin_location_edit();
            }
        });
        breadcrumb_scroller.add_controller(edit_location);

        Self { state }
    }

    pub fn widget(&self) -> gtk::Widget {
        self.state.overlay.clone().upcast()
    }

    pub fn navigate(&self, path: impl AsRef<Path>) {
        self.state
            .browser
            .navigate(Location::local(path.as_ref().to_path_buf()));
    }

    pub fn navigate_location(&self, location: Location) {
        self.state.browser.navigate(location);
    }

    pub fn browser(&self) -> Rc<Browser> {
        self.state.browser.clone()
    }

    pub(super) fn set_open_handler(&self, handler: OpenHandler) {
        self.state.open_handler.replace(Some(handler));
    }

    pub(super) fn set_pin_handler(&self, handler: PinHandler) {
        self.state.pin_handler.replace(Some(handler));
    }

    /// Type-to-jump: buffer printable characters briefly and jump to the next
    /// matching item name in the active directory across Columns, Grid, and Explorer.
    pub(super) fn type_to_jump(&self, ch: char) -> bool {
        if !ch.is_alphanumeric() && !matches!(ch, '.' | '-' | '_') {
            return false;
        }
        let Some(depth) = self.state.browser.active_depth() else {
            return false;
        };
        let Some(entries) = self.state.browser.column_entries(depth) else {
            return false;
        };
        if entries.is_empty() {
            return false;
        }
        if let Some(timer) = self.state.type_jump_timer.borrow_mut().take() {
            timer.remove();
        }
        let query = {
            let mut buffer = self.state.type_jump_buffer.borrow_mut();
            for lower in ch.to_lowercase() {
                buffer.push(lower);
            }
            buffer.clone()
        };
        let buffer_for_clear = self.state.type_jump_buffer.clone();
        let timer_for_clear = self.state.type_jump_timer.clone();
        let timer = glib::timeout_add_local_once(Duration::from_millis(800), move || {
            buffer_for_clear.borrow_mut().clear();
            timer_for_clear.borrow_mut().take();
        });
        self.state.type_jump_timer.replace(Some(timer));

        let current = self.state.browser.active_child_position(depth).unwrap_or(0);
        let start = if query.chars().count() == 1 {
            (current + 1) % entries.len()
        } else {
            current.min(entries.len() - 1)
        };
        let matched = (0..entries.len()).find_map(|offset| {
            let idx = (start + offset) % entries.len();
            entries[idx]
                .display_name
                .to_lowercase()
                .starts_with(&query)
                .then_some(idx)
        });
        if let Some(idx) = matched {
            self.state.browser.select(depth, idx);
            self.state
                .mode_views
                .borrow()
                .scroll_to_source_position(depth, idx);
            true
        } else {
            false
        }
    }

    pub(super) fn refresh_visible_tags(&self) {
        self.state.refresh_visible_tags();
    }

    pub fn set_operation_provider(&self, provider: Rc<dyn OperationProvider>) {
        self.state.browser.set_operation_provider(provider);
    }

    pub fn begin_rename(&self) -> bool {
        self.state.begin_rename()
    }

    pub fn begin_batch_rename(&self) -> bool {
        let entries = self.state.browser.selected_entries();
        if entries.len() < 2
            || entries
                .iter()
                .any(|entry| is_trash_location(&entry.location))
        {
            return false;
        }
        let parent = self.state.overlay.root().and_downcast::<gtk::Window>();
        let browser = self.state.browser.clone();
        let dialog =
            super::batch_rename::BatchRenameDialog::new(parent.as_ref(), entries, move |renames| {
                browser.batch_rename(renames);
            });
        dialog.present();
        true
    }

    pub fn undo_last(&self) -> Option<String> {
        let description = self.state.browser.undo_last()?;
        self.show_undo_toast(&description);
        Some(description)
    }

    pub fn show_undo_toast(&self, message: &str) {
        let toast = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        toast.add_css_class("undo-toast");
        toast.set_halign(gtk::Align::Center);
        toast.set_valign(gtk::Align::End);
        toast.set_margin_bottom(18);
        let label = gtk::Label::new(Some(message));
        toast.append(&label);
        self.state.overlay.add_overlay(&toast);
        let overlay = self.state.overlay.downgrade();
        let weak_toast = toast.downgrade();
        glib::timeout_add_local_once(std::time::Duration::from_millis(2400), move || {
            if let (Some(overlay), Some(toast)) = (overlay.upgrade(), weak_toast.upgrade()) {
                overlay.remove_overlay(&toast);
            }
        });
    }

    pub fn advance_rename(&self, direction: i32) -> bool {
        self.state.advance_rename(direction)
    }

    pub fn cancel_rename(&self) -> bool {
        self.state.cancel_rename()
    }

    pub fn cancel_new_folder(&self) -> bool {
        self.state.cancel_new_folder() || self.state.mode_views.borrow().cancel_new_folder()
    }

    pub fn rename_is_active(&self) -> bool {
        self.state.active_rename.borrow().is_some()
            || self.state.mode_views.borrow().rename_is_active()
    }

    pub fn new_folder_is_active(&self) -> bool {
        self.state.active_new_folder.borrow().is_some()
            || self.state.mode_views.borrow().new_folder_is_active()
    }

    /// What Quick Look browses: a multiple selection, or everything the
    /// current view shows around the focused item. Remote items are left out.
    pub(super) fn quick_look_context(&self) -> Option<super::matcha_quick_look::Context> {
        let browser = &self.state.browser;
        let (depth, _, focused) = browser.focused_item()?;
        let start = focused.location.native_path()?.to_path_buf();
        let selected = browser.selected_entries();
        let (entries, follow) = if selected.len() > 1 {
            (selected, None)
        } else {
            let entries = browser.column_entries(depth)?;
            let shown = match self.view_mode() {
                BrowserMode::Columns => self.state.columns.borrow().get(depth).map(|column| {
                    let model = &column.filtered_model;
                    positions::translate_all(model, &column.model, 0..model.n_items())
                }),
                _ => self
                    .state
                    .mode_views
                    .borrow()
                    .shown_positions(depth, &entries),
            };
            let entries = match shown {
                Some(shown) => shown
                    .into_iter()
                    .filter_map(|position| entries.get(position as usize).cloned())
                    .collect(),
                None => entries,
            };
            (entries, Some(depth))
        };
        let mut paths: Vec<_> = entries
            .iter()
            .filter_map(|entry| Some(entry.location.native_path()?.to_path_buf()))
            .collect();
        if !paths.contains(&start) {
            paths = vec![start.clone()];
        }
        Some(super::matcha_quick_look::Context {
            paths,
            start,
            follow,
        })
    }

    /// Selects a file Quick Look moved to and brings it into view.
    pub(super) fn reveal_path(&self, depth: usize, path: &std::path::Path) {
        let browser = &self.state.browser;
        let current = browser.focused_item();
        if current
            .is_some_and(|(at, _, entry)| at == depth && entry.location.native_path() == Some(path))
        {
            return;
        }
        let Some(position) = browser.position_of_path(depth, path) else {
            return;
        };
        browser.select(depth, position);
        self.state.mode_views.borrow().reveal(depth, position, path);
    }

    pub fn preview_occupied_width(&self, available: i32) -> i32 {
        match self.view_mode() {
            BrowserMode::Grid => return single_pane_preview_reservation(available),
            BrowserMode::Explorer => return super::browser_modes::explorer_preview_reservation(),
            BrowserMode::Columns => {}
        }
        self.state
            .columns
            .borrow()
            .iter()
            .map(|column| {
                column
                    .shell
                    .measure(gtk::Orientation::Horizontal, -1)
                    .0
                    .max(COLUMN_WIDTH)
            })
            .fold(0, i32::saturating_add)
    }

    pub fn view_mode(&self) -> BrowserMode {
        self.state.mode_views.borrow().mode()
    }

    pub fn set_view_mode(&self, mode: BrowserMode) {
        let previous = self.state.mode_views.borrow().mode();
        if mode != previous {
            self.state.close_peek_visual();
            self.state.peek_anchor.take();
            self.state.browser.close_peek();
        }
        self.state.mode_views.borrow_mut().set_mode(mode);
        if mode == BrowserMode::Columns && previous != BrowserMode::Columns {
            self.state.sync_column_models();
        }
        if let Some(action) = self
            .state
            .overlay
            .root()
            .and_downcast::<gtk::ApplicationWindow>()
            .and_then(|window| window.lookup_action("view-mode"))
            .and_downcast::<gio::SimpleAction>()
        {
            action.set_state(&mode.action_name().to_variant());
        }
        self.state.notify_density_change();
    }

    pub fn set_density(&self, density: BrowserDensity) {
        self.state.mode_views.borrow_mut().set_density(density);
        self.state.overlay.remove_css_class("density-compact");
        self.state.overlay.remove_css_class("density-airy");
        self.state.overlay.add_css_class(match density {
            BrowserDensity::Compact => "density-compact",
            BrowserDensity::Airy => "density-airy",
        });
        self.state.notify_density_change();
    }

    pub(super) fn zoom_icons(&self, steps: i32) {
        self.state.zoom_icons(steps);
    }

    pub(super) fn reset_icon_zoom(&self) {
        self.state.reset_icon_zoom();
    }

    pub fn step_density(&self, direction: i32) {
        self.state.mode_views.borrow_mut().step_zoom(direction);
        let density = self.state.mode_views.borrow().density();
        self.state.overlay.remove_css_class("density-compact");
        self.state.overlay.remove_css_class("density-airy");
        self.state.overlay.add_css_class(match density {
            BrowserDensity::Compact => "density-compact",
            BrowserDensity::Airy => "density-airy",
        });
        self.state.notify_density_change();
    }

    #[cfg(test)]
    pub fn reset_density(&self) {
        self.state.mode_views.borrow_mut().reset_zoom();
        self.state.overlay.remove_css_class("density-compact");
        self.state.overlay.remove_css_class("density-airy");
        self.state.overlay.add_css_class("density-compact");
        self.state.notify_density_change();
    }

    pub fn show_context_menu(&self) -> bool {
        if let Some(trigger) = self.state.active_context_menu.borrow().as_ref() {
            trigger()
        } else {
            false
        }
    }

    pub fn density(&self) -> BrowserDensity {
        self.state.mode_views.borrow().density()
    }

    #[expect(
        dead_code,
        reason = "Thumbnail-size accessor supports folder-view restoration"
    )]
    pub fn grid_thumbnail_size(&self) -> i32 {
        self.state.mode_views.borrow().grid_thumbnail_size()
    }

    pub fn density_label(&self) -> String {
        self.state.density_label()
    }

    pub fn set_density_change_handler(&self, handler: Rc<dyn Fn(&str)>) {
        self.state.density_change_handler.replace(Some(handler));
    }

    pub fn activate_focused(&self) {
        if self.view_mode() != BrowserMode::Columns {
            self.state.browser.activate_focused_in_place();
        } else {
            self.state.browser.activate_focused();
        }
    }

    pub fn navigate_left(&self) {
        if self.view_mode() != BrowserMode::Columns {
            self.state.browser.parent();
        } else {
            self.state.browser.focus_parent();
        }
    }

    pub fn navigate_up(&self) {
        self.state.browser.parent();
    }

    pub fn location_widget(&self) -> gtk::Widget {
        self.state.location_stack.clone().upcast()
    }

    pub fn begin_location_edit(&self) {
        self.state.begin_location_edit();
    }

    pub fn location_has_focus(&self) -> bool {
        let entry = self.state.location_entry.upcast_ref::<gtk::Widget>();
        self.state.location_entry.has_focus()
            || self
                .state
                .overlay
                .root()
                .and_then(|root| root.focus())
                .as_ref()
                .is_some_and(|focused| focused == entry || focused.is_ancestor(entry))
    }

    pub fn cancel_location_edit(&self) {
        self.state.cancel_location_edit();
    }

    pub fn set_peek_enabled(&self, enabled: bool) {
        self.state.peek_enabled.set(enabled);
        if !enabled {
            self.state.close_peek_visual();
            self.state.peek_anchor.take();
            self.state.browser.close_peek();
        }
    }

    pub fn set_single_click_previews(&self, enabled: bool) {
        self.state.single_click_previews.set(enabled);
        self.state
            .mode_views
            .borrow()
            .set_single_click_previews(enabled);
    }

    pub fn create_new_folder(&self) {
        let mode = self.view_mode();
        let depth = if mode == BrowserMode::Columns {
            new_folder_destination_depth(
                self.state.hovered_column.get(),
                self.state.focused_column_depth(),
                self.state.browser.active_depth(),
                self.state.columns.borrow().len(),
            )
        } else {
            self.state.browser.active_depth()
        };
        if let Some((depth, location)) = depth.and_then(|depth| {
            self.state
                .browser
                .location_at(depth)
                .map(|location| (depth, location))
        }) {
            if mode == BrowserMode::Columns {
                self.state.begin_new_folder(depth, location);
            } else {
                self.state.mode_views.borrow().begin_new_folder(depth);
            }
        }
    }

    pub fn create_new_file(&self) {
        let mode = self.view_mode();
        let depth = if mode == BrowserMode::Columns {
            new_folder_destination_depth(
                self.state.hovered_column.get(),
                self.state.focused_column_depth(),
                self.state.browser.active_depth(),
                self.state.columns.borrow().len(),
            )
        } else {
            self.state.browser.active_depth()
        };
        if let Some((_depth, location)) = depth.and_then(|depth| {
            self.state
                .browser
                .location_at(depth)
                .map(|location| (depth, location))
        }) && let Some(window) = self.state.overlay.root().and_downcast::<gtk::Window>()
        {
            show_new_file_dialog(&self.state.browser, &window, location);
        }
    }

    pub fn paste(&self) {
        let columns = self.state.columns.borrow();
        let depth = paste_destination_depth(self.state.hovered_column.get(), columns.len());
        drop(columns);
        if let Some(location) = depth.and_then(|depth| self.state.browser.location_at(depth)) {
            self.state.paste_into(location);
        }
    }

    pub fn paste_into(&self, location: Location) {
        self.state.paste_into(location);
    }

    pub(super) fn drop_sidebar_files(
        &self,
        destination: Location,
        sources: Vec<Location>,
        action: gtk::gdk::DragAction,
    ) -> bool {
        if sources.is_empty() || action.is_empty() {
            return false;
        }
        if is_trash_root(&destination) {
            if action != gtk::gdk::DragAction::MOVE || sources.iter().any(is_trash_location) {
                return false;
            }
            let weak_state = Rc::downgrade(&self.state);
            glib::MainContext::default().spawn_local(async move {
                let mut entries = Vec::new();
                for source in sources {
                    let file = gio_file_for_location(&source);
                    let result = file
                        .query_info_future(
                            "standard::name,standard::display-name,standard::type,standard::is-symlink,standard::size,time::modified",
                            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                            glib::Priority::DEFAULT,
                        )
                        .await;
                    match result {
                        Ok(info) => entries.push(trash_file_entry(file, &info)),
                        Err(error) => {
                            if let Some(state) = weak_state.upgrade() {
                                show_error_dialog(
                                    &state.overlay,
                                    "Unable to move items to Trash",
                                    &error.to_string(),
                                );
                            }
                            return;
                        }
                    }
                }
                if let Some(state) = weak_state.upgrade() {
                    state.show_delete_confirmation(entries, false);
                }
            });
        } else {
            self.state
                .start_transfer(destination, sources, action == gtk::gdk::DragAction::MOVE);
        }
        true
    }

    pub fn copy_selection(&self) -> bool {
        self.state.sync_mode_selection();
        let entries = self.state.browser.selected_entries();
        if entries.is_empty() {
            return false;
        }
        self.state.copy_entries(&entries);
        true
    }

    pub fn copy_selection_paths(&self) -> bool {
        self.state.sync_mode_selection();
        let entries = self.state.browser.selected_entries();
        if entries.is_empty() {
            if let Some(depth) = self
                .state
                .hovered_column
                .get()
                .or_else(|| self.state.browser.active_depth())
                && let Some(pos) = self.state.browser.active_child_position(depth)
                && let Some(entry) = self.state.browser.entry_at(depth, pos)
            {
                copy_locations(&[entry]);
                return true;
            }
            return false;
        }
        copy_locations(&entries);
        true
    }

    #[expect(
        dead_code,
        reason = "Copy-name action retained alongside location and file clipboard actions"
    )]
    pub fn copy_selection_names(&self) -> bool {
        self.state.sync_mode_selection();
        let entries = self.state.browser.selected_entries();
        let text = if entries.is_empty() {
            if let Some(depth) = self
                .state
                .hovered_column
                .get()
                .or_else(|| self.state.browser.active_depth())
            {
                if let Some(pos) = self.state.browser.active_child_position(depth) {
                    if let Some(entry) = self.state.browser.entry_at(depth, pos) {
                        entry.display_name.clone()
                    } else {
                        return false;
                    }
                } else {
                    return false;
                }
            } else {
                return false;
            }
        } else {
            entries
                .iter()
                .map(|e| e.display_name.clone())
                .collect::<Vec<_>>()
                .join("\n")
        };
        if let Some(display) = gtk::gdk::Display::default() {
            display.clipboard().set_text(&text);
            return true;
        }
        false
    }

    pub fn cut_selection(&self) -> bool {
        self.state.sync_mode_selection();
        let entries = self.state.browser.selected_entries();
        if entries.is_empty() {
            return false;
        }
        self.state.cut_entries(&entries);
        true
    }

    pub fn select_all(&self) {
        if self.view_mode() == BrowserMode::Columns {
            if let Some(depth) = self.state.columns.borrow().len().checked_sub(1) {
                self.state.select_all(depth);
            }
        } else if let Some(depth) = self.state.browser.active_depth() {
            self.state.browser.select_all(depth);
        }
    }

    pub fn invert_selection(&self) {
        if self.view_mode() == BrowserMode::Columns {
            if let Some(depth) = self
                .state
                .focused_column_depth()
                .or_else(|| self.state.columns.borrow().len().checked_sub(1))
            {
                self.state.invert_selection(depth);
            }
        } else if let Some(depth) = self.state.browser.active_depth() {
            self.state.browser.invert_selection(depth);
        }
    }

    pub fn duplicate_selection(&self) -> bool {
        self.state.sync_mode_selection();
        let entries = self.state.browser.selected_entries();
        if entries.is_empty() {
            return false;
        }
        self.state.duplicate_entries(&entries);
        true
    }

    pub fn open_terminal(&self) {
        self.state.sync_mode_selection();
        let selected = self.state.browser.selected_entries();
        let target_location = selected
            .first()
            .and_then(|entry| {
                if entry.is_directory() {
                    Some(entry.location.clone())
                } else {
                    entry.location.parent()
                }
            })
            .or_else(|| {
                self.state
                    .browser
                    .active_depth()
                    .and_then(|depth| self.state.browser.location_at(depth))
            })
            .or_else(|| self.state.browser.active_location());

        if let Some(path) = target_location.and_then(|loc| loc.native_path().map(Path::to_path_buf))
        {
            open_terminal_at(&path);
        }
    }

    pub fn show_location_properties(&self, location: &Location) {
        self.state.show_folder_properties(location);
    }

    pub fn show_focused_properties(&self) -> bool {
        self.state.sync_mode_selection();
        let Some(entry) = self.state.browser.focused_entry() else {
            return false;
        };
        self.state.show_entry_properties(entry);
        true
    }

    pub fn confirm_empty_trash(&self) {
        self.state.load_trash_summary();
    }

    pub fn confirm_delete(&self, permanent: bool) -> bool {
        let entries = self.state.browser.selected_entries();
        if entries.is_empty() {
            return false;
        }
        let in_trash = self
            .state
            .focused_column_depth()
            .and_then(|depth| self.state.browser.location_at(depth))
            .or_else(|| self.state.browser.active_location())
            .as_ref()
            .is_some_and(is_trash_location);
        self.state
            .show_delete_confirmation(entries, permanent || in_trash);
        true
    }

    pub fn show_filter(&self) -> bool {
        if self.view_mode() != BrowserMode::Columns {
            return self.state.mode_views.borrow().show_filter();
        }
        let depth = self
            .state
            .focused_column_depth()
            .or_else(|| self.state.browser.active_depth());
        let columns = self.state.columns.borrow();
        let Some(column) = depth.and_then(|depth| columns.get(depth)) else {
            return false;
        };
        column.filter_button.set_active(true);
        column.filter_entry.grab_focus();
        true
    }

    pub fn filter_has_focus(&self) -> bool {
        let focused = self.state.overlay.root().and_then(|root| root.focus());
        self.state.mode_views.borrow().filter_has_focus()
            || self.state.columns.borrow().iter().any(|column| {
                column.filter_entry.has_focus()
                    || focused.as_ref().is_some_and(|focused| {
                        focused == column.filter_entry.upcast_ref::<gtk::Widget>()
                            || focused.is_ancestor(&column.filter_entry)
                    })
            })
    }

    pub fn dismiss_focused_filter(&self) -> bool {
        if self.state.mode_views.borrow().dismiss_focused_filter() {
            return true;
        }
        let focused = self.state.overlay.root().and_then(|root| root.focus());
        let columns = self.state.columns.borrow();
        let Some(column) = columns.iter().find(|column| {
            column.filter_entry.has_focus()
                || focused.as_ref().is_some_and(|focused| {
                    focused == column.filter_entry.upcast_ref::<gtk::Widget>()
                        || focused.is_ancestor(&column.filter_entry)
                })
        }) else {
            return false;
        };
        column.filter_button.set_active(false);
        column.list.grab_focus();
        true
    }
}

impl ViewState {
    pub(crate) fn notify_density_change(&self) {
        if let Some(handler) = self.density_change_handler.borrow().as_ref() {
            let label = self.density_label();
            handler(&label);
        }
    }

    pub(crate) fn density_label(&self) -> String {
        let mode_views = self.mode_views.borrow();
        match mode_views.mode() {
            BrowserMode::Grid => format!("{}px", mode_views.grid_thumbnail_size()),
            _ => match mode_views.density() {
                BrowserDensity::Airy => "Airy".to_string(),
                BrowserDensity::Compact => "Compact".to_string(),
            },
        }
    }

    fn zoom_icons(&self, steps: i32) {
        if self.mode_views.borrow().mode() == BrowserMode::Columns {
            let size = super::browser_modes::stepped_icon_size(
                &super::browser_modes::LIST_ICON_SIZES,
                self.list_icon_size.get(),
                steps,
            );
            self.list_icon_size.set(size);
            self.refresh_column_icon_size(size);
            self.mode_views.borrow().set_list_icon_size(size);
        } else {
            self.mode_views.borrow().zoom_icons(steps);
            if self.mode_views.borrow().mode() == BrowserMode::Explorer {
                self.refresh_column_icon_size(self.list_icon_size.get());
            }
        }
        self.notify_density_change();
    }

    fn reset_icon_zoom(&self) {
        if self.mode_views.borrow().mode() == BrowserMode::Columns {
            let size = super::browser_modes::DEFAULT_LIST_ICON_SIZE;
            self.list_icon_size.set(size);
            self.refresh_column_icon_size(size);
            self.mode_views.borrow().set_list_icon_size(size);
        } else {
            self.mode_views.borrow().reset_icon_zoom();
            if self.mode_views.borrow().mode() == BrowserMode::Explorer {
                self.refresh_column_icon_size(self.list_icon_size.get());
            }
        }
        self.notify_density_change();
    }

    fn refresh_visible_tags(&self) {
        for (depth, column) in self.columns.borrow().iter().enumerate() {
            for bound in column.bound_rows.borrow().iter() {
                let (Some(item), Some(row)) = (bound.item.upgrade(), bound.row.upgrade()) else {
                    continue;
                };
                let Some(tags) = super::browser_modes::descendant_with_class(
                    row.upcast_ref(),
                    "tag-dots-inline",
                )
                .and_downcast::<gtk::Box>() else {
                    continue;
                };
                let path = source_position_for_filtered(
                    &column.model,
                    &column.filtered_model,
                    item.position(),
                )
                .and_then(|pos| self.browser.entry_at(depth, pos))
                .and_then(|entry| entry.location.native_path().map(Path::to_path_buf));
                update_tag_dots(&tags, path.as_deref());
            }
        }
        self.mode_views.borrow().refresh_tags();
    }

    fn refresh_column_icon_size(&self, size: i32) {
        for (depth, column) in self.columns.borrow().iter().enumerate() {
            for bound in column.bound_rows.borrow().iter() {
                let (Some(item), Some(row)) = (bound.item.upgrade(), bound.row.upgrade()) else {
                    continue;
                };
                let Some(icon) = row.first_child().and_downcast::<gtk::Image>() else {
                    continue;
                };
                let Some(position) = source_position_for_filtered(
                    &column.model,
                    &column.filtered_model,
                    item.position(),
                ) else {
                    continue;
                };
                let Some(entry) = self.browser.entry_at(depth, position) else {
                    continue;
                };
                super::thumbnail::set_thumbnail_or_icon(
                    &icon,
                    &entry,
                    entry_icon(&entry),
                    size,
                    size,
                );
                icon.set_opacity(if entry.is_directory() { 1.0 } else { 0.72 });
            }
        }
    }

    fn sync_mode_selection(&self) {
        let Some((depth, positions)) = self.mode_views.borrow().selected_positions() else {
            return;
        };
        let focused = positions.last().copied();
        self.browser.set_selection(depth, &positions, focused);
    }

    fn focused_column_depth(&self) -> Option<usize> {
        let focused = self.overlay.root()?.focus()?;
        self.columns.borrow().iter().position(|column| {
            focused == column.shell.clone().upcast::<gtk::Widget>()
                || focused.is_ancestor(&column.shell)
        })
    }

    fn select_all(&self, depth: usize) {
        if let Some(column) = self.columns.borrow().get(depth) {
            column.selection.select_all();
            column.list.grab_focus();
        }
    }

    fn invert_selection(&self, depth: usize) {
        if let Some(column) = self.columns.borrow().get(depth) {
            let n_items = column.selection.n_items();
            let mut positions = Vec::new();
            for pos in 0..n_items {
                if !column.selection.is_selected(pos) {
                    positions.push(pos);
                }
            }
            let focused = positions.last().copied();
            set_column_selections(column, &positions);
            let source_positions: Vec<_> = positions
                .iter()
                .filter_map(|pos| {
                    source_position_for_filtered(&column.model, &column.filtered_model, *pos)
                })
                .collect();
            self.browser.set_selection(
                depth,
                &source_positions,
                focused.and_then(|pos| {
                    source_position_for_filtered(&column.model, &column.filtered_model, pos)
                }),
            );
            column.list.grab_focus();
        }
    }

    fn duplicate_entries(self: &Rc<Self>, entries: &[FileEntry]) {
        if entries.is_empty() {
            return;
        }
        let active_dest = self
            .browser
            .active_depth()
            .and_then(|depth| self.browser.location_at(depth))
            .or_else(|| self.browser.active_location());

        let mut grouped: std::collections::HashMap<Location, (Vec<Location>, Vec<Option<String>>)> =
            std::collections::HashMap::new();

        for entry in entries {
            let destination = entry.location.parent().or_else(|| active_dest.clone());
            let Some(destination) = destination else {
                continue;
            };
            let Some(dest_path) = destination.native_path() else {
                continue;
            };
            let original_name = entry.display_name.clone();
            let parent = dest_path.to_path_buf();
            let safe_name =
                crate::services::naming::collision_safe_name(&original_name, &|candidate| {
                    parent.join(candidate).exists()
                });
            let group = grouped.entry(destination).or_default();
            group.0.push(entry.location.clone());
            group.1.push(Some(safe_name));
        }

        for (destination, (sources, target_names)) in grouped {
            self.browser
                .duplicate_transfer(destination, sources, target_names);
        }
    }

    fn begin_new_folder(self: &Rc<Self>, depth: usize, location: Location) {
        self.cancel_new_folder();
        self.cancel_rename();
        let columns = self.columns.borrow();
        let Some(column) = columns.get(depth) else {
            return;
        };
        column.new_folder_entry.remove_css_class("error");
        column.new_folder_entry.set_tooltip_text(None);
        column.new_folder_entry.set_text("");
        column.new_folder_row.set_visible(true);
        self.active_new_folder.replace(Some(ActiveNewFolder {
            location,
            row: column.new_folder_row.clone(),
            field: column.new_folder_entry.clone(),
        }));
        column.new_folder_entry.grab_focus();
    }

    fn submit_new_folder(self: &Rc<Self>, field: &gtk::Entry) {
        if !self
            .active_new_folder
            .borrow()
            .as_ref()
            .is_some_and(|active| active.field == *field)
        {
            return;
        }
        let name = field.text().to_string();
        if !update_basename_validation(field) {
            field.grab_focus();
            return;
        }
        let Some(active) = self.active_new_folder.take() else {
            return;
        };
        active.row.set_visible(false);
        field.set_text("");
        self.browser.create_directory(active.location, name);
    }

    fn cancel_new_folder(&self) -> bool {
        let Some(active) = self.active_new_folder.take() else {
            return false;
        };
        active.field.set_text("");
        active.field.remove_css_class("error");
        active.field.set_tooltip_text(None);
        active.row.set_visible(false);
        true
    }

    fn start_transfer(
        self: &Rc<Self>,
        destination: Location,
        sources: Vec<Location>,
        move_sources: bool,
    ) {
        let cut_generation = (move_sources
            && self.owns_cut_clipboard()
            && sources
                .iter()
                .any(|source| self.cut_locations.borrow().contains(source)))
        .then(|| self.cut_generation.get());
        let previous = self.pending_cut_generation.replace(cut_generation);
        self.browser
            .transfer(destination, sources, Vec::new(), move_sources, false);
        self.pending_cut_generation.set(previous);
    }

    fn copy_entries(&self, entries: &[FileEntry]) {
        if set_files_clipboard(entries, false) {
            self.clear_cut();
            self.show_clipboard_indicator(entries, false);
        }
    }

    fn cut_entries(&self, entries: &[FileEntry]) {
        if set_files_clipboard(entries, true) {
            self.cut_generation
                .set(self.cut_generation.get().wrapping_add(1));
            self.cut_clipboard.replace(
                gtk::gdk::Display::default().and_then(|display| display.clipboard().content()),
            );
            self.cut_locations
                .replace(entries.iter().map(|entry| entry.location.clone()).collect());
            self.refresh_cut_rows();
            self.show_clipboard_indicator(entries, true);
        }
    }

    fn show_clipboard_indicator(&self, entries: &[FileEntry], cut: bool) {
        let items = entries
            .iter()
            .map(|entry| (entry.location.clone(), entry.display_name.clone()))
            .collect::<Vec<_>>();
        self.show_clipboard_items(&items, cut);
    }

    fn show_clipboard_items(&self, items: &[(Location, String)], cut: bool) {
        let action = if cut { "Cut" } else { "Copied" };
        let label = format!("{action} · {}", items.len());
        self.clipboard_indicator.set_label(&label);
        self.indicated_clipboard.replace(
            gtk::gdk::Display::default().and_then(|display| display.clipboard().content()),
        );
        self.clipboard_popover.popdown();
        while let Some(child) = self.clipboard_list.first_child() {
            self.clipboard_list.remove(&child);
        }
        for (location, name) in items {
            let item = gtk::Label::new(Some(name));
            item.add_css_class("clipboard-list-item");
            item.set_xalign(0.0);
            item.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            item.set_max_width_chars(30);
            item.set_tooltip_text(Some(&location.display_path()));
            self.clipboard_list.append(&item);
        }
        let details = format!(
            "{action} {} {} · Click to view",
            items.len(),
            if items.len() == 1 { "item" } else { "items" }
        );
        self.clipboard_indicator.set_tooltip_text(Some(&details));
        self.clipboard_indicator.set_visible(true);
    }

    fn clear_cut(&self) {
        self.cut_generation
            .set(self.cut_generation.get().wrapping_add(1));
        self.cut_clipboard.borrow_mut().take();
        if self.cut_locations.borrow().is_empty() {
            return;
        }
        self.cut_locations.borrow_mut().clear();
        self.refresh_cut_rows();
    }

    fn complete_cut_transfer(&self, transferred: &[Location]) {
        if self.transfer_cut_generation.get() != Some(self.cut_generation.get())
            || !self.owns_cut_clipboard()
            || !transferred
                .iter()
                .any(|location| self.cut_locations.borrow().contains(location))
        {
            return;
        }
        self.cut_locations
            .borrow_mut()
            .retain(|location| !transferred.contains(location));
        let remaining = self.cut_locations.borrow().clone();
        if remaining.is_empty() {
            if let Some(display) = gtk::gdk::Display::default() {
                let _result = display
                    .clipboard()
                    .set_content(None::<&gtk::gdk::ContentProvider>);
            }
            self.clipboard_indicator.set_visible(false);
            self.clipboard_popover.popdown();
            self.cut_clipboard.borrow_mut().take();
        } else {
            if set_location_files_clipboard(&remaining, true) {
                self.cut_clipboard.replace(
                    gtk::gdk::Display::default().and_then(|display| display.clipboard().content()),
                );
            }
            let items = remaining
                .iter()
                .map(|location| {
                    let name = gio_file_for_location(location)
                        .basename()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| location.display_path());
                    (location.clone(), name)
                })
                .collect::<Vec<_>>();
            self.show_clipboard_items(&items, true);
        }
        self.refresh_cut_rows();
    }

    fn owns_cut_clipboard(&self) -> bool {
        let owned = self.cut_clipboard.borrow();
        owned.as_ref().is_some_and(|provider| {
            gtk::gdk::Display::default()
                .and_then(|display| display.clipboard().content())
                .as_ref()
                == Some(provider)
        })
    }

    fn refresh_cut_rows(&self) {
        let cut = self.cut_locations.borrow();
        self.mode_views.borrow().set_cut_locations(&cut);
        for (depth, column) in self.columns.borrow().iter().enumerate() {
            column.bound_rows.borrow_mut().retain(|bound| {
                let (Some(item), Some(row)) = (bound.item.upgrade(), bound.row.upgrade()) else {
                    return false;
                };
                let is_cut = source_position_for_filtered(
                    &column.model,
                    &column.filtered_model,
                    item.position(),
                )
                .and_then(|position| self.browser.entry_at(depth, position))
                .is_some_and(|entry| cut.contains(&entry.location));
                set_cut_path_style(&row, is_cut);
                true
            });
        }
    }

    fn paste_into(self: &Rc<Self>, destination: Location) {
        let Some(display) = gtk::gdk::Display::default() else {
            return;
        };
        let clipboard = display.clipboard();
        let content = clipboard.content();
        let cut_generation = self.cut_generation.get();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let formats = clipboard.formats();
            let mut sources = Vec::new();
            let mut external_cut = false;

            if formats.contains_type(gtk::gdk::FileList::static_type())
                && let Ok(value) = clipboard
                    .read_value_future(gtk::gdk::FileList::static_type(), glib::Priority::DEFAULT)
                    .await
                && let Ok(files) = value.get::<gtk::gdk::FileList>()
            {
                sources = files
                    .files()
                    .into_iter()
                    .map(|file| {
                        file.path()
                            .map(Location::local)
                            .unwrap_or_else(|| Location::uri(file.uri()))
                    })
                    .collect();
            }

            if sources.is_empty()
                && formats.contain_mime_type("x-special/gnome-copied-files")
                && let Some(bytes) =
                    read_clipboard_bytes(&clipboard, "x-special/gnome-copied-files").await
            {
                let (is_cut, locs) = parse_gnome_copied_files(&bytes);
                if !locs.is_empty() {
                    sources = locs;
                    if is_cut {
                        external_cut = true;
                    }
                }
            }

            if sources.is_empty()
                && (formats.contain_mime_type("text/uri-list")
                    || formats.contain_mime_type("application/x-kde4-urilist"))
            {
                let mime = if formats.contain_mime_type("text/uri-list") {
                    "text/uri-list"
                } else {
                    "application/x-kde4-urilist"
                };
                if let Some(bytes) = read_clipboard_bytes(&clipboard, mime).await
                    && let Ok(text) = std::str::from_utf8(&bytes)
                {
                    sources = parse_uri_list(text);
                }
            }

            if sources.is_empty() {
                return;
            }

            if !external_cut
                && formats.contain_mime_type("application/x-kde-cutselection")
                && let Some(bytes) =
                    read_clipboard_bytes(&clipboard, "application/x-kde-cutselection").await
                && bytes.starts_with(b"1")
            {
                external_cut = true;
            }
            if !external_cut
                && formats.contain_mime_type("x-special/gnome-copied-files")
                && let Some(bytes) =
                    read_clipboard_bytes(&clipboard, "x-special/gnome-copied-files").await
            {
                let (is_cut, _) = parse_gnome_copied_files(&bytes);
                if is_cut {
                    external_cut = true;
                }
            }

            if let Some(state) = weak.upgrade() {
                if clipboard.content() != content {
                    return;
                }
                let move_sources = if state.owns_cut_clipboard() {
                    cut_generation == state.cut_generation.get()
                        && same_locations(&sources, &state.cut_locations.borrow())
                } else {
                    external_cut
                };
                state.start_transfer(destination, sources, move_sources);
            }
        });
    }

    fn show_transfer_dialog(self: &Rc<Self>, entries: Vec<FileEntry>, move_sources: bool) {
        if entries.is_empty() {
            return;
        }
        let Some(window_overlay) = self
            .overlay
            .root()
            .and_downcast::<gtk::Window>()
            .and_then(|window| window.child())
            .and_downcast::<gtk::Overlay>()
        else {
            return;
        };
        let blurred_root = window_overlay.child().and_downcast::<BlurBin>();
        if let Some(root) = blurred_root.as_ref() {
            root.set_blurred(true);
        }

        let base = self
            .browser
            .active_location()
            .and_then(|location| location.native_path().map(Path::to_path_buf))
            .unwrap_or_else(glib::home_dir);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.add_css_class("transfer-dialog");
        content.set_halign(gtk::Align::Center);
        content.set_valign(gtk::Align::Center);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        header.add_css_class("transfer-header");
        let symbol = gtk::CenterBox::new();
        symbol.add_css_class("transfer-symbol");
        symbol.set_center_widget(Some(&crate::assets::primary_icon(
            if move_sources {
                crate::assets::icons::FOLDER
            } else {
                crate::assets::icons::COPY
            },
            20,
        )));
        let heading = gtk::Box::new(gtk::Orientation::Vertical, 1);
        heading.set_hexpand(true);
        let title = gtk::Label::new(Some(if move_sources { "Move to" } else { "Copy to" }));
        title.add_css_class("transfer-title");
        title.set_xalign(0.0);
        let subtitle = gtk::Label::new(Some(&format!(
            "Choose a destination for {}",
            item_count_label(entries.len())
        )));
        subtitle.add_css_class("transfer-subtitle");
        subtitle.set_xalign(0.0);
        heading.append(&title);
        heading.append(&subtitle);
        let close = gtk::Button::new();
        close.add_css_class("transfer-close");
        close.set_tooltip_text(Some("Cancel"));
        close.set_child(Some(&crate::assets::primary_icon(
            crate::assets::icons::X,
            16,
        )));
        header.append(&symbol);
        header.append(&heading);
        header.append(&close);
        content.append(&header);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.add_css_class("transfer-body");
        let field_label = gtk::Label::new(Some("DESTINATION FOLDER"));
        field_label.add_css_class("transfer-field-label");
        field_label.set_xalign(0.0);
        let field = gtk::Entry::new();
        field.add_css_class("transfer-field");
        field.set_hexpand(true);
        field.set_placeholder_text(Some("Type a folder path…"));
        field.set_text(&folder_input_path(&base));
        field.set_position(-1);
        body.append(&field_label);
        body.append(&field);

        let suggestions = gtk::Box::new(gtk::Orientation::Vertical, 2);
        suggestions.add_css_class("transfer-suggestions");
        let suggestion_scroll = gtk::ScrolledWindow::builder()
            .child(&suggestions)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .min_content_height(150)
            .max_content_height(220)
            .propagate_natural_height(true)
            .build();
        suggestion_scroll.add_css_class("transfer-suggestion-scroll");
        body.append(&suggestion_scroll);
        let error = gtk::Label::new(None);
        error.add_css_class("transfer-error");
        error.set_wrap(true);
        error.set_xalign(0.0);
        error.set_visible(false);
        body.append(&error);
        content.append(&body);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.add_css_class("transfer-actions");
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("transfer-cancel");
        let confirm = gtk::Button::with_label(if move_sources {
            "Move here"
        } else {
            "Copy here"
        });
        confirm.add_css_class("transfer-confirm");
        actions.append(&spacer);
        actions.append(&cancel);
        actions.append(&confirm);
        content.append(&actions);

        let generation = Rc::new(Cell::new(0_u64));
        let pending_creation = Rc::new(RefCell::new(None::<std::path::PathBuf>));
        let creating_destination = Rc::new(Cell::new(false));
        let suggestions_box = suggestions.clone();
        let suggestions_generation = generation.clone();
        let suggestions_base = base.clone();
        let suggestions_error = error.clone();
        let changed_confirm = confirm.clone();
        let changed_creation = pending_creation.clone();
        field.connect_changed(move |field| {
            field.remove_css_class("error");
            suggestions_error.set_visible(false);
            suggestions_error.remove_css_class("transfer-warning");
            suggestions_error.add_css_class("transfer-error");
            changed_creation.borrow_mut().take();
            changed_confirm.set_label(if move_sources {
                "Move here"
            } else {
                "Copy here"
            });
            refresh_transfer_suggestions(
                field,
                &suggestions_box,
                &suggestions_generation,
                suggestions_base.clone(),
            );
        });

        let layer = modal_layer(&content);
        window_overlay.add_overlay(&layer);
        let cancel_layer = layer.clone();
        let cancel_overlay = window_overlay.clone();
        let cancel_root = blurred_root.clone();
        let cancel_creating = creating_destination.clone();
        cancel.connect_clicked(move |_| {
            if !cancel_creating.get() {
                dismiss_modal_layer(&cancel_layer, &cancel_overlay, cancel_root.as_ref());
            }
        });
        let close_layer = layer.clone();
        let close_overlay = window_overlay.clone();
        let close_root = blurred_root.clone();
        let close_creating = creating_destination.clone();
        close.connect_clicked(move |_| {
            if !close_creating.get() {
                dismiss_modal_layer(&close_layer, &close_overlay, close_root.as_ref());
            }
        });
        let confirm_layer = layer.clone();
        let confirm_overlay = window_overlay.clone();
        let confirm_root = blurred_root.clone();
        let transfer_state = self.clone();
        let confirm_field = field.clone();
        let confirm_error = error.clone();
        let confirm_base = base.clone();
        let confirm_creation = pending_creation;
        let confirm_creating = creating_destination.clone();
        let confirm_cancel = cancel.clone();
        let confirm_close = close.clone();
        let sources = entries
            .iter()
            .map(|entry| entry.location.clone())
            .collect::<Vec<_>>();
        confirm.connect_clicked(move |button| {
            let path =
                resolve_destination_path(&confirm_field.text(), &confirm_base, &glib::home_dir());
            if path.exists() && !path.is_dir() {
                confirm_error.remove_css_class("transfer-warning");
                confirm_error.add_css_class("transfer-error");
                confirm_error.set_text("The destination exists, but it is not a folder.");
                confirm_error.set_visible(true);
                confirm_field.add_css_class("error");
                confirm_field.grab_focus();
                return;
            }
            if !path.exists() && confirm_creation.borrow().as_ref() != Some(&path) {
                confirm_creation.replace(Some(path.clone()));
                confirm_error.remove_css_class("transfer-error");
                confirm_error.add_css_class("transfer-warning");
                confirm_error.set_text(&format!(
                    "{} does not exist. It will be created before the items are transferred.",
                    compact_native_path(&path)
                ));
                confirm_error.set_visible(true);
                button.set_label(if move_sources {
                    "Create and move"
                } else {
                    "Create and copy"
                });
                button.grab_focus();
                return;
            }
            if path.is_dir() {
                transfer_state.start_transfer(Location::local(path), sources.clone(), move_sources);
                dismiss_modal_layer(&confirm_layer, &confirm_overlay, confirm_root.as_ref());
                return;
            }

            confirm_creating.set(true);
            button.set_sensitive(false);
            button.set_label("Creating folder…");
            confirm_field.set_sensitive(false);
            confirm_cancel.set_sensitive(false);
            confirm_close.set_sensitive(false);
            let created_state = transfer_state.clone();
            let created_sources = sources.clone();
            let created_layer = confirm_layer.clone();
            let created_overlay = confirm_overlay.clone();
            let created_root = confirm_root.clone();
            let created_button = button.clone();
            let created_field = confirm_field.clone();
            let created_error = confirm_error.clone();
            let created_creating = confirm_creating.clone();
            let created_cancel = confirm_cancel.clone();
            let created_close = confirm_close.clone();
            glib::MainContext::default().spawn_local(async move {
                let created_path = path.clone();
                let result =
                    gio::spawn_blocking(move || std::fs::create_dir_all(&created_path)).await;
                match result {
                    Ok(Ok(())) => {
                        created_state.start_transfer(
                            Location::local(path),
                            created_sources,
                            move_sources,
                        );
                        dismiss_modal_layer(
                            &created_layer,
                            &created_overlay,
                            created_root.as_ref(),
                        );
                    }
                    Ok(Err(error)) => {
                        created_creating.set(false);
                        created_cancel.set_sensitive(true);
                        created_close.set_sensitive(true);
                        created_error.remove_css_class("transfer-warning");
                        created_error.add_css_class("transfer-error");
                        created_error.set_text(&format!("Unable to create that folder: {error}"));
                        created_error.set_visible(true);
                        created_field.add_css_class("error");
                        created_field.set_sensitive(true);
                        created_field.grab_focus();
                        created_button.set_sensitive(true);
                        created_button.set_label(if move_sources {
                            "Move here"
                        } else {
                            "Copy here"
                        });
                    }
                    Err(_) => {
                        created_creating.set(false);
                        created_cancel.set_sensitive(true);
                        created_close.set_sensitive(true);
                        created_error.remove_css_class("transfer-warning");
                        created_error.add_css_class("transfer-error");
                        created_error.set_text("Unable to create that folder.");
                        created_error.set_visible(true);
                        created_field.add_css_class("error");
                        created_field.set_sensitive(true);
                        created_field.grab_focus();
                        created_button.set_sensitive(true);
                        created_button.set_label(if move_sources {
                            "Move here"
                        } else {
                            "Copy here"
                        });
                    }
                }
            });
        });
        let activate_confirm = confirm.clone();
        field.connect_activate(move |_| activate_confirm.emit_clicked());
        let escape = gtk::EventControllerKey::new();
        let escape_layer = layer.clone();
        let escape_overlay = window_overlay;
        let escape_root = blurred_root;
        let escape_creating = creating_destination;
        escape.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                if escape_creating.get() {
                    return glib::Propagation::Stop;
                }
                dismiss_modal_layer(&escape_layer, &escape_overlay, escape_root.as_ref());
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        layer.add_controller(escape);

        refresh_transfer_suggestions(&field, &suggestions, &generation, base);
        field.grab_focus();
    }

    fn show_file_operation_progress(
        self: &Rc<Self>,
        total: usize,
        icon: &str,
        title_text: &str,
        subtitle_text: &str,
    ) {
        self.dismiss_delete_progress();
        let Some(window_overlay) = self
            .overlay
            .root()
            .and_downcast::<gtk::Window>()
            .and_then(|window| window.child())
            .and_downcast::<gtk::Overlay>()
        else {
            return;
        };
        let blurred_root = window_overlay.child().and_downcast::<BlurBin>();
        if let Some(root) = blurred_root.as_ref() {
            root.set_blurred(true);
        }

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.add_css_class("transfer-dialog");
        content.add_css_class("delete-progress-dialog");
        content.set_halign(gtk::Align::Center);
        content.set_valign(gtk::Align::Center);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        header.add_css_class("transfer-header");
        let symbol = gtk::CenterBox::new();
        symbol.add_css_class("transfer-symbol");
        symbol.set_center_widget(Some(&crate::assets::primary_icon(icon, 20)));
        let heading = gtk::Box::new(gtk::Orientation::Vertical, 1);
        let title = gtk::Label::new(Some(title_text));
        title.add_css_class("transfer-title");
        title.set_xalign(0.0);
        let subtitle = gtk::Label::new(Some(subtitle_text));
        subtitle.add_css_class("transfer-subtitle");
        subtitle.set_xalign(0.0);
        heading.append(&title);
        heading.append(&subtitle);
        header.append(&symbol);
        header.append(&heading);
        content.append(&header);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
        body.add_css_class("transfer-body");
        let status = gtk::Label::new(Some(&format!("0 of {total} items")));
        status.add_css_class("delete-progress-status");
        status.set_xalign(0.0);
        let progress = gtk::ProgressBar::new();
        progress.add_css_class("delete-progress-bar");
        progress.set_fraction(0.0);
        body.append(&status);
        body.append(&progress);
        content.append(&body);

        let (telemetry, eta) = if icon == crate::assets::icons::COPY {
            content.add_css_class("transfer-hud");
            let tbox = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            tbox.add_css_class("transfer-telemetry-box");
            let tlabel = gtk::Label::new(Some("Preparing transfer…"));
            tlabel.add_css_class("transfer-speed-readout");
            tlabel.set_xalign(0.0);
            let elabel = gtk::Label::new(Some("Estimating time remaining…"));
            elabel.add_css_class("transfer-eta-readout");
            elabel.set_xalign(1.0);
            elabel.set_hexpand(true);
            tbox.append(&tlabel);
            tbox.append(&elabel);
            body.append(&tbox);
            (Some(tlabel), Some(elabel))
        } else {
            (None, None)
        };

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.add_css_class("transfer-actions");
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("transfer-cancel");
        actions.append(&spacer);
        actions.append(&cancel);
        content.append(&actions);

        let layer = modal_layer(&content);
        window_overlay.add_overlay(&layer);
        if telemetry.is_some() {
            let weak = Rc::downgrade(self);
            progress.add_tick_callback(move |_, _| {
                let Some(state) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                state.refresh_transfer_telemetry();
                glib::ControlFlow::Continue
            });
        }
        self.delete_progress.replace(Some(DeleteProgressView {
            layer,
            overlay: window_overlay,
            blurred_root,
            progress,
            status,
            telemetry,
            eta,
            last_sample: RefCell::new((Instant::now(), 0)),
            smoothed_speed: Cell::new(0.0),
            bytes_transferred: Cell::new(0),
            bytes_copied: Cell::new(0),
            total_bytes: Cell::new(None),
        }));
        let browser = self.browser.clone();
        cancel.connect_clicked(move |_| browser.cancel_file_operation());
        let escape = gtk::EventControllerKey::new();
        let escape_browser = self.browser.clone();
        escape.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                escape_browser.cancel_file_operation();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        if let Some(progress) = self.delete_progress.borrow().as_ref() {
            progress.layer.add_controller(escape);
        }
        cancel.grab_focus();
    }

    fn update_delete_progress(&self, completed: usize, total: usize) {
        let progress_view = self.delete_progress.borrow();
        let Some(view) = progress_view.as_ref() else {
            return;
        };
        view.status
            .set_text(&format!("{completed} of {total} items"));
        view.progress
            .set_fraction(completed as f64 / total.max(1) as f64);
    }

    fn refresh_transfer_telemetry(&self) {
        let progress_view = self.delete_progress.borrow();
        let Some(view) = progress_view
            .as_ref()
            .filter(|view| view.telemetry.is_some())
        else {
            return;
        };
        let now = Instant::now();
        let (prev_time, prev_bytes) = *view.last_sample.borrow();
        let dt = now.duration_since(prev_time).as_secs_f64();
        if dt < 0.25 {
            return;
        }
        let bytes_copied = view.bytes_copied.get();
        let bytes_transferred = view.bytes_transferred.get();
        let total_bytes = view.total_bytes.get();
        if total_bytes.is_none() {
            view.progress.pulse();
        }
        {
            let inst_speed = (bytes_copied.saturating_sub(prev_bytes) as f64) / dt;
            let current_speed = view.smoothed_speed.get();
            let new_speed = if inst_speed == 0.0 || current_speed <= 0.0 {
                inst_speed
            } else {
                current_speed * 0.7 + inst_speed * 0.3
            };
            view.smoothed_speed.set(new_speed);
            view.last_sample.replace((now, bytes_copied));
        }

        let speed = view.smoothed_speed.get();
        if let Some(telemetry_label) = view.telemetry.as_ref() {
            if speed > 1024.0 {
                telemetry_label.set_text(&format!(
                    "⚡ {}/s",
                    crate::ui::formatting::format_size(speed as u64)
                ));
            } else if bytes_copied > 0 {
                telemetry_label.set_text("Waiting for data…");
            } else {
                telemetry_label.set_text("Preparing transfer…");
            }
        }

        if let Some(eta_label) = view.eta.as_ref() {
            if total_bytes.is_none() {
                eta_label.set_text("Total size unavailable");
            } else if total_bytes.is_some_and(|total| bytes_transferred >= total) {
                eta_label.set_text("Finishing transfer…");
            } else if speed > 1024.0
                && let Some(total_b) = total_bytes.filter(|&b| b > bytes_transferred)
            {
                let remaining_bytes = total_b - bytes_transferred;
                eta_label.set_text(&crate::ui::formatting::format_transfer_eta(
                    remaining_bytes,
                    speed,
                ));
            } else if speed > 1024.0 {
                eta_label.set_text("Transfer in progress");
            } else {
                eta_label.set_text("Estimating time remaining…");
            }
        }
    }

    fn update_transfer_progress(
        &self,
        completed: usize,
        total: usize,
        bytes_transferred: u64,
        bytes_copied: u64,
        total_bytes: Option<u64>,
    ) {
        let progress_view = self.delete_progress.borrow();
        let Some(view) = progress_view.as_ref() else {
            return;
        };
        view.bytes_transferred.set(bytes_transferred);
        view.bytes_copied.set(bytes_copied);
        view.total_bytes.set(total_bytes);
        if let Some(total_b) = total_bytes.filter(|&b| b > 0) {
            let pct =
                ((bytes_transferred as f64 / total_b as f64) * 100.0).clamp(0.0, 100.0) as u32;
            view.status.set_text(&format!(
                "{} of {} ({completed} of {total} items · {pct}%)",
                crate::ui::formatting::format_size(bytes_transferred),
                crate::ui::formatting::format_size(total_b),
            ));
            view.progress
                .set_fraction((bytes_transferred as f64 / total_b as f64).clamp(0.0, 1.0));
        } else if bytes_transferred > 0 {
            view.status.set_text(&format!(
                "{completed} of {total} items ({})",
                crate::ui::formatting::format_size(bytes_transferred)
            ));
            view.progress.pulse();
        } else {
            view.status
                .set_text(&format!("{completed} of {total} items"));
            view.progress.pulse();
        }
    }

    fn dismiss_delete_progress(&self) {
        let Some(view) = self.delete_progress.take() else {
            return;
        };
        dismiss_modal_layer(&view.layer, &view.overlay, view.blurred_root.as_ref());
    }

    fn load_trash_summary(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let trash = gio::File::for_uri("trash:///");
            match summarize_trash(&trash).await {
                Ok(summary) if !summary.entries.is_empty() => {
                    if let Some(state) = weak.upgrade() {
                        state.show_empty_trash_confirmation(summary);
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    if let Some(state) = weak.upgrade() {
                        show_error_dialog(
                            &state.overlay,
                            "Unable to read Trash",
                            &error.to_string(),
                        );
                    }
                }
            }
        });
    }

    fn show_empty_trash_confirmation(self: &Rc<Self>, summary: TrashSummary) {
        let Some(window_overlay) = self
            .overlay
            .root()
            .and_downcast::<gtk::Window>()
            .and_then(|window| window.child())
            .and_downcast::<gtk::Overlay>()
        else {
            return;
        };
        let blurred_root = window_overlay.child().and_downcast::<BlurBin>();
        if let Some(root) = blurred_root.as_ref() {
            root.set_blurred(true);
        }

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.add_css_class("delete-confirmation");
        content.add_css_class("delete-confirmation-content");
        content.set_halign(gtk::Align::Center);
        content.set_valign(gtk::Align::Center);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        header.add_css_class("delete-confirmation-header");
        let symbol = gtk::CenterBox::new();
        symbol.add_css_class("delete-confirmation-symbol");
        symbol.set_size_request(40, 40);
        symbol.set_center_widget(Some(&crate::assets::danger_icon(
            crate::assets::icons::TRASH,
            21,
        )));
        let heading = gtk::Box::new(gtk::Orientation::Vertical, 1);
        heading.set_hexpand(true);
        let title = gtk::Label::new(Some("Empty Trash?"));
        title.add_css_class("delete-confirmation-title");
        title.set_xalign(0.0);
        let subtitle = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let count = gtk::Label::new(Some(&format!("{} ·", item_count_label(summary.item_count))));
        let reclaimed = gtk::Label::new(None);
        formatting::bind(&reclaimed, Value::Size(summary.total_size));
        let explanation = gtk::Label::new(Some("will be reclaimed"));
        for label in [&count, &reclaimed, &explanation] {
            label.add_css_class("delete-confirmation-subtitle");
            label.set_xalign(0.0);
            subtitle.append(label);
        }
        heading.append(&title);
        heading.append(&subtitle);
        let close = gtk::Button::new();
        close.add_css_class("delete-confirmation-close");
        close.set_tooltip_text(Some("Cancel"));
        close.set_child(Some(&crate::assets::primary_icon(
            crate::assets::icons::X,
            16,
        )));
        header.append(&symbol);
        header.append(&heading);
        header.append(&close);
        content.append(&header);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.add_css_class("delete-confirmation-body");
        let explanation = gtk::Label::new(Some(
            "Everything in Trash will be permanently deleted. This action cannot be undone.",
        ));
        explanation.add_css_class("delete-confirmation-explanation");
        explanation.set_wrap(true);
        explanation.set_xalign(0.0);
        body.append(&explanation);
        content.append(&body);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.add_css_class("delete-confirmation-actions");
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("delete-confirmation-cancel");
        let empty = gtk::Button::with_label("Empty Trash");
        empty.add_css_class("delete-confirmation-delete");
        actions.append(&spacer);
        actions.append(&cancel);
        actions.append(&empty);
        content.append(&actions);

        let layer = modal_layer(&content);
        window_overlay.add_overlay(&layer);
        let cancel_layer = layer.clone();
        let cancel_overlay = window_overlay.clone();
        let cancel_root = blurred_root.clone();
        cancel.connect_clicked(move |_| {
            dismiss_modal_layer(&cancel_layer, &cancel_overlay, cancel_root.as_ref());
        });
        let close_layer = layer.clone();
        let close_overlay = window_overlay.clone();
        let close_root = blurred_root.clone();
        close.connect_clicked(move |_| {
            dismiss_modal_layer(&close_layer, &close_overlay, close_root.as_ref());
        });
        let empty_layer = layer.clone();
        let empty_overlay = window_overlay.clone();
        let empty_root = blurred_root.clone();
        let browser = self.browser.clone();
        empty.connect_clicked(move |_| {
            dismiss_modal_layer(&empty_layer, &empty_overlay, empty_root.as_ref());
            browser.delete(summary.entries.clone(), true);
        });
        let escape = gtk::EventControllerKey::new();
        let escape_layer = layer.clone();
        let escape_overlay = window_overlay;
        let escape_root = blurred_root;
        escape.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                dismiss_modal_layer(&escape_layer, &escape_overlay, escape_root.as_ref());
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        layer.add_controller(escape);
        cancel.grab_focus();
    }

    fn show_delete_confirmation(self: &Rc<Self>, entries: Vec<FileEntry>, permanent: bool) {
        if entries.is_empty() {
            return;
        }
        if permanent && !super::theme::ThemeManager::shared().confirm_permanent_delete() {
            self.browser.delete(entries, true);
            return;
        }
        let Some(window_overlay) = self
            .overlay
            .root()
            .and_downcast::<gtk::Window>()
            .and_then(|window| window.child())
            .and_downcast::<gtk::Overlay>()
        else {
            return;
        };
        let blurred_root = window_overlay.child().and_downcast::<BlurBin>();
        if let Some(root) = blurred_root.as_ref() {
            root.set_blurred(true);
        }

        let count = entries.len();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.add_css_class("delete-confirmation");
        content.add_css_class("delete-confirmation-content");
        content.set_halign(gtk::Align::Center);
        content.set_valign(gtk::Align::Center);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        header.add_css_class("delete-confirmation-header");
        let symbol = gtk::CenterBox::new();
        symbol.add_css_class("delete-confirmation-symbol");
        symbol.set_size_request(40, 40);
        symbol.set_hexpand(false);
        let symbol_icon = crate::assets::danger_icon(crate::assets::icons::TRASH, 21);
        symbol.set_center_widget(Some(&symbol_icon));
        let heading = gtk::Box::new(gtk::Orientation::Vertical, 1);
        heading.set_hexpand(true);
        let question = gtk::Label::new(Some(&if permanent {
            format!("Permanently delete {}?", item_count_label(count))
        } else {
            format!("Move {} to trash?", item_count_label(count))
        }));
        question.add_css_class("delete-confirmation-title");
        question.set_xalign(0.0);
        let subtitle = gtk::Label::new(Some(&entry_kind_summary(&entries)));
        subtitle.add_css_class("delete-confirmation-subtitle");
        subtitle.set_xalign(0.0);
        heading.append(&question);
        heading.append(&subtitle);
        let close = gtk::Button::new();
        close.add_css_class("delete-confirmation-close");
        close.set_tooltip_text(Some("Cancel"));
        close.set_child(Some(&crate::assets::text_icon(crate::assets::icons::X, 16)));
        header.append(&symbol);
        header.append(&heading);
        header.append(&close);
        content.append(&header);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.add_css_class("delete-confirmation-body");
        let files = gtk::Box::new(gtk::Orientation::Vertical, 3);
        files.add_css_class("delete-confirmation-files");
        for entry in &entries {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.add_css_class("delete-confirmation-file");
            let icon = crate::assets::primary_icon(entry_icon(entry), 16);
            let name = gtk::Label::new(Some(&entry.display_name));
            name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            name.set_hexpand(true);
            name.set_xalign(0.0);
            name.set_tooltip_text(Some(&entry.location.display_path()));
            let metadata = gtk::Label::new(None);
            bind_entry_size(
                &metadata,
                Some(entry),
                if entry.is_directory() {
                    "Folder"
                } else {
                    "—"
                },
            );
            metadata.add_css_class("delete-confirmation-file-metadata");
            row.append(&icon);
            row.append(&name);
            row.append(&metadata);
            files.append(&row);
        }
        let file_scroller = gtk::ScrolledWindow::builder()
            .child(&files)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(if count > 10 {
                gtk::PolicyType::Automatic
            } else {
                gtk::PolicyType::Never
            })
            .max_content_height(256)
            .propagate_natural_height(true)
            .build();
        file_scroller.add_css_class("delete-confirmation-list");
        body.append(&file_scroller);
        let explanation = gtk::Label::new(Some(if permanent {
            "These items will be permanently deleted. This action cannot be undone."
        } else {
            "The items will be moved to trash. You can restore them later."
        }));
        explanation.add_css_class("delete-confirmation-explanation");
        explanation.set_wrap(true);
        explanation.set_xalign(0.0);
        body.append(&explanation);
        content.append(&body);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.add_css_class("delete-confirmation-actions");
        let action_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        action_spacer.set_hexpand(true);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("delete-confirmation-cancel");
        let confirm_label = if permanent {
            format!("Permanently delete {}", item_count_label(count))
        } else {
            format!("Move {}", item_count_label(count))
        };
        let confirm_content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        confirm_content.append(&crate::assets::danger_icon(crate::assets::icons::TRASH, 15));
        confirm_content.append(&gtk::Label::new(Some(&confirm_label)));
        let confirm = gtk::Button::builder().child(&confirm_content).build();
        confirm.add_css_class("delete-confirmation-delete");
        actions.append(&action_spacer);
        actions.append(&cancel);
        actions.append(&confirm);
        content.append(&actions);

        let layer = modal_layer(&content);
        window_overlay.add_overlay(&layer);
        let cancelled_layer = layer.clone();
        let cancelled_overlay = window_overlay.clone();
        let cancelled_root = blurred_root.clone();
        cancel.connect_clicked(move |_| {
            dismiss_modal_layer(
                &cancelled_layer,
                &cancelled_overlay,
                cancelled_root.as_ref(),
            );
        });
        let closed_layer = layer.clone();
        let closed_overlay = window_overlay.clone();
        let closed_root = blurred_root.clone();
        close.connect_clicked(move |_| {
            dismiss_modal_layer(&closed_layer, &closed_overlay, closed_root.as_ref());
        });
        let confirmed_layer = layer.clone();
        let confirmed_overlay = window_overlay.clone();
        let confirmed_root = blurred_root.clone();
        let browser = self.browser.clone();
        confirm.connect_clicked(move |_| {
            dismiss_modal_layer(
                &confirmed_layer,
                &confirmed_overlay,
                confirmed_root.as_ref(),
            );
            browser.delete(entries.clone(), permanent);
        });
        let escape = gtk::EventControllerKey::new();
        let escaped_layer = layer.clone();
        let escaped_overlay = window_overlay;
        let escaped_root = blurred_root;
        escape.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                dismiss_modal_layer(&escaped_layer, &escaped_overlay, escaped_root.as_ref());
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        layer.add_controller(escape);
        if permanent {
            cancel.grab_focus();
        } else {
            confirm.grab_focus();
        }
    }

    fn show_folder_properties(self: &Rc<Self>, location: &Location) {
        self.show_properties(location.clone(), None);
    }

    fn show_entry_properties(self: &Rc<Self>, entry: FileEntry) {
        self.show_properties(entry.location.clone(), Some(entry));
    }

    fn show_properties(self: &Rc<Self>, location: Location, entry: Option<FileEntry>) {
        let Some(window_overlay) = self
            .overlay
            .root()
            .and_downcast::<gtk::Window>()
            .and_then(|window| window.child())
            .and_downcast::<gtk::Overlay>()
        else {
            return;
        };
        let blurred_root = window_overlay.child().and_downcast::<BlurBin>();
        if let Some(root) = blurred_root.as_ref() {
            root.set_blurred(true);
        }
        let is_directory = entry.as_ref().is_none_or(FileEntry::is_directory);
        let name = entry
            .as_ref()
            .map(|entry| entry.display_name.clone())
            .unwrap_or_else(|| location.display_name());
        let icon_name = entry
            .as_ref()
            .map(entry_icon)
            .unwrap_or(crate::assets::icons::FOLDER);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.add_css_class("properties-dialog");
        content.add_css_class("properties-content");
        content.set_halign(gtk::Align::Center);
        content.set_valign(gtk::Align::Center);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        header.add_css_class("properties-header");
        let icon = crate::assets::primary_icon(icon_name, 30);
        icon.add_css_class("properties-icon");
        let heading = gtk::Box::new(gtk::Orientation::Vertical, 1);
        heading.set_hexpand(true);
        let title = gtk::Label::new(Some(&name));
        title.add_css_class("properties-title");
        title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        title.set_xalign(0.0);
        let kind_text = entry
            .as_ref()
            .map(entry_type_label)
            .unwrap_or(if is_directory { "Folder" } else { "File" });
        let kind = gtk::Label::new(Some(kind_text));
        kind.add_css_class("properties-kind");
        kind.set_xalign(0.0);
        heading.append(&title);
        heading.append(&kind);
        let close = gtk::Button::new();
        close.add_css_class("properties-close");
        close.set_tooltip_text(Some("Close properties"));
        close.set_child(Some(&crate::assets::primary_icon(
            crate::assets::icons::X,
            15,
        )));
        header.append(&icon);
        header.append(&heading);
        header.append(&close);
        content.append(&header);

        let details = gtk::Box::new(gtk::Orientation::Vertical, 0);
        details.add_css_class("properties-details");
        let location_value = properties_row(&details, "LOCATION", &compact_display_path(&location));
        location_value.set_tooltip_text(Some(&location.display_path()));
        let trash_root = is_trash_root(&location);
        let size = properties_row(&details, "SIZE", "—");
        if trash_root {
            formatting::clear(&size, "Calculating…");
        } else if let Some(crate::model::MetadataValue::Known(bytes)) =
            entry.as_ref().map(|entry| &entry.size)
        {
            formatting::bind(&size, Value::Size(*bytes));
        } else {
            formatting::clear(&size, "—");
        }
        let modified = properties_row(&details, "MODIFIED", "—");
        bind_entry_modified(&modified, entry.as_ref(), "—");
        let opens_with = properties_row(&details, "OPENS WITH", "—");
        let hidden = properties_row(
            &details,
            "HIDDEN",
            if name.starts_with('.') { "Yes" } else { "No" },
        );
        let pinned_label = properties_row(&details, "PINNED", "No");
        content.append(&details);

        let permissions = gtk::Box::new(gtk::Orientation::Vertical, 8);
        permissions.add_css_class("properties-permissions");
        let permissions_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let permissions_title = gtk::Label::new(Some("PERMISSIONS"));
        permissions_title.add_css_class("properties-section-title");
        permissions_title.set_xalign(0.0);
        permissions_title.set_hexpand(true);
        let permissions_mode = gtk::Label::new(Some("—"));
        permissions_mode.add_css_class("properties-mode");
        permissions_header.append(&permissions_title);
        permissions_header.append(&permissions_mode);
        permissions.append(&permissions_header);
        let owner = permission_row(&permissions, "Owner");
        let group = permission_row(&permissions, "Group");
        let others = permission_row(&permissions, "Others");

        let exec_check = if !is_directory {
            let check = gtk::CheckButton::builder()
                .label("Allow executing file as program")
                .build();
            check.add_css_class("properties-exec-check");
            permissions.append(&check);
            Some(check)
        } else {
            None
        };
        content.append(&permissions);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.add_css_class("properties-actions");
        let open = properties_action(crate::assets::icons::EXTERNAL_LINK, "Open");
        let rename = properties_action(crate::assets::icons::PENCIL, "Rename");
        rename.set_sensitive(entry.is_some());
        let pin = properties_action(crate::assets::icons::PIN, "Add to Favorites");
        if is_directory && !is_trash_location(&location) {
            pin.set_sensitive(true);
            pin.set_tooltip_text(Some("Add this folder to Favorites in the sidebar"));
            let weak = Rc::downgrade(self);
            let pin_loc = location.clone();
            let pin_name = name.clone();
            let pinned_text = pinned_label.clone();
            pin.connect_clicked(move |btn| {
                if let Some(state) = weak.upgrade()
                    && let Some(handler) = state.pin_handler.borrow().as_ref()
                {
                    handler(pin_loc.clone(), pin_name.clone());
                    btn.set_label("Added");
                    btn.set_sensitive(false);
                    pinned_text.set_text("Yes");
                }
            });
        } else {
            pin.set_sensitive(false);
            pin.set_tooltip_text(Some("Only folders can be added to Favorites"));
        }
        let copy_path = properties_action(crate::assets::icons::COPY, "Copy path");
        actions.append(&open);
        actions.append(&rename);
        actions.append(&pin);
        actions.append(&copy_path);
        content.append(&actions);

        let layer = modal_layer(&content);
        window_overlay.add_overlay(&layer);
        let closing_layer = layer.clone();
        let closing_overlay = window_overlay.clone();
        let closing_root = blurred_root.clone();
        close.connect_clicked(move |_| {
            dismiss_modal_layer(&closing_layer, &closing_overlay, closing_root.as_ref());
        });
        let opening_layer = layer.clone();
        let opening_overlay = window_overlay.clone();
        let opening_root = blurred_root.clone();
        let opening_location = location.clone();
        open.connect_clicked(move |_| {
            open_location(&opening_location, &opening_layer);
            dismiss_modal_layer(&opening_layer, &opening_overlay, opening_root.as_ref());
        });
        let renamed_layer = layer.clone();
        let renamed_overlay = window_overlay.clone();
        let renamed_root = blurred_root.clone();
        let weak = Rc::downgrade(self);
        rename.connect_clicked(move |_| {
            dismiss_modal_layer(&renamed_layer, &renamed_overlay, renamed_root.as_ref());
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                if let Some(state) = weak.upgrade() {
                    state.begin_rename();
                }
            });
        });
        let copied_location = location.clone();
        copy_path.connect_clicked(move |button| {
            if let Some(display) = gtk::gdk::Display::default() {
                display
                    .clipboard()
                    .set_text(&copied_location.display_path());
                button.set_label("Copied");
            }
        });
        let escape = gtk::EventControllerKey::new();
        let escaped_layer = layer.clone();
        let escaped_overlay = window_overlay.clone();
        let escaped_root = blurred_root.clone();
        escape.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                dismiss_modal_layer(&escaped_layer, &escaped_overlay, escaped_root.as_ref());
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        layer.add_controller(escape);
        layer.grab_focus();

        let updating_exec = Rc::new(Cell::new(false));
        if let Some(check) = exec_check.as_ref() {
            let path_for_exec = location.native_path().map(Path::to_path_buf);
            let owner_clone = owner.clone();
            let group_clone = group.clone();
            let others_clone = others.clone();
            let mode_label = permissions_mode.clone();
            let updating = updating_exec.clone();
            check.connect_toggled(move |btn| {
                if updating.get() {
                    return;
                }
                let Some(path) = path_for_exec.as_ref() else {
                    return;
                };
                let is_active = btn.is_active();
                let Ok(metadata) = std::fs::metadata(path) else {
                    return;
                };
                let current_mode = metadata.permissions().mode();
                let new_mode = if is_active {
                    current_mode | 0o111
                } else {
                    current_mode & !0o111
                };
                let mut perms = metadata.permissions();
                perms.set_mode(new_mode);
                if std::fs::set_permissions(path, perms).is_ok() {
                    mode_label.set_text(&format_permissions(new_mode));
                    set_permission_row(&owner_clone, new_mode, 6);
                    set_permission_row(&group_clone, new_mode, 3);
                    set_permission_row(&others_clone, new_mode, 0);
                } else {
                    updating.set(true);
                    btn.set_active(!is_active);
                    updating.set(false);
                }
            });
        }

        if trash_root {
            let weak_size = size.downgrade();
            glib::MainContext::default().spawn_local(async move {
                let summary = summarize_trash(&gio::File::for_uri("trash:///")).await;
                let Some(size) = weak_size.upgrade() else {
                    return;
                };
                match summary {
                    Ok(summary) => {
                        formatting::bind(&size, Value::Size(summary.total_size));
                        size.set_tooltip_text(Some(&item_count_label(summary.item_count)));
                    }
                    Err(_) => formatting::clear(&size, "Unavailable"),
                }
            });
        }

        let file = gio_file_for_location(&location);
        glib::MainContext::default().spawn_local(async move {
            let Ok(info) = file
                .query_info_future(
                    "standard::content-type,standard::is-hidden,standard::size,time::modified,unix::mode,owner::user,owner::group",
                    gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                    glib::Priority::DEFAULT,
                )
                .await
            else {
                return;
            };
            bind_properties_metadata(&size, &modified, &info, is_directory);
            hidden.set_text(if info.is_hidden() { "Yes" } else { "No" });
            if let Some(content_type) = info.content_type() {
                kind.set_text(&gio::content_type_get_description(&content_type));
                if let Some(app) = gio::AppInfo::default_for_type(&content_type, false) {
                    opens_with.set_text(&app.display_name());
                }
            }
            let mode = info.attribute_uint32("unix::mode");
            if mode != 0 {
                permissions_mode.set_text(&format_permissions(mode));
                set_permission_row(&owner, mode, 6);
                set_permission_row(&group, mode, 3);
                set_permission_row(&others, mode, 0);
                if let Some(check) = exec_check.as_ref() {
                    updating_exec.set(true);
                    check.set_active((mode & 0o111) != 0);
                    updating_exec.set(false);
                }
            }
            owner.0.set_text(info.attribute_string("owner::user").as_deref().unwrap_or("—"));
            group.0.set_text(info.attribute_string("owner::group").as_deref().unwrap_or("—"));
        });
    }

    fn begin_rename(self: &Rc<Self>) -> bool {
        self.cancel_new_folder();
        self.sync_mode_selection();
        let Some((depth, source_position, entry)) = self.browser.rename_item() else {
            return false;
        };
        if self.mode_views.borrow().mode() != BrowserMode::Columns {
            return self
                .mode_views
                .borrow()
                .begin_rename(depth, source_position, &entry);
        }
        self.cancel_rename();
        let columns = self.columns.borrow();
        let Some(column) = columns.get(depth) else {
            return false;
        };
        let Some(filtered_position) = filtered_position_for_source(column, source_position) else {
            return false;
        };
        let row = column.bound_rows.borrow().iter().find_map(|bound| {
            let item = bound.item.upgrade()?;
            (item.position() == filtered_position).then(|| bound.row.upgrade())?
        });
        let Some(row) = row else {
            return false;
        };
        let Some(icon) = row.first_child() else {
            return false;
        };
        let Some(label) = icon.next_sibling().and_downcast::<gtk::Label>() else {
            return false;
        };
        let Some(field) = label.next_sibling().and_downcast::<gtk::Entry>() else {
            return false;
        };
        let Some(spacer) = field.next_sibling().and_downcast::<gtk::Box>() else {
            return false;
        };
        field.remove_css_class("error");
        field.set_tooltip_text(None);
        field.set_sensitive(true);
        field.set_text(&entry.display_name);
        label.set_visible(false);
        spacer.set_visible(false);
        field.set_visible(true);
        field.grab_focus();
        field.select_region(0, rename_stem_end(&entry.display_name));
        self.active_rename.replace(Some(ActiveRename {
            entry,
            field,
            label,
            spacer,
        }));
        true
    }

    fn cancel_rename(&self) -> bool {
        if self.mode_views.borrow().cancel_rename() {
            return true;
        }
        let Some(rename) = self.active_rename.take() else {
            return false;
        };
        rename.field.remove_css_class("error");
        rename.field.set_tooltip_text(None);
        rename.field.set_visible(false);
        rename.field.set_sensitive(true);
        rename.label.set_visible(true);
        rename.spacer.set_visible(true);
        true
    }

    pub fn advance_rename(self: &Rc<Self>, direction: i32) -> bool {
        let active_in_columns = self.active_rename.borrow().is_some();
        let active_in_modes = self.mode_views.borrow().rename_is_active();
        if !active_in_columns && !active_in_modes {
            return false;
        }
        if active_in_modes {
            self.mode_views.borrow().submit_rename();
        } else if let Some(active) = self.active_rename.borrow().as_ref() {
            self.submit_rename(&active.field.clone());
        }
        self.browser.move_selection(direction);
        let weak_self = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(state) = weak_self.upgrade() {
                state.begin_rename();
            }
        });
        true
    }

    fn submit_rename(self: &Rc<Self>, field: &gtk::Entry) {
        let mut active = self.active_rename.borrow_mut();
        let Some(rename) = active.as_mut().filter(|rename| rename.field == *field) else {
            return;
        };
        let new_name = field.text().to_string();
        if new_name == rename.entry.display_name {
            drop(active);
            self.cancel_rename();
            self.browser.focus_active();
            return;
        }
        field.remove_css_class("error");
        field.set_tooltip_text(None);
        field.set_sensitive(false);
        self.browser.rename(rename.entry.clone(), new_name);
    }

    fn begin_location_edit(&self) {
        self.clear_location_error();
        self.location_stack.set_visible_child_name("entry");
        self.location_entry.grab_focus();
        self.location_entry.select_region(0, -1);
    }

    fn cancel_location_edit(&self) {
        self.restore_location_text();
        self.clear_location_error();
        self.location_stack.set_visible_child_name("breadcrumbs");
        self.browser.focus_active();
    }

    fn submit_location(self: &Rc<Self>) {
        let input = self.location_entry.text();
        match self.browser.navigate_input(input.as_str()) {
            Ok(()) => {
                self.clear_location_error();
                self.location_stack.set_visible_child_name("breadcrumbs");
                self.browser.focus_active();
            }
            Err(error) => {
                self.location_entry.add_css_class("error");
                self.location_error.set_text(&error.to_string());
                self.location_error.set_visible(true);
                self.location_entry.grab_focus();
            }
        }
    }

    fn restore_location_text(&self) {
        if let Some(location) = self.browser.active_location() {
            self.location_entry.set_text(&location.display_path());
        }
    }

    fn sync_active_location(self: &Rc<Self>) {
        if let Some(location) = self.browser.active_location() {
            self.set_location(&location);
        }
    }

    fn set_location(self: &Rc<Self>, location: &Location) {
        self.location_entry.set_text(&location.display_path());
        while let Some(child) = self.breadcrumbs.first_child() {
            self.breadcrumbs.remove(&child);
        }

        let home = Location::local(glib::home_dir());
        let mut locations = location.breadcrumbs();
        if let Some(home_index) = locations.iter().position(|crumb| crumb == &home) {
            locations.drain(..home_index);
        }
        let starts_at_root = locations
            .first()
            .and_then(Location::native_path)
            .is_some_and(|path| path == Path::new("/"));
        let last = locations.len().saturating_sub(1);
        for (index, crumb) in locations.into_iter().enumerate() {
            if index > 0 && !(starts_at_root && index == 1) {
                let separator = crate::assets::text_icon(crate::assets::icons::CHEVRON_RIGHT, 13);
                separator.add_css_class("breadcrumb-separator");
                self.breadcrumbs.append(&separator);
            }

            let label = if crumb == home {
                "Home".to_owned()
            } else {
                crumb.display_name()
            };
            if index == last {
                let current = gtk::Box::new(gtk::Orientation::Horizontal, 2);
                current.add_css_class("current-breadcrumb");
                let current_label = gtk::Label::new(Some(&label));
                current_label.add_css_class("breadcrumb");
                current_label.add_css_class("current");
                current_label.set_tooltip_text(Some(&crumb.display_path()));
                let copy = gtk::Button::builder().tooltip_text("Copy path").build();
                let copy_icon = crate::assets::primary_icon(crate::assets::icons::COPY, 16);
                copy.set_child(Some(&copy_icon));
                copy.add_css_class("copy-path");
                copy.set_has_frame(false);
                copy.set_cursor_from_name(Some("pointer"));
                let copied_path = location.display_path();
                let feedback_generation = Rc::new(Cell::new(0_u64));
                copy.connect_clicked(move |button| {
                    if let Some(display) = gtk::gdk::Display::default() {
                        display.clipboard().set_text(&copied_path);
                    }
                    let generation = feedback_generation.get().saturating_add(1);
                    feedback_generation.set(generation);
                    crate::assets::set_primary_icon(&copy_icon, crate::assets::icons::CHECK);
                    button.set_tooltip_text(Some("Path copied"));
                    let button = button.clone();
                    let copy_icon = copy_icon.clone();
                    let feedback_generation = feedback_generation.clone();
                    glib::timeout_add_local_once(Duration::from_secs(2), move || {
                        if feedback_generation.get() == generation {
                            crate::assets::set_primary_icon(&copy_icon, crate::assets::icons::COPY);
                            button.set_tooltip_text(Some("Copy path"));
                        }
                    });
                });
                current.append(&current_label);
                current.append(&copy);
                self.breadcrumbs.append(&current);
            } else {
                let button = gtk::Button::with_label(&label);
                button.add_css_class("breadcrumb");
                if crumb
                    .native_path()
                    .is_some_and(|path| path == Path::new("/"))
                {
                    button.add_css_class("breadcrumb-root");
                }
                button.set_has_frame(false);
                button.set_tooltip_text(Some(&crumb.display_path()));
                button.set_cursor_from_name(Some("pointer"));
                let weak = Rc::downgrade(self);
                let nav_crumb = crumb.clone();
                button.connect_clicked(move |_| {
                    if let Some(state) = weak.upgrade() {
                        state.browser.navigate(nav_crumb.clone());
                    }
                });

                let breadcrumb_drop = gtk::DropTarget::new(
                    gtk::gdk::FileList::static_type(),
                    gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE,
                );
                let weak_drop = Rc::downgrade(self);
                let target_crumb = crumb.clone();
                let spring_timer = Rc::new(RefCell::new(None::<glib::SourceId>));
                let weak_spring = weak_drop.clone();
                let crumb_spring = target_crumb.clone();
                let timer_enter = spring_timer.clone();
                breadcrumb_drop.connect_enter(move |target, _, _| {
                    if let Some(btn) = target.widget() {
                        btn.add_css_class("drop-destination");
                    }
                    let weak = weak_spring.clone();
                    let nav_crumb = crumb_spring.clone();
                    let timer_handle = timer_enter.clone();
                    let source =
                        glib::timeout_add_local_once(Duration::from_millis(750), move || {
                            timer_handle.borrow_mut().take();
                            if let Some(state) = weak.upgrade() {
                                state.browser.navigate(nav_crumb);
                            }
                        });
                    if let Some(prev) = timer_enter.borrow_mut().replace(source) {
                        prev.remove();
                    }
                    file_drop_action(target)
                });
                breadcrumb_drop.connect_motion(|target, _, _| {
                    if let Some(btn) = target.widget() {
                        btn.add_css_class("drop-destination");
                    }
                    file_drop_action(target)
                });
                let timer_leave = spring_timer.clone();
                breadcrumb_drop.connect_leave(move |target| {
                    if let Some(timer) = timer_leave.borrow_mut().take() {
                        timer.remove();
                    }
                    if let Some(btn) = target.widget() {
                        btn.remove_css_class("drop-destination");
                    }
                });
                let timer_drop = spring_timer.clone();
                breadcrumb_drop.connect_drop(move |target, value, _, _| {
                    if let Some(timer) = timer_drop.borrow_mut().take() {
                        timer.remove();
                    }
                    if let Some(btn) = target.widget() {
                        btn.remove_css_class("drop-destination");
                    }
                    let Some(state) = weak_drop.upgrade() else {
                        return false;
                    };
                    transfer_dropped_files(&state, target, value, target_crumb.clone())
                });
                button.add_controller(breadcrumb_drop);

                let segment = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                segment.add_css_class("breadcrumb-segment");
                segment.append(&button);

                if let Some(native_parent) = crumb
                    .parent()
                    .and_then(|p| p.native_path().map(|np| np.to_path_buf()))
                {
                    let chevron = gtk::Button::builder()
                        .has_frame(false)
                        .tooltip_text("Sibling folders")
                        .build();
                    chevron.set_cursor_from_name(Some("pointer"));
                    chevron.add_css_class("breadcrumb-chevron");
                    let chevron_icon =
                        crate::assets::primary_icon(crate::assets::icons::CHEVRON_DOWN, 10);
                    chevron.set_child(Some(&chevron_icon));

                    let weak_nav = Rc::downgrade(self);
                    let chevron_crumb = crumb.clone();
                    chevron.connect_clicked(move |btn| {
                        let Some(state) = weak_nav.upgrade() else {
                            return;
                        };
                        let popover = gtk::Popover::builder()
                            .autohide(true)
                            .has_arrow(true)
                            .build();
                        popover.add_css_class("breadcrumb-popover");
                        popover.set_parent(btn);

                        let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
                        menu_box.add_css_class("breadcrumb-dropdown-menu");
                        let scroller = gtk::ScrolledWindow::builder()
                            .child(&menu_box)
                            .max_content_height(280)
                            .propagate_natural_height(true)
                            .hscrollbar_policy(gtk::PolicyType::Never)
                            .vscrollbar_policy(gtk::PolicyType::Automatic)
                            .build();
                        popover.set_child(Some(&scroller));

                        let weak_pop = popover.downgrade();
                        let weak_browser = Rc::downgrade(&state.browser);
                        let current_target = chevron_crumb.native_path().map(Path::to_path_buf);
                        let parent_for_worker = native_parent.clone();
                        popover.popup();
                        glib::MainContext::default().spawn_local(async move {
                            let dirs = gio::spawn_blocking(move || {
                                let mut dirs = Vec::new();
                                if let Ok(entries) = std::fs::read_dir(&parent_for_worker) {
                                    for entry in entries.flatten() {
                                        if let Ok(ft) = entry.file_type()
                                            && ft.is_dir()
                                        {
                                            let name =
                                                entry.file_name().to_string_lossy().to_string();
                                            if !name.starts_with('.') {
                                                dirs.push((name, entry.path()));
                                            }
                                        }
                                    }
                                    dirs.sort_by(|a, b| {
                                        crate::app::music_order::natural_name(&a.0, &b.0)
                                    });
                                }
                                dirs
                            })
                            .await
                            .unwrap_or_default();
                            let Some(popover_live) = weak_pop.upgrade() else {
                                return;
                            };
                            if !popover_live.is_visible() {
                                return;
                            }
                            for (name, path) in dirs {
                                let item = gtk::Button::builder().has_frame(false).build();
                                item.set_cursor_from_name(Some("pointer"));
                                item.add_css_class("breadcrumb-dropdown-item");
                                let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                                let icon =
                                    crate::assets::primary_icon(crate::assets::icons::FOLDER, 14);
                                let label = gtk::Label::new(Some(&name));
                                label.set_xalign(0.0);
                                row.append(&icon);
                                row.append(&label);
                                item.set_child(Some(&row));
                                if current_target.as_deref() == Some(path.as_path()) {
                                    item.add_css_class("current-sibling");
                                }
                                let weak_p = weak_pop.clone();
                                let weak_b = weak_browser.clone();
                                let target_loc = Location::local(path);
                                item.connect_clicked(move |_| {
                                    if let Some(p) = weak_p.upgrade() {
                                        p.popdown();
                                    }
                                    if let Some(b) = weak_b.upgrade() {
                                        b.navigate(target_loc.clone());
                                    }
                                });
                                menu_box.append(&item);
                            }
                        });
                    });
                    segment.append(&chevron);
                }
                self.breadcrumbs.append(&segment);
            }
        }
        self.location_stack.set_visible_child_name("breadcrumbs");
    }

    fn clear_location_error(&self) {
        self.location_entry.remove_css_class("error");
        self.location_error.set_visible(false);
        self.location_error.set_text("");
    }

    fn handle(self: &Rc<Self>, event: BrowserEvent) {
        match &event {
            BrowserEvent::TabStored { id } => {
                self.store_presentation(id.clone());
                return;
            }
            BrowserEvent::TabRestored { id } => {
                self.restore_presentation(id);
                return;
            }
            BrowserEvent::TabDiscarded { id } => {
                self.discard_presentation(id);
                return;
            }
            _ => {}
        }
        if matches!(
            &event,
            BrowserEvent::Reset
                | BrowserEvent::ColumnsTruncated { .. }
                | BrowserEvent::ColumnReloaded { .. }
                | BrowserEvent::EntriesInserted { .. }
                | BrowserEvent::EntriesReplaced { .. }
                | BrowserEvent::EntriesSpliced { .. }
        ) {
            cancel_source(&self.pending_peek);
            self.peek_anchor.take();
        }
        if !matches!(
            &event,
            BrowserEvent::PeekStarted { .. }
                | BrowserEvent::PeekEntriesReplaced { .. }
                | BrowserEvent::PeekFinished
                | BrowserEvent::PeekFailed { .. }
                | BrowserEvent::PeekClosed
        ) {
            self.mode_views.borrow_mut().handle(&event);
        }
        match event {
            BrowserEvent::TabStored { .. }
            | BrowserEvent::TabRestored { .. }
            | BrowserEvent::TabDiscarded { .. } => {}
            BrowserEvent::Reset => {
                self.truncate(0);
                self.clear_location_error();
                if let Some((mode, density)) = self.pending_tab_view.get() {
                    self.mode_views.borrow_mut().configure_empty(mode, density);
                }
            }
            BrowserEvent::ColumnsTruncated { len } => {
                self.truncate(len);
                self.sync_active_location();
            }
            BrowserEvent::ColumnAdded { depth, location } => {
                self.set_location(&location);
                self.clear_location_error();
                self.append_column(depth, &location);
            }
            BrowserEvent::EntriesInserted { depth, insertions } => {
                let render_started = Instant::now();
                let entry_count = insertions
                    .iter()
                    .map(|insertion| insertion.entries.len())
                    .sum();
                if let Some(column) = self.columns.borrow().get(depth).cloned() {
                    if entry_count > 0 {
                        column.presentation.show_content();
                    }
                    for insertion in insertions {
                        let items: Vec<_> = insertion
                            .entries
                            .iter()
                            .map(entry_row::EntryRowObject::from_entry)
                            .collect();
                        column.model.splice(insertion.position as u32, 0, &items);
                    }
                    let count = column.entry_count.get() + entry_count;
                    column.entry_count.set(count);
                    set_filter_placeholder(&column, count);
                    crate::metrics::mark_batch_rendered(entry_count, render_started);
                }
            }
            BrowserEvent::EntriesReplaced { depth, entries } => {
                if self.mode_views.borrow().mode() == BrowserMode::Columns
                    && let Some(column) = self.columns.borrow().get(depth).cloned()
                {
                    sync_sort_direction_header(&column.shell, &self.browser, depth);
                    if !entries.is_empty() {
                        column.presentation.show_content();
                    }
                    let items: Vec<_> = entries
                        .iter()
                        .map(entry_row::EntryRowObject::from_entry)
                        .collect();
                    let syncing = column.syncing_selection.replace(true);
                    column.model.splice(0, column.model.n_items(), &items);
                    column.syncing_selection.set(syncing);
                    column.entry_count.set(entries.len());
                    set_filter_placeholder(&column, entries.len());
                }
            }
            BrowserEvent::SortingStarted { depth } => {
                self.overlay.set_cursor_from_name(Some("wait"));
                if let Some(column) = self.columns.borrow().get(depth) {
                    column.spinner.set_tooltip_text(Some("Sorting…"));
                    column.spinner.set_visible(true);
                    column.spinner.start();
                }
            }
            BrowserEvent::SortingFinished { depth } => {
                self.overlay.set_cursor(None::<&gtk::gdk::Cursor>);
                if let Some(column) = self.columns.borrow().get(depth) {
                    column.spinner.stop();
                    column.spinner.set_visible(false);
                    column.spinner.set_tooltip_text(None);
                }
            }
            BrowserEvent::EntriesSpliced {
                depth,
                splices,
                selected,
            } => {
                if let Some(column) = self.columns.borrow().get(depth) {
                    let mut count = column.entry_count.get();
                    for splice in splices {
                        let items: Vec<_> = splice
                            .entries
                            .iter()
                            .map(entry_row::EntryRowObject::from_entry)
                            .collect();
                        column
                            .model
                            .splice(splice.position as u32, splice.removed as u32, &items);
                        count = count
                            .saturating_sub(splice.removed)
                            .saturating_add(splice.entries.len());
                    }
                    column.entry_count.set(count);
                    set_filter_placeholder(column, count);
                    set_column_selection(
                        column,
                        selected
                            .and_then(|position| filtered_position_for_source(column, position))
                            .unwrap_or(gtk::INVALID_LIST_POSITION),
                    );
                    if count == 0 {
                        column.presentation.show_empty();
                    } else {
                        column.presentation.show_content();
                    }
                }
            }
            BrowserEvent::ColumnReloaded { depth } => {
                if let Some(column) = self.columns.borrow().get(depth) {
                    column.notice.set_visible(false);
                    column.presentation.show_loading();
                    column.model.remove_all();
                    column.entry_count.set(0);
                    set_filter_placeholder(column, 0);
                }
            }
            BrowserEvent::LoadNotice { depth, message } => {
                if let Some(column) = self.columns.borrow().get(depth) {
                    super::browser_modes::set_search_notice(&column.notice, message.as_deref());
                }
            }
            BrowserEvent::LoadFinished { depth } => {
                if let Some(column) = self.columns.borrow().get(depth) {
                    column.spinner.stop();
                    column.spinner.set_visible(false);
                    if column.entry_count.get() == 0 {
                        column.presentation.show_empty();
                    } else {
                        column.presentation.show_content();
                        if column.selection.selection().is_empty() && column.selection.n_items() > 0
                        {
                            column.list.scroll_to(0, gtk::ListScrollFlags::NONE, None);
                        }
                    }
                }
            }
            BrowserEvent::LoadFailed { depth, message } => {
                if let Some(column) = self.columns.borrow().get(depth) {
                    column.spinner.stop();
                    column.spinner.set_visible(false);
                    column
                        .presentation
                        .show_error(&format!("Unable to read this directory\n{message}"));
                }
            }
            BrowserEvent::PeekStarted { location } => self.append_peek(&location),
            BrowserEvent::PeekEntriesReplaced { entries } => {
                let peek = self.peek.borrow().clone();
                if let Some(peek) = peek {
                    let items: Vec<_> = entries
                        .iter()
                        .take(self.peek_behavior.item_limit.max(1))
                        .map(entry_row::EntryRowObject::from_entry)
                        .collect();
                    peek.entry_count.set(items.len());
                    peek.model.splice(0, peek.model.n_items(), &items);
                    if !entries.is_empty() {
                        peek.presentation.show_content();
                    }
                }
            }
            BrowserEvent::PeekFinished => {
                let peek = self.peek.borrow().clone();
                if let Some(peek) = peek {
                    peek.spinner.stop();
                    peek.spinner.set_visible(false);
                    if peek.entry_count.get() == 0 {
                        peek.presentation.show_empty();
                    } else {
                        peek.presentation.show_content();
                    }
                }
            }
            BrowserEvent::PeekFailed { message } => {
                let peek = self.peek.borrow().clone();
                if let Some(peek) = peek {
                    peek.spinner.stop();
                    peek.spinner.set_visible(false);
                    peek.presentation
                        .show_error(&format!("Unable to read this directory\n{message}"));
                }
            }
            BrowserEvent::PeekClosed => self.close_peek_visual(),
            BrowserEvent::SelectionSetChanged {
                depth,
                positions,
                focused,
            } => {
                if let Some(column) = self.columns.borrow().get(depth) {
                    let filtered_positions = positions::translate_all(
                        &column.model,
                        &column.filtered_model,
                        positions.into_iter().map(|position| position as u32),
                    );
                    set_column_selections(column, &filtered_positions);
                    if let Some(focused) = filtered_position_for_source(column, focused) {
                        column
                            .list
                            .scroll_to(focused, gtk::ListScrollFlags::FOCUS, None);
                    }
                    if self.mode_views.borrow().mode() == BrowserMode::Columns {
                        column.list.grab_focus();
                    }
                }
            }
            BrowserEvent::FocusChanged { depth, position } => {
                if let Some(column) = self.columns.borrow().get(depth) {
                    if let Some(filtered_position) =
                        position.and_then(|position| filtered_position_for_source(column, position))
                    {
                        set_column_selection(column, filtered_position);
                        column
                            .list
                            .scroll_to(filtered_position, gtk::ListScrollFlags::FOCUS, None);
                    }
                    if self.mode_views.borrow().mode() == BrowserMode::Columns {
                        column.list.grab_focus();
                    }
                }
            }
            BrowserEvent::PreviewRequested { .. } | BrowserEvent::SelectionEdited => {}
            BrowserEvent::OpenRequested { location } => {
                let handler = self.open_handler.borrow().clone();
                if !handler.is_some_and(|handler| handler(location.clone())) {
                    open_location(&location, &self.overlay);
                }
            }
            BrowserEvent::RenameCompleted => {
                self.cancel_rename();
                self.browser.focus_active();
            }
            BrowserEvent::RenameFailed { message } => {
                if let Some(rename) = self.active_rename.borrow().as_ref() {
                    rename.field.set_sensitive(true);
                    rename.field.add_css_class("error");
                    rename.field.set_tooltip_text(Some(&message));
                    rename.field.grab_focus();
                }
            }
            BrowserEvent::DeletionStarted { total } => self.show_file_operation_progress(
                total,
                crate::assets::icons::TRASH,
                "Deleting items",
                "This may take a moment",
            ),
            BrowserEvent::DeletionProgress { completed, total } => {
                self.update_delete_progress(completed, total);
            }
            BrowserEvent::DeletionFinished => self.dismiss_delete_progress(),
            BrowserEvent::RestorationStarted { total } => self.show_file_operation_progress(
                total,
                crate::assets::icons::FOLDER,
                "Restoring items",
                "Items are being returned to their original locations",
            ),
            BrowserEvent::RestorationProgress { completed, total } => {
                self.update_delete_progress(completed, total);
            }
            BrowserEvent::RestorationFinished => self.dismiss_delete_progress(),
            BrowserEvent::TransferStarted { total } => {
                self.transfer_cut_generation
                    .set(self.pending_cut_generation.get());
                self.show_file_operation_progress(
                    total,
                    crate::assets::icons::COPY,
                    "Transferring items",
                    "Copying or moving files",
                );
            }
            BrowserEvent::TransferConflict {
                source,
                existing,
                reply,
            } => {
                self.show_transfer_conflict(source, existing, reply);
            }
            BrowserEvent::TransferProgress {
                completed,
                total,
                bytes_transferred,
                bytes_copied,
                total_bytes,
            } => {
                self.update_transfer_progress(
                    completed,
                    total,
                    bytes_transferred,
                    bytes_copied,
                    total_bytes,
                );
            }
            BrowserEvent::TransferItemCompleted {
                source,
                move_source,
            } => {
                if move_source {
                    self.complete_cut_transfer(std::slice::from_ref(&source));
                }
            }
            BrowserEvent::TransferFinished => {
                self.dismiss_transfer_conflict();
                self.transfer_cut_generation.set(None);
                self.dismiss_delete_progress();
            }
            BrowserEvent::ArchiveStarted { title } => self.show_file_operation_progress(
                1,
                crate::assets::icons::FILE_ARCHIVE,
                &title,
                "Hermes is processing the selected items",
            ),
            BrowserEvent::ArchiveProgress { completed, total } => {
                self.update_delete_progress(completed, total);
            }
            BrowserEvent::ArchiveFinished => self.dismiss_delete_progress(),
            BrowserEvent::OperationFailed { message } => {
                show_error_dialog(&self.overlay, "Unable to complete operation", &message);
            }
            BrowserEvent::OperationRejected { message } => {
                show_error_dialog(&self.overlay, "Operation already running", &message);
            }
            BrowserEvent::OperationCompletedWithErrors { message } => {
                show_error_dialog(&self.overlay, "Completed with errors", &message);
            }
            BrowserEvent::NavigationRejected { message } => {
                show_error_dialog(&self.overlay, "Unable to open directory", &message);
            }
        }
        self.refresh_active_path_rows();
    }

    fn sync_column_models(&self) {
        for (depth, column) in self.columns.borrow().iter().enumerate() {
            let Some(snapshot) = self.browser.column_snapshot(depth) else {
                continue;
            };
            let items: Vec<_> = snapshot
                .entries
                .iter()
                .map(entry_row::EntryRowObject::from_entry)
                .collect();
            column.model.splice(0, column.model.n_items(), &items);
            column.entry_count.set(snapshot.entries.len());
            set_filter_placeholder(column, snapshot.entries.len());
            let positions = positions::translate_all(
                &column.model,
                &column.filtered_model,
                snapshot
                    .selected_positions
                    .into_iter()
                    .map(|position| position as u32),
            );
            set_column_selections(column, &positions);
        }
    }

    fn refresh_active_path_rows(&self) {
        for (depth, column) in self.columns.borrow().iter().enumerate() {
            let active = self
                .browser
                .active_child_position(depth)
                .and_then(|position| filtered_position_for_source(column, position));
            column.bound_rows.borrow_mut().retain(|bound| {
                let (Some(item), Some(row)) = (bound.item.upgrade(), bound.row.upgrade()) else {
                    return false;
                };
                set_active_path_style(&row, active == Some(item.position()));
                true
            });
        }
    }

    fn append_column(self: &Rc<Self>, depth: usize, location: &Location) {
        let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        column.add_css_class("directory-column");
        column.set_hexpand(true);
        column.set_vexpand(true);
        let pane_motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        pane_motion.connect_enter(move |_, _, _| {
            if let Some(state) = weak.upgrade() {
                state.hovered_column.set(Some(depth));
            }
        });
        let weak = Rc::downgrade(self);
        pane_motion.connect_leave(move |_| {
            if let Some(state) = weak.upgrade()
                && state.hovered_column.get() == Some(depth)
            {
                state.hovered_column.set(None);
            }
        });
        column.add_controller(pane_motion);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.add_css_class("column-header");
        let heading = gtk::Label::new(Some(&location.display_name()));
        heading.set_xalign(0.0);
        heading.set_hexpand(true);
        heading.set_tooltip_text(Some(&location.display_path()));
        let spinner = gtk::Spinner::new();
        spinner.start();
        header.append(&heading);
        header.append(&spinner);
        let header_actions = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        header_actions.add_css_class("column-header-actions");
        header_actions.append(&super::browser_modes::view_options_button());
        header_actions.append(&column_sort_direction_toggle(&self.browser, depth));
        header_actions.append(&column_sort_menu(&self.browser, depth));

        let filter_entry = gtk::Entry::builder()
            .placeholder_text("Filter 0 items…")
            .has_frame(false)
            .hexpand(true)
            .build();
        filter_entry.add_css_class("column-filter-entry");
        let filter_icon = crate::assets::primary_icon(crate::assets::icons::FUNNEL, 16);
        let filter_control = gtk::Box::new(gtk::Orientation::Horizontal, 7);
        filter_control.add_css_class("column-filter");
        filter_control.append(&filter_icon);
        filter_control.append(&filter_entry);
        let filter_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .child(&filter_control)
            .build();
        let filter_button = gtk::ToggleButton::builder()
            .tooltip_text("Filter this pane (Ctrl+F)")
            .build();
        filter_button.set_child(Some(&crate::assets::text_icon(
            crate::assets::icons::FUNNEL,
            16,
        )));
        filter_button.add_css_class("column-header-action");
        let shown_filter = filter_revealer.clone();
        let focused_filter = filter_entry.clone();
        filter_button.connect_toggled(move |button| {
            shown_filter.set_reveal_child(button.is_active());
            if button.is_active() {
                focused_filter.grab_focus();
            } else {
                focused_filter.set_text("");
            }
        });
        header_actions.append(&filter_button);
        if depth > 0 {
            let close = gtk::Button::builder()
                .tooltip_text("Close this pane")
                .build();
            close.set_child(Some(&crate::assets::text_icon(crate::assets::icons::X, 16)));
            close.add_css_class("column-header-action");
            let weak_browser = Rc::downgrade(&self.browser);
            close.connect_clicked(move |_| {
                if let Some(browser) = weak_browser.upgrade() {
                    browser.close_column(depth);
                }
            });
            header_actions.append(&close);
        }
        header.append(&header_actions);
        column.append(&header);
        column.append(&filter_revealer);

        let entry_count = Rc::new(Cell::new(0));
        let model = gio::ListStore::new::<entry_row::EntryRowObject>();
        let filter_query = Rc::new(RefCell::new(String::new()));
        let query = filter_query.clone();
        let filter = gtk::CustomFilter::new(move |item| {
            let Some(item) = item.downcast_ref::<entry_row::EntryRowObject>() else {
                return false;
            };
            let query = query.borrow();
            item.matches_query(query.as_str())
        });
        let filtered_model = gtk::FilterListModel::new(Some(model.clone()), Some(filter.clone()));
        let selection = gtk::MultiSelection::new(Some(filtered_model.clone()));
        let syncing_selection = Rc::new(Cell::new(false));
        let modified_selection = Rc::new(Cell::new(false));
        let focused_filtered = Rc::new(Cell::new(None::<u32>));
        let weak_browser = Rc::downgrade(&self.browser);
        let source_for_selection = model.clone();
        let filtered_for_selection = filtered_model.clone();
        let syncing_selection_changed = syncing_selection.clone();
        let focused_filtered_changed = focused_filtered.clone();
        selection.connect_selection_changed(move |selection, position, count| {
            if syncing_selection_changed.get() {
                return;
            }
            let filtered_positions = bitset_positions(&selection.selection());
            let source_positions: Vec<_> = positions::translate_all(
                &filtered_for_selection,
                &source_for_selection,
                filtered_positions.iter().copied(),
            )
            .into_iter()
            .map(|position| position as usize)
            .collect();
            let changed_end = position.saturating_add(count);
            let focused = filtered_positions
                .iter()
                .rev()
                .copied()
                .find(|candidate| *candidate >= position && *candidate < changed_end)
                .or_else(|| {
                    focused_filtered_changed
                        .get()
                        .filter(|candidate| filtered_positions.contains(candidate))
                })
                .or_else(|| filtered_positions.last().copied());
            focused_filtered_changed.set(focused);
            let focused_source = focused.and_then(|position| {
                source_position_for_filtered(
                    &source_for_selection,
                    &filtered_for_selection,
                    position,
                )
            });
            if let Some(browser) = weak_browser.upgrade() {
                browser.set_selection(depth, &source_positions, focused_source);
            }
        });
        filter_entry.connect_changed(move |entry| {
            *filter_query.borrow_mut() = entry.text().to_lowercase();
            filter.changed(gtk::FilterChange::Different);
        });

        let factory = gtk::SignalListItemFactory::new();
        let bound_rows: Rc<RefCell<Vec<BoundRow>>> = Rc::new(RefCell::new(Vec::new()));
        let rows_for_setup = bound_rows.clone();
        let weak_state = Rc::downgrade(self);
        let modified_selection_for_rows = modified_selection.clone();
        let selection_for_rows = selection.clone();
        let mouse_selection_anchor = Rc::new(Cell::new(None::<u32>));
        let source_for_hover = model.clone();
        let filtered_for_hover = filtered_model.clone();
        let mouse_selection_anchor_for_background = mouse_selection_anchor.clone();
        factory.connect_setup(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.add_css_class("file-row");
            let icon = gtk::Image::new();
            icon.add_css_class("file-icon");
            icon.set_pixel_size(17);
            let label = gtk::Label::builder()
                .halign(gtk::Align::Fill)
                .xalign(0.0)
                .hexpand(false)
                .max_width_chars(24)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            let rename = gtk::Entry::new();
            rename.add_css_class("inline-rename");
            rename.set_hexpand(true);
            rename.set_visible(false);
            rename.connect_changed(|field| {
                update_basename_validation(field);
            });
            let weak_state_for_rename = weak_state.clone();
            rename.connect_activate(move |field| {
                if let Some(state) = weak_state_for_rename.upgrade() {
                    state.submit_rename(field);
                }
            });
            let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            spacer.add_css_class("file-row-spacer");
            spacer.set_hexpand(true);
            let tags = tag_dots_container("tag-dots-inline");
            let size = gtk::Label::new(None);
            size.add_css_class("file-size");
            size.set_xalign(1.0);

            let chevron = crate::assets::primary_icon(crate::assets::icons::CHEVRON_RIGHT, 15);
            chevron.add_css_class("file-chevron");
            row.append(&icon);
            row.append(&label);
            row.append(&rename);
            row.append(&spacer);
            row.append(&tags);
            row.append(&size);
            row.append(&chevron);
            let hovered_item = item.downgrade();
            let hover_state = weak_state.clone();
            let hover_source = source_for_hover.clone();
            let hover_filtered = filtered_for_hover.clone();
            super::hover::install(
                &row,
                item,
                Rc::new(move || {
                    let item = hovered_item.upgrade()?;
                    item.item()?;
                    let state = hover_state.upgrade()?;
                    let position = source_position_for_filtered(
                        &hover_source,
                        &hover_filtered,
                        item.position(),
                    )?;
                    state.browser.entry_at(depth, position)
                }),
            );
            let motion = gtk::EventControllerMotion::new();
            let list_item = item.downgrade();
            let weak_state_for_enter = weak_state.clone();
            let source_for_enter = source_for_hover.clone();
            let filtered_for_enter = filtered_for_hover.clone();
            motion.connect_enter(move |motion, _, _| {
                let (Some(list_item), Some(anchor)) = (list_item.upgrade(), motion.widget()) else {
                    return;
                };
                if let Some(state) = weak_state_for_enter.upgrade() {
                    let source_position = source_position_for_filtered(
                        &source_for_enter,
                        &filtered_for_enter,
                        list_item.position(),
                    );
                    let entry = source_position
                        .and_then(|position| state.browser.entry_at(depth, position));
                    if let Some(entry) = entry {
                        if entry.is_directory() {
                            state.schedule_peek(depth, entry.location.clone(), anchor.clone());
                        } else {
                            cancel_source(&state.pending_peek);
                            state.browser.close_peek();
                        }
                    }
                }
            });
            let weak_state_for_leave = weak_state.clone();
            motion.connect_leave(move |_| {
                if let Some(state) = weak_state_for_leave.upgrade() {
                    state.schedule_close_peek();
                }
            });
            row.add_controller(motion);

            let drag = gtk::DragSource::builder()
                .actions(gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE)
                .build();
            let weak_state_for_drag = weak_state.clone();
            let dragged_item = item.downgrade();
            let source_for_drag = source_for_hover.clone();
            let filtered_for_drag = filtered_for_hover.clone();
            drag.connect_prepare(move |source, x, y| {
                let dragged_item = dragged_item.upgrade()?;
                let state = weak_state_for_drag.upgrade()?;
                let source_position = source_position_for_filtered(
                    &source_for_drag,
                    &filtered_for_drag,
                    dragged_item.position(),
                )?;
                let entry = state.browser.entry_at(depth, source_position)?;
                let selected = state.browser.selected_entries();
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
                file_drag_content(&entries)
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
            let weak_state_for_spring = weak_state.clone();
            let spring_item = item.downgrade();
            let source_for_spring = source_for_hover.clone();
            let filtered_for_spring = filtered_for_hover.clone();
            let spring_timer_enter = spring_timer.clone();
            drop.connect_enter(move |target, _, _| {
                if let Some(row) = target.widget() {
                    row.add_css_class("drop-destination");
                }
                if let Some(accepted_item) = spring_item.upgrade()
                    && let Some(state) = weak_state_for_spring.upgrade()
                {
                    let entry = source_position_for_filtered(
                        &source_for_spring,
                        &filtered_for_spring,
                        accepted_item.position(),
                    )
                    .and_then(|position| state.browser.entry_at(depth, position));
                    if let Some(entry) = entry.filter(|e| e.is_directory()) {
                        if let Some(row) = target.widget() {
                            row.add_css_class("spring-ready");
                        }
                        let weak_state = Rc::downgrade(&state);
                        let nav_loc = entry.location.clone();
                        let timer_handle = spring_timer_enter.clone();
                        let source =
                            glib::timeout_add_local_once(Duration::from_millis(750), move || {
                                timer_handle.borrow_mut().take();
                                if let Some(state) = weak_state.upgrade() {
                                    state.browser.navigate(nav_loc);
                                }
                            });
                        if let Some(prev) = spring_timer_enter.borrow_mut().replace(source) {
                            prev.remove();
                        }
                    }
                }
                file_drop_action(target)
            });
            drop.connect_motion(|target, _, _| {
                if let Some(row) = target.widget() {
                    row.add_css_class("drop-destination");
                }
                file_drop_action(target)
            });
            let spring_timer_leave = spring_timer.clone();
            drop.connect_leave(move |target| {
                if let Some(timer) = spring_timer_leave.borrow_mut().take() {
                    timer.remove();
                }
                if let Some(row) = target.widget() {
                    row.remove_css_class("drop-destination");
                    row.remove_css_class("spring-ready");
                }
            });
            let weak_state_for_accept = weak_state.clone();
            let accepted_item = item.downgrade();
            let source_for_accept = source_for_hover.clone();
            let filtered_for_accept = filtered_for_hover.clone();
            drop.connect_accept(move |_, offered| {
                let Some(accepted_item) = accepted_item.upgrade() else {
                    return false;
                };
                let Some(state) = weak_state_for_accept.upgrade() else {
                    return false;
                };
                let entry = source_position_for_filtered(
                    &source_for_accept,
                    &filtered_for_accept,
                    accepted_item.position(),
                )
                .and_then(|position| state.browser.entry_at(depth, position));
                entry.is_some_and(|entry| {
                    entry.is_directory()
                        && offered
                            .formats()
                            .contains_type(gtk::gdk::FileList::static_type())
                })
            });
            let weak_state_for_drop = weak_state.clone();
            let dropped_item = item.downgrade();
            let source_for_drop = source_for_hover.clone();
            let filtered_for_drop = filtered_for_hover.clone();
            let spring_timer_drop = spring_timer.clone();
            drop.connect_drop(move |target, value, _, _| {
                if let Some(timer) = spring_timer_drop.borrow_mut().take() {
                    timer.remove();
                }
                if let Some(row) = target.widget() {
                    row.remove_css_class("drop-destination");
                    row.remove_css_class("spring-ready");
                }
                let Some(dropped_item) = dropped_item.upgrade() else {
                    return false;
                };
                let Some(state) = weak_state_for_drop.upgrade() else {
                    return false;
                };
                let Some(destination) = source_position_for_filtered(
                    &source_for_drop,
                    &filtered_for_drop,
                    dropped_item.position(),
                )
                .and_then(|position| state.browser.entry_at(depth, position))
                .filter(FileEntry::is_directory)
                .map(|entry| entry.location.clone()) else {
                    return false;
                };
                transfer_dropped_files(&state, target, value, destination)
            });
            row.add_controller(drop);

            let selection_click = gtk::GestureClick::new();
            selection_click.set_button(1);
            selection_click.set_propagation_phase(gtk::PropagationPhase::Bubble);
            let clicked_item = item.downgrade();
            let selection_for_click = selection_for_rows.clone();
            let selection_anchor_for_click = mouse_selection_anchor.clone();
            let modified_for_click = modified_selection_for_rows.clone();
            let weak_state_for_click = weak_state.clone();
            let source_for_click = source_for_hover.clone();
            let filtered_for_click = filtered_for_hover.clone();
            selection_click.connect_pressed(move |gesture, press_count, _, _| {
                let Some(clicked_item) = clicked_item.upgrade() else {
                    return;
                };
                let position = clicked_item.position();
                if position == gtk::INVALID_LIST_POSITION {
                    return;
                }
                let modifiers = gesture.current_event_state();
                let control = modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK);
                let shift = modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK);
                let preserve_group = !control
                    && !shift
                    && should_preserve_drag_selection(
                        selection_for_click.is_selected(position),
                        selection_for_click.selection().size(),
                    );
                modified_for_click.set(control || shift);
                if shift {
                    let anchor = selection_anchor_for_click.get().unwrap_or(position);
                    let start = anchor.min(position);
                    let count = anchor.max(position).saturating_sub(start) + 1;
                    selection_for_click.select_range(start, count, true);
                } else if control {
                    selection_anchor_for_click.set(Some(position));
                    if selection_for_click.is_selected(position) {
                        selection_for_click.unselect_item(position);
                    } else {
                        selection_for_click.select_item(position, false);
                    }
                } else {
                    selection_anchor_for_click.set(Some(position));
                    if !preserve_group {
                        selection_for_click.select_item(position, true);
                    }
                }
                if control || shift {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                }
                modified_for_click.set(false);

                let source_position =
                    source_position_for_filtered(&source_for_click, &filtered_for_click, position);
                if let (Some(state), Some(source_position)) =
                    (weak_state_for_click.upgrade(), source_position)
                {
                    if press_count == 2 {
                        state.browser.activate(depth, source_position);
                    } else if !control && !shift && !preserve_group {
                        let entry = state.browser.entry_at(depth, source_position);
                        if entry.as_ref().is_some_and(|entry| {
                            entry_responds_to_single_click(entry, state.single_click_previews.get())
                        }) {
                            state.browser.preview(depth, source_position);
                        }
                    }
                }
            });
            row.add_controller(selection_click);
            item.set_child(Some(&row));
            let weak_item = glib::WeakRef::new();
            weak_item.set(Some(item));
            let weak_row = glib::WeakRef::new();
            weak_row.set(Some(&row));
            rows_for_setup.borrow_mut().push(BoundRow {
                item: weak_item,
                row: weak_row,
            });
        });
        let source_for_bind = model.clone();
        let filtered_for_bind = filtered_model.clone();
        let weak_state_for_bind = Rc::downgrade(self);
        factory.connect_bind(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let Some(value) = item.item().and_downcast::<entry_row::EntryRowObject>() else {
                return;
            };
            let Some(row) = item.child().and_downcast::<gtk::Box>() else {
                return;
            };
            let Some(icon) = row.first_child().and_downcast::<gtk::Image>() else {
                return;
            };
            let Some(label) = icon.next_sibling().and_downcast::<gtk::Label>() else {
                return;
            };
            let Some(rename) = label.next_sibling().and_downcast::<gtk::Entry>() else {
                return;
            };
            let Some(spacer) = rename.next_sibling().and_downcast::<gtk::Box>() else {
                return;
            };
            let Some(tags) = spacer.next_sibling().and_downcast::<gtk::Box>() else {
                return;
            };
            let Some(size) = tags.next_sibling().and_downcast::<gtk::Label>() else {
                return;
            };
            let Some(chevron) = size.next_sibling().and_downcast::<gtk::Image>() else {
                return;
            };
            label.set_label(&value.display_name());
            rename.set_visible(false);
            label.set_visible(true);
            spacer.set_visible(true);
            let source_position =
                source_position_for_filtered(&source_for_bind, &filtered_for_bind, item.position());
            let state = weak_state_for_bind.upgrade();
            let browser = state.as_ref().map(|state| &state.browser);
            let entry = source_position.and_then(|position| browser?.entry_at(depth, position));
            let active = source_position.is_some_and(|position| {
                browser
                    .as_ref()
                    .and_then(|browser| browser.active_child_position(depth))
                    == Some(position)
            });
            set_active_path_style(&row, active);
            set_cut_path_style(
                &row,
                entry.as_ref().is_some_and(|entry| {
                    state
                        .as_ref()
                        .is_some_and(|state| state.cut_locations.borrow().contains(&entry.location))
                }),
            );
            let icon_size = state
                .as_ref()
                .map_or(super::browser_modes::DEFAULT_LIST_ICON_SIZE, |state| {
                    state.list_icon_size.get()
                });
            if let Some(entry) = entry.as_ref() {
                super::thumbnail::set_thumbnail_or_icon(
                    &icon,
                    entry,
                    entry_icon(entry),
                    icon_size,
                    icon_size,
                );
                icon.set_opacity(if entry.is_directory() { 1.0 } else { 0.72 });
                chevron.set_visible(entry.is_directory());
            } else {
                super::thumbnail::show_fallback_icon(
                    &icon,
                    crate::assets::icons::DOCUMENTS,
                    icon_size,
                );
                icon.set_opacity(0.72);
                chevron.set_visible(false);
            }
            bind_entry_size(&size, entry.as_ref(), "");
            update_tag_dots(&tags, entry.as_ref().and_then(|e| e.location.native_path()));
        });
        factory.connect_unbind(|_, item| {
            if let Some(size) = item
                .downcast_ref::<gtk::ListItem>()
                .and_then(|item| item.child())
                .and_then(|row| row.last_child())
                .and_then(|chevron| chevron.prev_sibling())
                .and_downcast::<gtk::Label>()
            {
                formatting::clear(&size, "");
            }
        });

        let list = gtk::ListView::new(Some(selection.clone()), Some(factory));
        list.add_css_class("file-list");
        list.set_enable_rubberband(false);
        list.set_single_click_activate(false);
        list.set_vexpand(true);

        let marquee_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        marquee_box.add_css_class("file-marquee");
        marquee_box.set_can_target(false);
        marquee_box.set_halign(gtk::Align::Start);
        marquee_box.set_valign(gtk::Align::Start);
        marquee_box.set_visible(false);
        self.overlay.add_overlay(&marquee_box);

        let marquee_active = Rc::new(Cell::new(false));
        let marquee_origin = Rc::new(Cell::new((0.0, 0.0)));
        let marquee_initial = Rc::new(RefCell::new(gtk::Bitset::new_empty()));
        let marquee_modifiers = Rc::new(Cell::new((false, false)));
        let marquee = gtk::GestureDrag::new();
        marquee.set_button(1);
        marquee.set_propagation_phase(gtk::PropagationPhase::Capture);
        let active_for_begin = marquee_active.clone();
        let origin_for_begin = marquee_origin.clone();
        let initial_for_begin = marquee_initial.clone();
        let modifiers_for_begin = marquee_modifiers.clone();
        let selection_for_begin = selection.clone();
        let marquee_box_for_begin = marquee_box.clone();
        let marquee_last = Rc::new(RefCell::new(gtk::Bitset::new_empty()));
        let marquee_fade_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let marquee_last_for_begin = marquee_last.clone();
        let marquee_fade_for_begin = marquee_fade_timer.clone();
        marquee.connect_drag_begin(move |gesture, x, y| {
            let starts_on_row = gesture
                .widget()
                .and_then(|widget| widget.pick(x, y, gtk::PickFlags::DEFAULT))
                .is_some_and(is_file_row_target);
            let force_marquee = gesture
                .current_event_state()
                .contains(gtk::gdk::ModifierType::ALT_MASK);
            let can_start = force_marquee || !starts_on_row;
            active_for_begin.set(can_start);
            if !can_start {
                return;
            }
            if let Some(timer) = marquee_fade_for_begin.borrow_mut().take() {
                timer.remove();
            }
            marquee_box_for_begin.remove_css_class("fading");
            gesture.set_state(gtk::EventSequenceState::Claimed);
            marquee_box_for_begin.set_visible(true);
            origin_for_begin.set((x, y));
            let snapshot = selection_for_begin.selection().copy();
            marquee_last_for_begin.replace(snapshot.copy());
            initial_for_begin.replace(snapshot);
            let modifiers = gesture.current_event_state();
            modifiers_for_begin.set((
                modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK),
                modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK),
            ));
        });
        let active_for_update = marquee_active.clone();
        let origin_for_update = marquee_origin.clone();
        let initial_for_update = marquee_initial.clone();
        let modifiers_for_update = marquee_modifiers.clone();
        let selection_for_marquee = selection.clone();
        let rows_for_marquee = bound_rows.clone();
        let overlay_for_marquee = self.overlay.downgrade();
        let marquee_box_for_update = marquee_box.clone();
        let marquee_last_for_update = marquee_last.clone();
        marquee.connect_drag_update(move |gesture, offset_x, offset_y| {
            if !active_for_update.get() {
                return;
            }
            let (Some(list_for_marquee), Some(overlay_for_marquee)) =
                (gesture.widget(), overlay_for_marquee.upgrade())
            else {
                return;
            };
            let (origin_x, origin_y) = origin_for_update.get();
            let current_x = origin_x + offset_x;
            let current_y = origin_y + offset_y;
            let left = origin_x.min(current_x);
            let right = origin_x.max(current_x);
            let top = origin_y.min(current_y);
            let bottom = origin_y.max(current_y);
            if let Some(list_bounds) = list_for_marquee.compute_bounds(&overlay_for_marquee) {
                let ox = f64::from(list_bounds.x());
                let oy = f64::from(list_bounds.y());
                let raw_left = ox + left;
                let raw_top = oy + top;
                let raw_right = ox + right;
                let raw_bottom = oy + bottom;
                let clipped_left = raw_left.max(0.0);
                let clipped_top = raw_top.max(0.0);
                let max_w = f64::from(overlay_for_marquee.width());
                let max_h = f64::from(overlay_for_marquee.height());
                let clipped_right = if max_w > 0.0 {
                    raw_right.min(max_w)
                } else {
                    raw_right
                };
                let clipped_bottom = if max_h > 0.0 {
                    raw_bottom.min(max_h)
                } else {
                    raw_bottom
                };
                marquee_box_for_update.set_margin_start(clipped_left.round() as i32);
                marquee_box_for_update.set_margin_top(clipped_top.round() as i32);
                marquee_box_for_update.set_size_request(
                    (clipped_right - clipped_left).round().max(1.0) as i32,
                    (clipped_bottom - clipped_top).round().max(1.0) as i32,
                );
            }
            let initial = initial_for_update.borrow();
            let (control, shift) = modifiers_for_update.get();
            let selected = if control || shift {
                initial.copy()
            } else {
                gtk::Bitset::new_empty()
            };
            rows_for_marquee.borrow_mut().retain(|bound| {
                let (Some(item), Some(row)) = (bound.item.upgrade(), bound.row.upgrade()) else {
                    return false;
                };
                let Some(bounds) = row.compute_bounds(&list_for_marquee) else {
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
            if !selected.equals(&marquee_last_for_update.borrow()) {
                marquee_last_for_update.replace(selected.copy());
                let mask = gtk::Bitset::new_range(0, selection_for_marquee.n_items());
                selection_for_marquee.set_selection(&selected, &mask);
            }
        });
        let active_for_end = marquee_active.clone();
        let marquee_box_for_end = marquee_box.clone();
        let marquee_fade_for_end = marquee_fade_timer;
        marquee.connect_drag_end(move |_, _, _| {
            active_for_end.set(false);
            if let Some(timer) = marquee_fade_for_end.borrow_mut().take() {
                timer.remove();
            }
            if super::motion::animations_enabled() {
                marquee_box_for_end.add_css_class("fading");
                let weak_box = marquee_box_for_end.downgrade();
                let fade_ref = marquee_fade_for_end.clone();
                marquee_fade_for_end.replace(Some(glib::timeout_add_local_once(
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
                marquee_box_for_end.set_visible(false);
            }
        });
        let clear_selection = gtk::GestureClick::new();
        clear_selection.set_button(1);
        let background_press = Rc::new(Cell::new((0.0, 0.0)));
        let background_press_start = background_press.clone();
        clear_selection.connect_pressed(move |_, _, x, y| background_press_start.set((x, y)));
        let selection_for_background = selection.clone();
        clear_selection.connect_released(move |gesture, _, x, y| {
            let (start_x, start_y) = background_press.get();
            if (x - start_x).abs() > 3.0 || (y - start_y).abs() > 3.0 {
                return;
            }
            let target = gesture
                .widget()
                .and_then(|widget| widget.pick(x, y, gtk::PickFlags::DEFAULT));
            if !target.is_some_and(is_file_row_target) {
                selection_for_background.unselect_all();
                mouse_selection_anchor_for_background.set(None);
            }
        });
        list.add_controller(marquee);
        list.add_controller(clear_selection);
        let selection_keys = gtk::EventControllerKey::new();
        selection_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let modified_for_key = modified_selection.clone();
        selection_keys.connect_key_pressed(move |_, _, _, modifiers| {
            modified_for_key.set(
                modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                    || modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK),
            );
            glib::Propagation::Proceed
        });
        let modified_for_key = modified_selection.clone();
        selection_keys.connect_key_released(move |_, _, _, _| {
            modified_for_key.set(false);
        });
        list.add_controller(selection_keys);

        let weak_browser = Rc::downgrade(&self.browser);
        let source_for_activation = model.clone();
        let filtered_for_activation = filtered_model.clone();
        list.connect_activate(move |_, position| {
            let source_position = source_position_for_filtered(
                &source_for_activation,
                &filtered_for_activation,
                position,
            );
            if let (Some(browser), Some(source_position)) =
                (weak_browser.upgrade(), source_position)
            {
                browser.activate(depth, source_position);
            }
        });

        let scroll = gtk::ScrolledWindow::builder()
            .child(&list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();
        let retry = gtk::Button::with_label("Retry");
        retry.add_css_class("retry-button");
        let weak_browser = Rc::downgrade(&self.browser);
        retry.connect_clicked(move |_| {
            if let Some(browser) = weak_browser.upgrade() {
                browser.retry_column(depth);
            }
        });
        let new_folder_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        new_folder_row.add_css_class("file-row");
        new_folder_row.add_css_class("new-folder-row");
        new_folder_row.set_visible(false);
        let new_folder_icon = crate::assets::primary_icon(crate::assets::icons::FOLDER, 17);
        new_folder_icon.add_css_class("file-icon");
        let new_folder_entry = gtk::Entry::new();
        new_folder_entry.add_css_class("inline-rename");
        new_folder_entry.set_hexpand(true);
        new_folder_entry.connect_changed(|field| {
            update_basename_validation(field);
        });
        new_folder_row.append(&new_folder_icon);
        new_folder_row.append(&new_folder_entry);
        let weak_state = Rc::downgrade(self);
        new_folder_entry.connect_activate(move |field| {
            if let Some(state) = weak_state.upgrade() {
                state.submit_new_folder(field);
            }
        });
        let new_folder_focus = gtk::EventControllerFocus::new();
        let weak_state = Rc::downgrade(self);
        new_folder_focus.connect_leave(move |focus| {
            let Some(field) = focus.widget().and_downcast::<gtk::Entry>() else {
                return;
            };
            if let Some(state) = weak_state.upgrade() {
                state.submit_new_folder(&field);
            }
        });
        new_folder_entry.add_controller(new_folder_focus);

        let presentation = LoadPresentation::new(&scroll, Some(retry), &spinner);
        install_directory_drop_target(self, &presentation.stack, location.clone());
        install_folder_context_menu(
            self,
            presentation.stack.upcast_ref(),
            &selection,
            Rc::new(|picked| is_file_row_target(picked.clone())),
            depth,
            location.clone(),
        );
        let rows_for_context = bound_rows.clone();
        let pick_position = Rc::new(move |picked: &gtk::Widget| {
            let picked = file_row_target(picked.clone())?;
            rows_for_context.borrow().iter().find_map(|bound| {
                let row = bound.row.upgrade()?;
                let item = bound.item.upgrade()?;
                (row == picked).then_some(item.position())
            })
        });
        let source_for_context = model.clone();
        let filtered_for_context = filtered_model.clone();
        let source_position = Rc::new(move |position| {
            source_position_for_filtered(&source_for_context, &filtered_for_context, position)
        });
        install_item_context_menu(
            self,
            list.upcast_ref(),
            &selection,
            pick_position,
            source_position,
            depth,
        );
        column.append(&new_folder_row);
        let notice = super::browser_modes::search_notice_label();
        column.append(&notice);
        column.append(&presentation.stack);

        let shell = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        shell.set_size_request(COLUMN_WIDTH, -1);
        shell.set_hexpand(true);
        shell.set_vexpand(true);
        shell.set_overflow(gtk::Overflow::Hidden);
        let column_overlay = gtk::Overlay::new();
        column_overlay.set_child(Some(&column));
        column_overlay.set_hexpand(true);
        column_overlay.set_vexpand(true);
        shell.append(&column_overlay);
        let resize_handle = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        resize_handle.add_css_class("column-resize-handle");
        resize_handle.set_width_request(7);
        resize_handle.set_cursor_from_name(Some("col-resize"));
        let resize = gtk::GestureDrag::new();
        resize.set_button(1);
        let resize_start = Rc::new(Cell::new(COLUMN_WIDTH));
        let pointer_start = Rc::new(Cell::new(None));
        let shell_for_resize_start = shell.downgrade();
        let resize_start_for_begin = resize_start.clone();
        let pointer_start_for_begin = pointer_start.clone();
        resize.connect_drag_begin(move |gesture, _, _| {
            let Some(shell_for_resize_start) = shell_for_resize_start.upgrade() else {
                return;
            };
            resize_start_for_begin.set(shell_for_resize_start.width().max(COLUMN_WIDTH));
            if let Some((pointer_x, _)) = gesture.current_event().and_then(|event| event.position())
            {
                pointer_start_for_begin.set(Some(pointer_x));
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
        });
        let shell_for_resize = shell.downgrade();
        resize.connect_drag_update(move |gesture, fallback_offset_x, _| {
            let Some(shell_for_resize) = shell_for_resize.upgrade() else {
                return;
            };
            let pointer_x = gesture
                .current_event()
                .and_then(|event| event.position())
                .map(|(pointer_x, _)| pointer_x);
            let offset_x = pointer_start
                .get()
                .zip(pointer_x)
                .map_or(fallback_offset_x, |(start, current)| current - start);
            shell_for_resize
                .set_size_request(resized_column_width(resize_start.get(), offset_x), -1);
        });
        resize_handle.add_controller(resize);
        resize_handle.set_halign(gtk::Align::End);
        resize_handle.set_valign(gtk::Align::Fill);
        column_overlay.add_overlay(&resize_handle);
        let animation_generation = Rc::new(Cell::new(0));
        let previous = depth
            .checked_sub(1)
            .and_then(|previous| self.columns.borrow().get(previous).cloned())
            .map(|column| column.shell);
        if let Some(previous) = previous.as_ref() {
            previous.set_hexpand(false);
        }
        self.columns_widget
            .borrow()
            .insert_child_after(&shell, previous.as_ref());
        self.columns.borrow_mut().push(ColumnView {
            shell: shell.clone(),
            animation_generation: animation_generation.clone(),
            presentation,
            model,
            filtered_model,
            filter_entry,
            filter_button,
            selection,
            syncing_selection,
            list,
            marquee: marquee_box,
            bound_rows,
            entry_count,
            spinner,
            notice,
            new_folder_row,
            new_folder_entry,
        });

        self.refresh_active_path_rows();
        animate_column_entry(&shell, &column, &animation_generation);
        self.reveal_column(shell);
    }

    fn reveal_column(self: &Rc<Self>, shell: gtk::Box) {
        let animation_id = self.horizontal_scroll_generation.get().saturating_add(1);
        self.horizontal_scroll_generation.set(animation_id);
        if !self.scroller.borrow().is_mapped() {
            return;
        }
        let weak = Rc::downgrade(self);
        let measured_shell = shell.downgrade();
        let _tick = self.scroller.borrow().add_tick_callback(move |_, _| {
            let Some(measured_shell) = measured_shell.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let Some(state) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if state.horizontal_scroll_generation.get() != animation_id
                || measured_shell.parent().is_none()
            {
                return glib::ControlFlow::Break;
            }
            let adjustment = state.scroller.borrow().hadjustment();
            if measured_shell.width() <= 0 || adjustment.page_size() <= 0.0 {
                return glib::ControlFlow::Continue;
            }
            let Some(bounds) = measured_shell.compute_bounds(&*state.columns_widget.borrow())
            else {
                return glib::ControlFlow::Continue;
            };
            let target = horizontal_reveal_target(
                adjustment.value(),
                adjustment.page_size(),
                adjustment.lower(),
                adjustment.upper(),
                f64::from(bounds.x()),
                f64::from(bounds.x() + bounds.width()),
            );
            animate_horizontal_scroll(
                &state.scroller.borrow(),
                &adjustment,
                target,
                &state.horizontal_scroll_generation,
                animation_id,
            );
            glib::ControlFlow::Break
        });
    }

    pub(super) fn schedule_peek(
        self: &Rc<Self>,
        origin_depth: usize,
        location: Location,
        anchor: gtk::Widget,
    ) {
        if !self.peek_enabled.get() {
            return;
        }
        cancel_source(&self.pending_peek);
        cancel_source(&self.pending_close);
        self.peek_anchor.take();
        if self.peek.borrow().as_ref().is_some_and(|peek| {
            peek.location == location && peek.anchor.upgrade().as_ref() == Some(&anchor)
        }) {
            return;
        }
        let origin = self.browser.location_at(origin_depth);
        let weak_anchor = glib::WeakRef::new();
        weak_anchor.set(Some(&anchor));
        let column = self.columns.borrow().get(origin_depth).cloned();
        let bound_item = column.as_ref().and_then(|column| {
            column.bound_rows.borrow().iter().find_map(|bound| {
                (bound
                    .row
                    .upgrade()
                    .map(|row| row.upcast::<gtk::Widget>())
                    .as_ref()
                    == Some(&anchor))
                .then(|| bound.item.upgrade())
                .flatten()
            })
        });
        let bound_value = bound_item.as_ref().and_then(|item| item.item());
        let weak_state = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(self.peek_behavior.open_delay, move || {
            if let Some(state) = weak_state.upgrade() {
                state.pending_peek.take();
                let Some(anchor) = weak_anchor.upgrade() else {
                    return;
                };
                if !state.peek_enabled.get()
                    || !anchor.is_mapped()
                    || !anchor.is_ancestor(&state.overlay)
                    || state.browser.location_at(origin_depth) != origin
                    || bound_item
                        .as_ref()
                        .is_some_and(|item| item.item() != bound_value)
                    || !state
                        .browser
                        .column_entries(origin_depth)
                        .is_some_and(|entries| {
                            entries
                                .iter()
                                .any(|entry| entry.location == location && entry.is_directory())
                        })
                {
                    return;
                }
                state.peek_anchor.replace(Some(anchor));
                state.browser.begin_peek(origin_depth, location);
                state.peek_anchor.take();
            }
        });
        self.pending_peek.replace(Some(source));
    }

    pub(super) fn schedule_close_peek(self: &Rc<Self>) {
        cancel_source(&self.pending_peek);
        cancel_source(&self.pending_close);
        self.peek_anchor.take();

        let weak_state = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(self.peek_behavior.close_delay, move || {
            if let Some(state) = weak_state.upgrade() {
                state.pending_close.take();
                state.browser.close_peek();
            }
        });
        self.pending_close.replace(Some(source));
    }

    fn append_peek(self: &Rc<Self>, location: &Location) {
        let anchor = self.peek_anchor.take();
        self.close_peek_visual();
        let Some(anchor) = anchor else {
            self.browser.close_peek();
            return;
        };

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.set_size_request(256, -1);
        content.set_overflow(gtk::Overflow::Hidden);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.add_css_class("column-header");
        let heading = gtk::Label::new(Some(&location.display_name()));
        heading.set_xalign(0.0);
        heading.set_hexpand(true);
        let spinner = gtk::Spinner::new();
        spinner.start();
        header.append(&heading);
        header.append(&spinner);
        content.append(&header);

        let entry_count = Rc::new(Cell::new(0));
        let model = gio::ListStore::new::<entry_row::EntryRowObject>();
        let selection = gtk::NoSelection::new(Some(model.clone()));
        let factory = basic_label_factory();
        let list = gtk::ListView::new(Some(selection), Some(factory));
        list.add_css_class("file-list");
        let weak_browser = Rc::downgrade(&self.browser);
        list.connect_activate(move |_, _| {
            if let Some(browser) = weak_browser.upgrade() {
                browser.commit_peek();
            }
        });
        let scroll = gtk::ScrolledWindow::builder()
            .child(&list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(240)
            .propagate_natural_height(true)
            .build();
        let presentation = LoadPresentation::new(&scroll, None, &spinner);
        presentation.stack.set_size_request(-1, 120);
        content.append(&presentation.stack);

        let motion = gtk::EventControllerMotion::new();
        let weak_state = Rc::downgrade(self);
        motion.connect_enter(move |_, _, _| {
            if let Some(state) = weak_state.upgrade() {
                cancel_source(&state.pending_close);
            }
        });
        let weak_state = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(state) = weak_state.upgrade() {
                state.schedule_close_peek();
            }
        });
        content.add_controller(motion);

        let click = gtk::GestureClick::new();
        let weak_browser = Rc::downgrade(&self.browser);
        click.connect_released(move |_, _, _, _| {
            if let Some(browser) = weak_browser.upgrade() {
                browser.commit_peek();
            }
        });
        content.add_controller(click);

        let Some(bounds) = anchor.compute_bounds(&self.overlay) else {
            self.browser.close_peek();
            return;
        };
        content.add_css_class("peek-popover");
        let right = bounds.x() + bounds.width() + 4.0;
        let left = (bounds.x() - 260.0).max(0.0);
        let x = if right + 256.0 <= self.overlay.width() as f32 {
            right
        } else {
            left
        };
        let transition_duration = self
            .peek_behavior
            .fade_duration
            .as_millis()
            .min(u128::from(u32::MAX)) as u32;
        let revealer = gtk::Revealer::builder()
            .child(&content)
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .transition_duration(transition_duration)
            .reveal_child(false)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .margin_start(x.round() as i32)
            .margin_top(bounds.y().round().max(0.0) as i32)
            .build();
        self.peek.replace(Some(PeekView {
            revealer: revealer.clone(),
            location: location.clone(),
            anchor: anchor.downgrade(),
            presentation,
            model,
            entry_count,
            spinner,
        }));
        self.overlay.add_overlay(&revealer);
        let weak_state = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let active = weak_state.upgrade().is_some_and(|state| {
                state
                    .peek
                    .borrow()
                    .as_ref()
                    .is_some_and(|peek| peek.revealer == revealer)
            });
            if active {
                revealer.set_reveal_child(true);
            }
        });
    }

    fn close_peek_visual(&self) {
        cancel_source(&self.pending_peek);
        cancel_source(&self.pending_close);
        if let Some(peek) = self.peek.take() {
            peek.revealer.set_can_target(false);
            peek.revealer.set_reveal_child(false);
            let overlay = self.overlay.clone();
            let revealer = peek.revealer;
            let delay = Duration::from_millis(u64::from(revealer.transition_duration()));
            glib::timeout_add_local_once(delay, move || overlay.remove_overlay(&revealer));
        }
    }

    fn truncate(self: &Rc<Self>, len: usize) {
        self.close_peek_visual();
        self.peek_anchor.take();
        if self.hovered_column.get().is_some_and(|depth| depth >= len) {
            self.hovered_column.set(None);
        }
        self.cancel_rename();
        self.cancel_new_folder();
        self.horizontal_scroll_generation
            .set(self.horizontal_scroll_generation.get().saturating_add(1));
        while self.columns.borrow().len() > len {
            let Some(column) = self.columns.borrow_mut().pop() else {
                break;
            };
            column
                .animation_generation
                .set(column.animation_generation.get().saturating_add(1));
            self.columns_widget.borrow().remove(&column.shell);
            self.overlay.remove_overlay(&column.marquee);
        }
        let retained = self
            .columns
            .borrow()
            .last()
            .map(|column| column.shell.clone());
        if let Some(retained) = retained {
            retained.set_hexpand(true);
            self.reveal_column(retained);
        }
    }
}

fn basic_label_factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let icon = gtk::Image::new();
        icon.add_css_class("file-icon");
        icon.set_pixel_size(17);
        let label = gtk::Label::builder()
            .halign(gtk::Align::Start)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let chevron = crate::assets::primary_icon(crate::assets::icons::CHEVRON_RIGHT, 15);
        chevron.add_css_class("file-chevron");
        row.append(&icon);
        row.append(&label);
        row.append(&chevron);
        item.set_child(Some(&row));
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(value) = item.item().and_downcast::<entry_row::EntryRowObject>() else {
            return;
        };
        let Some(row) = item.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(icon) = row.first_child().and_downcast::<gtk::Image>() else {
            return;
        };
        let Some(label) = icon.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(chevron) = label.next_sibling().and_downcast::<gtk::Image>() else {
            return;
        };
        let name = value.display_name();
        let directory = value.is_directory();
        label.set_label(&name);
        crate::assets::set_primary_icon(
            &icon,
            if directory {
                crate::assets::icons::FOLDER
            } else {
                icon_for_name(&name)
            },
        );
        icon.set_opacity(if directory { 1.0 } else { 0.72 });
        chevron.set_visible(directory);
    });
    factory
}

#[cfg(test)]
pub(super) fn format_file_size(bytes: u64) -> String {
    formatting::format_size(bytes)
}

pub(super) fn bind_entry_size(label: &gtk::Label, entry: Option<&FileEntry>, fallback: &str) {
    if let Some(entry) = entry.filter(|entry| !entry.is_directory())
        && let crate::model::MetadataValue::Known(bytes) = entry.size
    {
        formatting::bind(label, Value::Size(bytes));
    } else {
        formatting::clear(label, fallback);
    }
}

pub(super) fn bind_entry_modified(label: &gtk::Label, entry: Option<&FileEntry>, fallback: &str) {
    if let Some(entry) = entry
        && let crate::model::MetadataValue::Known(seconds) = entry.modified_unix_seconds
    {
        formatting::bind(label, Value::Timestamp(seconds));
    } else {
        formatting::clear(label, fallback);
    }
}

fn bind_properties_metadata(
    size: &gtk::Label,
    modified: &gtk::Label,
    info: &gio::FileInfo,
    is_directory: bool,
) {
    if !is_directory {
        if info.has_attribute("standard::size") && info.size() >= 0 {
            formatting::bind(size, Value::Size(info.size() as u64));
        } else {
            formatting::clear(size, "—");
        }
    }
    if let Some(time) = info.modification_date_time() {
        formatting::bind(modified, Value::Timestamp(time.to_unix()));
    } else {
        formatting::clear(modified, "—");
    }
}

fn set_filter_placeholder(column: &ColumnView, count: usize) {
    let noun = if count == 1 { "item" } else { "items" };
    column
        .filter_entry
        .set_placeholder_text(Some(&format!("Filter {count} {noun}…")));
}

fn source_position_for_filtered(
    source: &gio::ListStore,
    filtered: &gtk::FilterListModel,
    filtered_position: u32,
) -> Option<usize> {
    positions::translate(filtered, source, filtered_position).map(|position| position as usize)
}

fn set_column_selection(column: &ColumnView, position: u32) {
    column.syncing_selection.set(true);
    column.selection.unselect_all();
    if position != gtk::INVALID_LIST_POSITION {
        column.selection.select_item(position, true);
    }
    column.syncing_selection.set(false);
}

fn set_column_selections(column: &ColumnView, positions: &[u32]) {
    column.syncing_selection.set(true);
    positions::replace_selection(&column.selection, positions);
    column.syncing_selection.set(false);
}

fn bitset_positions(bitset: &gtk::Bitset) -> Vec<u32> {
    let Some((iterator, first)) = gtk::BitsetIter::init_first(bitset) else {
        return Vec::new();
    };
    std::iter::once(first).chain(iterator).collect()
}

fn filtered_position_for_source(column: &ColumnView, source_position: usize) -> Option<u32> {
    positions::translate(
        &column.model,
        &column.filtered_model,
        u32::try_from(source_position).ok()?,
    )
}

#[expect(
    deprecated,
    reason = "GTK 4.10 dialog replacement is unavailable in the supported runtime"
)]
pub(crate) fn show_new_file_dialog(browser: &Rc<Browser>, window: &gtk::Window, folder: Location) {
    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("New File")
        .build();
    dialog.add_css_class("drive-confirm-dialog");
    let entry = gtk::Entry::builder()
        .placeholder_text("File name")
        .hexpand(true)
        .build();
    entry.add_css_class("inline-rename");
    dialog.content_area().append(&entry);
    let kind = gtk::ComboBoxText::new();
    kind.append(Some("blank"), "Blank file");
    kind.append(Some("text"), "Text file (.txt)");
    kind.append(Some("markdown"), "Markdown (.md)");
    kind.append(Some("json"), "JSON (.json)");
    kind.set_active_id(Some("blank"));
    dialog.content_area().append(&kind);
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    let create = dialog.add_button("Create", gtk::ResponseType::Accept);
    create.add_css_class("suggested-action");
    let browser = browser.clone();
    let dialog_entry = entry.clone();
    let dialog_folder = folder;
    let dialog_kind = kind.clone();
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Accept {
            let mut name = dialog_entry.text().to_string();
            if !name.trim().is_empty() {
                if !name.contains('.') {
                    let suffix = match dialog_kind.active_id().as_deref() {
                        Some("text") => Some(".txt"),
                        Some("markdown") => Some(".md"),
                        Some("json") => Some(".json"),
                        _ => None,
                    };
                    if let Some(suffix) = suffix {
                        name.push_str(suffix);
                    }
                }
                browser.create_file(dialog_folder.clone(), name);
            }
        }
        dialog.close();
    });
    dialog.present();
    entry.grab_focus();
}

pub(super) fn install_folder_context_menu(
    state: &Rc<ViewState>,
    parent: &gtk::Widget,
    selection: &gtk::MultiSelection,
    is_item_target: Rc<dyn Fn(&gtk::Widget) -> bool>,
    depth: usize,
    location: Location,
) {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.add_css_class("folder-context-menu");
    let popover = gtk::Popover::builder()
        .child(&content)
        .autohide(true)
        .has_arrow(false)
        .build();
    popover.add_css_class("folder-context-popover");

    let add_favorite = item_context_option(
        crate::assets::icons::PIN,
        "Add Current Folder to Favorites",
        "",
    );
    let new_folder =
        item_context_option(crate::assets::icons::FOLDER, "New Folder", "Ctrl+Shift+N");
    let new_file = item_context_option(crate::assets::icons::DOCUMENTS, "New File…", "Ctrl+Alt+N");
    let paste = item_context_option(crate::assets::icons::COPY, "Paste", "Ctrl+V");
    let (undo, undo_label) =
        item_context_option_labeled(crate::assets::icons::CORNER_DOWN_LEFT, "Undo", "Ctrl+Z");
    let select_all = item_context_option(crate::assets::icons::CHECK, "Select All", "Ctrl+A");
    let invert_selection = item_context_option(
        crate::assets::icons::CHECK,
        "Invert Selection",
        "Ctrl+Shift+I",
    );
    let open_terminal =
        item_context_option(crate::assets::icons::TERMINAL, "Open in Terminal", "F4");
    let copy_location = item_context_option(crate::assets::icons::COPY, "Copy location", "");
    let properties = item_context_option(crate::assets::icons::INFO, "Properties", "Alt+Enter");
    add_favorite.set_visible(!is_trash_location(&location));
    content.append(&add_favorite);
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    content.append(&new_folder);
    content.append(&new_file);
    content.append(&paste);
    content.append(&undo);
    content.append(&select_all);
    content.append(&invert_selection);
    content.append(&open_terminal);
    content.append(&copy_location);
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    content.append(&properties);

    let weak_fav = Rc::downgrade(state);
    let favorite_location = location.clone();
    let favorite_popover = popover.downgrade();
    add_favorite.connect_clicked(move |_| {
        if let Some(popover) = favorite_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak_fav.upgrade()
            && let Some(handler) = state.pin_handler.borrow().as_ref()
        {
            handler(favorite_location.clone(), favorite_location.display_name());
        }
    });
    let weak_undo = Rc::downgrade(state);
    let undo_popover = popover.downgrade();
    undo.connect_clicked(move |_| {
        if let Some(popover) = undo_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak_undo.upgrade()
            && let Some(desc) = state.browser.undo_last()
        {
            let toast = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            toast.add_css_class("undo-toast");
            toast.set_halign(gtk::Align::Center);
            toast.set_valign(gtk::Align::End);
            toast.set_margin_bottom(18);
            toast.append(&gtk::Label::new(Some(&desc)));
            state.overlay.add_overlay(&toast);
            let overlay = state.overlay.downgrade();
            let weak_toast = toast.downgrade();
            glib::timeout_add_local_once(std::time::Duration::from_millis(2400), move || {
                if let (Some(overlay), Some(toast)) = (overlay.upgrade(), weak_toast.upgrade()) {
                    overlay.remove_overlay(&toast);
                }
            });
        }
    });
    let copied_location = location.clone();
    let location_popover = popover.downgrade();
    copy_location.connect_clicked(move |_| {
        if let Some(display) = gtk::gdk::Display::default() {
            display
                .clipboard()
                .set_text(&copied_location.display_path());
        }
        if let Some(popover) = location_popover.upgrade() {
            popover.popdown();
        }
    });

    let pending_new_folder = Rc::new(Cell::new(false));
    let pending_for_click = pending_new_folder.clone();
    let new_folder_popover = popover.downgrade();
    new_folder.connect_clicked(move |_| {
        pending_for_click.set(true);
        if let Some(popover) = new_folder_popover.upgrade() {
            popover.popdown();
        }
    });
    let weak = Rc::downgrade(state);
    let file_folder = location.clone();
    let file_popover = popover.downgrade();
    let file_parent_widget = parent.downgrade();
    new_file.connect_clicked(move |_| {
        if let Some(popover) = file_popover.upgrade() {
            popover.popdown();
        }
        let Some(state) = weak.upgrade() else {
            return;
        };
        let Some(window) = file_parent_widget
            .upgrade()
            .and_then(|parent| parent.root())
            .and_downcast::<gtk::Window>()
        else {
            return;
        };
        show_new_file_dialog(&state.browser, &window, file_folder.clone());
    });
    let weak = Rc::downgrade(state);
    let folder = location.clone();
    popover.connect_closed(move |popover| {
        popover.unparent();
        if !pending_new_folder.replace(false) {
            return;
        }
        let weak = weak.clone();
        let folder = folder.clone();
        glib::idle_add_local_once(move || {
            if let Some(state) = weak.upgrade() {
                if state.mode_views.borrow().mode() == BrowserMode::Columns {
                    state.begin_new_folder(depth, folder);
                } else {
                    state.mode_views.borrow().begin_new_folder(depth);
                }
            }
        });
    });
    let weak = Rc::downgrade(state);
    let folder = location.clone();
    let paste_popover = popover.downgrade();
    paste.connect_clicked(move |_| {
        if let Some(popover) = paste_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade() {
            state.paste_into(folder.clone());
        }
    });
    let weak = Rc::downgrade(state);
    let select_popover = popover.downgrade();
    select_all.connect_clicked(move |_| {
        if let Some(popover) = select_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade() {
            state.select_all(depth);
        }
    });
    let weak = Rc::downgrade(state);
    let invert_popover = popover.downgrade();
    invert_selection.connect_clicked(move |_| {
        if let Some(popover) = invert_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade() {
            state.invert_selection(depth);
        }
    });
    let term_location = location.clone();
    let term_popover = popover.downgrade();
    open_terminal.connect_clicked(move |_| {
        if let Some(popover) = term_popover.upgrade() {
            popover.popdown();
        }
        if let Some(path) = term_location.native_path() {
            open_terminal_at(path);
        }
    });
    let weak = Rc::downgrade(state);
    let properties_popover = popover.downgrade();
    let prop_location = location.clone();
    properties.connect_clicked(move |_| {
        if let Some(popover) = properties_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade() {
            state.show_folder_properties(&prop_location);
        }
    });

    let menu_click = gtk::GestureClick::new();
    menu_click.set_button(3);
    let selection_for_click = selection.clone();
    let location_for_click = location.clone();
    let paste_for_click = paste.clone();
    let select_all_for_click = select_all.clone();
    let invert_for_click = invert_selection.clone();
    let open_terminal_for_click = open_terminal.clone();
    let popover_for_click = popover.clone();
    let undo_for_click = undo.clone();
    let undo_label_for_click = undo_label.clone();
    let weak_undo_click = Rc::downgrade(state);
    menu_click.connect_pressed(move |gesture, _, x, y| {
        let over_item = gesture
            .widget()
            .and_then(|widget| widget.pick(x, y, gtk::PickFlags::DEFAULT))
            .is_some_and(|picked| is_item_target(&picked));
        if over_item {
            return;
        }
        gesture.set_state(gtk::EventSequenceState::Claimed);
        paste_for_click.set_sensitive(clipboard_has_files());
        if let Some(state) = weak_undo_click.upgrade() {
            let can = state.browser.can_undo();
            undo_for_click.set_sensitive(can);
            undo_label_for_click.set_text(
                state
                    .browser
                    .describe_last_undo()
                    .as_deref()
                    .unwrap_or("Undo"),
            );
        } else {
            undo_for_click.set_sensitive(false);
        }
        select_all_for_click.set_sensitive(selection_for_click.n_items() > 0);
        invert_for_click.set_sensitive(selection_for_click.n_items() > 0);
        open_terminal_for_click.set_sensitive(location_for_click.native_path().is_some());
        if popover_for_click.parent().is_none()
            && let Some(parent) = gesture.widget()
        {
            popover_for_click.set_parent(&parent);
        }
        popover_for_click.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
            x.round() as i32,
            y.round() as i32,
            1,
            1,
        )));
        popover_for_click.popup();
    });
    parent.add_controller(menu_click);

    let folder_keys = gtk::EventControllerKey::new();
    let popover_for_keys = popover.clone();
    let selection_for_keys = selection.clone();
    let location_for_keys = location.clone();
    let paste_for_keys = paste.clone();
    let select_all_for_keys = select_all.clone();
    let invert_for_keys = invert_selection.clone();
    let open_terminal_for_keys = open_terminal.clone();
    let undo_for_keys = undo;
    let undo_label_for_keys = undo_label;
    let weak_undo_keys = Rc::downgrade(state);
    folder_keys.connect_key_pressed(move |controller, key, _, modifiers| {
        let is_menu = key == gtk::gdk::Key::Menu
            || (key == gtk::gdk::Key::F10
                && modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK));
        if is_menu && selection_for_keys.selection().is_empty() {
            paste_for_keys.set_sensitive(clipboard_has_files());
            if let Some(state) = weak_undo_keys.upgrade() {
                undo_for_keys.set_sensitive(state.browser.can_undo());
                undo_label_for_keys.set_text(
                    state
                        .browser
                        .describe_last_undo()
                        .as_deref()
                        .unwrap_or("Undo"),
                );
            } else {
                undo_for_keys.set_sensitive(false);
            }
            select_all_for_keys.set_sensitive(selection_for_keys.n_items() > 0);
            invert_for_keys.set_sensitive(selection_for_keys.n_items() > 0);
            open_terminal_for_keys.set_sensitive(location_for_keys.native_path().is_some());
            if let Some(parent) = controller.widget() {
                if popover_for_keys.parent().is_none() {
                    popover_for_keys.set_parent(&parent);
                }
                let anchor = safe_menu_anchor(&parent);
                popover_for_keys.set_position(gtk::PositionType::Bottom);
                popover_for_keys.set_pointing_to(Some(&anchor));
            } else {
                popover_for_keys.set_pointing_to(None);
            }
            popover_for_keys.popup();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    parent.add_controller(folder_keys);
}

pub(super) type ContextPickPosition = Rc<dyn Fn(&gtk::Widget) -> Option<u32>>;
pub(super) type ContextSourcePosition = Rc<dyn Fn(u32) -> Option<usize>>;

pub(super) fn install_item_context_menu(
    state: &Rc<ViewState>,
    widget: &gtk::Widget,
    selection: &gtk::MultiSelection,
    pick_position: ContextPickPosition,
    source_position: ContextSourcePosition,
    depth: usize,
) {
    let in_trash = state
        .browser
        .location_at(depth)
        .as_ref()
        .is_some_and(is_trash_location);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.add_css_class("item-context-menu");
    let header = gtk::Box::new(gtk::Orientation::Vertical, 2);
    header.add_css_class("item-context-header");
    let heading = gtk::Label::new(None);
    heading.add_css_class("item-context-title");
    heading.set_ellipsize(gtk::pango::EllipsizeMode::End);
    heading.set_xalign(0.0);
    let summary = gtk::Label::new(None);
    summary.add_css_class("item-context-summary");
    summary.set_ellipsize(gtk::pango::EllipsizeMode::End);
    summary.set_xalign(0.0);
    header.append(&heading);
    header.append(&summary);
    content.append(&header);
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let music_actions = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let play_music =
        item_context_option(crate::assets::icons::PLAY, "Play in Hermes", "Ctrl+Enter");
    let queue_music = item_context_option(crate::assets::icons::PLUS, "Add to music queue", "");
    music_actions.append(&play_music);
    music_actions.append(&queue_music);
    music_actions.set_visible(false);
    content.append(&music_actions);

    let rating_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    rating_row.add_css_class("item-context-rating-row");
    let rating_label = gtk::Label::new(Some("Rating"));
    rating_label.add_css_class("item-context-rating-label");
    rating_label.set_xalign(0.0);
    rating_label.set_hexpand(true);
    rating_row.append(&rating_label);

    let stars_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    stars_box.set_valign(gtk::Align::Center);
    let mut rating_buttons = Vec::with_capacity(5);
    let mut rating_images = Vec::with_capacity(5);
    for _ in 0..5 {
        let btn = gtk::Button::new();
        btn.add_css_class("preview-rating-star");
        btn.add_css_class("flat");
        let img = crate::assets::text_icon(crate::assets::icons::STAR, 13);
        btn.set_child(Some(&img));
        stars_box.append(&btn);
        rating_buttons.push(btn);
        rating_images.push(img);
    }
    let clear_rating_btn = gtk::Button::new();
    clear_rating_btn.add_css_class("preview-rating-star");
    clear_rating_btn.add_css_class("flat");
    let clear_img = crate::assets::text_icon(crate::assets::icons::X, 11);
    clear_rating_btn.set_child(Some(&clear_img));
    clear_rating_btn.set_tooltip_text(Some("Clear rating"));
    stars_box.append(&clear_rating_btn);

    rating_row.append(&stars_box);
    rating_row.set_visible(false);
    content.append(&rating_row);

    let tags_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    tags_row.add_css_class("item-context-tags-row");
    let tags_label = gtk::Label::new(Some("Tags"));
    tags_label.add_css_class("item-context-rating-label");
    tags_label.set_xalign(0.0);
    tags_label.set_hexpand(true);
    tags_row.append(&tags_label);
    let tags_box = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    tags_box.set_valign(gtk::Align::Center);
    let mut tag_buttons = Vec::with_capacity(crate::services::tags::TagColor::ALL.len());
    for color in crate::services::tags::TagColor::ALL {
        let btn = gtk::Button::new();
        btn.add_css_class("tag-dot-btn");
        btn.add_css_class("flat");
        btn.set_tooltip_text(Some(color.label()));
        let swatch = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        swatch.add_css_class("tag-dot-btn-swatch");
        swatch.add_css_class(color.css_class());
        swatch.set_halign(gtk::Align::Center);
        swatch.set_valign(gtk::Align::Center);
        btn.set_child(Some(&swatch));
        tags_box.append(&btn);
        tag_buttons.push((color, btn));
    }
    let clear_tags_btn = gtk::Button::new();
    clear_tags_btn.add_css_class("preview-rating-star");
    clear_tags_btn.add_css_class("flat");
    let clear_tags_img = crate::assets::text_icon(crate::assets::icons::X, 11);
    clear_tags_btn.set_child(Some(&clear_tags_img));
    clear_tags_btn.set_tooltip_text(Some("Clear tags"));
    tags_box.append(&clear_tags_btn);
    tags_row.append(&tags_box);
    tags_row.set_visible(false);
    content.append(&tags_row);

    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let single = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let (open, open_label) =
        item_context_option_labeled(crate::assets::icons::EXTERNAL_LINK, "Open", "↵");
    let open_in_hermes_player = item_context_option(
        crate::assets::icons::PLAY,
        "Open in Hermes Player",
        "Ctrl+Enter",
    );
    let open_with = item_context_option(crate::assets::icons::EXTERNAL_LINK, "Open With…", "");
    let preview = item_context_option(crate::assets::icons::EYE, "Quick preview", "Space");
    let explore_archive =
        item_context_option(crate::assets::icons::FOLDER_OPEN, "Browse Archive", "");
    let extract_here = item_context_option(crate::assets::icons::FILE_ARCHIVE, "Extract Here", "");
    let extract_to = item_context_option(crate::assets::icons::FOLDER, "Extract To…", "");
    let compress = item_context_option(crate::assets::icons::FILE_ARCHIVE, "Compress…", "");
    let restore = item_context_option(crate::assets::icons::FOLDER, "Restore", "");
    restore.set_visible(in_trash);
    let pin = item_context_option(crate::assets::icons::PIN, "Add to Favorites", "");
    let copy_path = item_context_option(crate::assets::icons::COPY, "Copy path", "Ctrl+Shift+C");
    let copy_name = item_context_option(crate::assets::icons::COPY, "Copy filename", "");
    let move_to = item_context_option(crate::assets::icons::FOLDER, "Move to…", "");
    let copy_to = item_context_option(crate::assets::icons::COPY, "Copy to…", "");
    let rename = item_context_option(crate::assets::icons::PENCIL, "Rename", "F2");
    let cut = item_context_option(crate::assets::icons::SCISSORS, "Cut", "Ctrl+X");
    let copy = item_context_option(crate::assets::icons::COPY, "Copy", "Ctrl+C");
    let duplicate = item_context_option(crate::assets::icons::COPY, "Duplicate", "Ctrl+D");
    let open_terminal =
        item_context_option(crate::assets::icons::TERMINAL, "Open in Terminal", "F4");
    let paste_folder = item_context_option(crate::assets::icons::COPY, "Paste into folder", "");
    let delete_label = if in_trash {
        "Permanently delete"
    } else {
        "Move to Trash"
    };
    let move_to_trash =
        item_context_danger_option(crate::assets::icons::TRASH, delete_label, "Del");
    move_to_trash.add_css_class("danger");
    let properties = item_context_option(crate::assets::icons::INFO, "Properties", "Alt+Enter");
    single.append(&open);
    single.append(&open_in_hermes_player);
    single.append(&open_with);
    single.append(&preview);
    single.append(&restore);
    single.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    single.append(&cut);
    single.append(&copy);
    single.append(&duplicate);
    single.append(&open_terminal);
    single.append(&paste_folder);
    single.append(&copy_path);
    single.append(&copy_name);
    single.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    single.append(&rename);
    single.append(&pin);
    single.append(&move_to);
    single.append(&copy_to);
    single.append(&move_to_trash);
    single.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    single.append(&explore_archive);
    single.append(&extract_here);
    single.append(&extract_to);
    single.append(&compress);
    single.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    single.append(&properties);
    content.append(&single);

    let multiple = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let pin_multiple = item_context_option(crate::assets::icons::PIN, "Add to Favorites", "");
    let restore_multiple = item_context_option(crate::assets::icons::FOLDER, "Restore items", "");
    restore_multiple.set_visible(in_trash);
    let copy_paths = item_context_option(crate::assets::icons::COPY, "Copy locations", "");
    let compress_multiple =
        item_context_option(crate::assets::icons::FILE_ARCHIVE, "Compress items…", "");
    let move_multiple = item_context_option(crate::assets::icons::FOLDER, "Move to…", "");
    let copy_multiple = item_context_option(crate::assets::icons::COPY, "Copy to…", "");
    let cut_multiple = item_context_option(crate::assets::icons::SCISSORS, "Cut", "Ctrl+X");
    let copy_clipboard_multiple = item_context_option(crate::assets::icons::COPY, "Copy", "Ctrl+C");
    let duplicate_multiple = item_context_option(crate::assets::icons::COPY, "Duplicate", "Ctrl+D");
    let batch_rename_multiple =
        item_context_option(crate::assets::icons::PENCIL, "Batch Rename…", "F2");
    let invert_multiple = item_context_option(
        crate::assets::icons::CHECK,
        "Invert selection",
        "Ctrl+Shift+I",
    );
    let trash_multiple =
        item_context_danger_option(crate::assets::icons::TRASH, delete_label, "Del");
    trash_multiple.add_css_class("danger");
    multiple.append(&pin_multiple);
    multiple.append(&restore_multiple);
    multiple.append(&cut_multiple);
    multiple.append(&copy_clipboard_multiple);
    multiple.append(&duplicate_multiple);
    multiple.append(&batch_rename_multiple);
    multiple.append(&invert_multiple);
    multiple.append(&copy_paths);
    multiple.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    multiple.append(&move_multiple);
    multiple.append(&copy_multiple);
    multiple.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    multiple.append(&trash_multiple);
    multiple.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    multiple.append(&compress_multiple);
    multiple.set_visible(false);
    content.append(&multiple);

    let custom_separator = gtk::Separator::new(gtk::Orientation::Horizontal);
    let custom = gtk::Box::new(gtk::Orientation::Vertical, 0);
    custom_separator.set_visible(false);
    custom.set_visible(false);
    content.append(&custom_separator);
    content.append(&custom);

    let popover = gtk::Popover::builder()
        .child(&content)
        .autohide(true)
        .has_arrow(false)
        .build();
    popover.add_css_class("folder-context-popover");
    popover.set_parent(widget);
    let popover_for_destroy = popover.downgrade();
    widget.connect_destroy(move |_| {
        if let Some(popover) = popover_for_destroy.upgrade() {
            popover.unparent();
        }
    });

    for (button, action) in [
        (&play_music, "win.play-music-selection"),
        (&queue_music, "win.queue-music-selection"),
        (&open_in_hermes_player, "win.play-music-selection"),
    ] {
        let parent = widget.downgrade();
        let popover = popover.downgrade();
        button.connect_clicked(move |_| {
            if let Some(popover) = popover.upgrade() {
                popover.popdown();
            }
            if let Some(parent) = parent.upgrade()
                && let Err(error) = parent.activate_action(action, None)
            {
                tracing::warn!(%error, action, "unable to activate music selection action");
            }
        });
    }

    let target_ratable_paths: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
    for (idx, btn) in rating_buttons.iter().enumerate() {
        let star_num = (idx + 1) as u8;
        let paths_target = target_ratable_paths.clone();
        let popover_weak = popover.downgrade();
        btn.connect_clicked(move |_| {
            if let Some(popover) = popover_weak.upgrade() {
                popover.popdown();
            }
            let paths = paths_target.borrow().clone();
            if !paths.is_empty() {
                let store = crate::services::ratings::Store::shared();
                let all_have_same = paths.iter().all(|p| store.get(p) == Some(star_num));
                let new_rating = if all_have_same { None } else { Some(star_num) };
                if let Err(error) = store.set_many(paths, new_rating) {
                    tracing::warn!(%error, "failed to update rating from context menu");
                }
            }
        });
    }

    let target_tag_paths = Rc::new(RefCell::new(Vec::<PathBuf>::new()));
    for (color, btn) in &tag_buttons {
        let color = *color;
        let paths_target = target_tag_paths.clone();
        let popover_weak = popover.downgrade();
        let weak_state_tags = Rc::downgrade(state);
        btn.connect_clicked(move |_| {
            if let Some(popover) = popover_weak.upgrade() {
                popover.popdown();
            }
            let paths = paths_target.borrow().clone();
            if !paths.is_empty() {
                let store = crate::services::tags::Store::shared();
                let previous = store.snapshot().revision;
                if let Err(error) = store.toggle_many(paths, color) {
                    tracing::warn!(%error, "failed to update tag from context menu");
                } else {
                    let weak_refresh = weak_state_tags.clone();
                    run_after_tag_revision(previous, move || {
                        if let Some(state) = weak_refresh.upgrade() {
                            state.refresh_visible_tags();
                        }
                    });
                }
            }
        });
    }
    let paths_target = target_tag_paths.clone();
    let popover_weak = popover.downgrade();
    let weak_state_clear_tags = Rc::downgrade(state);
    clear_tags_btn.connect_clicked(move |_| {
        if let Some(popover) = popover_weak.upgrade() {
            popover.popdown();
        }
        let paths = paths_target.borrow().clone();
        if !paths.is_empty() {
            let store = crate::services::tags::Store::shared();
            let previous = store.snapshot().revision;
            if let Err(error) = store.clear_many(paths) {
                tracing::warn!(%error, "failed to clear tags from context menu");
            } else {
                let weak_refresh = weak_state_clear_tags.clone();
                run_after_tag_revision(previous, move || {
                    if let Some(state) = weak_refresh.upgrade() {
                        state.refresh_visible_tags();
                    }
                });
            }
        }
    });

    let paths_target = target_ratable_paths.clone();
    let popover_weak = popover.downgrade();
    clear_rating_btn.connect_clicked(move |_| {
        if let Some(popover) = popover_weak.upgrade() {
            popover.popdown();
        }
        let paths = paths_target.borrow().clone();
        if !paths.is_empty()
            && let Err(error) = crate::services::ratings::Store::shared().set_many(paths, None)
        {
            tracing::warn!(%error, "failed to clear rating from context menu");
        }
    });

    let target = Rc::new(RefCell::new(None::<(usize, FileEntry)>));
    let weak = Rc::downgrade(state);
    let open_target = target.clone();
    let open_popover = popover.downgrade();
    open.connect_clicked(move |_| {
        if let Some(popover) = open_popover.upgrade() {
            popover.popdown();
        }
        let Some((position, _)) = open_target.borrow().clone() else {
            return;
        };
        if let Some(state) = weak.upgrade() {
            if state.mode_views.borrow().mode() == BrowserMode::Columns {
                state.browser.activate(depth, position);
            } else {
                state.browser.activate_in_place(depth, position);
            }
        }
    });
    let open_with_target = target.clone();
    let open_with_popover = popover.downgrade();
    let chooser_parent_widget = widget.downgrade();
    let open_with_state = Rc::downgrade(state);
    open_with.connect_clicked(move |_| {
        if let Some(popover) = open_with_popover.upgrade() {
            popover.popdown();
        }
        let Some((_, entry)) = open_with_target.borrow().clone() else {
            return;
        };
        let Some(path) = entry.location.native_path() else {
            return;
        };
        let Some(parent) = chooser_parent_widget.upgrade() else {
            return;
        };
        let file = gio::File::for_path(path);
        let content_type = gio::content_type_guess(Some(path), None).0;
        let weak_error_state = open_with_state.clone();
        super::app_picker::present(
            &parent,
            &file,
            content_type.as_str(),
            Rc::new(move |message| {
                if let Some(state) = weak_error_state.upgrade() {
                    show_error_dialog(&state.overlay, "Unable to open file", &message);
                } else {
                    tracing::warn!(%message, "unable to open file with selected application");
                }
            }),
        );
    });
    let weak = Rc::downgrade(state);
    let preview_target = target.clone();
    let preview_popover = popover.downgrade();
    preview.connect_clicked(move |_| {
        if let Some(popover) = preview_popover.upgrade() {
            popover.popdown();
        }
        let Some((position, entry)) = preview_target.borrow().clone() else {
            return;
        };
        if let Some(state) = weak.upgrade()
            && !entry.is_directory()
        {
            state.browser.preview(depth, position);
        }
    });
    let weak_pin_multi = Rc::downgrade(state);
    let pin_multiple_popover = popover.downgrade();
    pin_multiple.connect_clicked(move |_| {
        if let Some(popover) = pin_multiple_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak_pin_multi.upgrade()
            && let Some(handler) = state.pin_handler.borrow().as_ref()
        {
            for entry in state
                .browser
                .selected_entries()
                .into_iter()
                .filter(|entry| entry.is_directory() && !is_trash_location(&entry.location))
            {
                handler(entry.location.clone(), entry.display_name.clone());
            }
        }
    });
    let weak = Rc::downgrade(state);
    let pin_target = target.clone();
    let pin_popover = popover.downgrade();
    pin.connect_clicked(move |_| {
        if let Some(popover) = pin_popover.upgrade() {
            popover.popdown();
        }
        let Some((_, entry)) = pin_target.borrow().clone() else {
            return;
        };
        if let Some(state) = weak.upgrade()
            && entry.is_directory()
            && let Some(handler) = state.pin_handler.borrow().as_ref()
        {
            handler(entry.location.clone(), entry.display_name.clone());
        }
    });
    let weak = Rc::downgrade(state);
    let copy_target = target.clone();
    let copy_popover = popover.downgrade();
    copy_path.connect_clicked(move |_| {
        if let Some(popover) = copy_popover.upgrade() {
            popover.popdown();
        }
        let Some((_, entry)) = copy_target.borrow().clone() else {
            return;
        };
        if let Some(state) = weak.upgrade() {
            let selected = state.browser.selected_entries();
            if selected.is_empty() {
                copy_locations(&[entry]);
            } else {
                copy_locations(&selected);
            }
        }
    });
    let weak = Rc::downgrade(state);
    let copy_name_target = target.clone();
    let copy_name_popover = popover.downgrade();
    copy_name.connect_clicked(move |_| {
        if let Some(popover) = copy_name_popover.upgrade() {
            popover.popdown();
        }
        let Some((_, entry)) = copy_name_target.borrow().clone() else {
            return;
        };
        if let Some(state) = weak.upgrade() {
            let selected = state.browser.selected_entries();
            let text = if selected.is_empty() {
                entry.display_name.clone()
            } else {
                selected
                    .iter()
                    .map(|e| e.display_name.clone())
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            if let Some(display) = gtk::gdk::Display::default() {
                display.clipboard().set_text(&text);
            }
        }
    });
    let weak = Rc::downgrade(state);
    let rename_target = target.clone();
    let rename_popover = popover.downgrade();
    rename.connect_clicked(move |_| {
        if let Some(popover) = rename_popover.upgrade() {
            popover.popdown();
        }
        let Some((position, _)) = rename_target.borrow().clone() else {
            return;
        };
        let weak = weak.clone();
        glib::idle_add_local_once(move || {
            if let Some(state) = weak.upgrade() {
                state.browser.select(depth, position);
                state.begin_rename();
            }
        });
    });
    connect_context_restore(&restore, &popover, state, &target);
    connect_context_restore(&restore_multiple, &popover, state, &target);
    connect_context_transfer(&move_to, &popover, state, &target, true);
    connect_context_transfer(&copy_to, &popover, state, &target, false);
    connect_context_transfer(&move_multiple, &popover, state, &target, true);
    connect_context_transfer(&copy_multiple, &popover, state, &target, false);
    connect_context_clipboard(&cut, &popover, state, &target, true);
    connect_context_clipboard(&cut_multiple, &popover, state, &target, true);
    connect_context_clipboard(&copy, &popover, state, &target, false);
    connect_context_clipboard(&copy_clipboard_multiple, &popover, state, &target, false);
    let weak_batch = Rc::downgrade(state);
    let batch_popover = popover.downgrade();
    batch_rename_multiple.connect_clicked(move |_| {
        if let Some(popover) = batch_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak_batch.upgrade() {
            let entries = state.browser.selected_entries();
            if entries.len() < 2
                || entries
                    .iter()
                    .any(|entry| is_trash_location(&entry.location))
            {
                return;
            }
            let parent = state.overlay.root().and_downcast::<gtk::Window>();
            let browser = state.browser.clone();
            let dialog = super::batch_rename::BatchRenameDialog::new(
                parent.as_ref(),
                entries,
                move |renames| {
                    browser.batch_rename(renames);
                },
            );
            dialog.present();
        }
    });
    let weak = Rc::downgrade(state);
    let paste_target = target.clone();
    let paste_popover = popover.downgrade();
    paste_folder.connect_clicked(move |_| {
        if let Some(popover) = paste_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade()
            && let Some((_, entry)) = paste_target.borrow().as_ref()
            && entry.is_directory()
        {
            state.paste_into(entry.location.clone());
        }
    });
    connect_context_trash(&move_to_trash, &popover, state, &target, in_trash);
    connect_context_trash(&trash_multiple, &popover, state, &target, in_trash);
    let weak_explore = Rc::downgrade(state);
    let target_explore = target.clone();
    let popover_explore = popover.downgrade();
    explore_archive.connect_clicked(move |_| {
        if let Some(popover) = popover_explore.upgrade() {
            popover.popdown();
        }
        let Some((depth, entry)) = target_explore.borrow().clone() else {
            return;
        };
        let Some(path) = entry.location.native_path() else {
            return;
        };
        if let Some(state) = weak_explore.upgrade() {
            state.browser.descend(
                depth,
                Location::uri(format!("archive://{}/", path.display())),
            );
        }
    });
    connect_extract_here(&extract_here, &popover, state, &target);
    connect_extract_to(&extract_to, &popover, state, &target, widget);
    connect_compress(&compress, &popover, state, &target, widget);
    connect_compress(&compress_multiple, &popover, state, &target, widget);
    let weak = Rc::downgrade(state);
    let dup_target = target.clone();
    let dup_popover = popover.downgrade();
    duplicate.connect_clicked(move |_| {
        if let Some(popover) = dup_popover.upgrade() {
            popover.popdown();
        }
        let Some((_, entry)) = dup_target.borrow().clone() else {
            return;
        };
        if let Some(state) = weak.upgrade() {
            state.duplicate_entries(&[entry]);
        }
    });
    let term_target = target.clone();
    let term_popover = popover.downgrade();
    open_terminal.connect_clicked(move |_| {
        if let Some(popover) = term_popover.upgrade() {
            popover.popdown();
        }
        let Some((_, entry)) = term_target.borrow().clone() else {
            return;
        };
        let target_path = if entry.is_directory() {
            entry.location.native_path().map(Path::to_path_buf)
        } else {
            entry
                .location
                .parent()
                .and_then(|p| p.native_path().map(Path::to_path_buf))
        };
        if let Some(path) = target_path {
            open_terminal_at(&path);
        }
    });
    let weak = Rc::downgrade(state);
    let dup_multi_target = target.clone();
    let dup_multi_popover = popover.downgrade();
    duplicate_multiple.connect_clicked(move |_| {
        if let Some(popover) = dup_multi_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade() {
            let entries = context_entries(&state, &dup_multi_target);
            state.duplicate_entries(&entries);
        }
    });
    let weak = Rc::downgrade(state);
    let inv_multi_popover = popover.downgrade();
    invert_multiple.connect_clicked(move |_| {
        if let Some(popover) = inv_multi_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade() {
            state.invert_selection(depth);
        }
    });
    let weak = Rc::downgrade(state);
    let properties_target = target.clone();
    let properties_popover = popover.downgrade();
    properties.connect_clicked(move |_| {
        if let Some(popover) = properties_popover.upgrade() {
            popover.popdown();
        }
        let Some((_, entry)) = properties_target.borrow().clone() else {
            return;
        };
        if let Some(state) = weak.upgrade() {
            state.show_entry_properties(entry);
        }
    });
    let weak = Rc::downgrade(state);
    let paths_target = target.clone();
    let paths_popover = popover.downgrade();
    copy_paths.connect_clicked(move |_| {
        if let Some(popover) = paths_popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade() {
            copy_locations(&context_entries(&state, &paths_target));
        }
    });

    let show_menu = Rc::new({
        let weak_state = Rc::downgrade(state);
        let weak_popover = popover.downgrade();
        let selection = selection.clone();
        let source_position = source_position.clone();
        let target = target.clone();
        let music_actions = music_actions.clone();
        let rating_row = rating_row.clone();
        let rating_images = rating_images.clone();
        let rating_buttons = rating_buttons.clone();
        let clear_rating_btn = clear_rating_btn.clone();
        let target_ratable_paths = target_ratable_paths.clone();
        let tags_row = tags_row.clone();
        let tag_buttons = tag_buttons.clone();
        let clear_tags_btn = clear_tags_btn.clone();
        let target_tag_paths = target_tag_paths.clone();
        let open_with = open_with.clone();
        let move_to = move_to.clone();
        let copy_to = copy_to.clone();
        let move_multiple = move_multiple.clone();
        let copy_multiple = copy_multiple.clone();
        let custom = custom.clone();
        let custom_separator = custom_separator.clone();
        let preview = preview.clone();
        let explore_archive = explore_archive.clone();
        let extract_here = extract_here.clone();
        let extract_to = extract_to.clone();
        let compress = compress.clone();
        let compress_multiple = compress_multiple.clone();
        let pin = pin.clone();
        let pin_multiple = pin_multiple.clone();
        let paste_folder = paste_folder.clone();
        let duplicate = duplicate.clone();
        let open_terminal = open_terminal.clone();
        let duplicate_multiple = duplicate_multiple.clone();
        let invert_multiple = invert_multiple.clone();
        let heading = heading.clone();
        let summary = summary.clone();
        let open_label = open_label.clone();
        let open_in_hermes_player = open_in_hermes_player.clone();
        let single = single.clone();
        let multiple = multiple.clone();
        let content = content.clone();
        let widget_weak = widget.downgrade();
        move |filtered_position: usize, pointing_rect: Option<gtk::gdk::Rectangle>| -> bool {
            let Some(state) = weak_state.upgrade() else {
                return false;
            };
            let Some(resolved_position) = source_position(filtered_position as u32) else {
                return false;
            };
            let Some(entry) = state.browser.entry_at(depth, resolved_position) else {
                return false;
            };

            if !selection.is_selected(filtered_position as u32) {
                selection.select_item(filtered_position as u32, true);
            }
            let selected_positions = bitset_positions(&selection.selection())
                .into_iter()
                .filter_map(|position| source_position(position))
                .collect::<Vec<_>>();
            state
                .browser
                .set_selection(depth, &selected_positions, Some(resolved_position));
            target.replace(Some((resolved_position, entry.clone())));
            let entries = state.browser.selected_entries();
            let options = super::theme::ThemeManager::shared().context_menu_options();
            music_actions
                .set_visible(options.music && !in_trash && audio_context_actions_visible(&entries));
            let ratable_paths = entries
                .iter()
                .filter_map(|entry| {
                    let path = entry.location.native_path()?;
                    if crate::services::ratings::is_ratable_format(path) {
                        Some(path.to_path_buf())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            let rating_visible = !in_trash && !ratable_paths.is_empty();
            rating_row.set_visible(rating_visible);
            if rating_visible {
                target_ratable_paths.replace(ratable_paths.clone());
                let store = crate::services::ratings::Store::shared();
                let common_rating = {
                    let first = store.get(&ratable_paths[0]);
                    if ratable_paths.iter().all(|p| store.get(p) == first) {
                        first
                    } else {
                        None
                    }
                };
                let active = common_rating.unwrap_or(0);
                for (i, img) in rating_images.iter().enumerate() {
                    if (i as u8) < active {
                        crate::assets::set_primary_icon(img, crate::assets::icons::STAR_FILLED);
                    } else {
                        crate::assets::set_text_icon(img, crate::assets::icons::STAR);
                    }
                }
                for (i, btn) in rating_buttons.iter().enumerate() {
                    let star_num = i + 1;
                    btn.set_tooltip_text(Some(&if active == star_num as u8 {
                        format!("Click to remove {star_num}-star rating")
                    } else {
                        format!(
                            "Rate {star_num} star{}",
                            if star_num == 1 { "" } else { "s" }
                        )
                    }));
                }
                clear_rating_btn.set_sensitive(
                    common_rating.is_some() || ratable_paths.iter().any(|p| store.get(p).is_some()),
                );
            } else {
                target_ratable_paths.replace(Vec::new());
            }
            let tag_paths = entries
                .iter()
                .filter_map(|e| e.location.native_path().map(Path::to_path_buf))
                .collect::<Vec<_>>();
            let tags_visible = !in_trash && !tag_paths.is_empty();
            tags_row.set_visible(tags_visible);
            if tags_visible {
                target_tag_paths.replace(tag_paths.clone());
                let store = crate::services::tags::Store::shared();
                for (color, btn) in &tag_buttons {
                    let all_have = tag_paths.iter().all(|p| store.get(p).contains(color));
                    if all_have {
                        btn.add_css_class("active");
                    } else {
                        btn.remove_css_class("active");
                    }
                }
                clear_tags_btn.set_sensitive(tag_paths.iter().any(|p| !store.get(p).is_empty()));
            } else {
                target_tag_paths.replace(Vec::new());
            }
            open_with.set_visible(options.open_with && !entry.is_directory() && !in_trash);
            for button in [&move_to, &copy_to, &move_multiple, &copy_multiple] {
                button.set_visible(options.transfer_destinations && !in_trash);
            }
            let custom_paths = entries
                .iter()
                .filter_map(|entry| entry.location.native_path().map(Path::to_path_buf))
                .collect::<Vec<_>>();
            let mut custom_visible = false;
            while let Some(child) = custom.first_child() {
                custom.remove(&child);
            }
            if options.custom_actions
                && !in_trash
                && custom_paths.len() == entries.len()
                && let Some(popover) = weak_popover.upgrade()
                && let Some(parent) = widget_weak.upgrade()
            {
                match load_custom_actions() {
                    Ok(actions) => {
                        for action in actions
                            .into_iter()
                            .filter(|action| action.applies_to(&custom_paths))
                        {
                            let button = item_context_option(
                                crate::assets::icons::SETTINGS_2,
                                &action.name,
                                "",
                            );
                            connect_custom_action(
                                &button, &popover, &state, &target, &parent, action,
                            );
                            custom.append(&button);
                            custom_visible = true;
                        }
                    }
                    Err(error) => tracing::warn!(%error, "unable to load custom actions"),
                }
            }
            custom.set_visible(custom_visible);
            custom_separator.set_visible(custom_visible);
            preview
                .set_visible(options.preview && entry_supports_quick_preview(&entry) && !in_trash);
            let archive = options.archives && is_archive_entry(&entry) && !in_trash;
            explore_archive.set_visible(archive);
            extract_here.set_visible(archive);
            extract_to.set_visible(archive);
            compress.set_visible(
                options.archives && !in_trash && (entry.is_directory() || options.compress_files),
            );
            compress_multiple.set_visible(
                options.archives
                    && !in_trash
                    && (entries.iter().all(FileEntry::is_directory) || options.compress_files),
            );
            pin.set_visible(
                options.pin && entry.is_directory() && !is_trash_location(&entry.location),
            );
            pin_multiple.set_visible(
                options.pin
                    && !in_trash
                    && entries
                        .iter()
                        .any(|entry| entry.is_directory() && !is_trash_location(&entry.location)),
            );
            paste_folder.set_visible(entry.is_directory() && !in_trash);
            paste_folder.set_sensitive(clipboard_has_files());
            duplicate.set_visible(!in_trash);
            open_terminal.set_visible(
                !in_trash && (entry.is_directory() || entry.location.parent().is_some()),
            );
            duplicate_multiple.set_visible(!in_trash);
            invert_multiple.set_visible(selection.n_items() > 0);
            if entries.len() > 1 {
                heading.set_text(&format!("{} items selected", entries.len()));
                summary.set_text(&selected_items_summary(&entries));
                if entries.iter().all(FileEntry::is_directory) {
                    open_label.set_text("Open folders");
                } else {
                    open_label.set_text("Open items");
                }
                open_in_hermes_player.set_visible(false);
                single.set_visible(false);
                multiple.set_visible(true);
            } else {
                heading.set_text(&entry.display_name);
                summary.set_text(&compact_display_path(&entry.location));
                if entry.is_directory() {
                    open_label.set_text("Open folder");
                    let show_sync = options.music && !in_trash && folder_is_music_path(&entry);
                    open_in_hermes_player.set_visible(show_sync);
                    if options.music
                        && !in_trash
                        && !show_sync
                        && let Some(dir_path) = entry.location.native_path().map(Path::to_path_buf)
                    {
                        let weak_btn = open_in_hermes_player.downgrade();
                        let weak_pop = weak_popover.clone();
                        glib::MainContext::default().spawn_local(async move {
                            let has_audio =
                                gio::spawn_blocking(move || folder_contains_audio(&dir_path))
                                    .await
                                    .unwrap_or(false);
                            if has_audio
                                && let Some(pop) = weak_pop.upgrade()
                                && pop.is_visible()
                                && let Some(btn) = weak_btn.upgrade()
                            {
                                btn.set_visible(true);
                            }
                        });
                    }
                } else {
                    open_in_hermes_player.set_visible(false);
                    let (content_type, _) = gio::content_type_guess(
                        entry.location.native_path().map(Path::new),
                        None::<&[u8]>,
                    );
                    let app_name = gio::AppInfo::default_for_type(&content_type, false)
                        .map(|app| app.display_name().to_string());
                    if let Some(app) = app_name {
                        open_label.set_text(&format!("Open in {app}"));
                    } else {
                        open_label.set_text("Open");
                    }
                }
                single.set_visible(true);
                multiple.set_visible(false);
            }
            super::context_menu::tidy_separators(&single);
            super::context_menu::tidy_separators(&multiple);
            super::context_menu::tidy_separators(&content);
            let Some(popover) = weak_popover.upgrade() else {
                return false;
            };
            if let Some(rect) = pointing_rect {
                popover.set_pointing_to(Some(&rect));
            } else if let Some(parent) = popover.parent() {
                let anchor = safe_menu_anchor(&parent);
                popover.set_position(gtk::PositionType::Bottom);
                popover.set_pointing_to(Some(&anchor));
            } else {
                popover.set_pointing_to(None);
            }
            popover.popup();
            true
        }
    });

    let click = gtk::GestureClick::new();
    click.set_button(3);
    let menu_for_click = show_menu.clone();
    click.connect_pressed(move |gesture, _, x, y| {
        let Some(picked) = gesture
            .widget()
            .and_then(|widget| widget.pick(x, y, gtk::PickFlags::DEFAULT))
        else {
            return;
        };
        let Some(filtered_position) = pick_position(&picked) else {
            return;
        };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let rect = gtk::gdk::Rectangle::new(x.round() as i32, y.round() as i32, 1, 1);
        menu_for_click(filtered_position as usize, Some(rect));
    });
    widget.add_controller(click);

    let trigger_keyboard_menu = Rc::new({
        let show_menu = show_menu.clone();
        let selection = selection.clone();
        let weak_state = Rc::downgrade(state);
        let source_position = source_position.clone();
        move || -> bool {
            let selected_positions = bitset_positions(&selection.selection());
            let filtered_position = if let Some(first) = selected_positions.first().copied() {
                Some(first as usize)
            } else if let Some(state) = weak_state.upgrade()
                && let Some((f_depth, f_pos, _)) = state.browser.focused_item()
                && f_depth == depth
            {
                (0..selection.n_items())
                    .find(|&p| source_position(p) == Some(f_pos))
                    .map(|p| p as usize)
            } else {
                None
            };
            let Some(filtered_pos) = filtered_position else {
                return false;
            };
            show_menu(filtered_pos, None)
        }
    });

    state
        .active_context_menu
        .replace(Some(trigger_keyboard_menu.clone()));

    let item_keys = gtk::EventControllerKey::new();
    item_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let trigger_for_keys = trigger_keyboard_menu.clone();
    item_keys.connect_key_pressed(move |_, key, _, modifiers| {
        let is_menu = key == gtk::gdk::Key::Menu
            || (key == gtk::gdk::Key::F10
                && modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK));
        if is_menu && trigger_for_keys() {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    widget.add_controller(item_keys);
}

fn entry_responds_to_single_click(entry: &FileEntry, previews_enabled: bool) -> bool {
    entry.is_directory() || (previews_enabled && entry_supports_quick_preview(entry))
}

fn audio_context_actions_visible(entries: &[FileEntry]) -> bool {
    !entries.is_empty() && entries.iter().all(crate::app::music_order::is_audio)
}

pub(super) fn entry_supports_quick_preview(entry: &FileEntry) -> bool {
    if !matches!(entry.kind, EntryKind::File | EntryKind::FileSymbolicLink) {
        return false;
    }

    let (content_type, _) =
        gio::content_type_guess(Some(Path::new(&entry.native_name)), None::<&[u8]>);
    let mut family = classify_by_mime(&content_type);
    if family == FormatFamily::Unknown {
        if gio::content_type_is_a(&content_type, "text/plain") {
            family = FormatFamily::PlainText;
        } else {
            family = classify_by_name(&entry.native_name);
        }
    }
    family.supports_quick_preview()
}

struct TrashSummary {
    entries: Vec<FileEntry>,
    item_count: usize,
    total_size: u64,
}

const TRASH_ATTRIBUTES: &str = "standard::display-name,standard::name,standard::type,standard::is-symlink,standard::size,time::modified";

async fn summarize_trash(root: &gio::File) -> Result<TrashSummary, glib::Error> {
    let enumerator = root
        .enumerate_children_future(
            TRASH_ATTRIBUTES,
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            glib::Priority::DEFAULT,
        )
        .await?;
    let mut entries = Vec::new();
    let mut item_count = 0_usize;
    let mut total_size = 0_u64;
    loop {
        let children = enumerator
            .next_files_future(64, glib::Priority::DEFAULT)
            .await?;
        if children.is_empty() {
            break;
        }
        for info in children {
            let file = root.child(info.name());
            let (count, size) = measure_trash_entry(file.clone(), info.clone()).await?;
            item_count = item_count.saturating_add(count);
            total_size = total_size.saturating_add(size);
            entries.push(trash_file_entry(file, &info));
        }
    }
    Ok(TrashSummary {
        entries,
        item_count,
        total_size,
    })
}

type TrashMeasurementFuture = Pin<Box<dyn Future<Output = Result<(usize, u64), glib::Error>>>>;

fn measure_trash_entry(file: gio::File, info: gio::FileInfo) -> TrashMeasurementFuture {
    Box::pin(async move {
        let mut count = 1_usize;
        let mut size = if info.file_type() == gio::FileType::Regular {
            info.size().max(0) as u64
        } else {
            0
        };
        if info.file_type() == gio::FileType::Directory && !info.is_symlink() {
            let enumerator = file
                .enumerate_children_future(
                    TRASH_ATTRIBUTES,
                    gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                    glib::Priority::DEFAULT,
                )
                .await?;
            loop {
                let children = enumerator
                    .next_files_future(64, glib::Priority::DEFAULT)
                    .await?;
                if children.is_empty() {
                    break;
                }
                for child in children {
                    let (child_count, child_size) =
                        measure_trash_entry(file.child(child.name()), child).await?;
                    count = count.saturating_add(child_count);
                    size = size.saturating_add(child_size);
                }
            }
        }
        Ok((count, size))
    })
}

fn trash_file_entry(file: gio::File, info: &gio::FileInfo) -> FileEntry {
    let kind = match (info.file_type(), info.is_symlink()) {
        (gio::FileType::Directory, true) => EntryKind::DirectorySymbolicLink,
        (gio::FileType::Regular, true) => EntryKind::FileSymbolicLink,
        (gio::FileType::Directory, false) => EntryKind::Directory,
        (gio::FileType::Regular, false) => EntryKind::File,
        (gio::FileType::SymbolicLink, _) => EntryKind::SymbolicLink,
        _ => EntryKind::Other,
    };
    crate::model::FileEntry(std::rc::Rc::new(crate::model::FileEntryInner {
        music_tags: None,
        trash_info: None,
        location: location_for_gio_file(&file),
        native_name: info.name().into_os_string(),
        display_name: info.display_name().to_string(),
        kind,
        size: if matches!(kind, EntryKind::File | EntryKind::FileSymbolicLink) {
            crate::model::MetadataValue::Known(info.size().max(0) as u64)
        } else {
            crate::model::MetadataValue::Unknown
        },
        modified_unix_seconds: info
            .modification_date_time()
            .map(|time| crate::model::MetadataValue::Known(time.to_unix()))
            .unwrap_or(crate::model::MetadataValue::Unavailable),
    }))
}

fn selected_items_summary(entries: &[FileEntry]) -> String {
    let mut names = entries
        .iter()
        .take(3)
        .map(|entry| entry.display_name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if entries.len() > 3 {
        names.push_str(", …");
    }
    names
}

fn context_entries(
    state: &ViewState,
    target: &RefCell<Option<(usize, FileEntry)>>,
) -> Vec<FileEntry> {
    let entries = state.browser.selected_entries();
    if entries.is_empty() {
        target
            .borrow()
            .as_ref()
            .map(|(_, entry)| vec![entry.clone()])
            .unwrap_or_default()
    } else {
        entries
    }
}

fn connect_custom_action(
    button: &gtk::Button,
    popover: &gtk::Popover,
    state: &Rc<ViewState>,
    target: &Rc<RefCell<Option<(usize, FileEntry)>>>,
    parent: &gtk::Widget,
    action: CustomAction,
) {
    let weak = Rc::downgrade(state);
    let target = target.clone();
    let popover = popover.downgrade();
    let parent = parent.downgrade();
    button.connect_clicked(move |_| {
        if let Some(popover) = popover.upgrade() {
            popover.popdown();
        }
        let Some(state) = weak.upgrade() else {
            return;
        };
        let paths = context_entries(&state, &target)
            .iter()
            .filter_map(|entry| entry.location.native_path().map(Path::to_path_buf))
            .collect::<Vec<_>>();
        if let Some(parent) = parent.upgrade() {
            request_custom_action(&parent, action.clone(), paths);
        }
    });
}

#[expect(
    deprecated,
    reason = "GTK 4.10 dialog replacements are unavailable in the supported runtime"
)]
fn request_custom_action(parent: &gtk::Widget, action: CustomAction, paths: Vec<PathBuf>) {
    if !action.confirm {
        execute_custom_action(parent, action, paths);
        return;
    }
    let Some(window) = parent.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .transient_for(&window)
        .modal(true)
        .title(format!("Run {}?", action.name))
        .build();
    dialog.add_css_class("drive-confirm-dialog");
    let message = gtk::Label::new(Some(&format!(
        "Run this action on {} selected {}?",
        paths.len(),
        if paths.len() == 1 { "item" } else { "items" }
    )));
    message.set_wrap(true);
    message.set_xalign(0.0);
    dialog.content_area().append(&message);
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    let run = dialog.add_button("Run", gtk::ResponseType::Accept);
    run.add_css_class("suggested-action");
    let parent = parent.clone();
    dialog.connect_response(move |dialog, response| {
        dialog.close();
        if response == gtk::ResponseType::Accept {
            execute_custom_action(&parent, action.clone(), paths.clone());
        }
    });
    dialog.present();
}

fn execute_custom_action(parent: &gtk::Widget, action: CustomAction, paths: Vec<PathBuf>) {
    let title = action.name.clone();
    let command = match action.command_for(&paths) {
        Ok(command) => command,
        Err(error) => {
            show_error_dialog(parent, "Unable to run custom action", &error);
            return;
        }
    };
    let parent = parent.clone();
    glib::MainContext::default().spawn_local(async move {
        let result = gio::spawn_blocking(move || {
            Command::new(&command.program)
                .args(&command.arguments)
                .status()
                .map_err(|error| format!("Unable to start {}: {error}", command.program))
                .and_then(|status| {
                    if status.success() {
                        Ok(())
                    } else {
                        Err(format!("The action exited with {status}"))
                    }
                })
        })
        .await;
        let error = match result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some("The custom action worker stopped unexpectedly".to_owned()),
        };
        if let Some(error) = error {
            show_error_dialog(&parent, &format!("Unable to run {title}"), &error);
        }
    });
}

fn is_archive_entry(entry: &FileEntry) -> bool {
    !entry.is_directory()
        && classify_by_name(&entry.native_name) == FormatFamily::Archive
        && entry.location.native_path().is_some()
}

fn archive_stem(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("Archive");
    for suffix in [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".tbz2", ".txz", ".zip", ".7z",
        ".rar", ".tar",
    ] {
        if name.to_ascii_lowercase().ends_with(suffix) {
            return name[..name.len().saturating_sub(suffix.len())].to_owned();
        }
    }
    path.file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("Archive")
        .to_owned()
}

fn unique_archive_destination(parent: &Path, stem: &str) -> PathBuf {
    let candidate = parent.join(stem);
    if !candidate.exists() {
        return candidate;
    }
    for suffix in 2..10_000 {
        let candidate = parent.join(format!("{stem} ({suffix})"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem}-extracted"))
}

fn connect_extract_here(
    button: &gtk::Button,
    popover: &gtk::Popover,
    state: &Rc<ViewState>,
    target: &Rc<RefCell<Option<(usize, FileEntry)>>>,
) {
    let weak = Rc::downgrade(state);
    let target = target.clone();
    let popover = popover.downgrade();
    button.connect_clicked(move |_| {
        if let Some(popover) = popover.upgrade() {
            popover.popdown();
        }
        let Some(state) = weak.upgrade() else {
            return;
        };
        let Some((_, entry)) = target.borrow().clone() else {
            return;
        };
        let Some(path) = entry.location.native_path() else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        let destination = unique_archive_destination(parent, &archive_stem(path));
        state
            .browser
            .extract_archive(entry.location.clone(), Location::local(destination));
    });
}

#[expect(
    deprecated,
    reason = "GTK 4.10 file dialog replacement is unavailable in the supported runtime"
)]
fn connect_extract_to(
    button: &gtk::Button,
    popover: &gtk::Popover,
    state: &Rc<ViewState>,
    target: &Rc<RefCell<Option<(usize, FileEntry)>>>,
    parent: &gtk::Widget,
) {
    let weak = Rc::downgrade(state);
    let target = target.clone();
    let popover = popover.downgrade();
    let parent = parent.downgrade();
    button.connect_clicked(move |_| {
        if let Some(popover) = popover.upgrade() {
            popover.popdown();
        }
        let Some(state) = weak.upgrade() else {
            return;
        };
        let Some((_, entry)) = target.borrow().clone() else {
            return;
        };
        let Some(archive_path) = entry.location.native_path() else {
            return;
        };
        let Some(window) = parent
            .upgrade()
            .and_then(|parent| parent.root())
            .and_downcast::<gtk::Window>()
        else {
            return;
        };
        let chooser = gtk::FileChooserNative::builder()
            .title("Extract archive to")
            .transient_for(&window)
            .modal(true)
            .action(gtk::FileChooserAction::SelectFolder)
            .accept_label("Extract")
            .cancel_label("Cancel")
            .build();
        let browser = state.browser.clone();
        let archive = entry.location.clone();
        let stem = archive_stem(archive_path);
        chooser.connect_response(move |chooser, response| {
            if response == gtk::ResponseType::Accept
                && let Some(folder) = chooser.file().and_then(|file| file.path())
            {
                browser.extract_archive(
                    archive.clone(),
                    Location::local(unique_archive_destination(&folder, &stem)),
                );
            }
            chooser.destroy();
        });
        chooser.show();
    });
}

fn connect_compress(
    button: &gtk::Button,
    popover: &gtk::Popover,
    state: &Rc<ViewState>,
    target: &Rc<RefCell<Option<(usize, FileEntry)>>>,
    parent: &gtk::Widget,
) {
    let weak = Rc::downgrade(state);
    let target = target.clone();
    let popover = popover.downgrade();
    let parent = parent.downgrade();
    button.connect_clicked(move |_| {
        if let Some(popover) = popover.upgrade() {
            popover.popdown();
        }
        let Some(state) = weak.upgrade() else {
            return;
        };
        let entries = context_entries(&state, &target);
        if let Some(parent) = parent.upgrade() {
            show_compress_dialog(&state, entries, &parent);
        }
    });
}

#[expect(
    deprecated,
    reason = "GTK 4.10 dialog replacements are unavailable in the supported runtime"
)]
fn show_compress_dialog(state: &Rc<ViewState>, entries: Vec<FileEntry>, parent: &gtk::Widget) {
    let Some(window) = parent.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let Some(folder) = entries
        .first()
        .and_then(|entry| entry.location.native_path())
        .and_then(Path::parent)
        .map(Path::to_path_buf)
    else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .transient_for(&window)
        .modal(true)
        .title("Create Archive")
        .build();
    dialog.add_css_class("drive-confirm-dialog");
    let name = gtk::Entry::builder()
        .placeholder_text("Archive name")
        .text(if entries.len() == 1 {
            &entries[0].display_name
        } else {
            "Archive"
        })
        .hexpand(true)
        .build();
    let format = gtk::ComboBoxText::new();
    format.append(Some("zip"), "ZIP archive (.zip)");
    format.append(Some("tar-gz"), "Gzip TAR (.tar.gz)");
    format.append(Some("tar-zst"), "Compressed TAR (.tar.zst)");
    format.append(Some("7z"), "7-Zip archive (.7z)");
    format.set_active_id(Some("zip"));
    dialog.content_area().append(&name);
    dialog.content_area().append(&format);
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    let create = dialog.add_button("Create", gtk::ResponseType::Accept);
    create.add_css_class("suggested-action");
    let browser = state.browser.clone();
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Accept {
            let extension = match format.active_id().as_deref() {
                Some("tar-gz") => ".tar.gz",
                Some("tar-zst") => ".tar.zst",
                Some("7z") => ".7z",
                _ => ".zip",
            };
            let mut archive_name = name.text().trim().to_owned();
            for known in [".zip", ".tar.gz", ".tar.zst", ".7z"] {
                if archive_name.to_ascii_lowercase().ends_with(known) {
                    archive_name.truncate(archive_name.len().saturating_sub(known.len()));
                }
            }
            archive_name.push_str(extension);
            if validate_basename(&archive_name).is_ok() {
                browser.compress_archive(
                    entries.iter().map(|entry| entry.location.clone()).collect(),
                    Location::local(folder.join(archive_name)),
                );
                dialog.close();
                return;
            }
            name.add_css_class("error");
            name.set_tooltip_text(Some("Enter a valid archive name"));
            name.grab_focus();
            return;
        }
        dialog.close();
    });
    dialog.present();
}

fn connect_context_trash(
    button: &gtk::Button,
    popover: &gtk::Popover,
    state: &Rc<ViewState>,
    target: &Rc<RefCell<Option<(usize, FileEntry)>>>,
    permanent: bool,
) {
    let weak = Rc::downgrade(state);
    let target = target.clone();
    let popover = popover.downgrade();
    button.connect_clicked(move |_| {
        if let Some(popover) = popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade() {
            let entries = context_entries(&state, &target);
            state.show_delete_confirmation(entries, permanent);
        }
    });
}

fn connect_context_restore(
    button: &gtk::Button,
    popover: &gtk::Popover,
    state: &Rc<ViewState>,
    target: &Rc<RefCell<Option<(usize, FileEntry)>>>,
) {
    let weak = Rc::downgrade(state);
    let target = target.clone();
    let popover = popover.downgrade();
    button.connect_clicked(move |_| {
        if let Some(popover) = popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade() {
            state.browser.restore(context_entries(&state, &target));
        }
    });
}

fn connect_context_transfer(
    button: &gtk::Button,
    popover: &gtk::Popover,
    state: &Rc<ViewState>,
    target: &Rc<RefCell<Option<(usize, FileEntry)>>>,
    move_sources: bool,
) {
    let weak = Rc::downgrade(state);
    let target = target.clone();
    let popover = popover.downgrade();
    button.connect_clicked(move |_| {
        if let Some(popover) = popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade() {
            state.show_transfer_dialog(context_entries(&state, &target), move_sources);
        }
    });
}

fn connect_context_clipboard(
    button: &gtk::Button,
    popover: &gtk::Popover,
    state: &Rc<ViewState>,
    target: &Rc<RefCell<Option<(usize, FileEntry)>>>,
    cut: bool,
) {
    let weak = Rc::downgrade(state);
    let target = target.clone();
    let popover = popover.downgrade();
    button.connect_clicked(move |_| {
        if let Some(popover) = popover.upgrade() {
            popover.popdown();
        }
        if let Some(state) = weak.upgrade() {
            let entries = context_entries(&state, &target);
            if cut {
                state.cut_entries(&entries);
            } else {
                state.copy_entries(&entries);
            }
        }
    });
}

fn refresh_transfer_suggestions(
    field: &gtk::Entry,
    suggestions: &gtk::Box,
    generation: &Rc<Cell<u64>>,
    base: std::path::PathBuf,
) {
    let request = generation.get().saturating_add(1);
    generation.set(request);
    let input = field.text().to_string();
    let home = glib::home_dir();
    let field = field.clone();
    let suggestions = suggestions.clone();
    let generation = generation.clone();
    glib::MainContext::default().spawn_local(async move {
        let matches =
            gio::spawn_blocking(move || directory_suggestions(&input, &base, &home)).await;
        if generation.get() != request {
            return;
        }
        while let Some(child) = suggestions.first_child() {
            suggestions.remove(&child);
        }
        let Ok(matches) = matches else {
            return;
        };
        if matches.is_empty() {
            let empty = gtk::Label::new(Some("No matching folders"));
            empty.add_css_class("transfer-suggestions-empty");
            empty.set_xalign(0.0);
            suggestions.append(&empty);
        }
        for path in matches {
            let option = gtk::Button::new();
            option.add_css_class("transfer-suggestion");
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 9);
            row.append(&crate::assets::primary_icon(
                crate::assets::icons::FOLDER,
                16,
            ));
            let label = gtk::Label::new(Some(&compact_native_path(&path)));
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            label.set_xalign(0.0);
            label.set_hexpand(true);
            row.append(&label);
            option.set_child(Some(&row));
            option.set_tooltip_text(Some(&path.to_string_lossy()));
            let selected_field = field.clone();
            option.connect_clicked(move |_| {
                selected_field.remove_css_class("error");
                selected_field.set_text(&folder_input_path(&path));
                selected_field.set_position(-1);
                selected_field.grab_focus();
            });
            suggestions.append(&option);
        }
    });
}

fn folder_input_path(path: &Path) -> String {
    let path = compact_native_path(path);
    if path.ends_with(std::path::MAIN_SEPARATOR) {
        path
    } else {
        format!("{path}{}", std::path::MAIN_SEPARATOR)
    }
}

fn resolve_destination_path(input: &str, base: &Path, home: &Path) -> std::path::PathBuf {
    let input = input.trim();
    if input == "~" {
        home.to_path_buf()
    } else if let Some(relative) = input.strip_prefix("~/") {
        home.join(relative)
    } else {
        let path = Path::new(input);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            base.join(path)
        }
    }
}

fn directory_suggestions(input: &str, base: &Path, home: &Path) -> Vec<std::path::PathBuf> {
    let resolved = resolve_destination_path(input, base, home);
    let trailing_separator = input.trim_end().ends_with(std::path::MAIN_SEPARATOR);
    let (directory, prefix) = if trailing_separator {
        (resolved, String::new())
    } else {
        (
            resolved.parent().unwrap_or(base).to_path_buf(),
            resolved
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
                .unwrap_or_default(),
        )
    };
    let Ok(children) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut matches = children
        .filter_map(Result::ok)
        .map(|child| child.path())
        .filter(|path| path.is_dir())
        .filter(|path| {
            path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy().to_lowercase();
                (prefix.starts_with('.') || !name.starts_with('.')) && name.starts_with(&prefix)
            })
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    });
    matches.truncate(8);
    matches
}

fn install_directory_drop_target(
    state: &Rc<ViewState>,
    widget: &impl IsA<gtk::Widget>,
    destination: Location,
) {
    widget.add_css_class("file-drop-zone");
    let drop = gtk::DropTarget::new(
        gtk::gdk::FileList::static_type(),
        gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE,
    );
    drop.connect_enter(|target, _, _| file_drop_action(target));
    drop.connect_motion(|target, _, _| file_drop_action(target));
    let weak = Rc::downgrade(state);
    drop.connect_drop(move |target, value, _, _| {
        let Some(state) = weak.upgrade() else {
            return false;
        };
        transfer_dropped_files(&state, target, value, destination.clone())
    });
    widget.add_controller(drop);
}

#[cfg(test)]
fn transfer_has_collision(source: &Location, destination: &Location) -> bool {
    let source = gio_file_for_location(source);
    let destination = gio_file_for_location(destination);
    let Some(name) = source.basename() else {
        return false;
    };
    let target = destination.child(name);
    if source.equal(&target) || source.equal(&destination) || destination.has_prefix(&source) {
        return false;
    }
    target.query_exists(None::<&gio::Cancellable>)
}

fn transfer_dropped_files(
    state: &Rc<ViewState>,
    target: &gtk::DropTarget,
    value: &glib::Value,
    destination: Location,
) -> bool {
    let Some(sources) = locations_from_file_list_value(value) else {
        return false;
    };
    if sources.is_empty() {
        return false;
    }
    let move_sources = file_drop_action(target) == gtk::gdk::DragAction::MOVE;
    state.start_transfer(destination, sources, move_sources);
    true
}

pub(super) fn file_drop_action(target: &gtk::DropTarget) -> gtk::gdk::DragAction {
    let Some(drop) = target.current_drop() else {
        return gtk::gdk::DragAction::empty();
    };
    preferred_file_drop_action(drop.actions(), drop.drag().is_some())
}

pub(super) fn preferred_file_drop_action(
    actions: gtk::gdk::DragAction,
    local: bool,
) -> gtk::gdk::DragAction {
    if actions.contains(gtk::gdk::DragAction::MOVE)
        && (local || !actions.contains(gtk::gdk::DragAction::COPY))
    {
        gtk::gdk::DragAction::MOVE
    } else if actions.contains(gtk::gdk::DragAction::COPY) {
        gtk::gdk::DragAction::COPY
    } else {
        gtk::gdk::DragAction::empty()
    }
}

pub(super) fn locations_from_file_list_value(value: &glib::Value) -> Option<Vec<Location>> {
    let files = value.get::<gtk::gdk::FileList>().ok()?;
    let locations = files
        .files()
        .iter()
        .map(location_for_gio_file)
        .collect::<Vec<_>>();
    (!locations.is_empty()).then_some(locations)
}

pub(super) fn location_for_gio_file(file: &gio::File) -> Location {
    file.path()
        .map(Location::local)
        .unwrap_or_else(|| Location::uri(file.uri().as_str()))
}

pub(crate) fn file_drag_content(entries: &[FileEntry]) -> Option<gtk::gdk::ContentProvider> {
    let files = entries
        .iter()
        .map(|entry| gio_file_for_location(&entry.location))
        .collect::<Vec<_>>();
    if files.is_empty() {
        return None;
    }
    let file_list =
        gtk::gdk::ContentProvider::for_value(&gtk::gdk::FileList::from_array(&files).to_value());
    let uri_list = files
        .iter()
        .map(|file| file.uri())
        .collect::<Vec<_>>()
        .join("\r\n")
        + "\r\n";
    let uri_list = gtk::gdk::ContentProvider::for_bytes(
        "text/uri-list",
        &glib::Bytes::from_owned(uri_list.into_bytes()),
    );
    Some(gtk::gdk::ContentProvider::new_union(&[file_list, uri_list]))
}

fn copy_locations(entries: &[FileEntry]) {
    let text = entries
        .iter()
        .map(|entry| entry.location.display_path())
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(display) = gtk::gdk::Display::default() {
        display.clipboard().set_text(&text);
    }
}

fn set_files_clipboard(entries: &[FileEntry], is_cut: bool) -> bool {
    set_location_files_clipboard(
        &entries
            .iter()
            .map(|entry| entry.location.clone())
            .collect::<Vec<_>>(),
        is_cut,
    )
}

fn clipboard_has_files() -> bool {
    gtk::gdk::Display::default().is_some_and(|display| {
        let formats = display.clipboard().formats();
        formats.contains_type(gtk::gdk::FileList::static_type())
            || formats.contain_mime_type("text/uri-list")
            || formats.contain_mime_type("x-special/gnome-copied-files")
            || formats.contain_mime_type("application/x-kde4-urilist")
    })
}

fn set_location_files_clipboard(locations: &[Location], is_cut: bool) -> bool {
    let Some(content) = native_file_clipboard_content(locations, is_cut) else {
        return false;
    };
    gtk::gdk::Display::default()
        .is_some_and(|display| display.clipboard().set_content(Some(&content)).is_ok())
}

fn native_file_clipboard_content(
    locations: &[Location],
    is_cut: bool,
) -> Option<gtk::gdk::ContentProvider> {
    let uri_bytes = file_clipboard_uri_list(locations)?;
    let gnome_bytes = gnome_copied_files_bytes(locations, is_cut)?;
    let kde_bytes = kde_cut_selection_bytes(is_cut);
    Some(gtk::gdk::ContentProvider::new_union(&[
        gtk::gdk::ContentProvider::for_bytes("text/uri-list", &uri_bytes),
        gtk::gdk::ContentProvider::for_bytes("application/x-kde4-urilist", &uri_bytes),
        gtk::gdk::ContentProvider::for_bytes("x-special/gnome-copied-files", &gnome_bytes),
        gtk::gdk::ContentProvider::for_bytes("application/x-kde-cutselection", &kde_bytes),
    ]))
}

fn gnome_copied_files_bytes(locations: &[Location], is_cut: bool) -> Option<glib::Bytes> {
    if locations.is_empty() {
        return None;
    }
    let mut data = String::new();
    if is_cut {
        data.push_str("cut\n");
    } else {
        data.push_str("copy\n");
    }
    for location in locations {
        data.push_str(&gio_file_for_location(location).uri());
        data.push('\n');
    }
    Some(glib::Bytes::from_owned(data.into_bytes()))
}

fn kde_cut_selection_bytes(is_cut: bool) -> glib::Bytes {
    if is_cut {
        glib::Bytes::from_static(b"1")
    } else {
        glib::Bytes::from_static(b"0")
    }
}

async fn read_clipboard_bytes(clipboard: &gtk::gdk::Clipboard, mime_type: &str) -> Option<Vec<u8>> {
    let (stream, _) = clipboard
        .read_future(&[mime_type], glib::Priority::DEFAULT)
        .await
        .ok()?;
    let bytes = stream
        .read_bytes_future(64 * 1024, glib::Priority::DEFAULT)
        .await
        .ok()?;
    Some(bytes.to_vec())
}

fn parse_uri_list(text: &str) -> Vec<Location> {
    text.lines()
        .map(|line| line.trim_matches(|c| c == '\r' || c == '\n' || c == '\0' || c == ' '))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let file = gio::File::for_uri(line);
            file.path()
                .map(Location::local)
                .unwrap_or_else(|| Location::uri(file.uri()))
        })
        .collect()
}

fn parse_gnome_copied_files(bytes: &[u8]) -> (bool, Vec<Location>) {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return (false, Vec::new());
    };
    let mut lines = text.lines();
    let first = lines
        .next()
        .map(|s| s.trim_matches(|c| c == '\r' || c == '\n' || c == '\0' || c == ' '))
        .unwrap_or("");
    let is_cut = first.eq_ignore_ascii_case("cut");
    let mut locations = Vec::new();
    for line in lines {
        let uri = line.trim_matches(|c| c == '\r' || c == '\n' || c == '\0' || c == ' ');
        if uri.is_empty() || uri.starts_with('#') {
            continue;
        }
        let file = gio::File::for_uri(uri);
        locations.push(
            file.path()
                .map(Location::local)
                .unwrap_or_else(|| Location::uri(file.uri())),
        );
    }
    (is_cut, locations)
}

fn file_clipboard_uri_list(locations: &[Location]) -> Option<glib::Bytes> {
    if locations.is_empty() {
        return None;
    }
    let mut uri_list = String::new();
    for location in locations {
        uri_list.push_str(&gio_file_for_location(location).uri());
        uri_list.push_str("\r\n");
    }
    Some(glib::Bytes::from_owned(uri_list.into_bytes()))
}

fn should_preserve_drag_selection(clicked_selected: bool, selected_count: u64) -> bool {
    clicked_selected && selected_count > 1
}

fn paste_destination_depth(hovered: Option<usize>, pane_count: usize) -> Option<usize> {
    hovered
        .filter(|depth| *depth < pane_count)
        .or_else(|| pane_count.checked_sub(1))
}

fn new_folder_destination_depth(
    hovered: Option<usize>,
    focused: Option<usize>,
    active: Option<usize>,
    pane_count: usize,
) -> Option<usize> {
    hovered
        .filter(|depth| *depth < pane_count)
        .or_else(|| focused.filter(|depth| *depth < pane_count))
        .or_else(|| active.filter(|depth| *depth < pane_count))
        .or_else(|| pane_count.checked_sub(1))
}

fn same_locations(left: &[Location], right: &[Location]) -> bool {
    !left.is_empty()
        && left.len() == right.len()
        && left.iter().all(|location| right.contains(location))
}

fn item_context_option(icon: &str, label: &str, accelerator: &str) -> gtk::Button {
    item_context_option_with_icon(crate::assets::text_icon(icon, 15), label, accelerator)
}

fn item_context_option_labeled(
    icon: &str,
    label: &str,
    accelerator: &str,
) -> (gtk::Button, gtk::Label) {
    let button = gtk::Button::new();
    button.add_css_class("item-context-option");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let icon_img = crate::assets::text_icon(icon, 15);
    icon_img.add_css_class("item-context-icon");
    let title = gtk::Label::new(Some(label));
    title.set_xalign(0.0);
    title.set_hexpand(true);
    row.append(&icon_img);
    row.append(&title);
    if !accelerator.is_empty() {
        let shortcut = gtk::Label::new(Some(accelerator));
        shortcut.add_css_class("item-context-shortcut");
        row.append(&shortcut);
    }
    button.set_child(Some(&row));
    (button, title)
}

fn folder_is_music_path(entry: &FileEntry) -> bool {
    let Some(path) = entry.location.native_path() else {
        return false;
    };
    if let Some(music_dir) = glib::user_special_dir(glib::UserDirectory::Music)
        && path.starts_with(&music_dir)
    {
        return true;
    }
    path.components().any(|c| {
        c.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case("music")
    })
}

fn folder_contains_audio(path: &Path) -> bool {
    if let Ok(entries) = std::fs::read_dir(path) {
        for item in entries.take(512).flatten() {
            let item_path = item.path();
            if item_path.is_file()
                && crate::services::classify_by_name(item_path.as_os_str())
                    == crate::services::FormatFamily::Audio
            {
                return true;
            }
        }
    }
    false
}

fn item_context_danger_option(icon: &str, label: &str, accelerator: &str) -> gtk::Button {
    item_context_option_with_icon(crate::assets::danger_icon(icon, 15), label, accelerator)
}

fn item_context_option_with_icon(icon: gtk::Image, label: &str, accelerator: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("item-context-option");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    icon.add_css_class("item-context-icon");
    let title = gtk::Label::new(Some(label));
    title.set_xalign(0.0);
    title.set_hexpand(true);
    row.append(&icon);
    row.append(&title);
    if !accelerator.is_empty() {
        let shortcut = gtk::Label::new(Some(accelerator));
        shortcut.add_css_class("item-context-shortcut");
        row.append(&shortcut);
    }
    button.set_child(Some(&row));
    button
}

pub(super) fn column_sort_menu(browser: &Rc<Browser>, depth: usize) -> gtk::MenuButton {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 2);
    content.add_css_class("column-menu");
    let heading = gtk::Label::new(Some("SORT BY"));
    heading.set_xalign(0.0);
    heading.add_css_class("menu-heading");
    content.append(&heading);

    let preferences = browser.column_preferences(depth).unwrap_or_default();
    let selected_checks: Rc<RefCell<Vec<(SortKey, gtk::Image)>>> =
        Rc::new(RefCell::new(Vec::new()));
    for (label, key) in [
        ("Name", SortKey::Name),
        ("Size", SortKey::Size),
        ("Modified", SortKey::Modified),
        ("Type", SortKey::Type),
        ("Album track", SortKey::Track),
    ] {
        let (option, check) = column_menu_option(label, preferences.sort_key == key);
        if key == SortKey::Track {
            option.set_tooltip_text(Some(
                "Disc then track metadata; numbered filenames when tags are missing",
            ));
        }
        selected_checks.borrow_mut().push((key, check));
        let checks = selected_checks.clone();
        let weak_browser = Rc::downgrade(browser);
        option.connect_clicked(move |_| {
            for (check_key, check) in checks.borrow().iter() {
                check.set_visible(*check_key == key);
            }
            if let Some(browser) = weak_browser.upgrade() {
                browser.set_sort_key(depth, key);
            }
        });
        content.append(&option);
    }

    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let (folders_first, folders_check) =
        column_menu_option("Folders first", preferences.folders_first);
    let folders_enabled = Rc::new(Cell::new(preferences.folders_first));
    let weak_browser = Rc::downgrade(browser);
    let folders_enabled_for_click = folders_enabled.clone();
    let folders_check_for_click = folders_check.clone();
    folders_first.connect_clicked(move |_| {
        let enabled = !folders_enabled_for_click.get();
        folders_enabled_for_click.set(enabled);
        folders_check_for_click.set_visible(enabled);
        if let Some(browser) = weak_browser.upgrade() {
            browser.set_folders_first(depth, enabled);
        }
    });
    content.append(&folders_first);

    let popover = gtk::Popover::builder()
        .child(&content)
        .has_arrow(false)
        .halign(gtk::Align::End)
        .position(gtk::PositionType::Bottom)
        .build();
    popover.add_css_class("column-popover");
    let weak_browser = Rc::downgrade(browser);
    let checks = selected_checks.clone();
    let folders_enabled_for_map = folders_enabled.clone();
    let folders_check_for_map = folders_check.clone();
    popover.connect_map(move |_| {
        let Some(preferences) = weak_browser
            .upgrade()
            .and_then(|browser| browser.column_preferences(depth))
        else {
            return;
        };
        for (key, check) in checks.borrow().iter() {
            check.set_visible(*key == preferences.sort_key);
        }
        folders_enabled_for_map.set(preferences.folders_first);
        folders_check_for_map.set_visible(preferences.folders_first);
    });
    let button = gtk::MenuButton::builder()
        .tooltip_text("Choose sort field")
        .popover(&popover)
        .build();
    button.set_child(Some(&crate::assets::text_icon(
        crate::assets::icons::SETTINGS_2,
        16,
    )));
    button.add_css_class("column-header-action");
    button
}

pub(super) fn column_sort_direction_toggle(
    browser: &Rc<Browser>,
    depth: usize,
) -> gtk::ToggleButton {
    let direction = browser
        .column_preferences(depth)
        .unwrap_or_default()
        .sort_direction;
    let button = gtk::ToggleButton::new();
    let icon = crate::assets::text_icon(crate::assets::icons::ARROW_UP_NARROW_WIDE, 16);
    button.set_child(Some(&icon));
    button.add_css_class("column-header-action");
    sync_sort_direction_toggle(&button, &icon, direction);
    button.set_widget_name("hermes-sort-direction");

    let weak_browser = Rc::downgrade(browser);
    let icon_for_map = icon.clone();
    button.connect_map(move |button| {
        if let Some(direction) = weak_browser
            .upgrade()
            .and_then(|browser| browser.column_preferences(depth))
            .map(|preferences| preferences.sort_direction)
        {
            sync_sort_direction_toggle(button, &icon_for_map, direction);
        }
    });
    let weak_browser = Rc::downgrade(browser);
    button.connect_clicked(move |button| {
        let Some(browser) = weak_browser.upgrade() else {
            return;
        };
        let direction = match browser
            .column_preferences(depth)
            .unwrap_or_default()
            .sort_direction
        {
            SortDirection::Ascending => SortDirection::Descending,
            SortDirection::Descending => SortDirection::Ascending,
        };
        sync_sort_direction_toggle(button, &icon, direction);
        browser.set_sort_direction(depth, direction);
    });
    button
}

pub(super) fn sync_sort_direction_header(
    root: &impl IsA<gtk::Widget>,
    browser: &Browser,
    depth: usize,
) {
    let Some(preferences) = browser.column_preferences(depth) else {
        return;
    };
    let mut widgets = std::collections::VecDeque::from([root.as_ref().clone()]);
    for _ in 0..64 {
        let Some(widget) = widgets.pop_front() else {
            break;
        };
        if widget.widget_name() == "hermes-sort-direction" {
            if let Some(button) = widget.downcast_ref::<gtk::ToggleButton>()
                && let Some(icon) = button.child().and_downcast::<gtk::Image>()
            {
                sync_sort_direction_toggle(button, &icon, preferences.sort_direction);
            }
            break;
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            child = current.next_sibling();
            widgets.push_back(current);
            if widgets.len() >= 64 {
                break;
            }
        }
    }
}

fn sync_sort_direction_toggle(
    button: &gtk::ToggleButton,
    icon: &gtk::Image,
    direction: SortDirection,
) {
    let descending = direction == SortDirection::Descending;
    button.set_active(descending);
    crate::assets::set_text_icon(
        icon,
        if descending {
            crate::assets::icons::ARROW_DOWN_WIDE_NARROW
        } else {
            crate::assets::icons::ARROW_UP_NARROW_WIDE
        },
    );
    button.set_tooltip_text(Some(if descending {
        "Descending — click to reverse"
    } else {
        "Ascending — click to reverse"
    }));
}

fn column_menu_option(label: &str, selected: bool) -> (gtk::Button, gtk::Image) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let check = crate::assets::primary_icon(crate::assets::icons::CHECK, 16);
    check.set_visible(selected);
    let label = gtk::Label::new(Some(label));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    row.append(&label);
    row.append(&check);
    let option = gtk::Button::builder().child(&row).build();
    option.add_css_class("column-menu-option");
    option.set_has_frame(false);
    (option, check)
}

fn file_row_target(mut target: gtk::Widget) -> Option<gtk::Box> {
    loop {
        if target.has_css_class("file-row") {
            return target.downcast::<gtk::Box>().ok();
        }
        if target.is::<gtk::ListView>() {
            return None;
        }
        target = target.parent()?;
    }
}

fn is_file_row_target(target: gtk::Widget) -> bool {
    file_row_target(target).is_some()
}

fn is_breadcrumb_target(mut target: gtk::Widget) -> bool {
    loop {
        if target.is::<gtk::Button>()
            || target.has_css_class("breadcrumb")
            || target.has_css_class("breadcrumb-separator")
            || target.has_css_class("current-breadcrumb")
        {
            return true;
        }
        let Some(parent) = target.parent() else {
            return false;
        };
        if parent.has_css_class("breadcrumbs") {
            return false;
        }
        target = parent;
    }
}

fn set_active_path_style(row: &gtk::Box, active: bool) {
    if active {
        row.add_css_class("active-path");
    } else {
        row.remove_css_class("active-path");
    }
}

fn set_cut_path_style(row: &gtk::Box, cut: bool) {
    if cut {
        row.add_css_class("cut");
    } else {
        row.remove_css_class("cut");
    }
}

pub(super) fn update_basename_validation(field: &gtk::Entry) -> bool {
    match validate_basename(field.text().as_str()) {
        Ok(()) => {
            field.remove_css_class("error");
            field.set_tooltip_text(None);
            true
        }
        Err(message) => {
            field.add_css_class("error");
            field.set_tooltip_text(Some(message));
            false
        }
    }
}

pub(super) fn rename_stem_end(name: &str) -> i32 {
    let end = name
        .rfind('.')
        .filter(|position| *position > 0)
        .unwrap_or(name.len());
    name[..end].chars().count().min(i32::MAX as usize) as i32
}

pub(super) mod entry_row {
    use std::cell::{Cell, RefCell};

    use gtk::glib::{self, subclass::prelude::*};

    use crate::model::{EntryKind, FileEntry};

    #[derive(Default)]
    pub struct EntryRowObjectPrivate {
        display_name: RefCell<String>,
        lower_name: RefCell<String>,
        kind: Cell<u8>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for EntryRowObjectPrivate {
        const NAME: &'static str = "HermesEntryRowObject";
        type Type = EntryRowObject;
    }

    impl ObjectImpl for EntryRowObjectPrivate {}

    glib::wrapper! {
        pub struct EntryRowObject(ObjectSubclass<EntryRowObjectPrivate>);
    }

    impl EntryRowObject {
        pub fn from_entry(entry: &FileEntry) -> Self {
            let obj: Self = glib::Object::new();
            let imp = obj.imp();
            let name = entry.display_name.clone();
            imp.lower_name.replace(name.to_lowercase());
            imp.display_name.replace(name);
            imp.kind.set(match entry.kind {
                EntryKind::Directory => 0,
                EntryKind::DirectorySymbolicLink => 1,
                EntryKind::File => 2,
                EntryKind::FileSymbolicLink => 3,
                EntryKind::SymbolicLink => 4,
                EntryKind::Other => 5,
            });
            obj
        }

        pub fn display_name(&self) -> std::cell::Ref<'_, String> {
            self.imp().display_name.borrow()
        }

        pub fn matches_query(&self, lower_query: &str) -> bool {
            lower_query.is_empty() || self.imp().lower_name.borrow().contains(lower_query)
        }

        pub fn is_directory(&self) -> bool {
            matches!(self.imp().kind.get(), 0 | 1)
        }

        pub fn placeholder() -> Self {
            glib::Object::new()
        }
    }
}

pub(super) fn tag_dots_container(class: &str) -> gtk::Box {
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    box_.add_css_class(class);
    box_.set_halign(gtk::Align::Center);
    box_.set_valign(gtk::Align::Center);
    box_.set_visible(false);
    box_
}

pub(super) fn run_after_tag_revision(previous: u64, callback: impl Fn() + 'static) {
    let attempts = Cell::new(0_u8);
    glib::timeout_add_local(Duration::from_millis(16), move || {
        let store = crate::services::tags::Store::shared();
        let next = attempts.get().saturating_add(1);
        attempts.set(next);
        if store.snapshot().revision != previous {
            callback();
            return glib::ControlFlow::Break;
        }
        if next >= 25 {
            return glib::ControlFlow::Break;
        }
        glib::ControlFlow::Continue
    });
}

pub(super) fn update_tag_dots(container: &gtk::Box, path: Option<&Path>) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
    let Some(path) = path else {
        container.set_visible(false);
        return;
    };
    let tags = crate::services::tags::Store::shared().get(path);
    if tags.is_empty() {
        container.set_visible(false);
        return;
    }
    for color in tags {
        let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        dot.add_css_class("tag-dot-pill");
        dot.add_css_class(color.css_class());
        dot.set_tooltip_text(Some(color.label()));
        container.append(&dot);
    }
    container.set_visible(true);
}

fn safe_menu_anchor(parent: &gtk::Widget) -> gtk::gdk::Rectangle {
    let width = parent.width().max(1);
    let height = parent.height().max(1);
    let x = (width / 4).clamp(16, (width - 16).max(16)).min(width - 1);
    let y = (height / 8).clamp(24, 96).min((height - 24).max(1));
    gtk::gdk::Rectangle::new(x, y, 1, 1)
}

pub(super) fn entry_type_label(entry: &FileEntry) -> &'static str {
    use crate::model::EntryKind;
    match entry.kind {
        EntryKind::Directory => "Folder",
        EntryKind::DirectorySymbolicLink => "Folder link",
        EntryKind::FileSymbolicLink => "File link",
        EntryKind::SymbolicLink => "Broken link",
        EntryKind::Other => "Other",
        EntryKind::File => friendly_file_type_for_name(&entry.display_name),
    }
}

pub(super) fn friendly_file_type_for_name(name: &str) -> &'static str {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return "File";
    };
    match ext.to_ascii_lowercase().as_str() {
        "png" => "PNG image",
        "jpg" | "jpeg" => "JPEG image",
        "webp" => "WebP image",
        "gif" => "GIF image",
        "svg" => "SVG image",
        "bmp" => "BMP image",
        "ico" => "Icon",
        "heic" | "heif" => "HEIF image",
        "avif" => "AVIF image",
        "tif" | "tiff" => "TIFF image",
        "jxl" => "JPEG XL image",
        "rs" => "Rust source",
        "py" => "Python script",
        "js" | "mjs" | "cjs" => "JavaScript",
        "ts" | "mts" | "cts" => "TypeScript",
        "tsx" => "TypeScript JSX",
        "jsx" => "JavaScript JSX",
        "c" => "C source",
        "h" => "C header",
        "cpp" | "cc" | "cxx" => "C++ source",
        "hpp" | "hh" => "C++ header",
        "go" => "Go source",
        "java" => "Java source",
        "rb" => "Ruby script",
        "sh" | "bash" | "zsh" | "fish" => "Shell script",
        "lua" => "Lua script",
        "sql" => "SQL script",
        "css" | "scss" | "sass" => "Stylesheet",
        "html" | "htm" => "HTML document",
        "xml" => "XML document",
        "toml" => "TOML config",
        "yaml" | "yml" => "YAML config",
        "ini" | "conf" | "cfg" => "Config file",
        "json" | "jsonc" | "geojson" => "JSON data",
        "csv" => "CSV table",
        "tsv" => "TSV table",
        "xlsx" | "xls" | "ods" => "Spreadsheet",
        "parquet" => "Parquet data",
        "md" | "markdown" => "Markdown",
        "txt" | "log" => "Plain text",
        "pdf" => "PDF document",
        "doc" | "docx" | "odt" => "Document",
        "ppt" | "pptx" | "odp" => "Presentation",
        "rtf" => "Rich text",
        "mp3" => "MP3 audio",
        "flac" => "FLAC audio",
        "wav" => "WAV audio",
        "ogg" => "Ogg audio",
        "opus" => "Opus audio",
        "m4a" => "M4A audio",
        "aac" => "AAC audio",
        "aiff" => "AIFF audio",
        "alac" => "ALAC audio",
        "mp4" | "m4v" => "MP4 video",
        "mkv" => "MKV video",
        "webm" => "WebM video",
        "mov" => "MOV video",
        "avi" => "AVI video",
        "zip" => "ZIP archive",
        "tar" => "TAR archive",
        "gz" | "tgz" => "Gzip archive",
        "bz2" | "tbz2" => "Bzip2 archive",
        "xz" | "txz" => "XZ archive",
        "zst" => "Zstd archive",
        "7z" => "7z archive",
        "rar" => "RAR archive",
        "obj" | "stl" | "glb" | "gltf" | "ply" | "fbx" => "3D model",
        "ttf" | "otf" | "woff" | "woff2" => "Font",
        "iso" => "Disk image",
        "appimage" => "AppImage",
        "deb" | "rpm" => "Package",
        _ => "File",
    }
}

pub(super) fn entry_icon(entry: &FileEntry) -> &'static str {
    if entry.is_broken_symbolic_link() {
        return crate::assets::icons::X;
    }
    if entry.is_directory() {
        return crate::assets::icons::FOLDER;
    }
    icon_for_name(&entry.display_name)
}

pub(crate) fn icon_for_name(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_deref() {
        Some("sh" | "bash" | "zsh" | "fish") => crate::assets::icons::TERMINAL,
        Some("desktop") => crate::assets::icons::EXTERNAL_LINK,
        Some(
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "avif" | "heic" | "heif"
            | "tif" | "tiff" | "3fr" | "arw" | "cr2" | "cr3" | "dcr" | "dng" | "erf" | "kdc"
            | "mef" | "mos" | "mrw" | "nef" | "nrw" | "orf" | "pef" | "raf" | "raw" | "rw2" | "rwl"
            | "sr2" | "srf" | "srw" | "x3f",
        ) => crate::assets::icons::PICTURES,
        Some("mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v") => crate::assets::icons::VIDEOS,
        Some("flac") => crate::assets::icons::MUSIC,
        Some("zip" | "tar" | "gz" | "bz2" | "xz" | "7z" | "rar" | "zst") => {
            crate::assets::icons::FILE_ARCHIVE
        }
        Some(
            "rs" | "c" | "h" | "cpp" | "go" | "py" | "rb" | "java" | "js" | "jsx" | "ts" | "tsx"
            | "lua" | "php" | "html" | "css" | "scss" | "json",
        ) => crate::assets::icons::FILE_CODE,
        _ => crate::assets::icons::DOCUMENTS,
    }
}

fn cancel_source(source: &RefCell<Option<glib::SourceId>>) {
    if let Some(source) = source.take() {
        source.remove();
    }
}

fn animate_column_entry(shell: &gtk::Box, column: &gtk::Box, generation: &Rc<Cell<u64>>) {
    let animation_id = generation.get().saturating_add(1);
    generation.set(animation_id);
    if !animations_enabled() || !shell.is_mapped() {
        column.set_opacity(1.0);
        column.set_margin_start(0);
        return;
    }

    column.set_opacity(0.0);
    column.set_margin_start(COLUMN_OFFSET);
    let started = Instant::now();
    let shell = shell.clone();
    let column = column.downgrade();
    let generation = generation.clone();
    let _tick = shell.add_tick_callback(move |_, _| {
        let Some(column) = column.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if generation.get() != animation_id {
            return glib::ControlFlow::Break;
        }
        let progress =
            (started.elapsed().as_secs_f64() / COLUMN_TRANSITION.as_secs_f64()).clamp(0.0, 1.0);
        let eased = emphasized_deceleration(progress);
        column.set_opacity(eased);
        column.set_margin_start((f64::from(COLUMN_OFFSET) * (1.0 - eased)).round() as i32);
        if progress >= 1.0 {
            column.set_opacity(1.0);
            column.set_margin_start(0);
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

fn single_pane_preview_reservation(width: i32) -> i32 {
    width.max(0) / 2
}

fn resized_column_width(initial_width: i32, horizontal_offset: f64) -> i32 {
    (f64::from(initial_width) + horizontal_offset)
        .round()
        .max(f64::from(COLUMN_WIDTH)) as i32
}

fn horizontal_reveal_target(
    current: f64,
    page_size: f64,
    lower: f64,
    upper: f64,
    item_left: f64,
    item_right: f64,
) -> f64 {
    let viewport_right = current + page_size;
    let target = if item_right > viewport_right {
        item_right - page_size
    } else if item_left < current {
        item_left
    } else {
        current
    };
    target.clamp(lower, (upper - page_size).max(lower))
}

fn animate_horizontal_scroll(
    scroller: &gtk::ScrolledWindow,
    adjustment: &gtk::Adjustment,
    target: f64,
    generation: &Rc<Cell<u64>>,
    animation_id: u64,
) {
    let start = adjustment.value();
    if !animations_enabled() || (target - start).abs() < 0.5 {
        adjustment.set_value(target);
        return;
    }

    let started = Instant::now();
    let adjustment = adjustment.clone();
    let generation = generation.clone();
    let _tick = scroller.add_tick_callback(move |_, _| {
        if generation.get() != animation_id {
            return glib::ControlFlow::Break;
        }
        let progress =
            (started.elapsed().as_secs_f64() / COLUMN_TRANSITION.as_secs_f64()).clamp(0.0, 1.0);
        let eased = emphasized_deceleration(progress);
        adjustment.set_value(start + (target - start) * eased);
        if progress >= 1.0 {
            adjustment.set_value(target);
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

fn item_count_label(count: usize) -> String {
    if count == 1 {
        "1 item".to_owned()
    } else {
        format!("{count} items")
    }
}

fn entry_kind_summary(entries: &[FileEntry]) -> String {
    let directories = entries.iter().filter(|entry| entry.is_directory()).count();
    let files = entries.len().saturating_sub(directories);
    match (files, directories) {
        (1, 0) => "1 file".to_owned(),
        (files, 0) => format!("{files} files"),
        (0, 1) => "1 folder".to_owned(),
        (0, directories) => format!("{directories} folders"),
        _ => item_count_label(entries.len()),
    }
}

fn modal_layer(content: &impl IsA<gtk::Widget>) -> gtk::Box {
    let layer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    layer.add_css_class("app-modal-layer");
    layer.add_css_class("modal-backdrop");
    layer.set_halign(gtk::Align::Fill);
    layer.set_valign(gtk::Align::Fill);
    layer.set_hexpand(true);
    layer.set_vexpand(true);
    layer.set_focusable(true);
    let top = gtk::Box::new(gtk::Orientation::Vertical, 0);
    top.set_vexpand(true);
    let bottom = gtk::Box::new(gtk::Orientation::Vertical, 0);
    bottom.set_vexpand(true);
    layer.append(&top);
    layer.append(content);
    layer.append(&bottom);
    layer
}

fn dismiss_modal_layer(layer: &gtk::Box, overlay: &gtk::Overlay, root: Option<&BlurBin>) {
    overlay.remove_overlay(layer);
    if let Some(root) = root {
        root.set_blurred(false);
    }
}

fn gio_file_for_location(location: &Location) -> gio::File {
    location
        .native_path()
        .map(gio::File::for_path)
        .unwrap_or_else(|| gio::File::for_uri(location.uri_value().unwrap_or_default()))
}

fn is_trash_root(location: &Location) -> bool {
    location.uri_value() == Some("trash:///")
}

fn is_trash_location(location: &Location) -> bool {
    location
        .uri_value()
        .is_some_and(|uri| uri.starts_with("trash:"))
}

fn compact_display_path(location: &Location) -> String {
    location
        .native_path()
        .map(compact_native_path)
        .unwrap_or_else(|| location.display_path())
}

fn compact_native_path(path: &Path) -> String {
    let home = glib::home_dir();
    if path == home {
        return "~".to_owned();
    }
    path.strip_prefix(&home)
        .ok()
        .map(|suffix| format!("~/{}", suffix.to_string_lossy()))
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn properties_row(parent: &gtk::Box, label: &str, value: &str) -> gtk::Label {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    row.add_css_class("properties-row");
    let label = gtk::Label::new(Some(label));
    label.add_css_class("properties-row-label");
    label.set_xalign(0.0);
    let value = gtk::Label::new(Some(value));
    value.add_css_class("properties-row-value");
    value.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    value.set_hexpand(true);
    value.set_xalign(0.0);
    row.append(&label);
    row.append(&value);
    parent.append(&row);
    value
}

type PermissionRow = (gtk::Label, [gtk::Label; 3]);

fn permission_row(parent: &gtk::Box, label: &str) -> PermissionRow {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.add_css_class("properties-permission-row");
    let title = gtk::Label::new(Some(label));
    title.add_css_class("properties-permission-title");
    title.set_xalign(0.0);
    let identity = gtk::Label::new(Some("—"));
    identity.add_css_class("properties-permission-identity");
    identity.set_xalign(0.0);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    let read = gtk::Label::new(Some("—"));
    let write = gtk::Label::new(Some("—"));
    let execute = gtk::Label::new(Some("—"));
    for permission in [&read, &write, &execute] {
        permission.add_css_class("properties-permission-bit");
        permission.set_width_chars(2);
    }
    row.append(&title);
    row.append(&identity);
    row.append(&spacer);
    row.append(&read);
    row.append(&write);
    row.append(&execute);
    parent.append(&row);
    (identity, [read, write, execute])
}

fn set_permission_row(row: &PermissionRow, mode: u32, shift: u32) {
    let value = (mode >> shift) & 0o7;
    row.1[0].set_text(if value & 0o4 != 0 { "r" } else { "—" });
    row.1[1].set_text(if value & 0o2 != 0 { "w" } else { "—" });
    row.1[2].set_text(if value & 0o1 != 0 { "x" } else { "—" });
    for (index, permission) in row.1.iter().enumerate() {
        let enabled = value & [0o4, 0o2, 0o1][index] != 0;
        if enabled {
            permission.add_css_class("enabled");
        } else {
            permission.remove_css_class("enabled");
        }
    }
}

fn format_permissions(mode: u32) -> String {
    let kind = if mode & 0o170000 == 0o040000 {
        'd'
    } else {
        '-'
    };
    let mut symbolic = String::with_capacity(10);
    symbolic.push(kind);
    for (mask, character) in [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ] {
        symbolic.push(if mode & mask != 0 { character } else { '-' });
    }
    format!("{symbolic}  {:03o}", mode & 0o777)
}

fn properties_action(icon: &str, label: &str) -> gtk::Button {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    content.append(&crate::assets::primary_icon(icon, 14));
    content.append(&gtk::Label::new(Some(label)));
    let button = gtk::Button::builder().child(&content).build();
    button.add_css_class("properties-action");
    button
}

const TERMINAL_CANDIDATES: &[&str] = &[
    "ghostty",
    "kitty",
    "alacritty",
    "foot",
    "wezterm",
    "gnome-terminal",
    "konsole",
    "xfce4-terminal",
    "tilix",
    "xterm",
];

fn is_executable_in_path(name: &str) -> bool {
    if name.contains('/') {
        return Path::new(name).is_file();
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return true;
            }
        }
    }
    false
}

pub(crate) fn preferred_terminal() -> Option<String> {
    if let Ok(term) = std::env::var("TERMINAL") {
        let trimmed = term.trim();
        if !trimmed.is_empty() && is_executable_in_path(trimmed) {
            return Some(trimmed.to_string());
        }
    }
    if is_executable_in_path("xdg-terminal-exec") {
        return Some("xdg-terminal-exec".to_string());
    }
    for candidate in TERMINAL_CANDIDATES {
        if is_executable_in_path(candidate) {
            return Some((*candidate).to_string());
        }
    }
    None
}

pub(crate) fn open_terminal_at(path: &Path) -> bool {
    let working_dir = if path.is_file() {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    if !working_dir.exists() {
        return false;
    }
    let Some(term) = preferred_terminal() else {
        tracing::warn!(path = %working_dir.display(), "no supported terminal emulator found");
        return false;
    };
    let mut cmd = std::process::Command::new(&term);
    cmd.current_dir(working_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match cmd.spawn() {
        Ok(_) => {
            tracing::info!(path = %working_dir.display(), terminal = %term, "launched terminal");
            true
        }
        Err(err) => {
            tracing::warn!(%err, terminal = %term, "failed to spawn terminal");
            false
        }
    }
}

pub(super) fn open_location(location: &Location, parent: &impl IsA<gtk::Widget>) {
    if let Some(path) = location.native_path()
        && path.extension().and_then(std::ffi::OsStr::to_str) == Some("desktop")
    {
        let app = match crate::platform::desktop_file::application(path) {
            Ok(app) => app,
            Err(error) => {
                show_error_dialog(parent, error.title, error.detail);
                return;
            }
        };
        let folder = path.parent().map(|p| p.to_path_buf());
        let previous = match (folder, std::env::current_dir()) {
            (Some(folder), Ok(previous)) if std::env::set_current_dir(&folder).is_ok() => {
                Some(previous)
            }
            _ => None,
        };
        let result = app.launch(&[], None::<&gio::AppLaunchContext>);
        if let Some(previous) = previous
            && let Err(error) = std::env::set_current_dir(&previous)
        {
            tracing::warn!(%error, "unable to return from the launched program's folder");
        }
        if let Err(error) = result {
            show_error_dialog(parent, "Unable to launch application", &error.to_string());
        }
        return;
    }
    let file = gio_file_for_location(location);
    let uri = file.uri();
    let folder = location
        .native_path()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()));
    let previous = match (folder, std::env::current_dir()) {
        (Some(folder), Ok(previous)) if std::env::set_current_dir(&folder).is_ok() => {
            Some(previous)
        }
        _ => None,
    };
    let result = gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>);
    if let Some(previous) = previous
        && let Err(error) = std::env::set_current_dir(&previous)
    {
        tracing::warn!(%error, "unable to return from the launched program's folder");
    }
    if let Err(error) = result {
        tracing::warn!(location = %location.display_path(), error = %error, "unable to open file");
        show_error_dialog(parent, "Unable to open file", &error.to_string());
    }
}

fn show_error_dialog(parent: &impl IsA<gtk::Widget>, message: &str, detail: &str) {
    let Some(window_overlay) = parent
        .root()
        .and_downcast::<gtk::Window>()
        .and_then(|window| window.child())
        .and_downcast::<gtk::Overlay>()
    else {
        return;
    };
    let blurred_root = window_overlay.child().and_downcast::<BlurBin>();
    if let Some(root) = blurred_root.as_ref() {
        root.set_blurred(true);
    }

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.add_css_class("delete-confirmation");
    content.add_css_class("delete-confirmation-content");
    content.set_halign(gtk::Align::Center);
    content.set_valign(gtk::Align::Center);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    header.add_css_class("delete-confirmation-header");
    let symbol = gtk::CenterBox::new();
    symbol.add_css_class("delete-confirmation-symbol");
    symbol.set_size_request(40, 40);
    symbol.set_center_widget(Some(&crate::assets::danger_icon(
        crate::assets::icons::X,
        20,
    )));
    let heading = gtk::Box::new(gtk::Orientation::Vertical, 1);
    heading.set_hexpand(true);
    let title = gtk::Label::new(Some(message));
    title.add_css_class("delete-confirmation-title");
    title.set_xalign(0.0);
    let subtitle = gtk::Label::new(Some(if message == "Completed with errors" {
        "Some items could not be processed"
    } else {
        "The operation could not be completed"
    }));
    subtitle.add_css_class("delete-confirmation-subtitle");
    subtitle.set_xalign(0.0);
    heading.append(&title);
    heading.append(&subtitle);
    let close_icon = gtk::Button::new();
    close_icon.add_css_class("delete-confirmation-close");
    close_icon.set_tooltip_text(Some("Close"));
    close_icon.set_child(Some(&crate::assets::primary_icon(
        crate::assets::icons::X,
        16,
    )));
    header.append(&symbol);
    header.append(&heading);
    header.append(&close_icon);
    content.append(&header);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
    body.add_css_class("delete-confirmation-body");
    let explanation = gtk::Label::new(Some(detail));
    explanation.add_css_class("delete-confirmation-explanation");
    explanation.set_max_width_chars(64);
    explanation.set_wrap(true);
    explanation.set_xalign(0.0);
    explanation.set_selectable(true);
    body.append(&explanation);
    content.append(&body);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.add_css_class("delete-confirmation-actions");
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    let close = gtk::Button::with_label("Close");
    close.add_css_class("delete-confirmation-cancel");
    actions.append(&spacer);
    actions.append(&close);
    content.append(&actions);

    let layer = modal_layer(&content);
    window_overlay.add_overlay(&layer);
    let close_layer = layer.clone();
    let close_overlay = window_overlay.clone();
    let close_root = blurred_root.clone();
    let dismiss = move || {
        dismiss_modal_layer(&close_layer, &close_overlay, close_root.as_ref());
    };
    let dismiss = Rc::new(dismiss);
    let clicked_dismiss = dismiss.clone();
    close.connect_clicked(move |_| clicked_dismiss());
    let icon_dismiss = dismiss.clone();
    close_icon.connect_clicked(move |_| icon_dismiss());
    let escape = gtk::EventControllerKey::new();
    escape.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            dismiss();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    layer.add_controller(escape);
    close.grab_focus();
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod clipboard_tests;

#[cfg(test)]
mod layout_tests;

#[cfg(test)]
mod formatting_tests;

#[cfg(test)]
mod transition_tests;

#[cfg(test)]
mod grid_tile_tests;

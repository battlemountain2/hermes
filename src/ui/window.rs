// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    cell::{Cell, RefCell},
    env,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use gtk::{gio, glib, prelude::*};

use crate::{
    adapters::{LocalOperationProvider, LocalPreviewProvider, LocalTrailStore, RoutedFileSource},
    app::{Browser, BrowserEvent, Trails},
    model::{
        Location, SortDirection, SortKey, Trail, TrailBrowserDensity, TrailBrowserMode,
        TrailViewState,
    },
};

use super::{
    blur::BlurBin,
    browser::{BrowserView, PeekBehavior},
    browser_modes::{BrowserDensity, BrowserMode},
    matcha_quick_look::{self, matcha_session},
    motion::{animations_enabled, emphasized_deceleration},
    preview::PreviewDrawer,
    search::SearchDialog,
    theme::ThemeManager,
    trails::TabBar,
};

const SIDEBAR_WIDTH: i32 = 220;
const MIN_SIDEBAR_WIDTH: i32 = 176;
const SIDEBAR_TRANSITION: Duration = Duration::from_millis(300);

mod reveal;
mod saved_searches;
mod startup;

pub fn present(application: &gtk::Application) {
    present_location(application, None);
}

pub fn present_location(application: &gtk::Application, location: Option<PathBuf>) {
    present_target(application, location.map(Location::local), None);
}

pub(crate) fn present_reveal(
    application: &gtk::Application,
    request: crate::file_manager::Request,
) {
    present_target(application, Some(request.directory.clone()), Some(request));
}

fn present_target(
    application: &gtk::Application,
    location: Option<Location>,
    reveal: Option<crate::file_manager::Request>,
) {
    crate::assets::register_icon_theme();
    let theme_manager = super::theme::ThemeManager::shared();
    let trail_store = Rc::new(LocalTrailStore::xdg());
    let trails = Trails::load(trail_store.clone()).unwrap_or_else(|error| {
        tracing::warn!(%error, "unable to load saved Trails");
        Trails::empty(trail_store.clone())
    });
    let home = Location::local(home_directory());
    let fresh_view = startup::fresh_view(
        trail_browser_mode(theme_manager.browser_mode()),
        trail_browser_density(theme_manager.browser_density()),
        theme_manager.show_hidden_default(),
    );
    let mut startup = startup::select(
        &trails,
        location,
        &theme_manager.startup_location(),
        &home,
        &fresh_view,
    );
    if reveal.as_ref().is_some_and(reveal::includes_hidden) {
        startup.trail.view.preferences.show_hidden = true;
    }
    let startup_restore = Rc::new(RefCell::new(startup::Restore::new(&startup.trail)));
    let applying_startup = Rc::new(Cell::new(false));
    load_styles();

    let window = gtk::ApplicationWindow::builder()
        .application(application)
        .title(crate::identity::NAME)
        .icon_name(crate::identity::ICON_NAME)
        .default_width(1200)
        .default_height(760)
        .build();

    let browser = BrowserView::new(Rc::new(RoutedFileSource::new()), PeekBehavior::default());
    let initial_view = startup.trail.view.clone();
    browser.set_view_mode(browser_mode(initial_view.browser_mode));
    browser.set_density(browser_density(initial_view.density));
    browser.set_operation_provider(Rc::new(LocalOperationProvider));
    let controller = browser.browser();
    controller.set_preferences(initial_view.preferences);
    let preview = PreviewDrawer::new(Rc::new(LocalPreviewProvider));
    preview.set_image_context_menu_handler(browser.image_context_menu_handler());
    let music_player = super::music::MusicPlayer::for_application(application);
    install_audio_playback_coordination(&window, &preview, music_player.controller());
    let activated_music = music_player.clone();
    let activated_music_preview = preview.clone();
    browser.set_open_handler(Rc::new(move |location| {
        let Some(path) = location.native_path() else {
            return false;
        };
        if crate::services::classify_by_name(path.as_os_str())
            != crate::services::FormatFamily::Audio
        {
            return false;
        }
        activated_music_preview.close();
        activated_music.play_folder(path.to_owned());
        true
    }));
    let browser_right = BrowserView::new(Rc::new(RoutedFileSource::new()), PeekBehavior::default());
    browser_right.set_view_mode(browser_mode(initial_view.browser_mode));
    browser_right.set_density(browser_density(initial_view.density));
    browser_right.set_operation_provider(Rc::new(LocalOperationProvider));
    let controller_right = browser_right.browser();
    controller_right.set_preferences(initial_view.preferences);
    let activated_music_right = music_player.clone();
    let activated_music_preview_right = preview.clone();
    browser_right.set_open_handler(Rc::new(move |location| {
        let Some(path) = location.native_path() else {
            return false;
        };
        if crate::services::classify_by_name(path.as_os_str())
            != crate::services::FormatFamily::Audio
        {
            return false;
        }
        activated_music_preview_right.close();
        activated_music_right.play_folder(path.to_owned());
        true
    }));
    let split_view = super::split_view::SplitView::new(browser.clone(), browser_right.clone());
    let quick_look = super::quick_look::QuickLookModal::new();
    let split_for_ql_next = split_view.clone();
    let split_for_ql_prev = split_view.clone();
    quick_look.set_navigation_handlers(
        move || {
            let active = split_for_ql_next.active_browser().browser();
            active.move_selection(1);
            active.focused_entry()
        },
        move || {
            let active = split_for_ql_prev.active_browser().browser();
            active.move_selection(-1);
            active.focused_entry()
        },
    );
    let preview_for_selection = preview.clone();
    let quick_look_for_selection = quick_look.clone();
    let weak_controller = Rc::downgrade(&controller);
    let observed_trails = trails.clone();
    let observed_startup = startup_restore.clone();
    let observed_applying_startup = applying_startup.clone();
    controller.observe(move |event| match event {
        BrowserEvent::ColumnAdded { .. }
        | BrowserEvent::ColumnsTruncated { .. }
        | BrowserEvent::TabRestored { .. } => {
            let Some(browser) = weak_controller.upgrade() else {
                return;
            };
            let Some(active_location) = browser.active_location() else {
                return;
            };
            if observed_applying_startup.get()
                || observed_startup
                    .borrow_mut()
                    .preserves(observed_trails.active_id().as_ref(), Some(&active_location))
            {
                return;
            }
            if let Err(error) = observed_trails.update_active_location(active_location) {
                tracing::warn!(%error, "unable to save active Trail");
            }
        }
        BrowserEvent::PreviewRequested { entry } => {
            preview_for_selection.show(entry.clone());
            if quick_look_for_selection.is_open() {
                quick_look_for_selection.update_entry(entry);
            }
        }
        BrowserEvent::FocusChanged {
            depth,
            position: Some(position),
        } => {
            if let Some(entry) = weak_controller
                .upgrade()
                .and_then(|browser| browser.entry_at(depth, position))
            {
                if preview_for_selection.is_open() {
                    preview_for_selection.show(entry.clone());
                }
                if quick_look_for_selection.is_open() {
                    quick_look_for_selection.update_entry(entry);
                }
            }
        }
        BrowserEvent::SelectionSetChanged { depth, focused, .. } => {
            if let Some(entry) = weak_controller
                .upgrade()
                .and_then(|browser| browser.entry_at(depth, focused))
            {
                if preview_for_selection.is_open() {
                    preview_for_selection.show(entry.clone());
                }
                if quick_look_for_selection.is_open() {
                    quick_look_for_selection.update_entry(entry);
                }
            }
        }
        _ => {}
    });
    let preview_for_selection_right = preview.clone();
    let quick_look_for_selection_right = quick_look.clone();
    let weak_controller_right = Rc::downgrade(&controller_right);
    controller_right.observe(move |event| match event {
        BrowserEvent::PreviewRequested { entry } => {
            preview_for_selection_right.show(entry.clone());
            if quick_look_for_selection_right.is_open() {
                quick_look_for_selection_right.update_entry(entry);
            }
        }
        BrowserEvent::FocusChanged {
            depth,
            position: Some(position),
        } => {
            if let Some(entry) = weak_controller_right
                .upgrade()
                .and_then(|browser| browser.entry_at(depth, position))
            {
                if preview_for_selection_right.is_open() {
                    preview_for_selection_right.show(entry.clone());
                }
                if quick_look_for_selection_right.is_open() {
                    quick_look_for_selection_right.update_entry(entry);
                }
            }
        }
        BrowserEvent::SelectionSetChanged { depth, focused, .. } => {
            if let Some(entry) = weak_controller_right
                .upgrade()
                .and_then(|browser| browser.entry_at(depth, focused))
            {
                if preview_for_selection_right.is_open() {
                    preview_for_selection_right.show(entry.clone());
                }
                if quick_look_for_selection_right.is_open() {
                    quick_look_for_selection_right.update_entry(entry);
                }
            }
        }
        _ => {}
    });

    let header = gtk::HeaderBar::new();
    header.set_show_title_buttons(false);
    // Hidden, so the path may run past the middle of the window.
    let no_title = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    no_title.set_visible(false);
    header.set_title_widget(Some(&no_title));
    let music_toggle = gtk::ToggleButton::builder()
        .tooltip_text("Music player · Ctrl+M")
        .build();
    music_toggle.set_child(Some(&crate::assets::primary_icon(
        crate::assets::icons::MUSIC,
        18,
    )));
    music_toggle.add_css_class("header-action");
    let sidebar_toggle = gtk::ToggleButton::builder()
        .active(initial_view.sidebar_open)
        .tooltip_text("Toggle sidebar")
        .build();
    sidebar_toggle.set_child(Some(&crate::assets::primary_icon(
        crate::assets::icons::PANEL_LEFT,
        20,
    )));
    sidebar_toggle.add_css_class("sidebar-toggle");
    let captured_browser = browser.clone();
    let captured_controller = controller.clone();
    let captured_sidebar = sidebar_toggle.clone();
    let captured_preview = preview.clone();
    let capture_view: Rc<dyn Fn() -> TrailViewState> = Rc::new(move || TrailViewState {
        browser_mode: trail_browser_mode(captured_browser.view_mode()),
        density: trail_browser_density(captured_browser.density()),
        preferences: captured_controller
            .active_depth()
            .and_then(|depth| captured_controller.column_preferences(depth))
            .unwrap_or_default(),
        sidebar_open: captured_sidebar.is_active(),
        preview_open: captured_preview.is_open(),
    });
    let mode_action = gio::SimpleAction::new_stateful(
        "view-mode",
        Some(glib::VariantTy::STRING),
        &browser.view_mode().action_name().to_variant(),
    );
    let mode_split = split_view.clone();
    let mode_preferences = theme_manager.clone();
    let mode_trails = trails.clone();
    let mode_capture = capture_view.clone();
    let mode_controller = controller.clone();
    mode_action.connect_activate(move |action, parameter| {
        let Some(mode) = parameter
            .and_then(|parameter| parameter.str())
            .and_then(BrowserMode::from_action_name)
        else {
            return;
        };
        mode_split.active_browser().set_view_mode(mode);
        if !mode_preferences.remember_folder_views() {
            mode_preferences.set_browser_mode(mode);
        }
        action.set_state(&mode.action_name().to_variant());
        if mode_preferences.remember_folder_views()
            && let Some(loc) = mode_controller.active_location()
        {
            crate::services::FolderViewStore::shared()
                .set_mode(&loc.display_path(), trail_browser_mode(mode));
        }
        if let Err(error) = mode_trails.update_active_view(mode_capture()) {
            tracing::warn!(%error, "unable to save Trail view mode");
        }
    });
    window.add_action(&mode_action);
    let activated_browser = browser.clone();
    let activated_sidebar = sidebar_toggle.clone();
    let activated_preview = preview.clone();
    let file_workspace_toggle = music_toggle.clone();
    let activated_trails = trails.clone();
    let activated_view = capture_view.clone();
    let activate_tab: Rc<dyn Fn(Trail)> = Rc::new(move |trail| {
        file_workspace_toggle.set_active(false);
        activated_preview.close();
        activated_browser.activate_tab(&trail);
        activated_sidebar.set_active(trail.view.sidebar_open);
        if let Err(error) = activated_trails.update_active_view(activated_view()) {
            tracing::warn!(%error, "unable to save activated tab view");
        }
    });
    let tab_bar = TabBar::new(
        trails.clone(),
        controller.clone(),
        capture_view.clone(),
        activate_tab.clone(),
    );
    let context_trails = trails.clone();
    let context_view = capture_view.clone();
    let context_tab_bar = tab_bar.clone();
    let status_bar = Rc::new(super::status_bar::StatusBar::new());
    if let Some(path) = startup
        .trail
        .active_location()
        .and_then(Location::native_path)
    {
        status_bar.update_free_space(path);
    }
    let mode_action_for_status = mode_action.clone();
    status_bar.set_mode_handlers(
        {
            let mode_action = mode_action_for_status.clone();
            move || {
                mode_action.activate(Some(&"columns".to_variant()));
            }
        },
        {
            let mode_action = mode_action_for_status.clone();
            move || {
                mode_action.activate(Some(&"grid".to_variant()));
            }
        },
        {
            let mode_action = mode_action_for_status.clone();
            move || {
                mode_action.activate(Some(&"explorer".to_variant()));
            }
        },
    );
    let status_bar_for_mode = status_bar.clone();
    let browser_for_mode = browser.clone();
    mode_action.connect_state_notify(move |action| {
        if let Some(state_str) = action.state().and_then(|v| v.str().map(|s| s.to_string()))
            && let Some(mode) = BrowserMode::from_action_name(&state_str)
        {
            status_bar_for_mode.update_view_mode(mode);
            status_bar_for_mode.update_density(&browser_for_mode.density_label());
        }
    });
    let status_bar_for_density = status_bar.clone();
    let split_for_density_left = split_view.clone();
    browser.set_density_change_handler(Rc::new(move |label| {
        if split_for_density_left.active_pane() == super::split_view::ActivePane::Left {
            status_bar_for_density.update_density(label);
        }
    }));
    let status_bar_for_density_right = status_bar.clone();
    let split_for_density_right = split_view.clone();
    browser_right.set_density_change_handler(Rc::new(move |label| {
        if split_for_density_right.active_pane() == super::split_view::ActivePane::Right {
            status_bar_for_density_right.update_density(label);
        }
    }));
    status_bar.set_zoom_handler({
        let split_view = split_view.clone();
        move || {
            split_view.active_browser().step_density(1);
        }
    });
    let status_for_active_pane = status_bar.clone();
    let split_for_active_pane = split_view.clone();
    split_view.connect_active_pane_changed(move |_| {
        let active_b = split_for_active_pane.active_browser();
        let active_c = active_b.browser();
        let mut total_items = 0;
        let mut total_bytes = 0;
        let mut selected_items = 0;
        let mut selected_bytes = 0;
        if let Some(depth) = active_c.active_depth() {
            if let Some(entries) = active_c.column_entries(depth) {
                total_items = entries.len();
                for entry in &entries {
                    if let crate::model::MetadataValue::Known(size) = entry.size {
                        total_bytes += size;
                    }
                }
            }
            let selected = active_c.selected_entries();
            selected_items = selected.len();
            for entry in selected {
                if let crate::model::MetadataValue::Known(size) = entry.size {
                    selected_bytes += size;
                }
            }
        }
        status_for_active_pane.update_items(total_items, total_bytes);
        status_for_active_pane.update_selection(selected_items, selected_bytes);
        status_for_active_pane.update_view_mode(active_b.view_mode());
        status_for_active_pane.update_density(&active_b.density_label());
        if let Some(path) = active_c
            .active_location()
            .as_ref()
            .and_then(|l| l.native_path())
        {
            status_for_active_pane.update_free_space(path);
        } else {
            status_for_active_pane.clear_free_space();
        }
    });
    let context_status_bar = status_bar.clone();
    let context_controller = controller.clone();
    let context_startup = startup_restore.clone();
    let context_applying_startup = applying_startup.clone();
    let context_preferences = theme_manager.clone();
    let context_browser = browser.clone();
    let context_mode_action = mode_action.clone();
    let context_folder_views_loc = Rc::new(RefCell::new(startup.trail.active_location().cloned()));
    let home_dashboard = Rc::new(super::home_dashboard::HomeDashboard::new(
        browser.clone(),
        Some(music_player.clone()),
    ));
    let dash_music_toggle = music_toggle.downgrade();
    home_dashboard.connect_open_music(Rc::new(move || {
        if let Some(toggle) = dash_music_toggle.upgrade() {
            toggle.set_active(true);
        }
    }));
    let content_stack = gtk::Stack::new();
    content_stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    content_stack.set_hexpand(true);
    content_stack.set_vexpand(true);
    content_stack.add_named(&split_view.widget(), Some("browser"));
    content_stack.add_named(home_dashboard.widget(), Some("home"));
    if startup
        .trail
        .active_location()
        .is_some_and(|l| l.is_home_dashboard())
    {
        content_stack.set_visible_child_name("home");
    } else {
        content_stack.set_visible_child_name("browser");
    }
    let context_content_stack = content_stack.clone();
    let context_home_dashboard = home_dashboard.clone();
    controller.observe(move |event| {
        if matches!(
            event,
            BrowserEvent::ColumnAdded { .. }
                | BrowserEvent::TabRestored { .. }
                | BrowserEvent::ColumnsTruncated { .. }
                | BrowserEvent::SortingFinished { .. }
                | BrowserEvent::PreviewRequested { .. }
                | BrowserEvent::FocusChanged { .. }
        ) {
            if !context_applying_startup.get()
                && !context_startup.borrow_mut().preserves(
                    context_trails.active_id().as_ref(),
                    context_controller.active_location().as_ref(),
                )
                && let Err(error) = context_trails.update_active_view(context_view())
            {
                tracing::warn!(%error, "unable to save Trail view state");
            }
            context_tab_bar.refresh();
        }

        if let BrowserEvent::SortingFinished { depth } = event
            && !context_applying_startup.get()
            && context_preferences.remember_folder_views()
            && let Some(prefs) = context_controller.column_preferences(depth)
            && let Some(loc) = context_controller.column_location(depth)
        {
            crate::services::FolderViewStore::shared().set_sort(
                &loc.display_path(),
                prefs.sort_key,
                prefs.sort_direction,
            );
        }

        if matches!(
            event,
            BrowserEvent::ColumnAdded { .. }
                | BrowserEvent::TabRestored { .. }
                | BrowserEvent::FocusChanged { .. }
                | BrowserEvent::ColumnsTruncated { .. }
        ) && let Some(loc) = context_controller.active_location()
        {
            if loc.is_home_dashboard() {
                if context_content_stack.visible_child_name().as_deref() != Some("home") {
                    context_content_stack.set_visible_child_name("home");
                    context_home_dashboard.refresh();
                }
            } else if context_content_stack.visible_child_name().as_deref() != Some("browser") {
                context_content_stack.set_visible_child_name("browser");
            }
        }

        if matches!(
            event,
            BrowserEvent::ColumnAdded { .. }
                | BrowserEvent::FocusChanged { .. }
                | BrowserEvent::ColumnsTruncated { .. }
        ) && !context_applying_startup.get()
            && context_preferences.remember_folder_views()
            && let Some(loc) = context_controller.active_location()
        {
            let changed = context_folder_views_loc.borrow().as_ref() != Some(&loc);
            if changed {
                context_folder_views_loc.replace(Some(loc.clone()));
                let path_str = loc.display_path();
                let saved = crate::services::FolderViewStore::shared().get(&path_str);
                let heuristic = loc
                    .native_path()
                    .and_then(crate::services::folder_views::folder_heuristics);

                let target_mode = saved
                    .and_then(|s| s.mode.map(browser_mode))
                    .or_else(|| heuristic.as_ref().and_then(|h| h.mode.map(browser_mode)))
                    .unwrap_or_else(|| context_preferences.browser_mode());

                if context_browser.view_mode() != target_mode {
                    context_browser.set_view_mode(target_mode);
                }
                context_mode_action.set_state(&target_mode.action_name().to_variant());

                let target_density = saved
                    .and_then(|s| s.density.map(browser_density))
                    .or_else(|| {
                        heuristic
                            .as_ref()
                            .and_then(|h| h.density.map(browser_density))
                    })
                    .unwrap_or_else(|| context_preferences.browser_density());

                if context_browser.density() != target_density {
                    context_browser.set_density(target_density);
                }

                let target_sort_key = saved
                    .and_then(|s| s.sort_key)
                    .or_else(|| heuristic.as_ref().and_then(|h| h.sort_key))
                    .unwrap_or(SortKey::Name);

                let target_sort_dir = saved
                    .and_then(|s| s.sort_direction)
                    .or_else(|| heuristic.as_ref().and_then(|h| h.sort_direction))
                    .unwrap_or(SortDirection::Ascending);

                if let Some(current_depth) = context_controller.active_depth()
                    && let Some(current_prefs) =
                        context_controller.column_preferences(current_depth)
                    && (current_prefs.sort_key != target_sort_key
                        || current_prefs.sort_direction != target_sort_dir)
                {
                    context_controller.set_sort(current_depth, target_sort_key, target_sort_dir);
                }
            }
        }
        if matches!(
            event,
            BrowserEvent::EntriesInserted { .. }
                | BrowserEvent::TabRestored { .. }
                | BrowserEvent::EntriesReplaced { .. }
                | BrowserEvent::EntriesSpliced { .. }
                | BrowserEvent::SelectionSetChanged { .. }
                | BrowserEvent::SelectionEdited
                | BrowserEvent::FocusChanged { .. }
                | BrowserEvent::ColumnAdded { .. }
                | BrowserEvent::ColumnsTruncated { .. }
                | BrowserEvent::ColumnReloaded { .. }
                | BrowserEvent::Reset
        ) {
            let mut total_items = 0;
            let mut total_bytes = 0;
            let mut selected_items = 0;
            let mut selected_bytes = 0;

            if let Some(depth) = context_controller.active_depth() {
                if let Some(entries) = context_controller.column_entries(depth) {
                    total_items = entries.len();
                    for entry in &entries {
                        if let crate::model::MetadataValue::Known(size) = entry.size {
                            total_bytes += size;
                        }
                    }
                }
                let selected = context_controller.selected_entries();
                selected_items = selected.len();
                for entry in selected {
                    if let crate::model::MetadataValue::Known(size) = entry.size {
                        selected_bytes += size;
                    }
                }
            }
            context_status_bar.update_items(total_items, total_bytes);
            context_status_bar.update_selection(selected_items, selected_bytes);

            let mode = context_browser.view_mode();
            context_status_bar.update_view_mode(mode);
            context_status_bar.update_density(&context_browser.density_label());

            if !matches!(
                event,
                BrowserEvent::SelectionSetChanged { .. } | BrowserEvent::SelectionEdited
            ) {
                if let Some(path) = context_controller
                    .active_location()
                    .as_ref()
                    .and_then(|l| l.native_path())
                {
                    context_status_bar.update_free_space(path);
                } else {
                    context_status_bar.clear_free_space();
                }
            }
        }
    });
    header.pack_start(&sidebar_toggle);
    header.pack_start(&music_toggle);
    let location_stack = gtk::Stack::new();
    location_stack.add_named(&browser.location_widget(), Some("left"));
    location_stack.add_named(&browser_right.location_widget(), Some("right"));
    location_stack.set_visible_child_name("left");
    let loc_stack_pane = location_stack.clone();
    split_view.connect_active_pane_changed(move |pane| match pane {
        super::split_view::ActivePane::Left => loc_stack_pane.set_visible_child_name("left"),
        super::split_view::ActivePane::Right => loc_stack_pane.set_visible_child_name("right"),
    });
    header.pack_start(&location_stack);
    let search_button = gtk::Button::builder()
        .tooltip_text("Search (Ctrl+K)")
        .build();
    let search_icon = crate::assets::text_icon(crate::assets::icons::SEARCH, 16);
    search_icon.set_halign(gtk::Align::Center);
    search_button.set_child(Some(&search_icon));
    search_button.add_css_class("header-action");
    search_button.add_css_class("search-action");
    let appearance = build_appearance_menu(
        &browser,
        &controller,
        theme_manager.clone(),
        trails.clone(),
        capture_view.clone(),
    );
    let settings = gtk::Button::builder().tooltip_text("Settings").build();
    settings.set_child(Some(&crate::assets::text_icon(
        crate::assets::icons::SETTINGS,
        20,
    )));
    settings.add_css_class("header-action");
    let close_window = gtk::Button::builder().tooltip_text("Close window").build();
    close_window.set_child(Some(&crate::assets::text_icon(crate::assets::icons::X, 20)));
    close_window.add_css_class("header-action");
    let closing_window = window.clone();
    close_window.connect_clicked(move |_| closing_window.close());
    let header_actions = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header_actions.add_css_class("header-actions");
    let quick_look_button = gtk::Button::builder()
        .tooltip_text("Quick Look (Space)")
        .build();
    quick_look_button.add_css_class("header-action");
    quick_look_button.set_child(Some(&crate::assets::text_icon(
        crate::assets::icons::EYE,
        18,
    )));
    quick_look_button.set_sensitive(false);
    for controller in [&controller, &controller_right] {
        let weak_button = quick_look_button.downgrade();
        let weak_split = Rc::downgrade(&split_view);
        controller.observe(move |event| {
            if matches!(
                event,
                BrowserEvent::FocusChanged { .. }
                    | BrowserEvent::ColumnsTruncated { .. }
                    | BrowserEvent::TabRestored { .. }
                    | BrowserEvent::ColumnAdded { .. }
            ) && let (Some(button), Some(split)) = (weak_button.upgrade(), weak_split.upgrade())
            {
                let focused = split.active_browser().browser().focused_entry();
                button.set_sensitive(focused.is_some());
            }
        });
    }
    let open_quick_look = {
        let split_view = split_view.clone();
        let quick_look = quick_look.clone();
        let preview = preview.clone();
        let window = window.clone();
        move || toggle_quick_look(split_view.active_browser(), &quick_look, &preview, &window)
    };
    let button_quick_look = open_quick_look.clone();
    quick_look_button.connect_clicked(move |_| button_quick_look());
    let quick_action = quick_look_button.clone();
    music_toggle.connect_toggled(move |toggle| quick_action.set_visible(!toggle.is_active()));
    header_actions.append(&quick_look_button);
    header_actions.append(&search_button);
    header_actions.append(&tab_bar.new_button());
    header_actions.append(&appearance);
    header_actions.append(&settings);
    header_actions.append(&close_window);
    header.pack_end(&header_actions);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&header);
    root.append(&tab_bar.widget());

    let content = gtk::Paned::new(gtk::Orientation::Horizontal);
    content.set_wide_handle(false);
    content.set_shrink_start_child(false);
    content.set_resize_start_child(false);
    content.set_position(SIDEBAR_WIDTH);
    content.set_vexpand(true);
    let sidebar = build_sidebar(browser.clone(), theme_manager.clone());
    let weak_sidebar = Rc::downgrade(&sidebar.state);
    browser.set_pin_handler(Rc::new(move |location, name| {
        if let Some(sidebar) = weak_sidebar.upgrade() {
            sidebar.pin_location(location, name);
        }
    }));
    sidebar.widget.set_size_request(MIN_SIDEBAR_WIDTH, -1);
    content.set_start_child(Some(&sidebar.widget));

    let tree_paned = gtk::Paned::new(gtk::Orientation::Horizontal);
    tree_paned.set_wide_handle(false);
    tree_paned.set_shrink_start_child(false);
    tree_paned.set_resize_start_child(false);
    tree_paned.set_position(220);

    let folder_tree = super::folder_tree::build_folder_tree(browser.clone());
    folder_tree.set_visible(theme_manager.show_folder_tree());

    tree_paned.set_start_child(Some(&folder_tree));
    tree_paned.set_end_child(Some(&content_stack));

    content.set_end_child(Some(&tree_paned));
    let animation_generation = Rc::new(Cell::new(0));
    let sidebar_animating = Rc::new(Cell::new(false));
    let constrained_content = content.clone();
    let constrained_toggle = sidebar_toggle.clone();
    let constrained_animation = sidebar_animating.clone();
    content.connect_position_notify(move |_| {
        if constrained_toggle.is_active()
            && !constrained_animation.get()
            && constrained_content.position() < MIN_SIDEBAR_WIDTH
        {
            constrained_content.set_position(MIN_SIDEBAR_WIDTH);
        }
    });
    let animated_content = content.clone();
    let animated_sidebar = sidebar.widget.clone();
    let sidebar_trails = trails.clone();
    let sidebar_view = capture_view.clone();
    let sidebar_applying_startup = applying_startup.clone();
    sidebar_toggle.connect_toggled(move |toggle| {
        animate_sidebar(
            &animated_content,
            &animated_sidebar,
            &animation_generation,
            &sidebar_animating,
            toggle.is_active(),
        );
        if !sidebar_applying_startup.get()
            && let Err(error) = sidebar_trails.update_active_view(sidebar_view())
        {
            tracing::warn!(%error, "unable to save Trail sidebar state");
        }
    });
    let preview_split = gtk::Paned::new(gtk::Orientation::Horizontal);
    preview_split.add_css_class("preview-split");
    preview_split.set_wide_handle(false);
    preview_split.set_resize_start_child(true);
    preview_split.set_resize_end_child(false);
    preview_split.set_shrink_start_child(false);
    preview_split.set_shrink_end_child(true);
    preview_split.set_start_child(Some(&content));
    preview_split.set_end_child(Some(&preview.widget()));
    preview_split.set_position(i32::MAX);
    preview_split.set_vexpand(true);
    let measured_content = content.clone();
    let measured_browser = browser.clone();
    let measured_split = preview_split.downgrade();
    preview.attach_split(
        &preview_split,
        Rc::new(move || {
            let sidebar_width = measured_content.position();
            let available = measured_split.upgrade().map_or(0, |split| split.width());
            sidebar_width
                + measured_browser.preview_occupied_width(available.saturating_sub(sidebar_width))
        }),
    );
    let files_vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    files_vbox.set_vexpand(true);
    files_vbox.set_hexpand(true);
    files_vbox.append(&preview_split);
    files_vbox.append(&status_bar.container);

    let workspace = gtk::Stack::new();
    workspace.set_vexpand(true);
    workspace.add_named(&files_vbox, Some("files"));
    workspace.add_named(&music_player.view(), Some("music"));

    let ws_for_imm_close = workspace.downgrade();
    let ws_for_imm_lib = workspace.downgrade();
    let toggle_for_imm_close = music_toggle.downgrade();
    let toggle_for_imm_lib = music_toggle.downgrade();
    let music_for_imm_close = music_player.downgrade();
    let music_for_imm_lib = music_player.downgrade();
    let immersive_view = super::music::immersive::ImmersiveView::new(
        music_player.controller(),
        Rc::new(move || {
            if let (Some(toggle), Some(workspace), Some(music)) = (
                toggle_for_imm_close.upgrade(),
                ws_for_imm_close.upgrade(),
                music_for_imm_close.upgrade(),
            ) {
                toggle.set_active(true);
                workspace.set_visible_child_name("music");
                music.set_workspace("music");
            }
        }),
        Rc::new(move || {
            if let (Some(toggle), Some(workspace), Some(music)) = (
                toggle_for_imm_lib.upgrade(),
                ws_for_imm_lib.upgrade(),
                music_for_imm_lib.upgrade(),
            ) {
                toggle.set_active(true);
                workspace.set_visible_child_name("music");
                music.set_workspace("music");
            }
        }),
    );
    workspace.add_named(immersive_view.widget(), Some("immersive"));
    workspace.set_visible_child_name("files");
    root.append(&workspace);
    root.append(&music_player.bar());

    let ws_for_imm_open = workspace.downgrade();
    let toggle_for_imm_open = music_toggle.downgrade();
    let imm_for_open = immersive_view.clone();
    let music_for_imm_open = music_player.downgrade();
    music_player.connect_open_immersive(Rc::new(move || {
        if let (Some(workspace), Some(toggle), Some(music)) = (
            ws_for_imm_open.upgrade(),
            toggle_for_imm_open.upgrade(),
            music_for_imm_open.upgrade(),
        ) {
            workspace.set_visible_child_name("immersive");
            music.set_workspace("immersive");
            toggle.set_active(false);
            imm_for_open.sync();
        }
    }));

    let shown_workspace = workspace.clone();
    let music_for_toggle = music_player.clone();
    music_toggle.connect_toggled(move |button| {
        if shown_workspace.visible_child_name().as_deref() == Some("immersive") {
            if button.is_active() {
                shown_workspace.set_visible_child_name("music");
                music_for_toggle.set_workspace("music");
            }
            return;
        }
        let target = if button.is_active() { "music" } else { "files" };
        shown_workspace.set_visible_child_name(target);
        music_for_toggle.set_workspace(target);
    });
    let artwork_music_toggle = music_toggle.downgrade();
    music_player.connect_open_player(Rc::new(move || {
        if let Some(toggle) = artwork_music_toggle.upgrade() {
            toggle.set_active(true);
        }
    }));
    let music_action = gio::SimpleAction::new("music", None);
    let toggled_music = music_toggle.clone();
    music_action.connect_activate(move |_, _| toggled_music.set_active(!toggled_music.is_active()));
    window.add_action(&music_action);
    application.set_accels_for_action("win.music", &["<Control>m"]);

    let immersive_action = gio::SimpleAction::new("immersive", None);
    let ws_for_imm_action = workspace.clone();
    let toggle_for_imm_action = music_toggle.clone();
    let imm_for_action = immersive_view.clone();
    let music_for_imm_action = music_player.clone();
    immersive_action.connect_activate(move |_, _| {
        if ws_for_imm_action.visible_child_name().as_deref() == Some("immersive") {
            toggle_for_imm_action.set_active(true);
            ws_for_imm_action.set_visible_child_name("music");
            music_for_imm_action.set_workspace("music");
        } else {
            ws_for_imm_action.set_visible_child_name("immersive");
            music_for_imm_action.set_workspace("immersive");
            toggle_for_imm_action.set_active(false);
            imm_for_action.sync();
        }
    });
    window.add_action(&immersive_action);
    application.set_accels_for_action("win.immersive", &["<Control>i"]);

    let mini_player_action = gio::SimpleAction::new("mini-player", None);
    let music_for_mini = music_player.clone();
    mini_player_action.connect_activate(move |_, _| {
        music_for_mini.toggle_mini_player();
    });
    window.add_action(&mini_player_action);
    application.set_accels_for_action("win.mini-player", &["<Control><Shift>m"]);
    let play_music = gio::SimpleAction::new("play-music-selection", None);
    let selected_music = music_player.clone();
    let selected_controller = controller.clone();
    let selected_preview = preview.clone();
    let selected_music_toggle = music_toggle.clone();
    play_music.connect_activate(move |_, _| {
        let entries = selected_controller.selected_entries();
        if entries.iter().any(crate::app::music_order::is_audio) {
            selected_preview.close();
            selected_music.play_files(entries);
        } else if entries.len() == 1
            && entries[0].is_directory()
            && let Some(path) = entries[0].location.native_path()
        {
            selected_preview.close();
            selected_music.play_folder(path.to_path_buf());
            selected_music_toggle.set_active(true);
        }
    });
    window.add_action(&play_music);
    application.set_accels_for_action("win.play-music-selection", &["<Control>Return"]);
    let queue_music = gio::SimpleAction::new("queue-music-selection", None);
    let queued_music = music_player.clone();
    let queued_controller = controller.clone();
    queue_music.connect_activate(move |_, _| {
        queued_music.queue_files(queued_controller.selected_entries())
    });
    window.add_action(&queue_music);

    let window_overlay = gtk::Overlay::new();
    let blurred_root = BlurBin::new(&root);
    window_overlay.set_child(Some(&blurred_root));

    let search_controller = controller.clone();
    let search_preview = preview.clone();
    let search_preferences = theme_manager.clone();
    let activate_search_result = Rc::new(move |item: crate::services::SearchItem| {
        let location = Location::local(item.path.clone());
        if item.is_directory {
            search_preview.close();
            search_controller.navigate(location);
            return;
        }
        search_controller.reveal(location.clone());
        if search_preferences.search_open_files_directly() {
            search_controller.open_location(location);
        } else {
            search_preview.show(item.file_entry());
        }
    });
    let dismissed_search_root = blurred_root.clone();
    let dismissed_search_button = search_button.clone();
    let dismiss_search = Rc::new(move || {
        dismissed_search_root.set_blurred(false);
        dismissed_search_button.remove_css_class("active");
    });
    let search_dialog = SearchDialog::new(activate_search_result, dismiss_search);
    let reveal_controller = controller.clone();
    let reveal_preview = preview.clone();
    search_dialog.set_reveal_handler(Rc::new(move |item: crate::services::SearchItem| {
        let location = Location::local(item.path.clone());
        reveal_preview.close();
        reveal_controller.reveal(location);
    }));
    let result_tabs = trails.clone();
    let activate_results = activate_tab;
    search_dialog.set_open_results(Rc::new(move |uri| {
        let location = Location::uri(uri);
        match result_tabs.create("Search", location, TrailViewState::default()) {
            Ok(id) => {
                if let Some(trail) = result_tabs.all().into_iter().find(|trail| trail.id == id) {
                    activate_results(trail);
                }
            }
            Err(error) => tracing::warn!(%error, "unable to create search results tab"),
        }
    }));
    window_overlay.add_overlay(&search_dialog.widget());
    let saved_search_layer =
        saved_searches::install(&window_overlay, &blurred_root, &search_dialog, &sidebar);
    let shown_search = search_dialog.clone();
    let search_browser = controller.clone();
    let search_blurred_root = blurred_root.clone();
    let saved_layer_for_search = saved_search_layer.clone();
    search_button.connect_clicked(move |button| {
        if saved_layer_for_search.is_visible() {
            return;
        }
        if shown_search.is_visible() {
            shown_search.hide();
            return;
        }
        let root = search_browser
            .active_location()
            .and_then(|location| location.native_path().map(std::path::Path::to_path_buf))
            .unwrap_or_else(home_directory);
        button.add_css_class("active");
        search_blurred_root.set_blurred(true);
        shown_search.show(root);
    });
    let search_action = gio::SimpleAction::new("search", None);
    let shortcut_search = search_dialog.clone();
    let shortcut_browser = controller.clone();
    let shortcut_search_button = search_button.clone();
    let shortcut_search_root = blurred_root.clone();
    let saved_layer_for_shortcut = saved_search_layer.clone();
    search_action.connect_activate(move |_, _| {
        if saved_layer_for_shortcut.is_visible() {
            return;
        }
        if shortcut_search.is_visible() {
            shortcut_search.hide();
        } else {
            let root = shortcut_browser
                .active_location()
                .and_then(|location| location.native_path().map(std::path::Path::to_path_buf))
                .unwrap_or_else(home_directory);
            shortcut_search_button.add_css_class("active");
            shortcut_search_root.set_blurred(true);
            shortcut_search.show(root);
        }
    });
    window.add_action(&search_action);
    application.set_accels_for_action("win.search", &["<Control>k"]);
    let music_search_action = gio::SimpleAction::new("search-music", None);
    let music_search_dialog = search_dialog.clone();
    let music_search_root = blurred_root.clone();
    let music_search_button = search_button.clone();
    music_search_action.connect_activate(move |_, _| {
        if saved_search_layer.is_visible() {
            return;
        }
        music_search_button.add_css_class("active");
        music_search_root.set_blurred(true);
        music_search_dialog.show_music();
    });
    window.add_action(&music_search_action);
    application.set_accels_for_action("win.search-music", &["<Control><Shift>k"]);

    let weak_sidebar = Rc::downgrade(&sidebar.state);
    let weak_folder_tree = folder_tree.downgrade();
    let theme_for_refresh = theme_manager.clone();
    let refresh_sidebar: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(sidebar) = weak_sidebar.upgrade() {
            sidebar.rebuild();
        }
        if let Some(folder_tree) = weak_folder_tree.upgrade() {
            folder_tree.set_visible(theme_for_refresh.show_folder_tree());
        }
    });
    let theme_for_cmd = theme_manager.clone();
    let settings_layer = super::settings::build_layer(
        &browser,
        &settings,
        &blurred_root,
        theme_manager,
        refresh_sidebar,
    );
    window_overlay.add_overlay(&settings_layer);
    let shown_settings = settings_layer.clone();
    let settings_button = settings.clone();
    let settings_blurred_root = blurred_root.clone();
    settings.connect_clicked(move |_| {
        show_settings(&shown_settings, &settings_button, &settings_blurred_root);
    });
    let settings_shortcut = gtk::EventControllerKey::new();
    let shown_settings = settings_layer.clone();
    let settings_button = settings.clone();
    let shortcut_blurred_root = blurred_root.clone();
    settings_shortcut.connect_key_pressed(move |_, key, _, modifiers| {
        if key != gtk::gdk::Key::comma || !modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
        {
            return glib::Propagation::Proceed;
        }
        show_settings(&shown_settings, &settings_button, &shortcut_blurred_root);
        glib::Propagation::Stop
    });
    window.add_controller(settings_shortcut);

    let shortcuts_key = gtk::EventControllerKey::new();
    let window_for_shortcuts = window.clone();
    shortcuts_key.connect_key_pressed(move |_, key, _, modifiers| {
        let is_f1 = key == gtk::gdk::Key::F1;
        let is_ctrl_question = (key == gtk::gdk::Key::question || key == gtk::gdk::Key::slash)
            && modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK);
        if is_f1 || is_ctrl_question {
            super::shortcuts::show_shortcuts_window(&window_for_shortcuts);
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(shortcuts_key);

    let cmd_window = window.clone();
    let cmd_browser = browser.clone();
    let cmd_controller = controller.clone();
    let cmd_sidebar = sidebar.state.clone();
    let cmd_folder_tree = folder_tree.clone();
    let cmd_sidebar_toggle = sidebar_toggle.clone();
    let cmd_music_toggle = music_toggle.clone();
    let cmd_tab_bar = tab_bar.clone();
    let cmd_split_view = split_view.clone();
    let cmd_mode_action = mode_action.clone();
    let cmd_settings_layer = settings_layer.clone();
    let cmd_settings_btn = settings.clone();
    let cmd_blurred_root = blurred_root.clone();
    let cmd_theme = theme_for_cmd.clone();

    search_dialog.set_command_handler(Rc::new(move |command_id| match command_id {
        "home" => cmd_browser.navigate_location(Location::uri("home:///")),
        "settings" => {
            show_settings(&cmd_settings_layer, &cmd_settings_btn, &cmd_blurred_root);
        }
        "view_columns" | "view_compact" => {
            cmd_mode_action.activate(Some(&"columns".to_variant()));
        }
        "view_explorer" | "view_gallery" => {
            cmd_mode_action.activate(Some(&"explorer".to_variant()));
        }
        "view_grid" | "view_large" => {
            cmd_mode_action.activate(Some(&"grid".to_variant()));
        }
        "view_list" | "view_details" => {
            cmd_mode_action.activate(Some(&"list".to_variant()));
        }
        "density_compact" => {
            cmd_theme.set_browser_density(BrowserDensity::Compact);
            cmd_browser.set_density(BrowserDensity::Compact);
        }
        "density_comfortable" | "density_spacious" => {
            cmd_theme.set_browser_density(BrowserDensity::Airy);
            cmd_browser.set_density(BrowserDensity::Airy);
        }
        "toggle_hidden" => {
            cmd_controller.toggle_hidden();
        }
        "toggle_sidebar" => {
            cmd_sidebar_toggle.set_active(!cmd_sidebar_toggle.is_active());
        }
        "toggle_folder_tree" => {
            cmd_folder_tree.set_visible(!cmd_folder_tree.is_visible());
        }
        "music_player" => {
            cmd_music_toggle.set_active(!cmd_music_toggle.is_active());
        }
        "new_tab" => {
            cmd_tab_bar.new_tab();
        }
        "close_tab" => {
            cmd_tab_bar.close_active();
        }
        "reopen_tab" | "restore_tab" => {
            cmd_tab_bar.reopen_closed_tab();
        }
        "empty_trash" => {
            cmd_sidebar.view.confirm_empty_trash();
        }
        "open_terminal" | "terminal" => {
            cmd_browser.open_terminal();
        }
        "split_view" | "split" | "dual_pane" => {
            cmd_split_view.toggle_split();
        }
        "quick_look" | "preview" => open_quick_look(),
        "shortcuts" | "help" => {
            super::shortcuts::show_shortcuts_window(&cmd_window);
        }
        _ => {}
    }));
    let tab_shortcut = gtk::EventControllerKey::new();
    let shortcut_tabs = tab_bar.clone();
    tab_shortcut.connect_key_pressed(move |_, key, _, modifiers| {
        if key == gtk::gdk::Key::Tab && modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
            shortcut_tabs.cycle(if modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
                -1
            } else {
                1
            });
            return glib::Propagation::Stop;
        }
        if !modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
            return glib::Propagation::Proceed;
        }
        if matches!(key, gtk::gdk::Key::t | gtk::gdk::Key::T) {
            if modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
                shortcut_tabs.reopen_closed_tab();
            } else {
                shortcut_tabs.new_tab();
            }
            return glib::Propagation::Stop;
        }
        if matches!(key, gtk::gdk::Key::w | gtk::gdk::Key::W) {
            shortcut_tabs.close_active();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(tab_shortcut);
    window.set_child(Some(&window_overlay));
    install_modal_focus_trap(&window);
    install_keyboard_navigation(
        &window,
        &sidebar_toggle,
        &preview,
        &quick_look,
        trails.clone(),
        capture_view,
        &workspace,
        &music_toggle,
        &music_player,
        &split_view,
    );
    install_mouse_navigation(&window, &controller);
    let restored_browser = browser.clone();
    let restored_sidebar = sidebar_toggle.clone();
    let restored_tabs = tab_bar.clone();
    let restored_startup = startup_restore.clone();
    let restore_startup: Rc<dyn Fn(Trail)> = Rc::new(move |trail| {
        applying_startup.set(true);
        restored_startup.replace(startup::Restore::new(&trail));
        restored_sidebar.set_active(trail.view.sidebar_open);
        restored_browser.activate_tab(&trail);
        restored_tabs.refresh();
        applying_startup.set(false);
    });
    startup::install_fallback(
        &controller,
        trails.clone(),
        startup_restore,
        home,
        fresh_view,
        restore_startup.clone(),
    );
    restore_startup(startup.trail);
    music_toggle.set_active(startup.workspace == startup::Workspace::Music);

    if let Some(request) = reveal {
        if !request.startup_id.is_empty() {
            window.set_startup_id(&request.startup_id);
        }
        reveal::install(&controller, &browser, request);
    }

    let browser_controller = browser.browser();
    window.connect_destroy(move |_| {
        music_player.dispose_view();
        browser_controller.clear_observer();
        sidebar.disconnect();
    });
    window.present();
    crate::metrics::mark_window_presented();
    let weak_window = window.downgrade();
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(1200), move || {
        if weak_window.upgrade().is_some() {
            let _warmup = crate::playback::warmup();
        }
    });
}

pub(crate) fn install_audio_playback_coordination(
    window: &gtk::ApplicationWindow,
    preview: &PreviewDrawer,
    music_controller: Rc<super::music::controller::Controller>,
) {
    let paused_music_controller = Rc::downgrade(&music_controller);
    preview.set_audio_play_handler(Rc::new(move || {
        if let Some(controller) = paused_music_controller.upgrade() {
            controller.pause();
        }
    }));
    let paused_audio_preview = preview.clone();
    let resumed_music_controller = Rc::downgrade(&music_controller);
    let observer: Rc<dyn Fn()> = Rc::new(move || {
        if resumed_music_controller
            .upgrade()
            .is_some_and(|controller| {
                controller.status() == super::music::controller::PlaybackStatus::Playing
            })
        {
            paused_audio_preview.pause_audio_preview();
        }
    });
    music_controller.observe(&observer);
    let retained_observer = RefCell::new(Some(observer));
    window.connect_destroy(move |_| {
        retained_observer.take();
    });
}

fn install_mouse_navigation(window: &gtk::ApplicationWindow, browser: &Rc<Browser>) {
    let buttons = gtk::GestureClick::new();
    buttons.set_button(0);
    buttons.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_browser = Rc::downgrade(browser);
    buttons.connect_pressed(move |gesture, _, _, _| {
        let Some(browser) = weak_browser.upgrade() else {
            return;
        };
        match mouse_navigation_delta(gesture.current_button()) {
            Some(-1) => browser.back(),
            Some(1) => browser.forward(),
            _ => return,
        }
        let _claimed = gesture.set_state(gtk::EventSequenceState::Claimed);
    });
    window.add_controller(buttons);
}

fn mouse_navigation_delta(button: u32) -> Option<i8> {
    match button {
        8 => Some(-1),
        9 => Some(1),
        _ => None,
    }
}

fn trail_browser_mode(mode: BrowserMode) -> TrailBrowserMode {
    match mode {
        BrowserMode::Columns => TrailBrowserMode::Columns,
        BrowserMode::Grid => TrailBrowserMode::Grid,
        BrowserMode::Explorer => TrailBrowserMode::Explorer,
    }
}

fn browser_mode(mode: TrailBrowserMode) -> BrowserMode {
    match mode {
        TrailBrowserMode::Columns => BrowserMode::Columns,
        TrailBrowserMode::Grid => BrowserMode::Grid,
        TrailBrowserMode::Explorer => BrowserMode::Explorer,
    }
}

fn trail_browser_density(density: BrowserDensity) -> TrailBrowserDensity {
    match density {
        BrowserDensity::Compact => TrailBrowserDensity::Compact,
        BrowserDensity::Airy => TrailBrowserDensity::Airy,
    }
}

fn browser_density(density: TrailBrowserDensity) -> BrowserDensity {
    match density {
        TrailBrowserDensity::Compact => BrowserDensity::Compact,
        TrailBrowserDensity::Airy => BrowserDensity::Airy,
    }
}

fn animate_sidebar(
    paned: &gtk::Paned,
    sidebar: &gtk::Widget,
    generation: &Rc<Cell<u64>>,
    animating: &Rc<Cell<bool>>,
    expanded: bool,
) {
    let animation_id = generation.get().saturating_add(1);
    generation.set(animation_id);
    animating.set(true);
    paned.set_shrink_start_child(true);
    let target = if expanded { SIDEBAR_WIDTH } else { 0 };
    let start = paned.position();
    if expanded {
        sidebar.set_visible(true);
    }

    if !animations_enabled() || start == target {
        paned.set_position(target);
        sidebar.set_visible(expanded);
        paned.set_shrink_start_child(!expanded);
        animating.set(false);
        return;
    }

    let started = Instant::now();
    let paned = paned.clone();
    let sidebar = sidebar.clone();
    let generation = generation.clone();
    let animating = animating.clone();
    let _tick = paned.clone().add_tick_callback(move |_, _| {
        if generation.get() != animation_id {
            return glib::ControlFlow::Break;
        }

        let progress =
            (started.elapsed().as_secs_f64() / SIDEBAR_TRANSITION.as_secs_f64()).clamp(0.0, 1.0);
        let eased = emphasized_deceleration(progress);
        let position = f64::from(start) + f64::from(target - start) * eased;
        paned.set_position(position.round() as i32);

        if progress >= 1.0 {
            paned.set_position(target);
            if !expanded {
                sidebar.set_visible(false);
            }
            paned.set_shrink_start_child(!expanded);
            animating.set(false);
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

/// Matcha's own Quick Look when it can show the selection, otherwise the
/// built-in one.
fn toggle_quick_look(
    view: &BrowserView,
    quick_look: &super::quick_look::QuickLookModal,
    preview: &PreviewDrawer,
    window: &gtk::ApplicationWindow,
) {
    if !quick_look.is_open() && matcha_session() && matcha_quick_look::open(view) {
        preview.close();
        return;
    }
    let browser = view.browser();
    let entry = browser
        .selected_entries()
        .first()
        .cloned()
        .or_else(|| browser.focused_item().map(|(_, _, entry)| entry));
    quick_look.toggle(entry, window);
}

#[expect(
    clippy::too_many_arguments,
    reason = "Window shortcuts route to independent browser, preview and music components"
)]
fn install_keyboard_navigation(
    window: &gtk::ApplicationWindow,
    sidebar_toggle: &gtk::ToggleButton,
    preview: &PreviewDrawer,
    quick_look: &Rc<super::quick_look::QuickLookModal>,
    trails: Rc<Trails>,
    capture_view: Rc<dyn Fn() -> TrailViewState>,
    workspace: &gtk::Stack,
    music_toggle: &gtk::ToggleButton,
    music_player: &super::music::MusicPlayer,
    split_view: &Rc<super::split_view::SplitView>,
) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let sidebar_toggle = sidebar_toggle.clone();
    let preview = preview.clone();
    let quick_look = quick_look.clone();
    let dialog_parent = window.clone();
    let split_view = split_view.clone();
    let workspace = workspace.clone();
    let music_toggle = music_toggle.clone();
    let music_player = music_player.clone();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let view = split_view.active_browser().clone();
        let browser = view.browser();
        if let Some(layer) = visible_modal_layer(&dialog_parent) {
            let focus_is_inside = gtk::prelude::RootExt::focus(&dialog_parent)
                .is_some_and(|focus| focus == layer || focus.is_ancestor(&layer));
            if !focus_is_inside {
                layer.grab_focus();
                return glib::Propagation::Stop;
            }
            return glib::Propagation::Proceed;
        }
        if key == gtk::gdk::Key::Escape
            && workspace.visible_child_name().as_deref() == Some("immersive")
        {
            music_toggle.set_active(true);
            workspace.set_visible_child_name("music");
            music_player.set_workspace("music");
            return glib::Propagation::Stop;
        }
        let alt = modifiers.contains(gtk::gdk::ModifierType::ALT_MASK);
        let control = modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK);
        let shift = modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK);
        if key == gtk::gdk::Key::F3 {
            split_view.toggle_split();
            return glib::Propagation::Stop;
        }
        if (key == gtk::gdk::Key::Tab || key == gtk::gdk::Key::ISO_Left_Tab)
            && split_view.is_split()
        {
            let text_focused =
                gtk::prelude::RootExt::focus(&dialog_parent).is_some_and(|focused| {
                    focused.is::<gtk::Text>()
                        || focused.is::<gtk::TextView>()
                        || focused.is::<gtk::Entry>()
                });
            if !text_focused
                && !view.location_has_focus()
                && !view.filter_has_focus()
                && !view.rename_is_active()
                && !view.new_folder_is_active()
            {
                split_view.switch_pane();
                return glib::Propagation::Stop;
            }
        }
        if key == gtk::gdk::Key::F5 && split_view.is_split() && split_view.copy_to_opposite_pane() {
            return glib::Propagation::Stop;
        }
        if key == gtk::gdk::Key::F6 && split_view.is_split() && split_view.move_to_opposite_pane() {
            return glib::Propagation::Stop;
        }
        if control && matches!(key, gtk::gdk::Key::k | gtk::gdk::Key::K) {
            if let Err(error) = gtk::prelude::WidgetExt::activate_action(
                &dialog_parent,
                if shift {
                    "win.search-music"
                } else {
                    "win.search"
                },
                None,
            ) {
                tracing::warn!(%error, "unable to activate global search shortcut");
            }
            return glib::Propagation::Stop;
        }
        if !view.widget().is_mapped() {
            return glib::Propagation::Proceed;
        }
        if key == gtk::gdk::Key::F2 {
            if browser.selected_entries().len() > 1 && view.begin_batch_rename() {
                return glib::Propagation::Stop;
            }
            if view.begin_rename() {
                return glib::Propagation::Stop;
            }
        }
        if key == gtk::gdk::Key::Escape && view.cancel_new_folder() {
            return glib::Propagation::Stop;
        }
        if key == gtk::gdk::Key::Escape && view.cancel_rename() {
            return glib::Propagation::Stop;
        }
        if (key == gtk::gdk::Key::Tab || key == gtk::gdk::Key::ISO_Left_Tab)
            && view.rename_is_active()
        {
            let direction = if shift { -1 } else { 1 };
            if view.advance_rename(direction) {
                return glib::Propagation::Stop;
            }
        }
        if key == gtk::gdk::Key::Escape && quick_look.is_open() {
            quick_look.close();
            return glib::Propagation::Stop;
        }
        if view.rename_is_active() || view.new_folder_is_active() {
            return glib::Propagation::Proceed;
        }
        if !alt
            && !shift
            && !modifiers.contains(gtk::gdk::ModifierType::SUPER_MASK)
            && key == gtk::gdk::Key::space
        {
            let text_focused =
                gtk::prelude::RootExt::focus(&dialog_parent).is_some_and(|focused| {
                    focused.is::<gtk::Text>()
                        || focused.is::<gtk::TextView>()
                        || focused.is::<gtk::Entry>()
                });
            if !text_focused && !view.location_has_focus() && !view.filter_has_focus() {
                toggle_quick_look(&view, &quick_look, &preview, &dialog_parent);
                return glib::Propagation::Stop;
            }
        }
        if control
            && shift
            && !alt
            && matches!(
                key,
                gtk::gdk::Key::exclam
                    | gtk::gdk::Key::_1
                    | gtk::gdk::Key::at
                    | gtk::gdk::Key::_2
                    | gtk::gdk::Key::numbersign
                    | gtk::gdk::Key::_3
            )
        {
            let target_mode = match key {
                gtk::gdk::Key::exclam | gtk::gdk::Key::_1 => BrowserMode::Columns,
                gtk::gdk::Key::at | gtk::gdk::Key::_2 => BrowserMode::Grid,
                _ => BrowserMode::Explorer,
            };
            view.set_view_mode(target_mode);
            if let Err(error) = trails.update_active_view(capture_view()) {
                tracing::warn!(%error, "unable to save Trail view mode");
            }
            return glib::Propagation::Stop;
        }
        if control && !shift && !alt && matches!(key, gtk::gdk::Key::z | gtk::gdk::Key::Z) {
            if !view.filter_has_focus()
                && !view.location_has_focus()
                && view.undo_last().is_some()
            {
                return glib::Propagation::Stop;
            }
        }
        if control && !shift && !alt && matches!(key, gtk::gdk::Key::p | gtk::gdk::Key::P) {
            let entry = browser
                .selected_entries()
                .first()
                .cloned()
                .or_else(|| browser.focused_item().map(|(_, _, entry)| entry));
            preview.toggle(entry);
            if let Err(error) = trails.update_active_view(capture_view()) {
                tracing::warn!(%error, "unable to save Trail preview state");
            }
            return glib::Propagation::Stop;
        }
        if key == gtk::gdk::Key::Escape && view.dismiss_focused_filter() {
            return glib::Propagation::Stop;
        }
        if control
            && !shift
            && !alt
            && matches!(key, gtk::gdk::Key::f | gtk::gdk::Key::F)
            && view.show_filter()
        {
            return glib::Propagation::Stop;
        }
        if control && key == gtk::gdk::Key::l {
            view.begin_location_edit();
            return glib::Propagation::Stop;
        }
        if control && key == gtk::gdk::Key::b {
            sidebar_toggle.set_active(!sidebar_toggle.is_active());
            return glib::Propagation::Stop;
        }
        if view.location_has_focus() {
            if key == gtk::gdk::Key::Escape {
                view.cancel_location_edit();
                return glib::Propagation::Stop;
            }
            return glib::Propagation::Proceed;
        }
        if alt
            && !control
            && !shift
            && matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter)
            && view.show_focused_properties()
        {
            return glib::Propagation::Stop;
        }
        if control && shift && matches!(key, gtk::gdk::Key::n | gtk::gdk::Key::N) {
            view.create_new_folder();
            return glib::Propagation::Stop;
        }
        if control && alt && matches!(key, gtk::gdk::Key::n | gtk::gdk::Key::N) {
            view.create_new_file();
            return glib::Propagation::Stop;
        }
        if control && shift && matches!(key, gtk::gdk::Key::c | gtk::gdk::Key::C) {
            if view.filter_has_focus() {
                return glib::Propagation::Proceed;
            }
            if view.copy_selection_paths() {
                return glib::Propagation::Stop;
            }
        }
        if control && !shift && key == gtk::gdk::Key::v {
            if view.filter_has_focus() {
                return glib::Propagation::Proceed;
            }
            view.paste();
            return glib::Propagation::Stop;
        }
        if control && !shift && key == gtk::gdk::Key::c {
            if view.filter_has_focus() {
                return glib::Propagation::Proceed;
            }
            if view.copy_selection() {
                return glib::Propagation::Stop;
            }
        }
        if control && !shift && key == gtk::gdk::Key::x {
            if view.filter_has_focus() {
                return glib::Propagation::Proceed;
            }
            if view.cut_selection() {
                return glib::Propagation::Stop;
            }
        }
        if control && !shift && key == gtk::gdk::Key::a {
            if view.filter_has_focus() {
                return glib::Propagation::Proceed;
            }
            view.select_all();
            return glib::Propagation::Stop;
        }
        if control && !shift && !alt && matches!(key, gtk::gdk::Key::d | gtk::gdk::Key::D) {
            if view.filter_has_focus() {
                return glib::Propagation::Proceed;
            }
            if view.duplicate_selection() {
                return glib::Propagation::Stop;
            }
        }
        if control && shift && !alt && matches!(key, gtk::gdk::Key::i | gtk::gdk::Key::I) {
            if view.filter_has_focus() {
                return glib::Propagation::Proceed;
            }
            view.invert_selection();
            return glib::Propagation::Stop;
        }
        let is_f4 = key == gtk::gdk::Key::F4 && !control && !alt && !shift;
        let is_ctrl_alt_t =
            control && alt && !shift && matches!(key, gtk::gdk::Key::t | gtk::gdk::Key::T);
        if (is_f4 || is_ctrl_alt_t) && !view.filter_has_focus() {
            view.open_terminal();
            return glib::Propagation::Stop;
        }
        let is_menu_key =
            key == gtk::gdk::Key::Menu || (key == gtk::gdk::Key::F10 && shift && !control && !alt);
        if is_menu_key && !view.filter_has_focus() && view.show_context_menu() {
            return glib::Propagation::Stop;
        }
        if control
            && !alt
            && (key == gtk::gdk::Key::plus
                || key == gtk::gdk::Key::equal
                || key == gtk::gdk::Key::KP_Add)
        {
            view.step_density(1);
            if let Err(error) = trails.update_active_view(capture_view()) {
                tracing::warn!(%error, "unable to save Trail density state");
            }
            return glib::Propagation::Stop;
        }
        if control && !alt && (key == gtk::gdk::Key::minus || key == gtk::gdk::Key::KP_Subtract) {
            view.step_density(-1);
            if let Err(error) = trails.update_active_view(capture_view()) {
                tracing::warn!(%error, "unable to save Trail density state");
            }
            return glib::Propagation::Stop;
        }
        if control && !alt && (key == gtk::gdk::Key::_0 || key == gtk::gdk::Key::KP_0) {
            view.reset_density();
            if let Err(error) = trails.update_active_view(capture_view()) {
                tracing::warn!(%error, "unable to save Trail density state");
            }
            return glib::Propagation::Stop;
        }
        if control && key == gtk::gdk::Key::h {
            browser.toggle_hidden();
            return glib::Propagation::Stop;
        }
        if key == gtk::gdk::Key::Delete && !view.filter_has_focus() && view.confirm_delete(shift) {
            return glib::Propagation::Stop;
        }
        if key == gtk::gdk::Key::Escape && preview.is_open() {
            preview.close();
            if let Err(error) = trails.update_active_view(capture_view()) {
                tracing::warn!(%error, "unable to save Trail preview state");
            }
            return glib::Propagation::Stop;
        }
        if view.filter_has_focus() && !control && !alt {
            return glib::Propagation::Proceed;
        }
        if !control
            && !alt
            && !modifiers.contains(gtk::gdk::ModifierType::SUPER_MASK)
            && matches!(key, gtk::gdk::Key::f | gtk::gdk::Key::F)
            && !gtk::prelude::RootExt::focus(&dialog_parent)
                .is_some_and(|focus| focus.is::<gtk::Editable>() || focus.is::<gtk::TextView>())
            && preview.open_fullscreen()
        {
            return glib::Propagation::Stop;
        }
        if key == gtk::gdk::Key::BackSpace && !control && !alt {
            view.navigate_up();
            return glib::Propagation::Stop;
        }
        if shift && key == gtk::gdk::Key::Up {
            browser.extend_selection(-1);
            return glib::Propagation::Stop;
        }
        if shift && key == gtk::gdk::Key::Down {
            browser.extend_selection(1);
            return glib::Propagation::Stop;
        }

        match (key, alt) {
            (gtk::gdk::Key::Left, true) => browser.back(),
            (gtk::gdk::Key::Right, true) => browser.forward(),
            (gtk::gdk::Key::Up, true) => browser.parent(),
            (gtk::gdk::Key::Home, true) => {
                browser.navigate(Location::local(home_directory()));
            }
            (gtk::gdk::Key::j | gtk::gdk::Key::Down, false) => {
                if view.view_mode() == BrowserMode::Columns || key == gtk::gdk::Key::j {
                    browser.move_selection(1)
                } else {
                    return glib::Propagation::Proceed;
                }
            }
            (gtk::gdk::Key::k | gtk::gdk::Key::Up, false) => {
                if view.view_mode() == BrowserMode::Columns || key == gtk::gdk::Key::k {
                    browser.move_selection(-1)
                } else {
                    return glib::Propagation::Proceed;
                }
            }
            (gtk::gdk::Key::h | gtk::gdk::Key::Left, false) => {
                if view.view_mode() == BrowserMode::Columns || key == gtk::gdk::Key::h {
                    view.navigate_left()
                } else {
                    return glib::Propagation::Proceed;
                }
            }
            (
                gtk::gdk::Key::l
                | gtk::gdk::Key::Right
                | gtk::gdk::Key::Return
                | gtk::gdk::Key::KP_Enter,
                false,
            ) => {
                if key == gtk::gdk::Key::Return
                    || key == gtk::gdk::Key::KP_Enter
                    || view.view_mode() == BrowserMode::Columns
                    || key == gtk::gdk::Key::l
                {
                    view.activate_focused()
                } else {
                    return glib::Propagation::Proceed;
                }
            }
            (gtk::gdk::Key::Escape, false) => browser.escape(),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);
}

fn visible_modal_layer(window: &gtk::ApplicationWindow) -> Option<gtk::Widget> {
    let overlay = window.child().and_downcast::<gtk::Overlay>()?;
    let mut child = overlay.first_child();
    while let Some(widget) = child {
        if widget.is_visible() && widget.has_css_class("app-modal-layer") {
            return Some(widget);
        }
        child = widget.next_sibling();
    }
    None
}

fn install_modal_focus_trap(window: &gtk::ApplicationWindow) {
    window.connect_focus_widget_notify(|window| {
        let Some(layer) = visible_modal_layer(window) else {
            return;
        };
        let focus_is_inside = gtk::prelude::RootExt::focus(window)
            .is_some_and(|focus| focus == layer || focus.is_ancestor(&layer));
        if !focus_is_inside {
            layer.grab_focus();
        }
    });
}

fn build_appearance_menu(
    view: &BrowserView,
    controller: &Rc<Browser>,
    preferences: Rc<super::theme::ThemeManager>,
    trails: Rc<Trails>,
    capture_view: Rc<dyn Fn() -> TrailViewState>,
) -> gtk::MenuButton {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.add_css_class("appearance-menu");
    append_menu_heading(&content, "VIEW");
    let current_mode = view.view_mode();
    let (list, list_check, _) = appearance_option(
        crate::assets::icons::LIST,
        "List",
        current_mode == BrowserMode::Columns,
        true,
    );
    let (grid, grid_check, _) = appearance_option(
        crate::assets::icons::GRID,
        "Grid",
        current_mode == BrowserMode::Grid,
        true,
    );
    let (explorer, explorer_check, _) = appearance_option(
        crate::assets::icons::ROWS,
        "Explorer",
        current_mode == BrowserMode::Explorer,
        true,
    );
    for (button, mode) in [
        (&list, BrowserMode::Columns),
        (&grid, BrowserMode::Grid),
        (&explorer, BrowserMode::Explorer),
    ] {
        let view = view.clone();
        let list_check = list_check.clone();
        let grid_check = grid_check.clone();
        let explorer_check = explorer_check.clone();
        let preferences = preferences.clone();
        let trails = trails.clone();
        let capture_view = capture_view.clone();
        let controller_for_mode = controller.clone();
        button.connect_clicked(move |_| {
            view.set_view_mode(mode);
            if !preferences.remember_folder_views() {
                preferences.set_browser_mode(mode);
            }
            list_check.set_visible(mode == BrowserMode::Columns);
            grid_check.set_visible(mode == BrowserMode::Grid);
            explorer_check.set_visible(mode == BrowserMode::Explorer);
            if preferences.remember_folder_views()
                && let Some(loc) = controller_for_mode.active_location()
            {
                crate::services::FolderViewStore::shared()
                    .set_mode(&loc.display_path(), trail_browser_mode(mode));
            }
            if let Err(error) = trails.update_active_view(capture_view()) {
                tracing::warn!(%error, "unable to save Trail view mode");
            }
        });
    }
    content.append(&list);
    content.append(&grid);
    content.append(&explorer);

    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    append_menu_heading(&content, "DENSITY");
    let current_density = preferences.browser_density();
    let (compact, compact_check, _) = appearance_option(
        crate::assets::icons::ROWS,
        "Compact",
        current_density == BrowserDensity::Compact,
        true,
    );
    let (airy, airy_check, _) = appearance_option(
        crate::assets::icons::ROWS,
        "Airy",
        current_density == BrowserDensity::Airy,
        true,
    );
    {
        let view = view.clone();
        let compact_check = compact_check.clone();
        let airy_check = airy_check.clone();
        let preferences = preferences.clone();
        let trails = trails.clone();
        let capture_view = capture_view.clone();
        let controller_for_compact = controller.clone();
        compact.connect_clicked(move |_| {
            view.set_density(BrowserDensity::Compact);
            if !preferences.remember_folder_views() {
                preferences.set_browser_density(BrowserDensity::Compact);
            }
            compact_check.set_visible(true);
            airy_check.set_visible(false);
            if preferences.remember_folder_views()
                && let Some(loc) = controller_for_compact.active_location()
            {
                crate::services::FolderViewStore::shared()
                    .set_density(&loc.display_path(), TrailBrowserDensity::Compact);
            }
            if let Err(error) = trails.update_active_view(capture_view()) {
                tracing::warn!(%error, "unable to save Trail density");
            }
        });
    }
    {
        let view = view.clone();
        let trails = trails.clone();
        let capture_view = capture_view.clone();
        let preferences = preferences.clone();
        let controller_for_airy = controller.clone();
        airy.connect_clicked(move |_| {
            view.set_density(BrowserDensity::Airy);
            if !preferences.remember_folder_views() {
                preferences.set_browser_density(BrowserDensity::Airy);
            }
            compact_check.set_visible(false);
            airy_check.set_visible(true);
            if preferences.remember_folder_views()
                && let Some(loc) = controller_for_airy.active_location()
            {
                crate::services::FolderViewStore::shared()
                    .set_density(&loc.display_path(), TrailBrowserDensity::Airy);
            }
            if let Err(error) = trails.update_active_view(capture_view()) {
                tracing::warn!(%error, "unable to save Trail density");
            }
        });
    }
    content.append(&compact);
    content.append(&airy);

    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let (hidden, hidden_check, hidden_icon) =
        appearance_option(crate::assets::icons::EYE_OFF, "Hidden files", false, true);
    let hidden_state = Rc::new(Cell::new(false));
    let weak_controller = Rc::downgrade(controller);
    let hidden_trails = trails.clone();
    let hidden_view = capture_view.clone();
    hidden.connect_clicked(move |_| {
        let shown = !hidden_state.get();
        hidden_state.set(shown);
        hidden_check.set_visible(shown);
        crate::assets::set_primary_icon(
            &hidden_icon,
            if shown {
                crate::assets::icons::EYE
            } else {
                crate::assets::icons::EYE_OFF
            },
        );
        if let Some(controller) = weak_controller.upgrade() {
            controller.toggle_hidden();
            if let Err(error) = hidden_trails.update_active_view(hidden_view()) {
                tracing::warn!(%error, "unable to save Trail hidden-file state");
            }
        }
    });
    content.append(&hidden);

    let popover = gtk::Popover::builder()
        .child(&content)
        .has_arrow(false)
        .halign(gtk::Align::End)
        .position(gtk::PositionType::Bottom)
        .build();
    popover.add_css_class("appearance-popover");
    let mode_view = view.clone();
    popover.connect_show(move |_| {
        let mode = mode_view.view_mode();
        list_check.set_visible(mode == BrowserMode::Columns);
        grid_check.set_visible(mode == BrowserMode::Grid);
        explorer_check.set_visible(mode == BrowserMode::Explorer);
    });
    let button = gtk::MenuButton::builder()
        .tooltip_text("Appearance")
        .popover(&popover)
        .build();
    let icon = crate::assets::text_icon(crate::assets::icons::LIST, 20);
    button.set_child(Some(&icon));
    button.add_css_class("header-action");
    button.connect_active_notify(move |button| {
        crate::assets::set_text_icon(
            &icon,
            if button.is_active() {
                crate::assets::icons::LIST_ACTIVE
            } else {
                crate::assets::icons::LIST
            },
        );
    });
    button
}

fn appearance_option(
    icon: &str,
    label: &str,
    checked: bool,
    sensitive: bool,
) -> (gtk::Button, gtk::Image, gtk::Image) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let check = crate::assets::primary_icon(crate::assets::icons::CHECK, 16);
    check.set_visible(checked);
    let option = crate::assets::primary_icon(icon, 17);
    let label = gtk::Label::new(Some(label));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    row.append(&option);
    row.append(&label);
    row.append(&check);
    let button = gtk::Button::builder()
        .child(&row)
        .sensitive(sensitive)
        .build();
    button.add_css_class("appearance-option");
    button.set_has_frame(false);
    (button, check, option)
}

fn show_settings(layer: &gtk::Box, button: &gtk::Button, root: &BlurBin) {
    root.set_blurred(true);
    layer.set_visible(true);
    layer.grab_focus();
    button.add_css_class("active");
}

fn append_menu_heading(container: &gtk::Box, text: &str) {
    let heading = gtk::Label::new(Some(text));
    heading.set_xalign(0.0);
    heading.add_css_class("menu-heading");
    container.append(&heading);
}

struct SidebarState {
    widget: gtk::Box,
    view: BrowserView,
    browser: Rc<Browser>,
    volume_monitor: gio::VolumeMonitor,
    place_order: RefCell<Vec<String>>,
    pinned_places: RefCell<Vec<(Location, String)>>,
    place_rows: RefCell<Vec<(Location, gtk::Button)>>,
    theme_manager: Rc<ThemeManager>,
    recent_folders: Rc<RefCell<crate::ui::recent_folders::RecentFolders>>,
    saved_searches: crate::services::saved_searches::Store,
    saved_revision: Cell<u64>,
    manage_saved_searches: RefCell<Option<Rc<dyn Fn()>>>,
}

struct SidebarView {
    widget: gtk::Widget,
    state: Rc<SidebarState>,
    handlers: RefCell<Vec<glib::SignalHandlerId>>,
    saved_updates: RefCell<Option<glib::SourceId>>,
}

impl SidebarView {
    fn disconnect(&self) {
        if let Some(source) = self.saved_updates.take() {
            source.remove();
        }
        for handler in self.handlers.take() {
            self.state.volume_monitor.disconnect(handler);
        }
    }
}

impl Drop for SidebarView {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl SidebarState {
    fn rebuild(self: &Rc<Self>) {
        while let Some(child) = self.widget.first_child() {
            self.widget.remove(&child);
        }
        self.place_rows.borrow_mut().clear();

        let pinned: Vec<_> = self
            .pinned_places
            .borrow()
            .iter()
            .filter(|(location, _)| !is_standard_place_location(location))
            .map(|(location, name)| (favorite_key(location), location.clone(), name.clone()))
            .collect();
        let order = {
            let mut order = self.place_order.borrow_mut();
            order.retain(|id| {
                !id.starts_with("hermes-pin:") || pinned.iter().any(|(key, _, _)| key == id)
            });
            for (key, _, _) in &pinned {
                if !order.contains(key) {
                    order.push(key.clone());
                }
            }
            order.clone()
        };
        self.append_heading("Favorites");
        for id in order {
            if let Some((_, location, name)) = pinned.iter().find(|(key, _, _)| *key == id) {
                self.append_pin_insertion_zone(Some(location.clone()), false);
                self.append_pinned_place(name, location.clone());
            } else {
                match id.as_str() {
                    "home" => self.append_reorderable_place(
                        "home",
                        crate::assets::icons::HOME,
                        "Home",
                        Location::uri("home:///"),
                    ),
                    "trash" => self.append_trash_place(),
                    id => {
                        if let Some((icon, name, directory)) = standard_place(id)
                            && let Some(path) = glib::user_special_dir(directory).filter(|path| {
                                should_show_standard_place(id, path, &home_directory())
                            })
                        {
                            self.append_reorderable_place(id, icon, name, Location::local(path));
                        }
                    }
                }
            }
        }
        self.append_pin_insertion_zone(None, false);

        if self.theme_manager.show_recent_folders() {
            let folders: Vec<_> = self.recent_folders.borrow().iter().cloned().collect();
            if !folders.is_empty() {
                self.append_separator();
                self.append_heading("Recent folders");
                for location in folders {
                    self.append_recent_folder_place(&location);
                }
            }
        }

        if self.theme_manager.show_recent_files() {
            self.append_separator();
            self.append_heading("Recent");
            self.append_recent_place("Today", "modified:today");
            self.append_recent_place("Yesterday", "modified:yesterday");
        }

        if self.theme_manager.show_smart_folders() {
            self.append_smart_folders();
        } else {
            self.saved_revision.set(self.saved_searches.revision());
        }

        let volumes = self.volume_monitor.volumes();
        let mounts: Vec<_> = self
            .volume_monitor
            .mounts()
            .into_iter()
            .filter(|mount| !mount.is_shadowed() && mount.volume().is_none())
            .collect();
        if !volumes.is_empty() || !mounts.is_empty() {
            self.append_separator();
            self.append_heading("Devices");
            for volume in volumes {
                self.append_volume(volume);
            }
            for mount in mounts {
                self.append_standalone_mount(mount);
            }
        }
        self.sync_active_place();
    }

    fn pin_location(self: &Rc<Self>, location: Location, name: String) {
        self.pin_locations(vec![(location, name)]);
    }

    fn pin_locations(self: &Rc<Self>, folders: Vec<(Location, String)>) {
        self.pin_locations_before(folders, None);
    }

    fn pin_locations_before(
        self: &Rc<Self>,
        folders: Vec<(Location, String)>,
        before: Option<Location>,
    ) {
        let mut places = self.pinned_places.borrow_mut();
        let folders = folders
            .into_iter()
            .filter(|(location, _)| !is_standard_place_location(location))
            .collect();
        let folders: Vec<_> = folders;
        let keys: Vec<_> = folders
            .iter()
            .map(|(location, _)| favorite_key(location))
            .collect();
        if keys.is_empty()
            || before
                .as_ref()
                .is_some_and(|location| keys.contains(&favorite_key(location)))
        {
            return;
        }
        if insert_pinned_places(&mut places, folders, before.as_ref()) {
            save_pinned_places(places.clone());
        }
        drop(places);
        {
            let mut order = self.place_order.borrow_mut();
            order.retain(|key| !keys.contains(key));
            let index = before
                .as_ref()
                .and_then(|location| {
                    let target = favorite_key(location);
                    order.iter().position(|key| *key == target)
                })
                .unwrap_or(order.len());
            order.splice(index..index, keys);
            save_place_order(order.clone());
        }
        self.rebuild();
    }

    fn append_pin_insertion_zone(self: &Rc<Self>, before: Option<Location>, empty: bool) {
        let zone = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        if empty {
            zone.add_css_class("sidebar-pin-drop-zone");
            zone.set_size_request(-1, 56);
            zone.append(&crate::assets::primary_icon(crate::assets::icons::PIN, 14));
            let label = gtk::Label::new(Some("Drop folders here to pin"));
            label.set_xalign(0.0);
            label.set_wrap(true);
            zone.append(&label);
        } else {
            zone.add_css_class("sidebar-pin-insertion-zone");
            zone.set_size_request(-1, 10);
        }
        zone.set_tooltip_text(Some("Drop folders here to add or arrange pins"));
        let drop = gtk::DropTarget::new(
            gtk::gdk::FileList::static_type(),
            gtk::gdk::DragAction::COPY,
        );
        drop.connect_enter(|target, _, _| pin_drop_action(target));
        drop.connect_motion(|target, _, _| pin_drop_action(target));
        drop.connect_accept(|_, offered| {
            tracing::info!(formats = %offered.formats().to_string(), actions = ?offered.actions(), "pin drop offered");
            (offered.formats().contains_type(gtk::gdk::FileList::static_type())
                || offered.formats().contain_mime_type("text/uri-list"))
                && !preferred_pin_drop_action(offered.actions(), offered.drag().is_some()).is_empty()
        });
        let weak_state = Rc::downgrade(self);
        let before_files = before.clone();
        drop.connect_drop(move |_, value, _, _| {
            let Some(sources) = super::browser::locations_from_file_list_value(value) else {
                tracing::warn!("pin drop had no file locations");
                return false;
            };
            tracing::info!(sources = ?sources, "pin drop received");
            let weak_state = weak_state.clone();
            let before = before_files.clone();
            glib::MainContext::default().spawn_local(async move {
                let folders = dropped_folder_bookmarks(sources).await;
                tracing::info!(folders = ?folders, "pin drop folders resolved");
                if let Some(state) = weak_state.upgrade() {
                    state.pin_locations_before(folders, before);
                }
            });
            true
        });
        zone.add_controller(drop);
        let reorder = gtk::DropTarget::new(String::static_type(), gtk::gdk::DragAction::MOVE);
        reorder.connect_accept(|_, offered| sidebar_reorder_formats(&offered.formats()));
        let weak_state = Rc::downgrade(self);
        reorder.connect_drop(move |_, value, _, _| {
            let Ok(source) = value.get::<String>() else {
                return false;
            };
            let Some(uri) = source.strip_prefix("hermes-pin:") else {
                return false;
            };
            let location = super::browser::location_for_gio_file(&gio::File::for_uri(uri));
            let Some(state) = weak_state.upgrade() else {
                return false;
            };
            let folder = state
                .pinned_places
                .borrow()
                .iter()
                .find(|(pinned, _)| pinned == &location)
                .cloned();
            let Some(folder) = folder else {
                return false;
            };
            state.pin_locations_before(vec![folder], before.clone());
            true
        });
        zone.add_controller(reorder);
        self.widget.append(&zone);
    }

    fn install_file_drop_target(&self, row: &gtk::Button, destination: Location) {
        let actions = if destination.uri_value() == Some("trash:///") {
            gtk::gdk::DragAction::MOVE
        } else {
            gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE
        };
        let drop = gtk::DropTarget::new(gtk::gdk::FileList::static_type(), actions);
        let entered_destination = destination.clone();
        drop.connect_enter(move |target, _, _| {
            if let Some(widget) = target.widget() {
                widget.add_css_class("drop-destination");
            }
            sidebar_drop_action(target, &entered_destination)
        });
        let hovered_destination = destination.clone();
        drop.connect_motion(move |target, _, _| {
            if let Some(widget) = target.widget() {
                widget.add_css_class("drop-destination");
            }
            sidebar_drop_action(target, &hovered_destination)
        });
        drop.connect_leave(|target| {
            if let Some(widget) = target.widget() {
                widget.remove_css_class("drop-destination");
            }
        });
        let view = self.view.clone();
        drop.connect_drop(move |target, value, _, _| {
            if let Some(widget) = target.widget() {
                widget.remove_css_class("drop-destination");
            }
            let Some(sources) = super::browser::locations_from_file_list_value(value) else {
                return false;
            };
            view.drop_sidebar_files(
                destination.clone(),
                sources,
                sidebar_drop_action(target, &destination),
            )
        });
        row.add_controller(drop);
    }

    fn unpin_location(self: &Rc<Self>, location: &Location) {
        if remove_pinned_place(&mut self.pinned_places.borrow_mut(), location) {
            save_pinned_places(self.pinned_places.borrow().clone());
            let removed = favorite_key(location);
            self.place_order.borrow_mut().retain(|key| *key != removed);
            save_place_order(self.place_order.borrow().clone());
            self.rebuild();
        }
    }

    fn sync_active_place(&self) {
        let active = self.browser.active_location();
        let rows = self.place_rows.borrow();
        let selected = rows
            .iter()
            .position(|(location, row)| {
                active.as_ref() == Some(location) && row.has_css_class("active")
            })
            .or_else(|| {
                rows.iter()
                    .position(|(location, _)| active.as_ref() == Some(location))
            });
        for (index, (_, row)) in rows.iter().enumerate() {
            if selected == Some(index) {
                row.add_css_class("active");
            } else {
                row.remove_css_class("active");
            }
        }
    }

    fn append_trash_place(self: &Rc<Self>) {
        let location = Location::uri("trash:///");
        let row = sidebar_button(crate::assets::icons::TRASH, "Trash");
        row.add_css_class("reorderable");
        row.set_cursor_from_name(Some("grab"));
        row.set_tooltip_text(Some("trash:///"));
        self.install_file_drop_target(&row, location.clone());
        self.place_rows
            .borrow_mut()
            .push((location.clone(), row.clone()));
        let weak_browser = Rc::downgrade(&self.browser);
        let sidebar = self.widget.clone();
        let selected_row = row.clone();
        row.connect_clicked(move |_| {
            select_sidebar_row(&sidebar, &selected_row);
            if let Some(browser) = weak_browser.upgrade() {
                browser.navigate(location.clone());
            }
        });

        let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
        menu.add_css_class("folder-context-menu");
        let properties = sidebar_context_option(crate::assets::icons::INFO, "Properties", false);
        let empty = sidebar_context_option(crate::assets::icons::TRASH, "Empty Trash…", true);
        empty.add_css_class("danger");
        menu.append(&properties);
        menu.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        menu.append(&empty);
        let popover = gtk::Popover::builder()
            .child(&menu)
            .autohide(true)
            .has_arrow(false)
            .build();
        popover.add_css_class("folder-context-popover");
        popover.set_parent(&row);
        let properties_popover = popover.downgrade();
        let properties_view = self.view.clone();
        properties.connect_clicked(move |_| {
            if let Some(popover) = properties_popover.upgrade() {
                popover.popdown();
            }
            properties_view.show_location_properties(&Location::uri("trash:///"));
        });
        let empty_popover = popover.downgrade();
        let empty_view = self.view.clone();
        empty.connect_clicked(move |_| {
            if let Some(popover) = empty_popover.upgrade() {
                popover.popdown();
            }
            empty_view.confirm_empty_trash();
        });
        let context = gtk::GestureClick::new();
        context.set_button(3);
        let weak_popover = popover.downgrade();
        context.connect_pressed(move |gesture, _, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let Some(popover) = weak_popover.upgrade() else {
                return;
            };
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
                x.round() as i32,
                y.round() as i32,
                1,
                1,
            )));
            popover.popup();
        });
        row.add_controller(context);
        self.install_reorder_controllers(&row, "trash");
        self.widget.append(&row);
    }

    fn install_reorder_controllers(self: &Rc<Self>, row: &gtk::Button, id: &str) {
        let drag = gtk::DragSource::builder()
            .actions(gtk::gdk::DragAction::MOVE)
            .build();
        let source_id = id.to_owned();
        drag.connect_prepare(move |_, _, _| {
            Some(gtk::gdk::ContentProvider::for_value(&source_id.to_value()))
        });
        let dragged_row = row.clone();
        drag.connect_drag_begin(move |_, _| {
            dragged_row.add_css_class("dragging");
            dragged_row.set_cursor_from_name(Some("grabbing"));
        });
        let dragged_row = row.clone();
        drag.connect_drag_end(move |_, _, _| {
            dragged_row.remove_css_class("dragging");
            dragged_row.set_cursor_from_name(Some("grab"));
        });
        row.add_controller(drag);

        let drop = gtk::DropTarget::new(String::static_type(), gtk::gdk::DragAction::MOVE);
        drop.connect_accept(|_, offered| sidebar_reorder_formats(&offered.formats()));
        let weak_state = Rc::downgrade(self);
        let target_row = row.clone();
        let target_id = id.to_owned();
        drop.connect_drop(move |_, value, _, y| {
            let Ok(source) = value.get::<String>() else {
                return false;
            };
            let after = y >= f64::from(target_row.height()) / 2.0;
            if let Some(state) = weak_state.upgrade() {
                return state.reorder_place(&source, &target_id, after);
            }
            false
        });
        row.add_controller(drop);
    }

    fn append_reorderable_place(
        self: &Rc<Self>,
        id: &str,
        icon: &str,
        name: &str,
        location: Location,
    ) {
        let row = sidebar_button(icon, name);
        row.add_css_class("reorderable");
        row.set_cursor_from_name(Some("grab"));
        row.set_tooltip_text(Some(&location.display_path()));
        self.install_file_drop_target(&row, location.clone());
        self.place_rows
            .borrow_mut()
            .push((location.clone(), row.clone()));
        let weak_browser = Rc::downgrade(&self.browser);
        let sidebar = self.widget.clone();
        let selected_row = row.clone();
        let click_location = location.clone();
        row.connect_clicked(move |_| {
            select_sidebar_row(&sidebar, &selected_row);
            if let Some(browser) = weak_browser.upgrade() {
                browser.navigate(click_location.clone());
            }
        });

        let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
        menu.add_css_class("folder-context-menu");
        let properties = sidebar_context_option(crate::assets::icons::INFO, "Properties", false);
        menu.append(&properties);
        let popover = gtk::Popover::builder()
            .child(&menu)
            .autohide(true)
            .has_arrow(false)
            .build();
        popover.add_css_class("folder-context-popover");
        popover.set_parent(&row);
        let properties_view = self.view.clone();
        let properties_popover = popover.downgrade();
        properties.connect_clicked(move |_| {
            if let Some(popover) = properties_popover.upgrade() {
                popover.popdown();
            }
            properties_view.show_location_properties(&location);
        });
        let context = gtk::GestureClick::new();
        context.set_button(3);
        let weak_popover = popover.downgrade();
        context.connect_pressed(move |gesture, _, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let Some(popover) = weak_popover.upgrade() else {
                return;
            };
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
                x.round() as i32,
                y.round() as i32,
                1,
                1,
            )));
            popover.popup();
        });
        row.add_controller(context);

        self.install_reorder_controllers(&row, id);
        self.widget.append(&row);
    }

    fn append_recent_place(&self, name: &str, query: &'static str) {
        let row = sidebar_button(crate::assets::icons::DOCUMENTS, name);
        row.set_tooltip_text(Some(&format!("Files {query}")));
        let sidebar = self.widget.clone();
        let selected_row = row.clone();
        let view = self.view.clone();
        row.connect_clicked(move |_| {
            select_sidebar_row(&sidebar, &selected_row);
            let uri = format!("search://{query}");
            view.navigate_location(Location::uri(&uri));
        });
        self.widget.append(&row);
    }

    fn reorder_place(self: &Rc<Self>, source: &str, target: &str, after: bool) -> bool {
        let changed = reorder_places(&mut self.place_order.borrow_mut(), source, target, after);
        if changed {
            save_place_order(self.place_order.borrow().clone());
            self.rebuild();
        }
        changed
    }

    fn append_separator(&self) {
        let separator = gtk::Separator::new(gtk::Orientation::Horizontal);
        separator.add_css_class("sidebar-separator");
        self.widget.append(&separator);
    }

    fn append_heading(&self, text: &str) {
        let heading = gtk::Label::new(Some(text));
        heading.add_css_class("sidebar-heading");
        heading.set_xalign(0.0);
        self.widget.append(&heading);
    }

    #[expect(
        deprecated,
        reason = "GTK 4.10 dialog replacement is unavailable in the supported runtime"
    )]
    fn append_volume(&self, volume: gio::Volume) {
        let name = volume.name().to_string();
        let row = sidebar_button(crate::assets::icons::HARD_DRIVE, &name);
        row.set_tooltip_text(Some(&name));
        if let Some(mount) = volume.get_mount() {
            let root = mount.root();
            let location = root
                .path()
                .map(Location::local)
                .unwrap_or_else(|| Location::uri(root.uri()));
            self.install_file_drop_target(&row, location.clone());
            self.place_rows.borrow_mut().push((location, row.clone()));

            // Fetch free space asynchronously without blocking the sidebar rebuild.
            let weak_row = row.downgrade();
            let drive_name = name.clone();
            glib::MainContext::default().spawn_local(async move {
                let info = root
                    .query_filesystem_info_future(
                        "filesystem::free,filesystem::size",
                        glib::Priority::LOW,
                    )
                    .await;
                if let Ok(info) = info
                    && let Some(row) = weak_row.upgrade()
                {
                    let free = info.attribute_uint64("filesystem::free");
                    let size = info.attribute_uint64("filesystem::size");
                    if size > 0 {
                        let free_text = format!("{} free", super::formatting::format_size(free));
                        let tip = format!("{drive_name} · {free_text}");
                        row.set_tooltip_text(Some(&tip));
                        if let Some(content) = row.child().and_downcast::<gtk::Box>() {
                            let badge = gtk::Label::new(Some(&super::formatting::format_size(free)));
                            badge.add_css_class("sidebar-drive-space");
                            badge.set_halign(gtk::Align::End);
                            badge.set_valign(gtk::Align::Center);
                            // Insert before any eject button so eject stays rightmost.
                            if let Some(last) = content.last_child()
                                && last.has_css_class("sidebar-eject-btn")
                            {
                                let prev = last.prev_sibling();
                                content.insert_child_after(&badge, prev.as_ref());
                            } else {
                                content.append(&badge);
                            }
                        }
                    }
                }
            });
        } else {
            row.add_css_class("drive-unmounted");
            row.set_tooltip_text(Some(&format!("{name} (not mounted — click to mount)")));
        }
        let weak_browser = Rc::downgrade(&self.browser);
        let sidebar = self.widget.clone();
        let selected_row = row.clone();
        let click_volume = volume.clone();
        row.connect_clicked(move |button| {
            select_sidebar_row(&sidebar, &selected_row);
            let Some(browser) = weak_browser.upgrade() else {
                return;
            };
            if let Some(mount) = click_volume.get_mount() {
                navigate_to_gio_file(&browser, &mount.root());
                return;
            }

            let window = button.root().and_downcast::<gtk::Window>();
            let operation = gtk::MountOperation::new(window.as_ref());
            let volume = click_volume.clone();
            glib::MainContext::default().spawn_local(async move {
                match volume
                    .mount_future(gio::MountMountFlags::NONE, Some(&operation))
                    .await
                {
                    Ok(()) => {
                        if let Some(mount) = volume.get_mount() {
                            navigate_to_gio_file(&browser, &mount.root());
                        }
                    }
                    Err(error) => {
                        let dialog = gtk::AlertDialog::builder()
                            .modal(true)
                            .message("Unable to mount volume")
                            .detail(error.to_string())
                            .build();
                        dialog.show(window.as_ref());
                    }
                }
            });
        });
        let can_eject = volume.can_eject()
            || volume
                .get_mount()
                .as_ref()
                .is_some_and(|mount| mount.can_eject());
        let can_unmount = volume
            .get_mount()
            .as_ref()
            .is_some_and(|mount| mount.can_unmount());
        if can_eject || can_unmount {
            if let Some(content) = row.child().and_downcast::<gtk::Box>() {
                let eject_btn = gtk::Button::builder()
                    .has_frame(false)
                    .valign(gtk::Align::Center)
                    .halign(gtk::Align::End)
                    .tooltip_text(if can_eject {
                        "Eject drive"
                    } else {
                        "Unmount drive"
                    })
                    .build();
                eject_btn.set_cursor_from_name(Some("pointer"));
                eject_btn.add_css_class("sidebar-eject-btn");
                let eject_icon = crate::assets::primary_icon(crate::assets::icons::EJECT, 14);
                eject_btn.set_child(Some(&eject_icon));
                content.append(&eject_btn);

                let volume_action = volume.clone();
                let eject_row = row.clone();
                let btn_weak = eject_btn.downgrade();
                eject_btn.connect_clicked(move |_| {
                    let Some(btn) = btn_weak.upgrade() else {
                        return;
                    };
                    btn.set_sensitive(false);
                    btn.add_css_class("busy");
                    let Some(window) = eject_row.root().and_downcast::<gtk::Window>() else {
                        return;
                    };
                    let volume = volume_action.clone();
                    let btn_for_done = btn.clone();
                    let window_for_err = window.clone();
                    glib::MainContext::default().spawn_local(async move {
                        let result = if can_eject {
                            if volume.can_eject() {
                                volume
                                    .eject_with_operation_future(
                                        gio::MountUnmountFlags::NONE,
                                        None::<&gio::MountOperation>,
                                    )
                                    .await
                            } else if let Some(mount) = volume.get_mount() {
                                mount
                                    .eject_with_operation_future(
                                        gio::MountUnmountFlags::NONE,
                                        None::<&gio::MountOperation>,
                                    )
                                    .await
                            } else {
                                btn_for_done.remove_css_class("busy");
                                btn_for_done.set_sensitive(true);
                                return;
                            }
                        } else if let Some(mount) = volume.get_mount() {
                            mount
                                .unmount_with_operation_future(
                                    gio::MountUnmountFlags::NONE,
                                    None::<&gio::MountOperation>,
                                )
                                .await
                        } else {
                            btn_for_done.remove_css_class("busy");
                            btn_for_done.set_sensitive(true);
                            return;
                        };
                        btn_for_done.remove_css_class("busy");
                        btn_for_done.set_sensitive(true);
                        if let Err(error) = result {
                            let error_dialog = gtk::AlertDialog::builder()
                                .modal(true)
                                .message("Unable to disconnect drive")
                                .detail(error.to_string())
                                .build();
                            error_dialog.show(Some(&window_for_err));
                        }
                    });
                });
            }

            let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
            menu.add_css_class("folder-context-menu");
            let action_name = if can_eject { "Eject…" } else { "Unmount…" };
            let action =
                sidebar_context_option(crate::assets::icons::HARD_DRIVE, action_name, true);
            menu.append(&action);
            let popover = gtk::Popover::builder()
                .child(&menu)
                .autohide(true)
                .has_arrow(false)
                .build();
            popover.add_css_class("folder-context-popover");
            popover.set_parent(&row);
            let weak_popover = popover.downgrade();
            let volume_action = volume.clone();
            let row_action = row.clone();
            action.connect_clicked(move |_| {
                if let Some(popover) = weak_popover.upgrade() {
                    popover.popdown();
                }
                let Some(window) = row_action.root().and_downcast::<gtk::Window>() else {
                    return;
                };
                let title = if can_eject {
                    "Eject drive?"
                } else {
                    "Unmount drive?"
                };
                let dialog = gtk::Dialog::builder()
                    .transient_for(&window)
                    .modal(true)
                    .title(title)
                    .build();
                dialog.add_css_class("drive-confirm-dialog");
                let content = dialog.content_area();
                content.add_css_class("drive-confirm-content");
                let message = gtk::Label::new(Some(&format!(
                    "{} will be disconnected from Hermes.",
                    volume_action.name()
                )));
                message.set_wrap(true);
                message.set_xalign(0.0);
                content.append(&message);
                dialog.add_button("Cancel", gtk::ResponseType::Cancel);
                let confirm = dialog.add_button(
                    if can_eject { "Eject" } else { "Unmount" },
                    gtk::ResponseType::Accept,
                );
                confirm.add_css_class("suggested-action");
                let volume = volume_action.clone();
                let dialog_window = window.clone();
                dialog.connect_response(move |dialog, response| {
                    if response != gtk::ResponseType::Accept {
                        dialog.close();
                        return;
                    }
                    dialog.close();
                    let volume = volume.clone();
                    let dialog_window = dialog_window.clone();
                    glib::MainContext::default().spawn_local(async move {
                        let result = if can_eject {
                            if volume.can_eject() {
                                volume
                                    .eject_with_operation_future(
                                        gio::MountUnmountFlags::NONE,
                                        None::<&gio::MountOperation>,
                                    )
                                    .await
                            } else if let Some(mount) = volume.get_mount() {
                                mount
                                    .eject_with_operation_future(
                                        gio::MountUnmountFlags::NONE,
                                        None::<&gio::MountOperation>,
                                    )
                                    .await
                            } else {
                                return;
                            }
                        } else if let Some(mount) = volume.get_mount() {
                            mount
                                .unmount_with_operation_future(
                                    gio::MountUnmountFlags::NONE,
                                    None::<&gio::MountOperation>,
                                )
                                .await
                        } else {
                            return;
                        };
                        if let Err(error) = result {
                            let error_dialog = gtk::AlertDialog::builder()
                                .modal(true)
                                .message("Unable to disconnect drive")
                                .detail(error.to_string())
                                .build();
                            error_dialog.show(Some(&dialog_window));
                        }
                    });
                });
                dialog.present();
            });
            let context = gtk::GestureClick::new();
            context.set_button(3);
            let weak_popover = popover.downgrade();
            context.connect_pressed(move |gesture, _, x, y| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                if let Some(popover) = weak_popover.upgrade() {
                    popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
                        x.round() as i32,
                        y.round() as i32,
                        1,
                        1,
                    )));
                    popover.popup();
                }
            });
            row.add_controller(context);
        }
        self.widget.append(&row);
    }

    #[expect(
        deprecated,
        reason = "GTK 4.10 dialog replacement is unavailable in the supported runtime"
    )]
    fn append_standalone_mount(&self, mount: gio::Mount) {
        let name = mount.name().to_string();
        let root = mount.root();
        let location = root
            .path()
            .map(Location::local)
            .unwrap_or_else(|| Location::uri(root.uri()));
        let row = sidebar_button(crate::assets::icons::HARD_DRIVE, &name);
        row.set_tooltip_text(Some(&name));
        self.install_file_drop_target(&row, location.clone());
        self.place_rows
            .borrow_mut()
            .push((location.clone(), row.clone()));

        let weak_row = row.downgrade();
        let drive_name = name.clone();
        let root_for_info = root.clone();
        glib::MainContext::default().spawn_local(async move {
            let info = root_for_info
                .query_filesystem_info_future(
                    "filesystem::free,filesystem::size",
                    glib::Priority::LOW,
                )
                .await;
            if let Ok(info) = info
                && let Some(row) = weak_row.upgrade()
            {
                let free = info.attribute_uint64("filesystem::free");
                let size = info.attribute_uint64("filesystem::size");
                if size > 0 {
                    let free_text = format!("{} free", super::formatting::format_size(free));
                    row.set_tooltip_text(Some(&format!("{drive_name} · {free_text}")));
                    if let Some(content) = row.child().and_downcast::<gtk::Box>() {
                        let badge =
                            gtk::Label::new(Some(&super::formatting::format_size(free)));
                        badge.add_css_class("sidebar-drive-space");
                        badge.set_halign(gtk::Align::End);
                        badge.set_valign(gtk::Align::Center);
                        if let Some(last) = content.last_child()
                            && last.has_css_class("sidebar-eject-btn")
                        {
                            let prev = last.prev_sibling();
                            content.insert_child_after(&badge, prev.as_ref());
                        } else {
                            content.append(&badge);
                        }
                    }
                }
            }
        });

        let weak_browser = Rc::downgrade(&self.browser);
        let sidebar = self.widget.clone();
        let selected_row = row.clone();
        let click_root = root.clone();
        row.connect_clicked(move |_| {
            select_sidebar_row(&sidebar, &selected_row);
            if let Some(browser) = weak_browser.upgrade() {
                navigate_to_gio_file(&browser, &click_root);
            }
        });

        let can_eject = mount.can_eject();
        let can_unmount = mount.can_unmount();
        if can_eject || can_unmount {
            if let Some(content) = row.child().and_downcast::<gtk::Box>() {
                let eject_btn = gtk::Button::builder()
                    .has_frame(false)
                    .valign(gtk::Align::Center)
                    .halign(gtk::Align::End)
                    .tooltip_text(if can_eject {
                        "Eject mount"
                    } else {
                        "Unmount"
                    })
                    .build();
                eject_btn.set_cursor_from_name(Some("pointer"));
                eject_btn.add_css_class("sidebar-eject-btn");
                let eject_icon = crate::assets::primary_icon(crate::assets::icons::EJECT, 14);
                eject_btn.set_child(Some(&eject_icon));
                content.append(&eject_btn);

                let mount_action = mount.clone();
                let eject_row = row.clone();
                let btn_weak = eject_btn.downgrade();
                eject_btn.connect_clicked(move |_| {
                    let Some(btn) = btn_weak.upgrade() else {
                        return;
                    };
                    btn.set_sensitive(false);
                    btn.add_css_class("busy");
                    let Some(window) = eject_row.root().and_downcast::<gtk::Window>() else {
                        return;
                    };
                    let mount = mount_action.clone();
                    let btn_for_done = btn.clone();
                    glib::MainContext::default().spawn_local(async move {
                        let result = if can_eject {
                            mount
                                .eject_with_operation_future(
                                    gio::MountUnmountFlags::NONE,
                                    None::<&gio::MountOperation>,
                                )
                                .await
                        } else {
                            mount
                                .unmount_with_operation_future(
                                    gio::MountUnmountFlags::NONE,
                                    None::<&gio::MountOperation>,
                                )
                                .await
                        };
                        btn_for_done.remove_css_class("busy");
                        btn_for_done.set_sensitive(true);
                        if let Err(error) = result {
                            let error_dialog = gtk::AlertDialog::builder()
                                .modal(true)
                                .message("Unable to disconnect mount")
                                .detail(error.to_string())
                                .build();
                            error_dialog.show(Some(&window));
                        }
                    });
                });
            }
        }

        let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
        menu.add_css_class("folder-context-menu");
        let popover = gtk::Popover::builder()
            .child(&menu)
            .autohide(true)
            .has_arrow(false)
            .build();
        popover.add_css_class("folder-context-popover");
        popover.set_parent(&row);

        if can_eject || can_unmount {
            let action_name = if can_eject { "Eject…" } else { "Unmount…" };
            let action =
                sidebar_context_option(crate::assets::icons::HARD_DRIVE, action_name, true);
            menu.append(&action);
            let weak_popover = popover.downgrade();
            let mount_action = mount.clone();
            let row_action = row.clone();
            action.connect_clicked(move |_| {
                if let Some(popover) = weak_popover.upgrade() {
                    popover.popdown();
                }
                let Some(window) = row_action.root().and_downcast::<gtk::Window>() else {
                    return;
                };
                let title = if can_eject {
                    "Eject mount?"
                } else {
                    "Unmount?"
                };
                let dialog = gtk::Dialog::builder()
                    .transient_for(&window)
                    .modal(true)
                    .title(title)
                    .build();
                dialog.add_css_class("drive-confirm-dialog");
                let content = dialog.content_area();
                content.add_css_class("drive-confirm-content");
                let message = gtk::Label::new(Some(&format!(
                    "{} will be disconnected from Hermes.",
                    mount_action.name()
                )));
                message.set_wrap(true);
                message.set_xalign(0.0);
                content.append(&message);
                dialog.add_button("Cancel", gtk::ResponseType::Cancel);
                let confirm = dialog.add_button(
                    if can_eject { "Eject" } else { "Unmount" },
                    gtk::ResponseType::Accept,
                );
                confirm.add_css_class("suggested-action");
                let mount = mount_action.clone();
                let dialog_window = window.clone();
                dialog.connect_response(move |dialog, response| {
                    if response != gtk::ResponseType::Accept {
                        dialog.close();
                        return;
                    }
                    dialog.close();
                    let mount = mount.clone();
                    let dialog_window = dialog_window.clone();
                    glib::MainContext::default().spawn_local(async move {
                        let result = if can_eject {
                            mount
                                .eject_with_operation_future(
                                    gio::MountUnmountFlags::NONE,
                                    None::<&gio::MountOperation>,
                                )
                                .await
                        } else {
                            mount
                                .unmount_with_operation_future(
                                    gio::MountUnmountFlags::NONE,
                                    None::<&gio::MountOperation>,
                                )
                                .await
                        };
                        if let Err(error) = result {
                            let error_dialog = gtk::AlertDialog::builder()
                                .modal(true)
                                .message("Unable to disconnect mount")
                                .detail(error.to_string())
                                .build();
                            error_dialog.show(Some(&dialog_window));
                        }
                    });
                });
                dialog.present();
            });
        }

        let properties = sidebar_context_option(crate::assets::icons::INFO, "Properties", true);
        menu.append(&properties);
        let weak_popover_props = popover.downgrade();
        let properties_view = self.view.clone();
        let props_location = location.clone();
        properties.connect_clicked(move |_| {
            if let Some(popover) = weak_popover_props.upgrade() {
                popover.popdown();
            }
            properties_view.show_location_properties(&props_location);
        });

        let context = gtk::GestureClick::new();
        context.set_button(3);
        let weak_popover = popover.downgrade();
        context.connect_pressed(move |gesture, _, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let Some(popover) = weak_popover.upgrade() {
                popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
                    x.round() as i32,
                    y.round() as i32,
                    1,
                    1,
                )));
                popover.popup();
            }
        });
        row.add_controller(context);
        self.widget.append(&row);
    }

    fn append_pinned_place(self: &Rc<Self>, name: &str, location: Location) {
        let row = self.append_place(crate::assets::icons::FOLDER, name, location.clone());
        row.add_css_class("reorderable");
        row.set_cursor_from_name(Some("grab"));
        self.install_reorder_controllers(&row, &favorite_key(&location));
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
        menu.add_css_class("folder-context-menu");
        let unpin = sidebar_context_option(crate::assets::icons::PIN, "Unpin", false);
        let properties = sidebar_context_option(crate::assets::icons::INFO, "Properties", false);
        menu.append(&unpin);
        menu.append(&properties);
        let popover = gtk::Popover::builder()
            .child(&menu)
            .autohide(true)
            .has_arrow(false)
            .build();
        popover.add_css_class("folder-context-popover");
        popover.set_parent(&row);

        let weak_state = Rc::downgrade(self);
        let unpinned_location = location.clone();
        let unpin_popover = popover.downgrade();
        unpin.connect_clicked(move |_| {
            if let Some(popover) = unpin_popover.upgrade() {
                popover.popdown();
            }
            if let Some(state) = weak_state.upgrade() {
                state.unpin_location(&unpinned_location);
            }
        });
        let properties_view = self.view.clone();
        let properties_location = location;
        let properties_popover = popover.downgrade();
        properties.connect_clicked(move |_| {
            if let Some(popover) = properties_popover.upgrade() {
                popover.popdown();
            }
            properties_view.show_location_properties(&properties_location);
        });
        let context = gtk::GestureClick::new();
        context.set_button(3);
        let weak_popover = popover.downgrade();
        context.connect_pressed(move |gesture, _, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let Some(popover) = weak_popover.upgrade() else {
                return;
            };
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
                x.round() as i32,
                y.round() as i32,
                1,
                1,
            )));
            popover.popup();
        });
        row.add_controller(context);
    }

    fn append_recent_folder_place(self: &Rc<Self>, location: &Location) {
        let name = location.display_name();
        let row = self.append_place(crate::assets::icons::FOLDER, &name, location.clone());
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
        menu.add_css_class("folder-context-menu");

        let pin = sidebar_context_option(crate::assets::icons::PIN, "Pin to sidebar", false);
        let remove = sidebar_context_option(crate::assets::icons::X, "Remove from recent", false);
        let clear = sidebar_context_option(crate::assets::icons::TRASH, "Clear all recent", true);
        clear.add_css_class("danger");
        let properties = sidebar_context_option(crate::assets::icons::INFO, "Properties", false);

        menu.append(&pin);
        menu.append(&remove);
        menu.append(&clear);
        menu.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        menu.append(&properties);

        let popover = gtk::Popover::builder()
            .child(&menu)
            .autohide(true)
            .has_arrow(false)
            .build();
        popover.add_css_class("folder-context-popover");
        popover.set_parent(&row);

        let weak_state = Rc::downgrade(self);
        let recent_location = location.clone();
        let pin_name = name.clone();
        let pin_popover = popover.downgrade();
        pin.connect_clicked(move |_| {
            if let Some(popover) = pin_popover.upgrade() {
                popover.popdown();
            }
            if let Some(state) = weak_state.upgrade() {
                state.pin_location(recent_location.clone(), pin_name.clone());
            }
        });

        let weak_state = Rc::downgrade(self);
        let remove_location = location.clone();
        let remove_popover = popover.downgrade();
        remove.connect_clicked(move |_| {
            if let Some(popover) = remove_popover.upgrade() {
                popover.popdown();
            }
            if let Some(state) = weak_state.upgrade() {
                state.recent_folders.borrow_mut().remove(&remove_location);
                state.rebuild();
            }
        });

        let weak_state = Rc::downgrade(self);
        let clear_popover = popover.downgrade();
        clear.connect_clicked(move |_| {
            if let Some(popover) = clear_popover.upgrade() {
                popover.popdown();
            }
            if let Some(state) = weak_state.upgrade() {
                state.recent_folders.borrow_mut().clear();
                state.rebuild();
            }
        });

        let properties_view = self.view.clone();
        let properties_location = location.clone();
        let properties_popover = popover.downgrade();
        properties.connect_clicked(move |_| {
            if let Some(popover) = properties_popover.upgrade() {
                popover.popdown();
            }
            properties_view.show_location_properties(&properties_location);
        });

        let context = gtk::GestureClick::new();
        context.set_button(gtk::gdk::ffi::GDK_BUTTON_SECONDARY as u32);
        let weak_popover = popover.downgrade();
        context.connect_pressed(move |gesture, _, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let Some(popover) = weak_popover.upgrade() {
                popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
                    x.round() as i32,
                    y.round() as i32,
                    1,
                    1,
                )));
                popover.popup();
            }
        });
        row.add_controller(context);
    }

    fn append_place(&self, icon: &str, name: &str, location: Location) -> gtk::Button {
        let row = sidebar_button(icon, name);
        row.set_tooltip_text(Some(&location.display_path()));
        self.install_file_drop_target(&row, location.clone());
        self.place_rows
            .borrow_mut()
            .push((location.clone(), row.clone()));
        let weak_browser = Rc::downgrade(&self.browser);
        let sidebar = self.widget.clone();
        let selected_row = row.clone();
        row.connect_clicked(move |_| {
            select_sidebar_row(&sidebar, &selected_row);
            if let Some(browser) = weak_browser.upgrade() {
                browser.navigate(location.clone());
            }
        });
        self.widget.append(&row);
        row
    }
}

fn sidebar_reorder_formats(formats: &gtk::gdk::ContentFormats) -> bool {
    !formats.contains_type(gtk::gdk::FileList::static_type())
        && !formats.contain_mime_type("text/uri-list")
        && formats.contains_type(String::static_type())
}

fn pin_drop_action(target: &gtk::DropTarget) -> gtk::gdk::DragAction {
    target
        .current_drop()
        .map_or(gtk::gdk::DragAction::empty(), |drop| {
            preferred_pin_drop_action(drop.actions(), drop.drag().is_some())
        })
}

fn preferred_pin_drop_action(actions: gtk::gdk::DragAction, _local: bool) -> gtk::gdk::DragAction {
    // Pinning writes a bookmark (a link); it must never move the file.
    // Negotiating MOVE would let the drag source delete the original
    // after a successful drop, so pin drops accept COPY only.
    if actions.contains(gtk::gdk::DragAction::COPY) {
        gtk::gdk::DragAction::COPY
    } else {
        gtk::gdk::DragAction::empty()
    }
}

fn sidebar_drop_action(target: &gtk::DropTarget, destination: &Location) -> gtk::gdk::DragAction {
    let Some(drop) = target.current_drop() else {
        return gtk::gdk::DragAction::empty();
    };
    preferred_sidebar_drop_action(
        drop.actions(),
        drop.drag().is_some(),
        target.current_event_state(),
        destination.uri_value() == Some("trash:///"),
    )
}

fn preferred_sidebar_drop_action(
    actions: gtk::gdk::DragAction,
    local: bool,
    modifiers: gtk::gdk::ModifierType,
    trash: bool,
) -> gtk::gdk::DragAction {
    let requested = if modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
        Some(gtk::gdk::DragAction::COPY)
    } else if trash || modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
        Some(gtk::gdk::DragAction::MOVE)
    } else {
        None
    };
    if let Some(action) = requested {
        if actions.contains(action) && !(trash && action == gtk::gdk::DragAction::COPY) {
            action
        } else {
            gtk::gdk::DragAction::empty()
        }
    } else {
        super::browser::preferred_file_drop_action(actions, local)
    }
}

async fn dropped_folder_bookmarks(sources: Vec<Location>) -> Vec<(Location, String)> {
    let mut folders = Vec::new();
    for location in sources {
        let Some(path) = location.native_path() else {
            continue;
        };
        if folders.iter().any(|(pinned, _)| pinned == &location) {
            continue;
        }
        let file = gio::File::for_path(path);
        if let Ok(info) = file
            .query_info_future(
                "standard::type,standard::display-name",
                gio::FileQueryInfoFlags::NONE,
                glib::Priority::DEFAULT,
            )
            .await
            && info.file_type() == gio::FileType::Directory
        {
            folders.push((location, info.display_name().to_string()));
        }
    }
    folders
}

fn select_sidebar_row(sidebar: &gtk::Box, selected: &gtk::Button) {
    let mut child = sidebar.first_child();
    while let Some(widget) = child {
        if let Ok(row) = widget.clone().downcast::<gtk::Button>() {
            row.remove_css_class("active");
        }
        child = widget.next_sibling();
    }
    selected.add_css_class("active");
}

fn reorder_places<T: AsRef<str>>(
    order: &mut Vec<T>,
    source: &str,
    target: &str,
    after: bool,
) -> bool {
    if source == target {
        return false;
    }
    let Some(source_index) = order.iter().position(|place| place.as_ref() == source) else {
        return false;
    };
    let source = order.remove(source_index);
    let Some(target_index) = order.iter().position(|place| place.as_ref() == target) else {
        order.insert(source_index, source);
        return false;
    };
    order.insert(target_index + usize::from(after), source);
    true
}

fn insert_pinned_places(
    places: &mut Vec<(Location, String)>,
    folders: Vec<(Location, String)>,
    before: Option<&Location>,
) -> bool {
    let original = places.clone();
    let mut incoming = Vec::new();
    for (location, name) in folders {
        if incoming.iter().any(|(pinned, _)| pinned == &location) {
            continue;
        }
        let name = places
            .iter()
            .find(|(pinned, _)| pinned == &location)
            .map_or(name, |(_, existing)| existing.clone());
        incoming.push((location, name));
    }
    let target = before
        .and_then(|before| places.iter().position(|(pinned, _)| pinned == before))
        .unwrap_or(places.len());
    let removed_before = places[..target]
        .iter()
        .filter(|(pinned, _)| incoming.iter().any(|(location, _)| location == pinned))
        .count();
    places.retain(|(pinned, _)| !incoming.iter().any(|(location, _)| location == pinned));
    places.splice(target - removed_before..target - removed_before, incoming);
    *places != original
}

fn remove_pinned_place(places: &mut Vec<(Location, String)>, location: &Location) -> bool {
    let original_len = places.len();
    places.retain(|(pinned, _)| pinned != location);
    places.len() != original_len
}

fn is_standard_place_location(location: &Location) -> bool {
    if location.is_home_dashboard() {
        return true;
    }
    let Some(path) = location.native_path() else {
        return false;
    };
    if path == home_directory() {
        return true;
    }
    [
        glib::UserDirectory::Desktop,
        glib::UserDirectory::Documents,
        glib::UserDirectory::Downloads,
        glib::UserDirectory::Music,
        glib::UserDirectory::Pictures,
        glib::UserDirectory::Videos,
    ]
    .into_iter()
    .filter_map(glib::user_special_dir)
    .any(|standard| standard == path)
}

fn should_show_standard_place(id: &str, path: &std::path::Path, home: &std::path::Path) -> bool {
    id != "desktop" || path != home
}

fn standard_place(id: &str) -> Option<(&'static str, &'static str, glib::UserDirectory)> {
    match id {
        "desktop" => Some((
            crate::assets::icons::FOLDER,
            "Desktop",
            glib::UserDirectory::Desktop,
        )),
        "documents" => Some((
            crate::assets::icons::DOCUMENTS,
            "Documents",
            glib::UserDirectory::Documents,
        )),
        "downloads" => Some((
            crate::assets::icons::DOWNLOADS,
            "Downloads",
            glib::UserDirectory::Downloads,
        )),
        "pictures" => Some((
            crate::assets::icons::PICTURES,
            "Pictures",
            glib::UserDirectory::Pictures,
        )),
        "music" => Some((
            crate::assets::icons::MUSIC,
            "Music",
            glib::UserDirectory::Music,
        )),
        "videos" => Some((
            crate::assets::icons::VIDEOS,
            "Videos",
            glib::UserDirectory::Videos,
        )),
        _ => None,
    }
}

fn sidebar_context_option(icon: &str, label: &str, danger: bool) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("item-context-option");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let icon = if danger {
        crate::assets::danger_icon(icon, 15)
    } else {
        crate::assets::primary_icon(icon, 15)
    };
    icon.add_css_class("item-context-icon");
    let label = gtk::Label::new(Some(label));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    row.append(&icon);
    row.append(&label);
    button.set_child(Some(&row));
    button
}

fn sidebar_button(icon: &str, name: &str) -> gtk::Button {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let image = crate::assets::primary_icon(icon, 17);
    let label = gtk::Label::new(Some(name));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    content.append(&image);
    content.append(&label);

    let row = gtk::Button::builder()
        .child(&content)
        .halign(gtk::Align::Fill)
        .build();
    row.add_css_class("sidebar-row");
    row.set_has_frame(false);
    row
}

fn navigate_to_gio_file(browser: &Rc<Browser>, file: &gio::File) {
    let location = file
        .path()
        .map(Location::local)
        .unwrap_or_else(|| Location::uri(file.uri()));
    browser.navigate(location);
}

fn build_sidebar(view: BrowserView, theme_manager: Rc<ThemeManager>) -> SidebarView {
    build_sidebar_with_searches(
        view,
        theme_manager,
        crate::services::saved_searches::Store::shared(),
    )
}

fn build_sidebar_with_searches(
    view: BrowserView,
    theme_manager: Rc<ThemeManager>,
    saved_searches: crate::services::saved_searches::Store,
) -> SidebarView {
    let widget = gtk::Box::new(gtk::Orientation::Vertical, 2);
    widget.add_css_class("sidebar");
    let scroller = gtk::ScrolledWindow::builder()
        .child(&widget)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .width_request(SIDEBAR_WIDTH)
        .build();
    scroller.add_css_class("sidebar-scroll");
    let volume_monitor = gio::VolumeMonitor::get();
    let recent_folders = Rc::new(RefCell::new(
        crate::ui::recent_folders::RecentFolders::load(),
    ));
    let state = Rc::new(SidebarState {
        widget,
        browser: view.browser(),
        view,
        volume_monitor,
        place_order: RefCell::new(load_place_order()),
        pinned_places: RefCell::new(load_pinned_places()),
        place_rows: RefCell::new(Vec::new()),
        theme_manager,
        recent_folders,
        saved_searches,
        saved_revision: Cell::new(0),
        manage_saved_searches: RefCell::new(None),
    });

    let weak = Rc::downgrade(&state);
    state.browser.observe(move |event| {
        if let Some(state) = weak.upgrade() {
            match event {
                BrowserEvent::ColumnAdded { .. } | BrowserEvent::ColumnsTruncated { .. } => {
                    if state.theme_manager.show_recent_folders()
                        && let Some(active_location) = state.browser.active_location()
                    {
                        let limit = state.theme_manager.recent_folders_limit() as usize;
                        state
                            .recent_folders
                            .borrow_mut()
                            .record(&active_location, limit);
                        state.rebuild();
                    }
                    state.sync_active_place();
                }
                _ => {
                    state.sync_active_place();
                }
            }
        }
    });

    let mut handlers = Vec::new();
    let weak = Rc::downgrade(&state);
    handlers.push(state.volume_monitor.connect_mount_added(move |_, _| {
        if let Some(state) = weak.upgrade() {
            state.rebuild();
        }
    }));
    let weak = Rc::downgrade(&state);
    handlers.push(state.volume_monitor.connect_mount_removed(move |_, _| {
        if let Some(state) = weak.upgrade() {
            state.rebuild();
        }
    }));
    let weak = Rc::downgrade(&state);
    handlers.push(state.volume_monitor.connect_mount_changed(move |_, _| {
        if let Some(state) = weak.upgrade() {
            state.rebuild();
        }
    }));
    let weak = Rc::downgrade(&state);
    handlers.push(state.volume_monitor.connect_volume_added(move |_, _| {
        if let Some(state) = weak.upgrade() {
            state.rebuild();
        }
    }));
    let weak = Rc::downgrade(&state);
    handlers.push(state.volume_monitor.connect_volume_removed(move |_, _| {
        if let Some(state) = weak.upgrade() {
            state.rebuild();
        }
    }));
    let weak = Rc::downgrade(&state);
    handlers.push(state.volume_monitor.connect_volume_changed(move |_, _| {
        if let Some(state) = weak.upgrade() {
            state.rebuild();
        }
    }));
    state.rebuild();

    let weak = Rc::downgrade(&state);
    let saved_updates = glib::timeout_add_local(Duration::from_millis(150), move || {
        let Some(state) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        state.refresh_saved_searches();
        glib::ControlFlow::Continue
    });
    SidebarView {
        widget: scroller.upcast(),
        state,
        handlers: RefCell::new(handlers),
        saved_updates: RefCell::new(Some(saved_updates)),
    }
}

fn pinned_places_path() -> PathBuf {
    glib::user_config_dir().join("gtk-3.0/bookmarks")
}

fn place_order_path() -> PathBuf {
    crate::paths::sidebar_order_file()
}

fn favorite_key(location: &Location) -> String {
    let file = location
        .native_path()
        .map(gio::File::for_path)
        .unwrap_or_else(|| gio::File::for_uri(location.uri_value().unwrap_or_default()));
    format!("hermes-pin:{}", file.uri())
}

fn load_place_order() -> Vec<String> {
    const DEFAULT: [&str; 8] = [
        "home",
        "trash",
        "desktop",
        "documents",
        "downloads",
        "music",
        "pictures",
        "videos",
    ];
    let mut order = Vec::new();
    let contents = std::fs::read_to_string(place_order_path()).unwrap_or_default();
    for line in contents
        .lines()
        .filter(|line| DEFAULT.contains(line) || line.starts_with("hermes-pin:"))
        .chain(DEFAULT)
    {
        if !order.iter().any(|key| key == line) {
            order.push(line.to_owned());
        }
    }
    order
}

fn save_place_order(order: Vec<String>) {
    let path = place_order_path();
    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
            .map_err(|error| error.to_string())
            .and_then(|()| {
                glib::file_set_contents(&path, format!("{}\n", order.join("\n")).as_bytes())
                    .map_err(|error| error.to_string())
            })
    {
        tracing::warn!(%error, "could not save sidebar order");
    }
}

pub(crate) fn load_pinned_places() -> Vec<(Location, String)> {
    std::fs::read_to_string(pinned_places_path())
        .map(|contents| parse_pinned_places(&contents))
        .unwrap_or_default()
}

fn parse_pinned_places(contents: &str) -> Vec<(Location, String)> {
    let mut places = Vec::new();
    for line in contents.lines() {
        let (uri, label) = line
            .split_once(' ')
            .map_or((line, None), |(uri, label)| (uri, Some(label)));
        if uri.is_empty() {
            continue;
        }
        let file = gio::File::for_uri(uri);
        let location = file
            .path()
            .map(Location::local)
            .unwrap_or_else(|| Location::uri(uri));
        if places
            .iter()
            .any(|(existing, _): &(Location, String)| existing == &location)
        {
            continue;
        }
        let name = label
            .filter(|label| !label.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| location.display_name());
        places.push((location, name));
    }
    places
}

fn save_pinned_places(places: Vec<(Location, String)>) {
    let path = pinned_places_path();
    gio::spawn_blocking(move || {
        let Some(parent) = path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let mut contents = String::new();
        for (location, name) in places {
            let uri = location
                .native_path()
                .map(gio::File::for_path)
                .map(|file| file.uri().to_string())
                .or_else(|| location.uri_value().map(str::to_owned));
            if let Some(uri) = uri {
                let label = name.replace(['\n', '\r'], " ");
                contents.push_str(&format!("{uri} {label}\n"));
            }
        }
        let _result = std::fs::write(path, contents);
    });
}

pub(crate) fn home_directory() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

#[cfg(test)]
mod tests;

pub(super) fn load_styles() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(include_str!("../style.css"));

    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

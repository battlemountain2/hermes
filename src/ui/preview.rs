// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gtk::{gio, glib, prelude::*};
use sourceview5::prelude::*;

#[cfg(test)]
use super::formatting::format_size as format_file_size;

use crate::{
    model::{FileEntry, MetadataValue},
    sandbox_helper::geotiff::GeoTiffMetadata,
    services::{
        FormatFamily, LoadHandle, PdfTextLayer, Preview, PreviewContent, PreviewEvent,
        PreviewProvider, PreviewRequest, PreviewRequestId, classify_by_mime, classify_by_name,
    },
};

mod audio;
mod image;
mod loading;
mod media;
mod pdf_fullscreen;
#[cfg(test)]
mod pdf_ranges_tests;
mod pdf_text;
pub(crate) mod stream;
mod workbook;

const DEFAULT_WIDTH: i32 = 520;
const MIN_WIDTH: i32 = 280;
const MAX_WIDTH: i32 = 3_000;
const TEXT_BYTE_LIMIT: usize = 1024 * 1024;
const TRANSITION: Duration = Duration::from_millis(260);
const PDF_PAGE_GAP: i32 = 6;
const PDF_MIN_ZOOM: f64 = 1.0;
const PDF_MAX_ZOOM: f64 = 4.0;

#[derive(Clone)]
pub(super) struct ImageMenuActions {
    pub fit: glib::WeakRef<gtk::Button>,
    pub actual: glib::WeakRef<gtk::Button>,
    pub fullscreen: glib::WeakRef<gtk::Button>,
    pub exiting_fullscreen: bool,
}

pub(super) type ImageContextMenuHandler =
    Rc<dyn Fn(&gtk::Widget, FileEntry, ImageMenuActions, f64, f64)>;

struct PreviewState {
    provider: Rc<dyn PreviewProvider>,
    revealer: gtk::Revealer,
    pane: gtk::Box,
    title: gtk::Label,
    size: gtk::Label,
    modified: gtk::Label,
    content_type: gtk::Label,
    rating_group: gtk::Box,
    star_buttons: Vec<gtk::Button>,
    star_images: Vec<gtk::Image>,
    current_rating: Cell<Option<u8>>,
    tags_bar: gtk::Box,
    tag_buttons: Vec<(crate::services::tags::TagColor, gtk::Button)>,
    tags_change_handler: RefCell<Option<Rc<dyn Fn()>>>,
    current_path: RefCell<Option<PathBuf>>,
    current_tag_path: RefCell<Option<PathBuf>>,
    content: gtk::Box,
    media: RefCell<Option<media::MediaPreview>>,
    audio: RefCell<Option<audio::AudioPreview>>,
    audio_play_handler: RefCell<Option<Rc<dyn Fn()>>>,
    close_handler: RefCell<Option<Rc<dyn Fn()>>>,
    image: RefCell<Option<image::ImagePreview>>,
    image_context_menu_handler: RefCell<Option<ImageContextMenuHandler>>,
    pdf: RefCell<Option<pdf_fullscreen::PdfFullscreen>>,
    table: RefCell<Option<super::table_view::SpreadsheetView>>,
    split: RefCell<Option<gtk::Paned>>,
    occupied_width: RefCell<Option<Rc<dyn Fn() -> i32>>>,
    current: RefCell<Option<FileEntry>>,
    load: RefCell<Option<LoadHandle>>,
    pdf_loads: Rc<RefCell<HashMap<i32, LoadHandle>>>,
    current_request: Cell<Option<PreviewRequestId>>,
    loading_image: RefCell<Option<image::ImagePreview>>,
    loading_task: RefCell<Option<LoadHandle>>,
    workbook_layout: Cell<bool>,
    layout_failure: RefCell<Option<String>>,
    next_request: Cell<u64>,
    opened: Cell<bool>,
    last_split_width: Cell<i32>,
    last_occupied_width: Cell<i32>,
    animating: Cell<bool>,
    animation_generation: Rc<Cell<u64>>,
}

#[derive(Clone)]
pub struct PreviewDrawer {
    state: Rc<PreviewState>,
}

impl PreviewDrawer {
    pub fn new(provider: Rc<dyn PreviewProvider>) -> Self {
        let pane = gtk::Box::new(gtk::Orientation::Vertical, 0);
        pane.add_css_class("preview-pane");
        pane.set_size_request(MIN_WIDTH, -1);
        pane.set_hexpand(true);
        pane.set_vexpand(true);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.add_css_class("preview-header");
        let icon = crate::assets::primary_icon(crate::assets::icons::DOCUMENTS, 18);
        let title = gtk::Label::new(None);
        title.add_css_class("preview-title");
        title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        title.set_hexpand(true);
        title.set_xalign(0.0);
        let open = gtk::Button::builder()
            .tooltip_text("Open in default application")
            .valign(gtk::Align::Center)
            .build();
        open.set_child(Some(&crate::assets::primary_icon(
            crate::assets::icons::EXTERNAL_LINK,
            16,
        )));
        open.add_css_class("preview-header-action");
        let close = gtk::Button::builder()
            .tooltip_text("Close preview (Space)")
            .valign(gtk::Align::Center)
            .build();
        close.set_child(Some(&crate::assets::primary_icon(
            crate::assets::icons::X,
            16,
        )));
        close.add_css_class("preview-close");
        close.add_css_class("preview-header-action");
        header.append(&icon);
        header.append(&title);
        header.append(&open);
        header.append(&close);
        pane.append(&header);

        let metadata = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        metadata.add_css_class("preview-metadata");
        let (size_group, size) = metadata_value("SIZE");
        size_group.set_hexpand(false);
        let (modified_group, modified) = metadata_value("MODIFIED");
        modified_group.set_hexpand(false);
        let (type_group, content_type) = metadata_value("TYPE");
        type_group.set_hexpand(true);
        content_type.set_ellipsize(gtk::pango::EllipsizeMode::None);
        content_type.set_wrap(true);
        content_type.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        let (rating_group, star_buttons, star_images) = metadata_rating("RATING");
        rating_group.set_hexpand(false);
        metadata.append(&size_group);
        metadata.append(&modified_group);
        metadata.append(&type_group);
        metadata.append(&rating_group);
        pane.append(&metadata);

        let tags_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        tags_bar.add_css_class("preview-tags-bar");
        let tags_heading = gtk::Label::new(Some("TAGS"));
        tags_heading.add_css_class("preview-metadata-label");
        tags_heading.set_xalign(0.0);
        tags_heading.set_valign(gtk::Align::Center);
        tags_bar.append(&tags_heading);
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
            tags_bar.append(&btn);
            tag_buttons.push((color, btn));
        }
        tags_bar.set_visible(false);
        pane.append(&tags_bar);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.add_css_class("preview-content");
        content.set_vexpand(true);
        pane.append(&content);

        let revealer = gtk::Revealer::builder()
            .child(&pane)
            .transition_duration(0)
            .transition_type(gtk::RevealerTransitionType::SlideLeft)
            .reveal_child(false)
            .build();

        let state = Rc::new(PreviewState {
            provider,
            revealer,
            pane,
            title,
            size,
            modified,
            content_type,
            rating_group,
            star_buttons,
            star_images,
            current_rating: Cell::new(None),
            tags_bar,
            tag_buttons,
            tags_change_handler: RefCell::new(None),
            current_path: RefCell::new(None),
            current_tag_path: RefCell::new(None),
            content,
            media: RefCell::new(None),
            audio: RefCell::new(None),
            audio_play_handler: RefCell::new(None),
            close_handler: RefCell::new(None),
            image: RefCell::new(None),
            image_context_menu_handler: RefCell::new(None),
            pdf: RefCell::new(None),
            table: RefCell::new(None),
            split: RefCell::new(None),
            occupied_width: RefCell::new(None),
            current: RefCell::new(None),
            load: RefCell::new(None),
            pdf_loads: Rc::new(RefCell::new(HashMap::new())),
            current_request: Cell::new(None),
            loading_image: RefCell::new(None),
            loading_task: RefCell::new(None),
            workbook_layout: Cell::new(false),
            layout_failure: RefCell::new(None),
            next_request: Cell::new(1),
            opened: Cell::new(false),
            last_split_width: Cell::new(0),
            last_occupied_width: Cell::new(0),
            animating: Cell::new(false),
            animation_generation: Rc::new(Cell::new(0)),
        });

        let preview_drag = gtk::DragSource::builder()
            .actions(gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE)
            .build();
        let weak_drag = Rc::downgrade(&state);
        preview_drag.connect_prepare(move |source, x, y| {
            let state = weak_drag.upgrade()?;
            let entry = state.current.borrow().clone()?;
            let paintable = gtk::WidgetPaintable::new(source.widget().as_ref());
            source.set_icon(Some(&paintable), x.round() as i32, y.round() as i32);
            super::browser::file_drag_content(&[entry])
        });
        let weak_drag_begin = Rc::downgrade(&state);
        preview_drag.connect_drag_begin(move |source, _| {
            if let Some(state) = weak_drag_begin.upgrade() {
                state.content.add_css_class("dragging");
            }
            if let Some(widget) = source.widget() {
                widget.set_cursor_from_name(Some("grabbing"));
            }
        });
        let weak_drag_end = Rc::downgrade(&state);
        preview_drag.connect_drag_end(move |source, _, _| {
            if let Some(state) = weak_drag_end.upgrade() {
                state.content.remove_css_class("dragging");
            }
            if let Some(widget) = source.widget() {
                widget.set_cursor_from_name(Some("pointer"));
            }
        });
        state.content.add_controller(preview_drag);

        for (idx, btn) in state.star_buttons.iter().enumerate() {
            let weak_state = Rc::downgrade(&state);
            btn.connect_clicked(move |_| {
                let Some(state) = weak_state.upgrade() else {
                    return;
                };
                let star = (idx + 1) as u8;
                let new_rating = if state.current_rating.get() == Some(star) {
                    None
                } else {
                    Some(star)
                };
                if let Some(path) = state.current_path.borrow().clone()
                    && crate::services::ratings::Store::shared()
                        .set(path, new_rating)
                        .is_ok()
                {
                    state.update_rating_display(new_rating);
                }
            });
        }
        for (color, btn) in &state.tag_buttons {
            let color = *color;
            let weak_state = Rc::downgrade(&state);
            btn.connect_clicked(move |_| {
                let Some(state) = weak_state.upgrade() else {
                    return;
                };
                if let Some(path) = state.current_tag_path.borrow().clone() {
                    let store = crate::services::tags::Store::shared();
                    let previous = store.snapshot().revision;
                    if store.toggle_many(vec![path.clone()], color).is_ok() {
                        let handler = state.tags_change_handler.borrow().clone();
                        let weak_refresh = Rc::downgrade(&state);
                        super::browser::run_after_tag_revision(previous, move || {
                            if let Some(state) = weak_refresh.upgrade() {
                                state.update_tags_display(&path);
                            }
                            if let Some(handler) = &handler {
                                handler();
                            }
                        });
                    }
                }
            });
        }
        let weak = Rc::downgrade(&state);
        open.connect_clicked(move |_| {
            let Some(state) = weak.upgrade() else {
                return;
            };
            let location = state
                .current
                .borrow()
                .as_ref()
                .map(|entry| entry.location.clone());
            if let Some(location) = location {
                if let Some(preview) = state.audio.borrow().as_ref() {
                    preview.stream.pause();
                }
                if let Some(stream) = state
                    .media
                    .borrow()
                    .as_ref()
                    .map(|preview| preview.stream.clone())
                {
                    stream.set_playing(false);
                }
                super::browser::open_location(&location, &state.pane);
            }
        });
        let weak = Rc::downgrade(&state);
        close.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                state.close();
            }
        });

        Self { state }
    }

    pub fn widget(&self) -> gtk::Widget {
        self.state.revealer.clone().upcast()
    }

    pub fn attach_split(&self, split: &gtk::Paned, occupied_width: Rc<dyn Fn() -> i32>) {
        self.state.split.replace(Some(split.clone()));
        self.state.occupied_width.replace(Some(occupied_width));
        let weak = Rc::downgrade(&self.state);
        split.add_tick_callback(move |split, _| {
            let Some(state) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let available = split.width();
            if available > 0 && state.opened.get() && !state.animating.get() {
                let occupied = state
                    .occupied_width
                    .borrow()
                    .as_ref()
                    .map_or(0, |width| width());
                let width_changed = available != state.last_split_width.replace(available);
                let occupied_changed = occupied != state.last_occupied_width.replace(occupied);
                if width_changed || occupied_changed {
                    let opening_width = state.opening_width(available);
                    split.set_position(available.saturating_sub(opening_width));
                }
            }
            glib::ControlFlow::Continue
        });
    }

    pub fn is_open(&self) -> bool {
        self.state.opened.get()
    }

    pub fn open_fullscreen(&self) -> bool {
        self.is_open()
            && (self
                .state
                .media
                .borrow()
                .as_ref()
                .is_some_and(media::MediaPreview::open_fullscreen)
                || self
                    .state
                    .image
                    .borrow()
                    .as_ref()
                    .is_some_and(image::ImagePreview::open_fullscreen)
                || self
                    .state
                    .pdf
                    .borrow()
                    .as_ref()
                    .is_some_and(pdf_fullscreen::PdfFullscreen::open_fullscreen)
                || self
                    .state
                    .table
                    .borrow()
                    .as_ref()
                    .is_some_and(super::table_view::SpreadsheetView::open_fullscreen))
    }

    pub fn show(&self, entry: FileEntry) {
        self.state.show(entry);
    }

    pub fn set_close_handler(&self, handler: Rc<dyn Fn()>) {
        self.state.close_handler.replace(Some(handler));
    }

    pub fn set_tags_change_handler(&self, handler: Rc<dyn Fn()>) {
        self.state.tags_change_handler.replace(Some(handler));
    }

    pub fn set_audio_play_handler(&self, handler: Rc<dyn Fn()>) {
        self.state.audio_play_handler.replace(Some(handler));
    }

    pub(super) fn set_image_context_menu_handler(&self, handler: ImageContextMenuHandler) {
        self.state.image_context_menu_handler.replace(Some(handler));
    }

    pub fn pause_audio_preview(&self) {
        if let Some(preview) = self.state.audio.borrow().as_ref() {
            preview.stream.pause();
        }
        if let Some(preview) = self.state.media.borrow().as_ref() {
            preview.pause_for_music();
        }
    }

    pub fn close(&self) {
        self.state.close();
    }

    /// Programmatic close (Quick Look opened, tab switch): does not clear
    /// the user's preview-pane preference.
    pub fn close_silent(&self) {
        self.state.clone().close_inner(false);
    }

    pub fn toggle(&self, entry: Option<FileEntry>) {
        if self.is_open() {
            self.close();
        } else if let Some(entry) = entry {
            self.show(entry);
        }
    }
}

impl PreviewState {
    fn update_tags_display(&self, path: &Path) {
        let active = crate::services::tags::Store::shared().get(path);
        for (color, btn) in &self.tag_buttons {
            if active.contains(color) {
                btn.add_css_class("active");
            } else {
                btn.remove_css_class("active");
            }
        }
    }

    fn update_rating_display(&self, rating: Option<u8>) {
        self.current_rating.set(rating);
        let active = rating.unwrap_or(0);
        for (i, img) in self.star_images.iter().enumerate() {
            if (i as u8) < active {
                crate::assets::set_primary_icon(img, crate::assets::icons::STAR_FILLED);
            } else {
                crate::assets::set_text_icon(img, crate::assets::icons::STAR);
            }
        }
        for (i, btn) in self.star_buttons.iter().enumerate() {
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
    }

    fn show(self: &Rc<Self>, entry: FileEntry) {
        let was_open = self.opened.replace(true);
        let already_showing = self.current.borrow().as_ref() == Some(&entry);
        if !was_open {
            self.revealer.set_transition_duration(0);
            self.pane.set_size_request(0, -1);
            self.revealer.set_reveal_child(true);
            if let Some(split) = self.split.borrow().as_ref() {
                self.animate_open(split);
            }
        }
        if !was_open || !already_showing {
            self.load(entry, 0);
        }
    }

    fn animate_open(self: &Rc<Self>, split: &gtk::Paned) {
        let available = split.width();
        if available <= MIN_WIDTH {
            return;
        }
        self.last_split_width.set(available);
        let target = available.saturating_sub(self.opening_width(available));
        let start = available;
        split.set_position(start);
        let animation_id = self.animation_generation.get().saturating_add(1);
        self.animation_generation.set(animation_id);
        self.animating.set(true);

        if !super::motion::animations_enabled() {
            split.set_position(target);
            self.pane.set_size_request(MIN_WIDTH, -1);
            self.animating.set(false);
            return;
        }

        let started = Instant::now();
        let split = split.clone();
        let pane = self.pane.clone();
        let generation = self.animation_generation.clone();
        let weak = Rc::downgrade(self);
        let _tick = split.clone().add_tick_callback(move |_, _| {
            if generation.get() != animation_id {
                return glib::ControlFlow::Break;
            }
            let progress =
                (started.elapsed().as_secs_f64() / TRANSITION.as_secs_f64()).clamp(0.0, 1.0);
            let eased = super::motion::emphasized_deceleration(progress);
            let position = f64::from(start) + f64::from(target - start) * eased;
            split.set_position(position.round() as i32);
            if progress >= 1.0 {
                split.set_position(target);
                pane.set_size_request(MIN_WIDTH, -1);
                if let Some(state) = weak.upgrade() {
                    state.animating.set(false);
                }
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    fn opening_width(&self, available: i32) -> i32 {
        let occupied_width = self
            .occupied_width
            .borrow()
            .as_ref()
            .map_or(available.saturating_sub(DEFAULT_WIDTH), |width| width())
            .clamp(0, available);
        let desired_width = preview_width_for_empty_space(available, occupied_width);
        let maximum_width = MAX_WIDTH.min(available.saturating_sub(MIN_WIDTH).max(MIN_WIDTH));
        desired_width.clamp(MIN_WIDTH, maximum_width)
    }

    fn close(self: &Rc<Self>) {
        self.clone().close_inner(true);
    }

    fn close_inner(self: &Rc<Self>, notify: bool) {
        let was_open = self.opened.replace(false);
        self.animating.set(false);
        self.animation_generation
            .set(self.animation_generation.get().saturating_add(1));
        self.current_request.set(None);
        super::formatting::clear(&self.size, "—");
        super::formatting::clear(&self.modified, "—");
        self.load.borrow_mut().take();
        self.pdf_loads.borrow_mut().clear();
        self.clear_content();
        self.revealer.set_transition_duration(0);
        self.revealer.set_reveal_child(false);
        if let Some(split) = self.split.borrow().as_ref() {
            split.set_position(split.width());
        }
        self.pane.set_size_request(MIN_WIDTH, -1);
        if notify && was_open {
            let handler = self.close_handler.borrow().clone();
            if let Some(handler) = handler {
                handler();
            }
        }
    }

    fn load(self: &Rc<Self>, entry: FileEntry, pdf_page: i32) {
        let layout = workbook::supports_layout(&entry) && crate::sandbox::office::available();
        self.load_document(entry, pdf_page, layout);
    }

    fn load_document(self: &Rc<Self>, entry: FileEntry, pdf_page: i32, layout: bool) {
        if self.current.borrow().as_ref() != Some(&entry) {
            self.layout_failure.borrow_mut().take();
        }
        self.workbook_layout.set(layout);
        self.current.replace(Some(entry.clone()));
        self.title.set_text(&entry.display_name);
        self.title
            .set_tooltip_text(Some(&entry.location.display_path()));
        match entry.size {
            MetadataValue::Known(bytes) => {
                super::formatting::bind(&self.size, super::formatting::Value::Size(bytes))
            }
            _ => super::formatting::clear(&self.size, "—"),
        }
        match entry.modified_unix_seconds {
            MetadataValue::Known(seconds) => super::formatting::bind(
                &self.modified,
                super::formatting::Value::Timestamp(seconds),
            ),
            _ => super::formatting::clear(&self.modified, "—"),
        }
        self.content_type
            .set_text(super::browser::entry_type_label(&entry));
        let tag_path = entry.location.native_path().map(Path::to_path_buf);
        self.current_tag_path.replace(tag_path.clone());
        if let Some(path) = tag_path.as_deref() {
            self.update_tags_display(path);
            self.tags_bar.set_visible(true);
        } else {
            self.tags_bar.set_visible(false);
        }
        self.rating_group.set_visible(!entry.is_directory());
        self.show_loading();
        if entry.is_directory() {
            self.load.borrow_mut().take();
            self.pdf_loads.borrow_mut().clear();
            self.current_request.set(None);
            self.show_folder_preview(&entry);
            return;
        }
        if classify_by_name(&entry.native_name) == FormatFamily::Spreadsheet {
            let spinner = self.content.first_child();
            if let Some(spinner) = spinner.as_ref() {
                self.content.remove(spinner);
            }
            self.render_workbook_controls(&entry, layout);
            if let Some(spinner) = spinner {
                self.content.append(&spinner);
            }
        }
        self.load.borrow_mut().take();
        self.pdf_loads.borrow_mut().clear();

        let request_id = PreviewRequestId(self.next_request.get());
        self.next_request
            .set(self.next_request.get().saturating_add(1));
        self.current_request.set(Some(request_id));
        if crate::adapters::LocalPreviewProvider::check_policy(&entry, None).is_ok() {
            self.show_cached_image(&entry, request_id);
        }
        let weak = Rc::downgrade(self);
        let emit = Rc::new(move |event| {
            let Some(state) = weak.upgrade() else {
                return;
            };
            state.handle_event(request_id, event);
        });
        let request = PreviewRequest {
            id: request_id,
            entry,
            text_byte_limit: TEXT_BYTE_LIMIT,
            pdf_page,
        };
        let load = if layout {
            self.provider.load_layout(request, emit)
        } else {
            self.provider.load(request, emit)
        };
        if self.current_request.get() == Some(request_id) {
            self.load.replace(Some(load));
        }
    }

    fn handle_event(self: &Rc<Self>, expected: PreviewRequestId, event: PreviewEvent) {
        if self.current_request.get() != Some(expected) {
            return;
        }
        match event {
            PreviewEvent::Ready(preview) if preview.request_id == expected => {
                self.current_request.set(None);
                self.load.borrow_mut().take();
                self.render(preview);
            }
            PreviewEvent::Failed {
                request_id,
                entry,
                message,
            } if request_id == expected => {
                self.current_request.set(None);
                self.load.borrow_mut().take();
                if self.workbook_layout.get()
                    && classify_by_name(&entry.native_name) == FormatFamily::Spreadsheet
                {
                    self.layout_failure.replace(Some(message));
                    self.load_document(entry, 0, false);
                    return;
                }
                self.title.set_text(&entry.display_name);
                self.show_message("Preview unavailable", &message);
            }
            PreviewEvent::Ready(_) | PreviewEvent::Failed { .. } => {}
        }
    }

    fn render(self: &Rc<Self>, preview: Preview) {
        if let Err(message) = crate::adapters::LocalPreviewProvider::check_policy(
            &preview.entry,
            Some(&preview.content_type),
        ) {
            self.show_message("Preview unavailable", &message);
            return;
        }
        let mut family = classify_by_mime(&preview.content_type);
        if family == FormatFamily::Unknown {
            if gio::content_type_is_a(&preview.content_type, "text/plain") {
                family = FormatFamily::PlainText;
            } else {
                family = classify_by_name(&preview.entry.native_name);
            }
        }
        let type_label = super::browser::entry_type_label(&preview.entry);
        self.content_type.set_text(if type_label != "File" {
            type_label
        } else {
            family.display_label()
        });
        self.clear_content();
        let path = preview.entry.location.native_path().map(Path::to_owned);
        let ratable = path
            .as_deref()
            .is_some_and(crate::services::ratings::is_ratable_format);
        self.rating_group.set_visible(ratable);
        if ratable {
            self.current_path.replace(path.clone());
            let rating = path
                .as_deref()
                .and_then(|p| crate::services::ratings::Store::shared().get(p));
            self.update_rating_display(rating);
        } else {
            self.current_path.replace(None);
            self.update_rating_display(None);
        }
        let is_audio = preview.content_type.starts_with("audio/");
        if family == FormatFamily::Spreadsheet {
            let layout = matches!(&preview.content, PreviewContent::Pdf { .. });
            self.workbook_layout.set(layout);
            self.render_workbook_controls(&preview.entry, layout);
        }
        if let PreviewContent::OfficeText { reason, .. } = &preview.content {
            let notice = gtk::Label::new(Some(reason));
            notice.add_css_class("preview-note");
            notice.set_wrap(true);
            notice.set_xalign(0.0);
            self.content.append(&notice);
        }
        match preview.content {
            PreviewContent::Text { content, truncated }
            | PreviewContent::OfficeText {
                content, truncated, ..
            } => {
                let buffer = sourceview5::Buffer::new(None);
                let languages = sourceview5::LanguageManager::default();
                let language = languages.guess_language(
                    preview.entry.location.native_path(),
                    Some(&preview.content_type),
                );
                buffer.set_language(language.as_ref());
                super::theme::register_source_buffer(&buffer);
                buffer.set_highlight_syntax(true);
                buffer.set_text(&content);
                let view = sourceview5::View::builder()
                    .buffer(&buffer)
                    .cursor_visible(false)
                    .editable(false)
                    .highlight_current_line(false)
                    .left_margin(14)
                    .right_margin(14)
                    .top_margin(12)
                    .bottom_margin(12)
                    .monospace(true)
                    .show_line_numbers(true)
                    .wrap_mode(gtk::WrapMode::None)
                    .build();
                view.add_css_class("preview-text");
                let scroll = gtk::ScrolledWindow::builder()
                    .child(&view)
                    .hscrollbar_policy(gtk::PolicyType::Automatic)
                    .vscrollbar_policy(gtk::PolicyType::Automatic)
                    .hexpand(true)
                    .vexpand(true)
                    .build();
                self.content.append(&scroll);
                if truncated {
                    let notice = gtk::Label::new(Some("Preview limited to the first 1 MB"));
                    notice.add_css_class("preview-note");
                    self.content.append(&notice);
                }
            }
            PreviewContent::Rasterized { png } => {
                let bytes = glib::Bytes::from_owned(png);
                match gtk::gdk::Texture::from_bytes(&bytes) {
                    Ok(texture) => {
                        let image = image::ImagePreview::new(
                            &texture,
                            self.image_context_menu_handler
                                .borrow()
                                .clone()
                                .map(|handler| (preview.entry.clone(), handler)),
                        );
                        self.content.append(&image.widget);
                        self.image.replace(Some(image));
                    }
                    Err(error) => self.show_message("Preview unavailable", &error.to_string()),
                }
            }
            PreviewContent::GeoTiff { png, metadata } => {
                self.render_geotiff_viewer(preview.entry.clone(), png, metadata);
            }
            PreviewContent::SandboxedMedia { data } => {
                let bytes = glib::Bytes::from_owned(data);
                let stream = gio::MemoryInputStream::from_bytes(&bytes);
                let media = gtk::MediaFile::for_input_stream(&stream);
                let preview = media::MediaPreview::new(&media, is_audio);
                self.render_video(preview);
            }
            PreviewContent::StreamingMedia { path } => {
                let stream = stream::PlaybackStream::new(&path);
                let preview = media::MediaPreview::new_full(&stream);
                self.render_video(preview);
            }
            PreviewContent::SandboxedAnimation { data } => {
                let bytes = glib::Bytes::from_owned(data);
                let input = gio::MemoryInputStream::from_bytes(&bytes);
                let media = gtk::MediaFile::for_input_stream(&input);
                let preview = media::MediaPreview::new_animation(&media);
                self.content.append(&preview.widget);
                self.media.replace(Some(preview));
            }
            PreviewContent::Image | PreviewContent::Media => {
                let hint = match family {
                    FormatFamily::Pdf => "PDF rendering requires Poppler to be installed",
                    FormatFamily::Video => "Video preview requires FFmpeg",
                    FormatFamily::Audio => "Audio preview requires FFmpeg",
                    _ => "The image could not be rendered by the sandboxed converter",
                };
                self.show_message("Preview unavailable", hint);
            }
            PreviewContent::Pdf {
                png,
                page,
                pages,
                text_layer,
            } => {
                if family == FormatFamily::OfficeDocument {
                    let name = preview
                        .entry
                        .native_name
                        .to_string_lossy()
                        .to_ascii_lowercase();
                    let slides = [".pptx", ".ppsx", ".potx"]
                        .iter()
                        .any(|extension| name.ends_with(extension));
                    let unit = if slides { "slides" } else { "pages" };
                    let notice =
                        gtk::Label::new(Some(&format!("LibreOffice layout · {pages} {unit}")));
                    notice.add_css_class("preview-note");
                    notice.set_xalign(0.0);
                    self.content.append(&notice);
                }
                self.render_pdf_viewer(preview.entry, png, page, pages, text_layer);
            }
            PreviewContent::Spreadsheet { table } => {
                let view = crate::ui::table_view::build_spreadsheet_view(
                    &table,
                    &preview.entry.display_name,
                );
                self.content.append(&view.widget);
                self.table.replace(Some(view));
            }
            PreviewContent::Audio { metadata } => {
                self.render_audio(&preview.entry, &metadata);
            }
            PreviewContent::Code { language, content } => {
                let buffer = sourceview5::Buffer::new(None);
                let languages = sourceview5::LanguageManager::default();
                let lang = languages.language(&language).or_else(|| {
                    languages.guess_language(
                        preview.entry.location.native_path(),
                        Some(&preview.content_type),
                    )
                });
                buffer.set_language(lang.as_ref());
                super::theme::register_source_buffer(&buffer);
                buffer.set_highlight_syntax(true);
                buffer.set_text(&content);
                let view = sourceview5::View::builder()
                    .buffer(&buffer)
                    .cursor_visible(false)
                    .editable(false)
                    .highlight_current_line(false)
                    .left_margin(14)
                    .right_margin(14)
                    .top_margin(12)
                    .bottom_margin(12)
                    .monospace(true)
                    .show_line_numbers(true)
                    .wrap_mode(gtk::WrapMode::None)
                    .build();
                view.add_css_class("preview-text");
                let scroll = gtk::ScrolledWindow::builder()
                    .child(&view)
                    .hscrollbar_policy(gtk::PolicyType::Automatic)
                    .vscrollbar_policy(gtk::PolicyType::Automatic)
                    .hexpand(true)
                    .vexpand(true)
                    .build();
                self.content.append(&scroll);
            }
            PreviewContent::Markdown { content } => {
                let buffer = sourceview5::Buffer::new(None);
                let languages = sourceview5::LanguageManager::default();
                let lang = languages.language("markdown");
                buffer.set_language(lang.as_ref());
                super::theme::register_source_buffer(&buffer);
                buffer.set_highlight_syntax(true);
                buffer.set_text(&content);
                let view = sourceview5::View::builder()
                    .buffer(&buffer)
                    .cursor_visible(false)
                    .editable(false)
                    .highlight_current_line(false)
                    .left_margin(14)
                    .right_margin(14)
                    .top_margin(12)
                    .bottom_margin(12)
                    .wrap_mode(gtk::WrapMode::WordChar)
                    .build();
                view.add_css_class("preview-text");
                let scroll = gtk::ScrolledWindow::builder()
                    .child(&view)
                    .hscrollbar_policy(gtk::PolicyType::Never)
                    .vscrollbar_policy(gtk::PolicyType::Automatic)
                    .hexpand(true)
                    .vexpand(true)
                    .build();
                self.content.append(&scroll);
            }
            PreviewContent::Model3D { format, data } => {
                let bytes = glib::Bytes::from_owned(data);
                if let Ok(texture) = gtk::gdk::Texture::from_bytes(&bytes) {
                    let image = image::ImagePreview::new(
                        &texture,
                        self.image_context_menu_handler
                            .borrow()
                            .clone()
                            .map(|handler| (preview.entry.clone(), handler)),
                    );
                    self.content.append(&image.widget);
                    self.image.replace(Some(image));
                } else {
                    self.show_message(
                        "3D Model Preview",
                        &format!("No rendered preview available for {format}"),
                    );
                }
            }
            PreviewContent::Unsupported => {
                self.show_message("No visual preview", family.unavailable_reason());
            }
        }
    }

    fn render_pdf_viewer(
        self: &Rc<Self>,
        entry: FileEntry,
        initial_png: Vec<u8>,
        initial_page: i32,
        pages: i32,
        initial_text_layer: Option<Arc<PdfTextLayer>>,
    ) {
        let page_count = pages.clamp(0, 10_000);
        let labels: Vec<_> = (1..=page_count).map(|page| page.to_string()).collect();
        let labels: Vec<_> = labels.iter().map(String::as_str).collect();
        let model = gtk::StringList::new(&labels);
        let selection = gtk::NoSelection::new(Some(model));
        let factory = gtk::SignalListItemFactory::new();
        let zoom = Rc::new(Cell::new(PDF_MIN_ZOOM));
        let page_width = Rc::new(Cell::new(0));
        let visible_pages = Rc::new(RefCell::new(HashMap::<
            i32,
            (gtk::Overlay, gtk::Picture, gtk::DrawingArea),
        >::new()));
        let text_layers = Rc::new(RefCell::new(HashMap::<i32, Arc<PdfTextLayer>>::new()));
        let pdf_ranges = Rc::new(RefCell::new(HashMap::<i32, (usize, usize)>::new()));
        let pdf_drag = Rc::new(Cell::new(PdfDrag::Idle));
        let pdf_anchor = Rc::new(Cell::new((-1i32, 0usize)));
        let pdf_granularity = Rc::new(Cell::new(1u8));
        let pdf_press = Rc::new(RefCell::new((
            Instant::now(),
            f64::MAX,
            f64::MAX,
            -1i32,
            0u8,
        )));
        if let Some(layer) = initial_text_layer {
            text_layers.borrow_mut().insert(initial_page, layer);
        }

        factory.connect_setup(|_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let overlay = gtk::Overlay::new();
            let picture = gtk::Picture::new();
            picture.set_can_shrink(true);
            picture.set_content_fit(gtk::ContentFit::Contain);
            picture.set_hexpand(true);
            picture.set_vexpand(true);
            let text_area = gtk::DrawingArea::new();
            text_area.set_hexpand(true);
            text_area.set_vexpand(true);
            text_area.set_accessible_role(gtk::AccessibleRole::Img);
            text_area.update_property(&[gtk::accessible::Property::Label("PDF page text")]);
            let spinner = gtk::Spinner::new();
            spinner.set_halign(gtk::Align::Center);
            spinner.set_valign(gtk::Align::Center);
            overlay.set_child(Some(&picture));
            overlay.add_overlay(&text_area);
            overlay.add_overlay(&spinner);
            overlay.set_hexpand(true);
            overlay.set_size_request(-1, 560);
            item.set_child(Some(&overlay));
        });

        let provider = self.provider.clone();
        let loads = self.pdf_loads.clone();
        let initial_page = Rc::new(RefCell::new(Some((initial_page, initial_png))));
        let next_request = Rc::new(Cell::new(self.next_request.get().saturating_add(10_000)));
        let entry_for_bind = entry.clone();
        let workbook_layout = classify_by_name(&entry.native_name) == FormatFamily::Spreadsheet;
        let page_width_for_bind = page_width.clone();
        let visible_pages_for_bind = visible_pages.clone();
        let layers_for_bind = text_layers.clone();
        let ranges_for_bind = pdf_ranges.clone();
        factory.connect_bind(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let page_index = item.position() as i32;
            let Some(overlay) = item.child().and_downcast::<gtk::Overlay>() else {
                return;
            };
            let Some(picture) = overlay.child().and_downcast::<gtk::Picture>() else {
                return;
            };
            let Some(spinner) = overlay.last_child().and_downcast::<gtk::Spinner>() else {
                return;
            };
            let Some(text_area) = picture.next_sibling().and_downcast::<gtk::DrawingArea>() else {
                return;
            };
            let binding_name = format!("pdf-page-{page_index}");
            overlay.set_widget_name(&binding_name);
            overlay.set_tooltip_text(None);
            let target_width = page_width_for_bind.get();
            overlay.set_size_request(if target_width > 0 { target_width } else { -1 }, 560);
            picture.set_paintable(gtk::gdk::Paintable::NONE);
            spinner.start();
            spinner.set_visible(true);
            let layers_for_draw = layers_for_bind.clone();
            let ranges_for_draw = ranges_for_bind.clone();
            text_area.set_draw_func(move |_, cr, width, height| {
                let Some(layer) = layers_for_draw.borrow().get(&page_index).cloned() else {
                    return;
                };
                let Some(&(start, end)) = ranges_for_draw.borrow().get(&page_index) else {
                    return;
                };
                if start == end {
                    return;
                }
                let Some(color) = pdf_selection_color() else {
                    return;
                };
                let (ox, oy, s) =
                    pdf_text::image_bounds(&layer, f64::from(width), f64::from(height));
                cr.set_source_rgba(
                    f64::from(color.red()),
                    f64::from(color.green()),
                    f64::from(color.blue()),
                    0.42,
                );
                for [x1, y1, x2, y2] in pdf_text::selection_runs(&layer, start, end) {
                    let (rx, ry) = (ox + f64::from(x1) * s, oy + f64::from(y1) * s);
                    let (rw, rh) = (f64::from(x2 - x1) * s, f64::from(y2 - y1) * s);
                    let pad = rh * 0.06;
                    rounded_rect(
                        cr,
                        rx - pad,
                        ry - pad,
                        rw + pad * 2.0,
                        rh + pad * 2.0,
                        (rh * 0.16).min(3.0),
                    );
                }
                let _ = cr.fill();
            });
            visible_pages_for_bind.borrow_mut().insert(
                page_index,
                (overlay.clone(), picture.clone(), text_area.clone()),
            );

            let is_initial_page = initial_page
                .borrow()
                .as_ref()
                .is_some_and(|(page, _)| *page == page_index);
            let cached = if is_initial_page {
                initial_page.borrow_mut().take()
            } else {
                None
            };
            if let Some((_, png)) = cached {
                set_pdf_page_texture(&overlay, &picture, png, page_width_for_bind.get());
                spinner.stop();
                spinner.set_visible(false);
                return;
            }

            let request_id = PreviewRequestId(next_request.get());
            next_request.set(next_request.get().saturating_add(1));
            let weak_overlay = overlay.downgrade();
            let weak_picture = picture.downgrade();
            let weak_spinner = spinner.downgrade();
            let weak_text_area = text_area.downgrade();
            let loads_for_event = loads.clone();
            let layers_for_event = layers_for_bind.clone();
            let page_width_for_event = page_width_for_bind.clone();
            let emit = Rc::new(move |event| {
                loads_for_event.borrow_mut().remove(&page_index);
                let Some(overlay) = weak_overlay
                    .upgrade()
                    .filter(|overlay| overlay.widget_name() == binding_name)
                else {
                    return;
                };
                match event {
                    PreviewEvent::Ready(Preview {
                        request_id: response_id,
                        content:
                            PreviewContent::Pdf {
                                png,
                                page,
                                text_layer,
                                ..
                            },
                        ..
                    }) if response_id == request_id && page == page_index => {
                        if let Some(layer) = text_layer {
                            layers_for_event.borrow_mut().insert(page_index, layer);
                            if let Some(area) = weak_text_area.upgrade() {
                                area.queue_draw();
                            }
                        }
                        if let Some(picture) = weak_picture.upgrade() {
                            set_pdf_page_texture(
                                &overlay,
                                &picture,
                                png,
                                page_width_for_event.get(),
                            );
                        }
                    }
                    PreviewEvent::Failed {
                        request_id: response_id,
                        ..
                    } if response_id == request_id => {
                        overlay.set_tooltip_text(Some("Unable to render this document page"));
                    }
                    PreviewEvent::Ready(Preview {
                        request_id: response_id,
                        content: PreviewContent::OfficeText { reason, .. },
                        ..
                    }) if response_id == request_id => overlay.set_tooltip_text(Some(&reason)),
                    PreviewEvent::Ready(_) | PreviewEvent::Failed { .. } => return,
                }
                if let Some(spinner) = weak_spinner.upgrade() {
                    spinner.stop();
                    spinner.set_visible(false);
                }
            });
            let request = PreviewRequest {
                id: request_id,
                entry: entry_for_bind.clone(),
                text_byte_limit: TEXT_BYTE_LIMIT,
                pdf_page: page_index,
            };
            let load = if workbook_layout {
                provider.load_layout(request, emit)
            } else {
                provider.load(request, emit)
            };
            loads.borrow_mut().insert(page_index, load);
        });

        let loads = self.pdf_loads.clone();
        let visible_pages_for_unbind = visible_pages.clone();
        let layers_for_unbind = text_layers.clone();
        let ranges_for_unbind = pdf_ranges.clone();
        factory.connect_unbind(move |_, item| {
            if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
                let page = item.position() as i32;
                loads.borrow_mut().remove(&page);
                visible_pages_for_unbind.borrow_mut().remove(&page);
                pdf_drop_unselected_layer(&layers_for_unbind, &ranges_for_unbind, page);
            }
        });

        let list = gtk::ListView::new(Some(selection), Some(factory));
        list.add_css_class("preview-pdf-list");
        list.set_hexpand(true);
        list.set_vexpand(true);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&list)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .hexpand(true)
            .vexpand(true)
            .build();

        scroll.add_css_class("preview-pdf-scroll");
        if workbook_layout {
            scroll.set_policy(gtk::PolicyType::Always, gtk::PolicyType::Always);
            scroll.set_overlay_scrolling(false);
            scroll.add_css_class("spreadsheet-layout-scroll");
        }

        let zoom_scroll =
            gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        zoom_scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak_scroll = scroll.downgrade();
        let zoom_for_scroll = zoom.clone();
        let page_width_for_scroll = page_width.clone();
        let visible_pages_for_scroll = visible_pages.clone();
        zoom_scroll.connect_scroll(move |controller, _, dy| {
            if !controller
                .current_event_state()
                .contains(gtk::gdk::ModifierType::CONTROL_MASK)
            {
                return glib::Propagation::Proceed;
            }
            let Some(scroll) = weak_scroll.upgrade() else {
                return glib::Propagation::Stop;
            };
            let previous = zoom_for_scroll.get();
            let next = pdf_zoom_after_scroll(previous, dy);
            if (next - previous).abs() < f64::EPSILON {
                return glib::Propagation::Stop;
            }
            zoom_for_scroll.set(next);
            let width = pdf_page_width(&scroll, next);
            page_width_for_scroll.set(width);
            resize_pdf_pages(&visible_pages_for_scroll.borrow(), width);
            preserve_pdf_view_center(&scroll, next / previous);
            glib::Propagation::Stop
        });
        scroll.add_controller(zoom_scroll);

        let reset_zoom = gtk::EventControllerKey::new();
        reset_zoom.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak_scroll = scroll.downgrade();
        let zoom_for_reset = zoom.clone();
        let page_width_for_reset = page_width.clone();
        let visible_pages_for_reset = visible_pages.clone();
        reset_zoom.connect_key_pressed(move |_, key, _, modifiers| {
            if key.to_unicode() != Some('0')
                || !modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
            {
                return glib::Propagation::Proceed;
            }
            let Some(scroll) = weak_scroll.upgrade() else {
                return glib::Propagation::Stop;
            };
            zoom_for_reset.set(PDF_MIN_ZOOM);
            let width = pdf_page_width(&scroll, PDF_MIN_ZOOM);
            page_width_for_reset.set(width);
            resize_pdf_pages(&visible_pages_for_reset.borrow(), width);
            set_adjustment_value(&scroll.hadjustment(), 0.0);
            glib::Propagation::Stop
        });
        list.add_controller(reset_zoom);

        scroll.set_focusable(true);
        scroll.set_cursor_from_name(Some("grab"));
        let drag_origin = Rc::new(Cell::new((0.0, 0.0)));
        let pan = gtk::GestureDrag::new();
        pan.set_button(1);
        pan.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak_scroll = scroll.downgrade();
        let drag_origin_for_begin = drag_origin.clone();
        let pages_for_begin = visible_pages.clone();
        let layers_for_begin = text_layers.clone();
        let ranges_for_begin = pdf_ranges.clone();
        let drag_for_begin = pdf_drag.clone();
        let anchor_for_begin = pdf_anchor.clone();
        let granularity_for_begin = pdf_granularity.clone();
        let press_for_begin = pdf_press.clone();
        pan.connect_drag_begin(move |gesture, x, y| {
            let Some(scroll) = weak_scroll.upgrade() else {
                return;
            };
            if pdf_scrollbar_at(&scroll, x, y) {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            let hit = pdf_page_at(
                &scroll,
                &pages_for_begin.borrow(),
                &layers_for_begin.borrow(),
                x,
                y,
            );
            let Some((page, _area, layer, px, py)) = hit else {
                drag_for_begin.set(PdfDrag::Pan);
                scroll.set_cursor_from_name(Some("grabbing"));
                scroll.grab_focus();
                drag_origin_for_begin
                    .set((scroll.hadjustment().value(), scroll.vadjustment().value()));
                anchor_for_begin.set((-1, 0));
                pdf_apply_ranges(
                    &ranges_for_begin,
                    &layers_for_begin,
                    &pages_for_begin.borrow(),
                    HashMap::new(),
                );
                return;
            };
            gesture.set_state(gtk::EventSequenceState::Claimed);
            drag_for_begin.set(PdfDrag::Select);
            scroll.grab_focus();
            let caret = pdf_text::caret_at(&layer, px, py);
            let shift = gesture
                .current_event_state()
                .contains(gtk::gdk::ModifierType::SHIFT_MASK);
            let mut press = press_for_begin.borrow_mut();
            let streak = if !shift
                && press.3 == page
                && press.0.elapsed() < Duration::from_millis(450)
                && (x - press.1).abs() <= 6.0
                && (y - press.2).abs() <= 6.0
            {
                (press.4 + 1).min(3)
            } else {
                1
            };
            *press = (Instant::now(), x, y, page, streak);
            drop(press);
            let extend = shift && anchor_for_begin.get().0 >= 0;
            granularity_for_begin.set(if extend { 1 } else { streak });
            let desired = if extend {
                pdf_desired_ranges(
                    &layers_for_begin.borrow(),
                    anchor_for_begin.get(),
                    (page, caret),
                    1,
                )
            } else {
                let unit = match streak {
                    2 => pdf_text::word_range(&layer, caret),
                    3 => pdf_text::line_range(&layer, caret),
                    _ => (caret, caret),
                };
                anchor_for_begin.set((page, unit.0));
                HashMap::from([(page, unit)])
                    .into_iter()
                    .filter(|(_, r)| r.0 != r.1)
                    .collect()
            };
            pdf_apply_ranges(
                &ranges_for_begin,
                &layers_for_begin,
                &pages_for_begin.borrow(),
                desired,
            );
        });

        let weak_scroll = scroll.downgrade();
        let pages_for_update = visible_pages.clone();
        let layers_for_update = text_layers.clone();
        let ranges_for_update = pdf_ranges.clone();
        let drag_for_update = pdf_drag.clone();
        let anchor_for_update = pdf_anchor.clone();
        let granularity_for_update = pdf_granularity.clone();
        pan.connect_drag_update(move |gesture, offset_x, offset_y| {
            let Some(scroll) = weak_scroll.upgrade() else {
                return;
            };
            if drag_for_update.get() == PdfDrag::Select {
                let Some((start_x, start_y)) = gesture.start_point() else {
                    return;
                };
                let pages = pages_for_update.borrow();
                let layers = layers_for_update.borrow();
                let Some((current_page, layer, px, py)) = pdf_page_near(
                    &scroll,
                    &pages,
                    &layers,
                    start_x + offset_x,
                    start_y + offset_y,
                ) else {
                    return;
                };
                let caret = pdf_text::caret_at(&layer, px, py);
                let desired = pdf_desired_ranges(
                    &layers,
                    anchor_for_update.get(),
                    (current_page, caret),
                    granularity_for_update.get(),
                );
                drop(layers);
                pdf_apply_ranges(&ranges_for_update, &layers_for_update, &pages, desired);
                return;
            }
            let (horizontal, vertical) = drag_origin.get();
            set_adjustment_value(&scroll.hadjustment(), horizontal - offset_x);
            set_adjustment_value(&scroll.vadjustment(), vertical - offset_y);
        });

        let weak_scroll = scroll.downgrade();
        let drag_for_end = pdf_drag.clone();
        pan.connect_drag_end(move |_, _, _| {
            let panned = drag_for_end.replace(PdfDrag::Idle) == PdfDrag::Pan;
            if panned && let Some(scroll) = weak_scroll.upgrade() {
                scroll.set_cursor_from_name(Some("grab"));
            }
        });
        scroll.add_controller(pan);

        let motion = gtk::EventControllerMotion::new();
        let weak_scroll = scroll.downgrade();
        let pages_for_motion = visible_pages.clone();
        let layers_for_motion = text_layers.clone();
        let drag_for_motion = pdf_drag.clone();
        motion.connect_motion(move |_, x, y| {
            if drag_for_motion.get() != PdfDrag::Idle {
                return;
            }
            let Some(scroll) = weak_scroll.upgrade() else {
                return;
            };
            if pdf_scrollbar_at(&scroll, x, y) {
                scroll.set_cursor_from_name(None);
                return;
            }
            let over_text = pdf_page_at(
                &scroll,
                &pages_for_motion.borrow(),
                &layers_for_motion.borrow(),
                x,
                y,
            )
            .is_some();
            scroll.set_cursor_from_name(Some(if over_text { "text" } else { "grab" }));
        });
        scroll.add_controller(motion);

        let keys = gtk::EventControllerKey::new();
        let weak_scroll = scroll.downgrade();
        let pages_for_keys = visible_pages.clone();
        let layers_for_keys = text_layers.clone();
        let ranges_for_keys = pdf_ranges.clone();
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if !pdf_shortcut_modifiers(modifiers) {
                return glib::Propagation::Proceed;
            }
            let Some(scroll) = weak_scroll.upgrade() else {
                return glib::Propagation::Proceed;
            };
            match key {
                gtk::gdk::Key::a | gtk::gdk::Key::A => {
                    let layers = layers_for_keys.borrow();
                    if layers.is_empty() {
                        return glib::Propagation::Proceed;
                    }
                    let desired = layers
                        .iter()
                        .map(|(page, layer)| (*page, (0, pdf_text::len(layer))))
                        .collect();
                    drop(layers);
                    pdf_apply_ranges(
                        &ranges_for_keys,
                        &layers_for_keys,
                        &pages_for_keys.borrow(),
                        desired,
                    );
                    glib::Propagation::Stop
                }
                gtk::gdk::Key::c | gtk::gdk::Key::C => {
                    let text =
                        pdf_selected_text(&layers_for_keys.borrow(), &ranges_for_keys.borrow());
                    if text.is_empty() {
                        return glib::Propagation::Proceed;
                    }
                    scroll.clipboard().set_text(&text);
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        scroll.add_controller(keys);

        let zoom_for_tick = zoom.clone();
        let page_width_for_tick = page_width.clone();
        let visible_pages_for_tick = visible_pages.clone();
        scroll.add_tick_callback(move |scroll, _| {
            if scroll.width() > PDF_PAGE_GAP * 2 + 1 {
                let width = pdf_page_width(scroll, zoom_for_tick.get());
                if width != page_width_for_tick.replace(width) {
                    resize_pdf_pages(&visible_pages_for_tick.borrow(), width);
                }
            }
            glib::ControlFlow::Continue
        });
        let pdf = pdf_fullscreen::PdfFullscreen::new(&scroll, &entry.display_name);
        self.content.append(&pdf.widget);
        self.pdf.replace(Some(pdf));
    }

    fn render_video(self: &Rc<Self>, preview: media::MediaPreview) {
        let weak = Rc::downgrade(self);
        preview.set_play_handler(Rc::new(move || {
            if let Some(state) = weak.upgrade() {
                let handler = state.audio_play_handler.borrow().clone();
                if let Some(handler) = handler {
                    handler();
                }
            }
        }));
        self.content.append(&preview.widget);
        self.media.replace(Some(preview));
    }

    fn render_audio(
        self: &Rc<Self>,
        entry: &FileEntry,
        metadata: &crate::services::preview::AudioMetadata,
    ) {
        let weak = Rc::downgrade(self);
        let on_play = Rc::new(move || {
            if let Some(state) = weak.upgrade() {
                let handler = state.audio_play_handler.borrow().clone();
                if let Some(handler) = handler {
                    handler();
                }
            }
        });
        if let Some(preview) = audio::AudioPreview::new(entry, metadata, on_play) {
            self.content.append(&preview.widget);
            self.audio.replace(Some(preview));
        } else {
            self.show_message(
                "Preview unavailable",
                "Only local audio files can be played safely",
            );
        }
    }

    fn clear_content(&self) {
        self.loading_task.borrow_mut().take();
        if let Some(image) = self.loading_image.borrow_mut().take() {
            image.stop();
        }
        if let Some(preview) = self.audio.borrow_mut().take() {
            preview.stop();
        }
        let pdf = self.pdf.borrow_mut().take();
        if let Some(pdf) = pdf {
            pdf.stop();
        }
        let table = self.table.borrow_mut().take();
        if let Some(table) = table {
            table.stop();
        }
        if let Some(image) = self.image.borrow_mut().take() {
            image.stop();
        }
        if let Some(preview) = self.media.borrow_mut().take() {
            preview.stop();
        }
        self.current_path.replace(None);
        self.update_rating_display(None);
        self.rating_group.set_visible(false);
        clear_box(&self.content);
    }

    fn show_folder_preview(&self, entry: &FileEntry) {
        self.clear_content();
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 12);
        box_.add_css_class("preview-feedback");
        box_.set_halign(gtk::Align::Center);
        box_.set_valign(gtk::Align::Center);
        box_.set_vexpand(true);
        let art = gtk::Image::new();
        art.add_css_class("preview-folder-art");
        super::thumbnail::set_thumbnail_or_icon(
            &art,
            entry,
            super::browser::entry_icon(entry),
            96,
            256,
        );
        let heading = gtk::Label::new(Some(&entry.display_name));
        heading.add_css_class("preview-feedback-title");
        heading.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        let detail = gtk::Label::new(Some(&entry.location.display_path()));
        detail.add_css_class("preview-feedback-detail");
        detail.set_justify(gtk::Justification::Center);
        detail.set_wrap(true);
        detail.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        box_.append(&art);
        box_.append(&heading);
        box_.append(&detail);
        self.content.append(&box_);
    }

    fn show_loading(&self) {
        self.clear_content();
        let spinner = gtk::Spinner::new();
        spinner.add_css_class("preview-spinner");
        spinner.set_halign(gtk::Align::Center);
        spinner.set_valign(gtk::Align::Center);
        spinner.set_vexpand(true);
        spinner.start();
        self.content.append(&spinner);
    }

    fn show_message(&self, title: &str, detail: &str) {
        self.clear_content();
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 7);
        box_.add_css_class("preview-feedback");
        box_.set_halign(gtk::Align::Center);
        box_.set_valign(gtk::Align::Center);
        box_.set_vexpand(true);
        let heading = gtk::Label::new(Some(title));
        heading.add_css_class("preview-feedback-title");
        let detail = gtk::Label::new(Some(detail));
        detail.add_css_class("preview-feedback-detail");
        detail.set_justify(gtk::Justification::Center);
        detail.set_wrap(true);
        box_.append(&heading);
        box_.append(&detail);
        self.content.append(&box_);
    }

    fn render_geotiff_viewer(
        self: &Rc<Self>,
        entry: FileEntry,
        png: Vec<u8>,
        metadata: GeoTiffMetadata,
    ) {
        let bytes = glib::Bytes::from_owned(png);
        let texture = match gtk::gdk::Texture::from_bytes(&bytes) {
            Ok(texture) => texture,
            Err(error) => {
                self.show_message("Preview unavailable", &error.to_string());
                return;
            }
        };

        let header_box = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        header_box.add_css_class("preview-gis-header");
        header_box.set_margin_start(16);
        header_box.set_margin_end(16);
        header_box.set_margin_top(12);
        header_box.set_margin_bottom(12);

        let badges = create_gis_badges(&metadata);
        badges.set_hexpand(true);
        let map_widget = create_placement_map(&metadata);
        map_widget.set_size_request(160, 90);
        map_widget.set_valign(gtk::Align::Center);

        header_box.append(&badges);
        header_box.append(&map_widget);
        self.content.append(&header_box);

        let image = image::ImagePreview::new(
            &texture,
            self.image_context_menu_handler
                .borrow()
                .clone()
                .map(|handler| (entry, handler)),
        );
        self.content.append(&image.widget);
        self.image.replace(Some(image));
    }
}

fn create_gis_badges(metadata: &GeoTiffMetadata) -> gtk::Box {
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 8);
    vbox.set_hexpand(true);

    let row1 = gtk::Box::new(gtk::Orientation::Horizontal, 18);
    row1.set_hexpand(true);

    let (proj_group, proj_val) = metadata_value("PROJECTION");
    let proj_text = match (&metadata.crs_name, metadata.epsg) {
        (Some(crs), Some(epsg)) => format!("{crs} (EPSG:{epsg})"),
        (Some(crs), None) => crs.clone(),
        (None, Some(epsg)) => format!("EPSG:{epsg}"),
        (None, None) => "Unknown".to_string(),
    };
    proj_val.set_text(&proj_text);

    let (res_group, res_val) = metadata_value("RESOLUTION");
    res_val.set_text(&format!(
        "{:.2} × {:.2}",
        metadata.resolution[0], metadata.resolution[1]
    ));

    let (type_group, type_val) = metadata_value("DATA TYPE");
    let band_str = if metadata.band_count == 1 {
        "band"
    } else {
        "bands"
    };
    type_val.set_text(&format!(
        "{} ({} {})",
        metadata.data_type, metadata.band_count, band_str
    ));

    row1.append(&proj_group);
    row1.append(&res_group);
    row1.append(&type_group);

    let row2 = gtk::Box::new(gtk::Orientation::Horizontal, 18);
    row2.set_hexpand(true);

    let (bounds_group, bounds_val) = metadata_value("BOUNDS");
    let b = metadata.bounds;
    bounds_val.set_text(&format!(
        "[{:.1}, {:.1}] – [{:.1}, {:.1}]",
        b[0], b[1], b[2], b[3]
    ));

    let (dims_group, dims_val) = metadata_value("DIMENSIONS");
    dims_val.set_text(&format!(
        "{} × {} px",
        metadata.dimensions[0], metadata.dimensions[1]
    ));

    let (elev_group, elev_val) = metadata_value("ELEVATION RANGE");
    match (metadata.elevation_min, metadata.elevation_max) {
        (Some(min), Some(max)) => elev_val.set_text(&format!("{min:.1}m – {max:.1}m")),
        _ => elev_val.set_text("—"),
    }

    row2.append(&bounds_group);
    row2.append(&dims_group);
    row2.append(&elev_group);

    vbox.append(&row1);
    vbox.append(&row2);
    vbox
}

fn create_placement_map(metadata: &GeoTiffMetadata) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::new();
    area.add_css_class("preview-placement-map");
    area.set_content_width(160);
    area.set_content_height(90);

    let bounds = metadata.bounds;
    let epsg = metadata.epsg;

    area.set_draw_func(move |_, context, width, height| {
        let w = f64::from(width);
        let h = f64::from(height);

        // 1. Clip rounded rectangle
        let r = 6.0;
        let degrees = std::f64::consts::PI / 180.0;
        context.new_sub_path();
        context.arc(w - r, r, r, -90.0 * degrees, 0.0 * degrees);
        context.arc(w - r, h - r, r, 0.0 * degrees, 90.0 * degrees);
        context.arc(r, h - r, r, 90.0 * degrees, 180.0 * degrees);
        context.arc(r, r, r, 180.0 * degrees, 270.0 * degrees);
        context.close_path();
        context.clip();

        // 2. Dark card fill
        context.set_source_rgba(0.10, 0.12, 0.16, 0.95);
        context.rectangle(0.0, 0.0, w, h);
        let _ = context.fill();

        // 3. Subtle card border
        context.set_source_rgba(1.0, 1.0, 1.0, 0.10);
        context.set_line_width(1.0);
        context.rectangle(0.5, 0.5, w - 1.0, h - 1.0);
        let _ = context.stroke();

        let pad_x = 8.0;
        let pad_y = 6.0;
        let map_w = w - pad_x * 2.0;
        let map_h = h - pad_y * 2.0;

        // 4. Graticule
        context.set_source_rgba(1.0, 1.0, 1.0, 0.08);
        context.set_line_width(0.8);
        // Equator
        context.move_to(pad_x, pad_y + map_h * 0.5);
        context.line_to(pad_x + map_w, pad_y + map_h * 0.5);
        // Prime Meridian
        context.move_to(pad_x + map_w * 0.5, pad_y);
        context.line_to(pad_x + map_w * 0.5, pad_y + map_h);
        let _ = context.stroke();

        // 5. Continents silhouettes
        draw_world_continents(context, pad_x, pad_y, map_w, map_h);

        // 6. Coordinate reprojection & footprint bounding box
        let (min_lon, min_lat, max_lon, max_lat) = normalize_to_lon_lat(bounds, epsg);
        let bx = pad_x + ((min_lon + 180.0) / 360.0) * map_w;
        let by = pad_y + ((90.0 - max_lat) / 180.0) * map_h;
        let bw = (((max_lon - min_lon) / 360.0) * map_w).max(4.0);
        let bh = (((max_lat - min_lat) / 180.0) * map_h).max(4.0);

        // Fill footprint
        context.set_source_rgba(0.20, 0.60, 1.00, 0.35);
        context.rectangle(bx, by, bw, bh);
        let _ = context.fill();

        // Stroke footprint
        context.set_source_rgba(0.30, 0.75, 1.00, 0.90);
        context.set_line_width(1.5);
        context.rectangle(bx, by, bw, bh);
        let _ = context.stroke();

        // Crosshair reticle if footprint is small
        if bw < 8.0 || bh < 8.0 {
            context.set_source_rgba(0.30, 0.75, 1.00, 0.60);
            context.set_line_width(0.75);
            let cx = bx + bw * 0.5;
            let cy = by + bh * 0.5;
            context.move_to(cx - 6.0, cy);
            context.line_to(cx + 6.0, cy);
            context.move_to(cx, cy - 6.0);
            context.line_to(cx, cy + 6.0);
            let _ = context.stroke();
        }
    });

    area
}

fn draw_world_continents(
    context: &gtk::cairo::Context,
    pad_x: f64,
    pad_y: f64,
    map_w: f64,
    map_h: f64,
) {
    let to_canvas = |lon: f64, lat: f64| -> (f64, f64) {
        let x = pad_x + ((lon + 180.0) / 360.0) * map_w;
        let y = pad_y + ((90.0 - lat) / 180.0) * map_h;
        (x, y)
    };

    let draw_poly = |pts: &[(f64, f64)]| {
        if pts.is_empty() {
            return;
        }
        let (x0, y0) = to_canvas(pts[0].0, pts[0].1);
        context.move_to(x0, y0);
        for pt in &pts[1..] {
            let (x, y) = to_canvas(pt.0, pt.1);
            context.line_to(x, y);
        }
        context.close_path();
    };

    // North America
    draw_poly(&[
        (-165.0, 65.0),
        (-140.0, 70.0),
        (-90.0, 70.0),
        (-60.0, 60.0),
        (-55.0, 45.0),
        (-80.0, 25.0),
        (-100.0, 20.0),
        (-110.0, 30.0),
        (-125.0, 50.0),
        (-165.0, 65.0),
    ]);

    // South America
    draw_poly(&[
        (-80.0, 10.0),
        (-35.0, -5.0),
        (-40.0, -22.0),
        (-55.0, -35.0),
        (-65.0, -55.0),
        (-75.0, -45.0),
        (-80.0, 0.0),
    ]);

    // Eurasia
    draw_poly(&[
        (-10.0, 36.0),
        (30.0, 36.0),
        (40.0, 30.0),
        (60.0, 25.0),
        (100.0, 10.0),
        (120.0, 20.0),
        (140.0, 40.0),
        (170.0, 65.0),
        (100.0, 75.0),
        (40.0, 70.0),
        (10.0, 55.0),
        (-10.0, 42.0),
    ]);

    // Africa
    draw_poly(&[
        (-15.0, 35.0),
        (35.0, 30.0),
        (50.0, 12.0),
        (42.0, -10.0),
        (30.0, -34.0),
        (18.0, -34.0),
        (10.0, 5.0),
        (-15.0, 15.0),
    ]);

    // Australia
    draw_poly(&[
        (115.0, -20.0),
        (150.0, -15.0),
        (150.0, -35.0),
        (135.0, -35.0),
        (115.0, -30.0),
    ]);

    context.set_source_rgba(1.0, 1.0, 1.0, 0.12);
    let _ = context.fill_preserve();
    context.set_source_rgba(1.0, 1.0, 1.0, 0.18);
    context.set_line_width(0.6);
    let _ = context.stroke();
}

fn normalize_to_lon_lat(bounds: [f64; 4], epsg: Option<u32>) -> (f64, f64, f64, f64) {
    let x_min = bounds[0].min(bounds[2]);
    let x_max = bounds[0].max(bounds[2]);
    let y_min = bounds[1].min(bounds[3]);
    let y_max = bounds[1].max(bounds[3]);

    let (lon_min, lat_min, lon_max, lat_max) = match epsg {
        Some(code @ 32601..=32660) | Some(code @ 32701..=32760) => {
            let is_south = code >= 32701;
            let zone = if is_south { code - 32700 } else { code - 32600 };
            let central_lon = (zone as f64) * 6.0 - 183.0;

            let northing_min = if is_south {
                y_min - 10_000_000.0
            } else {
                y_min
            };
            let northing_max = if is_south {
                y_max - 10_000_000.0
            } else {
                y_max
            };

            let lat1 = northing_min / 111_319.5;
            let lat2 = northing_max / 111_319.5;
            let avg_lat = ((lat1 + lat2) * 0.5).to_radians();
            let cos_lat = avg_lat.cos().abs().max(0.01);

            let lon1 = central_lon + (x_min - 500_000.0) / (111_319.5 * cos_lat);
            let lon2 = central_lon + (x_max - 500_000.0) / (111_319.5 * cos_lat);

            (lon1, lat1, lon2, lat2)
        }
        Some(3857) => {
            let lon1 = (x_min / 20_037_508.34) * 180.0;
            let lon2 = (x_max / 20_037_508.34) * 180.0;
            let lat1 = (180.0 / std::f64::consts::PI)
                * (2.0 * (y_min / 6_378_137.0).exp().atan() - std::f64::consts::FRAC_PI_2);
            let lat2 = (180.0 / std::f64::consts::PI)
                * (2.0 * (y_max / 6_378_137.0).exp().atan() - std::f64::consts::FRAC_PI_2);
            (lon1, lat1, lon2, lat2)
        }
        _ => {
            if x_min >= -180.0 && x_max <= 180.0 && y_min >= -90.0 && y_max <= 90.0 {
                (x_min, y_min, x_max, y_max)
            } else {
                (
                    x_min.clamp(-180.0, 180.0),
                    y_min.clamp(-90.0, 90.0),
                    x_max.clamp(-180.0, 180.0),
                    y_max.clamp(-90.0, 90.0),
                )
            }
        }
    };

    let min_lon = lon_min.min(lon_max).clamp(-180.0, 180.0);
    let max_lon = lon_min.max(lon_max).clamp(-180.0, 180.0);
    let min_lat = lat_min.min(lat_max).clamp(-90.0, 90.0);
    let max_lat = lat_min.max(lat_max).clamp(-90.0, 90.0);

    (min_lon, min_lat, max_lon, max_lat)
}

pub(super) fn metadata_value(label: &str) -> (gtk::Box, gtk::Label) {
    let group = gtk::Box::new(gtk::Orientation::Vertical, 2);
    group.set_hexpand(true);
    group.set_valign(gtk::Align::Center);
    let heading = gtk::Label::new(Some(label));
    heading.add_css_class("preview-metadata-label");
    heading.set_xalign(0.0);
    let value = gtk::Label::new(Some("—"));
    value.add_css_class("preview-metadata-value");
    value.set_ellipsize(gtk::pango::EllipsizeMode::End);
    value.set_xalign(0.0);
    group.append(&heading);
    group.append(&value);
    (group, value)
}

fn metadata_rating(label: &str) -> (gtk::Box, Vec<gtk::Button>, Vec<gtk::Image>) {
    let group = gtk::Box::new(gtk::Orientation::Vertical, 2);
    group.set_hexpand(true);
    group.set_valign(gtk::Align::Center);
    let heading = gtk::Label::new(Some(label));
    heading.add_css_class("preview-metadata-label");
    heading.set_xalign(0.0);
    let stars_box = gtk::Box::new(gtk::Orientation::Horizontal, 1);
    stars_box.set_valign(gtk::Align::Center);
    let mut buttons = Vec::with_capacity(5);
    let mut images = Vec::with_capacity(5);
    for i in 0..5 {
        let btn = gtk::Button::new();
        btn.add_css_class("preview-rating-star");
        btn.add_css_class("flat");
        let img = crate::assets::text_icon(crate::assets::icons::STAR, 13);
        btn.set_child(Some(&img));
        btn.set_tooltip_text(Some(&format!(
            "Rate {} star{}",
            i + 1,
            if i == 0 { "" } else { "s" }
        )));
        stars_box.append(&btn);
        buttons.push(btn);
        images.push(img);
    }
    group.append(&heading);
    group.append(&stars_box);
    group.set_visible(false);
    (group, buttons, images)
}

fn set_pdf_page_texture(
    overlay: &gtk::Overlay,
    picture: &gtk::Picture,
    png: Vec<u8>,
    target_width: i32,
) {
    let Ok(texture) = gtk::gdk::Texture::from_bytes(&glib::Bytes::from_owned(png)) else {
        return;
    };
    picture.set_paintable(Some(&texture));
    resize_pdf_page(overlay, picture, target_width);
}

fn preview_width_for_empty_space(available: i32, occupied: i32) -> i32 {
    available.saturating_sub(occupied).max(MIN_WIDTH)
}

fn pdf_zoom_after_scroll(current: f64, dy: f64) -> f64 {
    (current * (-dy * 0.14).exp()).clamp(PDF_MIN_ZOOM, PDF_MAX_ZOOM)
}

fn pdf_scrollbar_at(scroll: &gtk::ScrolledWindow, horizontal: f64, vertical: f64) -> bool {
    let point = gtk::graphene::Point::new(horizontal as f32, vertical as f32);
    [scroll.hscrollbar(), scroll.vscrollbar()]
        .iter()
        .any(|bar| {
            bar.is_mapped()
                && bar
                    .compute_bounds(scroll)
                    .is_some_and(|bounds| bounds.contains_point(&point))
        })
}

fn pdf_page_width(scroll: &gtk::ScrolledWindow, zoom: f64) -> i32 {
    let fit_width = scroll.width().saturating_sub(PDF_PAGE_GAP * 2).max(1);
    (f64::from(fit_width) * zoom).round() as i32
}

fn resize_pdf_pages(
    pages: &HashMap<i32, (gtk::Overlay, gtk::Picture, gtk::DrawingArea)>,
    width: i32,
) {
    for (overlay, picture, _) in pages.values() {
        resize_pdf_page(overlay, picture, width);
    }
}

fn resize_pdf_page(overlay: &gtk::Overlay, picture: &gtk::Picture, target_width: i32) {
    let Some(paintable) = picture.paintable() else {
        overlay.set_size_request(if target_width > 0 { target_width } else { -1 }, 560);
        return;
    };
    let texture_width = paintable.intrinsic_width();
    let texture_height = paintable.intrinsic_height();
    let width = if target_width > 0 {
        target_width
    } else if overlay.width() > 1 {
        overlay.width()
    } else {
        return;
    };
    if texture_width > 0 && texture_height > 0 {
        let ratio = f64::from(texture_width) / f64::from(texture_height);
        overlay.set_size_request(width, (f64::from(width) / ratio).round() as i32);
    }
}

fn preserve_pdf_view_center(scroll: &gtk::ScrolledWindow, factor: f64) {
    let horizontal = scroll.hadjustment();
    let vertical = scroll.vadjustment();
    let horizontal_center = horizontal.value() + horizontal.page_size() / 2.0;
    let vertical_center = vertical.value() + vertical.page_size() / 2.0;
    glib::idle_add_local_once(glib::clone!(
        #[weak]
        scroll,
        move || {
            set_adjustment_value(
                &scroll.hadjustment(),
                horizontal_center * factor - scroll.hadjustment().page_size() / 2.0,
            );
            set_adjustment_value(
                &scroll.vadjustment(),
                vertical_center * factor - scroll.vadjustment().page_size() / 2.0,
            );
        }
    ));
}

fn set_adjustment_value(adjustment: &gtk::Adjustment, value: f64) {
    let maximum = (adjustment.upper() - adjustment.page_size()).max(adjustment.lower());
    adjustment.set_value(value.clamp(adjustment.lower(), maximum));
}

fn clear_box(box_: &gtk::Box) {
    while let Some(child) = box_.first_child() {
        box_.remove(&child);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PdfDrag {
    Idle,
    Pan,
    Select,
}

fn pdf_page_at(
    scroll: &gtk::ScrolledWindow,
    pages: &HashMap<i32, (gtk::Overlay, gtk::Picture, gtk::DrawingArea)>,
    layers: &HashMap<i32, Arc<PdfTextLayer>>,
    x: f64,
    y: f64,
) -> Option<(i32, gtk::DrawingArea, Arc<PdfTextLayer>, f32, f32)> {
    for (page, (_, _, area)) in pages {
        let Some(layer) = layers.get(page) else {
            continue;
        };
        let Some(point) =
            scroll.compute_point(area, &gtk::graphene::Point::new(x as f32, y as f32))
        else {
            continue;
        };
        let (ox, oy, s) =
            pdf_text::image_bounds(layer, f64::from(area.width()), f64::from(area.height()));
        let px = (f64::from(point.x()) - ox) / s;
        let py = (f64::from(point.y()) - oy) / s;
        if px >= 0.0
            && py >= 0.0
            && px <= f64::from(layer.width)
            && py <= f64::from(layer.height)
            && pdf_text::hit_text(layer, px as f32, py as f32)
        {
            return Some((*page, area.clone(), layer.clone(), px as f32, py as f32));
        }
    }
    None
}

fn pdf_desired_ranges(
    layers: &HashMap<i32, Arc<PdfTextLayer>>,
    anchor: (i32, usize),
    caret: (i32, usize),
    granularity: u8,
) -> HashMap<i32, (usize, usize)> {
    let (anchor_page, anchor) = anchor;
    let (current_page, caret) = caret;
    let snap_lo = |layer: &PdfTextLayer, index: usize| match granularity {
        2 => pdf_text::word_range(layer, index).0,
        3 => pdf_text::line_range(layer, index).0,
        _ => index,
    };
    let snap_hi = |layer: &PdfTextLayer, index: usize| match granularity {
        2 => pdf_text::word_range(layer, index).1,
        3 => pdf_text::line_range(layer, index).1,
        _ => index,
    };
    let (first, last, first_start, last_end) = if anchor_page <= current_page {
        (anchor_page, current_page, anchor, caret)
    } else {
        (current_page, anchor_page, caret, anchor)
    };
    let mut desired = HashMap::new();
    for page in first..=last {
        let Some(layer) = layers.get(&page) else {
            continue;
        };
        let len = pdf_text::len(layer);
        let (start, end) = match (page == first, page == last) {
            (true, true) => (
                snap_lo(layer, first_start.min(last_end)),
                snap_hi(layer, first_start.max(last_end)),
            ),
            (true, false) => (snap_lo(layer, first_start), len),
            (false, true) => (0, snap_hi(layer, last_end)),
            _ => (0, len),
        };
        let (start, end) = (start.min(end), end.min(len));
        if start != end {
            desired.insert(page, (start, end));
        }
    }
    desired
}

fn pdf_drop_unselected_layer(
    layers: &RefCell<HashMap<i32, Arc<PdfTextLayer>>>,
    ranges: &RefCell<HashMap<i32, (usize, usize)>>,
    page: i32,
) {
    if !ranges.borrow().contains_key(&page) {
        layers.borrow_mut().remove(&page);
    }
}

fn pdf_apply_ranges(
    ranges: &RefCell<HashMap<i32, (usize, usize)>>,
    layers: &RefCell<HashMap<i32, Arc<PdfTextLayer>>>,
    pages: &HashMap<i32, (gtk::Overlay, gtk::Picture, gtk::DrawingArea)>,
    desired: HashMap<i32, (usize, usize)>,
) {
    let mut selected = ranges.borrow_mut();
    let mut dirty: Vec<i32> = desired
        .iter()
        .filter(|(page, range)| selected.get(*page) != Some(range))
        .map(|(page, _)| *page)
        .collect();
    dirty.extend(
        selected
            .keys()
            .filter(|page| !desired.contains_key(*page))
            .copied(),
    );
    *selected = desired;
    drop(selected);
    for page in &dirty {
        if !pages.contains_key(page) {
            pdf_drop_unselected_layer(layers, ranges, *page);
        }
    }
    for page in dirty {
        if let Some((_, _, area)) = pages.get(&page) {
            area.queue_draw();
        }
    }
}

fn pdf_page_near(
    scroll: &gtk::ScrolledWindow,
    pages: &HashMap<i32, (gtk::Overlay, gtk::Picture, gtk::DrawingArea)>,
    layers: &HashMap<i32, Arc<PdfTextLayer>>,
    x: f64,
    y: f64,
) -> Option<(i32, Arc<PdfTextLayer>, f32, f32)> {
    let mut nearest: Option<(i32, Arc<PdfTextLayer>, f32, f32, f64)> = None;
    for (page, (_, _, area)) in pages {
        let Some(layer) = layers.get(page) else {
            continue;
        };
        let Some(point) =
            scroll.compute_point(area, &gtk::graphene::Point::new(x as f32, y as f32))
        else {
            continue;
        };
        let (ox, oy, s) =
            pdf_text::image_bounds(layer, f64::from(area.width()), f64::from(area.height()));
        let (px, py) = (
            (f64::from(point.x()) - ox) / s,
            (f64::from(point.y()) - oy) / s,
        );
        let dx = px.clamp(0.0, f64::from(layer.width)) - px;
        let dy = py.clamp(0.0, f64::from(layer.height)) - py;
        let distance = dx * dx + dy * dy;
        let better = nearest.as_ref().is_none_or(|(.., best)| distance < *best);
        if better {
            nearest = Some((
                *page,
                layer.clone(),
                (px.clamp(0.0, f64::from(layer.width))) as f32,
                (py.clamp(0.0, f64::from(layer.height))) as f32,
                distance,
            ));
        }
    }
    nearest.map(|(page, layer, px, py, _)| (page, layer, px, py))
}

fn pdf_selected_text(
    layers: &HashMap<i32, Arc<PdfTextLayer>>,
    ranges: &HashMap<i32, (usize, usize)>,
) -> String {
    let mut pages: Vec<_> = ranges.iter().collect();
    pages.sort_by_key(|(page, _)| **page);
    let mut text = String::new();
    for (page, &(start, end)) in pages {
        let Some(layer) = layers.get(page) else {
            continue;
        };
        let part = pdf_text::selection_text(layer, start, end);
        if part.is_empty() {
            continue;
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&part);
    }
    text
}

fn pdf_shortcut_modifiers(modifiers: gtk::gdk::ModifierType) -> bool {
    modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
        && !modifiers
            .intersects(gtk::gdk::ModifierType::SHIFT_MASK | gtk::gdk::ModifierType::ALT_MASK)
}

fn pdf_selection_color() -> Option<gtk::gdk::RGBA> {
    crate::ui::theme::ThemeManager::shared()
        .current_tokens()
        .and_then(|tokens| gtk::gdk::RGBA::parse(&tokens.accent).ok())
}

fn rounded_rect(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    use std::f64::consts::{FRAC_PI_2, PI};
    let r = r.min(w / 2.0).min(h / 2.0);
    cr.new_sub_path();
    cr.arc(x + r, y + r, r, PI, 3.0 * FRAC_PI_2);
    cr.arc(x + w - r, y + r, r, 3.0 * FRAC_PI_2, 2.0 * PI);
    cr.arc(x + w - r, y + h - r, r, 0.0, FRAC_PI_2);
    cr.arc(x + r, y + h - r, r, FRAC_PI_2, PI);
    cr.close_path();
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod office_tests;

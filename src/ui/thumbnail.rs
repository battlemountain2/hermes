// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use gtk::{gdk, gio, glib, prelude::*};

mod disk;
mod scheduling;

use crate::{
    model::{FileEntry, MetadataValue},
    sandbox::{Cancellation, ParseOperation},
    services::{
        FormatCapabilities, FormatFamily, ThumbnailHandler, capabilities_by_name, classify_by_mime,
        classify_by_name,
    },
};

#[derive(Clone, Copy)]
pub(crate) struct PreviewPolicy {
    pub max_bytes: u64,
    pub streaming_media: bool,
    pub audio: bool,
    pub images: bool,
    pub videos: bool,
    pub pdf: bool,
    pub spreadsheets: bool,
    pub code: bool,
}

impl PreviewPolicy {
    pub(crate) fn current() -> Self {
        let manager = super::theme::ThemeManager::shared();
        Self {
            max_bytes: u64::from(manager.max_preview_size_mb().clamp(1, 500)) * 1_000_000,
            streaming_media: false,
            audio: manager.preview_audio(),
            images: manager.preview_images(),
            videos: manager.preview_videos(),
            pdf: manager.preview_pdf(),
            spreadsheets: manager.preview_spreadsheets(),
            code: manager.preview_code(),
        }
    }

    pub(crate) fn for_streaming_preview(mut self) -> Self {
        self.streaming_media = true;
        self
    }

    pub(crate) fn check(self, family: FormatFamily, size: Option<u64>) -> Result<(), String> {
        let enabled = match family {
            FormatFamily::Audio => self.audio,
            FormatFamily::Image
            | FormatFamily::Svg
            | FormatFamily::GeoTiff
            | FormatFamily::Heif
            | FormatFamily::RawImage => self.images,
            FormatFamily::Video => self.videos,
            FormatFamily::Pdf => self.pdf,
            FormatFamily::Spreadsheet => self.spreadsheets,
            FormatFamily::PlainText => self.code,
            _ => true,
        };
        if !enabled {
            return Err("Previews for this file format are disabled in Settings".into());
        }
        if !(self.streaming_media && matches!(family, FormatFamily::Audio | FormatFamily::Video))
            && size.is_some_and(|size| size > self.max_bytes)
        {
            return Err(format!(
                "File exceeds the maximum preview size ({} MB)",
                self.max_bytes / 1_000_000
            ));
        }
        Ok(())
    }

    pub(crate) fn check_entry(
        self,
        entry: &FileEntry,
        content_type: Option<&str>,
    ) -> Result<(), String> {
        if entry.is_directory() {
            return Ok(());
        }
        let size = match entry.size {
            MetadataValue::Known(size) => Some(size),
            _ => None,
        };
        self.check_formats(entry, content_type, size)
    }

    fn check_formats(
        self,
        entry: &FileEntry,
        content_type: Option<&str>,
        size: Option<u64>,
    ) -> Result<(), String> {
        let named = classify_by_name(&entry.native_name);
        let detected = content_type.map(|content_type| {
            let family = classify_by_mime(content_type);
            if family == FormatFamily::Unknown && gio::content_type_is_a(content_type, "text/plain")
            {
                FormatFamily::PlainText
            } else {
                family
            }
        });
        let streamed = self.streaming_media
            && std::iter::once(named)
                .chain(detected)
                .any(|family| matches!(family, FormatFamily::Audio | FormatFamily::Video));
        for family in std::iter::once(named).chain(detected) {
            let deferred_size = family == FormatFamily::Unknown
                && (streamed || (self.streaming_media && content_type.is_none()));
            self.check(family, if deferred_size { None } else { size })?;
        }
        Ok(())
    }

    pub(crate) fn check_source(
        self,
        entry: &FileEntry,
        content_type: &str,
        size: Option<u64>,
    ) -> Result<(), String> {
        self.check_entry(entry, Some(content_type))?;
        if entry.is_directory() {
            return Ok(());
        }
        let size =
            size.ok_or_else(|| "File size is unavailable; preview was not loaded".to_owned())?;
        self.check_formats(entry, Some(content_type), Some(size))
    }
}

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
const MAX_CACHE_ENTRIES: usize = 1024;
const MAX_CACHE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Default)]
struct TextureCache {
    entries: HashMap<ThumbnailKey, (gdk::Texture, usize)>,
    recent: VecDeque<ThumbnailKey>,
    byte_count: usize,
}

impl TextureCache {
    fn candidate(&self, path: &Path, thumbnail_size: i32) -> Option<ThumbnailKey> {
        self.recent
            .iter()
            .rev()
            .find(|key| key.path == path && key.thumbnail_size == thumbnail_size)
            .cloned()
    }

    fn get(&mut self, key: &ThumbnailKey) -> Option<gdk::Texture> {
        let texture = self.entries.get(key)?.0.clone();
        self.recent.retain(|candidate| candidate != key);
        self.recent.push_back(key.clone());
        Some(texture)
    }

    fn insert(&mut self, key: ThumbnailKey, texture: gdk::Texture) {
        let approx_bytes = (texture.width().max(1) as usize)
            .saturating_mul(texture.height().max(1) as usize)
            .saturating_mul(4);
        if approx_bytes > MAX_CACHE_BYTES {
            return;
        }
        self.entries.retain(|candidate, _| {
            candidate.path != key.path || candidate.thumbnail_size != key.thumbnail_size
        });
        self.byte_count = self.entries.values().map(|(_, bytes)| *bytes).sum();
        self.recent
            .retain(|candidate| self.entries.contains_key(candidate));
        self.byte_count = self.byte_count.saturating_add(approx_bytes);
        self.recent.push_back(key.clone());
        self.entries.insert(key, (texture, approx_bytes));
        while self.entries.len() > MAX_CACHE_ENTRIES || self.byte_count > MAX_CACHE_BYTES {
            let Some(oldest) = self.recent.pop_front() else {
                break;
            };
            if let Some((_, removed)) = self.entries.remove(&oldest) {
                self.byte_count = self.byte_count.saturating_sub(removed);
            }
        }
    }
}

thread_local! {
    static ACTIVE_REQUESTS: RefCell<HashMap<usize, ActiveRequest>> =
        RefCell::new(HashMap::new());
    static THUMBNAIL_CACHE: RefCell<ThumbnailCache> = RefCell::new(ThumbnailCache::default());
    static TEXTURE_CACHE: RefCell<TextureCache> = RefCell::new(TextureCache::default());
    static CACHE_GENERATION: Cell<u64> = const { Cell::new(0) };
    static CLEARING_CACHE: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn cache_directory() -> PathBuf {
    disk::root()
}

fn invalidate_memory_cache() {
    CACHE_GENERATION.with(|generation| generation.set(generation.get().wrapping_add(1)));
    THUMBNAIL_CACHE.with(|cache| *cache.borrow_mut() = ThumbnailCache::default());
    TEXTURE_CACHE.with(|cache| *cache.borrow_mut() = TextureCache::default());
    ACTIVE_REQUESTS.with(|requests| {
        for (_, request) in requests.borrow_mut().drain() {
            request.cancellation.cancel();
            if let Some(image) = request.image.upgrade() {
                for handler in request.wake_handlers {
                    image.disconnect(handler);
                }
            }
        }
    });
    scheduling::wake();
}

pub(super) async fn clear_cache() -> Result<usize, String> {
    if CLEARING_CACHE.with(|clearing| clearing.replace(true)) {
        return Err("Thumbnail cache clear is already running".into());
    }
    invalidate_memory_cache();
    let result = gio::spawn_blocking(disk::clear)
        .await
        .map_err(|_| "Thumbnail cache worker did not complete".to_owned())
        .and_then(|result| result);
    CLEARING_CACHE.with(|clearing| clearing.set(false));
    result
}

struct ActiveRequest {
    id: u64,
    image: glib::WeakRef<gtk::Image>,
    cancellation: Cancellation,
    wake_handlers: Vec<glib::SignalHandlerId>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ThumbnailKey {
    path: PathBuf,
    identity: SourceIdentity,
    source_path: PathBuf,
    source_identity: SourceIdentity,
    thumbnail_size: i32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
struct SourceIdentity {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl SourceIdentity {
    fn read(path: &Path) -> Option<Self> {
        let metadata = path.metadata().ok()?;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ThumbnailSource {
    key: ThumbnailKey,
    operation: ParseOperation,
}

impl ThumbnailSource {
    fn unchanged(&self) -> bool {
        SourceIdentity::read(&self.key.path) == Some(self.key.identity)
            && (self.key.source_path == self.key.path
                || SourceIdentity::read(&self.key.source_path) == Some(self.key.source_identity))
    }
}

#[derive(Default)]
struct ThumbnailCache {
    entries: HashMap<ThumbnailKey, glib::Bytes>,
    recent: VecDeque<ThumbnailKey>,
    byte_count: usize,
}

impl ThumbnailCache {
    fn preview(&mut self, path: &Path) -> Option<(ThumbnailKey, glib::Bytes)> {
        let key = self
            .recent
            .iter()
            .rev()
            .find(|key| key.path == path && key.source_path == path)?
            .clone();
        self.get(&key).map(|bytes| (key, bytes))
    }

    fn candidate(&self, path: &Path, thumbnail_size: i32) -> Option<ThumbnailKey> {
        self.recent
            .iter()
            .rev()
            .find(|key| key.path == path && key.thumbnail_size == thumbnail_size)
            .cloned()
    }

    fn get(&mut self, key: &ThumbnailKey) -> Option<glib::Bytes> {
        let bytes = self.entries.get(key)?.clone();
        self.recent.retain(|candidate| candidate != key);
        self.recent.push_back(key.clone());
        Some(bytes)
    }

    fn insert(&mut self, key: ThumbnailKey, bytes: glib::Bytes) {
        if bytes.len() > MAX_CACHE_BYTES {
            return;
        }
        self.entries.retain(|candidate, _| {
            candidate.path != key.path || candidate.thumbnail_size != key.thumbnail_size
        });
        self.byte_count = self.entries.values().map(|bytes| bytes.len()).sum();
        self.recent
            .retain(|candidate| self.entries.contains_key(candidate));
        self.byte_count = self.byte_count.saturating_add(bytes.len());
        self.recent.push_back(key.clone());
        self.entries.insert(key, bytes);
        while self.entries.len() > MAX_CACHE_ENTRIES || self.byte_count > MAX_CACHE_BYTES {
            let Some(oldest) = self.recent.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.byte_count = self.byte_count.saturating_sub(removed.len());
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ThumbnailKind {
    FolderAlbum,
    AudioAlbum,
    Sandboxed(ParseOperation),
}

pub(super) async fn cached_preview_bytes(path: &Path) -> Option<glib::Bytes> {
    cached_preview_bytes_with_policy(path, PreviewPolicy::current).await
}

async fn cached_preview_bytes_with_policy(
    path: &Path,
    current_policy: impl Fn() -> PreviewPolicy,
) -> Option<glib::Bytes> {
    if CLEARING_CACHE.with(Cell::get) {
        return None;
    }
    let family = classify_by_name(path.as_os_str());
    current_policy().check(family, None).ok()?;
    let generation = CACHE_GENERATION.with(Cell::get);
    if let Some((key, bytes)) = THUMBNAIL_CACHE.with(|cache| cache.borrow_mut().preview(path)) {
        let size = key.identity.size;
        current_policy().check(family, Some(size)).ok()?;
        let unchanged =
            gio::spawn_blocking(move || SourceIdentity::read(&key.path) == Some(key.identity))
                .await
                .ok()?;
        if CACHE_GENERATION.with(Cell::get) != generation {
            return None;
        }
        if unchanged {
            current_policy().check(family, Some(size)).ok()?;
            return Some(bytes);
        }
    }
    let path = path.to_owned();
    let worker_path = path.clone();
    let policy = current_policy();
    let (bytes, size) = gio::spawn_blocking(move || {
        let size = SourceIdentity::read(&worker_path)?.size;
        policy
            .check(classify_by_name(worker_path.as_os_str()), Some(size))
            .ok()?;
        Some((disk::preview(&worker_path)?, size))
    })
    .await
    .ok()??;
    if CACHE_GENERATION.with(Cell::get) != generation {
        return None;
    }
    current_policy().check(family, Some(size)).ok()?;
    Some(glib::Bytes::from_owned(bytes))
}

pub(super) fn set_thumbnail_or_icon(
    image: &gtk::Image,
    entry: &FileEntry,
    fallback_icon: &str,
    icon_size: i32,
    thumbnail_size: i32,
) {
    let audio = !entry.is_directory() && crate::app::music_order::is_audio(entry);
    let fallback_icon = if audio {
        crate::assets::icons::MUSIC
    } else {
        fallback_icon
    };
    let (image_id, request, cancellation) = set_fallback_icon(image, fallback_icon, icon_size);
    if CLEARING_CACHE.with(Cell::get) {
        return;
    }

    let Some(path) = entry.location.native_path().map(Path::to_path_buf) else {
        return;
    };
    if entry.is_directory() && fallback_icon != crate::assets::icons::MUSIC {
        mark_nonempty_folder(image, image_id, request, path.clone(), cancellation.clone());
    }
    if path.extension().and_then(std::ffi::OsStr::to_str) == Some("desktop") {
        let weak_image = image.downgrade();
        let worker_cancellation = cancellation.clone();
        glib::MainContext::default().spawn_local(async move {
            let Ok(Some(icon)) =
                gio::spawn_blocking(move || desktop_icon(&path, &worker_cancellation)).await
            else {
                return;
            };
            if request_is_current(image_id, request, &cancellation)
                && let Some(image) = weak_image.upgrade()
                && let Ok(icon) = gio::Icon::for_string(&icon)
            {
                crate::assets::remove_primary_icon(&image);
                image.set_from_gicon(&icon);
                image.set_pixel_size(thumbnail_size.clamp(16, 256));
            }
        });
        return;
    }
    let kind = if entry.is_directory() {
        ThumbnailKind::FolderAlbum
    } else if audio {
        ThumbnailKind::AudioAlbum
    } else if let FormatCapabilities {
        thumbnail: Some(handler),
        ..
    } = capabilities_by_name(path.as_os_str())
    {
        ThumbnailKind::Sandboxed(thumbnail_operation(handler))
    } else {
        return;
    };
    let thumbnail_size = thumbnail_size.clamp(16, 256);
    scheduling::enqueue(
        image,
        image_id,
        request,
        cancellation,
        path,
        kind,
        thumbnail_size,
    );
}

fn desktop_icon(path: &Path, cancellation: &Cancellation) -> Option<String> {
    if cancellation.is_cancelled() {
        return None;
    }
    let identity = SourceIdentity::read(path)?;
    let icon = crate::platform::desktop_file::icon(path)?;
    (!cancellation.is_cancelled() && SourceIdentity::read(path) == Some(identity)).then_some(icon)
}

fn request_is_current(image_id: usize, request: u64, cancellation: &Cancellation) -> bool {
    !cancellation.is_cancelled()
        && ACTIVE_REQUESTS.with(|requests| {
            requests
                .borrow()
                .get(&image_id)
                .is_some_and(|active| active.id == request && !active.cancellation.is_cancelled())
        })
}

fn complete_thumbnail(
    image_id: usize,
    request: u64,
    cancellation: &Cancellation,
    key: ThumbnailKey,
    bytes: glib::Bytes,
    apply: impl FnOnce(&glib::Bytes) -> bool,
) {
    if request_is_current(image_id, request, cancellation)
        && apply(&bytes)
        && request_is_current(image_id, request, cancellation)
    {
        THUMBNAIL_CACHE.with(|cache| cache.borrow_mut().insert(key, bytes));
    }
}

fn thumbnail_operation(handler: ThumbnailHandler) -> ParseOperation {
    match handler {
        ThumbnailHandler::Image => ParseOperation::ThumbnailImage,
        ThumbnailHandler::Heif => ParseOperation::ThumbnailHeif,
        ThumbnailHandler::RawImage => ParseOperation::ThumbnailRaw,
        ThumbnailHandler::Pdf => ParseOperation::ThumbnailPdf,
        ThumbnailHandler::Media => ParseOperation::ThumbnailVideo,
        ThumbnailHandler::Model => ParseOperation::PreviewModel,
        ThumbnailHandler::Cover => ParseOperation::PreviewArchiveCover,
        ThumbnailHandler::Office => ParseOperation::ThumbnailOffice,
    }
}

fn complete_thumbnail_texture(
    image_id: usize,
    request: u64,
    cancellation: &Cancellation,
    key: ThumbnailKey,
    texture: gdk::Texture,
    apply: impl FnOnce(&gdk::Texture) -> bool,
) {
    if request_is_current(image_id, request, cancellation)
        && apply(&texture)
        && request_is_current(image_id, request, cancellation)
    {
        TEXTURE_CACHE.with(|cache| cache.borrow_mut().insert(key, texture));
    }
}

fn mark_nonempty_folder(
    image: &gtk::Image,
    image_id: usize,
    request: u64,
    path: PathBuf,
    cancellation: Cancellation,
) {
    if cancellation.is_cancelled() {
        return;
    }
    let weak_image = glib::WeakRef::new();
    weak_image.set(Some(image));
    let worker_cancellation = cancellation.clone();
    glib::MainContext::default().spawn_local(async move {
        if worker_cancellation.is_cancelled() {
            return;
        }
        let Ok(nonempty) = gio::spawn_blocking(move || {
            if worker_cancellation.is_cancelled() {
                return false;
            }
            if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.nlink() > 2) {
                return true;
            }
            std::fs::read_dir(path)
                .ok()
                .and_then(|mut entries| entries.next())
                .is_some()
        })
        .await
        else {
            return;
        };
        if !nonempty || cancellation.is_cancelled() {
            return;
        }
        let is_current = ACTIVE_REQUESTS.with(|requests| {
            requests
                .borrow()
                .get(&image_id)
                .is_some_and(|active| active.id == request && !active.cancellation.is_cancelled())
        });
        if is_current
            && let Some(image) = weak_image.upgrade()
            && crate::assets::has_primary_icon(&image)
        {
            crate::assets::set_primary_icon(&image, crate::assets::icons::FOLDER_FILLED);
        }
    });
}

fn apply_texture(image: &gtk::Image, texture: &gdk::Texture, thumbnail_size: i32) -> bool {
    crate::assets::remove_primary_icon(image);
    image.set_pixel_size(thumbnail_size);
    image.set_size_request(thumbnail_size, thumbnail_size);
    image.set_paintable(Some(texture));
    image.set_opacity(1.0);
    true
}

fn apply_thumbnail(image: &gtk::Image, bytes: &glib::Bytes, thumbnail_size: i32) -> bool {
    if let Ok(texture) = gdk::Texture::from_bytes(bytes) {
        return apply_texture(image, &texture, thumbnail_size);
    }
    false
}

pub(super) fn show_fallback_icon(image: &gtk::Image, icon: &str, size: i32) {
    set_fallback_icon(image, icon, size);
}

pub(super) fn cancel_thumbnail(image: &gtk::Image) {
    ACTIVE_REQUESTS.with(|requests| {
        if let Some(request) = requests.borrow_mut().remove(&(image.as_ptr() as usize)) {
            request.cancellation.cancel();
            for handler in request.wake_handlers {
                image.disconnect(handler);
            }
        }
    });
    scheduling::wake();
}

fn set_fallback_icon(image: &gtk::Image, icon: &str, size: i32) -> (usize, u64, Cancellation) {
    let request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    let image_id = image.as_ptr() as usize;
    let weak_image = glib::WeakRef::new();
    weak_image.set(Some(image));
    let cancellation = Cancellation::default();
    let wake_handlers = vec![
        image.connect_map(|_| scheduling::wake()),
        image.connect_unmap(|_| scheduling::wake()),
    ];
    ACTIVE_REQUESTS.with(|requests| {
        let mut requests = requests.borrow_mut();
        requests.retain(|_, active| {
            let alive = active.image.upgrade().is_some();
            if !alive {
                active.cancellation.cancel();
            }
            alive
        });
        if let Some(previous) = requests.insert(
            image_id,
            ActiveRequest {
                id: request,
                image: weak_image,
                cancellation: cancellation.clone(),
                wake_handlers,
            },
        ) {
            previous.cancellation.cancel();
            for handler in previous.wake_handlers {
                image.disconnect(handler);
            }
        }
    });
    image.set_pixel_size(size);
    image.set_size_request(size, size);
    crate::assets::set_primary_icon(image, icon);
    (image_id, request, cancellation)
}

fn thumbnail_source(
    path: &Path,
    kind: ThumbnailKind,
    size: i32,
    candidate: Option<&ThumbnailKey>,
    find_cover: impl FnOnce(&Path) -> Option<(PathBuf, ParseOperation)>,
) -> Result<ThumbnailSource, String> {
    let identity =
        SourceIdentity::read(path).ok_or_else(|| "Thumbnail source is unavailable".to_owned())?;
    let (source_path, operation) = match kind {
        ThumbnailKind::Sandboxed(operation) => (path.to_path_buf(), operation),
        ThumbnailKind::AudioAlbum => {
            if let Some(candidate) = candidate
                && candidate.path == path
                && candidate.identity == identity
                && candidate.source_path != path
                && let Some(source_identity) = SourceIdentity::read(&candidate.source_path)
            {
                let mut key = candidate.clone();
                key.source_identity = source_identity;
                return Ok(ThumbnailSource {
                    key,
                    operation: ParseOperation::ThumbnailImage,
                });
            }
            (path.to_path_buf(), ParseOperation::ThumbnailVideo)
        }
        ThumbnailKind::FolderAlbum => {
            if let Some(candidate) = candidate
                && candidate.path == path
                && candidate.source_path.starts_with(path)
                && candidate.identity == identity
                && let Some(source_identity) = SourceIdentity::read(&candidate.source_path)
            {
                let operation =
                    if crate::services::classify_by_name(candidate.source_path.as_os_str())
                        == crate::services::FormatFamily::Audio
                    {
                        ParseOperation::ThumbnailVideo
                    } else {
                        ParseOperation::ThumbnailImage
                    };
                let mut key = candidate.clone();
                key.source_identity = source_identity;
                key.thumbnail_size = size;
                return Ok(ThumbnailSource { key, operation });
            }
            find_cover(path).ok_or_else(|| "No folder artwork was found".to_owned())?
        }
    };
    let source_identity = if source_path == path {
        identity
    } else {
        SourceIdentity::read(&source_path)
            .ok_or_else(|| "Folder artwork is unavailable".to_owned())?
    };
    Ok(ThumbnailSource {
        key: ThumbnailKey {
            path: path.to_path_buf(),
            identity,
            source_path,
            source_identity,
            thumbnail_size: size,
        },
        operation,
    })
}

fn render_thumbnail(
    source: &ThumbnailSource,
    cancellation: &Cancellation,
    render: impl FnOnce(&Path, ParseOperation, i32, &Cancellation) -> Result<Vec<u8>, String>,
) -> Result<Vec<u8>, String> {
    if cancellation.is_cancelled() || !source.unchanged() {
        return Err("Thumbnail source changed or request was cancelled".to_owned());
    }
    let png = render(
        &source.key.source_path,
        source.operation,
        source.key.thumbnail_size,
        cancellation,
    )?;
    if cancellation.is_cancelled() || !source.unchanged() {
        return Err("Thumbnail source changed or request was cancelled".to_owned());
    }
    Ok(png)
}

fn render_thumbnail_with_cover(
    mut source: ThumbnailSource,
    kind: ThumbnailKind,
    cancellation: &Cancellation,
    mut render: impl FnMut(&Path, ParseOperation, i32, &Cancellation) -> Result<Vec<u8>, String>,
) -> Result<(ThumbnailSource, Vec<u8>), String> {
    match render_thumbnail(&source, cancellation, &mut render) {
        Ok(png) => return Ok((source, png)),
        Err(error) => {
            if kind != ThumbnailKind::AudioAlbum
                || cancellation.is_cancelled()
                || !source.unchanged()
            {
                return Err(error);
            }
        }
    }
    let parent = source.key.path.parent().ok_or("No album folder")?;
    let (cover, operation) = folder_album_art(parent)
        .filter(|(_, operation)| *operation == ParseOperation::ThumbnailImage)
        .ok_or("No album artwork was found")?;
    source.key.source_identity = SourceIdentity::read(&cover).ok_or("Album artwork unavailable")?;
    source.key.source_path = cover;
    source.operation = operation;
    let png = render_thumbnail(&source, cancellation, render)?;
    Ok((source, png))
}

pub(crate) fn folder_album_art(directory: &Path) -> Option<(std::path::PathBuf, ParseOperation)> {
    // Artist folders keep art one level down (Artist/Album/cover.jpg), and
    // multi-disc albums one more (Artist/Album/Disc 1/cover.jpg). Search
    // breadth-first, deterministically and bounded, preferring a named
    // cover over embedded track art at each level. Symlinked and hidden
    // directories are never followed, and each directory is read once.
    let (art, mut frontier) = scan_folder(directory);
    if art.is_some() {
        return art;
    }
    for _ in 0..2 {
        frontier.sort();
        frontier.truncate(128);
        if frontier.is_empty() {
            break;
        }
        let mut embedded = None;
        let mut next = Vec::new();
        for child in &frontier {
            let (art, subdirs) = scan_folder(child);
            match art {
                Some(art @ (_, ParseOperation::ThumbnailImage)) => return Some(art),
                Some(art) => {
                    if embedded.is_none() {
                        embedded = Some(art);
                    }
                }
                None => {}
            }
            next.extend(subdirs);
        }
        if embedded.is_some() {
            return embedded;
        }
        frontier = next;
    }
    None
}

/// One bounded read of a folder: its direct album art (named cover first,
/// embedded track art second) plus its non-hidden, non-symlink subdirectories.
fn scan_folder(
    directory: &Path,
) -> (
    Option<(std::path::PathBuf, ParseOperation)>,
    Vec<std::path::PathBuf>,
) {
    let mut embedded = None;
    let mut images = Vec::new();
    let mut subdirs = Vec::new();
    let Ok(entries) = std::fs::read_dir(directory) else {
        return (None, subdirs);
    };
    for entry in entries.flatten().take(4096) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let hidden = name.to_str().is_some_and(|name| name.starts_with('.'));
        if file_type.is_dir() {
            if !hidden && subdirs.len() < 512 {
                subdirs.push(entry.path());
            }
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        let extension = path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .map(str::to_ascii_lowercase);
        if crate::services::classify_by_name(path.as_os_str())
            == crate::services::FormatFamily::Audio
            && embedded
                .as_ref()
                .is_none_or(|(candidate, _)| &path < candidate)
        {
            embedded = Some((path.clone(), ParseOperation::ThumbnailVideo));
        }
        if matches!(extension.as_deref(), Some("jpg" | "jpeg" | "png" | "webp")) {
            let stem = path
                .file_stem()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let rank = match stem.as_str() {
                "cover" => Some(0),
                "folder" => Some(1),
                "albumart" | "album-art" => Some(2),
                "front" => Some(3),
                "artist" => Some(4),
                "fanart" => Some(5),
                _ => None,
            };
            if let Some(rank) = rank {
                images.push((rank, path));
            }
        }
    }
    images.sort();
    let art = images
        .into_iter()
        .next()
        .map(|(_, path)| (path, ParseOperation::ThumbnailImage))
        .or(embedded);
    (art, subdirs)
}

#[cfg(test)]
pub(super) mod tests;

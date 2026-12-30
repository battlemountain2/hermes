// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use gtk::{gdk, gio, glib, prelude::*};

use crate::{
    model::FileEntry,
    sandbox::{Cancellation, ParseOperation},
    services::{FormatCapabilities, ThumbnailHandler, capabilities_by_name},
};

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
const MAX_CACHE_ENTRIES: usize = 256;
const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;

thread_local! {
    static ACTIVE_REQUESTS: RefCell<HashMap<usize, ActiveRequest>> =
        RefCell::new(HashMap::new());
    static THUMBNAIL_CACHE: RefCell<ThumbnailCache> = RefCell::new(ThumbnailCache::default());
}

struct ActiveRequest {
    id: u64,
    image: glib::WeakRef<gtk::Image>,
    cancellation: Cancellation,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ThumbnailKey {
    path: PathBuf,
    identity: SourceIdentity,
    source_path: PathBuf,
    source_identity: SourceIdentity,
    thumbnail_size: i32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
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
    Sandboxed(ParseOperation),
}

pub(super) fn set_thumbnail_or_icon(
    image: &gtk::Image,
    entry: &FileEntry,
    fallback_icon: &str,
    icon_size: i32,
    thumbnail_size: i32,
) {
    let (image_id, request, cancellation) = set_fallback_icon(image, fallback_icon, icon_size);

    let Some(path) = entry.location.native_path().map(Path::to_path_buf) else {
        return;
    };
    if entry.is_directory() {
        mark_nonempty_folder(image, image_id, request, path.clone());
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
    let candidate = THUMBNAIL_CACHE.with(|cache| cache.borrow().candidate(&path, thumbnail_size));

    let weak_image = glib::WeakRef::new();
    weak_image.set(Some(image));
    glib::MainContext::default().spawn_local(async move {
        let worker_cancellation = cancellation.clone();
        let Ok(Ok(source)) = gio::spawn_blocking(move || {
            if worker_cancellation.is_cancelled() {
                return Err("Thumbnail request was cancelled".to_owned());
            }
            let source = thumbnail_source(
                &path,
                kind,
                thumbnail_size,
                candidate.as_ref(),
                folder_album_art,
            )?;
            if worker_cancellation.is_cancelled() || !source.unchanged() {
                return Err("Thumbnail source changed".to_owned());
            }
            Ok(source)
        })
        .await
        else {
            return;
        };
        if !request_is_current(image_id, request, &cancellation) {
            return;
        }
        if weak_image.upgrade().is_none() {
            ACTIVE_REQUESTS.with(|requests| {
                requests.borrow_mut().remove(&image_id);
            });
            return;
        }
        let key = source.key.clone();
        let cached = THUMBNAIL_CACHE.with(|cache| cache.borrow_mut().get(&key));
        let bytes = if let Some(bytes) = cached {
            bytes
        } else {
            let worker_cancellation = cancellation.clone();
            let Ok(Ok(png)) = gio::spawn_blocking(move || {
                render_thumbnail(
                    &source,
                    &worker_cancellation,
                    |path, operation, size, cancellation| {
                        crate::sandbox::parse(path, operation, size, cancellation)
                            .map(|output| output.data)
                    },
                )
            })
            .await
            else {
                return;
            };
            glib::Bytes::from_owned(png)
        };
        complete_thumbnail(image_id, request, &cancellation, key, bytes, |bytes| {
            weak_image
                .upgrade()
                .is_some_and(|image| apply_thumbnail(&image, bytes, thumbnail_size))
        });
    });
}

fn desktop_icon(path: &Path, cancellation: &Cancellation) -> Option<String> {
    if cancellation.is_cancelled() {
        return None;
    }
    let identity = SourceIdentity::read(path)?;
    let icon = gio::DesktopAppInfo::from_filename(path)?
        .icon()?
        .to_string()?
        .to_string();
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
    }
}

fn mark_nonempty_folder(image: &gtk::Image, image_id: usize, request: u64, path: PathBuf) {
    let weak_image = glib::WeakRef::new();
    weak_image.set(Some(image));
    glib::MainContext::default().spawn_local(async move {
        let Ok(nonempty) = gio::spawn_blocking(move || {
            std::fs::read_dir(path)
                .ok()
                .and_then(|mut entries| entries.next())
                .is_some()
        })
        .await
        else {
            return;
        };
        if !nonempty {
            return;
        }
        let is_current = ACTIVE_REQUESTS.with(|requests| {
            requests
                .borrow()
                .get(&image_id)
                .is_some_and(|active| active.id == request)
        });
        if is_current
            && let Some(image) = weak_image.upgrade()
            && crate::assets::has_primary_icon(&image)
        {
            crate::assets::set_primary_icon(&image, crate::assets::icons::FOLDER_FILLED);
        }
    });
}

fn apply_thumbnail(image: &gtk::Image, bytes: &glib::Bytes, thumbnail_size: i32) -> bool {
    if let Ok(texture) = gdk::Texture::from_bytes(bytes) {
        crate::assets::remove_primary_icon(image);
        image.set_pixel_size(thumbnail_size);
        image.set_size_request(thumbnail_size, thumbnail_size);
        image.set_paintable(Some(&texture));
        image.set_opacity(1.0);
        return true;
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
        }
    });
}

fn set_fallback_icon(image: &gtk::Image, icon: &str, size: i32) -> (usize, u64, Cancellation) {
    let request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    let image_id = image.as_ptr() as usize;
    let weak_image = glib::WeakRef::new();
    weak_image.set(Some(image));
    let cancellation = Cancellation::default();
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
            },
        ) {
            previous.cancellation.cancel();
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
        ThumbnailKind::FolderAlbum => {
            if let Some(candidate) = candidate
                && candidate.path == path
                && candidate.source_path.parent() == Some(path)
                && candidate.identity == identity
                && let Some(source_identity) = SourceIdentity::read(&candidate.source_path)
            {
                let operation = if candidate
                    .source_path
                    .extension()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("flac"))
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
/// embedded FLAC second) plus its non-hidden, non-symlink subdirectories.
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
        if extension.as_deref() == Some("flac")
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
mod tests;

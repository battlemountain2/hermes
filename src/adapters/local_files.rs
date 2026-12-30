// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io::ErrorKind,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use gtk::{gio, glib, prelude::*};

use crate::{
    model::{EntryKind, FileEntry, Location, MetadataValue},
    services::{
        DirectoryChange, DirectoryEvent, DirectoryRequest, FileSource, LoadHandle,
        LocationValidationError,
    },
};

const ATTRIBUTES: &str = "standard::display-name,standard::name,standard::type,standard::is-hidden,standard::is-symlink,standard::size,time::modified,trash::orig-path,trash::deletion-date";

#[derive(Default)]
pub struct LocalFileSource;

#[derive(Clone)]
enum PendingMonitorChange {
    Upsert(PathBuf),
    Remove(PathBuf),
    Move { from: PathBuf, to: PathBuf },
    Rescan,
}

#[derive(Default)]
struct PendingMusic {
    entries: Vec<FileEntry>,
    bytes: usize,
    rescan: bool,
}

impl PendingMusic {
    fn push(&mut self, entry: &FileEntry) {
        if self.rescan {
            return;
        }
        let bytes = super::cached_files::entry_bytes(entry);
        if self.bytes.saturating_add(bytes) > 8 * 1024 * 1024 || self.entries.len() >= 4096 {
            self.entries = Vec::new();
            self.bytes = 0;
            self.rescan = true;
            return;
        }
        self.bytes += bytes;
        self.entries.push(entry.clone());
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Validation error mapping for file paths")
)]
fn map_validation_error(error: std::io::Error) -> LocationValidationError {
    match error.kind() {
        ErrorKind::NotFound => LocationValidationError::Missing,
        ErrorKind::PermissionDenied => LocationValidationError::Inaccessible,
        _ => LocationValidationError::Unavailable(error.to_string()),
    }
}

fn location_for_file(file: &gio::File) -> Location {
    file.path()
        .map(Location::local)
        .unwrap_or_else(|| Location::uri(file.uri()))
}

fn directory_error_message(location: &Location, error: &glib::Error) -> String {
    if location
        .uri_value()
        .is_some_and(|uri| uri.starts_with("trash:"))
        && error.matches(gio::IOErrorEnum::NotSupported)
    {
        "Trash support is unavailable. Install the GVfs trash backend (Arch: sudo pacman -S --needed gvfs), then restart Hermes.".into()
    } else {
        error.to_string()
    }
}

fn entry_from_info(location: Location, info: gio::FileInfo) -> FileEntry {
    let native_name = info.name().into_os_string();
    let kind = match (info.file_type(), info.is_symlink()) {
        (gio::FileType::Directory, true) => EntryKind::DirectorySymbolicLink,
        (gio::FileType::Regular, true) => EntryKind::FileSymbolicLink,
        (gio::FileType::Directory, false) => EntryKind::Directory,
        (gio::FileType::Regular, false) => EntryKind::File,
        (gio::FileType::SymbolicLink, _) => EntryKind::SymbolicLink,
        _ => EntryKind::Other,
    };
    let trash_info = info
        .attribute_byte_string("trash::orig-path")
        .map(|orig| {
            Box::new(crate::model::TrashInfo {
                original_path: orig.to_string(),
                deletion_date: info
                    .attribute_string("trash::deletion-date")
                    .map(|date| date.to_string())
                    .filter(|date| !date.is_empty()),
            })
        });
    crate::model::FileEntry(std::rc::Rc::new(crate::model::FileEntryInner {
        music_tags: None,
        trash_info,
        location,
        native_name,
        display_name: info.display_name().to_string(),
        kind,
        size: if matches!(
            kind,
            EntryKind::Directory | EntryKind::DirectorySymbolicLink
        ) {
            MetadataValue::Unknown
        } else {
            u64::try_from(info.size())
                .map(MetadataValue::Known)
                .unwrap_or(MetadataValue::Unavailable)
        },
        modified_unix_seconds: info
            .modification_date_time()
            .map(|modified| MetadataValue::Known(modified.to_unix()))
            .unwrap_or(MetadataValue::Unavailable),
    }))
}

impl FileSource for LocalFileSource {
    fn validate_location(&self, location: &Location) -> Result<(), LocationValidationError> {
        if location.uri_value().is_none() && location.native_path().is_none() {
            return Err(LocationValidationError::Unavailable("invalid URI".into()));
        }
        Ok(())
    }

    fn enumerate(&self, request: DirectoryRequest, emit: Rc<dyn Fn(DirectoryEvent)>) -> LoadHandle {
        let request_id = request.id;
        let location = request.location.clone();
        let display_location = location.display_path();
        let started = Instant::now();
        tracing::info!(request_id = request_id.0, location = %display_location, "directory load started");

        let cancellation = crate::sandbox::Cancellation::default();
        let worker_cancellation = cancellation.clone();

        let task = glib::MainContext::default().spawn_local(async move {
            let directory = location
                .native_path()
                .map(gio::File::for_path)
                .unwrap_or_else(|| gio::File::for_uri(location.uri_value().unwrap_or_default()));
            let enumerator = match directory
                .enumerate_children_future(
                    ATTRIBUTES,
                    gio::FileQueryInfoFlags::NONE,
                    glib::Priority::DEFAULT,
                )
                .await
            {
                Ok(enumerator) => enumerator,
                Err(error) => {
                    tracing::warn!(request_id = request_id.0, error = %error, "directory load failed");
                    emit(DirectoryEvent::Failed {
                        request_id,
                        message: directory_error_message(&location, &error),
                    });
                    return;
                }
            };

            let mut total_entries = 0usize;
            let mut first_batch = true;
            let mut music = PendingMusic::default();
            loop {
                match enumerator
                    .next_files_future(
                        if first_batch {
                            request.batch_size.clamp(1, 64)
                        } else {
                            request.batch_size.clamp(1, 1024)
                        } as i32,
                        glib::Priority::DEFAULT,
                    )
                    .await
                {
                    Ok(files) if files.is_empty() => {
                        tracing::info!(
                            request_id = request_id.0,
                            entries = total_entries,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "directory load finished"
                        );
                        emit(DirectoryEvent::Finished { request_id });
                        if worker_cancellation.is_cancelled() {
                            return;
                        }
                        if music.rescan {
                            enrich_directory_music(
                                &directory,
                                request.include_hidden,
                                request_id,
                                &emit,
                                worker_cancellation,
                            ).await;
                            break;
                        }
                        for chunk in music.entries.chunks(32) {
                            let entries = super::music_metadata::enrich(chunk.to_vec(), worker_cancellation.clone()).await;
                            if worker_cancellation.is_cancelled() {
                                return;
                            }
                            emit(DirectoryEvent::MusicMetadata { request_id, entries });
                        }
                        break;
                    }
                    Ok(files) => {
                        let entries: Vec<_> = files
                            .into_iter()
                            .filter(|info| request.include_hidden || !info.is_hidden())
                            .map(|info| {
                                let child = directory.child(info.name());
                                entry_from_info(location_for_file(&child), info)
                            })
                            .collect();
                        if entries.is_empty() {
                            continue;
                        }
                        total_entries += entries.len();
                        if !music.rescan {
                            for entry in entries.iter().filter(|entry| crate::app::music_order::is_audio(entry)) {
                                music.push(entry);
                                if music.rescan {
                                    break;
                                }
                            }
                        }
                        if first_batch {
                            tracing::info!(
                                request_id = request_id.0,
                                entries = entries.len(),
                                elapsed_ms = started.elapsed().as_millis() as u64,
                                "first directory batch ready"
                            );
                            first_batch = false;
                        }
                        emit(DirectoryEvent::Batch {
                            request_id,
                            entries,
                        });
                    }
                    Err(error) => {
                        tracing::warn!(request_id = request_id.0, error = %error, "directory load interrupted");
                        emit(DirectoryEvent::Failed {
                            request_id,
                            message: error.to_string(),
                        });
                        break;
                    }
                }
            }
        });

        LoadHandle::new(move || {
            tracing::debug!(request_id = request_id.0, "directory load cancelled");
            cancellation.cancel();
            task.abort();
        })
    }

    fn watch_invalidation(&self, location: &Location, notify: Rc<dyn Fn()>) -> Option<LoadHandle> {
        let path = location.native_path()?;
        let file = gio::File::for_path(path);
        let monitor = file
            .monitor_directory(
                gio::FileMonitorFlags::WATCH_MOVES,
                None::<&gio::Cancellable>,
            )
            .ok()?;
        monitor.set_rate_limit(0);
        let directory_notify = notify.clone();
        monitor.connect_changed(move |_, _, _, _| directory_notify());
        let mut handles = vec![LoadHandle::new(move || {
            let _cancelled = monitor.cancel();
        })];
        let mut watched_path = path;
        for _ in 0..64 {
            let Some(parent) = watched_path.parent() else {
                return Some(LoadHandle::new(move || drop(handles)));
            };
            let watched = gio::File::for_path(watched_path);
            let monitor = gio::File::for_path(parent)
                .monitor_directory(
                    gio::FileMonitorFlags::WATCH_MOVES,
                    None::<&gio::Cancellable>,
                )
                .ok()?;
            monitor.set_rate_limit(0);
            let parent_notify = notify.clone();
            monitor.connect_changed(move |_, file, other_file, _| {
                if file.equal(&watched) || other_file.is_some_and(|other| other.equal(&watched)) {
                    parent_notify();
                }
            });
            handles.push(LoadHandle::new(move || {
                let _cancelled = monitor.cancel();
            }));
            watched_path = parent;
        }
        None
    }

    fn watch(
        &self,
        location: Location,
        include_hidden: bool,
        notify: Rc<dyn Fn(DirectoryChange)>,
    ) -> Option<LoadHandle> {
        let path = location.native_path()?.to_path_buf();
        let file = gio::File::for_path(&path);
        let monitor = match file.monitor_directory(
            gio::FileMonitorFlags::WATCH_MOVES,
            None::<&gio::Cancellable>,
        ) {
            Ok(monitor) => monitor,
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "directory monitoring unavailable"
                );
                return None;
            }
        };

        let cancelled = Rc::new(Cell::new(false));
        let pending = Rc::new(RefCell::new(HashMap::<PathBuf, PendingMonitorChange>::new()));
        let timeout = Rc::new(RefCell::new(None::<glib::SourceId>));
        let pending_for_change = pending.clone();
        let timeout_for_change = timeout.clone();
        let cancelled_for_change = cancelled.clone();
        monitor.connect_changed(move |_, file, other_file, event| {
            let path = file.path();
            let other_path = other_file.and_then(gio::File::path);
            let change = match event {
                gio::FileMonitorEvent::Deleted | gio::FileMonitorEvent::MovedOut => {
                    path.clone().map(PendingMonitorChange::Remove)
                }
                gio::FileMonitorEvent::Created | gio::FileMonitorEvent::MovedIn => {
                    path.clone().map(PendingMonitorChange::Upsert)
                }
                gio::FileMonitorEvent::Changed
                | gio::FileMonitorEvent::ChangesDoneHint
                | gio::FileMonitorEvent::AttributeChanged => {
                    path.clone().map(PendingMonitorChange::Upsert)
                }
                gio::FileMonitorEvent::Moved | gio::FileMonitorEvent::Renamed => path
                    .clone()
                    .zip(other_path)
                    .map(|(from, to)| PendingMonitorChange::Move { from, to }),
                gio::FileMonitorEvent::PreUnmount | gio::FileMonitorEvent::Unmounted => {
                    Some(PendingMonitorChange::Rescan)
                }
                _ => Some(PendingMonitorChange::Rescan),
            };
            let Some(change) = change else {
                return;
            };
            let key = match &change {
                PendingMonitorChange::Upsert(path) | PendingMonitorChange::Remove(path) => {
                    path.clone()
                }
                PendingMonitorChange::Move { to, .. } => to.clone(),
                PendingMonitorChange::Rescan => PathBuf::new(),
            };
            pending_for_change
                .borrow_mut()
                .entry(key)
                .and_modify(|pending| {
                    *pending = merge_pending_change(pending.clone(), change.clone());
                })
                .or_insert(change);

            if let Some(source) = timeout_for_change.take() {
                source.remove();
            }
            let pending = pending_for_change.clone();
            let timeout = timeout_for_change.clone();
            let notify = notify.clone();
            let cancelled = cancelled_for_change.clone();
            let source = glib::timeout_add_local_once(Duration::from_millis(100), move || {
                timeout.take();
                flush_monitor_changes(&pending, include_hidden, &notify, &cancelled);
            });
            timeout_for_change.replace(Some(source));
        });

        Some(LoadHandle::new(move || {
            cancelled.set(true);
            if let Some(source) = timeout.take() {
                source.remove();
            }
            pending.borrow_mut().clear();
            let _cancelled = monitor.cancel();
        }))
    }
}

async fn enrich_directory_music(
    directory: &gio::File,
    include_hidden: bool,
    request_id: crate::services::RequestId,
    emit: &Rc<dyn Fn(DirectoryEvent)>,
    cancellation: crate::sandbox::Cancellation,
) {
    let Ok(enumerator) = directory
        .enumerate_children_future(
            ATTRIBUTES,
            gio::FileQueryInfoFlags::NONE,
            glib::Priority::DEFAULT,
        )
        .await
    else {
        return;
    };
    while !cancellation.is_cancelled() {
        let Ok(files) = enumerator
            .next_files_future(32, glib::Priority::DEFAULT)
            .await
        else {
            return;
        };
        if files.is_empty() || cancellation.is_cancelled() {
            return;
        }
        let entries = files
            .into_iter()
            .filter(|info| include_hidden || !info.is_hidden())
            .map(|info| entry_from_info(location_for_file(&directory.child(info.name())), info))
            .filter(crate::app::music_order::is_audio)
            .collect::<Vec<_>>();
        if entries.is_empty() {
            continue;
        }
        let entries = super::music_metadata::enrich(entries, cancellation.clone()).await;
        if cancellation.is_cancelled() {
            return;
        }
        emit(DirectoryEvent::MusicMetadata {
            request_id,
            entries,
        });
    }
}

fn merge_pending_change(
    existing: PendingMonitorChange,
    incoming: PendingMonitorChange,
) -> PendingMonitorChange {
    match (&existing, &incoming) {
        (PendingMonitorChange::Rescan, _) | (_, PendingMonitorChange::Rescan) => {
            PendingMonitorChange::Rescan
        }
        (PendingMonitorChange::Move { .. }, PendingMonitorChange::Upsert(_)) => existing,
        (PendingMonitorChange::Move { .. }, PendingMonitorChange::Remove(_)) => {
            PendingMonitorChange::Rescan
        }
        (_, PendingMonitorChange::Move { .. }) => incoming,
        _ => incoming,
    }
}

fn flush_monitor_changes(
    pending: &RefCell<HashMap<PathBuf, PendingMonitorChange>>,
    include_hidden: bool,
    notify: &Rc<dyn Fn(DirectoryChange)>,
    cancelled: &Rc<Cell<bool>>,
) {
    let changes: Vec<_> = pending
        .borrow_mut()
        .drain()
        .map(|(_, change)| change)
        .collect();
    if changes
        .iter()
        .any(|change| matches!(change, PendingMonitorChange::Rescan))
    {
        notify(DirectoryChange::Rescan);
        return;
    }

    for change in changes {
        match change {
            PendingMonitorChange::Remove(path) => {
                notify(DirectoryChange::Remove(Location::local(path)));
            }
            PendingMonitorChange::Upsert(path) => query_monitored_entry(
                path,
                include_hidden,
                None,
                notify.clone(),
                cancelled.clone(),
            ),
            PendingMonitorChange::Move { from, to } => query_monitored_entry(
                to,
                include_hidden,
                Some(from),
                notify.clone(),
                cancelled.clone(),
            ),
            PendingMonitorChange::Rescan => {}
        }
    }
}

fn query_monitored_entry(
    path: PathBuf,
    include_hidden: bool,
    moved_from: Option<PathBuf>,
    notify: Rc<dyn Fn(DirectoryChange)>,
    cancelled: Rc<Cell<bool>>,
) {
    glib::MainContext::default().spawn_local(async move {
        let file = gio::File::for_path(&path);
        let result = file
            .query_info_future(
                ATTRIBUTES,
                gio::FileQueryInfoFlags::NONE,
                glib::Priority::DEFAULT,
            )
            .await;
        if cancelled.get() {
            return;
        }
        match result {
            Ok(info) if include_hidden || !info.is_hidden() => {
                let entry = entry_from_info(Location::local(path), info);
                let mut entries = super::music_metadata::enrich(vec![entry], crate::sandbox::Cancellation::default()).await;
                if cancelled.get() { return; }
                let entry = entries.remove(0);
                if let Some(from) = moved_from {
                    notify(DirectoryChange::Move {
                        from: Location::local(from),
                        entry,
                    });
                } else {
                    notify(DirectoryChange::Upsert(entry));
                }
            }
            Ok(_) => {
                if let Some(from) = moved_from {
                    notify(DirectoryChange::Remove(Location::local(from)));
                }
            }
            Err(error) if error.matches(gio::IOErrorEnum::NotFound) => {
                let removed = moved_from.unwrap_or(path);
                if !cancelled.get() {
                    notify(DirectoryChange::Remove(Location::local(removed)));
                }
            }
            Err(error) => {
                tracing::debug!(path = %path.display(), error = %error, "monitor metadata unavailable");
                if !cancelled.get() {
                    notify(DirectoryChange::Rescan);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests;

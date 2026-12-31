// SPDX-License-Identifier: GPL-3.0-or-later

#[cfg(test)]
mod tests;

mod merge;
mod progress;
mod transfer;

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::{Command, Stdio},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use gtk::{gio, glib, prelude::*};

use crate::model::FileEntry;

use crate::{
    model::Location,
    services::{
        CompressArchiveRequest, CreateDirectoryRequest, CreateFileRequest, DeleteRequest,
        ExtractArchiveRequest, LoadHandle, OperationEvent, OperationProvider, PasteRequest,
        RenameRequest, RestoreRequest, validate_basename,
    },
};

fn gio_file(location: &Location) -> gio::File {
    location
        .native_path()
        .map(gio::File::for_path)
        .unwrap_or_else(|| gio::File::for_uri(location.uri_value().unwrap_or_default()))
}

fn validated_child(parent: &gio::File, name: &str) -> Result<gio::File, &'static str> {
    validate_basename(name)?;
    Ok(parent.child(name))
}

fn transfer_is_noop(source: &gio::File, destination: &gio::File, target: &gio::File) -> bool {
    source.equal(target) || source.equal(destination) || destination.has_prefix(source)
}

fn copy_recursively(
    source: gio::File,
    target: gio::File,
) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>>>> {
    Box::pin(async move {
        let info = source
            .query_info_future(
                "standard::type",
                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                glib::Priority::DEFAULT,
            )
            .await?;
        if info.file_type() == gio::FileType::Directory {
            if !target.query_exists(None::<&gio::Cancellable>) {
                target
                    .make_directory_future(glib::Priority::DEFAULT)
                    .await?;
            }
            let enumerator = source
                .enumerate_children_future(
                    "standard::name",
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
                    copy_recursively(source.child(child.name()), target.child(child.name()))
                        .await?;
                }
            }
            Ok(())
        } else {
            let flags = gio::FileCopyFlags::ALL_METADATA | gio::FileCopyFlags::NOFOLLOW_SYMLINKS;
            let (copy, _progress) = source.copy_future(&target, flags, glib::Priority::DEFAULT);
            copy.await
        }
    })
}

fn permanently_delete(
    file: gio::File,
    directory: bool,
) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>>>> {
    Box::pin(async move {
        if directory {
            let enumerator = file
                .enumerate_children_future(
                    "standard::name,standard::type",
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
                    permanently_delete(
                        file.child(child.name()),
                        child.file_type() == gio::FileType::Directory,
                    )
                    .await?;
                }
            }
        }
        file.delete_future(glib::Priority::DEFAULT).await
    })
}

fn operation_error_summary(errors: &[String], action: &str) -> String {
    let mut summary = format!(
        "{} could not be {action}. The remaining items were processed.",
        if errors.len() == 1 {
            "1 item".to_owned()
        } else {
            format!("{} items", errors.len())
        }
    );
    for error in errors.iter().take(8) {
        summary.push_str("\n\n• ");
        summary.push_str(error);
    }
    if errors.len() > 8 {
        summary.push_str(&format!("\n\n…and {} more", errors.len() - 8));
    }
    summary
}

fn deletion_error_summary(errors: &[String]) -> String {
    operation_error_summary(errors, "deleted")
}

#[derive(Default)]
pub struct LocalOperationProvider;

impl OperationProvider for LocalOperationProvider {
    fn rename(&self, request: RenameRequest, emit: Rc<dyn Fn(OperationEvent)>) -> LoadHandle {
        let task = glib::MainContext::default().spawn_local(async move {
            if let Err(message) = validate_basename(&request.new_name) {
                emit(OperationEvent::Failed {
                    request_id: request.id,
                    message: message.to_owned(),
                });
                return;
            }
            let file = request
                .entry
                .location
                .native_path()
                .map(gio::File::for_path)
                .unwrap_or_else(|| {
                    gio::File::for_uri(request.entry.location.uri_value().unwrap_or_default())
                });
            match file
                .set_display_name_future(&request.new_name, glib::Priority::DEFAULT)
                .await
            {
                Ok(new_file) => {
                    if let (Some(from), Some(to)) =
                        (request.entry.location.native_path(), new_file.path())
                    {
                        let _ = crate::services::music_collections::Store::shared()
                            .relocate(from.to_path_buf(), to.clone());
                        let _ = crate::services::ratings::Store::shared()
                            .relocate(from.to_path_buf(), to.clone());
                        let _ = crate::services::tags::Store::shared()
                            .relocate(from.to_path_buf(), to.clone());
                        crate::services::FolderViewStore::shared()
                            .relocate(&from.to_string_lossy(), &to.to_string_lossy());
                    }
                    emit(OperationEvent::Renamed {
                        request_id: request.id,
                    });
                }
                Err(error) => emit(OperationEvent::Failed {
                    request_id: request.id,
                    message: error.to_string(),
                }),
            }
        });
        LoadHandle::new(move || task.abort())
    }

    fn create_directory(
        &self,
        request: CreateDirectoryRequest,
        emit: Rc<dyn Fn(OperationEvent)>,
    ) -> LoadHandle {
        let task = glib::MainContext::default().spawn_local(async move {
            let parent = gio_file(&request.parent);
            let folder = match validated_child(&parent, &request.name) {
                Ok(folder) => folder,
                Err(message) => {
                    emit(OperationEvent::Failed {
                        request_id: request.id,
                        message: message.to_owned(),
                    });
                    return;
                }
            };
            match folder.make_directory_future(glib::Priority::DEFAULT).await {
                Ok(()) => emit(OperationEvent::Created {
                    request_id: request.id,
                }),
                Err(error) => emit(OperationEvent::Failed {
                    request_id: request.id,
                    message: error.to_string(),
                }),
            }
        });
        LoadHandle::new(move || task.abort())
    }

    fn create_file(
        &self,
        request: CreateFileRequest,
        emit: Rc<dyn Fn(OperationEvent)>,
    ) -> LoadHandle {
        let task = glib::MainContext::default().spawn_local(async move {
            let file = match validated_child(&gio_file(&request.parent), &request.name) {
                Ok(file) => file,
                Err(message) => {
                    emit(OperationEvent::Failed {
                        request_id: request.id,
                        message: message.to_owned(),
                    });
                    return;
                }
            };
            match file
                .create_future(gio::FileCreateFlags::NONE, glib::Priority::DEFAULT)
                .await
            {
                Ok(stream) => {
                    drop(stream);
                    emit(OperationEvent::Created {
                        request_id: request.id,
                    });
                }
                Err(error) => emit(OperationEvent::Failed {
                    request_id: request.id,
                    message: error.to_string(),
                }),
            }
        });
        LoadHandle::new(move || task.abort())
    }

    fn paste(&self, request: PasteRequest, emit: Rc<dyn Fn(OperationEvent)>) -> LoadHandle {
        let cancellable = gio::Cancellable::new();
        let worker_cancellable = cancellable.clone();
        let task = glib::MainContext::default().spawn_local(async move {
            let destination = gio_file(&request.destination);
            let total = request.sources.len();
            let mut source_sizes = Vec::with_capacity(total);
            let mut total_bytes = Some(0u64);
            for loc in &request.sources {
                match gio_file(loc).query_info_future(
                    "standard::size,standard::type",
                    gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                    glib::Priority::DEFAULT,
                ).await {
                    Ok(info) if info.file_type() == gio::FileType::Regular && info.has_attribute("standard::size") && info.size() >= 0 => {
                        let size = info.size() as u64;
                        source_sizes.push(Some(size));
                        total_bytes = total_bytes.and_then(|total| total.checked_add(size));
                    },
                    _ => {
                        source_sizes.push(None);
                        total_bytes = None;
                    },
                }
            }
            let progress = Rc::new(progress::Progress::new(
                request.id,
                emit.clone(),
                total,
                total_bytes,
            ));
            progress.report();
            let mut tree = merge::TransferTree::new(
                request.id,
                emit.clone(),
                worker_cancellable.clone(),
                request.move_sources,
                progress.clone(),
            );
            let mut errors = Vec::new();
            for (completed, location) in request.sources.iter().enumerate() {
                let source = gio_file(location);
                let custom_name = request
                    .target_names
                    .get(completed)
                    .and_then(|n| n.as_ref())
                    .cloned();
                if let Some(name) = &custom_name
                    && let Err(message) = validate_basename(name)
                {
                    errors.push(message.to_owned());
                    progress.invalidate_total();
                    progress.finish_root(completed + 1);
                    continue;
                }
                let name = custom_name.map(std::ffi::OsString::from)
                    .or_else(|| source.basename().map(PathBuf::into_os_string));
                let Some(name) = name else {
                    errors.push("A clipboard item has no file name".to_owned());
                    progress.invalidate_total();
                    progress.finish_root(completed + 1);
                    continue;
                };
                let target = destination.child(&name);
                if transfer_is_noop(&source, &destination, &target) {
                    progress.invalidate_total();
                    progress.finish_root(completed + 1);
                    continue;
                }
                match tree.transfer(
                    source,
                    target.clone(),
                    request.overwrite_existing,
                    0,
                    source_sizes[completed],
                )
                .await
                {
                    Ok(outcome) if outcome.complete => {
                        let actual_target = outcome
                            .target
                            .as_ref()
                            .and_then(|file| file.path().map(Location::local))
                            .or_else(|| target.path().map(Location::local));
                        emit(OperationEvent::TransferItemCompleted {
                            request_id: request.id,
                            source: location.clone(),
                            move_source: request.move_sources,
                            target: actual_target,
                        });
                    }
                    Ok(_) => {},
                    Err(error) if error.matches(gio::IOErrorEnum::Cancelled) => {
                        errors.push("Transfer cancelled; completed items were kept and remaining sources were retained".to_owned());
                        break;
                    },
                    Err(error) => {
                        progress.invalidate_total();
                        errors.push(format!("{}: {error}", name.to_string_lossy()));
                    },
                }
                progress.finish_root(completed + 1);
            }
            if errors.is_empty() && tree.skipped == 0 {
                emit(OperationEvent::Pasted {
                    request_id: request.id,
                });
            } else {
                emit(OperationEvent::TransferCompletedWithErrors {
                    request_id: request.id,
                    message: if errors.is_empty() {
                        format!("{} conflicts skipped; their sources and existing destinations were kept", tree.skipped)
                    } else {
                        operation_error_summary(&errors, "transferred")
                    },
                });
            }
        });
        LoadHandle::new(move || {
            cancellable.cancel();
            task.abort();
        })
    }

    fn delete(&self, request: DeleteRequest, emit: Rc<dyn Fn(OperationEvent)>) -> LoadHandle {
        let task = glib::MainContext::default().spawn_local(async move {
            let mut errors = Vec::new();
            let mut deleted_locations = Vec::new();
            let mut trashed_originals = Vec::new();
            let total = request.entries.len();
            for (index, entry) in request.entries.iter().enumerate() {
                let file = gio_file(&entry.location);
                let result = if request.permanent {
                    if entry
                        .location
                        .uri_value()
                        .is_some_and(|uri| uri.starts_with("trash:"))
                    {
                        file.delete_future(glib::Priority::DEFAULT).await
                    } else {
                        permanently_delete(file, entry.is_directory()).await
                    }
                } else {
                    file.trash_future(glib::Priority::DEFAULT).await
                };
                let deleted_location = if let Err(error) = result {
                    errors.push(format!("{}: {error}", entry.display_name));
                    None
                } else {
                    deleted_locations.push(entry.location.clone());
                    if !request.permanent && entry.location.native_path().is_some() {
                        trashed_originals.push(entry.clone());
                    }
                    Some(entry.location.clone())
                };
                emit(OperationEvent::DeleteProgress {
                    request_id: request.id,
                    completed: index + 1,
                    total,
                    deleted_location,
                });
            }
            if !trashed_originals.is_empty() {
                let trashed_entries = resolve_trashed_entries(trashed_originals).await;
                if !trashed_entries.is_empty() {
                    emit(OperationEvent::Trashed {
                        request_id: request.id,
                        entries: trashed_entries,
                    });
                }
            }
            if errors.is_empty() {
                emit(OperationEvent::Deleted {
                    request_id: request.id,
                    locations: deleted_locations,
                });
            } else {
                emit(OperationEvent::CompletedWithErrors {
                    request_id: request.id,
                    deleted_locations,
                    message: deletion_error_summary(&errors),
                });
            }
        });
        LoadHandle::new(move || task.abort())
    }

    fn restore(&self, request: RestoreRequest, emit: Rc<dyn Fn(OperationEvent)>) -> LoadHandle {
        let task = glib::MainContext::default().spawn_local(async move {
            let total = request.entries.len();
            let mut errors = Vec::new();
            let mut restored_locations = Vec::new();
            for (index, entry) in request.entries.iter().enumerate() {
                let source = gio_file(&entry.location);
                let result = match source
                    .query_info_future(
                        "trash::orig-path",
                        gio::FileQueryInfoFlags::NONE,
                        glib::Priority::DEFAULT,
                    )
                    .await
                {
                    Ok(info) => match info.attribute_byte_string("trash::orig-path") {
                        Some(original_path) => {
                            let target_path = resolve_restore_target_path(std::path::Path::new(
                                original_path.as_str(),
                            ));
                            let target = gio::File::for_path(&target_path);
                            let (restore, _progress) = source.move_future(
                                &target,
                                gio::FileCopyFlags::ALL_METADATA
                                    | gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
                                glib::Priority::DEFAULT,
                            );
                            restore.await
                        }
                        None => Err(glib::Error::new(
                            gio::IOErrorEnum::NotFound,
                            "The original location is unavailable",
                        )),
                    },
                    Err(error) => Err(error),
                };
                let restored_location = if let Err(error) = result {
                    errors.push(format!("{}: {error}", entry.display_name));
                    None
                } else {
                    restored_locations.push(entry.location.clone());
                    Some(entry.location.clone())
                };
                emit(OperationEvent::RestoreProgress {
                    request_id: request.id,
                    completed: index + 1,
                    total,
                    restored_location,
                });
            }
            if errors.is_empty() {
                emit(OperationEvent::Restored {
                    request_id: request.id,
                    locations: restored_locations,
                });
            } else {
                emit(OperationEvent::RestoreCompletedWithErrors {
                    request_id: request.id,
                    restored_locations,
                    message: operation_error_summary(&errors, "restored"),
                });
            }
        });
        LoadHandle::new(move || task.abort())
    }

    fn extract_archive(
        &self,
        request: ExtractArchiveRequest,
        emit: Rc<dyn Fn(OperationEvent)>,
    ) -> LoadHandle {
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let task = glib::MainContext::default().spawn_local(async move {
            emit(OperationEvent::ArchiveProgress {
                request_id: request.id,
                completed: 0,
                total: 1,
            });
            let archive = request.archive.native_path().map(Path::to_path_buf);
            let destination = request.destination.native_path().map(Path::to_path_buf);
            let result = match (archive, destination) {
                (Some(archive), Some(destination)) => gio::spawn_blocking(move || {
                    extract_archive(&archive, &destination, &worker_cancelled)
                })
                .await
                .map_err(|_| "Archive extraction was cancelled".to_owned())
                .and_then(|result| result),
                _ => Err("Archives can only be extracted to local folders".to_owned()),
            };
            match result {
                Ok(()) => {
                    emit(OperationEvent::ArchiveProgress {
                        request_id: request.id,
                        completed: 1,
                        total: 1,
                    });
                    emit(OperationEvent::ArchiveCompleted {
                        request_id: request.id,
                        refresh: request
                            .destination
                            .parent()
                            .unwrap_or_else(|| request.destination.clone()),
                    });
                }
                Err(message) => emit(OperationEvent::Failed {
                    request_id: request.id,
                    message,
                }),
            }
        });
        LoadHandle::new(move || {
            cancelled.store(true, Ordering::Release);
            task.abort();
        })
    }

    fn compress_archive(
        &self,
        request: CompressArchiveRequest,
        emit: Rc<dyn Fn(OperationEvent)>,
    ) -> LoadHandle {
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let task = glib::MainContext::default().spawn_local(async move {
            emit(OperationEvent::ArchiveProgress {
                request_id: request.id,
                completed: 0,
                total: 1,
            });
            let sources = request
                .sources
                .iter()
                .map(|source| source.native_path().map(Path::to_path_buf))
                .collect::<Option<Vec<_>>>();
            let output = request.output.native_path().map(Path::to_path_buf);
            let result = match (sources, output) {
                (Some(sources), Some(output)) => gio::spawn_blocking(move || {
                    compress_archive(&sources, &output, &worker_cancelled)
                })
                .await
                .map_err(|_| "Archive creation was cancelled".to_owned())
                .and_then(|result| result),
                _ => Err("Archives can only be created from local files".to_owned()),
            };
            match result {
                Ok(()) => {
                    emit(OperationEvent::ArchiveProgress {
                        request_id: request.id,
                        completed: 1,
                        total: 1,
                    });
                    let refresh = request
                        .output
                        .parent()
                        .unwrap_or_else(|| request.output.clone());
                    emit(OperationEvent::ArchiveCompleted {
                        request_id: request.id,
                        refresh,
                    });
                }
                Err(message) => emit(OperationEvent::Failed {
                    request_id: request.id,
                    message,
                }),
            }
        });
        LoadHandle::new(move || {
            cancelled.store(true, Ordering::Release);
            task.abort();
        })
    }
}

const ARCHIVE_TIME_LIMIT: Duration = Duration::from_secs(300);

fn extract_archive(
    archive: &Path,
    destination: &Path,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    if !archive.is_file() {
        return Err("The selected archive is unavailable".to_owned());
    }
    if destination.exists() {
        return Err("The extraction destination already exists".to_owned());
    }
    std::fs::create_dir(destination).map_err(|error| error.to_string())?;
    let mut command = Command::new("bsdtar");
    command
        .args(["-xpf"])
        .arg(archive)
        .args(["--no-same-owner", "--no-same-permissions", "-C"])
        .arg(destination);
    if let Err(error) = run_archive_command(&mut command, cancelled) {
        let _removed = std::fs::remove_dir(destination);
        return Err(error);
    }
    Ok(())
}

fn compress_archive(
    sources: &[PathBuf],
    output: &Path,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    if sources.is_empty() {
        return Err("Select at least one item to compress".to_owned());
    }
    if output.exists() {
        return Err("An archive with that name already exists".to_owned());
    }
    let parent = output
        .parent()
        .ok_or_else(|| "The archive destination is invalid".to_owned())?;
    if sources.iter().any(|source| source.parent() != Some(parent)) {
        return Err("Selected items must come from the same folder".to_owned());
    }
    let names = sources
        .iter()
        .map(|source| {
            source
                .file_name()
                .map(PathBuf::from)
                .ok_or_else(|| "A selected item has no file name".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut command = Command::new("bsdtar");
    command
        .current_dir(parent)
        .args(["-caf"])
        .arg(output)
        .arg("--");
    command.args(names);
    if let Err(error) = run_archive_command(&mut command, cancelled) {
        let _removed = std::fs::remove_file(output);
        return Err(error);
    }
    Ok(())
}

fn run_archive_command(command: &mut Command, cancelled: &AtomicBool) -> Result<(), String> {
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Unable to start bsdtar: {error}"))?;
    let started = Instant::now();
    loop {
        if cancelled.load(Ordering::Acquire) {
            let _killed = child.kill();
            let _waited = child.wait();
            return Err("Archive operation cancelled".to_owned());
        }
        if started.elapsed() >= ARCHIVE_TIME_LIMIT {
            let _killed = child.kill();
            let _waited = child.wait();
            return Err("Archive operation timed out".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => return Err("bsdtar could not process this archive".to_owned()),
            Ok(None) => thread::sleep(Duration::from_millis(30)),
            Err(error) => return Err(format!("Unable to monitor bsdtar: {error}")),
        }
    }
}

fn resolve_restore_target_path(original_path: &Path) -> PathBuf {
    if !original_path.exists() && std::fs::symlink_metadata(original_path).is_err() {
        return original_path.to_path_buf();
    }
    let Some(parent) = original_path.parent() else {
        return original_path.to_path_buf();
    };
    let basename = original_path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| std::borrow::Cow::Borrowed("item"));
    let safe = crate::services::naming::collision_safe_name_with_label(
        &basename,
        "restored",
        &|candidate| {
            let path = parent.join(candidate);
            path.exists() || std::fs::symlink_metadata(&path).is_ok()
        },
    );
    parent.join(safe)
}

async fn resolve_trashed_entries(originals: Vec<FileEntry>) -> Vec<FileEntry> {
    use std::collections::HashMap;
    // Key by raw OS-path string so non-matching trash entries are skipped
    // without allocating PathBuf/String objects. Full enumeration is required
    // because trash can contain multiple deleted copies of the same orig-path
    // and we must select the newest deletion date.
    let wanted: HashMap<String, FileEntry> = originals
        .into_iter()
        .filter_map(|entry| {
            let path = entry.location.native_path()?.to_str()?.to_owned();
            Some((path, entry))
        })
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let trash = gio::File::for_uri("trash:///");
    let Ok(enumerator) = trash
        .enumerate_children_future(
            "standard::name,standard::display-name,standard::type,trash::orig-path,trash::deletion-date",
            gio::FileQueryInfoFlags::NONE,
            glib::Priority::DEFAULT,
        )
        .await
    else {
        return Vec::new();
    };
    let mut best: HashMap<String, (String, FileEntry)> = HashMap::with_capacity(wanted.len());
    loop {
        let Ok(files) = enumerator
            .next_files_future(256, glib::Priority::DEFAULT)
            .await
        else {
            break;
        };
        if files.is_empty() {
            break;
        }
        for info in files {
            let Some(orig_raw) = info.attribute_byte_string("trash::orig-path") else {
                continue;
            };
            let Some(template) = wanted.get(orig_raw.as_str()) else {
                continue;
            };
            let deletion_date = info
                .attribute_string("trash::deletion-date")
                .map(|s| s.to_string())
                .unwrap_or_default();
            let replace = best
                .get(orig_raw.as_str())
                .is_none_or(|(prev_date, _)| deletion_date >= *prev_date);
            if replace {
                let child = trash.child(info.name());
                let entry = FileEntry(std::rc::Rc::new(crate::model::FileEntryInner {
                    music_tags: template.music_tags.clone(),
                    location: Location::uri(child.uri()),
                    native_name: info.name().into_os_string(),
                    display_name: info.display_name().to_string(),
                    kind: template.kind,
                    size: template.size.clone(),
                    modified_unix_seconds: template.modified_unix_seconds.clone(),
                    trash_info: Some(Box::new(crate::model::TrashInfo {
                        original_path: orig_raw.to_string(),
                        deletion_date: (!deletion_date.is_empty()).then_some(deletion_date.clone()),
                    })),
                }));
                best.insert(orig_raw.to_string(), (deletion_date, entry));
            }
        }
    }
    best.into_values().map(|(_, entry)| entry).collect()
}

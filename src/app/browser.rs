// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    path::PathBuf,
    rc::{Rc, Weak},
    time::Duration,
};

use crate::{
    app::navigation::{EntryInsertion, EntrySplice, NavigationPath, NavigationState},
    model::{FileEntry, Location, SortDirection, SortKey, TrailId, ViewPreferences},
    services::{
        CompressArchiveRequest, CreateDirectoryRequest, CreateFileRequest, DeleteRequest,
        DirectoryChange, DirectoryEvent, DirectoryRequest, ExtractArchiveRequest, FileSource,
        LoadHandle, LocationValidationError, OperationEvent, OperationProvider, OperationRequestId,
        PasteRequest, RenameRequest, RequestId, RestoreRequest,
        undo::{UndoEntry, UndoHistory},
        validate_basename,
    },
};

mod retained;

#[derive(Clone, Debug)]
pub struct BrowserColumnSnapshot {
    pub location: Location,
    pub entries: Vec<FileEntry>,
    pub selected_positions: Vec<usize>,
    pub loading: bool,
    pub notice: Option<String>,
}

#[derive(Clone, Debug)]
pub enum BrowserEvent {
    Reset,
    TabStored {
        id: TrailId,
    },
    TabRestored {
        id: TrailId,
    },
    TabDiscarded {
        id: TrailId,
    },
    ColumnsTruncated {
        len: usize,
    },
    ColumnAdded {
        depth: usize,
        location: Location,
    },
    EntriesInserted {
        depth: usize,
        insertions: Vec<EntryInsertion>,
    },
    EntriesReplaced {
        depth: usize,
        entries: Vec<FileEntry>,
    },
    SortingStarted {
        depth: usize,
    },
    SortingFinished {
        depth: usize,
    },
    EntriesSpliced {
        depth: usize,
        splices: Vec<EntrySplice>,
        selected: Option<usize>,
    },
    ColumnReloaded {
        depth: usize,
    },
    LoadFinished {
        depth: usize,
    },
    LoadNotice {
        depth: usize,
        message: Option<String>,
    },
    LoadFailed {
        depth: usize,
        message: String,
    },
    PeekStarted {
        location: Location,
    },
    PeekEntriesReplaced {
        entries: Vec<FileEntry>,
    },
    PeekFinished,
    PeekFailed {
        message: String,
    },
    PeekClosed,
    FocusChanged {
        depth: usize,
        position: Option<usize>,
    },
    SelectionSetChanged {
        depth: usize,
        positions: Vec<usize>,
        focused: usize,
    },
    /// The view changed the selection itself and already shows it.
    SelectionEdited,
    PreviewRequested {
        entry: FileEntry,
    },
    OpenRequested {
        location: Location,
    },
    RenameCompleted,
    RenameFailed {
        message: String,
    },
    DeletionStarted {
        total: usize,
    },
    DeletionProgress {
        completed: usize,
        total: usize,
    },
    DeletionFinished,
    RestorationStarted {
        total: usize,
    },
    RestorationProgress {
        completed: usize,
        total: usize,
    },
    RestorationFinished,
    TransferStarted {
        total: usize,
    },
    TransferProgress {
        completed: usize,
        total: usize,
        bytes_transferred: u64,
        bytes_copied: u64,
        total_bytes: Option<u64>,
    },
    TransferConflict {
        source: FileEntry,
        existing: FileEntry,
        reply: crate::services::ConflictReply,
    },
    TransferItemCompleted {
        source: Location,
        move_source: bool,
    },
    TransferFinished,
    ArchiveStarted {
        title: String,
    },
    ArchiveProgress {
        completed: usize,
        total: usize,
    },
    ArchiveFinished,
    OperationFailed {
        message: String,
    },
    OperationRejected {
        message: String,
    },
    OperationCompletedWithErrors {
        message: String,
    },
    NavigationRejected {
        message: String,
    },
}

type Observer = Rc<dyn Fn(BrowserEvent)>;

type PendingUndoTransfer = (Location, Vec<Location>, Vec<Option<String>>);

pub struct Browser {
    source: Rc<dyn FileSource>,
    state: RefCell<NavigationState>,
    loads: RefCell<Vec<LoadHandle>>,
    monitors: RefCell<Vec<Option<LoadHandle>>>,
    peek_load: RefCell<Option<LoadHandle>>,
    peek_request: Cell<Option<RequestId>>,
    operation_provider: RefCell<Option<Rc<dyn OperationProvider>>>,
    operation_load: RefCell<Option<LoadHandle>>,
    current_operation: Cell<Option<OperationRequestId>>,
    deletion_operation: Cell<bool>,
    restoration_operation: Cell<bool>,
    transfer_operation: Cell<bool>,
    transfer_sources: RefCell<Vec<Location>>,
    transfer_move_sources: Cell<bool>,
    archive_operation: Cell<bool>,
    next_request: Cell<u64>,
    pending_sort: Cell<Option<(u64, usize)>>,
    preferences: Cell<ViewPreferences>,
    observers: RefCell<Vec<Observer>>,
    active_tab: RefCell<Option<TrailId>>,
    retained_tabs: RefCell<Vec<retained::RetainedTab>>,
    monitor_epoch: Cell<u64>,
    undo_history: RefCell<UndoHistory>,
    pending_undo: RefCell<std::collections::HashMap<OperationRequestId, UndoEntry>>,
    completed_moves:
        RefCell<std::collections::HashMap<OperationRequestId, Vec<(Location, Location)>>>,
    pending_undo_move_requests: RefCell<std::collections::HashSet<OperationRequestId>>,
    pending_renames: RefCell<VecDeque<(FileEntry, String)>>,
    pending_undo_transfers: RefCell<VecDeque<PendingUndoTransfer>>,
    active_batch_done: RefCell<Vec<(Location, String, String)>>,
    recording_batch_undo: Cell<bool>,
    suppress_trash_undo: Cell<bool>,
}

impl Browser {
    pub fn new(source: Rc<dyn FileSource>) -> Rc<Self> {
        Rc::new(Self {
            source,
            state: RefCell::new(NavigationState::default()),
            loads: RefCell::new(Vec::new()),
            monitors: RefCell::new(Vec::new()),
            peek_load: RefCell::new(None),
            peek_request: Cell::new(None),
            operation_provider: RefCell::new(None),
            operation_load: RefCell::new(None),
            current_operation: Cell::new(None),
            deletion_operation: Cell::new(false),
            restoration_operation: Cell::new(false),
            transfer_operation: Cell::new(false),
            transfer_sources: RefCell::new(Vec::new()),
            transfer_move_sources: Cell::new(false),
            archive_operation: Cell::new(false),
            next_request: Cell::new(1),
            pending_sort: Cell::new(None),
            preferences: Cell::new(ViewPreferences::default()),
            observers: RefCell::new(Vec::new()),
            active_tab: RefCell::new(None),
            retained_tabs: RefCell::new(Vec::new()),
            monitor_epoch: Cell::new(0),
            undo_history: RefCell::new(UndoHistory::new()),
            pending_undo: RefCell::new(std::collections::HashMap::new()),
            completed_moves: RefCell::new(std::collections::HashMap::new()),
            pending_undo_move_requests: RefCell::new(std::collections::HashSet::new()),
            pending_renames: RefCell::new(VecDeque::new()),
            pending_undo_transfers: RefCell::new(VecDeque::new()),
            active_batch_done: RefCell::new(Vec::new()),
            recording_batch_undo: Cell::new(true),
            suppress_trash_undo: Cell::new(false),
        })
    }

    pub fn observe(&self, observer: impl Fn(BrowserEvent) + 'static) {
        self.observers.borrow_mut().push(Rc::new(observer));
    }

    pub fn clear_observer(&self) {
        self.observers.borrow_mut().clear();
    }

    pub fn set_operation_provider(&self, provider: Rc<dyn OperationProvider>) {
        self.operation_provider.replace(Some(provider));
    }

    pub fn navigate_input(self: &Rc<Self>, input: &str) -> Result<(), LocationValidationError> {
        if input.is_empty() {
            return Err(LocationValidationError::Empty);
        }

        let location = self
            .active_location()
            .filter(|current| current.display_path() == input)
            .unwrap_or_else(|| {
                if input == "trash:///" {
                    Location::uri(input)
                } else if input == "home:///" || input == "home" {
                    Location::uri("home:///")
                } else {
                    Location::local(PathBuf::from(input))
                }
            });
        if location.native_path().is_some() && !location.is_absolute_native() {
            return Err(LocationValidationError::NotAbsolute);
        }
        self.source.validate_location(&location)?;
        self.navigate(location);
        Ok(())
    }

    pub fn active_location(&self) -> Option<Location> {
        self.state.borrow().active_location()
    }

    pub fn active_depth(&self) -> Option<usize> {
        self.state.borrow().active_depth()
    }

    pub fn location_at(&self, depth: usize) -> Option<Location> {
        self.state.borrow().location_at(depth)
    }

    pub fn focus_active(&self) {
        let focus = self.state.borrow().active_focus();
        if let Some((depth, position)) = focus {
            self.emit(BrowserEvent::FocusChanged { depth, position });
        }
    }

    pub fn navigate(self: &Rc<Self>, location: Location) {
        if self.active_location().as_ref() == Some(&location) {
            return;
        }
        self.close_peek();
        self.loads.borrow_mut().clear();
        self.monitors.borrow_mut().clear();
        let request_id = self.new_request_id();
        self.state
            .borrow_mut()
            .navigate(location.clone(), request_id);
        self.emit(BrowserEvent::Reset);
        self.emit(BrowserEvent::ColumnAdded {
            depth: 0,
            location: location.clone(),
        });
        self.emit(BrowserEvent::FocusChanged {
            depth: 0,
            position: None,
        });
        self.start_load(0, location, request_id);
    }

    /// Opens an item's parent directory and selects the item once its directory batch arrives.
    pub fn reveal(self: &Rc<Self>, location: Location) {
        let Some(parent) = location.parent() else {
            self.navigate(location);
            return;
        };
        if self.active_location().as_ref() == Some(&parent) {
            let selected = self.active_depth().and_then(|depth| {
                self.state
                    .borrow_mut()
                    .select_location(depth, &location)
                    .map(|position| (depth, position))
            });
            if let Some((depth, position)) = selected {
                self.emit(BrowserEvent::FocusChanged {
                    depth,
                    position: Some(position),
                });
            }
            return;
        }

        self.close_peek();
        self.loads.borrow_mut().clear();
        self.monitors.borrow_mut().clear();
        let request_id = self.new_request_id();
        let selection_set = {
            let mut state = self.state.borrow_mut();
            state.navigate(parent.clone(), request_id);
            state.set_selection_target(0, location)
        };
        debug_assert!(
            selection_set,
            "a newly navigated column should accept a target"
        );
        self.emit(BrowserEvent::Reset);
        self.emit(BrowserEvent::ColumnAdded {
            depth: 0,
            location: parent.clone(),
        });
        self.emit(BrowserEvent::FocusChanged {
            depth: 0,
            position: None,
        });
        self.start_load(0, parent, request_id);
    }

    pub fn descend(self: &Rc<Self>, parent_depth: usize, location: Location) {
        if self.is_open_child(parent_depth, &location) {
            return;
        }
        self.close_peek();
        if let Err(error) = self.source.validate_location(&location) {
            self.emit(BrowserEvent::NavigationRejected {
                message: error.to_string(),
            });
            self.focus_active();
            return;
        }
        let request_id = self.new_request_id();
        if !self
            .state
            .borrow_mut()
            .descend(parent_depth, location.clone(), request_id)
        {
            return;
        }

        let retained = parent_depth + 1;
        self.loads.borrow_mut().truncate(retained);
        self.monitors.borrow_mut().truncate(retained);
        self.emit(BrowserEvent::ColumnsTruncated { len: retained });
        self.emit(BrowserEvent::ColumnAdded {
            depth: retained,
            location: location.clone(),
        });
        self.emit(BrowserEvent::FocusChanged {
            depth: retained,
            position: None,
        });
        self.start_load(retained, location, request_id);
    }

    pub fn begin_peek(self: &Rc<Self>, origin_depth: usize, location: Location) {
        let origin = self.location_at(origin_depth);
        self.close_peek();
        if self.peek_request.get().is_some() || self.location_at(origin_depth) != origin {
            return;
        }
        let request_id = self.new_request_id();
        if !self
            .state
            .borrow_mut()
            .begin_peek(origin_depth, location.clone(), request_id)
        {
            return;
        }

        self.peek_request.set(Some(request_id));
        self.emit(BrowserEvent::PeekStarted {
            location: location.clone(),
        });
        if self.peek_request.get() != Some(request_id) {
            return;
        }
        let weak: Weak<Self> = Rc::downgrade(self);
        let emit = Rc::new(move |event| {
            if let Some(browser) = weak.upgrade() {
                browser.handle_directory_event(event);
            }
        });
        let handle = self.source.enumerate(
            DirectoryRequest {
                id: request_id,
                location,
                batch_size: 1024,
                include_hidden: self.preferences.get().show_hidden,
            },
            emit,
        );
        if self.peek_request.get() == Some(request_id) {
            let previous = self.peek_load.replace(Some(handle));
            drop(previous);
        }
    }

    pub fn close_peek(&self) -> bool {
        self.peek_request.set(None);
        let closed = self.state.borrow_mut().clear_peek();
        let handle = self.peek_load.take();
        if closed {
            self.emit(BrowserEvent::PeekClosed);
        }
        drop(handle);
        closed
    }

    pub fn escape(&self) {
        if self.close_peek() {
            return;
        }

        let closed = self.state.borrow_mut().close_deepest();
        if let Some((depth, position)) = closed {
            let len = depth + 1;
            self.loads.borrow_mut().truncate(len);
            self.monitors.borrow_mut().truncate(len);
            self.emit(BrowserEvent::ColumnsTruncated { len });
            self.emit(BrowserEvent::FocusChanged { depth, position });
        }
    }

    pub fn close_column(&self, depth: usize) {
        self.close_peek();
        let closed = self.state.borrow_mut().close_from(depth);
        if let Some((parent_depth, position)) = closed {
            self.loads.borrow_mut().truncate(depth);
            self.monitors.borrow_mut().truncate(depth);
            self.emit(BrowserEvent::ColumnsTruncated { len: depth });
            self.emit(BrowserEvent::FocusChanged {
                depth: parent_depth,
                position,
            });
        }
    }

    pub fn commit_peek(self: &Rc<Self>) {
        let target = self.state.borrow().peek_target();
        if let Some((origin_depth, location)) = target {
            self.close_peek();
            self.descend(origin_depth, location);
        }
    }

    pub fn set_sort_key(self: &Rc<Self>, depth: usize, sort_key: SortKey) {
        self.apply_column_preferences(depth, move |preferences| preferences.sort_key = sort_key);
    }

    pub fn set_sort(
        self: &Rc<Self>,
        depth: usize,
        sort_key: SortKey,
        sort_direction: SortDirection,
    ) {
        self.apply_column_preferences(depth, move |preferences| {
            preferences.sort_key = sort_key;
            preferences.sort_direction = sort_direction;
        });
    }

    pub fn set_sort_direction(self: &Rc<Self>, depth: usize, sort_direction: SortDirection) {
        self.apply_column_preferences(depth, move |preferences| {
            preferences.sort_direction = sort_direction;
        });
    }

    pub fn set_folders_first(self: &Rc<Self>, depth: usize, folders_first: bool) {
        self.apply_column_preferences(depth, move |preferences| {
            preferences.folders_first = folders_first;
        });
    }

    pub fn toggle_hidden(self: &Rc<Self>) {
        self.set_show_hidden(!self.preferences.get().show_hidden);
    }

    pub fn set_show_hidden(self: &Rc<Self>, show_hidden: bool) {
        if self.preferences.get().show_hidden == show_hidden {
            return;
        }
        self.close_peek();
        let mut preferences = self.preferences.get();
        preferences.show_hidden = show_hidden;
        self.preferences.set(preferences);

        let locations = {
            let mut state = self.state.borrow_mut();
            state.set_show_hidden(preferences.show_hidden);
            state
                .columns
                .iter()
                .map(|column| column.location.clone())
                .collect::<Vec<_>>()
        };
        for (depth, location) in locations.into_iter().enumerate() {
            self.refresh_column(depth);
            let monitor = self.install_monitor(depth, location);
            if let Some(slot) = self.monitors.borrow_mut().get_mut(depth) {
                *slot = monitor;
            }
        }
    }

    fn apply_column_preferences(
        self: &Rc<Self>,
        depth: usize,
        update: impl FnOnce(&mut ViewPreferences) + 'static,
    ) {
        if self.state.borrow().column_preferences(depth).is_none() {
            return;
        }
        let generation = self
            .pending_sort
            .get()
            .map_or(1, |(generation, _)| generation.saturating_add(1));
        if let Some((_, previous_depth)) = self.pending_sort.replace(Some((generation, depth))) {
            self.emit(BrowserEvent::SortingFinished {
                depth: previous_depth,
            });
        }
        self.emit(BrowserEvent::SortingStarted { depth });
        let epoch = self.monitor_epoch.get();
        let weak = Rc::downgrade(self);
        gio::glib::timeout_add_local_once(Duration::from_millis(16), move || {
            let Some(browser) = weak.upgrade() else {
                return;
            };
            if browser.monitor_epoch.get() != epoch
                || browser.pending_sort.get() != Some((generation, depth))
            {
                return;
            }
            let result = {
                let mut state = browser.state.borrow_mut();
                let Some(mut preferences) = state.column_preferences(depth) else {
                    drop(state);
                    browser.pending_sort.set(None);
                    browser.emit(BrowserEvent::SortingFinished { depth });
                    return;
                };
                update(&mut preferences);
                state.set_column_preferences(depth, preferences)
            };
            if let Some((entries, focused, positions)) = result {
                browser.emit(BrowserEvent::EntriesReplaced { depth, entries });
                if let Some(focused) = focused {
                    browser.emit(BrowserEvent::SelectionSetChanged {
                        depth,
                        positions,
                        focused,
                    });
                }
            }
            browser.pending_sort.set(None);
            browser.emit(BrowserEvent::SortingFinished { depth });
        });
    }

    pub fn can_go_back(&self) -> bool {
        self.state.borrow().can_go_back()
    }

    pub fn back_locations(&self) -> Vec<Location> {
        self.state.borrow().back_locations()
    }

    pub fn back_to(self: &Rc<Self>, steps: usize) {
        let target = self.state.borrow_mut().go_back_to(steps);
        if let Some(target) = target {
            self.restore_path(target);
        }
    }

    pub fn can_go_forward(&self) -> bool {
        self.state.borrow().can_go_forward()
    }

    pub fn can_go_parent(&self) -> bool {
        self.state.borrow().can_go_parent()
    }

    pub fn back(self: &Rc<Self>) {
        let target = self.state.borrow_mut().go_back();
        if let Some(target) = target {
            self.restore_path(target);
        }
    }

    pub fn forward(self: &Rc<Self>) {
        let target = self.state.borrow_mut().go_forward();
        if let Some(target) = target {
            self.restore_path(target);
        }
    }

    pub fn parent(self: &Rc<Self>) {
        let target = self.state.borrow_mut().go_parent();
        if let Some(target) = target {
            self.restore_path(target);
        }
    }

    pub fn select(&self, depth: usize, position: usize) {
        let selected = self.state.borrow_mut().select(depth, position);
        if selected {
            self.emit(BrowserEvent::FocusChanged {
                depth,
                position: Some(position),
            });
        }
    }

    pub fn entry_at(&self, depth: usize, position: usize) -> Option<FileEntry> {
        self.state.borrow().entry_at(depth, position)
    }

    pub fn column_preferences(&self, depth: usize) -> Option<ViewPreferences> {
        self.state.borrow().column_preferences(depth)
    }

    pub fn column_location(&self, depth: usize) -> Option<Location> {
        self.state
            .borrow()
            .columns
            .get(depth)
            .map(|c| c.location.clone())
    }

    pub fn set_preferences(&self, preferences: ViewPreferences) {
        self.preferences.set(preferences);
        self.state.borrow_mut().set_preferences(preferences);
    }

    pub fn column_snapshot(&self, depth: usize) -> Option<BrowserColumnSnapshot> {
        let state = self.state.borrow();
        let column = state.columns.get(depth)?;
        Some(BrowserColumnSnapshot {
            location: column.location.clone(),
            entries: column.entries.clone(),
            selected_positions: state.selected_positions(depth),
            loading: column.load_state == crate::app::navigation::LoadState::Loading,
            notice: column.notice.clone(),
        })
    }

    pub fn focused_item(&self) -> Option<(usize, usize, FileEntry)> {
        self.state.borrow().focused_entry()
    }

    pub fn rename_item(&self) -> Option<(usize, usize, FileEntry)> {
        let state = self.state.borrow();
        if let Some(focused) = state.focused_entry() {
            return Some(focused);
        }
        let depth = state.active_depth()?.checked_sub(1)?;
        let position = state.active_child_position(depth)?;
        let entry = state.entry_at(depth, position)?;
        Some((depth, position, entry))
    }

    pub fn focused_entry(&self) -> Option<FileEntry> {
        self.focused_item().map(|(_, _, entry)| entry)
    }

    pub fn selected_entries(&self) -> Vec<FileEntry> {
        self.state.borrow().selected_entries()
    }

    pub fn column_entries(&self, depth: usize) -> Option<Vec<FileEntry>> {
        self.state
            .borrow()
            .columns
            .get(depth)
            .map(|col| col.entries.clone())
    }

    #[cfg(test)]
    pub fn selected_positions(&self, depth: usize) -> Vec<usize> {
        self.state.borrow().selected_positions(depth)
    }

    pub fn position_of_path(&self, depth: usize, path: &std::path::Path) -> Option<usize> {
        self.state
            .borrow()
            .columns
            .get(depth)?
            .entries
            .iter()
            .position(|entry| entry.location.native_path() == Some(path))
    }

    pub fn set_selection(&self, depth: usize, positions: &[usize], focused: Option<usize>) {
        let changed = self
            .state
            .borrow_mut()
            .set_selection(depth, positions, focused);
        if changed {
            tracing::debug!(depth, selected = positions.len(), "selection changed");
            self.emit(BrowserEvent::SelectionEdited);
        }
    }

    pub(crate) fn select_locations(&self, depth: usize, locations: &[Location]) -> bool {
        let mut state = self.state.borrow_mut();
        let Some(column) = state.columns.get(depth) else {
            return false;
        };
        let mut positions = Vec::new();
        for location in locations {
            if let Some(position) = column
                .entries
                .iter()
                .position(|entry| &entry.location == location)
                && !positions.contains(&position)
            {
                positions.push(position);
            }
        }
        let Some(focused) = positions.first().copied() else {
            return false;
        };
        if !state.set_selection(depth, &positions, Some(focused)) {
            return false;
        }
        drop(state);
        self.emit(BrowserEvent::SelectionSetChanged {
            depth,
            positions,
            focused,
        });
        true
    }

    pub fn select_all(&self, depth: usize) {
        let count = self
            .state
            .borrow()
            .columns
            .get(depth)
            .map_or(0, |column| column.entries.len());
        if count == 0 {
            return;
        }
        let positions: Vec<_> = (0..count).collect();
        let focused = count - 1;
        if self
            .state
            .borrow_mut()
            .set_selection(depth, &positions, Some(focused))
        {
            self.emit(BrowserEvent::SelectionSetChanged {
                depth,
                positions,
                focused,
            });
        }
    }

    pub fn invert_selection(&self, depth: usize) {
        let (count, current_selection) = {
            let state = self.state.borrow();
            let Some(column) = state.columns.get(depth) else {
                return;
            };
            (column.entries.len(), state.selected_positions(depth))
        };
        if count == 0 {
            return;
        }
        let positions: Vec<_> = (0..count)
            .filter(|pos| !current_selection.contains(pos))
            .collect();
        let focused = positions.last().copied();
        if self
            .state
            .borrow_mut()
            .set_selection(depth, &positions, focused)
        {
            let focused = focused.unwrap_or(0);
            self.emit(BrowserEvent::SelectionSetChanged {
                depth,
                positions,
                focused,
            });
        }
    }

    pub fn active_child_position(&self, depth: usize) -> Option<usize> {
        self.state.borrow().active_child_position(depth)
    }

    pub fn rename(self: &Rc<Self>, entry: FileEntry, new_name: String) {
        self.rename_inner(entry, new_name, true);
    }

    fn rename_inner(self: &Rc<Self>, entry: FileEntry, new_name: String, record_undo: bool) {
        if let Err(message) = validate_basename(&new_name) {
            self.emit(BrowserEvent::RenameFailed {
                message: message.to_owned(),
            });
            return;
        }
        let Some(provider) = self.operation_provider.borrow().clone() else {
            self.emit(BrowserEvent::RenameFailed {
                message: "File operations are unavailable".to_owned(),
            });
            return;
        };
        let Some(request_id) = self.begin_operation(true) else {
            return;
        };
        if record_undo {
            let old_name = entry.display_name.clone();
            let target_location = entry
                .location
                .parent()
                .map(|parent| {
                    if let Some(path) = parent.native_path() {
                        Location::local(path.join(&new_name))
                    } else {
                        entry.location.clone()
                    }
                })
                .unwrap_or_else(|| entry.location.clone());
            self.pending_undo.borrow_mut().insert(
                request_id,
                UndoEntry::Rename {
                    location: target_location,
                    old_name,
                    new_name: new_name.clone(),
                },
            );
        }
        let emit = self.operation_callback(request_id, true);
        let load = provider.rename(
            RenameRequest {
                id: request_id,
                entry,
                new_name,
            },
            emit,
        );
        self.attach_operation_load(request_id, load);
    }

    pub fn batch_rename(self: &Rc<Self>, renames: Vec<(FileEntry, String)>) {
        if renames.is_empty() {
            return;
        }
        if self.current_operation.get().is_some() {
            self.emit(BrowserEvent::OperationRejected {
                message: "Wait for the current file operation to finish".to_owned(),
            });
            return;
        }
        for (_, new_name) in &renames {
            if let Err(message) = validate_basename(new_name) {
                self.emit(BrowserEvent::RenameFailed {
                    message: message.to_owned(),
                });
                return;
            }
        }
        self.active_batch_done.borrow_mut().clear();
        self.recording_batch_undo.set(true);
        self.pending_renames.replace(renames.into());
        self.start_next_queued_rename();
    }

    fn start_next_queued_rename(self: &Rc<Self>) -> bool {
        let Some((entry, new_name)) = self.pending_renames.borrow_mut().pop_front() else {
            let done = std::mem::take(&mut *self.active_batch_done.borrow_mut());
            if self.recording_batch_undo.get() && !done.is_empty() {
                self.undo_history
                    .borrow_mut()
                    .push(UndoEntry::BatchRename { renames: done });
            }
            self.recording_batch_undo.set(true);
            return false;
        };
        let old_name = entry.display_name.clone();
        let target_location = entry
            .location
            .parent()
            .and_then(|parent| {
                parent
                    .native_path()
                    .map(|p| Location::local(p.join(&new_name)))
            })
            .unwrap_or_else(|| entry.location.clone());
        if self.recording_batch_undo.get() {
            self.active_batch_done
                .borrow_mut()
                .push((target_location, old_name, new_name.clone()));
        }
        self.rename_inner(entry, new_name, false);
        true
    }

    pub fn can_undo(&self) -> bool {
        self.undo_history.borrow().can_undo()
    }

    pub fn describe_last_undo(&self) -> Option<String> {
        self.undo_history.borrow().describe_last()
    }

    pub fn undo_last(self: &Rc<Self>) -> Option<String> {
        if self.current_operation.get().is_some() {
            return None;
        }
        let weak = Rc::downgrade(self);
        self.undo_history.borrow_mut().undo_with(|entry| {
            let Some(browser) = weak.upgrade() else {
                return false;
            };
            match entry {
                UndoEntry::Rename {
                    location,
                    old_name,
                    new_name,
                } => {
                    let Some(path) = location.native_path() else {
                        return false;
                    };
                    let entry = FileEntry(Rc::new(crate::model::FileEntryInner {
                        location: location.clone(),
                        native_name: path
                            .file_name()
                            .map(std::ffi::OsStr::to_os_string)
                            .unwrap_or_else(|| new_name.clone().into()),
                        display_name: new_name,
                        kind: if path.is_dir() {
                            crate::model::EntryKind::Directory
                        } else {
                            crate::model::EntryKind::File
                        },
                        size: crate::model::MetadataValue::Unknown,
                        modified_unix_seconds: crate::model::MetadataValue::Unknown,
                        music_tags: None,
                        trash_info: None,
                    }));
                    browser.rename_inner(entry, old_name, false);
                    true
                }
                UndoEntry::BatchRename { renames } => {
                    let queue: Vec<(FileEntry, String)> = renames
                        .into_iter()
                        .rev()
                        .filter_map(|(location, old_name, new_name)| {
                            let path = location.native_path()?;
                            let entry = FileEntry(Rc::new(crate::model::FileEntryInner {
                                location: location.clone(),
                                native_name: path
                                    .file_name()
                                    .map(std::ffi::OsStr::to_os_string)
                                    .unwrap_or_else(|| new_name.clone().into()),
                                display_name: new_name,
                                kind: if path.is_dir() {
                                    crate::model::EntryKind::Directory
                                } else {
                                    crate::model::EntryKind::File
                                },
                                size: crate::model::MetadataValue::Unknown,
                                modified_unix_seconds: crate::model::MetadataValue::Unknown,
                                music_tags: None,
                                trash_info: None,
                            }));
                            Some((entry, old_name))
                        })
                        .collect();
                    if queue.is_empty() {
                        return false;
                    }
                    browser.active_batch_done.borrow_mut().clear();
                    browser.recording_batch_undo.set(false);
                    browser.pending_renames.replace(queue.into());
                    browser.start_next_queued_rename()
                }
                UndoEntry::Trash { entries } => {
                    browser.restore(entries);
                    true
                }
                UndoEntry::Create { location } => {
                    let Some(entry) = stub_entry_for_location(&location) else {
                        return false;
                    };
                    browser.suppress_trash_undo.set(true);
                    browser.delete(vec![entry], false);
                    true
                }
                UndoEntry::Duplicate { created } => {
                    let entries: Vec<FileEntry> =
                        created.iter().filter_map(stub_entry_for_location).collect();
                    if entries.is_empty() {
                        return false;
                    }
                    browser.suppress_trash_undo.set(true);
                    browser.delete(entries, false);
                    true
                }
                UndoEntry::Move { moved } => {
                    let mut by_parent: std::collections::BTreeMap<
                        std::path::PathBuf,
                        (Vec<Location>, Vec<Option<String>>),
                    > = std::collections::BTreeMap::new();
                    for (original_source, current_target) in moved {
                        let Some(source_path) = original_source.native_path() else {
                            continue;
                        };
                        let Some(parent) = source_path.parent() else {
                            continue;
                        };
                        let orig_name = source_path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned());
                        let entry = by_parent.entry(parent.to_path_buf()).or_default();
                        entry.0.push(current_target);
                        entry.1.push(orig_name);
                    }
                    let queue: VecDeque<(Location, Vec<Location>, Vec<Option<String>>)> = by_parent
                        .into_iter()
                        .map(|(parent, (items, names))| (Location::local(parent), items, names))
                        .collect();
                    if queue.is_empty() {
                        return false;
                    }
                    browser.pending_undo_transfers.replace(queue);
                    browser.start_next_undo_transfer()
                }
            }
        })
    }

    fn start_next_undo_transfer(self: &Rc<Self>) -> bool {
        let Some((destination, sources, target_names)) =
            self.pending_undo_transfers.borrow_mut().pop_front()
        else {
            return false;
        };
        self.transfer_inner(destination, sources, target_names, true, false, false);
        true
    }

    pub fn create_directory(self: &Rc<Self>, parent: Location, name: String) {
        if let Err(message) = validate_basename(&name) {
            self.emit(BrowserEvent::OperationFailed {
                message: message.to_owned(),
            });
            return;
        }
        let Some(provider) = self.operation_provider.borrow().clone() else {
            self.emit(BrowserEvent::OperationFailed {
                message: "File operations are unavailable".to_owned(),
            });
            return;
        };
        let Some(request_id) = self.begin_operation(false) else {
            return;
        };
        if let Some(parent_path) = parent.native_path() {
            self.pending_undo.borrow_mut().insert(
                request_id,
                UndoEntry::Create {
                    location: Location::local(parent_path.join(&name)),
                },
            );
        }
        let load = provider.create_directory(
            CreateDirectoryRequest {
                id: request_id,
                parent,
                name,
            },
            self.operation_callback(request_id, false),
        );
        self.attach_operation_load(request_id, load);
    }

    pub fn create_file(self: &Rc<Self>, parent: Location, name: String) {
        if let Err(message) = validate_basename(&name) {
            self.emit(BrowserEvent::OperationFailed {
                message: message.to_owned(),
            });
            return;
        }
        let Some(provider) = self.operation_provider.borrow().clone() else {
            self.emit(BrowserEvent::OperationFailed {
                message: "File operations are unavailable".to_owned(),
            });
            return;
        };
        let Some(request_id) = self.begin_operation(false) else {
            return;
        };
        if let Some(parent_path) = parent.native_path() {
            self.pending_undo.borrow_mut().insert(
                request_id,
                UndoEntry::Create {
                    location: Location::local(parent_path.join(&name)),
                },
            );
        }
        let load = provider.create_file(
            CreateFileRequest {
                id: request_id,
                parent,
                name,
            },
            self.operation_callback(request_id, false),
        );
        self.attach_operation_load(request_id, load);
    }

    pub fn transfer(
        self: &Rc<Self>,
        destination: Location,
        sources: Vec<Location>,
        target_names: Vec<Option<String>>,
        move_sources: bool,
        overwrite_existing: bool,
    ) {
        self.transfer_inner(
            destination,
            sources,
            target_names,
            move_sources,
            overwrite_existing,
            true,
        );
    }

    pub fn duplicate_transfer(
        self: &Rc<Self>,
        destination: Location,
        sources: Vec<Location>,
        target_names: Vec<Option<String>>,
    ) {
        if sources.is_empty() {
            return;
        }
        let created: Vec<Location> = destination
            .native_path()
            .map(|dest| {
                target_names
                    .iter()
                    .filter_map(|name| name.as_ref().map(|n| Location::local(dest.join(n))))
                    .collect()
            })
            .unwrap_or_default();
        self.transfer_inner(destination, sources, target_names, false, false, false);
        if !created.is_empty()
            && let Some(request_id) = self.current_operation.get()
        {
            self.pending_undo
                .borrow_mut()
                .insert(request_id, UndoEntry::Duplicate { created });
        }
    }

    fn transfer_inner(
        self: &Rc<Self>,
        destination: Location,
        sources: Vec<Location>,
        target_names: Vec<Option<String>>,
        move_sources: bool,
        overwrite_existing: bool,
        record_undo: bool,
    ) {
        if sources.is_empty() {
            return;
        }
        let Some(provider) = self.operation_provider.borrow().clone() else {
            self.emit(BrowserEvent::OperationFailed {
                message: "File operations are unavailable".to_owned(),
            });
            return;
        };
        let Some(request_id) = self.begin_operation(false) else {
            return;
        };
        self.transfer_operation.set(true);
        self.transfer_sources.replace(sources.clone());
        self.transfer_move_sources.set(move_sources);
        if record_undo && move_sources && destination.native_path().is_some() {
            self.pending_undo_move_requests
                .borrow_mut()
                .insert(request_id);
        }
        self.emit(BrowserEvent::TransferStarted {
            total: sources.len(),
        });
        if self.current_operation.get() != Some(request_id) {
            return;
        }
        let load = provider.paste(
            PasteRequest {
                id: request_id,
                destination,
                sources,
                target_names,
                move_sources,
                overwrite_existing,
            },
            self.operation_callback(request_id, false),
        );
        self.attach_operation_load(request_id, load);
    }

    pub fn delete(self: &Rc<Self>, entries: Vec<FileEntry>, permanent: bool) {
        if entries.is_empty() {
            return;
        }
        let Some(provider) = self.operation_provider.borrow().clone() else {
            self.emit(BrowserEvent::OperationFailed {
                message: "File operations are unavailable".to_owned(),
            });
            return;
        };
        let total = entries.len();
        let Some(request_id) = self.begin_operation(false) else {
            return;
        };
        self.deletion_operation.set(true);
        if total > 1 {
            self.emit(BrowserEvent::DeletionStarted { total });
        }
        if self.current_operation.get() != Some(request_id) {
            return;
        }
        let load = provider.delete(
            DeleteRequest {
                id: request_id,
                entries,
                permanent,
            },
            self.operation_callback(request_id, false),
        );
        self.attach_operation_load(request_id, load);
    }

    pub fn restore(self: &Rc<Self>, entries: Vec<FileEntry>) {
        if entries.is_empty() {
            return;
        }
        let Some(provider) = self.operation_provider.borrow().clone() else {
            self.emit(BrowserEvent::OperationFailed {
                message: "File operations are unavailable".to_owned(),
            });
            return;
        };
        let total = entries.len();
        let Some(request_id) = self.begin_operation(false) else {
            return;
        };
        self.restoration_operation.set(true);
        if total > 1 {
            self.emit(BrowserEvent::RestorationStarted { total });
        }
        if self.current_operation.get() != Some(request_id) {
            return;
        }
        let load = provider.restore(
            RestoreRequest {
                id: request_id,
                entries,
            },
            self.operation_callback(request_id, false),
        );
        self.attach_operation_load(request_id, load);
    }

    pub fn extract_archive(self: &Rc<Self>, archive: Location, destination: Location) {
        let Some(provider) = self.operation_provider.borrow().clone() else {
            self.emit(BrowserEvent::OperationFailed {
                message: "Archive operations are unavailable".to_owned(),
            });
            return;
        };
        let Some(request_id) = self.begin_operation(false) else {
            return;
        };
        self.archive_operation.set(true);
        self.emit(BrowserEvent::ArchiveStarted {
            title: "Extracting archive".to_owned(),
        });
        if self.current_operation.get() != Some(request_id) {
            return;
        }
        let load = provider.extract_archive(
            ExtractArchiveRequest {
                id: request_id,
                archive,
                destination,
            },
            self.operation_callback(request_id, false),
        );
        self.attach_operation_load(request_id, load);
    }

    pub fn compress_archive(self: &Rc<Self>, sources: Vec<Location>, output: Location) {
        if sources.is_empty() {
            return;
        }
        let Some(provider) = self.operation_provider.borrow().clone() else {
            self.emit(BrowserEvent::OperationFailed {
                message: "Archive operations are unavailable".to_owned(),
            });
            return;
        };
        let Some(request_id) = self.begin_operation(false) else {
            return;
        };
        self.archive_operation.set(true);
        self.emit(BrowserEvent::ArchiveStarted {
            title: "Creating archive".to_owned(),
        });
        if self.current_operation.get() != Some(request_id) {
            return;
        }
        let load = provider.compress_archive(
            CompressArchiveRequest {
                id: request_id,
                sources,
                output,
            },
            self.operation_callback(request_id, false),
        );
        self.attach_operation_load(request_id, load);
    }

    pub fn cancel_file_operation(&self) {
        self.finish_operation();
    }

    fn finish_operation(&self) {
        self.current_operation.set(None);
        let deleting = self.deletion_operation.replace(false);
        let restoring = self.restoration_operation.replace(false);
        let transferring = self.transfer_operation.replace(false);
        let archiving = self.archive_operation.replace(false);
        self.transfer_sources.borrow_mut().clear();
        let load = self.operation_load.borrow_mut().take();
        drop(load);
        if deleting {
            self.emit(BrowserEvent::DeletionFinished);
        }
        if restoring {
            self.emit(BrowserEvent::RestorationFinished);
        }
        if transferring {
            self.emit(BrowserEvent::TransferFinished);
        }
        if archiving {
            self.emit(BrowserEvent::ArchiveFinished);
        }
    }

    fn begin_operation(&self, rename: bool) -> Option<OperationRequestId> {
        if self.current_operation.get().is_some() {
            let message = "Another file operation is still running. Wait for it to finish or cancel it first.".to_owned();
            self.emit(if rename {
                BrowserEvent::RenameFailed { message }
            } else {
                BrowserEvent::OperationRejected { message }
            });
            return None;
        }
        let request_id = OperationRequestId(self.next_request.get());
        self.next_request
            .set(self.next_request.get().saturating_add(1));
        self.current_operation.set(Some(request_id));
        Some(request_id)
    }

    fn attach_operation_load(&self, request_id: OperationRequestId, load: LoadHandle) {
        if self.current_operation.get() == Some(request_id) {
            self.operation_load.replace(Some(load));
        }
    }

    fn operation_callback(
        self: &Rc<Self>,
        request_id: OperationRequestId,
        rename: bool,
    ) -> Rc<dyn Fn(OperationEvent)> {
        let weak = Rc::downgrade(self);
        Rc::new(move |event| {
            let Some(browser) = weak.upgrade() else {
                return;
            };
            let event_id = match &event {
                OperationEvent::Renamed { request_id }
                | OperationEvent::Created { request_id }
                | OperationEvent::Pasted { request_id }
                | OperationEvent::TransferProgress { request_id, .. }
                | OperationEvent::TransferConflict { request_id, .. }
                | OperationEvent::TransferItemCompleted { request_id, .. }
                | OperationEvent::TransferCompletedWithErrors { request_id, .. }
                | OperationEvent::DeleteProgress { request_id, .. }
                | OperationEvent::RestoreProgress { request_id, .. }
                | OperationEvent::ArchiveProgress { request_id, .. }
                | OperationEvent::ArchiveCompleted { request_id, .. }
                | OperationEvent::Deleted { request_id, .. }
                | OperationEvent::Trashed { request_id, .. }
                | OperationEvent::CompletedWithErrors { request_id, .. }
                | OperationEvent::Restored { request_id, .. }
                | OperationEvent::RestoreCompletedWithErrors { request_id, .. }
                | OperationEvent::Failed { request_id, .. } => *request_id,
            };
            if event_id != request_id || browser.current_operation.get() != Some(event_id) {
                if let OperationEvent::TransferConflict { reply, .. } = &event {
                    reply.respond(crate::services::ConflictResolution {
                        action: crate::services::ConflictAction::Cancel,
                        apply_to_remaining: false,
                    });
                }
                return;
            }
            if let OperationEvent::TransferConflict {
                source,
                existing,
                reply,
                ..
            } = &event
            {
                browser.emit(BrowserEvent::TransferConflict {
                    source: source.clone(),
                    existing: existing.clone(),
                    reply: reply.clone(),
                });
                return;
            }
            if let OperationEvent::TransferItemCompleted {
                request_id,
                source,
                move_source,
                target,
            } = &event
            {
                if !browser.transfer_operation.get()
                    || *move_source != browser.transfer_move_sources.get()
                {
                    return;
                }
                let mut sources = browser.transfer_sources.borrow_mut();
                if !sources.contains(source) {
                    return;
                }
                sources.retain(|location| location != source);
                drop(sources);
                if *move_source
                    && browser
                        .pending_undo_move_requests
                        .borrow()
                        .contains(request_id)
                    && let Some(target) = target.clone()
                {
                    browser
                        .completed_moves
                        .borrow_mut()
                        .entry(*request_id)
                        .or_default()
                        .push((source.clone(), target));
                }
                browser.emit(BrowserEvent::TransferItemCompleted {
                    source: source.clone(),
                    move_source: *move_source,
                });
                return;
            }
            if let OperationEvent::Trashed { entries, .. } = &event {
                if !entries.is_empty() && !browser.suppress_trash_undo.get() {
                    browser.undo_history.borrow_mut().push(UndoEntry::Trash {
                        entries: entries.clone(),
                    });
                }
                return;
            }
            if let OperationEvent::DeleteProgress {
                completed,
                total,
                deleted_location,
                ..
            } = &event
            {
                if let Some(location) = deleted_location {
                    browser.remove_deleted_locations(std::slice::from_ref(location));
                }
                if *total > 1 {
                    browser.emit(BrowserEvent::DeletionProgress {
                        completed: *completed,
                        total: *total,
                    });
                }
                return;
            }
            if let OperationEvent::RestoreProgress {
                completed,
                total,
                restored_location,
                ..
            } = &event
            {
                if let Some(location) = restored_location {
                    browser.remove_deleted_locations(std::slice::from_ref(location));
                }
                if *total > 1 {
                    browser.emit(BrowserEvent::RestorationProgress {
                        completed: *completed,
                        total: *total,
                    });
                }
                return;
            }
            if let OperationEvent::TransferProgress {
                completed,
                total,
                bytes_transferred,
                bytes_copied,
                total_bytes,
                ..
            } = &event
            {
                browser.emit(BrowserEvent::TransferProgress {
                    completed: *completed,
                    total: *total,
                    bytes_transferred: *bytes_transferred,
                    bytes_copied: *bytes_copied,
                    total_bytes: *total_bytes,
                });
                return;
            }
            if let OperationEvent::ArchiveProgress {
                completed, total, ..
            } = &event
            {
                browser.emit(BrowserEvent::ArchiveProgress {
                    completed: *completed,
                    total: *total,
                });
                return;
            }
            browser.finish_operation();
            match event {
                OperationEvent::Failed {
                    request_id: done_id,
                    message,
                } if rename => {
                    browser.pending_undo.borrow_mut().remove(&done_id);
                    if !browser.pending_renames.borrow().is_empty() {
                        browser.pending_renames.borrow_mut().clear();
                        browser.active_batch_done.borrow_mut().clear();
                        browser.recording_batch_undo.set(true);
                    }
                    browser.emit(BrowserEvent::RenameFailed { message });
                }
                OperationEvent::Failed {
                    request_id: done_id,
                    message,
                } => {
                    browser.suppress_trash_undo.set(false);
                    browser.pending_undo.borrow_mut().remove(&done_id);
                    browser
                        .pending_undo_move_requests
                        .borrow_mut()
                        .remove(&done_id);
                    browser.completed_moves.borrow_mut().remove(&done_id);
                    browser.pending_undo_transfers.borrow_mut().clear();
                    browser.emit(BrowserEvent::OperationFailed { message });
                }
                OperationEvent::CompletedWithErrors {
                    deleted_locations,
                    message,
                    ..
                } => {
                    browser.suppress_trash_undo.set(false);
                    browser.remove_deleted_locations(&deleted_locations);
                    browser.emit(BrowserEvent::OperationCompletedWithErrors { message });
                }
                OperationEvent::Deleted { locations, .. }
                | OperationEvent::Restored { locations, .. } => {
                    browser.suppress_trash_undo.set(false);
                    browser.remove_deleted_locations(&locations);
                }
                OperationEvent::RestoreCompletedWithErrors {
                    restored_locations,
                    message,
                    ..
                } => {
                    browser.remove_deleted_locations(&restored_locations);
                    browser.emit(BrowserEvent::OperationCompletedWithErrors { message });
                }
                OperationEvent::Renamed {
                    request_id: done_id,
                } => {
                    if let Some(undo_entry) = browser.pending_undo.borrow_mut().remove(&done_id) {
                        browser.undo_history.borrow_mut().push(undo_entry);
                    }
                    let more = browser.start_next_queued_rename();
                    if !more {
                        browser.emit(BrowserEvent::RenameCompleted);
                    }
                }
                OperationEvent::TransferCompletedWithErrors {
                    request_id: done_id,
                    message,
                } => {
                    browser.pending_undo.borrow_mut().remove(&done_id);
                    let was_tracked = browser
                        .pending_undo_move_requests
                        .borrow_mut()
                        .remove(&done_id);
                    if was_tracked
                        && let Some(moved) = browser.completed_moves.borrow_mut().remove(&done_id)
                        && !moved.is_empty()
                    {
                        browser
                            .undo_history
                            .borrow_mut()
                            .push(UndoEntry::Move { moved });
                    } else {
                        browser.completed_moves.borrow_mut().remove(&done_id);
                    }
                    browser.pending_undo_transfers.borrow_mut().clear();
                    browser.emit(BrowserEvent::OperationCompletedWithErrors { message });
                }
                OperationEvent::Created {
                    request_id: done_id,
                } => {
                    if let Some(undo_entry) = browser.pending_undo.borrow_mut().remove(&done_id) {
                        browser.undo_history.borrow_mut().push(undo_entry);
                    }
                    if let Some(depth) = browser.active_depth() {
                        browser.refresh_column(depth);
                    }
                }
                OperationEvent::Pasted {
                    request_id: done_id,
                } => {
                    if let Some(undo_entry) = browser.pending_undo.borrow_mut().remove(&done_id) {
                        browser.undo_history.borrow_mut().push(undo_entry);
                    }
                    let was_tracked = browser
                        .pending_undo_move_requests
                        .borrow_mut()
                        .remove(&done_id);
                    if was_tracked
                        && let Some(moved) = browser.completed_moves.borrow_mut().remove(&done_id)
                        && !moved.is_empty()
                    {
                        browser
                            .undo_history
                            .borrow_mut()
                            .push(UndoEntry::Move { moved });
                    } else {
                        browser.completed_moves.borrow_mut().remove(&done_id);
                    }
                    let _ = browser.start_next_undo_transfer();
                }
                OperationEvent::Trashed { .. } => {}
                OperationEvent::ArchiveCompleted { refresh, .. } => {
                    browser.refresh_location(&refresh);
                }
                OperationEvent::DeleteProgress { .. }
                | OperationEvent::TransferConflict { .. }
                | OperationEvent::RestoreProgress { .. }
                | OperationEvent::TransferItemCompleted { .. }
                | OperationEvent::TransferProgress { .. } => {}
                OperationEvent::ArchiveProgress { .. } => {}
            }
        })
    }

    pub fn preview(self: &Rc<Self>, depth: usize, position: usize) {
        let Some(entry) = self.entry_at(depth, position) else {
            return;
        };
        if entry.is_directory() && self.is_open_child(depth, &entry.location) {
            return;
        }
        self.select(depth, position);
        if entry.is_directory() {
            self.descend(depth, entry.location.clone());
        } else {
            self.emit(BrowserEvent::PreviewRequested { entry });
        }
    }

    pub fn open_location(&self, location: Location) {
        self.emit(BrowserEvent::OpenRequested { location });
    }

    pub fn activate(self: &Rc<Self>, depth: usize, position: usize) {
        if self
            .entry_at(depth, position)
            .is_some_and(|entry| entry.is_directory() && self.is_open_child(depth, &entry.location))
        {
            return;
        }
        self.select(depth, position);
        self.activate_focused();
    }

    fn is_open_child(&self, parent_depth: usize, location: &Location) -> bool {
        parent_depth
            .checked_add(1)
            .and_then(|depth| self.location_at(depth))
            .as_ref()
            == Some(location)
    }

    /// Activates an item using conventional single-pane explorer navigation.
    pub fn activate_in_place(self: &Rc<Self>, depth: usize, position: usize) {
        self.select(depth, position);
        let Some(entry) = self.entry_at(depth, position) else {
            return;
        };
        if entry.is_directory() {
            self.navigate(entry.location.clone());
        } else if is_archive_entry(&entry) {
            if let Some(path) = entry.location.native_path() {
                self.navigate(Location::uri(format!("archive://{}/", path.display())));
                return;
            }
            self.emit(BrowserEvent::OpenRequested {
                location: entry.location.clone(),
            });
        } else {
            self.emit(BrowserEvent::OpenRequested {
                location: entry.location.clone(),
            });
        }
    }

    pub fn activate_focused_in_place(self: &Rc<Self>) {
        let Some((depth, position, _)) = self.focused_item() else {
            self.move_selection(1);
            return;
        };
        self.activate_in_place(depth, position);
    }

    pub fn move_selection(&self, direction: i32) {
        let moved = self.state.borrow_mut().move_selection(direction);
        if let Some((depth, position)) = moved {
            self.emit(BrowserEvent::FocusChanged {
                depth,
                position: Some(position),
            });
        }
    }

    pub fn extend_selection(&self, direction: i32) {
        let extended = self.state.borrow_mut().extend_selection(direction);
        if let Some((depth, focused, positions)) = extended {
            self.emit(BrowserEvent::SelectionSetChanged {
                depth,
                positions,
                focused,
            });
        }
    }

    pub fn focus_parent(&self) {
        let focus = self.state.borrow_mut().focus_parent();
        if let Some((depth, position)) = focus {
            self.emit(BrowserEvent::FocusChanged { depth, position });
        }
    }

    pub fn activate_focused(self: &Rc<Self>) {
        let focused = self.state.borrow().focused_entry();
        let Some((depth, _, entry)) = focused else {
            self.move_selection(1);
            return;
        };

        if entry.is_directory() {
            self.descend(depth, entry.location.clone());
        } else if is_archive_entry(&entry) {
            if let Some(path) = entry.location.native_path() {
                self.descend(
                    depth,
                    Location::uri(format!("archive://{}/", path.display())),
                );
                return;
            }
            self.emit(BrowserEvent::OpenRequested {
                location: entry.location.clone(),
            });
        } else {
            self.emit(BrowserEvent::OpenRequested {
                location: entry.location.clone(),
            });
        }
    }

    fn restore_path(self: &Rc<Self>, path: NavigationPath) {
        self.close_peek();
        self.loads.borrow_mut().clear();
        self.monitors.borrow_mut().clear();
        let loads: Vec<_> = path
            .locations()
            .iter()
            .cloned()
            .map(|location| {
                let request_id = self.new_request_id();
                (location, request_id)
            })
            .collect();
        self.state
            .borrow_mut()
            .restore(path, loads.iter().map(|(_, request_id)| *request_id));

        self.emit(BrowserEvent::Reset);
        let active_depth = loads.len().checked_sub(1);
        for (depth, (location, request_id)) in loads.into_iter().enumerate() {
            self.emit(BrowserEvent::ColumnAdded {
                depth,
                location: location.clone(),
            });
            self.start_load(depth, location, request_id);
        }
        if let Some(depth) = active_depth {
            self.emit(BrowserEvent::FocusChanged {
                depth,
                position: None,
            });
        }
    }

    fn start_load(self: &Rc<Self>, depth: usize, location: Location, request_id: RequestId) {
        let handle = self.request_directory(location.clone(), request_id);
        self.loads.borrow_mut().push(handle);

        let monitor = self.install_monitor(depth, location);
        self.monitors.borrow_mut().push(monitor);
    }

    fn install_monitor(self: &Rc<Self>, depth: usize, location: Location) -> Option<LoadHandle> {
        let weak: Weak<Self> = Rc::downgrade(self);
        let watched = location.clone();
        let epoch = self.monitor_epoch.get();
        let notify = Rc::new(move |change| {
            if let Some(browser) = weak.upgrade()
                && browser.monitor_epoch.get() == epoch
                && browser.location_at(depth).as_ref() == Some(&watched)
            {
                browser.handle_directory_change(depth, &watched, change);
            }
        });
        self.source
            .watch(location, self.preferences.get().show_hidden, notify)
    }

    fn request_directory(self: &Rc<Self>, location: Location, request_id: RequestId) -> LoadHandle {
        let weak: Weak<Self> = Rc::downgrade(self);
        let emit = Rc::new(move |event| {
            if let Some(browser) = weak.upgrade() {
                browser.handle_directory_event(event);
            }
        });
        self.source.enumerate(
            DirectoryRequest {
                id: request_id,
                location,
                batch_size: 1024,
                include_hidden: self.preferences.get().show_hidden,
            },
            emit,
        )
    }

    fn remove_deleted_locations(self: &Rc<Self>, locations: &[Location]) {
        for location in locations {
            let Some(parent) = deletion_parent_location(location) else {
                continue;
            };
            let depths = {
                let state = self.state.borrow();
                let mut depths = Vec::new();
                let mut depth = 0;
                while let Some(open_location) = state.location_at(depth) {
                    if open_location == parent {
                        depths.push(depth);
                    }
                    depth += 1;
                }
                depths
            };
            for depth in depths {
                self.handle_directory_change(
                    depth,
                    &parent,
                    DirectoryChange::Remove(location.clone()),
                );
            }
        }
    }

    pub fn retry_column(self: &Rc<Self>, depth: usize) {
        self.refresh_column(depth);
    }

    fn refresh_column(self: &Rc<Self>, depth: usize) {
        let request_id = self.new_request_id();
        let location = self.state.borrow_mut().reload_column(depth, request_id);
        let Some(location) = location else {
            return;
        };
        self.emit(BrowserEvent::ColumnReloaded { depth });
        self.source.invalidate(&location);
        let handle = self.request_directory(location, request_id);
        if let Some(load) = self.loads.borrow_mut().get_mut(depth) {
            *load = handle;
        }
    }

    fn refresh_location(self: &Rc<Self>, location: &Location) {
        let depths = {
            let state = self.state.borrow();
            let mut depths = Vec::new();
            let mut depth = 0;
            while let Some(open_location) = state.location_at(depth) {
                if &open_location == location {
                    depths.push(depth);
                }
                depth += 1;
            }
            depths
        };
        for depth in depths {
            self.refresh_column(depth);
        }
    }

    fn handle_directory_change(
        self: &Rc<Self>,
        depth: usize,
        watched: &Location,
        change: DirectoryChange,
    ) {
        if matches!(&change, DirectoryChange::Rescan) {
            self.refresh_column(depth);
            return;
        }
        let path_update = self
            .state
            .borrow()
            .path_after_external_change(depth, &change);
        if let Some(path) = path_update {
            self.restore_path(path);
            return;
        }

        let application = self
            .state
            .borrow_mut()
            .apply_directory_change(depth, watched, change);
        if let Some((splices, selected)) = application {
            let positions = self.state.borrow().selected_positions(depth);
            self.emit(BrowserEvent::EntriesSpliced {
                depth,
                splices,
                selected,
            });
            if let Some(focused) = selected {
                self.emit(BrowserEvent::SelectionSetChanged {
                    depth,
                    positions,
                    focused,
                });
            }
        }
    }

    fn handle_directory_event(&self, event: DirectoryEvent) {
        if self.invalidate_retained_request(&event) {
            return;
        }
        match event {
            DirectoryEvent::Restarted { request_id } => {
                let mut state = self.state.borrow_mut();
                if let Some(depth) = state.restart(request_id) {
                    drop(state);
                    self.emit(BrowserEvent::ColumnReloaded { depth });
                } else if state.restart_peek(request_id) {
                    drop(state);
                    self.emit(BrowserEvent::PeekEntriesReplaced {
                        entries: Vec::new(),
                    });
                }
            }
            DirectoryEvent::Snapshot {
                request_id,
                entries,
            } => {
                let mut state = self.state.borrow_mut();
                if let Some(depth) = state.apply_snapshot(request_id, entries) {
                    let entries = state.columns[depth].entries.clone();
                    let selected = state.columns[depth].selected;
                    let positions = state.selected_positions(depth);
                    drop(state);
                    self.emit(BrowserEvent::EntriesReplaced { depth, entries });
                    let state = self.state.borrow();
                    let still_current = state.accepts_request(depth, request_id)
                        && state.columns[depth].selected == selected
                        && state.selected_positions(depth) == positions;
                    drop(state);
                    if still_current && let Some(focused) = selected {
                        self.emit(BrowserEvent::SelectionSetChanged {
                            depth,
                            positions,
                            focused,
                        });
                    }
                }
            }
            DirectoryEvent::Batch {
                request_id,
                entries,
            } => {
                let mut state = self.state.borrow_mut();
                let application = state.apply_batch(request_id, entries.clone());
                if let Some((depth, insertions)) = application {
                    tracing::debug!(
                        request_id = request_id.0,
                        location = %state.columns[depth].location.display_path(),
                        entries = entries.len(),
                        "directory batch accepted"
                    );
                    let selected = state.columns[depth].selected;
                    let positions = state.selected_positions(depth);
                    drop(state);
                    self.emit(BrowserEvent::EntriesInserted { depth, insertions });
                    if let Some(focused) = selected {
                        self.emit(BrowserEvent::SelectionSetChanged {
                            depth,
                            positions,
                            focused,
                        });
                    }
                } else if state.apply_peek_batch(request_id, &entries) {
                    let entries = state.peek_entries();
                    drop(state);
                    self.emit(BrowserEvent::PeekEntriesReplaced { entries });
                }
            }
            DirectoryEvent::MusicMetadata {
                request_id,
                entries,
            } => {
                self.refresh_music_order(request_id, &entries);
            }
            DirectoryEvent::Notice {
                request_id,
                message,
            } => {
                let mut state = self.state.borrow_mut();
                if let Some(depth) = state.set_notice(request_id, message.clone()) {
                    drop(state);
                    self.emit(BrowserEvent::LoadNotice { depth, message });
                }
            }
            DirectoryEvent::Finished { request_id } => {
                self.refresh_music_order(request_id, &[]);
                let mut state = self.state.borrow_mut();
                if let Some(depth) = state.finish(request_id) {
                    drop(state);
                    self.emit(BrowserEvent::LoadFinished { depth });
                } else if state.finish_peek(request_id) {
                    drop(state);
                    self.emit(BrowserEvent::PeekFinished);
                }
            }
            DirectoryEvent::Failed {
                request_id,
                message,
            } => {
                let mut state = self.state.borrow_mut();
                if let Some(depth) = state.fail(request_id, message.clone()) {
                    drop(state);
                    self.emit(BrowserEvent::LoadFailed { depth, message });
                } else if state.fail_peek(request_id, message.clone()) {
                    drop(state);
                    self.emit(BrowserEvent::PeekFailed { message });
                }
            }
        }
    }

    fn emit(&self, event: BrowserEvent) {
        let observers = self.observers.borrow().clone();
        for observer in observers {
            observer(event.clone());
        }
    }

    fn new_request_id(&self) -> RequestId {
        let id = self.next_request.get();
        self.next_request.set(id.saturating_add(1));
        RequestId(id)
    }

    fn refresh_music_order(&self, request_id: RequestId, hydrated: &[FileEntry]) {
        let mut state = self.state.borrow_mut();
        if let Some(depth) = state.apply_music_metadata(request_id, hydrated) {
            let entries = state.columns[depth].entries.clone();
            let focused = state.columns[depth].selected;
            let positions = state.selected_positions(depth);
            drop(state);
            self.emit(BrowserEvent::EntriesReplaced { depth, entries });
            if let Some(focused) = focused {
                self.emit(BrowserEvent::SelectionSetChanged {
                    depth,
                    positions,
                    focused,
                });
            }
        } else if state.apply_peek_music_metadata(request_id, hydrated) {
            let entries = state.peek_entries();
            drop(state);
            self.emit(BrowserEvent::PeekEntriesReplaced { entries });
        }
    }
}

fn stub_entry_for_location(location: &Location) -> Option<FileEntry> {
    let path = location.native_path()?;
    let native_name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| location.display_name().into());
    let display_name = location.display_name();
    let kind = if path.is_dir() {
        crate::model::EntryKind::Directory
    } else {
        crate::model::EntryKind::File
    };
    Some(FileEntry(Rc::new(crate::model::FileEntryInner {
        music_tags: None,
        trash_info: None,
        location: location.clone(),
        native_name,
        display_name,
        kind,
        size: crate::model::MetadataValue::Unknown,
        modified_unix_seconds: crate::model::MetadataValue::Unknown,
    })))
}

fn deletion_parent_location(location: &Location) -> Option<Location> {
    if location
        .uri_value()
        .is_some_and(|uri| uri.starts_with("trash:"))
    {
        Some(Location::uri("trash:///"))
    } else {
        location.parent()
    }
}

fn is_archive_entry(entry: &FileEntry) -> bool {
    crate::services::classify_by_name(&entry.native_name) == crate::services::FormatFamily::Archive
}

#[cfg(test)]
mod tests;

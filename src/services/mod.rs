// SPDX-License-Identifier: GPL-3.0-or-later

mod custom_actions;
mod file_source;
pub(crate) mod folder_views;
mod formats;
pub(crate) mod lyrics;
pub(crate) mod model_preview;
pub(crate) mod music_collections;
pub(crate) mod music_library;
pub(crate) mod naming;
mod operations;
pub(crate) mod preview;
pub(crate) mod ratings;
pub(crate) mod saved_searches;
pub(crate) mod search;
pub(crate) mod table;
pub(crate) mod tags;
mod trails;
pub(crate) mod undo;
pub(crate) mod waveform;

pub(crate) use custom_actions::{
    CustomAction, actions_path, create_custom_actions_template, load_custom_actions,
};
pub use file_source::{
    DirectoryChange, DirectoryEvent, DirectoryRequest, FileSource, LoadHandle,
    LocationValidationError, RequestId,
};
pub(crate) use folder_views::FolderViewStore;
#[cfg(test)]
pub(crate) use formats::thumbnail_handler_for_name;
pub(crate) use formats::{
    FormatCapabilities, FormatFamily, PreviewHandler, TextExtractor, ThumbnailHandler,
    capabilities_by_name, classify_by_mime, classify_by_name, is_gif_image,
};
pub use operations::{
    CompressArchiveRequest, ConflictAction, ConflictReply, ConflictResolution,
    CreateDirectoryRequest, CreateFileRequest, DeleteRequest, ExtractArchiveRequest,
    OperationEvent, OperationProvider, OperationRequestId, PasteRequest, RenameRequest,
    RestoreRequest, validate_basename,
};
pub use preview::{
    PdfTextLayer, Preview, PreviewContent, PreviewEvent, PreviewProvider, PreviewRequest,
    PreviewRequestId,
};
pub(crate) use search::{
    InferredFilterChip, ScopedSearch, SearchCounts, SearchEntity, SearchEntityKey, SearchEvent,
    SearchFilterValues, SearchGroup, SearchGroups, SearchHandle, SearchItem, SearchPage,
    SearchResult, SearchResultKey, SearchScope, TextExtractionProvider, index_tree,
    search_filter_terms, search_filter_values,
};
pub use trails::{StoredTrails, TRAIL_SCHEMA_VERSION, TrailStore};

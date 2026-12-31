// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak, mpsc},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TAGGED_ITEMS: usize = 50_000;

/// Color tags matching the semantic `@matcha_tag_*` / `.tag-dot-*` CSS tokens.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TagColor {
    Sage,
    Clay,
    Sand,
    Slate,
    Rose,
    Stone,
}

impl TagColor {
    pub const ALL: [Self; 6] = [
        Self::Sage,
        Self::Clay,
        Self::Sand,
        Self::Slate,
        Self::Rose,
        Self::Stone,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Sage => "Sage",
            Self::Clay => "Clay",
            Self::Sand => "Sand",
            Self::Slate => "Slate",
            Self::Rose => "Rose",
            Self::Stone => "Stone",
        }
    }

    pub const fn css_class(self) -> &'static str {
        match self {
            Self::Sage => "tag-dot-sage",
            Self::Clay => "tag-dot-clay",
            Self::Sand => "tag-dot-sand",
            Self::Slate => "tag-dot-slate",
            Self::Rose => "tag-dot-rose",
            Self::Stone => "tag-dot-stone",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct TagsData {
    pub version: u32,
    pub tags: BTreeMap<PathBuf, Vec<TagColor>>,
}

impl Default for TagsData {
    fn default() -> Self {
        Self {
            version: 1,
            tags: BTreeMap::new(),
        }
    }
}

impl TagsData {
    pub fn relocate(&mut self, from: &Path, to: &Path) -> bool {
        if from == to {
            return false;
        }
        let mut changed = false;
        let mut updates = Vec::new();
        let mut removals = Vec::new();

        for (path, colors) in &self.tags {
            if path == from {
                removals.push(path.clone());
                updates.push((to.to_path_buf(), colors.clone()));
                changed = true;
            } else if let Ok(suffix) = path.strip_prefix(from) {
                removals.push(path.clone());
                updates.push((to.join(suffix), colors.clone()));
                changed = true;
            }
        }
        for path in removals {
            self.tags.remove(&path);
        }
        for (new_path, colors) in updates {
            if validate_path(&new_path).is_ok() {
                self.tags.insert(new_path, normalize_colors(colors));
            }
        }
        changed
    }

    fn apply(&mut self, command: Command) -> Result<bool, String> {
        match command {
            #[cfg(test)]
            Command::Toggle { path, color } => {
                validate_path(&path)?;
                let mut set: BTreeSet<TagColor> = self
                    .tags
                    .get(&path)
                    .map(|c| c.iter().copied().collect())
                    .unwrap_or_default();
                if !set.remove(&color) {
                    if self.tags.len() >= MAX_TAGGED_ITEMS && !self.tags.contains_key(&path) {
                        return Err("Tag limit reached (50,000 items)".into());
                    }
                    set.insert(color);
                }
                if set.is_empty() {
                    self.tags.remove(&path);
                } else {
                    self.tags.insert(path, set.into_iter().collect());
                }
                Ok(true)
            }
            Command::ToggleMany { paths, color } => {
                if paths.len() > MAX_TAGGED_ITEMS {
                    return Err("Too many paths in tag request".into());
                }
                for path in &paths {
                    validate_path(path)?;
                }
                let all_have = !paths.is_empty()
                    && paths
                        .iter()
                        .all(|p| self.tags.get(p).is_some_and(|c| c.contains(&color)));
                let mut changed = false;
                if all_have {
                    for path in paths {
                        if let Some(colors) = self.tags.get_mut(&path) {
                            colors.retain(|c| *c != color);
                            if colors.is_empty() {
                                self.tags.remove(&path);
                            }
                            changed = true;
                        }
                    }
                } else {
                    let new_count = paths
                        .iter()
                        .filter(|p| !self.tags.contains_key(*p))
                        .collect::<BTreeSet<_>>()
                        .len();
                    if self.tags.len() + new_count > MAX_TAGGED_ITEMS {
                        return Err("Tag limit reached (50,000 items)".into());
                    }
                    for path in paths {
                        let entry = self.tags.entry(path).or_default();
                        if !entry.contains(&color) {
                            entry.push(color);
                            entry.sort();
                            changed = true;
                        }
                    }
                }
                Ok(changed)
            }
            Command::ClearMany { paths } => {
                let mut changed = false;
                for path in paths {
                    if self.tags.remove(&path).is_some() {
                        changed = true;
                    }
                }
                Ok(changed)
            }
            Command::Relocate { from, to } => {
                validate_path(&from)?;
                validate_path(&to)?;
                Ok(self.relocate(&from, &to))
            }
            Command::Flush(_) => Ok(false),
        }
    }
}

#[derive(Clone, Debug)]
enum Command {
    #[cfg(test)]
    Toggle {
        path: PathBuf,
        color: TagColor,
    },
    ToggleMany {
        paths: Vec<PathBuf>,
        color: TagColor,
    },
    ClearMany {
        paths: Vec<PathBuf>,
    },
    Relocate {
        from: PathBuf,
        to: PathBuf,
    },
    Flush(mpsc::SyncSender<Result<(), String>>),
}

#[expect(
    dead_code,
    reason = "Snapshot exposes asynchronous store status alongside tags"
)]
#[derive(Default, Clone)]
pub(crate) struct Snapshot {
    pub revision: u64,
    pub ready: bool,
    pub error: Option<String>,
    pub data: TagsData,
}

struct Shared {
    sender: mpsc::SyncSender<Command>,
    snapshot: Arc<Mutex<Arc<Snapshot>>>,
}

#[derive(Clone)]
pub(crate) struct Store(Arc<Shared>);

impl Store {
    pub fn shared() -> Self {
        static STORE: OnceLock<Mutex<Weak<Shared>>> = OnceLock::new();
        let mut shared = STORE
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(store) = shared.upgrade() {
            return Self(store);
        }
        let store = Self::start(Some(crate::paths::tags_file()));
        *shared = Arc::downgrade(&store.0);
        store
    }

    pub fn start(path: Option<PathBuf>) -> Self {
        let (sender, receiver) = mpsc::sync_channel(32);
        let snapshot = Arc::new(Mutex::new(Arc::new(Snapshot::default())));
        let output = snapshot.clone();
        let worker = std::thread::Builder::new()
            .name("hermes-tags".into())
            .spawn(move || run(path, receiver, output));
        if let Err(error) = worker {
            *snapshot.lock().unwrap_or_else(|error| error.into_inner()) = Arc::new(Snapshot {
                ready: true,
                error: Some(error.to_string()),
                ..Default::default()
            });
        }
        Self(Arc::new(Shared { sender, snapshot }))
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.0
            .snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn get(&self, path: &Path) -> Vec<TagColor> {
        self.snapshot()
            .data
            .tags
            .get(path)
            .cloned()
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn toggle(&self, path: PathBuf, color: TagColor) -> Result<(), String> {
        validate_path(&path)?;
        self.send(Command::Toggle { path, color })
    }

    pub fn toggle_many(&self, paths: Vec<PathBuf>, color: TagColor) -> Result<(), String> {
        for path in &paths {
            validate_path(path)?;
        }
        self.send(Command::ToggleMany { paths, color })
    }

    pub fn clear_many(&self, paths: Vec<PathBuf>) -> Result<(), String> {
        self.send(Command::ClearMany { paths })
    }

    pub fn relocate(&self, from: PathBuf, to: PathBuf) -> Result<(), String> {
        if from == to {
            return Ok(());
        }
        validate_path(&from)?;
        validate_path(&to)?;
        self.send(Command::Relocate { from, to })
    }

    pub fn flush(&self, timeout: Duration) -> Result<(), String> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let deadline = Instant::now() + timeout;
        let mut command = Command::Flush(sender);
        loop {
            match self.0.sender.try_send(command) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(pending)) if Instant::now() < deadline => {
                    command = pending;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return Err("Tag flush could not be queued before shutdown".into()),
            }
        }
        receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| "Tag flush timed out".to_owned())?
    }

    fn send(&self, command: Command) -> Result<(), String> {
        self.0
            .sender
            .try_send(command)
            .map_err(|_| "Tags worker is busy or unavailable".into())
    }
}

fn normalize_colors(colors: Vec<TagColor>) -> Vec<TagColor> {
    let set: BTreeSet<TagColor> = colors.into_iter().collect();
    set.into_iter().collect()
}

fn validate_path(path: &Path) -> Result<(), String> {
    if !path.is_absolute()
        || path.as_os_str().len() > 4096
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err("Invalid file path".into());
    }
    Ok(())
}

fn validate(data: &TagsData) -> Result<(), String> {
    if data.version != 1 || data.tags.len() > MAX_TAGGED_ITEMS {
        return Err("Saved tags data exceeds limits or has unsupported version".into());
    }
    for path in data.tags.keys() {
        validate_path(path)?;
    }
    Ok(())
}

fn load(path: &Path) -> Result<TagsData, String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TagsData::default());
        }
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_BYTES => {}
        Ok(_) => return Err("Tags file is not a regular file or exceeds 16 MiB".into()),
        Err(error) => return Err(error.to_string()),
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("Tags file exceeds 16 MiB".into());
    }
    let mut data: TagsData = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    for colors in data.tags.values_mut() {
        *colors = normalize_colors(std::mem::take(colors));
    }
    data.tags.retain(|_, colors| !colors.is_empty());
    validate(&data)?;
    Ok(data)
}

fn save(path: &Path, data: &TagsData) -> Result<(), String> {
    validate(data)?;
    let parent = path
        .parent()
        .ok_or_else(|| "Tags file has no parent directory".to_owned())?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec_pretty(data).map_err(|error| error.to_string())?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("tags-v1.json"),
        std::process::id()
    ));
    let mut file = fs::File::create(&tmp).map_err(|error| error.to_string())?;
    file.write_all(&bytes).map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())?;
    drop(file);
    fs::rename(&tmp, path).map_err(|error| error.to_string())?;
    Ok(())
}

fn run(
    path: Option<PathBuf>,
    receiver: mpsc::Receiver<Command>,
    output: Arc<Mutex<Arc<Snapshot>>>,
) {
    let (mut data, mut load_error) = match path.as_deref() {
        Some(path) => match load(path) {
            Ok(data) => (data, None),
            Err(error) => (TagsData::default(), Some(error)),
        },
        None => (TagsData::default(), None),
    };
    let mut revision = 0_u64;
    let publish = |data: &TagsData, revision: u64, error: Option<String>| {
        *output.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(Snapshot {
            revision,
            ready: true,
            error,
            data: data.clone(),
        });
    };
    publish(&data, revision, load_error.clone());
    let mut dirty = false;

    while let Ok(command) = receiver.recv() {
        if let Command::Flush(reply) = command {
            let result = if dirty && load_error.is_none() {
                if let Some(path) = path.as_deref() {
                    match save(path, &data) {
                        Ok(()) => {
                            dirty = false;
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    dirty = false;
                    Ok(())
                }
            } else {
                Ok(())
            };
            let _ = reply.send(result);
            continue;
        }
        match data.apply(command) {
            Ok(true) => {
                revision = revision.saturating_add(1);
                dirty = true;
                let save_err = if load_error.is_none() {
                    if let Some(path) = path.as_deref() {
                        match save(path, &data) {
                            Ok(()) => {
                                dirty = false;
                                None
                            }
                            Err(error) => Some(error),
                        }
                    } else {
                        dirty = false;
                        None
                    }
                } else {
                    load_error.clone()
                };
                publish(&data, revision, save_err);
            }
            Ok(false) => {}
            Err(error) => {
                load_error = load_error.or(Some(error));
                publish(&data, revision, load_error.clone());
            }
        }
    }
    if dirty
        && load_error.is_none()
        && let Some(path) = path.as_deref()
    {
        let _ = save(path, &data);
    }
}

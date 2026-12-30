// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    cell::{Cell, RefCell},
    fs, io,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use gtk::{gdk, gio, glib, prelude::*};
use serde::{Deserialize, Serialize};
use sourceview5::prelude::BufferExt as _;

mod noctalia;

thread_local! {
    static SHARED_MANAGER: RefCell<std::rc::Weak<ThemeManager>> = const { RefCell::new(std::rc::Weak::new()) };
    static SOURCE_STYLE_PATH_INSTALLED: Cell<bool> = const { Cell::new(false) };
    static SOURCE_BUFFERS: RefCell<Vec<glib::WeakRef<sourceview5::Buffer>>> = const { RefCell::new(Vec::new()) };
}

const BUILTIN_THEMES: [(&str, &str); 7] = [
    (
        "azure-glow",
        include_str!("../../data/themes/azure-glow.toml"),
    ),
    ("matcha-dark", include_str!("../../data/themes/matcha-dark.toml")),
    (
        "tokyo-night",
        include_str!("../../data/themes/tokyo-night.toml"),
    ),
    (
        "catppuccin",
        include_str!("../../data/themes/catppuccin.toml"),
    ),
    (
        "everforest",
        include_str!("../../data/themes/everforest.toml"),
    ),
    (
        "rose-pine",
        include_str!("../../data/themes/rose-pine.toml"),
    ),
    (
        "omarchy-light",
        include_str!("../../data/themes/omarchy-light.toml"),
    ),
];

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ThemeTokens {
    pub name: String,
    pub background: String,
    pub surface: String,
    pub text: String,
    pub accent: String,
    #[serde(default = "default_danger")]
    pub danger: String,
    pub muted: String,
    pub highlight: String,
    pub border: String,
    pub dim_text: String,
}

#[derive(Clone, Debug)]
pub struct Theme {
    pub id: String,
    pub tokens: ThemeTokens,
    pub custom: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Preferences {
    mode: String,
    theme: String,
    #[serde(default = "default_enabled")]
    single_click_previews: bool,
    #[serde(default)]
    search_open_files_directly: bool,
    #[serde(default)]
    show_recent_files: bool,
    #[serde(default = "default_enabled")]
    show_recent_folders: bool,
    #[serde(default)]
    show_folder_tree: bool,
    #[serde(default = "default_recent_folders_limit")]
    recent_folders_limit: u32,
    #[serde(default = "default_browser_mode")]
    browser_mode: String,
    #[serde(default = "default_browser_density")]
    browser_density: String,
    #[serde(default = "default_interface_font")]
    interface_font: String,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            mode: "theme".to_owned(),
            theme: "matcha-wallpaper".to_owned(),
            single_click_previews: true,
            search_open_files_directly: false,
            show_recent_files: false,
            show_recent_folders: true,
            show_folder_tree: false,
            recent_folders_limit: default_recent_folders_limit(),
            browser_mode: default_browser_mode(),
            browser_density: default_browser_density(),
            interface_font: default_interface_font(),
        }
    }
}

fn default_enabled() -> bool {
    true
}

fn default_recent_folders_limit() -> u32 {
    4
}

fn default_browser_mode() -> String {
    // Details (the column table) is the default view.
    "explorer".to_owned()
}

fn default_browser_density() -> String {
    "compact".to_owned()
}

fn default_interface_font() -> String {
    "geist".to_owned()
}

pub struct ThemeManager {
    provider: gtk::CssProvider,
    themes: RefCell<Vec<Theme>>,
    preferences: RefCell<Preferences>,
    applied_tokens: RefCell<Option<ThemeTokens>>,
    matcha_monitor: RefCell<Option<gio::FileMonitor>>,
    pending_matcha_refresh: RefCell<Option<glib::SourceId>>,
    omarchy_available: bool,
    omarchy_monitor: RefCell<Option<gio::FileMonitor>>,
    pending_omarchy_refresh: RefCell<Option<glib::SourceId>>,
    noctalia: RefCell<noctalia::Palette>,
    noctalia_monitor: RefCell<Option<(PathBuf, gio::FileMonitor)>>,
    pending_noctalia_refresh: RefCell<Option<glib::SourceId>>,
    noctalia_poll: RefCell<Option<glib::SourceId>>,
    previewing: Cell<bool>,
}

impl ThemeManager {
    pub fn shared() -> Rc<Self> {
        SHARED_MANAGER.with(|shared| {
            if let Some(manager) = shared.borrow().upgrade() {
                return manager;
            }
            let manager = Self::load();
            shared.replace(Rc::downgrade(&manager));
            manager
        })
    }

    fn load() -> Rc<Self> {
        let mut themes = builtins();
        // Keep an explicit fixed dark option alongside the live palette.
        if let Some(mut live) = themes.iter().find(|theme| theme.id == "matcha-dark").cloned() {
            live.id = "matcha-wallpaper".into();
            live.tokens.name = "Matcha Wallpaper".into();
            themes.insert(0, live);
        }
        themes.extend(load_custom_themes());
        let omarchy_available = load_omarchy_theme().is_some();
        let mut preferences = read_preferences().unwrap_or_default();
        if !themes.iter().any(|theme| theme.id == preferences.theme) {
            preferences.theme = "matcha-dark".to_owned();
        }
        if preferences.mode == "omarchy" && !omarchy_available {
            preferences.mode = "theme".to_owned();
        } else if !settings_path().is_file() && omarchy_available {
            preferences.mode = "omarchy".to_owned();
        }

        let manager = Rc::new(Self {
            provider: gtk::CssProvider::new(),
            themes: RefCell::new(themes),
            preferences: RefCell::new(preferences),
            applied_tokens: RefCell::new(None),
            matcha_monitor: RefCell::new(None),
            pending_matcha_refresh: RefCell::new(None),
            omarchy_available,
            omarchy_monitor: RefCell::new(None),
            pending_omarchy_refresh: RefCell::new(None),
            noctalia: RefCell::new(noctalia::Palette::new(noctalia::palette_path(
                &glib::user_config_dir(),
            ))),
            noctalia_monitor: RefCell::new(None),
            pending_noctalia_refresh: RefCell::new(None),
            noctalia_poll: RefCell::new(None),
            previewing: Cell::new(false),
        });
        manager.noctalia.borrow_mut().refresh();
        manager.install_provider();
        manager.monitor_matcha();
        manager.read_matcha();
        manager.apply_selected();
        manager.monitor_omarchy();
        manager.monitor_noctalia();
        manager
    }

    pub fn themes(&self) -> Vec<Theme> {
        self.themes.borrow().clone()
    }

    pub fn is_omarchy_available(&self) -> bool {
        self.omarchy_available
    }

    pub fn follows_omarchy(&self) -> bool {
        self.preferences.borrow().mode == "omarchy"
    }

    pub fn follows_noctalia(&self) -> bool {
        self.preferences.borrow().mode == "noctalia"
    }

    pub fn is_noctalia_available(&self) -> bool {
        self.noctalia.borrow().last_valid.is_some()
    }

    pub fn selected_id(&self) -> String {
        self.preferences.borrow().theme.clone()
    }

    pub fn single_click_previews(&self) -> bool {
        self.preferences.borrow().single_click_previews
    }

    pub fn set_single_click_previews(&self, enabled: bool) {
        self.preferences.borrow_mut().single_click_previews = enabled;
        self.save_preferences();
    }

    pub fn search_open_files_directly(&self) -> bool {
        self.preferences.borrow().search_open_files_directly
    }

    pub fn set_search_open_files_directly(&self, enabled: bool) {
        self.preferences.borrow_mut().search_open_files_directly = enabled;
        self.save_preferences();
    }

    pub fn show_recent_files(&self) -> bool {
        self.preferences.borrow().show_recent_files
    }

    pub fn set_show_recent_files(&self, enabled: bool) {
        self.preferences.borrow_mut().show_recent_files = enabled;
        self.save_preferences();
    }

    pub fn show_recent_folders(&self) -> bool {
        self.preferences.borrow().show_recent_folders
    }

    pub fn set_show_recent_folders(&self, show: bool) {
        self.preferences.borrow_mut().show_recent_folders = show;
        self.save_preferences();
    }

    pub fn show_folder_tree(&self) -> bool {
        self.preferences.borrow().show_folder_tree
    }

    pub fn set_show_folder_tree(&self, show: bool) {
        self.preferences.borrow_mut().show_folder_tree = show;
        self.save_preferences();
    }

    pub fn recent_folders_limit(&self) -> u32 {
        self.preferences.borrow().recent_folders_limit
    }

    pub fn set_recent_folders_limit(&self, limit: u32) {
        self.preferences.borrow_mut().recent_folders_limit = limit;
        self.save_preferences();
    }

    pub fn interface_font(&self) -> &str {
        match self.preferences.borrow().interface_font.as_str() {
            "jetbrains" => "jetbrains",
            "maple" => "maple",
            _ => "geist",
        }
    }

    pub fn set_interface_font(&self, font: &str) {
        let font = match font {
            "jetbrains" => "jetbrains",
            "maple" => "maple",
            _ => "geist",
        };
        self.preferences.borrow_mut().interface_font = font.to_owned();
        self.apply_selected();
        self.save_preferences();
    }

    pub fn browser_mode(&self) -> super::browser_modes::BrowserMode {
        match self.preferences.borrow().browser_mode.as_str() {
            "grid" => super::browser_modes::BrowserMode::Grid,
            "explorer" => super::browser_modes::BrowserMode::Explorer,
            _ => super::browser_modes::BrowserMode::Columns,
        }
    }

    pub fn set_browser_mode(&self, mode: super::browser_modes::BrowserMode) {
        self.preferences.borrow_mut().browser_mode = match mode {
            super::browser_modes::BrowserMode::Columns => "columns",
            super::browser_modes::BrowserMode::Grid => "grid",
            super::browser_modes::BrowserMode::Explorer => "explorer",
        }
        .to_owned();
        self.save_preferences();
    }

    pub fn browser_density(&self) -> super::browser_modes::BrowserDensity {
        match self.preferences.borrow().browser_density.as_str() {
            "airy" => super::browser_modes::BrowserDensity::Airy,
            _ => super::browser_modes::BrowserDensity::Compact,
        }
    }

    pub fn set_browser_density(&self, density: super::browser_modes::BrowserDensity) {
        self.preferences.borrow_mut().browser_density = match density {
            super::browser_modes::BrowserDensity::Compact => "compact",
            super::browser_modes::BrowserDensity::Airy => "airy",
        }
        .to_owned();
        self.save_preferences();
    }

    pub fn select_theme(&self, id: &str) {
        if !self.themes.borrow().iter().any(|theme| theme.id == id) {
            return;
        }
        {
            let mut preferences = self.preferences.borrow_mut();
            preferences.mode = "theme".to_owned();
            preferences.theme = id.to_owned();
        }
        self.previewing.set(false);
        self.apply_selected();
        self.save_preferences();
    }

    pub fn set_follow_omarchy(&self, enabled: bool) {
        if enabled && !self.omarchy_available {
            return;
        }
        self.set_follow_mode("omarchy", enabled);
    }

    pub fn set_follow_noctalia(&self, enabled: bool) {
        self.set_follow_mode("noctalia", enabled);
    }

    fn set_follow_mode(&self, mode: &str, enabled: bool) {
        {
            let mut preferences = self.preferences.borrow_mut();
            if enabled {
                preferences.mode = mode.to_owned();
            } else if preferences.mode == mode {
                preferences.mode = "theme".to_owned();
            } else {
                return;
            }
        }
        self.previewing.set(false);
        self.apply_selected();
        self.save_preferences();
    }

    pub fn preview(&self, tokens: &ThemeTokens) {
        if validate_tokens(tokens).is_ok() {
            self.previewing.set(true);
            self.apply_tokens(tokens);
        }
    }

    pub fn cancel_preview(&self) {
        if self.previewing.replace(false) {
            self.apply_selected();
        }
    }

    pub fn save_custom_theme(&self, tokens: ThemeTokens) -> io::Result<String> {
        validate_tokens(&tokens)
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
        let base = slugify(&tokens.name);
        if base.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Enter a theme name",
            ));
        }
        let directory = themes_directory();
        fs::create_dir_all(&directory)?;
        let mut id = base.clone();
        let mut suffix = 2;
        while self.themes.borrow().iter().any(|theme| theme.id == id) {
            id = format!("{base}-{suffix}");
            suffix += 1;
        }
        fs::write(
            directory.join(format!("{id}.toml")),
            toml::to_string_pretty(&tokens).map_err(io::Error::other)?,
        )?;

        let mut themes = self.themes.borrow_mut();
        if let Some(theme) = themes
            .iter_mut()
            .find(|theme| theme.id == id && theme.custom)
        {
            theme.tokens = tokens;
        } else {
            themes.push(Theme {
                id: id.clone(),
                tokens,
                custom: true,
            });
        }
        drop(themes);
        self.select_theme(&id);
        Ok(id)
    }

    pub fn starter_tokens(&self) -> ThemeTokens {
        self.current_tokens().unwrap_or_else(azure_tokens)
    }

    pub fn waveform_colors(&self) -> Option<(gdk::RGBA, gdk::RGBA)> {
        let tokens = self.applied_tokens.borrow();
        let tokens = tokens.as_ref()?;
        Some((
            gdk::RGBA::parse(&tokens.accent).ok()?,
            gdk::RGBA::parse(&tokens.muted).ok()?,
        ))
    }

    fn install_provider(&self) {
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &self.provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
            );
        }
    }

    fn apply_selected(&self) {
        if self.follows_noctalia() {
            self.noctalia.borrow_mut().refresh();
        }
        if self.follows_omarchy() {
            if let Some(tokens) = load_omarchy_theme() {
                self.apply_tokens(&tokens);
            }
            return;
        }
        if let Some(tokens) = self.current_tokens() {
            self.apply_tokens(&tokens);
        }
    }

    pub(crate) fn current_tokens(&self) -> Option<ThemeTokens> {
        if self.follows_noctalia()
            && let Some(tokens) = self.noctalia.borrow().last_valid.clone()
        {
            return Some(tokens);
        }
        let id = self.preferences.borrow().theme.clone();
        self.themes
            .borrow()
            .iter()
            .find(|theme| theme.id == id)
            .map(|theme| theme.tokens.clone())
    }

    fn apply_tokens(&self, tokens: &ThemeTokens) {
        let mut css = tokens_css(tokens, self.interface_font());
        if !self.follows_noctalia() && !self.follows_omarchy()
            && matches!(self.selected_id().as_str(), "matcha-dark" | "matcha-wallpaper")
        {
            css.push_str(include_str!("../matcha-tokens.css"));
            css.push_str(include_str!("../matcha-files.css"));
        }
        self.provider.load_from_string(&css);
        self.applied_tokens.replace(Some(tokens.clone()));
        let light_accent = blend(&tokens.accent, "#eef2f8", 0.34);
        crate::assets::set_primary_icon_color(&light_accent);
        crate::assets::set_text_icon_color(&tokens.text);
        crate::assets::set_danger_icon_color(&tokens.danger);
        install_source_style_scheme(tokens);
    }

    fn save_preferences(&self) {
        let path = settings_path();
        let result = (|| -> io::Result<()> {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let value =
                toml::to_string_pretty(&*self.preferences.borrow()).map_err(io::Error::other)?;
            fs::write(path, value)
        })();
        if let Err(error) = result {
            tracing::warn!(%error, "unable to save theme preference");
        }
    }

    fn read_matcha(&self) -> bool {
        let path = glib::user_config_dir().join("matcha/generated/hermes.toml");
        let Ok(source) = fs::read_to_string(path) else { return false };
        let Some(tokens) = parse_matcha(&source) else { return false };
        let mut themes = self.themes.borrow_mut();
        let Some(live) = themes.iter_mut().find(|t| t.id == "matcha-wallpaper") else {
            return false;
        };
        if live.tokens == tokens { return false; }
        live.tokens = tokens;
        true
    }

    // Watch the directory so template replacements by atomic rename work.
    // If generation has never run, watch the nearest existing ancestor.
    fn monitor_matcha(self: &Rc<Self>) {
        let path = glib::user_config_dir().join("matcha/generated/hermes.toml");
        let Some(parent) = path.ancestors().skip(1).find(|p| p.is_dir()) else { return };
        let Ok(monitor) = gio::File::for_path(parent)
            .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        else { return };
        let weak = Rc::downgrade(self);
        monitor.connect_changed(move |_, file, other, _| {
            let relevant = |f: &gio::File| f.path().is_some_and(|p| path.starts_with(p));
            if !relevant(file) && !other.is_some_and(relevant) { return; }
            let Some(manager) = weak.upgrade() else { return };
            if let Some(old) = manager.pending_matcha_refresh.borrow_mut().take() { old.remove(); }
            let weak = weak.clone();
            let refresh = glib::timeout_add_local_once(Duration::from_millis(80), move || {
                let Some(manager) = weak.upgrade() else { return };
                manager.pending_matcha_refresh.borrow_mut().take();
                manager.monitor_matcha();
                if manager.read_matcha() && !manager.previewing.get()
                    && manager.preferences.borrow().mode == "theme"
                    && manager.selected_id() == "matcha-wallpaper"
                {
                    manager.apply_selected();
                }
            });
            manager.pending_matcha_refresh.replace(Some(refresh));
        });
        self.matcha_monitor.replace(Some(monitor));
    }

    fn monitor_omarchy(self: &Rc<Self>) {
        if !self.omarchy_available {
            return;
        }
        let file = gio::File::for_path(omarchy_state_dir());
        let Ok(monitor) =
            file.monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
        else {
            return;
        };
        let weak = Rc::downgrade(self);
        monitor.connect_changed(move |_, file, other_file, _| {
            if !is_omarchy_theme_event(file)
                && !other_file
                    .as_ref()
                    .is_some_and(|file| is_omarchy_theme_event(file))
            {
                return;
            }
            let Some(manager) = weak.upgrade() else {
                return;
            };
            if let Some(pending) = manager.pending_omarchy_refresh.borrow_mut().take() {
                pending.remove();
            }
            let weak = weak.clone();
            let refresh = glib::timeout_add_local_once(Duration::from_millis(75), move || {
                let Some(manager) = weak.upgrade() else {
                    return;
                };
                manager.pending_omarchy_refresh.borrow_mut().take();
                if manager.follows_omarchy() && !manager.previewing.get() {
                    manager.apply_selected();
                }
            });
            manager.pending_omarchy_refresh.replace(Some(refresh));
        });
        self.omarchy_monitor.replace(Some(monitor));
    }

    fn monitor_noctalia(self: &Rc<Self>) {
        self.ensure_noctalia_monitor();
        let weak = Rc::downgrade(self);
        let poll = glib::timeout_add_local(Duration::from_secs(2), move || {
            let Some(manager) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            manager.ensure_noctalia_monitor();
            if manager.pending_noctalia_refresh.borrow().is_none() {
                manager.refresh_noctalia();
            }
            glib::ControlFlow::Continue
        });
        self.noctalia_poll.replace(Some(poll));
    }

    fn ensure_noctalia_monitor(self: &Rc<Self>) {
        let Some(directory) = noctalia::watch_directory(&self.noctalia.borrow().path) else {
            return;
        };
        if self
            .noctalia_monitor
            .borrow()
            .as_ref()
            .is_some_and(|(path, monitor)| *path == directory && !monitor.is_cancelled())
        {
            return;
        }
        if let Some((_, monitor)) = self.noctalia_monitor.borrow_mut().take() {
            monitor.cancel();
        }
        let Ok(monitor) = gio::File::for_path(&directory)
            .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        else {
            return;
        };
        let weak = Rc::downgrade(self);
        monitor.connect_changed(move |_, file, other, _| {
            let Some(manager) = weak.upgrade() else {
                return;
            };
            let path = manager.noctalia.borrow().path.clone();
            if !file
                .path()
                .is_some_and(|changed| noctalia::relevant_event(&path, &changed))
                && !other
                    .and_then(gio::File::path)
                    .is_some_and(|changed| noctalia::relevant_event(&path, &changed))
            {
                return;
            }
            if file
                .path()
                .is_some_and(|changed| changed != path && noctalia::relevant_event(&path, &changed))
                && let Some((_, monitor)) = manager.noctalia_monitor.borrow_mut().take()
            {
                monitor.cancel();
            }
            if let Some(pending) = manager.pending_noctalia_refresh.borrow_mut().take() {
                pending.remove();
            }
            let weak = weak.clone();
            let refresh = glib::timeout_add_local_once(Duration::from_millis(150), move || {
                let Some(manager) = weak.upgrade() else {
                    return;
                };
                manager.pending_noctalia_refresh.borrow_mut().take();
                manager.ensure_noctalia_monitor();
                manager.refresh_noctalia();
            });
            manager.pending_noctalia_refresh.replace(Some(refresh));
        });
        self.noctalia_monitor.replace(Some((directory, monitor)));
    }

    fn refresh_noctalia(&self) {
        let changed = self.noctalia.borrow_mut().refresh();
        if changed && self.follows_noctalia() && !self.previewing.get() {
            self.apply_selected();
        }
    }
}

impl Drop for ThemeManager {
    fn drop(&mut self) {
        for source in [
            &self.pending_omarchy_refresh,
            &self.pending_noctalia_refresh,
            &self.noctalia_poll,
        ] {
            if let Some(source) = source.borrow_mut().take() {
                source.remove();
            }
        }
        if let Some((_, monitor)) = self.noctalia_monitor.borrow_mut().take() {
            monitor.cancel();
        }
        if let Some(monitor) = self.omarchy_monitor.borrow_mut().take() {
            monitor.cancel();
        }
    }
}

fn is_omarchy_theme_event(file: &gio::File) -> bool {
    file.path()
        .as_deref()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "theme" || name == "theme.name")
}

fn builtins() -> Vec<Theme> {
    BUILTIN_THEMES
        .iter()
        .filter_map(|(id, source)| {
            toml::from_str(source).ok().map(|tokens| Theme {
                id: (*id).to_owned(),
                tokens,
                custom: false,
            })
        })
        .collect()
}

fn azure_tokens() -> ThemeTokens {
    toml::from_str(BUILTIN_THEMES[0].1).unwrap_or_else(|_| ThemeTokens {
        name: "Azure Glow".to_owned(),
        background: "#0c1a2b".to_owned(),
        surface: "#122438".to_owned(),
        text: "#c9deed".to_owned(),
        accent: "#4fd6ff".to_owned(),
        danger: default_danger(),
        muted: "#1e3a52".to_owned(),
        highlight: "#244d68".to_owned(),
        border: "#315b75".to_owned(),
        dim_text: "#6f8da3".to_owned(),
    })
}

fn load_custom_themes() -> Vec<Theme> {
    let Ok(entries) = fs::read_dir(themes_directory()) else {
        return Vec::new();
    };
    let mut themes: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "toml")
        })
        .filter_map(|entry| {
            let id = entry.path().file_stem()?.to_string_lossy().into_owned();
            let source = fs::read_to_string(entry.path()).ok()?;
            let tokens: ThemeTokens = toml::from_str(&source).ok()?;
            validate_tokens(&tokens).ok()?;
            Some(Theme {
                id,
                tokens,
                custom: true,
            })
        })
        .collect();
    themes.sort_by(|left, right| left.tokens.name.cmp(&right.tokens.name));
    themes
}

fn read_preferences() -> Option<Preferences> {
    toml::from_str(&fs::read_to_string(settings_path()).ok()?).ok()
}

fn load_omarchy_theme() -> Option<ThemeTokens> {
    let state = omarchy_state_dir();
    let name = fs::read_to_string(state.join("theme.name")).ok()?;
    let colors = fs::read_to_string(state.join("theme/colors.toml")).ok()?;
    tokens_from_quattro(name.trim(), &colors)
}

fn tokens_from_quattro(name: &str, source: &str) -> Option<ThemeTokens> {
    let values: toml::Value = toml::from_str(source).ok()?;
    let get = |key: &str| {
        values
            .get(key)
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    };
    let source_background = get("background")?;
    let text = get("foreground")?;
    let accent = get("accent")?;
    let selection = get("selection").unwrap_or_else(|| accent.clone());
    let shadow = get("color8").unwrap_or_else(|| source_background.clone());
    Some(ThemeTokens {
        name: title_case_slug(name),
        background: blend(&source_background, &shadow, 0.35),
        surface: blend(&source_background, &shadow, 0.65),
        muted: blend(&shadow, &text, 0.10),
        highlight: blend(&shadow, &selection, 0.10),
        border: blend(&shadow, &text, 0.36),
        dim_text: blend(&source_background, &text, 0.62),
        text,
        accent,
        danger: get("color1").unwrap_or_else(default_danger),
    })
}

fn default_danger() -> String {
    "#e5484d".to_owned()
}

fn parse_matcha(source: &str) -> Option<ThemeTokens> {
    let mut tokens: ThemeTokens = toml::from_str(source).ok()?;
    validate_tokens(&tokens).ok()?;
    tokens.name = "Matcha Wallpaper".into();
    Some(tokens)
}

fn validate_tokens(tokens: &ThemeTokens) -> Result<(), &'static str> {
    if tokens.name.trim().is_empty() {
        return Err("Enter a theme name");
    }
    for color in [
        &tokens.background,
        &tokens.surface,
        &tokens.text,
        &tokens.accent,
        &tokens.danger,
        &tokens.muted,
        &tokens.highlight,
        &tokens.border,
        &tokens.dim_text,
    ] {
        if gdk::RGBA::parse(color).is_err() {
            return Err("Every color must be a valid CSS color");
        }
    }
    Ok(())
}

fn source_style_scheme() -> Option<sourceview5::StyleScheme> {
    sourceview5::StyleSchemeManager::default().scheme("strata-current")
}

pub(super) fn register_source_buffer(buffer: &sourceview5::Buffer) {
    buffer.set_style_scheme(source_style_scheme().as_ref());
    SOURCE_BUFFERS.with(|buffers| {
        let mut buffers = buffers.borrow_mut();
        buffers.retain(|buffer| buffer.upgrade().is_some());
        let weak = glib::WeakRef::new();
        weak.set(Some(buffer));
        buffers.push(weak);
    });
}

fn install_source_style_scheme(tokens: &ThemeTokens) {
    let directory = glib::user_cache_dir().join("strata").join("source-styles");
    if let Err(error) = fs::create_dir_all(&directory).and_then(|()| {
        fs::write(
            directory.join("strata-current.xml"),
            source_style_scheme_xml(tokens),
        )
    }) {
        tracing::warn!(%error, "unable to write preview syntax style");
        return;
    }

    let manager = sourceview5::StyleSchemeManager::default();
    SOURCE_STYLE_PATH_INSTALLED.with(|installed| {
        if !installed.replace(true) {
            manager.append_search_path(&directory.to_string_lossy());
        }
    });
    manager.force_rescan();
    let scheme = manager.scheme("strata-current");
    SOURCE_BUFFERS.with(|buffers| {
        buffers.borrow_mut().retain(|buffer| {
            let Some(buffer) = buffer.upgrade() else {
                return false;
            };
            buffer.set_style_scheme(scheme.as_ref());
            true
        });
    });
}

fn source_style_scheme_xml(tokens: &ThemeTokens) -> String {
    let string = blend(&tokens.accent, &tokens.text, 0.48);
    let constant = blend(&tokens.accent, &tokens.text, 0.18);
    let type_color = blend(&tokens.accent, &tokens.text, 0.24);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<style-scheme id="strata-current" _name="Strata Current Theme" version="1.0">
  <color name="background" value="{}"/>
  <color name="surface" value="{}"/>
  <color name="text" value="{}"/>
  <color name="accent" value="{}"/>
  <color name="selection" value="{}"/>
  <color name="dim" value="{}"/>
  <color name="string" value="{}"/>
  <color name="constant" value="{}"/>
  <color name="type" value="{}"/>
  <style name="text" foreground="text" background="surface"/>
  <style name="selection" foreground="background" background="accent"/>
  <style name="cursor" foreground="accent"/>
  <style name="current-line" background="background"/>
  <style name="line-numbers" foreground="dim" background="background"/>
  <style name="def:comment" foreground="dim" italic="true"/>
  <style name="def:shebang" foreground="dim" bold="true"/>
  <style name="def:string" foreground="string"/>
  <style name="def:constant" foreground="constant"/>
  <style name="def:special-char" foreground="constant"/>
  <style name="def:identifier" foreground="text"/>
  <style name="def:statement" foreground="accent" bold="true"/>
  <style name="def:type" foreground="type" bold="true"/>
  <style name="def:preprocessor" foreground="type"/>
  <style name="def:heading" foreground="accent" bold="true"/>
  <style name="def:link-destination" foreground="string" underline="single"/>
  <style name="def:error" foreground="background" background="accent" bold="true"/>
</style-scheme>
"#,
        tokens.background,
        tokens.surface,
        tokens.text,
        tokens.accent,
        tokens.highlight,
        tokens.dim_text,
        string,
        constant,
        type_color,
    )
}

fn tokens_css(tokens: &ThemeTokens, interface_font: &str) -> String {
    let mono_family = if interface_font == "jetbrains" {
        r#""JetBrains Mono", "JetBrainsMono Nerd Font", monospace"#
    } else {
        r#""Geist Mono", "JetBrains Mono", monospace"#
    };
    let ui_family = r#""Geist", "Inter", "Noto Sans", sans-serif"#;
    format!(
        "@define-color theme_bg {};\n@define-color theme_surface {};\n@define-color theme_text {};\n@define-color theme_accent {};\n@define-color theme_danger {};\n@define-color theme_muted {};\n@define-color theme_highlight {};\n@define-color theme_border {};\n@define-color theme_dim_text {};\nwindow {{ font-family: {}; }}\n.preview-text, .preview-text text, .monospace, .search-filter-shortcut, .grid-thumbnail-value {{ font-family: {}; }}\n",
        tokens.background,
        tokens.surface,
        tokens.text,
        tokens.accent,
        tokens.danger,
        tokens.muted,
        tokens.highlight,
        tokens.border,
        tokens.dim_text,
        ui_family,
        mono_family,
    )
}

fn blend(left: &str, right: &str, amount: f64) -> String {
    let parse = |value: &str| u32::from_str_radix(value.trim_start_matches('#'), 16).ok();
    let (Some(left), Some(right)) = (parse(left), parse(right)) else {
        return right.to_owned();
    };
    let channel = |shift| {
        let a = f64::from((left >> shift) & 0xff_u32);
        let b = f64::from((right >> shift) & 0xff_u32);
        (a + (b - a) * amount).round() as u32
    };
    format!("#{:02x}{:02x}{:02x}", channel(16), channel(8), channel(0))
}

fn slugify(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .chars()
        .fold(String::new(), |mut slug, character| {
            if character.is_ascii_alphanumeric() {
                slug.push(character);
            } else if !slug.is_empty() && !slug.ends_with('-') {
                slug.push('-');
            }
            slug
        })
        .trim_end_matches('-')
        .to_owned()
}

fn title_case_slug(slug: &str) -> String {
    slug.split('-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn config_directory() -> PathBuf {
    gtk::glib::user_config_dir().join("strata")
}
fn settings_path() -> PathBuf {
    config_directory().join("settings.toml")
}
fn themes_directory() -> PathBuf {
    config_directory().join("themes")
}
fn omarchy_state_dir() -> PathBuf {
    gtk::glib::home_dir().join(".local/state/omarchy/current")
}

#[cfg(test)]
mod tests;

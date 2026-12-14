//! Project file explorer for the Build sidebar.
//!
//! The browser keeps a bounded tree snapshot plus the expanded folders, and
//! flattens them into a list. Scanning and opening files never happen in
//! `render`: the scan runs on the service lane, and a confirmed row only emits
//! the chosen path for the workspace to resolve.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use astrolith_git::GitStatus;
use astrolith_workspace::files::{ProjectFile, absolute_path, scan_project_files};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, IndexPath, Sizable, StyledExt,
    input::{Input, InputEvent, InputState},
    list::{List, ListDelegate, ListEvent, ListItem, ListState},
    menu::{ContextMenuExt, PopupMenu, PopupMenuItem},
    spinner::Spinner,
};
use gpui_kit::{
    Context, Entity, EventEmitter, IntoElement, KeyDownEvent, Render, ScrollStrategy, SharedString,
    Subscription, Task, TestSupportExt, WeakEntity, Window, div, prelude::*, rems,
};

use crate::runtime;

/// Actions emitted by the project file explorer for the workspace to handle.
pub(crate) enum FileBrowserEvent {
    Open(PathBuf),
    NewFile { parent_dir: PathBuf },
    NewFolder { parent_dir: PathBuf },
    Rename { path: PathBuf, is_dir: bool },
    Trash { path: PathBuf, is_dir: bool },
    CopyRelativePath(PathBuf),
    CopyAbsolutePath(PathBuf),
    RevealInFileManager(PathBuf),
}

impl EventEmitter<FileBrowserEvent> for FileBrowser {}

/// One visible row: a file, or a directory the writer can expand.
struct FileRow {
    id: SharedString,
    label: SharedString,
    parent_label: Option<SharedString>,
    relative: PathBuf,
    path: PathBuf,
    depth: usize,
    directory: bool,
    has_children: bool,
    expanded: bool,
    status: Option<String>,
}

struct FileList {
    owner: WeakEntity<FileBrowser>,
    rows: Vec<FileRow>,
    selected: Option<IndexPath>,
    active: Option<PathBuf>,
}

impl FileList {
    fn new(owner: WeakEntity<FileBrowser>) -> Self {
        Self {
            owner,
            rows: Vec::new(),
            selected: None,
            active: None,
        }
    }

    fn replace(&mut self, rows: Vec<FileRow>, selected: Option<usize>) {
        self.rows = rows;
        self.selected = selected.map(IndexPath::new);
    }
}

fn emit_browser_event(
    owner: &WeakEntity<FileBrowser>,
    event: impl Fn() -> FileBrowserEvent + 'static,
) -> impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static {
    let owner = owner.clone();
    move |_, _, cx| {
        let _ = owner.update(cx, |_, cx| cx.emit(event()));
    }
}

impl ListDelegate for FileList {
    type Item = ListItem;

    fn items_count(&self, _: usize, _: &gpui_kit::App) -> usize {
        self.rows.len()
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let row = self.rows.get(ix.row)?;
        let active = self.active.as_ref() == Some(&row.path);
        let icon = if row.directory {
            if row.expanded {
                IconName::FolderOpen
            } else {
                IconName::Folder
            }
        } else {
            file_icon(row.label.as_ref())
        };
        let owner = self.owner.clone();
        let relative = row.relative.clone();
        let abs_path = row.path.clone();
        let is_dir = row.directory;
        let parent_dir = if is_dir {
            relative.clone()
        } else {
            relative.parent().map(Path::to_path_buf).unwrap_or_default()
        };

        let context_menu = move |menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
            let new_file_parent = parent_dir.clone();
            let new_folder_parent = parent_dir.clone();
            let rename_path = relative.clone();
            let trash_path = relative.clone();
            let copy_rel_path = relative.clone();
            let copy_abs_path = abs_path.clone();
            let reveal_path = abs_path.clone();
            menu.item(
                PopupMenuItem::new(tr!("browser.explorer.new_file_menu")).on_click(
                    emit_browser_event(&owner, move || FileBrowserEvent::NewFile {
                        parent_dir: new_file_parent.clone(),
                    }),
                ),
            )
            .item(
                PopupMenuItem::new(tr!("browser.explorer.new_folder_menu")).on_click(
                    emit_browser_event(&owner, move || FileBrowserEvent::NewFolder {
                        parent_dir: new_folder_parent.clone(),
                    }),
                ),
            )
            .separator()
            .item(
                PopupMenuItem::new(tr!("browser.explorer.rename_menu")).on_click(
                    emit_browser_event(&owner, move || FileBrowserEvent::Rename {
                        path: rename_path.clone(),
                        is_dir,
                    }),
                ),
            )
            .item(
                PopupMenuItem::new(tr!("browser.explorer.trash_menu")).on_click(
                    emit_browser_event(&owner, move || FileBrowserEvent::Trash {
                        path: trash_path.clone(),
                        is_dir,
                    }),
                ),
            )
            .separator()
            .item(
                PopupMenuItem::new(tr!("browser.library.copy_relative_path")).on_click(
                    emit_browser_event(&owner, move || {
                        FileBrowserEvent::CopyRelativePath(copy_rel_path.clone())
                    }),
                ),
            )
            .item(
                PopupMenuItem::new(tr!("browser.library.copy_absolute_path")).on_click(
                    emit_browser_event(&owner, move || {
                        FileBrowserEvent::CopyAbsolutePath(copy_abs_path.clone())
                    }),
                ),
            )
            .item(
                PopupMenuItem::new(tr!("browser.explorer.reveal_in_file_manager")).on_click(
                    emit_browser_event(&owner, move || {
                        FileBrowserEvent::RevealInFileManager(reveal_path.clone())
                    }),
                ),
            )
        };

        let status_color = |status: &str| match status {
            "!" => cx.theme().danger,
            "M" | "R" => cx.theme().warning,
            "A" | "?" => cx.theme().success,
            "D" => cx.theme().danger,
            _ => cx.theme().muted_foreground,
        };

        let row_content = div()
            .h_flex()
            .items_center()
            .gap_1p5()
            .min_w_0()
            .w_full()
            .pl(rems(0.75 + row.depth as f32 * 0.75))
            .when(row.parent_label.is_none(), |container| {
                container.child(
                    div()
                        .w_3p5()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(row.has_children, |slot| {
                            slot.child(
                                Icon::new(if row.expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .xsmall()
                                .text_color(cx.theme().muted_foreground),
                            )
                        }),
                )
            })
            .child(
                Icon::new(icon)
                    .xsmall()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_flex()
                    .items_baseline()
                    .gap_1p5()
                    .child(
                        div()
                            .flex_shrink_0()
                            .max_w_full()
                            .truncate()
                            .text_sm()
                            .child(row.label.clone()),
                    )
                    .when_some(row.parent_label.clone(), |name_row, parent| {
                        name_row.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(parent),
                        )
                    }),
            )
            .when_some(row.status.clone(), |row, status| {
                let color = status_color(&status);
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_color(color)
                        .child(status),
                )
            });

        Some(
            ListItem::new(row.id.clone())
                .selected(active)
                .min_h(rems(1.6))
                .px_1()
                .py_0p5()
                .accessibility_label(row.id.clone())
                .child(
                    div()
                        .w_full()
                        .h_flex()
                        .items_center()
                        .context_menu(context_menu)
                        .child(row_content),
                ),
        )
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix;
    }
}

fn file_icon(name: &str) -> IconName {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with(".env")
        || lower.starts_with("astro.config.")
        || lower.starts_with("vite.config.")
        || lower.starts_with("tailwind.config.")
        || lower.starts_with("eslint.config.")
        || lower.starts_with("prettier")
        || matches!(
            lower.as_str(),
            "tsconfig.json"
                | "jsconfig.json"
                | "package.json"
                | ".gitignore"
                | ".npmrc"
                | "mise.toml"
        )
    {
        return IconName::FileCog;
    }
    if lower.ends_with(".lock")
        || matches!(
            lower.as_str(),
            "package-lock.json"
                | "pnpm-lock.yaml"
                | "yarn.lock"
                | "bun.lockb"
                | "bun.lock"
                | "cargo.lock"
        )
    {
        return IconName::FileLock;
    }
    match lower.rsplit_once('.').map(|(_, extension)| extension) {
        Some(
            "astro" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" | "rs" | "html"
            | "htm" | "css" | "scss" | "sass" | "less" | "svelte" | "vue" | "py" | "go" | "rb"
            | "php" | "sql" | "graphql" | "gql" | "xml",
        ) => IconName::FileCode,
        Some("md" | "mdx" | "txt" | "rst" | "adoc") => IconName::FileText,
        Some("json" | "jsonc" | "json5" | "yaml" | "yml" | "toml") => IconName::FileBraces,
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "svg" | "ico" | "bmp") => {
            IconName::FileImage
        }
        Some("sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" | "cmd") => IconName::FileTerminal,
        Some("csv" | "tsv") => IconName::FileSpreadsheet,
        Some("zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar") => IconName::FileArchive,
        Some("woff" | "woff2" | "ttf" | "otf" | "eot") => IconName::FileType,
        _ => IconName::File,
    }
}

pub(crate) struct FileBrowser {
    root: Option<PathBuf>,
    report: Vec<ProjectFile>,
    /// Folder ids the writer expanded, preserved across rescans and filtering.
    expanded: HashSet<SharedString>,
    list: Entity<ListState<FileList>>,
    filter: Entity<InputState>,
    filter_query: String,
    pending_clear_filter: bool,
    pending_scroll_id: Option<SharedString>,
    active: Option<PathBuf>,
    loading: bool,
    error: Option<String>,
    git_status: HashMap<PathBuf, String>,
    truncated: bool,
    /// Newest scan request; older results are discarded.
    request: u64,
    task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl FileBrowser {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let owner = cx.weak_entity();
        let list = cx.new(|cx| ListState::new(FileList::new(owner), window, cx));
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr!("browser.explorer.filter_placeholder"))
        });
        let list_subscription = cx.subscribe(&list, |this, _, event: &ListEvent, cx| {
            if let ListEvent::Confirm(ix) = event {
                this.confirm(ix.row, cx);
            }
        });
        let filter_subscription = cx.subscribe(&filter, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let query = input.read(cx).value().to_string();
                if this.filter_query != query {
                    this.filter_query = query;
                    this.publish_rows(cx);
                    cx.notify();
                }
            }
        });
        Self {
            root: None,
            report: Vec::new(),
            expanded: HashSet::new(),
            list,
            filter,
            filter_query: String::new(),
            pending_clear_filter: false,
            pending_scroll_id: None,
            active: None,
            loading: false,
            error: None,
            git_status: HashMap::new(),
            truncated: false,
            request: 0,
            task: None,
            _subscriptions: vec![list_subscription, filter_subscription],
        }
    }

    /// Point the explorer at a project root and rescan when it changes.
    ///
    /// `refresh` also rescans an unchanged root, so entering Build after files
    /// changed elsewhere shows the current project.
    pub(crate) fn sync_root(
        &mut self,
        root: Option<PathBuf>,
        refresh: bool,
        cx: &mut Context<Self>,
    ) {
        if self.root != root {
            self.root = root;
            self.expanded.clear();
            self.filter_query.clear();
            self.pending_clear_filter = true;
            self.pending_scroll_id = None;
            self.active = None;
            self.git_status.clear();
            self.refresh(cx);
            return;
        }
        if refresh && self.root.is_some() {
            self.refresh(cx);
        }
    }

    /// Start one bounded scan; a newer request supersedes this one.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.root.clone() else {
            self.request = self.request.wrapping_add(1);
            self.loading = false;
            self.error = None;
            self.truncated = false;
            self.report.clear();
            self.publish_rows(cx);
            cx.notify();
            return;
        };
        self.request = self.request.wrapping_add(1);
        let request = self.request;
        self.loading = true;
        self.error = None;
        let work = runtime::blocking(cx, move || scan_project_files(&root));
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = work
                .await
                .and_then(|result| result.map_err(|error| error.to_string()));
            let _ = this.update(cx, |this, cx| this.publish(request, result, cx));
        }));
        cx.notify();
    }

    fn publish(
        &mut self,
        request: u64,
        result: Result<astrolith_workspace::files::ProjectFileTree, String>,
        cx: &mut Context<Self>,
    ) {
        if request != self.request {
            return;
        }
        self.loading = false;
        self.task = None;
        match result {
            Ok(tree) => {
                self.error = None;
                self.truncated = tree.truncated;
                self.report = tree.entries;
            }
            Err(error) => {
                self.error = Some(error);
                self.truncated = false;
                self.report.clear();
            }
        }
        self.publish_rows(cx);
        cx.notify();
    }

    /// Highlight the file the workspace has open.
    pub(crate) fn set_active(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.active == path {
            return;
        }
        self.active = path;
        let active = self.active.clone();
        self.list.update(cx, |list, cx| {
            list.delegate_mut().active = active;
            cx.notify();
        });
        cx.notify();
    }

    /// Expand every ancestor of `path` (absolute or project-relative) and scroll
    /// the explorer list to it.
    pub(crate) fn reveal_path(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(relative_id) = self.normalize_relative_id(path) else {
            return;
        };
        if !self.filter_query.is_empty() {
            self.filter_query.clear();
            self.pending_clear_filter = true;
        }
        let segments: Vec<&str> = relative_id.split('/').filter(|s| !s.is_empty()).collect();
        let mut prefix = String::new();
        for (idx, segment) in segments.iter().enumerate() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(segment);
            let is_last = idx + 1 == segments.len();
            if !is_last || is_directory_in_tree(&self.report, &prefix) {
                self.expanded.insert(SharedString::from(prefix.clone()));
            }
        }
        self.pending_scroll_id = Some(SharedString::from(relative_id));
        self.publish_rows(cx);
        cx.notify();
    }

    /// Expand a newly created folder and its ancestors so it is visible after rescan.
    pub(crate) fn expand_folder(&mut self, relative: &Path, cx: &mut Context<Self>) {
        let Some(relative_id) = self.normalize_relative_id(relative) else {
            return;
        };
        let mut prefix = String::new();
        for segment in relative_id.split('/').filter(|s| !s.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(segment);
            self.expanded.insert(SharedString::from(prefix.clone()));
        }
        self.publish_rows(cx);
        cx.notify();
    }

    /// Collapse every expanded folder in the explorer tree.
    pub(crate) fn collapse_all(&mut self, cx: &mut Context<Self>) {
        if self.expanded.is_empty() {
            return;
        }
        self.expanded.clear();
        self.publish_rows(cx);
        cx.notify();
    }

    fn normalize_relative_id(&self, path: &Path) -> Option<String> {
        let rel = if let Some(root) = &self.root {
            path.strip_prefix(root).unwrap_or(path)
        } else {
            path
        };
        let segments: Vec<String> = rel
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(segment) => {
                    Some(segment.to_string_lossy().into_owned())
                }
                _ => None,
            })
            .collect();
        (!segments.is_empty()).then(|| segments.join("/"))
    }

    /// Mark changed files and their ancestor directories from one Git snapshot.
    pub(crate) fn set_git_status(&mut self, status: Option<GitStatus>, cx: &mut Context<Self>) {
        self.git_status.clear();
        if let Some(status) = status {
            let Some(root) = &self.root else { return };
            for changed in status.paths {
                let path = status.repository_root.join(changed.path);
                let Ok(path) = path.strip_prefix(root) else {
                    continue;
                };
                let absolute = root.join(path);
                let code = if changed.conflicted {
                    "!".to_owned()
                } else if changed.untracked {
                    "?".to_owned()
                } else if changed.index_status != ' ' {
                    changed.index_status.to_string()
                } else {
                    changed.worktree_status.to_string()
                };
                self.git_status.insert(absolute.clone(), code);
                let mut parent = absolute.parent();
                while let Some(directory) = parent {
                    if !directory.starts_with(root) {
                        break;
                    }
                    self.git_status
                        .entry(directory.to_path_buf())
                        .or_insert_with(|| "•".into());
                    if directory == root {
                        break;
                    }
                    parent = directory.parent();
                }
            }
        }
        self.publish_rows(cx);
        cx.notify();
    }

    /// Confirm one row: expand a directory, or open a file.
    fn confirm(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some((id, path, directory, has_children)) =
            self.list.read(cx).delegate().rows.get(index).map(|row| {
                (
                    row.id.clone(),
                    row.path.clone(),
                    row.directory,
                    row.has_children,
                )
            })
        else {
            return;
        };
        if directory {
            if !has_children {
                return;
            }
            if !self.expanded.remove(&id) {
                self.expanded.insert(id);
            }
            self.publish_rows(cx);
            return;
        }
        cx.emit(FileBrowserEvent::Open(path));
    }

    /// Handle Left/Right arrow keys for keyboard expand/collapse in the tree.
    fn on_tree_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.filter_query.trim().is_empty() {
            return;
        }
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return;
        }
        let key = event.keystroke.key.as_str();
        if key != "left" && key != "right" {
            return;
        }
        let selected = self
            .list
            .read(cx)
            .selected_index()
            .or_else(|| self.list.read(cx).delegate().selected);
        let Some(ix) = selected else {
            return;
        };
        let Some((id, relative, directory, has_children, expanded, row_count)) = ({
            let list = self.list.read(cx);
            let rows = &list.delegate().rows;
            rows.get(ix.row).map(|row| {
                (
                    row.id.clone(),
                    row.relative.clone(),
                    row.directory,
                    row.has_children,
                    row.expanded,
                    rows.len(),
                )
            })
        }) else {
            return;
        };

        if key == "right" {
            if directory && has_children {
                if !expanded {
                    self.expanded.insert(id);
                    self.publish_rows(cx);
                    cx.stop_propagation();
                } else if ix.row + 1 < row_count {
                    let next = IndexPath::new(ix.row + 1);
                    self.list.update(cx, |list, cx| {
                        list.set_selected_index(Some(next), window, cx);
                        list.scroll_to_item(next, ScrollStrategy::Nearest, window, cx);
                    });
                    cx.stop_propagation();
                }
            }
            return;
        }

        // key == "left"
        if directory && expanded {
            self.expanded.remove(&id);
            self.publish_rows(cx);
            cx.stop_propagation();
        } else if let Some(parent) = relative.parent()
            && !parent.as_os_str().is_empty()
        {
            let parent_id = parent
                .components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("/");
            let parent_index = self
                .list
                .read(cx)
                .delegate()
                .rows
                .iter()
                .position(|row| row.id.as_ref() == parent_id);
            if let Some(parent_row) = parent_index {
                let target = IndexPath::new(parent_row);
                self.list.update(cx, |list, cx| {
                    list.set_selected_index(Some(target), window, cx);
                    list.scroll_to_item(target, ScrollStrategy::Nearest, window, cx);
                });
                cx.stop_propagation();
            }
        }
    }

    fn flush_pending_ui(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_clear_filter {
            self.pending_clear_filter = false;
            self.filter.update(cx, |input, cx| {
                if !input.value().is_empty() {
                    input.set_value("", window, cx);
                }
            });
        }
        if let Some(target_id) = self.pending_scroll_id.take() {
            let index = self
                .list
                .read(cx)
                .delegate()
                .rows
                .iter()
                .position(|row| row.id == target_id);
            if let Some(index) = index {
                let ix = IndexPath::new(index);
                self.list.update(cx, |list, cx| {
                    list.set_selected_index(Some(ix), window, cx);
                    list.scroll_to_item(ix, ScrollStrategy::Center, window, cx);
                });
            }
        }
    }

    /// Rebuild the visible rows after a scan, filter edit, or expansion change.
    fn publish_rows(&mut self, cx: &mut Context<Self>) {
        let selected = self
            .list
            .read(cx)
            .delegate()
            .selected
            .and_then(|ix| self.list.read(cx).delegate().rows.get(ix.row))
            .map(|row| row.id.clone());
        let Some(root) = self.root.clone() else {
            self.list
                .update(cx, |list, _| list.delegate_mut().replace(Vec::new(), None));
            return;
        };
        let query = self.filter_query.trim();
        let rows = if query.is_empty() {
            visible_rows(&self.report, &root, &self.expanded, &self.git_status)
        } else {
            filtered_rows(&self.report, &root, query, &self.git_status)
        };
        let selected = self
            .pending_scroll_id
            .as_ref()
            .and_then(|id| rows.iter().position(|row| &row.id == id))
            .or_else(|| selected.and_then(|id| rows.iter().position(|row| row.id == id)));
        let active = self.active.clone();
        self.list.update(cx, |list, cx| {
            let delegate = list.delegate_mut();
            delegate.active = active;
            delegate.replace(rows, selected);
            cx.notify();
        });
    }

    #[cfg(test)]
    pub(crate) fn is_scanning(&self) -> bool {
        self.loading
    }

    #[cfg(test)]
    pub(crate) fn visible_ids(&self, cx: &gpui_kit::App) -> Vec<String> {
        self.list
            .read(cx)
            .delegate()
            .rows
            .iter()
            .map(|row| row.id.to_string())
            .collect()
    }

    /// Select a row and focus the list, as arrow-key navigation would.
    #[cfg(test)]
    pub(crate) fn select_row(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let index = self
            .list
            .read(cx)
            .delegate()
            .rows
            .iter()
            .position(|row| row.id.as_ref() == id);
        let Some(index) = index else {
            return;
        };
        self.list.update(cx, |list, cx| {
            list.set_selected_index(Some(IndexPath::new(index)), window, cx);
            list.focus(window, cx);
        });
    }
}

fn is_directory_in_tree(entries: &[ProjectFile], relative: &str) -> bool {
    for entry in entries {
        if entry.relative == relative {
            return entry.directory;
        }
        if entry.directory && is_directory_in_tree(&entry.children, relative) {
            return true;
        }
    }
    false
}

fn visible_rows(
    entries: &[ProjectFile],
    root: &Path,
    expanded: &HashSet<SharedString>,
    git_status: &HashMap<PathBuf, String>,
) -> Vec<FileRow> {
    let mut rows = Vec::new();
    push_rows(entries, root, expanded, git_status, 0, &mut rows);
    rows
}

fn push_rows(
    entries: &[ProjectFile],
    root: &Path,
    expanded: &HashSet<SharedString>,
    git_status: &HashMap<PathBuf, String>,
    depth: usize,
    rows: &mut Vec<FileRow>,
) {
    for entry in entries {
        let id: SharedString = entry.relative.clone().into();
        let open = entry.directory && expanded.contains(&id);
        let abs = absolute_path(root, entry);
        rows.push(FileRow {
            id: id.clone(),
            label: entry.name.clone().into(),
            parent_label: None,
            relative: PathBuf::from(&entry.relative),
            path: abs.clone(),
            depth,
            directory: entry.directory,
            has_children: !entry.children.is_empty(),
            expanded: open,
            status: git_status.get(&abs).cloned(),
        });
        if open {
            push_rows(&entry.children, root, expanded, git_status, depth + 1, rows);
        }
    }
}

fn filtered_rows(
    entries: &[ProjectFile],
    root: &Path,
    query: &str,
    git_status: &HashMap<PathBuf, String>,
) -> Vec<FileRow> {
    let needle = query.to_ascii_lowercase();
    let mut rows = Vec::new();
    push_filtered_rows(entries, root, &needle, git_status, &mut rows);
    rows
}

fn push_filtered_rows(
    entries: &[ProjectFile],
    root: &Path,
    needle: &str,
    git_status: &HashMap<PathBuf, String>,
    rows: &mut Vec<FileRow>,
) {
    for entry in entries {
        if entry.directory {
            push_filtered_rows(&entry.children, root, needle, git_status, rows);
            continue;
        }
        if entry.relative.to_ascii_lowercase().contains(needle) {
            let abs = absolute_path(root, entry);
            let parent_label = entry
                .relative
                .rsplit_once('/')
                .map(|(parent, _)| SharedString::from(parent.to_owned()));
            rows.push(FileRow {
                id: entry.relative.clone().into(),
                label: entry.name.clone().into(),
                parent_label,
                relative: PathBuf::from(&entry.relative),
                path: abs.clone(),
                depth: 0,
                directory: false,
                has_children: false,
                expanded: false,
                status: git_status.get(&abs).cloned(),
            });
        }
    }
}

impl Render for FileBrowser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.flush_pending_ui(window, cx);

        let has_project = self.root.is_some();
        let has_active = self.active.is_some();
        let has_expanded = !self.expanded.is_empty();

        let mut trailing: Vec<gpui_kit::AnyElement> = Vec::new();
        if self.loading {
            trailing.push(Spinner::new().xsmall().into_any_element());
        }
        trailing.push(
            crate::ui::icon_button(
                "file-browser-new-file",
                IconName::FilePlus,
                tr!("browser.explorer.new_file"),
            )
            .disabled(!has_project)
            .on_click(cx.listener(|_, _, _, cx| {
                cx.emit(FileBrowserEvent::NewFile {
                    parent_dir: PathBuf::new(),
                });
            }))
            .into_any_element(),
        );
        trailing.push(
            crate::ui::icon_button(
                "file-browser-new-folder",
                IconName::FolderPlus,
                tr!("browser.explorer.new_folder"),
            )
            .disabled(!has_project)
            .on_click(cx.listener(|_, _, _, cx| {
                cx.emit(FileBrowserEvent::NewFolder {
                    parent_dir: PathBuf::new(),
                });
            }))
            .into_any_element(),
        );
        trailing.push(
            crate::ui::icon_button(
                "file-browser-reveal-active",
                IconName::LocateFixed,
                tr!("browser.explorer.reveal_active"),
            )
            .disabled(!has_active)
            .on_click(cx.listener(|this, _, window, cx| {
                if let Some(active) = this.active.clone() {
                    this.reveal_path(&active, cx);
                    this.flush_pending_ui(window, cx);
                }
            }))
            .into_any_element(),
        );
        trailing.push(
            crate::ui::icon_button(
                "file-browser-collapse-all",
                IconName::ListCollapse,
                tr!("browser.explorer.collapse_all"),
            )
            .disabled(!has_expanded)
            .on_click(cx.listener(|this, _, _, cx| this.collapse_all(cx)))
            .into_any_element(),
        );
        trailing.push(
            crate::ui::icon_button(
                "file-browser-refresh",
                IconName::RefreshCw,
                tr!("browser.explorer.refresh"),
            )
            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
            .into_any_element(),
        );
        let header = crate::ui::panel_header(tr!("browser.explorer.title"), None, trailing, cx);

        let filter_active = !self.filter_query.trim().is_empty();
        let no_filtered_matches =
            filter_active && self.list.read(cx).delegate().rows.is_empty() && !self.loading;

        let body = if let Some(error) = self.error.clone() {
            crate::ui::empty_state(
                "file-browser-error",
                IconName::TriangleAlert,
                tr!("browser.explorer.error_title"),
                error,
                None,
                cx,
            )
            .into_any_element()
        } else if self.report.is_empty() && !self.loading {
            crate::ui::empty_state(
                "file-browser-empty",
                IconName::Folder,
                tr!("browser.explorer.empty_title"),
                tr!("browser.explorer.empty_body"),
                None,
                cx,
            )
            .into_any_element()
        } else if no_filtered_matches {
            crate::ui::empty_state(
                "file-browser-filter-empty",
                IconName::Search,
                tr!("browser.explorer.filtered_empty_title"),
                tr!("browser.explorer.filtered_empty_body"),
                None,
                cx,
            )
            .into_any_element()
        } else {
            div()
                .id("file-browser-tree")
                .test_support()
                .flex_1()
                .min_h_0()
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    this.on_tree_key_down(event, window, cx)
                }))
                .child(List::new(&self.list))
                .into_any_element()
        };

        div()
            .id("file-browser")
            .test_support()
            .v_flex()
            .size_full()
            .min_h_0()
            .child(header)
            .when(has_project, |browser| {
                browser.child(
                    div()
                        .flex_shrink_0()
                        .px_3()
                        .py_1p5()
                        .border_b_1()
                        .border_color(cx.theme().window_border)
                        .child(
                            Input::new(&self.filter)
                                .small()
                                .cleanable(true)
                                .aria_label(tr!("browser.explorer.filter_placeholder")),
                        ),
                )
            })
            .child(body)
            .when(self.truncated, |browser| {
                browser.child(
                    div()
                        .flex_shrink_0()
                        .px_2()
                        .py_1()
                        .child(crate::ui::inline_notice(
                            "file-browser-truncated",
                            crate::ui::NoticeTone::Warning,
                            tr!("browser.explorer.truncated"),
                        )),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;

    fn sample_tree() -> Vec<ProjectFile> {
        vec![
            ProjectFile {
                name: "src".into(),
                relative: "src".into(),
                directory: true,
                children: vec![
                    ProjectFile {
                        name: "pages".into(),
                        relative: "src/pages".into(),
                        directory: true,
                        children: vec![ProjectFile {
                            name: "about.astro".into(),
                            relative: "src/pages/about.astro".into(),
                            directory: false,
                            children: Vec::new(),
                        }],
                    },
                    ProjectFile {
                        name: "components".into(),
                        relative: "src/components".into(),
                        directory: true,
                        children: vec![ProjectFile {
                            name: "Card.astro".into(),
                            relative: "src/components/Card.astro".into(),
                            directory: false,
                            children: Vec::new(),
                        }],
                    },
                ],
            },
            ProjectFile {
                name: "package.json".into(),
                relative: "package.json".into(),
                directory: false,
                children: Vec::new(),
            },
        ]
    }

    #[gpui_kit::test]
    async fn inline_filter_matches_relative_paths_and_restores_expanded_state(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::component::init);
        let (browser, _) = cx.add_window_view(|window, cx| {
            let mut browser = FileBrowser::new(window, cx);
            browser.root = Some(PathBuf::from("/project"));
            browser.report = sample_tree();
            browser.expanded.insert("src".into());
            browser.publish_rows(cx);
            browser
        });

        let initial = browser.read_with(cx, |b, cx| b.visible_ids(cx));
        assert_eq!(
            initial,
            vec!["src", "src/pages", "src/components", "package.json"]
        );

        // Filtering matches case-insensitively across project-relative paths.
        browser.update(cx, |b, cx| {
            b.filter_query = "CARD".into();
            b.publish_rows(cx);
        });
        let filtered = browser.read_with(cx, |b, cx| b.visible_ids(cx));
        assert_eq!(filtered, vec!["src/components/Card.astro"]);

        // Clearing the filter restores the user's preserved expanded tree state.
        browser.update(cx, |b, cx| {
            b.filter_query.clear();
            b.publish_rows(cx);
        });
        let restored = browser.read_with(cx, |b, cx| b.visible_ids(cx));
        assert_eq!(restored, initial);
    }

    #[gpui_kit::test]
    async fn reveal_path_expands_ancestors_and_collapse_all_resets_tree(cx: &mut TestAppContext) {
        cx.update(gpui_kit::component::init);
        let (browser, _) = cx.add_window_view(|window, cx| {
            let mut browser = FileBrowser::new(window, cx);
            browser.root = Some(PathBuf::from("/project"));
            browser.report = sample_tree();
            browser.publish_rows(cx);
            browser
        });

        assert_eq!(
            browser.read_with(cx, |b, cx| b.visible_ids(cx)),
            vec!["src", "package.json"]
        );

        // Revealing a deeply nested absolute path expands every ancestor folder.
        browser.update(cx, |b, cx| {
            b.reveal_path(Path::new("/project/src/pages/about.astro"), cx);
        });
        let revealed = browser.read_with(cx, |b, cx| b.visible_ids(cx));
        assert!(
            revealed.contains(&"src/pages/about.astro".to_owned()),
            "{revealed:?}"
        );
        let selected_id = browser.read_with(cx, |b, cx| {
            let list = b.list.read(cx);
            list.delegate()
                .selected
                .and_then(|ix| list.delegate().rows.get(ix.row))
                .map(|row| row.id.to_string())
        });
        assert_eq!(selected_id.as_deref(), Some("src/pages/about.astro"));

        // Collapsing all clears every expanded folder and restores top-level rows.
        browser.update(cx, |b, cx| b.collapse_all(cx));
        assert_eq!(
            browser.read_with(cx, |b, cx| b.visible_ids(cx)),
            vec!["src", "package.json"]
        );
    }

    #[test]
    fn file_icon_maps_common_astro_and_web_extensions() {
        assert_eq!(file_icon("index.astro"), IconName::FileCode);
        assert_eq!(file_icon("Button.tsx"), IconName::FileCode);
        assert_eq!(file_icon("post.mdx"), IconName::FileText);
        assert_eq!(file_icon("data.json"), IconName::FileBraces);
        assert_eq!(file_icon("hero.webp"), IconName::FileImage);
        assert_eq!(file_icon("astro.config.mjs"), IconName::FileCog);
        assert_eq!(file_icon("package-lock.json"), IconName::FileLock);
        assert_eq!(file_icon("deploy.sh"), IconName::FileTerminal);
        assert_eq!(file_icon("README"), IconName::File);
    }
}

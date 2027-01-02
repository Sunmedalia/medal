//! Collapsible sidebar workspace file manager view (`SidebarFileManager`).
//!
//! Renders a lazy-loaded, virtualized workspace file tree aligned with Medal Desktop's calm
//! macOS design system: unified filter input, workspace toolbar (New File, New Folder, Toggle
//! Hidden Files, Refresh), Git status indicators, inline create/rename editors, hover actions
//! (reference in chat, rename, delete, folder create), and zero UI-thread disk I/O.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Div, Entity, EventEmitter, FontWeight,
    Hsla, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    UniformListScrollHandle, Window, div, px, uniform_list,
};

use crate::runtime::file_manager::{
    FileTreeEntry, create_directory_blocking, create_file_blocking, list_directory_blocking,
    normalize_posix_relative, rename_entry_blocking,
};
use crate::runtime::protocol::GitFileChangeKind;
use crate::runtime::workspace_index::WorkspaceIndexHandle;
use crate::state::SessionViewModel;
use crate::state::app_state::AppState;
use crate::state::types::TabId;
use crate::theme::MedalTheme;
use crate::ui::inspector::changes_tab::split_display_path;
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::{ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, chrome};
use crate::ui::titlebar::{format_workspace_badge_name, truncate_label};

/// Fixed row height (logical pixels) shared by every virtualized row in the file tree.
const FILE_ROW_HEIGHT: f32 = 28.0;
/// Horizontal indentation step (logical pixels) per directory nesting level.
const TREE_INDENT_STEP: f32 = 12.0;
/// Maximum visual indentation depth so deeply nested filenames stay legible in a `248px` sidebar.
const MAX_VISUAL_DEPTH: usize = 8;
/// Maximum number of fuzzy search matches rendered while filtering files.
const MAX_FILTER_MATCHES: usize = 100;

/// Events emitted by [`SidebarFileManager`] for [`super::sidebar::SidebarView`] and the root shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarFileManagerEvent {
    /// Open a workspace file in the right workbench File Preview tab.
    OpenFile(PathBuf),
    /// Insert an `@relative/path` mention (or attach an image file) into the chat composer.
    ReferencePathInChat {
        /// Absolute filesystem path.
        path: PathBuf,
        /// Workspace-relative POSIX display path.
        relative_path: String,
        /// Whether this entry is a directory.
        is_dir: bool,
    },
    /// Request destructive confirmation modal prior to permanently deleting a workspace path.
    RequestDeletePath {
        /// Absolute filesystem path to delete.
        path: PathBuf,
        /// Workspace-relative POSIX display path shown in the confirmation prompt.
        relative_path: String,
        /// Whether this entry is a directory.
        is_dir: bool,
    },
    /// Open the native workspace folder picker when no workspace is open.
    OpenWorkspaceFolder,
    /// Notify the shell that a new file or folder was created on disk.
    PathCreated {
        /// Absolute path of the newly created file or folder.
        path: PathBuf,
        /// Whether a directory was created.
        is_dir: bool,
    },
    /// Notify the shell that an existing file or folder was renamed on disk.
    PathRenamed {
        /// Previous absolute path.
        old_path: PathBuf,
        /// New absolute path.
        new_path: PathBuf,
        /// Whether the renamed entry is a directory.
        is_dir: bool,
    },
    /// Reveal the path in the operating system's native file manager.
    RevealInFileManager(PathBuf),
}

/// Active inline creation or rename action rendered directly inside the file tree.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InlineFileAction {
    CreateFile {
        parent_dir: PathBuf,
        depth: usize,
    },
    CreateFolder {
        parent_dir: PathBuf,
        depth: usize,
    },
    Rename {
        path: PathBuf,
        original_name: String,
        is_dir: bool,
        depth: usize,
    },
}

struct InlineFileInput {
    action: InlineFileAction,
    editor: Entity<TextEditor>,
    _subscription: Subscription,
}

/// Flattened visible row rendered lazily inside the file manager's [`gpui::uniform_list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileTreeFlatRow {
    /// Normal workspace file or directory entry at `depth`.
    Entry {
        /// Entry metadata.
        entry: FileTreeEntry,
        /// Zero-based directory nesting depth under workspace root.
        depth: usize,
        /// Whether this directory is currently expanded.
        is_expanded: bool,
        /// Whether this directory's children are currently loading asynchronously.
        is_loading: bool,
    },
    /// Inline input row creating a new file or folder inside `parent_dir`.
    InlineCreate {
        /// Target parent directory.
        parent_dir: PathBuf,
        /// Zero-based nesting depth for visual indentation.
        depth: usize,
        /// `true` when creating a folder, `false` when creating a file.
        is_dir: bool,
    },
    /// Calm muted placeholder inside an expanded directory with zero visible children.
    EmptyDir {
        /// Zero-based nesting depth.
        depth: usize,
    },
    /// Flat fuzzy search match rendered while the filter query is non-empty.
    SearchMatch {
        /// Workspace-relative POSIX display path.
        relative_path: String,
        /// Absolute path on disk.
        absolute_path: PathBuf,
        /// Whether this match is a directory.
        is_dir: bool,
    },
}

/// Choose a crisp Lucide icon for a file based on its extension or basename.
pub fn icon_for_file_path(path: &Path) -> IconName {
    if is_image_extension(path) {
        return IconName::Image;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some(
            "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "pyi" | "go" | "c" | "h"
            | "cc" | "cpp" | "cxx" | "hpp" | "m" | "mm" | "swift" | "java" | "kt" | "kts" | "rb"
            | "cs" | "php" | "lua" | "zig" | "sh" | "bash" | "zsh" | "fish" | "sql" | "html"
            | "htm" | "css" | "scss" | "sass" | "less" | "json" | "jsonc" | "jsonl" | "toml"
            | "yaml" | "yml" | "xml" | "proto" | "graphql" | "gql" | "vue" | "svelte" | "nix",
        ) => IconName::FileCode,
        Some("md" | "markdown" | "txt" | "rst" | "adoc" | "csv" | "tsv" | "log" | "env") => {
            IconName::FileText
        }
        _ => {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_ascii_lowercase);
            match name.as_deref() {
                Some(
                    "cargo.toml" | "cargo.lock" | "makefile" | "dockerfile" | "justfile"
                    | ".gitignore" | ".ignore",
                ) => IconName::FileCode,
                Some("readme" | "license" | "changelog" | "authors" | "notice") => {
                    IconName::FileText
                }
                _ => IconName::File,
            }
        }
    }
}

/// Return `true` when `path` carries a standard raster image extension.
pub fn is_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp"
            )
        })
}

/// Map a [`GitFileChangeKind`] to its compact single-character indicator and semantic theme tint.
fn git_badge_for_kind(kind: GitFileChangeKind, theme: &MedalTheme) -> (&'static str, Hsla) {
    match kind {
        GitFileChangeKind::Modified => ("M", theme.warning),
        GitFileChangeKind::Added => ("A", theme.success),
        GitFileChangeKind::Untracked => ("U", theme.success),
        GitFileChangeKind::Deleted => ("D", theme.danger),
        GitFileChangeKind::Renamed => ("R", theme.info),
        GitFileChangeKind::Copied => ("C", theme.info),
        GitFileChangeKind::Unmerged => ("!", theme.danger),
    }
}

/// Pure deterministic tree flattener used by [`SidebarFileManager`] and unit tests.
pub(crate) fn flatten_file_tree<S1, S2, S3>(
    workspace_root: &Path,
    loaded_dirs: &HashMap<PathBuf, Vec<FileTreeEntry>, S1>,
    expanded_dirs: &HashSet<PathBuf, S2>,
    loading_dirs: &HashSet<PathBuf, S3>,
    inline_create: Option<(&Path, bool)>,
) -> Vec<FileTreeFlatRow>
where
    S1: std::hash::BuildHasher,
    S2: std::hash::BuildHasher,
    S3: std::hash::BuildHasher,
{
    fn walk<S1, S2, S3>(
        dir: &Path,
        depth: usize,
        loaded_dirs: &HashMap<PathBuf, Vec<FileTreeEntry>, S1>,
        expanded_dirs: &HashSet<PathBuf, S2>,
        loading_dirs: &HashSet<PathBuf, S3>,
        inline_create: Option<(&Path, bool)>,
        out: &mut Vec<FileTreeFlatRow>,
    ) where
        S1: std::hash::BuildHasher,
        S2: std::hash::BuildHasher,
        S3: std::hash::BuildHasher,
    {
        let mut injected_create = false;
        if let Some((target_parent, is_dir)) = inline_create
            && target_parent == dir
        {
            out.push(FileTreeFlatRow::InlineCreate {
                parent_dir: target_parent.to_path_buf(),
                depth,
                is_dir,
            });
            injected_create = true;
        }

        let Some(entries) = loaded_dirs.get(dir) else {
            return;
        };

        if entries.is_empty() && depth > 0 && !injected_create && !loading_dirs.contains(dir) {
            out.push(FileTreeFlatRow::EmptyDir { depth });
            return;
        }

        for entry in entries {
            let is_expanded = entry.is_dir && expanded_dirs.contains(&entry.path);
            let is_loading = entry.is_dir && loading_dirs.contains(&entry.path);
            out.push(FileTreeFlatRow::Entry {
                entry: entry.clone(),
                depth,
                is_expanded,
                is_loading,
            });
            if is_expanded {
                walk(
                    &entry.path,
                    depth.saturating_add(1),
                    loaded_dirs,
                    expanded_dirs,
                    loading_dirs,
                    inline_create,
                    out,
                );
            }
        }
    }

    let mut rows = Vec::new();
    walk(
        workspace_root,
        0,
        loaded_dirs,
        expanded_dirs,
        loading_dirs,
        inline_create,
        &mut rows,
    );
    rows
}

/// Workspace file manager view hosted inside the left sidebar's `Files` mode.
pub struct SidebarFileManager {
    app_state: Entity<AppState>,
    workspace_index: Option<WorkspaceIndexHandle>,
    workspace_root: Option<PathBuf>,
    filter_editor: Entity<TextEditor>,
    filter_query: String,
    show_hidden: bool,
    loaded_dirs: HashMap<PathBuf, Vec<FileTreeEntry>>,
    expanded_dirs: HashSet<PathBuf>,
    loading_dirs: HashSet<PathBuf>,
    selected_path: Option<PathBuf>,
    inline_input: Option<InlineFileInput>,
    error_message: Option<String>,
    git_status_by_rel: HashMap<String, GitFileChangeKind>,
    dirty_dir_prefixes: HashSet<String>,
    observed_session_tab: Option<TabId>,
    observed_git_rev: u64,
    load_gen: u64,
    cached_rows: Vec<FileTreeFlatRow>,
    rows_dirty: bool,
    list_scroll_handle: UniformListScrollHandle,
    _app_subscription: Subscription,
    session_subscription: Option<Subscription>,
    _filter_subscription: Subscription,
}

impl fmt::Debug for SidebarFileManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SidebarFileManager")
            .field("workspace_root", &self.workspace_root)
            .field("show_hidden", &self.show_hidden)
            .field("loaded_dirs", &self.loaded_dirs.len())
            .field("expanded_dirs", &self.expanded_dirs.len())
            .field("selected_path", &self.selected_path)
            .field("cached_rows", &self.cached_rows.len())
            .finish_non_exhaustive()
    }
}

impl EventEmitter<SidebarFileManagerEvent> for SidebarFileManager {}

impl SidebarFileManager {
    /// Construct a new [`SidebarFileManager`] bound to `app_state`.
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let filter_editor =
            cx.new(|cx| TextEditor::single_line("Filter files...", cx).with_borderless(true));

        let filter_subscription = cx.subscribe(
            &filter_editor,
            |this, editor, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Change(query) => {
                    if this.filter_query != *query {
                        this.filter_query.clone_from(query);
                        this.rows_dirty = true;
                        cx.notify();
                    }
                }
                TextEditorEvent::Cancel => {
                    if !editor.read(cx).text().is_empty() {
                        editor.update(cx, TextEditor::clear);
                    }
                }
                TextEditorEvent::Focus | TextEditorEvent::Blur => cx.notify(),
                TextEditorEvent::Submit
                | TextEditorEvent::PasteImage(_)
                | TextEditorEvent::CursorMoved { .. } => {}
            },
        );

        let app_subscription = cx.observe(&app_state, |this, _state, cx| {
            let ws_changed = this.sync_workspace_from_app_state(cx);
            let session_changed = this.sync_active_session_observer(cx);
            if ws_changed || session_changed {
                cx.notify();
            }
        });

        let mut view = Self {
            app_state,
            workspace_index: None,
            workspace_root: None,
            filter_editor,
            filter_query: String::new(),
            show_hidden: false,
            loaded_dirs: HashMap::new(),
            expanded_dirs: HashSet::new(),
            loading_dirs: HashSet::new(),
            selected_path: None,
            inline_input: None,
            error_message: None,
            git_status_by_rel: HashMap::new(),
            dirty_dir_prefixes: HashSet::new(),
            observed_session_tab: None,
            observed_git_rev: 0,
            load_gen: 0,
            cached_rows: Vec::new(),
            rows_dirty: true,
            list_scroll_handle: UniformListScrollHandle::new(),
            _app_subscription: app_subscription,
            session_subscription: None,
            _filter_subscription: filter_subscription,
        };

        let _ = view.sync_workspace_from_app_state(cx);
        let _ = view.sync_active_session_observer(cx);
        view
    }

    /// Attach or replace the active workspace's fuzzy [`WorkspaceIndexHandle`].
    pub fn set_workspace_index(
        &mut self,
        index: Option<WorkspaceIndexHandle>,
        cx: &mut Context<Self>,
    ) {
        self.workspace_index = index;
        if !self.filter_query.trim().is_empty() {
            self.rows_dirty = true;
            cx.notify();
        }
    }

    /// Borrow the embedded file-filter [`TextEditor`] entity.
    pub const fn filter_editor(&self) -> &Entity<TextEditor> {
        &self.filter_editor
    }

    /// Focus the embedded file-filter search input.
    pub fn focus_filter(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_editor.update(cx, |ed, cx| ed.focus(window, cx));
    }

    /// Clear the active file filter query.
    pub fn clear_filter(&mut self, cx: &mut Context<Self>) {
        self.filter_editor.update(cx, TextEditor::clear);
        if !self.filter_query.is_empty() {
            self.filter_query.clear();
            self.rows_dirty = true;
            cx.notify();
        }
    }

    /// Whether any editor inside the file manager has active IME composition.
    pub fn has_composing_editor(&self, cx: &App) -> bool {
        self.filter_editor.read(cx).is_composing()
            || self
                .inline_input
                .as_ref()
                .is_some_and(|input| input.editor.read(cx).is_composing())
    }

    /// Whether any editor inside the file manager currently holds window focus.
    pub fn has_focused_editor(&self, window: &Window, cx: &App) -> bool {
        self.filter_editor.read(cx).is_focused(window)
            || self
                .inline_input
                .as_ref()
                .is_some_and(|input| input.editor.read(cx).is_focused(window))
    }

    /// Currently selected absolute path in the tree, if any.
    pub fn selected_path(&self) -> Option<&Path> {
        self.selected_path.as_deref()
    }

    /// Whether hidden dotfiles are currently shown in the tree.
    pub const fn show_hidden(&self) -> bool {
        self.show_hidden
    }

    /// Refresh the workspace root and all currently expanded directories off the UI thread.
    pub fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace_root.clone() else {
            return;
        };
        if !root.is_dir() {
            return;
        }
        self.error_message = None;
        self.load_gen = self.load_gen.wrapping_add(1);
        let load_gen = self.load_gen;

        let mut targets = Vec::with_capacity(self.expanded_dirs.len() + 1);
        targets.push(root.clone());
        for dir in &self.expanded_dirs {
            if dir.starts_with(&root) && dir != &root {
                targets.push(dir.clone());
            }
        }
        for dir in targets {
            self.spawn_load_directory(root.clone(), dir, load_gen, cx);
        }
    }

    /// Toggle visibility of dot-prefixed hidden files and reload loaded folders.
    pub fn toggle_hidden(&mut self, cx: &mut Context<Self>) {
        self.show_hidden = !self.show_hidden;
        self.loaded_dirs.clear();
        self.loading_dirs.clear();
        self.rows_dirty = true;
        self.refresh_tree(cx);
        cx.notify();
    }

    /// Start inline creation of a new file (`is_dir: false`) or folder (`is_dir: true`).
    pub fn begin_create(
        &mut self,
        parent_dir: Option<PathBuf>,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.workspace_root.clone() else {
            return;
        };
        if !root.is_dir() {
            return;
        }

        // Clear filter so the inline creation row appears cleanly in tree context.
        if !self.filter_query.is_empty() {
            self.clear_filter(cx);
        }

        let target_parent = parent_dir
            .filter(|p| p.starts_with(&root))
            .unwrap_or_else(|| self.resolve_default_create_parent(&root));

        if target_parent != root {
            self.expand_ancestors(&root, &target_parent, cx);
        }

        let depth = target_parent
            .strip_prefix(&root)
            .map_or(0, |rel| rel.components().count());

        let placeholder = if is_dir {
            "folder-name"
        } else {
            "file.rs or dir/file.rs"
        };
        let editor = cx.new(|cx| TextEditor::single_line(placeholder, cx).with_borderless(true));
        let subscription =
            cx.subscribe(
                &editor,
                |this, editor, event: &TextEditorEvent, cx| match event {
                    TextEditorEvent::Submit => this.commit_inline_input(cx),
                    TextEditorEvent::Cancel => this.cancel_inline_input(cx),
                    TextEditorEvent::Blur => {
                        if editor.read(cx).text().trim().is_empty() {
                            this.cancel_inline_input(cx);
                        }
                    }
                    TextEditorEvent::Change(_)
                    | TextEditorEvent::PasteImage(_)
                    | TextEditorEvent::Focus
                    | TextEditorEvent::CursorMoved { .. } => {}
                },
            );
        editor.update(cx, |ed, cx| ed.focus(window, cx));

        let action = if is_dir {
            InlineFileAction::CreateFolder {
                parent_dir: target_parent,
                depth,
            }
        } else {
            InlineFileAction::CreateFile {
                parent_dir: target_parent,
                depth,
            }
        };
        self.error_message = None;
        self.inline_input = Some(InlineFileInput {
            action,
            editor,
            _subscription: subscription,
        });
        self.rows_dirty = true;
        cx.notify();
    }

    /// Enter inline rename mode for `path` directly on its tree row.
    pub fn begin_rename(
        &mut self,
        path: PathBuf,
        current_name: &str,
        is_dir: bool,
        depth: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let original = current_name.to_owned();
        let original_for_blur = original.clone();
        let editor = cx.new(|cx| {
            let mut ed = TextEditor::single_line("New name...", cx).with_borderless(true);
            ed.set_text(original.clone(), cx);
            ed
        });
        let subscription = cx.subscribe(
            &editor,
            move |this, editor, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Submit => this.commit_inline_input(cx),
                TextEditorEvent::Cancel => this.cancel_inline_input(cx),
                TextEditorEvent::Blur => {
                    let trimmed = editor.read(cx).text().trim().to_owned();
                    if trimmed.is_empty() || trimmed == original_for_blur {
                        this.cancel_inline_input(cx);
                    } else {
                        this.commit_inline_input(cx);
                    }
                }
                TextEditorEvent::Change(_)
                | TextEditorEvent::PasteImage(_)
                | TextEditorEvent::Focus
                | TextEditorEvent::CursorMoved { .. } => {}
            },
        );
        editor.update(cx, |ed, cx| ed.focus(window, cx));

        self.error_message = None;
        self.inline_input = Some(InlineFileInput {
            action: InlineFileAction::Rename {
                path,
                original_name: original,
                is_dir,
                depth,
            },
            editor,
            _subscription: subscription,
        });
        self.rows_dirty = true;
        cx.notify();
    }

    /// Commit the active inline create or rename input asynchronously off the UI thread.
    #[allow(clippy::too_many_lines)]
    pub fn commit_inline_input(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.inline_input.take() else {
            return;
        };
        let Some(root) = self.workspace_root.clone() else {
            return;
        };
        let raw_value = input.editor.read(cx).text().trim().to_owned();
        self.rows_dirty = true;

        if raw_value.is_empty() {
            cx.notify();
            return;
        }

        match input.action {
            InlineFileAction::CreateFile { parent_dir, .. } => {
                let root_for_bg = root.clone();
                let parent_for_bg = parent_dir.clone();
                let task = cx.background_executor().spawn(async move {
                    create_file_blocking(&root_for_bg, &parent_for_bg, &raw_value)
                });
                cx.spawn(async move |weak, cx| {
                    let result = task.await;
                    let _ = weak.update(cx, |this, cx| match result {
                        Ok(created_path) => {
                            this.error_message = None;
                            this.selected_path = Some(created_path.clone());
                            if let Some(parent) = created_path.parent() {
                                this.expand_ancestors(&root, parent, cx);
                            }
                            this.refresh_tree(cx);
                            cx.emit(SidebarFileManagerEvent::PathCreated {
                                path: created_path,
                                is_dir: false,
                            });
                            cx.notify();
                        }
                        Err(err) => {
                            this.error_message = Some(err);
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
            InlineFileAction::CreateFolder { parent_dir, .. } => {
                let root_for_bg = root.clone();
                let parent_for_bg = parent_dir.clone();
                let task = cx.background_executor().spawn(async move {
                    create_directory_blocking(&root_for_bg, &parent_for_bg, &raw_value)
                });
                cx.spawn(async move |weak, cx| {
                    let result = task.await;
                    let _ = weak.update(cx, |this, cx| match result {
                        Ok(created_dir) => {
                            this.error_message = None;
                            this.selected_path = Some(created_dir.clone());
                            this.expand_ancestors(&root, &created_dir, cx);
                            this.refresh_tree(cx);
                            cx.emit(SidebarFileManagerEvent::PathCreated {
                                path: created_dir,
                                is_dir: true,
                            });
                            cx.notify();
                        }
                        Err(err) => {
                            this.error_message = Some(err);
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
            InlineFileAction::Rename {
                path,
                original_name,
                is_dir,
                ..
            } => {
                if raw_value == original_name {
                    cx.notify();
                    return;
                }
                let root_for_bg = root.clone();
                let old_path = path.clone();
                let task = cx.background_executor().spawn(async move {
                    rename_entry_blocking(&root_for_bg, &old_path, &raw_value)
                });
                cx.spawn(async move |weak, cx| {
                    let result = task.await;
                    let _ = weak.update(cx, |this, cx| match result {
                        Ok(new_path) => {
                            this.error_message = None;
                            if this.selected_path.as_ref() == Some(&path) {
                                this.selected_path = Some(new_path.clone());
                            }
                            if is_dir && this.expanded_dirs.remove(&path) {
                                this.expanded_dirs.insert(new_path.clone());
                            }
                            this.refresh_tree(cx);
                            cx.emit(SidebarFileManagerEvent::PathRenamed {
                                old_path: path,
                                new_path,
                                is_dir,
                            });
                            cx.notify();
                        }
                        Err(err) => {
                            this.error_message = Some(err);
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }

    /// Cancel active inline create or rename input without touching the filesystem.
    pub fn cancel_inline_input(&mut self, cx: &mut Context<Self>) {
        if self.inline_input.take().is_some() {
            self.rows_dirty = true;
            cx.notify();
        }
    }

    /// Clear selection if `deleted_path` (or an ancestor folder) was just removed, and reload tree.
    pub fn handle_path_deleted(&mut self, deleted_path: &Path, cx: &mut Context<Self>) {
        if self
            .selected_path
            .as_ref()
            .is_some_and(|sel| sel == deleted_path || sel.starts_with(deleted_path))
        {
            self.selected_path = None;
        }
        self.expanded_dirs
            .retain(|dir| dir != deleted_path && !dir.starts_with(deleted_path));
        self.loaded_dirs
            .retain(|dir, _| dir != deleted_path && !dir.starts_with(deleted_path));
        self.rows_dirty = true;
        self.refresh_tree(cx);
        cx.notify();
    }

    fn resolve_default_create_parent(&self, root: &Path) -> PathBuf {
        let Some(selected) = &self.selected_path else {
            return root.to_path_buf();
        };
        if !selected.starts_with(root) {
            return root.to_path_buf();
        }
        if self.is_known_directory(selected) {
            return selected.clone();
        }
        selected
            .parent()
            .filter(|p| p.starts_with(root))
            .map_or_else(|| root.to_path_buf(), Path::to_path_buf)
    }

    fn is_known_directory(&self, path: &Path) -> bool {
        if self.loaded_dirs.contains_key(path) || self.expanded_dirs.contains(path) {
            return true;
        }
        self.loaded_dirs
            .values()
            .flatten()
            .any(|entry| entry.path == path && entry.is_dir)
    }

    fn expand_ancestors(&mut self, root: &Path, target_dir: &Path, cx: &mut Context<Self>) {
        let Ok(rel) = target_dir.strip_prefix(root) else {
            return;
        };
        let mut current = root.to_path_buf();
        let load_gen = self.load_gen;
        for comp in rel.components() {
            current.push(comp);
            let inserted = self.expanded_dirs.insert(current.clone());
            if (inserted || !self.loaded_dirs.contains_key(&current))
                && !self.loading_dirs.contains(&current)
            {
                self.spawn_load_directory(root.to_path_buf(), current.clone(), load_gen, cx);
            }
        }
        self.rows_dirty = true;
    }

    fn toggle_directory(&mut self, dir_path: PathBuf, cx: &mut Context<Self>) {
        let Some(root) = self.workspace_root.clone() else {
            return;
        };
        self.selected_path = Some(dir_path.clone());
        if self.expanded_dirs.remove(&dir_path) {
            self.rows_dirty = true;
            cx.notify();
            return;
        }
        self.expanded_dirs.insert(dir_path.clone());
        self.rows_dirty = true;
        if !self.loaded_dirs.contains_key(&dir_path) && !self.loading_dirs.contains(&dir_path) {
            let load_gen = self.load_gen;
            self.spawn_load_directory(root, dir_path, load_gen, cx);
        }
        cx.notify();
    }

    fn spawn_load_directory(
        &mut self,
        workspace_root: PathBuf,
        dir: PathBuf,
        expected_gen: u64,
        cx: &mut Context<Self>,
    ) {
        let show_hidden = self.show_hidden;
        self.loading_dirs.insert(dir.clone());
        self.rows_dirty = true;

        let dir_for_bg = dir.clone();
        let root_for_bg = workspace_root.clone();
        let task = cx
            .background_executor()
            .spawn(async move { list_directory_blocking(&root_for_bg, &dir_for_bg, show_hidden) });

        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                if this.load_gen != expected_gen
                    || this.workspace_root.as_deref() != Some(workspace_root.as_path())
                {
                    return;
                }
                this.loading_dirs.remove(&dir);
                match result {
                    Ok(listing) => {
                        this.loaded_dirs.insert(dir, listing.entries);
                    }
                    Err(err) => {
                        if dir == workspace_root {
                            this.error_message = Some(err);
                        } else {
                            // Remove stale expanded directories that vanished on disk.
                            this.expanded_dirs.remove(&dir);
                            this.loaded_dirs.remove(&dir);
                        }
                    }
                }
                this.rows_dirty = true;
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_workspace_from_app_state(&mut self, cx: &mut Context<Self>) -> bool {
        let next_root = self
            .app_state
            .read(cx)
            .workspace_root()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));

        if next_root == self.workspace_root {
            return false;
        }

        self.workspace_root = next_root;
        self.loaded_dirs.clear();
        self.expanded_dirs.clear();
        self.loading_dirs.clear();
        self.selected_path = None;
        self.inline_input = None;
        self.error_message = None;
        self.rows_dirty = true;
        self.load_gen = self.load_gen.wrapping_add(1);

        if let Some(root) = self.workspace_root.clone()
            && root.is_dir()
        {
            let load_gen = self.load_gen;
            self.spawn_load_directory(root.clone(), root, load_gen, cx);
        }
        true
    }

    fn sync_active_session_observer(&mut self, cx: &mut Context<Self>) -> bool {
        let (active_tab_id, active_session) = {
            let state = self.app_state.read(cx);
            (state.active_tab, state.active_session())
        };

        if self.observed_session_tab == active_tab_id
            && (active_session.is_some() == self.session_subscription.is_some())
        {
            return false;
        }

        self.observed_session_tab = active_tab_id;
        self.sync_git_status_from_session(active_session.as_ref(), cx);

        self.session_subscription = active_session.map(|session| {
            cx.observe(&session, |this, session, cx| {
                let next_git_rev = session.read(cx).revisions().git;
                if next_git_rev != this.observed_git_rev {
                    this.observed_git_rev = next_git_rev;
                    this.sync_git_status_from_session(Some(&session), cx);
                    cx.notify();
                }
            })
        });
        true
    }

    fn sync_git_status_from_session(
        &mut self,
        session: Option<&Entity<SessionViewModel>>,
        cx: &App,
    ) {
        self.git_status_by_rel.clear();
        self.dirty_dir_prefixes.clear();
        let Some(session) = session else {
            self.observed_git_rev = 0;
            return;
        };
        let vm = session.read(cx);
        self.observed_git_rev = vm.revisions().git;
        let Some(overview) = &vm.model.git_overview else {
            return;
        };
        for file in &overview.files {
            self.git_status_by_rel
                .entry(file.path.clone())
                .or_insert(file.kind);
            let mut cursor = Path::new(&file.path).parent();
            while let Some(parent) = cursor {
                let rel = normalize_posix_relative(parent);
                if rel.is_empty() {
                    break;
                }
                self.dirty_dir_prefixes.insert(rel);
                cursor = parent.parent();
            }
        }
    }

    fn ensure_rows_synced(&mut self) {
        if !self.rows_dirty {
            return;
        }
        self.rows_dirty = false;

        let Some(root) = self.workspace_root.as_deref() else {
            self.cached_rows.clear();
            return;
        };

        let query = self.filter_query.trim();
        if !query.is_empty() {
            self.cached_rows = self.build_search_rows(root, query);
            return;
        }

        let inline_create = self
            .inline_input
            .as_ref()
            .and_then(|input| match &input.action {
                InlineFileAction::CreateFile { parent_dir, .. } => {
                    Some((parent_dir.as_path(), false))
                }
                InlineFileAction::CreateFolder { parent_dir, .. } => {
                    Some((parent_dir.as_path(), true))
                }
                InlineFileAction::Rename { .. } => None,
            });

        self.cached_rows = flatten_file_tree(
            root,
            &self.loaded_dirs,
            &self.expanded_dirs,
            &self.loading_dirs,
            inline_create,
        );
    }

    fn build_search_rows(&self, root: &Path, query: &str) -> Vec<FileTreeFlatRow> {
        let query_wants_hidden = query.starts_with('.') || query.contains("/.");

        if let Some(index) = &self.workspace_index
            && index.is_ready()
        {
            return index
                .search(query, MAX_FILTER_MATCHES)
                .into_iter()
                .filter(|m| {
                    self.show_hidden
                        || query_wants_hidden
                        || !m.relative_path.split('/').any(|seg| seg.starts_with('.'))
                })
                .map(|m| FileTreeFlatRow::SearchMatch {
                    relative_path: m.relative_path,
                    absolute_path: m.absolute_path,
                    is_dir: m.is_dir,
                })
                .collect();
        }

        // Fallback when WorkspaceIndexHandle is unavailable or still warming up:
        // filter all currently loaded directory entries cleanly.
        let needle = query.to_ascii_lowercase();
        let mut hits: Vec<&FileTreeEntry> = self
            .loaded_dirs
            .values()
            .flatten()
            .filter(|entry| {
                entry.path.starts_with(root)
                    && (entry.relative_path.to_ascii_lowercase().contains(&needle)
                        || entry.name.to_ascii_lowercase().contains(&needle))
            })
            .collect();
        hits.sort_by(|a, b| {
            a.is_dir
                .cmp(&b.is_dir)
                .then_with(|| a.relative_path.cmp(&b.relative_path))
        });
        hits.truncate(MAX_FILTER_MATCHES);
        hits.into_iter()
            .map(|entry| FileTreeFlatRow::SearchMatch {
                relative_path: entry.relative_path.clone(),
                absolute_path: entry.path.clone(),
                is_dir: entry.is_dir,
            })
            .collect()
    }

    fn render_filter_box(
        &self,
        has_query: bool,
        window: &Window,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let focused = self.filter_editor.read(cx).is_focused(window);
        let clear_btn = has_query.then(|| {
            let hover_bg = theme.bg_surface_hover;
            div()
                .id("sidebar-files-clear-filter")
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(18.0))
                .rounded(MedalTheme::radius_sm())
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                    this.clear_filter(cx);
                }))
                .child(icons::icon_xs(IconName::X, theme.text_muted))
        });

        div()
            .px(MedalTheme::space_3())
            .pb(MedalTheme::space_2())
            .child(
                div()
                    .debug_selector(|| "sidebar-files-filter".into())
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.bg_input)
                    .border_1()
                    .border_color(if focused {
                        theme.border_focus
                    } else {
                        theme.border
                    })
                    .child(icons::icon_xs(IconName::Search, theme.text_muted))
                    .child(div().flex_1().min_w_0().child(self.filter_editor.clone()))
                    .children(clear_btn),
            )
    }

    #[allow(clippy::too_many_lines)]
    fn render_workspace_toolbar(&self, root: &Path, theme: &MedalTheme, cx: &Context<Self>) -> Div {
        let ws_name = format_workspace_badge_name(root);
        let hover_bg = theme.bg_surface_hover;
        let active_bg = theme.bg_surface_active;

        let toolbar_btn = |id: &'static str, icon_name: IconName, color: Hsla, toggled: bool| {
            let bg = if toggled {
                theme.bg_surface_active
            } else {
                theme.bg_canvas.opacity(0.0)
            };
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(22.0))
                .rounded(MedalTheme::radius_sm())
                .bg(bg)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .active(move |s| s.bg(active_bg))
                .child(icons::icon_xs(icon_name, color))
        };

        let new_file_btn = toolbar_btn(
            "sidebar-files-new-file",
            IconName::FilePlus,
            theme.text_secondary,
            false,
        )
        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
            this.begin_create(None, false, window, cx);
        }));

        let new_folder_btn = toolbar_btn(
            "sidebar-files-new-folder",
            IconName::FolderPlus,
            theme.text_secondary,
            false,
        )
        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
            this.begin_create(None, true, window, cx);
        }));

        let hidden_btn = toolbar_btn(
            "sidebar-files-toggle-hidden",
            if self.show_hidden {
                IconName::Eye
            } else {
                IconName::EyeOff
            },
            if self.show_hidden {
                theme.text_primary
            } else {
                theme.text_muted
            },
            self.show_hidden,
        )
        .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
            this.toggle_hidden(cx);
        }));

        let refresh_btn = toolbar_btn(
            "sidebar-files-refresh",
            IconName::RefreshCw,
            theme.text_secondary,
            false,
        )
        .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
            this.refresh_tree(cx);
        }));

        div()
            .w_full()
            .h(px(30.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .px(MedalTheme::space_3())
            .child(
                div()
                    .id("sidebar-files-workspace-root")
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.selected_path = None;
                        cx.notify();
                    }))
                    .child(icons::icon_xs(IconName::FolderOpen, theme.text_secondary))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(MedalTheme::text_xs())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_secondary)
                            .child(SharedString::from(ws_name)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(2.0))
                    .child(new_file_btn)
                    .child(new_folder_btn)
                    .child(hidden_btn)
                    .child(refresh_btn),
            )
    }

    fn render_error_banner(message: &str, theme: &MedalTheme, cx: &Context<Self>) -> Div {
        let hover_bg = theme.bg_surface_hover;
        div()
            .mx(MedalTheme::space_3())
            .mb(MedalTheme::space_2())
            .px(px(8.0))
            .py(px(6.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.danger_subtle)
            .border_1()
            .border_color(theme.danger.opacity(0.45))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .child(icons::icon_xs(IconName::AlertTriangle, theme.danger))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.danger)
                            .child(SharedString::from(truncate_label(message, 100))),
                    ),
            )
            .child(
                div()
                    .id("sidebar-files-dismiss-error")
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .size(px(18.0))
                    .rounded(MedalTheme::radius_sm())
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.error_message = None;
                        cx.notify();
                    }))
                    .child(icons::icon_xs(IconName::X, theme.danger)),
            )
    }

    fn render_indent_guides(depth: usize, theme: &MedalTheme) -> Div {
        let visual_depth = depth.min(MAX_VISUAL_DEPTH);
        let mut guides = div().flex().flex_shrink_0().h_full();
        for _ in 0..visual_depth {
            guides = guides.child(
                div()
                    .w(px(TREE_INDENT_STEP))
                    .h_full()
                    .pl(px(5.0))
                    .child(div().w(px(1.0)).h_full().bg(theme.border_subtle)),
            );
        }
        guides
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn render_entry_row(
        &self,
        row_ix: usize,
        entry: &FileTreeEntry,
        depth: usize,
        is_expanded: bool,
        is_loading: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        if let Some(inline) = &self.inline_input
            && let InlineFileAction::Rename {
                path,
                is_dir,
                depth: rename_depth,
                ..
            } = &inline.action
            && path == &entry.path
        {
            return Self::render_inline_input_row(
                *rename_depth,
                *is_dir,
                &inline.editor,
                theme,
                cx,
            );
        }

        let is_selected = self.selected_path.as_ref() == Some(&entry.path);
        let group_name = SharedString::from(format!("sidebar-file-group-{row_ix}"));
        let element_id = SharedString::from(format!("sidebar-file-row-{row_ix}"));

        let (bg, hover_bg, text_weight, text_color, icon_color) = if is_selected {
            (
                theme.bg_surface_active,
                theme.bg_surface_active,
                FontWeight::MEDIUM,
                theme.text_primary,
                theme.text_primary,
            )
        } else if entry.is_hidden {
            (
                theme.bg_canvas.opacity(0.0),
                theme.bg_surface_hover,
                FontWeight::NORMAL,
                theme.text_muted,
                theme.text_muted,
            )
        } else {
            (
                theme.bg_canvas.opacity(0.0),
                theme.bg_surface_hover,
                FontWeight::NORMAL,
                theme.text_secondary,
                theme.text_secondary,
            )
        };

        let leading_chevron: AnyElement = if entry.is_dir {
            let chevron = if is_expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            };
            div()
                .w(px(12.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(icons::icon_xs(chevron, theme.text_muted))
                .into_any_element()
        } else {
            div().w(px(12.0)).flex_shrink_0().into_any_element()
        };

        let entry_icon = if entry.is_dir {
            if is_expanded {
                IconName::FolderOpen
            } else {
                IconName::Folder
            }
        } else {
            icon_for_file_path(&entry.path)
        };

        let git_indicator: Option<AnyElement> = if entry.is_dir {
            self.dirty_dir_prefixes
                .contains(&entry.relative_path)
                .then(|| {
                    div()
                        .flex_shrink_0()
                        .size(px(5.0))
                        .rounded_full()
                        .bg(theme.warning)
                        .group_hover(group_name.clone(), |s| s.opacity(0.0))
                        .into_any_element()
                })
        } else {
            self.git_status_by_rel
                .get(&entry.relative_path)
                .map(|&kind| {
                    let (letter, color) = git_badge_for_kind(kind, theme);
                    div()
                        .flex_shrink_0()
                        .font_family(MedalTheme::mono_font())
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color)
                        .group_hover(group_name.clone(), |s| s.opacity(0.0))
                        .child(letter)
                        .into_any_element()
                })
        };

        let loading_indicator = is_loading.then(|| {
            div()
                .flex_shrink_0()
                .text_size(px(10.0))
                .text_color(theme.text_muted)
                .child("…")
        });

        let hover_actions = Self::render_entry_hover_actions(
            row_ix,
            entry,
            depth,
            group_name.clone(),
            hover_bg,
            theme,
            cx,
        );

        let click_path = entry.path.clone();
        let is_dir = entry.is_dir;
        let name_label = entry.name.clone();

        let mut row = div()
            .id(element_id)
            .group(group_name)
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(26.0))
            .px(px(6.0))
            .rounded(MedalTheme::radius_md())
            .bg(bg)
            .flex()
            .items_center()
            .gap(px(5.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.cancel_inline_input(cx);
                if is_dir {
                    this.toggle_directory(click_path.clone(), cx);
                } else {
                    this.selected_path = Some(click_path.clone());
                    cx.emit(SidebarFileManagerEvent::OpenFile(click_path.clone()));
                    cx.notify();
                }
            }))
            .child(leading_chevron)
            .child(icons::icon_sm(entry_icon, icon_color))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(MedalTheme::text_sm())
                    .font_weight(text_weight)
                    .text_color(text_color)
                    .child(SharedString::from(name_label)),
            )
            .children(loading_indicator)
            .children(git_indicator)
            .child(hover_actions);

        if is_selected {
            row = row.child(
                div()
                    .absolute()
                    .left(px(0.0))
                    .top(px(5.0))
                    .bottom(px(5.0))
                    .w(px(2.5))
                    .rounded_full()
                    .bg(theme.accent),
            );
        }

        #[cfg(test)]
        let row = row.debug_selector(move || format!("sidebar-file-row-{row_ix}"));

        div()
            .w_full()
            .h(px(FILE_ROW_HEIGHT))
            .flex()
            .items_center()
            .px(MedalTheme::space_2())
            .child(Self::render_indent_guides(depth, theme))
            .child(row)
    }

    #[allow(clippy::too_many_lines)]
    fn render_entry_hover_actions(
        row_ix: usize,
        entry: &FileTreeEntry,
        depth: usize,
        group_name: SharedString,
        overlay_bg: Hsla,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let action_hover_bg = theme.bg_elevated;
        let danger_hover_bg = theme.danger_subtle;
        let danger_color = theme.danger;

        let mut bar = div()
            .absolute()
            .right(px(3.0))
            .top(px(2.0))
            .bottom(px(2.0))
            .pl(px(8.0))
            .pr(px(2.0))
            .rounded(MedalTheme::radius_sm())
            .bg(overlay_bg)
            .flex()
            .items_center()
            .gap(px(2.0))
            .opacity(0.0)
            .group_hover(group_name, |s| s.opacity(1.0));

        if entry.is_dir {
            let parent_for_file = entry.path.clone();
            let parent_for_folder = entry.path.clone();
            bar = bar
                .child(
                    div()
                        .id(SharedString::from(format!("sidebar-file-new-in-{row_ix}")))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .rounded(MedalTheme::radius_sm())
                        .cursor_pointer()
                        .hover(move |s| s.bg(action_hover_bg))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.begin_create(Some(parent_for_file.clone()), false, window, cx);
                        }))
                        .child(icons::icon_xs(IconName::FilePlus, theme.text_secondary)),
                )
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "sidebar-folder-new-in-{row_ix}"
                        )))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .rounded(MedalTheme::radius_sm())
                        .cursor_pointer()
                        .hover(move |s| s.bg(action_hover_bg))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.begin_create(Some(parent_for_folder.clone()), true, window, cx);
                        }))
                        .child(icons::icon_xs(IconName::FolderPlus, theme.text_secondary)),
                );
        } else {
            let path_for_ref = entry.path.clone();
            let rel_for_ref = entry.relative_path.clone();
            bar = bar.child(
                div()
                    .id(SharedString::from(format!("sidebar-file-ref-{row_ix}")))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(20.0))
                    .rounded(MedalTheme::radius_sm())
                    .cursor_pointer()
                    .hover(move |s| s.bg(action_hover_bg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        cx.emit(SidebarFileManagerEvent::ReferencePathInChat {
                            path: path_for_ref.clone(),
                            relative_path: rel_for_ref.clone(),
                            is_dir: false,
                        });
                    }))
                    .child(icons::icon_xs(IconName::Paperclip, theme.text_secondary)),
            );
        }

        let path_for_rename = entry.path.clone();
        let name_for_rename = entry.name.clone();
        let is_dir_for_rename = entry.is_dir;
        let path_for_delete = entry.path.clone();
        let rel_for_delete = entry.relative_path.clone();
        let is_dir_for_delete = entry.is_dir;

        bar.child(
            div()
                .id(SharedString::from(format!("sidebar-file-rename-{row_ix}")))
                .flex()
                .items_center()
                .justify_center()
                .size(px(20.0))
                .rounded(MedalTheme::radius_sm())
                .cursor_pointer()
                .hover(move |s| s.bg(action_hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.begin_rename(
                        path_for_rename.clone(),
                        &name_for_rename,
                        is_dir_for_rename,
                        depth,
                        window,
                        cx,
                    );
                }))
                .child(icons::icon_xs(IconName::Pencil, theme.text_secondary)),
        )
        .child(
            div()
                .id(SharedString::from(format!("sidebar-file-delete-{row_ix}")))
                .flex()
                .items_center()
                .justify_center()
                .size(px(20.0))
                .rounded(MedalTheme::radius_sm())
                .cursor_pointer()
                .hover(move |s| s.bg(danger_hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |_this, _ev: &ClickEvent, _window, cx| {
                    cx.stop_propagation();
                    cx.emit(SidebarFileManagerEvent::RequestDeletePath {
                        path: path_for_delete.clone(),
                        relative_path: rel_for_delete.clone(),
                        is_dir: is_dir_for_delete,
                    });
                }))
                .child(icons::icon_xs(IconName::Trash2, danger_color.opacity(0.85))),
        )
    }

    fn render_inline_input_row(
        depth: usize,
        is_dir: bool,
        editor: &Entity<TextEditor>,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let hover_bg = theme.bg_surface_hover;
        let icon_name = if is_dir {
            IconName::FolderPlus
        } else {
            IconName::FilePlus
        };

        div()
            .w_full()
            .h(px(FILE_ROW_HEIGHT))
            .flex()
            .items_center()
            .px(MedalTheme::space_2())
            .child(Self::render_indent_guides(depth, theme))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(26.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .pl(px(6.0))
                    .pr(px(3.0))
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.bg_elevated)
                    .border_1()
                    .border_color(theme.border_focus)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(icons::icon_xs(icon_name, theme.text_secondary))
                    .child(div().flex_1().min_w_0().child(editor.clone()))
                    .child(
                        div()
                            .id("sidebar-file-inline-save")
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .size(px(18.0))
                            .rounded(MedalTheme::radius_sm())
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                cx.stop_propagation();
                                this.commit_inline_input(cx);
                            }))
                            .child(icons::icon_xs(IconName::Check, theme.success)),
                    )
                    .child(
                        div()
                            .id("sidebar-file-inline-cancel")
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .size(px(18.0))
                            .rounded(MedalTheme::radius_sm())
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                cx.stop_propagation();
                                this.cancel_inline_input(cx);
                            }))
                            .child(icons::icon_xs(IconName::X, theme.text_muted)),
                    ),
            )
    }

    #[allow(clippy::too_many_lines)]
    fn render_search_match_row(
        &self,
        row_ix: usize,
        relative_path: &str,
        absolute_path: &Path,
        is_dir: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let is_selected = self.selected_path.as_deref() == Some(absolute_path);
        let (dir_prefix, file_name) = split_display_path(Path::new(relative_path));
        let group_name = SharedString::from(format!("sidebar-file-match-group-{row_ix}"));
        let (bg, hover_bg, text_color) = if is_selected {
            (
                theme.bg_surface_active,
                theme.bg_surface_active,
                theme.text_primary,
            )
        } else {
            (
                theme.bg_canvas.opacity(0.0),
                theme.bg_surface_hover,
                theme.text_primary,
            )
        };

        let entry_icon = if is_dir {
            IconName::Folder
        } else {
            icon_for_file_path(absolute_path)
        };
        let click_path = absolute_path.to_path_buf();
        let ref_path = absolute_path.to_path_buf();
        let ref_rel = relative_path.to_owned();
        let del_path = absolute_path.to_path_buf();
        let del_rel = relative_path.to_owned();
        let action_hover_bg = theme.bg_elevated;
        let danger_hover_bg = theme.danger_subtle;
        let danger_color = theme.danger;

        let hover_actions = div()
            .absolute()
            .right(px(3.0))
            .top(px(2.0))
            .bottom(px(2.0))
            .pl(px(8.0))
            .pr(px(2.0))
            .rounded(MedalTheme::radius_sm())
            .bg(hover_bg)
            .flex()
            .items_center()
            .gap(px(2.0))
            .opacity(0.0)
            .group_hover(group_name.clone(), |s| s.opacity(1.0))
            .child(
                div()
                    .id(SharedString::from(format!("sidebar-match-ref-{row_ix}")))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(20.0))
                    .rounded(MedalTheme::radius_sm())
                    .cursor_pointer()
                    .hover(move |s| s.bg(action_hover_bg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        cx.emit(SidebarFileManagerEvent::ReferencePathInChat {
                            path: ref_path.clone(),
                            relative_path: ref_rel.clone(),
                            is_dir,
                        });
                    }))
                    .child(icons::icon_xs(IconName::Paperclip, theme.text_secondary)),
            )
            .child(
                div()
                    .id(SharedString::from(format!("sidebar-match-del-{row_ix}")))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(20.0))
                    .rounded(MedalTheme::radius_sm())
                    .cursor_pointer()
                    .hover(move |s| s.bg(danger_hover_bg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        cx.emit(SidebarFileManagerEvent::RequestDeletePath {
                            path: del_path.clone(),
                            relative_path: del_rel.clone(),
                            is_dir,
                        });
                    }))
                    .child(icons::icon_xs(IconName::Trash2, danger_color.opacity(0.85))),
            );

        let mut label_row = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_baseline()
            .gap(px(4.0))
            .overflow_hidden()
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(MedalTheme::text_sm())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text_color)
                    .whitespace_nowrap()
                    .child(SharedString::from(file_name)),
            );
        if let Some(prefix) = dir_prefix {
            label_row = label_row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(10.5))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(prefix)),
            );
        }

        let row = div()
            .id(SharedString::from(format!("sidebar-file-match-{row_ix}")))
            .group(group_name)
            .relative()
            .w_full()
            .h(px(26.0))
            .px(px(8.0))
            .rounded(MedalTheme::radius_md())
            .bg(bg)
            .flex()
            .items_center()
            .gap(px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                if is_dir {
                    let target = click_path.clone();
                    this.clear_filter(cx);
                    if let Some(root) = this.workspace_root.clone() {
                        this.expand_ancestors(&root, &target, cx);
                    }
                    this.selected_path = Some(target);
                    cx.notify();
                } else {
                    this.selected_path = Some(click_path.clone());
                    cx.emit(SidebarFileManagerEvent::OpenFile(click_path.clone()));
                    cx.notify();
                }
            }))
            .child(icons::icon_sm(entry_icon, theme.text_secondary))
            .child(label_row)
            .child(hover_actions);

        #[cfg(test)]
        let row = row.debug_selector(move || format!("sidebar-file-match-{row_ix}"));

        div()
            .w_full()
            .h(px(FILE_ROW_HEIGHT))
            .flex()
            .items_center()
            .px(MedalTheme::space_2())
            .child(row)
    }

    fn render_flat_row(
        &self,
        row_ix: usize,
        row: &FileTreeFlatRow,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        match row {
            FileTreeFlatRow::Entry {
                entry,
                depth,
                is_expanded,
                is_loading,
            } => self
                .render_entry_row(row_ix, entry, *depth, *is_expanded, *is_loading, theme, cx)
                .into_any_element(),
            FileTreeFlatRow::InlineCreate { depth, is_dir, .. } => {
                if let Some(inline) = &self.inline_input {
                    Self::render_inline_input_row(*depth, *is_dir, &inline.editor, theme, cx)
                        .into_any_element()
                } else {
                    div().h(px(FILE_ROW_HEIGHT)).into_any_element()
                }
            }
            FileTreeFlatRow::EmptyDir { depth } => div()
                .w_full()
                .h(px(FILE_ROW_HEIGHT))
                .flex()
                .items_center()
                .px(MedalTheme::space_2())
                .child(Self::render_indent_guides(*depth, theme))
                .child(
                    div()
                        .pl(px(18.0))
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.text_muted)
                        .child("Empty folder"),
                )
                .into_any_element(),
            FileTreeFlatRow::SearchMatch {
                relative_path,
                absolute_path,
                is_dir,
            } => self
                .render_search_match_row(row_ix, relative_path, absolute_path, *is_dir, theme, cx)
                .into_any_element(),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_tree_body(
        &self,
        has_workspace: bool,
        is_filtering: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        if !has_workspace {
            return div()
                .id("sidebar-files-empty-workspace")
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(MedalTheme::space_2())
                .child(chrome::empty_state(
                    "No workspace open",
                    "Open a folder to browse files.",
                    theme,
                ))
                .child(
                    chrome::button(
                        "sidebar-files-empty-open-folder",
                        "Open Folder",
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        theme,
                    )
                    .on_click(cx.listener(
                        |_this, _ev: &ClickEvent, _window, cx| {
                            cx.emit(SidebarFileManagerEvent::OpenWorkspaceFolder);
                        },
                    )),
                )
                .into_any_element();
        }

        if self.cached_rows.is_empty() {
            let root_loading = self
                .workspace_root
                .as_ref()
                .is_some_and(|r| self.loading_dirs.contains(r));

            if root_loading && !is_filtering {
                return div()
                    .id("sidebar-files-loading")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child("Loading files…")
                    .into_any_element();
            }

            if is_filtering {
                return div()
                    .id("sidebar-files-no-matches")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .py(MedalTheme::space_1())
                    .child(chrome::empty_state(
                        "No matching files",
                        "Try another filter.",
                        theme,
                    ))
                    .child(
                        chrome::button(
                            "sidebar-files-empty-clear-filter",
                            "Clear filter",
                            ButtonVariant::Secondary,
                            ButtonSize::Sm,
                            theme,
                        )
                        .on_click(cx.listener(
                            |this, _ev: &ClickEvent, _window, cx| {
                                this.clear_filter(cx);
                            },
                        )),
                    )
                    .into_any_element();
            }

            return div()
                .id("sidebar-files-empty-dir")
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .items_center()
                .py(MedalTheme::space_1())
                .child(chrome::empty_state(
                    "Empty folder",
                    "Create a file or folder to get started.",
                    theme,
                ))
                .into_any_element();
        }

        let row_count = self.cached_rows.len();
        uniform_list(
            "sidebar-files-tree",
            row_count,
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
                let mut rendered = Vec::with_capacity(range.len());
                for ix in range {
                    if let Some(row) = this.cached_rows.get(ix) {
                        rendered.push(this.render_flat_row(ix, row, &theme, cx));
                    }
                }
                rendered
            }),
        )
        .track_scroll(self.list_scroll_handle.clone())
        .flex_1()
        .min_h_0()
        .w_full()
        .py(MedalTheme::space_1())
        .into_any_element()
    }
}

impl Render for SidebarFileManager {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        self.ensure_rows_synced();

        let has_workspace = self.workspace_root.as_ref().is_some_and(|p| p.is_dir());
        let is_filtering = !self.filter_query.trim().is_empty();
        let toolbar = self
            .workspace_root
            .as_deref()
            .filter(|p| p.is_dir())
            .map(|root| self.render_workspace_toolbar(root, &theme, cx));
        let error_banner = self
            .error_message
            .as_deref()
            .map(|msg| Self::render_error_banner(msg, &theme, cx));

        div()
            .id("sidebar-file-manager")
            .debug_selector(|| "sidebar-file-manager".into())
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(self.render_filter_box(is_filtering, window, &theme, cx))
            .child(chrome::divider(&theme))
            .children(toolbar)
            .children(error_banner)
            .child(self.render_tree_body(has_workspace, is_filtering, &theme, cx))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use tempfile::tempdir;

    use crate::state::types::DesktopPreferences;

    use super::*;

    #[test]
    fn maps_file_extensions_to_semantic_icons() {
        assert_eq!(
            icon_for_file_path(Path::new("src/main.rs")),
            IconName::FileCode
        );
        assert_eq!(
            icon_for_file_path(Path::new("Cargo.toml")),
            IconName::FileCode
        );
        assert_eq!(
            icon_for_file_path(Path::new("README.md")),
            IconName::FileText
        );
        assert_eq!(
            icon_for_file_path(Path::new("docs/icon.png")),
            IconName::Image
        );
        assert_eq!(icon_for_file_path(Path::new("data.bin")), IconName::File);
        assert!(is_image_extension(Path::new("photo.WEBP")));
        assert!(!is_image_extension(Path::new("main.rs")));
    }

    #[test]
    fn flatten_file_tree_orders_nested_entries_and_inline_create_row() {
        let root = PathBuf::from("/work/repo");
        let src_dir = root.join("src");
        let empty_dir = root.join("empty");

        let mut loaded = HashMap::new();
        loaded.insert(
            root.clone(),
            vec![
                FileTreeEntry {
                    name: "empty".to_owned(),
                    relative_path: "empty".to_owned(),
                    path: empty_dir.clone(),
                    is_dir: true,
                    is_symlink: false,
                    is_hidden: false,
                    size_bytes: None,
                },
                FileTreeEntry {
                    name: "src".to_owned(),
                    relative_path: "src".to_owned(),
                    path: src_dir.clone(),
                    is_dir: true,
                    is_symlink: false,
                    is_hidden: false,
                    size_bytes: None,
                },
                FileTreeEntry {
                    name: "Cargo.toml".to_owned(),
                    relative_path: "Cargo.toml".to_owned(),
                    path: root.join("Cargo.toml"),
                    is_dir: false,
                    is_symlink: false,
                    is_hidden: false,
                    size_bytes: Some(128),
                },
            ],
        );
        loaded.insert(
            src_dir.clone(),
            vec![FileTreeEntry {
                name: "main.rs".to_owned(),
                relative_path: "src/main.rs".to_owned(),
                path: src_dir.join("main.rs"),
                is_dir: false,
                is_symlink: false,
                is_hidden: false,
                size_bytes: Some(64),
            }],
        );
        loaded.insert(empty_dir.clone(), Vec::new());

        let mut expanded = HashSet::new();
        expanded.insert(src_dir.clone());
        expanded.insert(empty_dir.clone());
        let loading = HashSet::new();

        let rows = flatten_file_tree(&root, &loaded, &expanded, &loading, Some((&src_dir, false)));
        assert_eq!(rows.len(), 6);
        assert!(
            matches!(&rows[0], FileTreeFlatRow::Entry { entry, depth: 0, is_expanded: true, .. } if entry.name == "empty")
        );
        assert!(matches!(&rows[1], FileTreeFlatRow::EmptyDir { depth: 1 }));
        assert!(
            matches!(&rows[2], FileTreeFlatRow::Entry { entry, depth: 0, is_expanded: true, .. } if entry.name == "src")
        );
        assert!(matches!(
            &rows[3],
            FileTreeFlatRow::InlineCreate {
                depth: 1,
                is_dir: false,
                ..
            }
        ));
        assert!(
            matches!(&rows[4], FileTreeFlatRow::Entry { entry, depth: 1, .. } if entry.name == "main.rs")
        );
        assert!(
            matches!(&rows[5], FileTreeFlatRow::Entry { entry, depth: 0, .. } if entry.name == "Cargo.toml")
        );
    }

    #[gpui::test]
    fn file_manager_loads_workspace_expands_folders_and_emits_open_file(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("src")).expect("create src");
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn hi() {}").expect("write lib.rs");
        std::fs::write(dir.path().join("README.md"), "# Medal").expect("write README.md");
        std::fs::write(dir.path().join(".env"), "A=1").expect("write .env");

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let app_state = cx.update(|cx| AppState::create(DesktopPreferences::default(), cx));
        app_state.update(cx, |state, _cx| {
            let _ = state.set_active_session_pure(dir.path().to_path_buf(), None);
        });

        let events: Rc<RefCell<Vec<SidebarFileManagerEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = Rc::clone(&events);

        let (fm, vcx) = cx.add_window_view(|_window, cx| {
            let view = SidebarFileManager::new(app_state.clone(), cx);
            let entity = cx.entity();
            cx.subscribe(
                &entity,
                move |_this, _emitter, ev: &SidebarFileManagerEvent, _cx| {
                    events_clone.borrow_mut().push(ev.clone());
                },
            )
            .detach();
            view
        });
        vcx.run_until_parked();

        // Hidden `.env` should be hidden by default -> 2 root entries: `src` and `README.md`.
        fm.read_with(vcx, |view, _| {
            assert_eq!(view.cached_rows.len(), 2);
            assert!(matches!(&view.cached_rows[0], FileTreeFlatRow::Entry { entry, .. } if entry.name == "src"));
            assert!(matches!(&view.cached_rows[1], FileTreeFlatRow::Entry { entry, .. } if entry.name == "README.md"));
        });

        // Click `src` row to expand it and load `src/lib.rs`.
        let src_bounds = vcx
            .debug_bounds("sidebar-file-row-0")
            .expect("src folder row bounds");
        vcx.simulate_click(src_bounds.center(), gpui::Modifiers::none());
        vcx.run_until_parked();

        fm.read_with(vcx, |view, _| {
            assert_eq!(view.cached_rows.len(), 3);
            assert!(matches!(&view.cached_rows[1], FileTreeFlatRow::Entry { entry, depth: 1, .. } if entry.name == "lib.rs"));
        });

        // Click `lib.rs` row -> emits OpenFile.
        let lib_bounds = vcx
            .debug_bounds("sidebar-file-row-1")
            .expect("lib.rs row bounds");
        vcx.simulate_click(lib_bounds.center(), gpui::Modifiers::none());
        vcx.run_until_parked();

        let canonical_lib =
            std::fs::canonicalize(dir.path().join("src/lib.rs")).expect("canonical");
        assert_eq!(
            events.borrow().as_slice(),
            &[SidebarFileManagerEvent::OpenFile(canonical_lib)]
        );

        // Toggle hidden files -> `.env` appears.
        fm.update(vcx, SidebarFileManager::toggle_hidden);
        vcx.run_until_parked();
        fm.read_with(vcx, |view, _| {
            assert!(view.show_hidden());
            assert!(view.cached_rows.iter().any(|row| {
                matches!(row, FileTreeFlatRow::Entry { entry, .. } if entry.name == ".env")
            }));
        });
    }

    #[gpui::test]
    fn file_manager_creates_renames_filters_and_surfaces_duplicate_errors(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempdir().expect("tempdir");
        std::fs::write(dir.path().join("README.md"), "# Medal").expect("write README.md");

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let app_state = cx.update(|cx| AppState::create(DesktopPreferences::default(), cx));
        app_state.update(cx, |state, _cx| {
            let _ = state.set_active_session_pure(dir.path().to_path_buf(), None);
        });

        let events: Rc<RefCell<Vec<SidebarFileManagerEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = Rc::clone(&events);

        let (fm, vcx) = cx.add_window_view(|window, cx| {
            window.activate_window();
            let view = SidebarFileManager::new(app_state.clone(), cx);
            let entity = cx.entity();
            cx.subscribe(
                &entity,
                move |_this, _emitter, ev: &SidebarFileManagerEvent, _cx| {
                    events_clone.borrow_mut().push(ev.clone());
                },
            )
            .detach();
            view
        });
        vcx.run_until_parked();

        // Create a nested file via inline input.
        fm.update_in(vcx, |view, window, cx| {
            view.begin_create(None, false, window, cx);
            if let Some(input) = &view.inline_input {
                input
                    .editor
                    .update(cx, |ed, cx| ed.set_text("notes/todo.md", cx));
            }
            view.commit_inline_input(cx);
        });
        vcx.run_until_parked();

        let created = dir.path().join("notes/todo.md");
        assert!(created.is_file());
        assert!(events.borrow().iter().any(|ev| {
            matches!(
                ev,
                SidebarFileManagerEvent::PathCreated { is_dir: false, .. }
            )
        }));

        // Creating the same file again surfaces a clean error banner instead of clobbering.
        fm.update_in(vcx, |view, window, cx| {
            let root = view.workspace_root.clone();
            view.begin_create(root, false, window, cx);
            if let Some(input) = &view.inline_input {
                input
                    .editor
                    .update(cx, |ed, cx| ed.set_text("notes/todo.md", cx));
            }
            view.commit_inline_input(cx);
        });
        vcx.run_until_parked();
        fm.read_with(vcx, |view, _| {
            assert!(
                view.error_message
                    .as_deref()
                    .is_some_and(|m| m.contains("already exists"))
            );
        });

        // Inline rename `notes/todo.md` -> `notes/done.md`.
        let canonical_created = std::fs::canonicalize(&created).expect("canonical created");
        fm.update_in(vcx, |view, window, cx| {
            view.begin_rename(canonical_created.clone(), "todo.md", false, 1, window, cx);
            if let Some(input) = &view.inline_input {
                input.editor.update(cx, |ed, cx| ed.set_text("done.md", cx));
            }
            view.commit_inline_input(cx);
        });
        vcx.run_until_parked();

        assert!(!created.exists());
        assert!(dir.path().join("notes/done.md").is_file());
        assert!(events.borrow().iter().any(|ev| {
            matches!(
                ev,
                SidebarFileManagerEvent::PathRenamed { is_dir: false, .. }
            )
        }));

        // Filter query narrows rows to SearchMatch and clearing restores tree.
        let filter_ed = fm.read_with(vcx, |view, _| view.filter_editor().clone());
        filter_ed.update(vcx, |ed, cx| ed.set_text("done", cx));
        vcx.run_until_parked();
        fm.read_with(vcx, |view, _| {
            assert_eq!(view.cached_rows.len(), 1);
            assert!(matches!(
                &view.cached_rows[0],
                FileTreeFlatRow::SearchMatch { relative_path, .. } if relative_path == "notes/done.md"
            ));
        });

        fm.update(vcx, SidebarFileManager::clear_filter);
        vcx.run_until_parked();
        fm.read_with(vcx, |view, _| {
            assert!(
                view.cached_rows
                    .iter()
                    .all(|r| !matches!(r, FileTreeFlatRow::SearchMatch { .. }))
            );
        });
    }
}

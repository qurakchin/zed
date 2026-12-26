use collections::HashMap;
use gpui::{App, EntityId, SharedString, TaskExt as _, WeakEntity, Window};
use project::ProjectPath;
use settings::ProjectPanelOpenEditorSortOrder;
use std::{cmp::Ordering, collections::HashSet, path::Path};
use util::paths;
use workspace::{
    ItemHandle, Pane, SaveIntent, Workspace, invalid_item_view::InvalidItemView,
    item::ItemBufferKind,
};

/// A lightweight reference to a single open editor.
///
/// Deliberately stores no snapshot of the item's title, icon, dirty state or
/// preview state: those are read live from the [`ItemHandle`] and [`Pane`] at
/// render and action time, so a row can never drift from the actual editor
/// state.
#[derive(Clone)]
pub(super) struct OpenEditorEntry {
    pub(super) item_id: EntityId,
    pub(super) pane: WeakEntity<Pane>,
    pub(super) sort_file_name: String,
    pub(super) sort_path: String,
    /// Parent directory appended to the file name when several open editors
    /// share that file name. Precomputed once per structural sync so that
    /// rendering a row never has to rescan the list.
    pub(super) disambiguation_dir: Option<SharedString>,
}

/// One row of the virtualized "Open Editors" list.
#[derive(Clone)]
pub(super) enum OpenEditorVirtualRow {
    /// Header naming a pane group, emitted before each pane's rows when more
    /// than one pane holds open editors.
    Group { pane_number: usize, item_count: usize },
    /// A single open editor.
    Editor(OpenEditorEntry),
}

/// The live display state of one open editor row, resolved on demand.
pub(super) struct OpenEditorRowInfo {
    pub(super) title: SharedString,
    pub(super) project_path: Option<ProjectPath>,
    pub(super) is_dirty: bool,
    pub(super) has_deleted_file: bool,
    pub(super) is_preview: bool,
    pub(super) is_active: bool,
}

/// Whether `item` belongs in the "Open Editors" section.
///
/// Items backed by a single buffer stand for one editor tab, which includes
/// `Untitled` buffers that have no project path at all. Multibuffers, search
/// results, terminals and other synthetic items stand for many buffers or none
/// and are therefore excluded.
pub(super) fn is_open_editor_item(item: &dyn ItemHandle, cx: &App) -> bool {
    item.buffer_kind(cx) == ItemBufferKind::Singleton
        || item.downcast::<InvalidItemView>().is_some()
}

/// Computes the `(sort_file_name, sort_path)` keys for an open editor item.
/// Items without a project path (`Untitled` buffers) fall back to their tab
/// title, as do single-file worktrees, whose relative path is empty.
pub(super) fn open_editor_sort_keys(
    item: &dyn ItemHandle,
    project_path: Option<&ProjectPath>,
    cx: &App,
) -> (String, String) {
    let Some(project_path) = project_path else {
        let title = item.tab_content_text(0, cx).to_string();
        return (title.clone(), title);
    };
    let std_path = project_path.path.as_std_path();
    let file_name = std_path
        .file_name()
        .map(|file_name| file_name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty());
    let path = std_path.to_string_lossy().into_owned();
    match file_name {
        Some(file_name) => (file_name, path),
        None => {
            let tab_text = item.tab_content_text(0, cx).to_string();
            let sort_path = if path.is_empty() {
                tab_text.clone()
            } else {
                path
            };
            (tab_text, sort_path)
        }
    }
}

/// Resolves the path passed to `FileIcons::get_icon` for an open editor row.
/// Single-file worktrees have an empty relative path, so fall back to the live
/// tab title (or cached `sort_file_name`) when it yields a non-empty file name.
pub(super) fn open_editor_icon_path<'a>(
    project_path: Option<&'a ProjectPath>,
    title: &'a str,
    sort_file_name: &'a str,
) -> Option<&'a Path> {
    let std_path = project_path?.path.as_std_path();
    if std_path.file_name().is_some_and(|name| !name.is_empty()) {
        return Some(std_path);
    }
    [title, sort_file_name].into_iter().find_map(|candidate| {
        let candidate_path = Path::new(candidate);
        candidate_path
            .file_name()
            .is_some_and(|name| !name.is_empty())
            .then_some(candidate_path)
    })
}

/// Collects the `(item_id, sort_file_name, sort_path)` keys for every
/// open-editor item in `pane`, in pane tab order.
pub(super) fn collect_pane_open_editor_keys(
    pane: &Pane,
    cx: &App,
) -> Vec<(EntityId, String, String)> {
    pane.items()
        .filter_map(|item| {
            if !is_open_editor_item(item.as_ref(), cx) {
                return None;
            }
            let project_path = item.project_path(cx);
            let (sort_file_name, sort_path) =
                open_editor_sort_keys(item.as_ref(), project_path.as_ref(), cx);
            Some((item.item_id(), sort_file_name, sort_path))
        })
        .collect()
}

/// Collects every open editor across all panes and, when asked to, orders them
/// by file name with the full path as a tie-breaker for same-named files in
/// different directories. `PaneOrder` keeps the panes' tab order.
pub(super) fn collect_open_editors(
    workspace: &Workspace,
    sort_order: ProjectPanelOpenEditorSortOrder,
    cx: &App,
) -> Vec<OpenEditorEntry> {
    let mut entries = Vec::new();
    for pane in workspace.panes() {
        let pane_ref = pane.read(cx);
        for item in pane_ref.items() {
            // Multibuffers and other synthetic items do not map to a single
            // editor and are therefore excluded.
            if !is_open_editor_item(item.as_ref(), cx) {
                continue;
            }
            let project_path = item.project_path(cx);
            let (sort_file_name, sort_path) =
                open_editor_sort_keys(item.as_ref(), project_path.as_ref(), cx);
            entries.push(OpenEditorEntry {
                item_id: item.item_id(),
                pane: pane.downgrade(),
                sort_file_name,
                sort_path,
                disambiguation_dir: None,
            });
        }
    }
    if sort_order == ProjectPanelOpenEditorSortOrder::Alphabetical {
        entries.sort_by(|a, b| {
            compare_open_editor_keys(
                (a.sort_file_name.as_str(), a.sort_path.as_str()),
                (b.sort_file_name.as_str(), b.sort_path.as_str()),
            )
        });
    }
    assign_disambiguation_dirs(&mut entries);
    entries
}

/// Fills in `disambiguation_dir` for every entry whose file name is shared with
/// another open editor, so that same-named files can be told apart without
/// expanding the path of uniquely-named ones.
pub(super) fn assign_disambiguation_dirs(entries: &mut [OpenEditorEntry]) {
    let mut name_counts: HashMap<&str, usize> = HashMap::default();
    for entry in entries.iter() {
        *name_counts.entry(entry.sort_file_name.as_str()).or_insert(0) += 1;
    }
    // Collect the duplicated names into an owned set first, so the immutable
    // borrow of `entries` held by `name_counts` ends before the mutable pass.
    let duplicate_names: HashSet<String> = name_counts
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|(name, _)| name.to_string())
        .collect();
    for entry in entries.iter_mut() {
        if duplicate_names.contains(entry.sort_file_name.as_str()) {
            entry.disambiguation_dir = parent_dir_label(&entry.sort_path);
        }
    }
}

/// The parent directory of `path`, rendered for display, or `None` when the
/// path has no directory component worth showing.
pub(super) fn parent_dir_label(path: &str) -> Option<SharedString> {
    let parent = Path::new(path).parent()?.to_string_lossy().into_owned();
    (!parent.is_empty() && parent != ".").then_some(SharedString::from(parent))
}

/// Whether the section should be split into per-pane groups. Grouping only
/// makes sense while rows keep their pane order; an alphabetically sorted list
/// interleaves panes and would produce a header per row.
pub(super) fn should_group_open_editors(
    entries: &[OpenEditorEntry],
    sort_order: ProjectPanelOpenEditorSortOrder,
) -> bool {
    sort_order == ProjectPanelOpenEditorSortOrder::PaneOrder
        && pane_count_with_open_editors(entries) > 1
}

/// The number of distinct panes represented by `entries`.
pub(super) fn pane_count_with_open_editors(entries: &[OpenEditorEntry]) -> usize {
    let mut pane_ids: HashSet<EntityId> = HashSet::default();
    for entry in entries.iter() {
        pane_ids.insert(entry.pane.entity_id());
    }
    pane_ids.len()
}

/// 1-based number of the pane group `entry` belongs to, counting distinct panes
/// in the order they first appear in `entries`. Used to label rows and their
/// context menus so a within-group action is never mistaken for a global one.
pub(super) fn pane_group_number(entries: &[OpenEditorEntry], entry: &OpenEditorEntry) -> usize {
    let mut group_numbers: HashMap<EntityId, usize> = HashMap::default();
    let mut next_number = 1;
    for candidate in entries.iter() {
        let pane_id = candidate.pane.entity_id();
        if group_numbers.insert(pane_id, next_number).is_none() {
            next_number += 1;
        }
    }
    // Total lookup: an entry whose pane left the workspace keeps its previous
    // group number rather than panicking the context menu.
    group_numbers
        .get(&entry.pane.entity_id())
        .copied()
        .unwrap_or(1)
}

/// Flattens `entries` into the rows the virtualized list renders, inserting a
/// `Group N` header before each run of rows from the same pane. Grouping is
/// only requested while entries keep their pane order, so a pane's rows are
/// always contiguous.
pub(super) fn build_open_editor_rows(
    entries: &[OpenEditorEntry],
    grouped: bool,
) -> Vec<OpenEditorVirtualRow> {
    if !grouped {
        return entries
            .iter()
            .map(|entry| OpenEditorVirtualRow::Editor(entry.clone()))
            .collect();
    }

    let mut runs: Vec<usize> = Vec::new();
    let mut current_pane: Option<EntityId> = None;
    for entry in entries {
        let pane_id = entry.pane.entity_id();
        if current_pane != Some(pane_id) {
            current_pane = Some(pane_id);
            runs.push(0);
        }
        *runs.last_mut().unwrap() += 1;
    }

    let mut rows = Vec::with_capacity(entries.len());
    let mut next_entry = 0;
    for (index, item_count) in runs.into_iter().enumerate() {
        rows.push(OpenEditorVirtualRow::Group {
            pane_number: index + 1,
            item_count,
        });
        for _ in 0..item_count {
            let entry = entries[next_entry].clone();
            next_entry += 1;
            rows.push(OpenEditorVirtualRow::Editor(entry));
        }
    }
    rows
}

/// Orders open editors by file name first and then by full path, so that
/// same-named files from different directories have a stable relative order.
/// Uses the same case-insensitive natural ordering as the project tree.
pub(super) fn compare_open_editor_keys(a: (&str, &str), b: (&str, &str)) -> Ordering {
    paths::natural_sort(a.0, b.0).then_with(|| paths::natural_sort(a.1, b.1))
}

/// Drops subscriptions whose item no longer exists, returning how many were
/// removed. Pruning against the full set of live items (rather than reacting
/// to individual `ItemRemoved` events) is also what cleans up after a pane is
/// removed, since pane removal does not emit per-item events.
pub(super) fn retain_live_subscriptions<K, V>(
    subscriptions: &mut HashMap<K, V>,
    live_item_ids: &HashSet<K>,
) -> usize
where
    K: Eq + std::hash::Hash,
{
    let removed = subscriptions.len();
    subscriptions.retain(|item_id, _| live_item_ids.contains(item_id));
    removed - subscriptions.len()
}

/// Finds the live item handle for an entry within its owning pane, if both
/// still exist. The handle is cloned out of the pane so callers can use it
/// without holding a borrow while mutating the workspace or app.
pub(super) fn find_item_handle(cx: &App, entry: &OpenEditorEntry) -> Option<Box<dyn ItemHandle>> {
    let pane = entry.pane.upgrade()?;
    pane.read(cx)
        .items()
        .find(|item| item.item_id() == entry.item_id)
        .map(|item| item.boxed_clone())
}

/// Reads the current display state of one open editor row directly from its
/// item and owning pane. Returns `None` if the item or its pane went away.
pub(super) fn open_editor_row_info(
    workspace: &Workspace,
    cx: &App,
    entry: &OpenEditorEntry,
) -> Option<OpenEditorRowInfo> {
    let pane = entry.pane.upgrade()?;
    let pane_ref = pane.read(cx);
    let item = pane_ref
        .items()
        .find(|item| item.item_id() == entry.item_id)?;
    Some(OpenEditorRowInfo {
        title: item.tab_content_text(0, cx),
        project_path: item.project_path(cx),
        is_dirty: item.is_dirty(cx),
        has_deleted_file: item.has_deleted_file(cx),
        is_preview: pane_ref.is_active_preview_item(entry.item_id),
        is_active: workspace
            .active_item(cx)
            .is_some_and(|active_item| active_item.item_id() == entry.item_id),
    })
}

/// Activates the editor referenced by `entry`, focusing its pane. A no-op if
/// the item no longer exists.
pub(super) fn activate_open_editor(
    entry: &OpenEditorEntry,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(item) = find_item_handle(cx, entry) else {
        return;
    };
    workspace.activate_item(item.as_ref(), true, true, window, cx);
}

/// Closes the editor referenced by `entry` through its pane, honoring unsaved
/// changes via [`SaveIntent::Close`]. A no-op if the pane went away.
pub(super) fn close_open_editor(entry: &OpenEditorEntry, window: &mut Window, cx: &mut App) {
    let Some(pane) = entry.pane.upgrade() else {
        return;
    };
    pane.update(cx, |pane, cx| {
        pane.close_item_by_id(entry.item_id, SaveIntent::Close, window, cx)
            .detach_and_log_err(cx);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        AppContext as _, BorrowAppContext as _, Entity, Modifiers, TestAppContext,
        VisualTestContext,
    };
    use project::{FakeFs, Project, WorktreeId};
    use serde_json::json;
    use settings::{
        ActivateOnClose, ProjectPanelOpenEditorSortOrder, SettingsStore, SplicingVec,
    };
    use util::{path, rel_path::rel_path};
    use workspace::{
        AppState, MultiWorkspace, SplitDirection, Workspace,
        item::{
            ItemBufferKind,
            test::{TestItem, TestProjectItem},
        },
    };

    use crate::ProjectPanel;

    fn init_open_editors_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let app_state = AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
            workspace::init(app_state, cx);

            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    let project_panel = settings.project_panel.get_or_insert_default();
                    project_panel.auto_fold_dirs = Some(false);
                    project_panel.auto_reveal_entries = Some(false);
                    // The section is off by default; every test below is about the
                    // section itself, so turn it on. Alphabetical ordering keeps the
                    // existing name-order assertions stable; `PaneOrder` is covered
                    // by its own test.
                    project_panel.open_editors = Some(true);
                    project_panel.open_editors_sort_order =
                        Some(ProjectPanelOpenEditorSortOrder::Alphabetical);
                    settings.project.worktree.file_scan_exclusions =
                        Some(SplicingVec::from(Vec::new()));
                    settings.project.worktree.file_scan_depth = Some(0);
                });
            });
        });
    }

    async fn setup_open_editors_test(
        tree: serde_json::Value,
        add_panel: bool,
        cx: &mut TestAppContext,
    ) -> (
        Entity<Project>,
        Entity<Workspace>,
        Entity<ProjectPanel>,
        WorktreeId,
        VisualTestContext,
    ) {
        init_open_editors_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/src"), tree).await;
        let project = Project::test(fs, [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("window is open");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = ProjectPanel::new(workspace, window, cx);
            if add_panel {
                workspace.add_panel(panel.clone(), window, cx);
                workspace.open_panel::<ProjectPanel>(window, cx);
            }
            panel
        });
        cx.run_until_parked();
        let worktree_id = root_worktree_id(&project, &mut cx);
        (project, workspace, panel, worktree_id, cx)
    }

    fn root_worktree_id(project: &Entity<Project>, cx: &mut VisualTestContext) -> WorktreeId {
        project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .next()
                .map(|worktree| worktree.read(cx).id())
                .expect("root worktree exists")
        })
    }

    fn open_file(
        workspace: &Entity<Workspace>,
        worktree_id: WorktreeId,
        file_path: &str,
        allow_preview: bool,
        cx: &mut VisualTestContext,
    ) {
        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .open_path_preview(
                    ProjectPath {
                        worktree_id,
                        path: rel_path(file_path).into(),
                    },
                    None,
                    true,
                    allow_preview,
                    true,
                    window,
                    cx,
                )
                .detach_and_log_err(cx);
        });
        cx.run_until_parked();
    }

    #[test]
    fn test_compare_open_editor_keys() {
        use std::cmp::Ordering::*;

        assert_eq!(
            compare_open_editor_keys(("alpha.rs", "/src/alpha.rs"), ("beta.rs", "/src/beta.rs")),
            Less
        );
        // Same file name: the full path breaks the tie.
        assert_eq!(
            compare_open_editor_keys(
                ("same.rs", "/src/dir_b/same.rs"),
                ("same.rs", "/src/dir_a/same.rs")
            ),
            Greater
        );
        assert_eq!(
            compare_open_editor_keys(
                ("same.rs", "/src/dir_a/same.rs"),
                ("same.rs", "/src/dir_a/same.rs")
            ),
            Equal
        );
        // Case-insensitive natural ordering, matching the project tree.
        assert_eq!(
            compare_open_editor_keys(("Zed.rs", "/src/Zed.rs"), ("alpha.rs", "/src/alpha.rs")),
            Greater
        );
        assert_eq!(
            compare_open_editor_keys(
                ("file2.rs", "/src/file2.rs"),
                ("file10.rs", "/src/file10.rs")
            ),
            Less
        );
    }

    #[test]
    fn test_retain_live_subscriptions() {
        let mut subscriptions: HashMap<String, ()> = HashMap::default();
        subscriptions.insert("a".to_string(), ());
        subscriptions.insert("b".to_string(), ());
        subscriptions.insert("c".to_string(), ());

        let live_item_ids: HashSet<String> =
            ["a".to_string(), "c".to_string()].into_iter().collect();
        let removed = retain_live_subscriptions(&mut subscriptions, &live_item_ids);

        assert_eq!(removed, 1);
        assert_eq!(subscriptions.len(), 2);
        assert!(subscriptions.contains_key("a"));
        assert!(subscriptions.contains_key("c"));
        assert!(!subscriptions.contains_key("b"));
    }

    #[gpui::test]
    async fn test_collect_filters_non_file_items_and_sorts(cx: &mut TestAppContext) {
        let (_project, workspace, panel, worktree_id, mut cx) = setup_open_editors_test(
            json!({
                "zeta.rs": "",
                "alpha.rs": "",
                "sub": { "mid.rs": "" },
                "dir_a": { "same.rs": "" },
                "dir_b": { "same.rs": "" },
            }),
            false,
            cx,
        )
        .await;
        let cx = &mut cx;
        open_file(&workspace, worktree_id, "zeta.rs", false, cx);
        open_file(&workspace, worktree_id, "alpha.rs", false, cx);
        open_file(&workspace, worktree_id, "sub/mid.rs", false, cx);
        open_file(&workspace, worktree_id, "dir_a/same.rs", false, cx);
        open_file(&workspace, worktree_id, "dir_b/same.rs", false, cx);

        let multibuffer_item_id = {
            let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
            let mut item_id = None;
            pane.update_in(cx, |pane, window, cx| {
                let item =
                    cx.new(|cx| TestItem::new(cx).with_buffer_kind(ItemBufferKind::Multibuffer));
                item_id = Some(item.entity_id());
                pane.add_item(Box::new(item), false, false, None, window, cx);
            });
            item_id.unwrap()
        };
        cx.run_until_parked();

        panel.update_in(cx, |panel, _, _cx| {
            let names: Vec<&str> = panel
                .open_editors
                .iter()
                .map(|entry| entry.sort_file_name.as_str())
                .collect();
            assert_eq!(
                names,
                ["alpha.rs", "mid.rs", "same.rs", "same.rs", "zeta.rs"]
            );
            assert!(
                !panel
                    .open_editors
                    .iter()
                    .any(|entry| entry.item_id == multibuffer_item_id),
                "multibuffer items must not show up as open editors"
            );
            assert_eq!(
                panel.open_editor_subscriptions.len(),
                5,
                "there must be exactly one subscription per file item"
            );

            let same_paths: Vec<&str> = panel
                .open_editors
                .iter()
                .filter(|entry| entry.sort_file_name == "same.rs")
                .map(|entry| entry.sort_path.as_str())
                .collect();
            assert_eq!(same_paths.len(), 2);
            assert!(same_paths[0].contains("dir_a"));
            assert!(same_paths[1].contains("dir_b"));
        });

        let collected =
            workspace.read_with(cx, |workspace, cx| collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        ));
        assert_eq!(collected.len(), 5);
    }

    #[gpui::test]
    async fn test_activate_and_close_open_editor(cx: &mut TestAppContext) {
        let (_project, workspace, panel, worktree_id, mut cx) =
            setup_open_editors_test(json!({ "alpha.rs": "", "beta.rs": "" }), false, cx).await;
        let cx = &mut cx;
        open_file(&workspace, worktree_id, "alpha.rs", false, cx);
        open_file(&workspace, worktree_id, "beta.rs", false, cx);

        let entries = workspace.read_with(cx, |workspace, cx| collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        ));
        assert_eq!(entries.len(), 2);
        let alpha = entries
            .iter()
            .find(|entry| entry.sort_file_name == "alpha.rs")
            .unwrap()
            .clone();
        let beta = entries
            .iter()
            .find(|entry| entry.sort_file_name == "beta.rs")
            .unwrap()
            .clone();

        let active_item_id = workspace.read_with(cx, |workspace, cx| {
            workspace.active_item(cx).map(|item| item.item_id())
        });
        assert_eq!(active_item_id, Some(beta.item_id), "beta was opened last");

        workspace.update_in(cx, |workspace, window, cx| {
            activate_open_editor(&alpha, workspace, window, cx);
        });
        cx.run_until_parked();

        let active_item_id = workspace.read_with(cx, |workspace, cx| {
            workspace.active_item(cx).map(|item| item.item_id())
        });
        assert_eq!(active_item_id, Some(alpha.item_id));

        panel.update_in(cx, |panel, _, _cx| {
            assert_eq!(panel.open_editors.len(), 2);
            assert_eq!(panel.open_editor_subscriptions.len(), 2);
        });

        workspace.update_in(cx, |_workspace, window, cx| {
            close_open_editor(&beta, window, cx);
        });
        cx.run_until_parked();

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.items_len(), 1);
        });

        panel.update_in(cx, |panel, _, _cx| {
            assert_eq!(panel.open_editors.len(), 1);
            assert_eq!(panel.open_editors[0].item_id, alpha.item_id);
            assert_eq!(panel.open_editor_subscriptions.len(), 1);
            assert!(panel.open_editor_subscriptions.contains_key(&alpha.item_id));
        });
    }

    #[gpui::test]
    async fn test_row_info_reads_live_state(cx: &mut TestAppContext) {
        let (_project, workspace, _panel, worktree_id, mut cx) = setup_open_editors_test(
            json!({ "preview.rs": "", "plain.rs": "", "other.rs": "" }),
            false,
            cx,
        )
        .await;
        let cx = &mut cx;
        open_file(&workspace, worktree_id, "preview.rs", true, cx);

        let preview_entry = workspace.read_with(cx, |workspace, cx| {
            collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        )
                .into_iter()
                .find(|entry| entry.sort_file_name == "preview.rs")
                .unwrap()
        });
        let info = workspace
            .read_with(cx, |workspace, cx| {
                open_editor_row_info(workspace, cx, &preview_entry)
            })
            .unwrap();
        assert!(info.is_preview);
        assert!(info.is_active);
        assert!(!info.is_dirty);
        assert!(!info.has_deleted_file);
        assert!(info.title.to_string().ends_with("preview.rs"));

        open_file(&workspace, worktree_id, "plain.rs", false, cx);

        let entries = workspace.read_with(cx, |workspace, cx| collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        ));
        let plain = entries
            .iter()
            .find(|entry| entry.sort_file_name == "plain.rs")
            .unwrap()
            .clone();
        let preview = entries
            .iter()
            .find(|entry| entry.sort_file_name == "preview.rs")
            .unwrap()
            .clone();

        let plain_info = workspace
            .read_with(cx, |workspace, cx| {
                open_editor_row_info(workspace, cx, &plain)
            })
            .unwrap();
        assert!(!plain_info.is_preview);
        assert!(plain_info.is_active);

        let preview_info = workspace
            .read_with(cx, |workspace, cx| {
                open_editor_row_info(workspace, cx, &preview)
            })
            .unwrap();
        assert!(!preview_info.is_active);
        assert!(
            preview_info.is_preview,
            "opening a regular editor keeps the existing preview tab marked as preview"
        );

        // Opening another preview replaces the previous preview tab.
        open_file(&workspace, worktree_id, "other.rs", true, cx);
        let entries = workspace.read_with(cx, |workspace, cx| collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        ));
        assert!(
            !entries
                .iter()
                .any(|entry| entry.sort_file_name == "preview.rs"),
            "opening a new preview should replace the previous preview tab"
        );
        let other = entries
            .iter()
            .find(|entry| entry.sort_file_name == "other.rs")
            .unwrap()
            .clone();
        let other_info = workspace
            .read_with(cx, |workspace, cx| {
                open_editor_row_info(workspace, cx, &other)
            })
            .unwrap();
        assert!(other_info.is_preview);
        assert!(other_info.is_active);
    }

    #[gpui::test]
    async fn test_pane_removed_prunes_open_editor_subscriptions(cx: &mut TestAppContext) {
        let (_project, workspace, panel, worktree_id, mut cx) =
            setup_open_editors_test(json!({ "alpha.rs": "", "beta.rs": "" }), false, cx).await;
        let cx = &mut cx;
        open_file(&workspace, worktree_id, "alpha.rs", false, cx);

        // Split off an empty pane and open beta only in that pane.
        let new_pane = workspace.update_in(cx, |workspace, window, cx| {
            let active_pane = workspace.active_pane().clone();
            workspace.split_pane(active_pane, SplitDirection::Right, window, cx)
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .open_path_preview(
                    ProjectPath {
                        worktree_id,
                        path: rel_path("beta.rs").into(),
                    },
                    Some(new_pane.downgrade()),
                    true,
                    false,
                    true,
                    window,
                    cx,
                )
                .detach_and_log_err(cx);
        });
        cx.run_until_parked();

        assert_eq!(
            workspace.read_with(cx, |workspace, _| workspace.panes().len()),
            2
        );
        panel.update_in(cx, |panel, _, _cx| {
            assert_eq!(panel.open_editors.len(), 2);
            assert_eq!(panel.open_editor_subscriptions.len(), 2);
        });

        let beta = workspace
            .read_with(cx, |workspace, cx| collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        ))
            .into_iter()
            .find(|entry| entry.sort_file_name == "beta.rs")
            .expect("beta should be an open editor");

        // Closing the only item in the split pane removes that pane, which emits
        // `PaneRemoved` without per-item events; the panel must still prune beta's
        // subscription.
        workspace.update_in(cx, |_workspace, window, cx| {
            close_open_editor(&beta, window, cx);
        });
        cx.run_until_parked();

        let live_items = workspace.read_with(cx, |workspace, cx| {
            (
                workspace.panes().len(),
                workspace.items(cx).count(),
                collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        ),
            )
        });
        assert_eq!(live_items.0, 1, "the emptied split pane should be removed");
        assert_eq!(live_items.1, 1);
        assert_eq!(live_items.2.len(), 1);
        assert_eq!(live_items.2[0].sort_file_name, "alpha.rs");

        panel.update_in(cx, |panel, _, _cx| {
            assert_eq!(panel.open_editors.len(), 1);
            assert_eq!(panel.open_editors[0].sort_file_name, "alpha.rs");
            assert_eq!(panel.open_editor_subscriptions.len(), 1);
            assert!(!panel.open_editor_subscriptions.contains_key(&beta.item_id));
            assert!(
                panel
                    .open_editor_subscriptions
                    .contains_key(&live_items.2[0].item_id)
            );
        });
    }

    #[gpui::test]
    async fn test_dirty_close_prompts_then_prunes_open_editor(cx: &mut TestAppContext) {
        let (project, workspace, panel, worktree_id, mut cx) =
            setup_open_editors_test(json!({ "dirty.rs": "hello\n" }), false, cx).await;
        let cx = &mut cx;
        open_file(&workspace, worktree_id, "dirty.rs", false, cx);

        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("dirty.rs")), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "changed ")], None, cx);
        });
        cx.run_until_parked();

        let entry = workspace
            .read_with(cx, |workspace, cx| collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        ))
            .into_iter()
            .find(|entry| entry.sort_file_name == "dirty.rs")
            .expect("dirty file should be listed");
        let info = workspace
            .read_with(cx, |workspace, cx| {
                open_editor_row_info(workspace, cx, &entry)
            })
            .unwrap();
        assert!(info.is_dirty, "edit should mark the editor dirty");

        // Closing a dirty editor via the × path prompts; cancelling keeps it open.
        workspace.update_in(cx, |_workspace, window, cx| {
            close_open_editor(&entry, window, cx);
        });
        cx.run_until_parked();
        assert!(
            cx.has_pending_prompt(),
            "dirty close should ask for confirmation"
        );
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 1);
        panel.update_in(cx, |panel, _, _cx| {
            assert_eq!(panel.open_editors.len(), 1);
            assert_eq!(panel.open_editor_subscriptions.len(), 1);
        });

        // Confirming discard closes the editor and prunes its subscription.
        workspace.update_in(cx, |_workspace, window, cx| {
            close_open_editor(&entry, window, cx);
        });
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Don't Save");
        cx.run_until_parked();

        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 0);
        panel.update_in(cx, |panel, _, _cx| {
            assert!(panel.open_editors.is_empty());
            assert!(panel.open_editor_subscriptions.is_empty());
        });
    }

    #[gpui::test]
    async fn test_open_editors_section_renders_and_collapses(cx: &mut TestAppContext) {
        let (_project, workspace, panel, worktree_id, mut cx) =
            setup_open_editors_test(json!({ "alpha.rs": "ONE\n" }), true, cx).await;
        let cx = &mut cx;
        cx.update(|window, cx| window.draw(cx).clear(cx));

        assert!(
            cx.debug_bounds("open-editors-header").is_none(),
            "Open Editors section must be hidden when no editors are open"
        );

        open_file(&workspace, worktree_id, "alpha.rs", false, cx);
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let header = cx
            .debug_bounds("open-editors-header")
            .expect("Open Editors section should render once an editor is open");
        assert!(cx.debug_bounds("open-editor-row-0").is_some());

        cx.simulate_click(header.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        panel.update_in(cx, |panel, _, _cx| {
            assert!(panel.open_editors_collapsed);
            assert_eq!(panel.open_editors.len(), 1);
        });
        assert!(
            cx.debug_bounds("open-editor-row-0").is_none(),
            "collapsed section must hide rows"
        );
        assert!(
            cx.debug_bounds("open-editors-header").is_some(),
            "collapsed section must keep its header"
        );

        let header = cx.debug_bounds("open-editors-header").unwrap();
        cx.simulate_click(header.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        panel.update_in(cx, |panel, _, _cx| {
            assert!(!panel.open_editors_collapsed);
        });
        assert!(cx.debug_bounds("open-editor-row-0").is_some());
    }

    #[gpui::test]
    async fn test_open_editor_row_click_activates_and_close_button_closes(cx: &mut TestAppContext) {
        let (_project, workspace, panel, worktree_id, mut cx) = setup_open_editors_test(
            json!({ "alpha.rs": "", "beta.rs": "", "gamma.rs": "" }),
            true,
            cx,
        )
        .await;
        let cx = &mut cx;
        // `Neighbour` makes leaked activation detectable: if clicking beta's close
        // button also activated beta, closing beta would then activate gamma instead
        // of leaving alpha active.
        cx.update(|_window, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.tabs.get_or_insert_default().activate_on_close =
                        Some(ActivateOnClose::Neighbour);
                });
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        open_file(&workspace, worktree_id, "alpha.rs", false, cx);
        open_file(&workspace, worktree_id, "beta.rs", false, cx);
        open_file(&workspace, worktree_id, "gamma.rs", false, cx);
        crate::project_panel_tests::select_path(&panel, "src/beta.rs", cx);
        let tree_selection = panel.read_with(cx, |panel, _| panel.selection);
        assert!(tree_selection.is_some());
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // Rows are sorted by file name: alpha is row 0, beta is row 1.
        let alpha_row = cx
            .debug_bounds("open-editor-row-0")
            .expect("alpha row should render");
        cx.simulate_click(alpha_row.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.selection),
            tree_selection,
            "activating an open editor must not change the project tree selection"
        );

        let active_title = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .map(|item| item.tab_content_text(0, cx).to_string())
        });
        assert!(
            active_title
                .as_deref()
                .is_some_and(|title| title.ends_with("alpha.rs")),
            "clicking a row should activate that editor, got {active_title:?}"
        );

        // The close button is shown on hover; click it and expect beta to close
        // without becoming active. With `Neighbour` activation, a leaked row
        // activation would make gamma active when beta closes.
        let beta_row = cx
            .debug_bounds("open-editor-row-1")
            .expect("beta row should render");
        cx.simulate_mouse_move(beta_row.center(), None, Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let close_button = cx
            .debug_bounds("open-editor-close-1")
            .expect("close button should render on hover");
        cx.simulate_click(close_button.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 2);
        let active_title_after_close = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .map(|item| item.tab_content_text(0, cx).to_string())
        });
        assert!(
            active_title_after_close
                .as_deref()
                .is_some_and(|title| title.ends_with("alpha.rs")),
            "clicking the close button must not also activate the row, got {active_title_after_close:?}"
        );
        panel.update_in(cx, |panel, _, _cx| {
            assert_eq!(panel.open_editors.len(), 2);
            let names: Vec<&str> = panel
                .open_editors
                .iter()
                .map(|entry| entry.sort_file_name.as_str())
                .collect();
            assert_eq!(names, ["alpha.rs", "gamma.rs"]);
            assert_eq!(panel.open_editor_subscriptions.len(), 2);
        });
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.selection),
            tree_selection,
            "closing an open editor must not change the project tree selection"
        );
    }

    #[gpui::test]
    async fn test_open_editors_refresh_on_item_update_tab(cx: &mut TestAppContext) {
        let (project, workspace, panel, worktree_id, mut cx) =
            setup_open_editors_test(json!({ "alpha.rs": "hello\n" }), false, cx).await;
        let cx = &mut cx;
        open_file(&workspace, worktree_id, "alpha.rs", false, cx);

        let notify_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let notify_count_for_callback = notify_count.clone();
        let _subscription = cx.cx.update(|cx| {
            cx.observe(&panel, move |_, _| {
                notify_count_for_callback.set(notify_count_for_callback.get() + 1);
            })
        });
        cx.run_until_parked();
        let baseline = notify_count.get();

        // Dirtying the editor emits `ItemEvent::UpdateTab`; the panel must
        // re-sync and notify so the dirty indicator updates.
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("alpha.rs")), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "changed ")], None, cx);
        });
        cx.run_until_parked();

        assert!(
            notify_count.get() > baseline,
            "UpdateTab from the open editor should re-sync and notify the panel"
        );
        let info = workspace
            .read_with(cx, |workspace, cx| {
                let entry = collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        )
                    .into_iter()
                    .find(|entry| entry.sort_file_name == "alpha.rs")
                    .expect("alpha should be listed");
                open_editor_row_info(workspace, cx, &entry)
            })
            .expect("row info should resolve");
        assert!(info.is_dirty);
    }

    #[gpui::test]
    async fn test_activate_open_editor_in_other_pane(cx: &mut TestAppContext) {
        let (_project, workspace, _panel, worktree_id, mut cx) =
            setup_open_editors_test(json!({ "alpha.rs": "", "beta.rs": "" }), true, cx).await;
        let cx = &mut cx;
        open_file(&workspace, worktree_id, "alpha.rs", false, cx);
        let first_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let second_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(first_pane.clone(), SplitDirection::Right, window, cx)
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .open_path_preview(
                    ProjectPath {
                        worktree_id,
                        path: rel_path("beta.rs").into(),
                    },
                    Some(second_pane.downgrade()),
                    true,
                    false,
                    true,
                    window,
                    cx,
                )
                .detach_and_log_err(cx);
        });
        cx.run_until_parked();

        let entries = workspace.read_with(cx, |workspace, cx| collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        ));
        assert_eq!(entries.len(), 2);
        let alpha = entries
            .iter()
            .find(|entry| entry.sort_file_name == "alpha.rs")
            .unwrap()
            .clone();
        let beta = entries
            .iter()
            .find(|entry| entry.sort_file_name == "beta.rs")
            .unwrap()
            .clone();
        assert_eq!(
            workspace.read_with(cx, |workspace, _| workspace.active_pane().clone()),
            second_pane
        );

        cx.update(|window, cx| window.draw(cx).clear(cx));
        let alpha_row = cx
            .debug_bounds("open-editor-row-0")
            .expect("alpha row should render");
        cx.simulate_click(alpha_row.center(), Modifiers::none());
        cx.run_until_parked();

        assert_eq!(
            workspace.read_with(cx, |workspace, _| workspace.active_pane().clone()),
            first_pane,
            "clicking alpha's row must activate the pane that owns it"
        );
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| {
                workspace.active_item(cx).map(|item| item.item_id())
            }),
            Some(alpha.item_id)
        );
        let (alpha_info, beta_info) = workspace.read_with(cx, |workspace, cx| {
            (
                open_editor_row_info(workspace, cx, &alpha).unwrap(),
                open_editor_row_info(workspace, cx, &beta).unwrap(),
            )
        });
        assert!(alpha_info.is_active);
        assert!(!beta_info.is_active);
    }

    #[gpui::test]
    async fn test_open_editor_row_updates_on_rename(cx: &mut TestAppContext) {
        let (project, workspace, panel, worktree_id, mut cx) =
            setup_open_editors_test(json!({ "alpha.rs": "hello\n" }), false, cx).await;
        let cx = &mut cx;
        open_file(&workspace, worktree_id, "alpha.rs", false, cx);

        let notify_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let notify_count_for_callback = notify_count.clone();
        let _subscription = cx.cx.update(|cx| {
            cx.observe(&panel, move |_, _| {
                notify_count_for_callback.set(notify_count_for_callback.get() + 1);
            })
        });
        cx.run_until_parked();
        let baseline = notify_count.get();

        let (entry_id, worktree_id) = project.update(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().unwrap();
            let worktree = worktree.read(cx);
            let entry = worktree.entry_for_path(rel_path("alpha.rs")).unwrap();
            (entry.id, worktree.id())
        });
        project
            .update(cx, |project, cx| {
                project.rename_entry(entry_id, (worktree_id, rel_path("renamed.rs")).into(), cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        panel.update_in(cx, |panel, _, _cx| {
            assert_eq!(panel.open_editors.len(), 1);
            assert_eq!(panel.open_editors[0].sort_file_name, "renamed.rs");
            assert!(panel.open_editors[0].sort_path.ends_with("renamed.rs"));
            assert_eq!(panel.open_editor_subscriptions.len(), 1);
        });
        let info = workspace
            .read_with(cx, |workspace, cx| {
                let entry = collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        ).pop().unwrap();
                open_editor_row_info(workspace, cx, &entry)
            })
            .expect("renamed row should resolve");
        assert!(
            info.title.ends_with("renamed.rs"),
            "row title should reflect the rename, got {:?}",
            info.title
        );
        assert!(
            notify_count.get() > baseline,
            "rename should re-sync the open editors section"
        );
    }

    #[gpui::test]
    async fn test_row_info_reports_deleted_file(cx: &mut TestAppContext) {
        let (_project, workspace, panel, worktree_id, mut cx) =
            setup_open_editors_test(json!({ "deleted.rs": "" }), false, cx).await;
        let cx = &mut cx;
        let project_item = cx
            .cx
            .update(|cx| TestProjectItem::new_in_worktree(42, "deleted.rs", worktree_id, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let item_id = pane.update_in(cx, |pane, window, cx| {
            let item = cx.new(|cx| {
                let mut item =
                    TestItem::new(cx).with_project_items(std::slice::from_ref(&project_item));
                item.tab_descriptions = Some(vec!["deleted.rs"]);
                item.set_has_deleted_file(true);
                item
            });
            let item_id = item.entity_id();
            pane.add_item(Box::new(item), false, false, None, window, cx);
            item_id
        });
        cx.run_until_parked();

        panel.update_in(cx, |panel, _, _cx| {
            assert_eq!(panel.open_editors.len(), 1);
            assert_eq!(panel.open_editors[0].item_id, item_id);
            assert_eq!(panel.open_editor_subscriptions.len(), 1);
        });
        let info = workspace
            .read_with(cx, |workspace, cx| {
                let entry = collect_open_editors(
            workspace,
            ProjectPanelOpenEditorSortOrder::Alphabetical,
            cx,
        ).pop().unwrap();
                open_editor_row_info(workspace, cx, &entry)
            })
            .expect("deleted row should resolve");
        assert!(info.has_deleted_file, "row info should report deletion");
        assert_eq!(info.title.as_ref(), "deleted.rs");
    }

    #[gpui::test]
    async fn test_pathless_editor_is_listed_as_an_open_editor(cx: &mut TestAppContext) {
        let (_project, workspace, panel, _worktree_id, mut cx) =
            setup_open_editors_test(json!({ "alpha.rs": "" }), false, cx).await;
        let cx = &mut cx;
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let item_id = pane.update_in(cx, |pane, window, cx| {
            let item = cx.new(|cx| {
                let mut item = TestItem::new(cx);
                item.tab_descriptions = Some(vec!["Untitled-1"]);
                item
            });
            let item_id = item.entity_id();
            pane.add_item(Box::new(item), false, false, None, window, cx);
            item_id
        });
        cx.run_until_parked();

        panel.update_in(cx, |panel, _, _cx| {
            let entry = panel
                .open_editors
                .iter()
                .find(|entry| entry.item_id == item_id)
                .expect("an Untitled editor with no project path must be listed");
            assert_eq!(entry.sort_file_name, "Untitled-1");
            assert_eq!(entry.sort_path, "Untitled-1");
            assert_eq!(
                entry.disambiguation_dir, None,
                "a pathless editor has no parent directory to show"
            );
        });
    }

    #[gpui::test]
    async fn test_duplicate_file_names_get_a_disambiguation_dir(cx: &mut TestAppContext) {
        let (_project, workspace, panel, worktree_id, mut cx) = setup_open_editors_test(
            json!({
                "unique.rs": "",
                "dir_a": { "same.rs": "" },
                "dir_b": { "same.rs": "" },
            }),
            false,
            cx,
        )
        .await;
        let cx = &mut cx;
        open_file(&workspace, worktree_id, "unique.rs", false, cx);
        open_file(&workspace, worktree_id, "dir_a/same.rs", false, cx);
        open_file(&workspace, worktree_id, "dir_b/same.rs", false, cx);
        cx.run_until_parked();

        panel.update_in(cx, |panel, _, _cx| {
            let unique = panel
                .open_editors
                .iter()
                .find(|entry| entry.sort_file_name == "unique.rs")
                .expect("unique.rs listed");
            assert_eq!(
                unique.disambiguation_dir, None,
                "a uniquely named file needs no disambiguation"
            );

            let mut dirs: Vec<String> = panel
                .open_editors
                .iter()
                .filter(|entry| entry.sort_file_name == "same.rs")
                .filter_map(|entry| entry.disambiguation_dir.as_ref().map(|dir| dir.to_string()))
                .collect();
            dirs.sort();
            assert_eq!(dirs, ["dir_a", "dir_b"]);
        });
    }

    #[gpui::test]
    async fn test_open_editors_setting_gates_the_section(cx: &mut TestAppContext) {
        let (_project, workspace, panel, worktree_id, mut cx) =
            setup_open_editors_test(json!({ "alpha.rs": "" }), true, cx).await;
        let cx = &mut cx;
        open_file(&workspace, worktree_id, "alpha.rs", false, cx);
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("open-editors-header").is_some());

        cx.update(|_window, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project_panel.get_or_insert_default().open_editors = Some(false);
                });
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        panel.update_in(cx, |panel, _, _cx| {
            assert!(panel.open_editors.is_empty());
            assert!(panel.open_editor_rows.is_empty());
            assert!(panel.open_editor_subscriptions.is_empty());
        });
        assert!(cx.debug_bounds("open-editors-header").is_none());
    }

    #[gpui::test]
    async fn test_open_editor_rows_group_by_pane_in_pane_order(cx: &mut TestAppContext) {
        let (_project, workspace, panel, worktree_id, mut cx) =
            setup_open_editors_test(json!({ "alpha.rs": "", "beta.rs": "" }), true, cx).await;
        let cx = &mut cx;
        cx.update(|_window, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project_panel.get_or_insert_default().open_editors_sort_order =
                        Some(ProjectPanelOpenEditorSortOrder::PaneOrder);
                });
            });
        });
        open_file(&workspace, worktree_id, "alpha.rs", false, cx);
        let first_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let second_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(first_pane, SplitDirection::Right, window, cx)
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .open_path_preview(
                    ProjectPath {
                        worktree_id,
                        path: rel_path("beta.rs").into(),
                    },
                    Some(second_pane.downgrade()),
                    true,
                    false,
                    true,
                    window,
                    cx,
                )
                .detach_and_log_err(cx);
        });
        cx.run_until_parked();

        let grouping = workspace.read_with(cx, |workspace, cx| {
            let pane_order = collect_open_editors(
                workspace,
                ProjectPanelOpenEditorSortOrder::PaneOrder,
                cx,
            );
            let alphabetical = collect_open_editors(
                workspace,
                ProjectPanelOpenEditorSortOrder::Alphabetical,
                cx,
            );
            (
                pane_count_with_open_editors(&pane_order),
                should_group_open_editors(
                    &pane_order,
                    ProjectPanelOpenEditorSortOrder::PaneOrder,
                ),
                should_group_open_editors(
                    &alphabetical,
                    ProjectPanelOpenEditorSortOrder::Alphabetical,
                ),
                {
                    let mut group_numbers = pane_order
                        .iter()
                        .map(|entry| pane_group_number(&pane_order, entry))
                        .collect::<Vec<_>>();
                    group_numbers.sort();
                    group_numbers
                },
            )
        });
        assert_eq!(grouping.0, 2);
        assert!(grouping.1, "two panes in pane order must be grouped");
        assert!(
            !grouping.2,
            "an alphabetically sorted list interleaves panes and must not be grouped"
        );
        assert_eq!(grouping.3, vec![1, 2]);

        panel.update_in(cx, |panel, _, _cx| {
            assert!(panel.open_editors_grouped);
            let headers = panel
                .open_editor_rows
                .iter()
                .filter(|row| matches!(row, OpenEditorVirtualRow::Group { .. }))
                .count();
            assert_eq!(headers, 2);
            assert_eq!(
                panel.open_editor_rows.len(),
                panel.open_editors.len() + headers
            );
            assert_eq!(
                panel.open_editor_row_indices().len(),
                panel.open_editors.len(),
                "group headers must be skipped by keyboard navigation"
            );
        });
    }

    #[gpui::test]
    async fn test_active_item_changed_only_repaints(cx: &mut TestAppContext) {
        let (_project, workspace, panel, worktree_id, mut cx) =
            setup_open_editors_test(json!({ "alpha.rs": "", "beta.rs": "" }), false, cx).await;
        let cx = &mut cx;
        open_file(&workspace, worktree_id, "alpha.rs", false, cx);
        open_file(&workspace, worktree_id, "beta.rs", false, cx);

        let item_ids_before = panel.read_with(cx, |panel, _| {
            panel
                .open_editors
                .iter()
                .map(|entry| entry.item_id)
                .collect::<Vec<_>>()
        });

        let notify_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let notify_count_for_callback = notify_count.clone();
        let _subscription = cx.cx.update(|cx| {
            cx.observe(&panel, move |_, _| {
                notify_count_for_callback.set(notify_count_for_callback.get() + 1);
            })
        });
        cx.run_until_parked();
        let baseline = notify_count.get();

        let alpha = workspace
            .read_with(cx, |workspace, cx| {
                collect_open_editors(
                    workspace,
                    ProjectPanelOpenEditorSortOrder::Alphabetical,
                    cx,
                )
                .into_iter()
                .find(|entry| entry.sort_file_name == "alpha.rs")
                .expect("alpha listed")
                .clone()
            });
        workspace.update_in(cx, |workspace, window, cx| {
            activate_open_editor(&alpha, workspace, window, cx);
        });
        cx.run_until_parked();

        let item_ids_after = panel.read_with(cx, |panel, _| {
            panel
                .open_editors
                .iter()
                .map(|entry| entry.item_id)
                .collect::<Vec<_>>()
        });
        assert_eq!(
            item_ids_before, item_ids_after,
            "ActiveItemChanged must not rescan or reorder the open editors"
        );
        assert!(
            notify_count.get() > baseline,
            "ActiveItemChanged must still repaint the section"
        );

        // Because active state is read live per row, the repaint alone is enough
        // to move the highlight.
        let (alpha_active, beta_active) = workspace.read_with(cx, |workspace, cx| {
            let entries = collect_open_editors(
                workspace,
                ProjectPanelOpenEditorSortOrder::Alphabetical,
                cx,
            );
            let beta = entries
                .iter()
                .find(|entry| entry.sort_file_name == "beta.rs")
                .expect("beta listed")
                .clone();
            (
                open_editor_row_info(workspace, cx, &alpha).unwrap().is_active,
                open_editor_row_info(workspace, cx, &beta).unwrap().is_active,
            )
        });
        assert!(alpha_active);
        assert!(!beta_active);
    }
}

use collections::HashMap;
use gpui::{App, EntityId, SharedString, TaskExt as _, WeakEntity, Window};
use project::ProjectPath;
use std::{cmp::Ordering, collections::HashSet};
use util::paths;
use workspace::{ItemHandle, Pane, SaveIntent, Workspace};

/// A lightweight reference to a single open editor.
///
/// Deliberately stores no snapshot of the item's title, icon, dirty state or
/// preview state: those are read live from the [`ItemHandle`] and [`Pane`] at
/// render and action time, so a row can never drift from the actual editor
/// state.
#[derive(Clone)]
pub struct OpenEditorEntry {
    pub item_id: EntityId,
    pub pane: WeakEntity<Pane>,
    pub sort_file_name: String,
    pub sort_path: String,
}

/// The live display state of one open editor row, resolved on demand.
pub struct OpenEditorRowInfo {
    pub title: SharedString,
    pub project_path: Option<ProjectPath>,
    pub is_dirty: bool,
    pub has_deleted_file: bool,
    pub is_preview: bool,
    pub is_active: bool,
}

/// Collects every item backed by a single file across all panes, ordered by
/// file name with the full path as a tie-breaker for same-named files in
/// different directories.
pub fn collect_open_editors(workspace: &Workspace, cx: &App) -> Vec<OpenEditorEntry> {
    let mut entries = Vec::new();
    for pane in workspace.panes() {
        let pane_ref = pane.read(cx);
        for item in pane_ref.items() {
            // Multibuffers and other synthetic items do not map to a single
            // file and are therefore excluded.
            let Some(project_path) = item.single_file_project_path(cx) else {
                continue;
            };
            let std_path = project_path.path.as_std_path();
            entries.push(OpenEditorEntry {
                item_id: item.item_id(),
                pane: pane.downgrade(),
                sort_file_name: std_path
                    .file_name()
                    .map(|file_name| file_name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                sort_path: std_path.to_string_lossy().into_owned(),
            });
        }
    }
    entries.sort_by(|a, b| {
        compare_open_editor_keys(
            (a.sort_file_name.as_str(), a.sort_path.as_str()),
            (b.sort_file_name.as_str(), b.sort_path.as_str()),
        )
    });
    entries
}

/// Orders open editors by file name first and then by full path, so that
/// same-named files from different directories have a stable relative order.
/// Uses the same case-insensitive natural ordering as the project tree.
pub fn compare_open_editor_keys(a: (&str, &str), b: (&str, &str)) -> Ordering {
    paths::natural_sort(a.0, b.0).then_with(|| paths::natural_sort(a.1, b.1))
}

/// Drops subscriptions whose item no longer exists, returning how many were
/// removed. Pruning against the full set of live items (rather than reacting
/// to individual `ItemRemoved` events) is also what cleans up after a pane is
/// removed, since pane removal does not emit per-item events.
pub fn retain_live_subscriptions<K, V>(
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

/// Finds the live item handle for an entry, if it still exists. The handle is
/// cloned out of the workspace so callers can use it without holding a borrow
/// of the workspace, which would conflict with the `&mut App` needed to
/// subscribe to item events.
pub fn find_item_handle(
    workspace: &Workspace,
    cx: &App,
    entry: &OpenEditorEntry,
) -> Option<Box<dyn ItemHandle>> {
    workspace
        .items(cx)
        .find(|item| item.item_id() == entry.item_id)
        .map(|item| item.boxed_clone())
}

/// Reads the current display state of one open editor row directly from its
/// item and pane. Returns `None` if the item or its pane went away.
pub fn open_editor_row_info(
    workspace: &Workspace,
    cx: &App,
    entry: &OpenEditorEntry,
) -> Option<OpenEditorRowInfo> {
    let item = find_item_handle(workspace, cx, entry)?;
    let pane = entry.pane.upgrade()?;
    Some(OpenEditorRowInfo {
        title: item.tab_content_text(0, cx),
        project_path: item.project_path(cx),
        is_dirty: item.is_dirty(cx),
        has_deleted_file: item.has_deleted_file(cx),
        is_preview: pane.read(cx).is_active_preview_item(entry.item_id),
        is_active: workspace
            .active_item(cx)
            .is_some_and(|active_item| active_item.item_id() == entry.item_id),
    })
}

/// Activates the editor referenced by `entry`, focusing its pane. A no-op if
/// the item no longer exists.
pub fn activate_open_editor(
    entry: &OpenEditorEntry,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(item) = find_item_handle(workspace, cx, entry) else {
        return;
    };
    workspace.activate_item(item.as_ref(), true, true, window, cx);
}

/// Closes the editor referenced by `entry` through its pane, honoring unsaved
/// changes via [`SaveIntent::Close`]. A no-op if the pane went away.
pub fn close_open_editor(entry: &OpenEditorEntry, window: &mut Window, cx: &mut App) {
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
    use settings::{ActivateOnClose, SettingsStore, SplicingVec};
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
                    settings.project.worktree.file_scan_exclusions =
                        Some(SplicingVec::from(Vec::new()));
                    settings.project.worktree.file_scan_depth = Some(0);
                });
            });
        });
    }

    fn root_worktree_id(project: &Entity<Project>, cx: &mut VisualTestContext) -> WorktreeId {
        project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .next()
                .map(|worktree| worktree.read(cx).id())
                .unwrap()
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
        init_open_editors_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/src"),
            json!({
                "zeta.rs": "",
                "alpha.rs": "",
                "sub": { "mid.rs": "" },
                "dir_a": { "same.rs": "" },
                "dir_b": { "same.rs": "" },
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, ProjectPanel::new);
        cx.run_until_parked();

        let worktree_id = root_worktree_id(&project, cx);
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
            workspace.read_with(cx, |workspace, cx| collect_open_editors(workspace, cx));
        assert_eq!(collected.len(), 5);
    }

    #[gpui::test]
    async fn test_activate_and_close_open_editor(cx: &mut TestAppContext) {
        init_open_editors_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/src"), json!({ "alpha.rs": "", "beta.rs": "" }))
            .await;

        let project = Project::test(fs.clone(), [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, ProjectPanel::new);
        cx.run_until_parked();

        let worktree_id = root_worktree_id(&project, cx);
        open_file(&workspace, worktree_id, "alpha.rs", false, cx);
        open_file(&workspace, worktree_id, "beta.rs", false, cx);

        let entries = workspace.read_with(cx, |workspace, cx| collect_open_editors(workspace, cx));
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
        init_open_editors_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/src"),
            json!({ "preview.rs": "", "plain.rs": "", "other.rs": "" }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);

        let worktree_id = root_worktree_id(&project, cx);
        open_file(&workspace, worktree_id, "preview.rs", true, cx);

        let preview_entry = workspace.read_with(cx, |workspace, cx| {
            collect_open_editors(workspace, cx)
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

        let entries = workspace.read_with(cx, |workspace, cx| collect_open_editors(workspace, cx));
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
        let entries = workspace.read_with(cx, |workspace, cx| collect_open_editors(workspace, cx));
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
        init_open_editors_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/src"), json!({ "alpha.rs": "", "beta.rs": "" }))
            .await;

        let project = Project::test(fs.clone(), [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, ProjectPanel::new);
        cx.run_until_parked();

        let worktree_id = root_worktree_id(&project, cx);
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
            .read_with(cx, |workspace, cx| collect_open_editors(workspace, cx))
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
                collect_open_editors(workspace, cx),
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
        init_open_editors_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/src"), json!({ "dirty.rs": "hello\n" }))
            .await;

        let project = Project::test(fs.clone(), [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, ProjectPanel::new);
        cx.run_until_parked();

        let worktree_id = root_worktree_id(&project, cx);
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
            .read_with(cx, |workspace, cx| collect_open_editors(workspace, cx))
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
        init_open_editors_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/src"), json!({ "alpha.rs": "ONE\n" }))
            .await;

        let project = Project::test(fs.clone(), [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = ProjectPanel::new(workspace, window, cx);
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<ProjectPanel>(window, cx);
            panel
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        assert!(
            cx.debug_bounds("open-editors-header").is_none(),
            "Open Editors section must be hidden when no editors are open"
        );

        let worktree_id = root_worktree_id(&project, cx);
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
        init_open_editors_test(cx);
        // `Neighbour` makes leaked activation detectable: if clicking beta's close
        // button also activated beta, closing beta would then activate gamma instead
        // of leaving alpha active.
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.tabs.get_or_insert_default().activate_on_close =
                        Some(ActivateOnClose::Neighbour);
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/src"),
            json!({ "alpha.rs": "", "beta.rs": "", "gamma.rs": "" }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = ProjectPanel::new(workspace, window, cx);
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<ProjectPanel>(window, cx);
            panel
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let worktree_id = root_worktree_id(&project, cx);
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
        init_open_editors_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/src"), json!({ "alpha.rs": "hello\n" }))
            .await;

        let project = Project::test(fs.clone(), [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, ProjectPanel::new);
        cx.run_until_parked();

        let worktree_id = root_worktree_id(&project, cx);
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
                let entry = collect_open_editors(workspace, cx)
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
        init_open_editors_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/src"), json!({ "alpha.rs": "", "beta.rs": "" }))
            .await;

        let project = Project::test(fs.clone(), [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        workspace.update_in(cx, |workspace, window, cx| {
            let panel = ProjectPanel::new(workspace, window, cx);
            workspace.add_panel(panel, window, cx);
            workspace.open_panel::<ProjectPanel>(window, cx);
        });
        cx.run_until_parked();

        let worktree_id = root_worktree_id(&project, cx);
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

        let entries = workspace.read_with(cx, |workspace, cx| collect_open_editors(workspace, cx));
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
        init_open_editors_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/src"), json!({ "alpha.rs": "hello\n" }))
            .await;

        let project = Project::test(fs.clone(), [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, ProjectPanel::new);
        cx.run_until_parked();

        let worktree_id = root_worktree_id(&project, cx);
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
                let entry = collect_open_editors(workspace, cx).pop().unwrap();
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
        init_open_editors_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/src"), json!({ "deleted.rs": "" }))
            .await;

        let project = Project::test(fs.clone(), [path!("/src").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, ProjectPanel::new);
        cx.run_until_parked();

        let worktree_id = root_worktree_id(&project, cx);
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
                let entry = collect_open_editors(workspace, cx).pop().unwrap();
                open_editor_row_info(workspace, cx, &entry)
            })
            .expect("deleted row should resolve");
        assert!(info.has_deleted_file, "row info should report deletion");
        assert_eq!(info.title.as_ref(), "deleted.rs");
    }
}

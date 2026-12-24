use std::sync::Arc;

use editor::Editor;
use gpui::{
    Action as _, AnyElement, App, AsyncApp, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, IntoElement, ParentElement, Render, Styled, Task, WeakEntity, Window,
    px,
};
use itertools::Itertools;
use project::{TaskContexts, TaskSourceKind, task_store::TaskStore};
use task::ResolvedTask;
use ui::{
    Color, Icon, IconName, IconSize, IconWithIndicator, Indicator, Label, LabelSize, prelude::*,
};
use util::ResultExt;
use workspace::Workspace;

/// A self-driven menu that lists spawnable tasks for the terminal tab bar's
/// "Spawn Task" dropdown. It is owned by the terminal panel and refreshed every
/// time the menu opens; asynchronous candidate loading is guarded by an epoch so
/// stale completions from an earlier open are discarded.
pub struct SpawnTaskMenu {
    workspace: WeakEntity<Workspace>,
    loading: bool,
    tasks: Vec<(TaskSourceKind, ResolvedTask)>,
    epoch: u64,
    focus_handle: FocusHandle,
}

impl SpawnTaskMenu {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        // The menu is hosted in a `PopoverMenu` and receives focus when it
        // opens. Losing focus (clicking outside or switching windows) has to
        // dismiss it, mirroring `ContextMenu`.
        cx.on_blur(&focus_handle, window, |_, _, cx| {
            cx.emit(DismissEvent);
        })
        .detach();
        Self {
            workspace,
            loading: false,
            tasks: Vec::new(),
            epoch: 0,
            focus_handle,
        }
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn task_count(&self) -> usize {
        self.tasks.len()
    }

    /// Starts a fresh candidate load. Each call bumps the epoch; a completion
    /// only writes back if its epoch still matches the current one.
    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.epoch = self.epoch.wrapping_add(1);
        let epoch = self.epoch;
        self.loading = true;
        self.tasks = Vec::new();
        cx.notify();

        let workspace = self.workspace.clone();
        let task_store = self
            .workspace
            .upgrade()
            .map(|workspace| workspace.read(cx).project().read(cx).task_store().clone());
        cx.spawn_in(window, async move |this, cx| {
            let candidates = async {
                let Ok(task_contexts_task) = workspace.update_in(cx, |workspace, window, cx| {
                    crate::task_contexts(workspace, window, cx)
                }) else {
                    return None;
                };
                let task_contexts = Arc::new(task_contexts_task.await);
                let task_store = task_store.clone()?;
                let workspace = workspace.upgrade()?;
                build_task_candidates(workspace, task_contexts, task_store, cx)
                    .await
                    .map(|(_, candidates)| candidates)
            }
            .await;
            this.update(cx, |this, cx| {
                this.finish_loading(epoch, candidates, cx);
            })
            .log_err();
        })
        .detach();
    }

    fn finish_loading(
        &mut self,
        epoch: u64,
        tasks: Option<Vec<(TaskSourceKind, ResolvedTask)>>,
        cx: &mut Context<Self>,
    ) {
        if candidates_are_stale(epoch, self.epoch) {
            return;
        }
        if let Some(tasks) = tasks {
            self.tasks = tasks;
        }
        self.loading = false;
        cx.notify();
    }

    fn schedule_selected_task(
        &mut self,
        source_kind: TaskSourceKind,
        task: ResolvedTask,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                if workspace.can_schedule_tasks(cx) {
                    workspace.schedule_resolved_task(source_kind, task, false, window, cx);
                }
            });
        }
        cx.emit(DismissEvent);
    }
}

impl Focusable for SpawnTaskMenu {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<DismissEvent> for SpawnTaskMenu {}

impl Render for SpawnTaskMenu {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut menu = v_flex()
            .id("spawn-task-menu")
            .track_focus(&self.focus_handle)
            .key_context("SpawnTaskMenu")
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| {
                cx.emit(DismissEvent);
            }))
            .occlude()
            .elevation_2(cx)
            .w(px(260.))
            .max_h(px(400.))
            .overflow_y_scroll()
            .p_1();
        if self.loading {
            menu = menu.child(Self::placeholder_item("Loading…"));
        } else if self.tasks.is_empty() {
            menu = menu
                .child(Self::placeholder_item("No tasks found"))
                .child(Self::spawn_task_item(cx));
        } else {
            let items = self
                .tasks
                .iter()
                .enumerate()
                .map(|(ix, (source_kind, task))| self.render_task_item(ix, source_kind, task, cx))
                .collect::<Vec<_>>();
            menu = menu.children(items).child(Self::spawn_task_item(cx));
        }
        menu
    }
}

impl SpawnTaskMenu {
    fn placeholder_item(label: &'static str) -> AnyElement {
        div()
            .px_1()
            .py_1()
            .child(Label::new(label).color(Color::Muted).size(LabelSize::Small))
            .into_any_element()
    }

    fn spawn_task_item(cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("spawn-task-menu-open-modal")
            .debug_selector(|| "spawn-task-menu-open-modal".into())
            .px_1()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().colors().element_background))
            .child(Label::new("Spawn Task…"))
            .on_click(cx.listener(|_, _, window, cx| {
                window.dispatch_action(zed_actions::Spawn::modal().boxed_clone(), cx);
                cx.emit(DismissEvent);
            }))
            .into_any_element()
    }

    fn render_task_item(
        &self,
        ix: usize,
        source_kind: &TaskSourceKind,
        task: &ResolvedTask,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let source_kind = source_kind.clone();
        let task = task.clone();
        let icon = match &source_kind {
            TaskSourceKind::UserInput => Some(Icon::new(IconName::Terminal)),
            TaskSourceKind::AbsPath { .. } => Some(Icon::new(IconName::Settings)),
            TaskSourceKind::Worktree { .. } => Some(Icon::new(IconName::FileTree)),
            TaskSourceKind::Lsp {
                language_name: name,
                ..
            }
            | TaskSourceKind::Language { name, .. } => file_icons::FileIcons::get(cx)
                .get_icon_for_type(&name.to_lowercase(), cx)
                .map(Icon::from_path),
        }
        .map(|icon| icon.color(Color::Muted).size(IconSize::Small));
        let indicator = if matches!(source_kind, TaskSourceKind::Lsp { .. }) {
            Some(Indicator::icon(
                Icon::new(IconName::BoltOutlined).size(IconSize::Small),
            ))
        } else {
            None
        };
        let icon = icon.map(|icon| {
            IconWithIndicator::new(icon, indicator)
                .indicator_border_color(Some(cx.theme().colors().border_transparent))
        });
        let label = task.display_label();

        h_flex()
            .id(("spawn-task-menu-task", ix))
            .debug_selector(move || format!("spawn-task-menu-task-{}", ix))
            .items_center()
            .gap_1()
            .px_1()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().colors().element_background))
            .when_some(icon, |this, icon| this.child(icon))
            .child(Label::new(label).color(Color::Default).truncate().flex_1())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.schedule_selected_task(source_kind.clone(), task.clone(), window, cx);
            }))
            .into_any_element()
    }
}

/// Builds the spawnable task candidates for the current workspace state:
/// previously used tasks, LSP tasks, and current-language tasks, merged and
/// sorted the same way the tasks modal does. Returns `None` when the project
/// has no task inventory, along with the number of leading "recently used"
/// candidates so callers can restore modal history ordering.
pub(crate) fn build_task_candidates(
    workspace: Entity<Workspace>,
    task_contexts: Arc<TaskContexts>,
    task_store: Entity<TaskStore>,
    cx: &mut AsyncApp,
) -> Task<Option<(usize, Vec<(TaskSourceKind, ResolvedTask)>)>> {
    cx.spawn(async move |cx| {
        let Some(task_inventory) =
            task_store.read_with(cx, |task_store, _| task_store.task_inventory().cloned())
        else {
            return None;
        };
        let task_list = task_inventory.update(cx, |this, cx| {
            this.used_and_current_resolved_tasks(task_contexts.clone(), cx)
        });
        let (used, current) = task_list.await;
        let used_len = used.len();
        let (lsp_tasks, prefer_lsp) = workspace.update(cx, |workspace, cx| {
            let lsp_tasks = editor::lsp_tasks(
                workspace.project().clone(),
                &task_contexts.lsp_task_sources,
                task_contexts.latest_selection,
                cx,
            );
            let prefer_lsp = workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .map(|editor| {
                    editor
                        .read(cx)
                        .buffer()
                        .read(cx)
                        .language_settings(cx)
                        .tasks
                        .prefer_lsp
                })
                .unwrap_or(false);
            (lsp_tasks, prefer_lsp)
        });

        let lsp_tasks = lsp_tasks.await;
        let add_current_language_tasks = !prefer_lsp || lsp_tasks.is_empty();
        let mut candidates = used;
        // todo(debugger): We're always adding lsp tasks here even if prefer_lsp is false
        candidates.extend(
            lsp_tasks
                .into_iter()
                .flat_map(|(kind, tasks_with_locations)| {
                    tasks_with_locations
                        .into_iter()
                        .sorted_by_key(|(location, task)| {
                            (location.is_none(), task.resolved_label.clone())
                        })
                        .map(move |(_, task)| (kind.clone(), task))
                }),
        );
        candidates.extend(
            current.into_iter().filter(|(task_kind, _)| {
                include_current_task(task_kind, add_current_language_tasks)
            }),
        );
        Some((used_len, candidates))
    })
}

/// Returns whether a previously-completed candidate load should still be
/// written back into the menu state.
fn candidates_are_stale(completed_epoch: u64, current_epoch: u64) -> bool {
    completed_epoch != current_epoch
}

/// Whether a "current language" task should be kept in the candidate list.
fn include_current_task(source_kind: &TaskSourceKind, add_current_language_tasks: bool) -> bool {
    add_current_language_tasks || !matches!(source_kind, TaskSourceKind::Language { .. })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui::{TestAppContext, VisualTestContext};
    use project::{FakeFs, Project};
    use serde_json::json;
    use util::path;
    use workspace::{AppState, MultiWorkspace};

    use super::*;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let _state = AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
            TaskStore::init(None);
        });
    }

    async fn init_workspace<'a>(
        files: serde_json::Value,
        root: &str,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        Entity<SpawnTaskMenu>,
        &'a mut VisualTestContext,
    ) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(root, files).await;
        let project = Project::test(fs, [Path::new(root)], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.run_until_parked();
        let workspace_handle = workspace.downgrade();
        let menu = workspace.update_in(cx, |_workspace, window, cx| {
            cx.new(|cx| SpawnTaskMenu::new(workspace_handle, window, cx))
        });
        (workspace, menu, cx)
    }

    fn task_inventory(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<project::Inventory> {
        workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .project()
                    .read(cx)
                    .task_store()
                    .read(cx)
                    .task_inventory()
                    .cloned()
            })
            .expect("project should have a task inventory")
    }

    fn last_scheduled_task(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> ResolvedTask {
        let (_, task) = task_inventory(workspace, cx)
            .read_with(cx, |inventory, _| inventory.last_scheduled_task(None))
            .expect("a task should have been scheduled");
        task
    }

    const TASKS_JSON: &str = r#"[
        {
            "label": "print worktree root",
            "command": "echo",
            "args": ["$ZED_WORKTREE_ROOT"]
        },
        {
            "label": "print hello",
            "command": "echo",
            "args": ["hello"]
        }
    ]"#;

    #[test]
    fn test_candidates_are_stale() {
        assert!(!candidates_are_stale(0, 0));
        assert!(!candidates_are_stale(7, 7));
        assert!(candidates_are_stale(1, 2));
        assert!(candidates_are_stale(2, 1));
    }

    #[test]
    fn test_include_current_task() {
        let language = TaskSourceKind::Language {
            name: "Rust".into(),
        };
        let user_input = TaskSourceKind::UserInput;

        assert!(!include_current_task(&language, false));
        assert!(include_current_task(&language, true));
        assert!(include_current_task(&user_input, false));
        assert!(include_current_task(&user_input, true));
    }

    #[gpui::test]
    async fn test_refresh_loads_worktree_tasks_and_schedules_selected(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, menu, cx) = init_workspace(
            json!({
                ".zed": { "tasks.json": TASKS_JSON },
                "main.rs": "",
            }),
            path!("/project"),
            cx,
        )
        .await;

        assert!(!menu.read_with(cx, |menu, _| menu.is_loading()));
        assert_eq!(menu.read_with(cx, |menu, _| menu.task_count()), 0);
        assert!(workspace.read_with(cx, |workspace, cx| workspace.can_schedule_tasks(cx)));

        menu.update_in(cx, |menu, window, cx| menu.refresh(window, cx));
        menu.read_with(cx, |menu, _| {
            assert!(menu.is_loading(), "refresh should enter the loading state");
            assert_eq!(menu.task_count(), 0);
        });
        cx.run_until_parked();

        let labels = menu.read_with(cx, |menu, _| {
            assert!(!menu.is_loading());
            assert_eq!(menu.task_count(), 2);
            menu.tasks
                .iter()
                .map(|(_, task)| task.display_label().to_string())
                .collect::<Vec<_>>()
        });
        assert!(labels.contains(&"print worktree root".to_string()));
        assert!(labels.contains(&"print hello".to_string()));

        let (kind, task) = menu
            .read_with(cx, |menu, _| menu.tasks.clone())
            .into_iter()
            .find(|(_, task)| task.display_label() == "print worktree root")
            .expect("worktree task should be listed");
        menu.update_in(cx, |menu, window, cx| {
            menu.schedule_selected_task(kind, task, window, cx);
        });
        cx.run_until_parked();

        let scheduled = last_scheduled_task(&workspace, cx);
        assert_eq!(scheduled.display_label(), "print worktree root");
        assert_eq!(scheduled.resolved.args, vec![path!("/project").to_string()]);
        assert_eq!(
            scheduled.resolved.cwd.as_deref(),
            Some(Path::new(path!("/project")))
        );
    }

    #[gpui::test]
    async fn test_empty_tasks_project_shows_empty_placeholder(cx: &mut TestAppContext) {
        init_test(cx);
        let (_workspace, menu, cx) =
            init_workspace(json!({ "main.rs": "" }), path!("/empty"), cx).await;

        menu.update_in(cx, |menu, window, cx| menu.refresh(window, cx));
        assert!(menu.read_with(cx, |menu, _| menu.is_loading()));
        cx.run_until_parked();

        menu.read_with(cx, |menu, _| {
            assert!(!menu.is_loading());
            assert_eq!(menu.task_count(), 0);
        });
    }

    #[gpui::test]
    async fn test_stale_epoch_completion_is_discarded(cx: &mut TestAppContext) {
        init_test(cx);
        let (_workspace, menu, cx) = init_workspace(
            json!({
                ".zed": { "tasks.json": TASKS_JSON },
                "main.rs": "",
            }),
            path!("/project"),
            cx,
        )
        .await;

        menu.update_in(cx, |menu, window, cx| menu.refresh(window, cx));
        cx.run_until_parked();
        let (first_epoch, first_tasks) =
            menu.read_with(cx, |menu, _| (menu.epoch, menu.tasks.clone()));
        assert_eq!(first_tasks.len(), 2);

        // A new refresh bumps the epoch and clears the list. A completion carrying
        // the previous epoch must not overwrite the in-flight load.
        menu.update_in(cx, |menu, window, cx| menu.refresh(window, cx));
        menu.update(cx, |menu, cx| {
            menu.finish_loading(first_epoch, Some(first_tasks), cx);
        });
        menu.read_with(cx, |menu, _| {
            assert!(
                menu.is_loading(),
                "stale completion must not finish loading"
            );
            assert_eq!(
                menu.task_count(),
                0,
                "stale completion must not restore tasks"
            );
        });

        cx.run_until_parked();
        menu.read_with(cx, |menu, _| {
            assert!(!menu.is_loading());
            assert_eq!(menu.task_count(), 2);
        });
    }
}

use std::{collections::HashSet, sync::Arc};

use editor::Editor;
use gpui::{
    Action as _, Anchor, AnyElement, App, AsyncApp, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, IntoElement, ParentElement, Render, ScrollHandle, Styled, Subscription,
    Task, WeakEntity, Window, px,
};
use itertools::Itertools;
use project::{TaskContexts, TaskSourceKind, task_store::TaskStore};
use task::{ResolvedTask, TaskId};
use ui::{
    Color, Divider, Icon, IconButton, IconName, IconSize, IconWithIndicator, Indicator, Label,
    LabelSize, PopoverMenu, Tooltip, prelude::*,
};
use util::{ResultExt, truncate_and_trailoff};
use workspace::{Toast, Workspace, notifications::NotificationId};

const MAX_TAGS_LINE_LEN: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuState {
    Idle,
    Loading,
    Ready,
    LoadFailed,
    CollaborativeGuest,
    CannotSchedule,
}

/// A self-driven menu that lists spawnable tasks for the terminal tab bar's
/// "Spawn Task" dropdown. A fresh instance is created each time the popover
/// opens; storing the active load in `refresh_task` cancels any in-flight
/// request when the menu is refreshed again or dismissed.
#[cfg(test)]
struct CancelGuard {
    cancelled: Arc<std::sync::atomic::AtomicUsize>,
    armed: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(test)]
impl Drop for CancelGuard {
    fn drop(&mut self) {
        if self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            self.cancelled
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

pub struct SpawnTaskMenu {
    workspace: WeakEntity<Workspace>,
    state: MenuState,
    tasks: Vec<(TaskSourceKind, ResolvedTask)>,
    used_len: usize,
    selected_index: Option<usize>,
    refresh_task: Option<Task<()>>,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    _blur_subscription: Subscription,
    #[cfg(test)]
    cancelled_load_count: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    finish_loading_count: usize,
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
        let blur_subscription = cx.on_blur(&focus_handle, window, |_, _, cx| {
            cx.emit(DismissEvent);
        });
        Self {
            workspace,
            state: MenuState::Idle,
            tasks: Vec::new(),
            used_len: 0,
            selected_index: None,
            refresh_task: None,
            scroll_handle: ScrollHandle::new(),
            focus_handle,
            _blur_subscription: blur_subscription,
            #[cfg(test)]
            cancelled_load_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            finish_loading_count: 0,
        }
    }

    #[cfg(test)]
    fn is_loading(&self) -> bool {
        self.state == MenuState::Loading
    }

    #[cfg(test)]
    fn task_count(&self) -> usize {
        self.tasks.len()
    }

    #[cfg(test)]
    fn selected_index(&self) -> Option<usize> {
        self.selected_index
    }

    /// Starts a fresh candidate load, dropping and cancelling any previous
    /// in-flight load.
    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tasks.clear();
        self.used_len = 0;
        self.selected_index = None;
        self.refresh_task = None;

        let Some(workspace_entity) = self.workspace.upgrade() else {
            self.state = MenuState::LoadFailed;
            self.selected_index = (self.selectable_count() > 0).then_some(0);
            cx.notify();
            return;
        };
        if workspace_entity.read(cx).project().read(cx).is_via_collab() {
            self.state = MenuState::CollaborativeGuest;
            cx.notify();
            return;
        }
        if !workspace_entity.read(cx).can_schedule_tasks(cx) {
            self.state = MenuState::CannotSchedule;
            cx.notify();
            return;
        }

        self.state = MenuState::Loading;
        cx.notify();

        let workspace = self.workspace.clone();
        let task_store = workspace_entity.read(cx).project().read(cx).task_store().clone();
        // The guard is constructed before the future is created so dropping an
        // unpolled task still counts as a cancelled load.
        #[cfg(test)]
        let cancel_guard = CancelGuard {
            cancelled: self.cancelled_load_count.clone(),
            armed: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        #[cfg(test)]
        let cancel_guard_armed = cancel_guard.armed.clone();
        self.refresh_task = Some(cx.spawn_in(window, async move |this, cx| {
            #[cfg(test)]
            let _cancel_guard = cancel_guard;
            let candidates = async {
                let Ok(task_contexts_task) = workspace.update_in(cx, |workspace, window, cx| {
                    crate::task_contexts(workspace, window, cx)
                }) else {
                    return None;
                };
                let task_contexts = Arc::new(task_contexts_task.await);
                let workspace = workspace.upgrade()?;
                build_task_candidates(workspace, task_contexts, task_store, cx).await
            }
            .await;
            #[cfg(test)]
            cancel_guard_armed.store(false, std::sync::atomic::Ordering::SeqCst);
            this.update(cx, |this, cx| {
                this.finish_loading(candidates, cx);
            })
            .log_err();
        }));
    }

    fn finish_loading(
        &mut self,
        result: Option<(usize, Vec<(TaskSourceKind, ResolvedTask)>)>,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        {
            self.finish_loading_count += 1;
        }
        self.refresh_task = None;
        match result {
            Some((used_len, tasks)) => {
                self.used_len = used_len.min(tasks.len());
                self.tasks = tasks;
                self.state = MenuState::Ready;
            }
            None => {
                self.used_len = 0;
                self.tasks.clear();
                self.state = MenuState::LoadFailed;
            }
        }
        self.selected_index = (self.selectable_count() > 0).then_some(0);
        cx.notify();
    }

    fn shows_spawn_modal_item(&self) -> bool {
        matches!(self.state, MenuState::Ready | MenuState::LoadFailed)
    }

    fn selectable_count(&self) -> usize {
        self.tasks.len() + usize::from(self.shows_spawn_modal_item())
    }

    fn has_recent_divider(&self) -> bool {
        self.used_len > 0 && self.used_len < self.tasks.len()
    }

    fn scroll_child_index(&self, selectable_ix: usize) -> usize {
        if self.tasks.is_empty() {
            return 1;
        }
        let mut child_ix = selectable_ix;
        if self.has_recent_divider() && selectable_ix >= self.used_len {
            child_ix += 1;
        }
        if selectable_ix == self.tasks.len() {
            child_ix += 1;
        }
        child_ix
    }

    fn scroll_selected_into_view(&self) {
        if let Some(selected_index) = self.selected_index {
            self.scroll_handle
                .scroll_to_item(self.scroll_child_index(selected_index));
        }
    }

    fn select_next(&mut self, _: &menu::SelectNext, _window: &mut Window, cx: &mut Context<Self>) {
        let count = self.selectable_count();
        if count == 0 {
            return;
        }
        self.selected_index = Some(match self.selected_index {
            Some(index) => (index + 1) % count,
            None => 0,
        });
        self.scroll_selected_into_view();
        cx.notify();
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.selectable_count();
        if count == 0 {
            return;
        }
        self.selected_index = Some(match self.selected_index {
            Some(0) | None => count - 1,
            Some(index) => index - 1,
        });
        self.scroll_selected_into_view();
        cx.notify();
    }

    fn select_first(&mut self, _: &menu::SelectFirst, _window: &mut Window, cx: &mut Context<Self>) {
        if self.selectable_count() == 0 {
            return;
        }
        self.selected_index = Some(0);
        self.scroll_selected_into_view();
        cx.notify();
    }

    fn select_last(&mut self, _: &menu::SelectLast, _window: &mut Window, cx: &mut Context<Self>) {
        let count = self.selectable_count();
        if count == 0 {
            return;
        }
        self.selected_index = Some(count - 1);
        self.scroll_selected_into_view();
        cx.notify();
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selected_index) = self.selected_index else {
            return;
        };
        if let Some((source_kind, task)) = self.tasks.get(selected_index).cloned() {
            self.schedule_selected_task(source_kind, task, window, cx);
        } else if selected_index == self.tasks.len() && self.shows_spawn_modal_item() {
            self.open_spawn_modal(window, cx);
        }
    }

    fn open_spawn_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.dispatch_action(zed_actions::Spawn::modal().boxed_clone(), cx);
        cx.emit(DismissEvent);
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
                if workspace.project().read(cx).is_via_collab() {
                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<SpawnTaskMenu>(),
                            "Cannot spawn tasks as a collaborative guest",
                        )
                        .autohide(),
                        cx,
                    );
                    return;
                }
                if !workspace.can_schedule_tasks(cx) {
                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<SpawnTaskMenu>(),
                            "Cannot schedule tasks while disconnected",
                        )
                        .autohide(),
                        cx,
                    );
                    return;
                }
                workspace.schedule_resolved_task(source_kind, task, false, window, cx);
            });
        }
        cx.emit(DismissEvent);
    }
}

/// Renders the tab bar's "Spawn Task" split-button dropdown. Registered through
/// [`workspace::SpawnTaskMenuCallbacks`] so `terminal_view` stays independent of
/// this crate.
pub fn spawn_task_menu_button(
    workspace: WeakEntity<Workspace>,
    anchor: Anchor,
    _cx: &App,
) -> AnyElement {
    PopoverMenu::new("terminal-tab-bar-spawn-task-menu")
        .trigger_with_tooltip(
            IconButton::new("spawn-task", IconName::ChevronDown).icon_size(IconSize::Small),
            Tooltip::text("Spawn Task"),
        )
        .anchor(anchor)
        .menu(move |window, cx| {
            let workspace = workspace.clone();
            Some(cx.new(|cx| {
                let mut menu = SpawnTaskMenu::new(workspace, window, cx);
                menu.refresh(window, cx);
                menu
            }))
        })
        .into_any_element()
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
            .track_scroll(&self.scroll_handle)
            .key_context("SpawnTaskMenu")
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| {
                cx.emit(DismissEvent);
            }))
            .occlude()
            .elevation_2(cx)
            .w(px(260.))
            .max_h(px(400.))
            .overflow_y_scroll()
            .p_1();
        match self.state {
            MenuState::Idle | MenuState::Loading => {
                menu = menu.child(Self::placeholder_item("Loading…"));
            }
            MenuState::CollaborativeGuest => {
                menu = menu.child(Self::placeholder_item(
                    "Tasks are unavailable in collaborative sessions",
                ));
            }
            MenuState::CannotSchedule => {
                menu = menu.child(Self::placeholder_item(
                    "Cannot schedule tasks while disconnected",
                ));
            }
            MenuState::LoadFailed => {
                let modal_selected = self.selected_index == Some(0);
                menu = menu
                    .child(Self::placeholder_item("Failed to load tasks"))
                    .child(Self::spawn_task_item(0, modal_selected, cx));
            }
            MenuState::Ready if self.tasks.is_empty() => {
                let modal_selected = self.selected_index == Some(0);
                menu = menu
                    .child(Self::placeholder_item("No tasks found"))
                    .child(Self::spawn_task_item(0, modal_selected, cx));
            }
            MenuState::Ready => {
                let has_recent_divider = self.has_recent_divider();
                let mut children = Vec::with_capacity(self.tasks.len() + 2);
                for (ix, (source_kind, task)) in self.tasks.iter().enumerate() {
                    if has_recent_divider && ix == self.used_len {
                        children.push(div().py_1().child(Divider::horizontal()).into_any_element());
                    }
                    let is_recent = ix < self.used_len;
                    let is_selected = self.selected_index == Some(ix);
                    children.push(self.render_task_item(
                        ix,
                        source_kind,
                        task,
                        is_recent,
                        is_selected,
                        cx,
                    ));
                }
                children.push(div().py_1().child(Divider::horizontal()).into_any_element());
                let modal_ix = self.tasks.len();
                let modal_selected = self.selected_index == Some(modal_ix);
                children.push(Self::spawn_task_item(modal_ix, modal_selected, cx));
                menu = menu.children(children);
            }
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

    fn spawn_task_item(ix: usize, selected: bool, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("spawn-task-menu-open-modal")
            .debug_selector(|| "spawn-task-menu-open-modal".into())
            .px_1()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .when(selected, |this| {
                this.bg(cx.theme().colors().ghost_element_selected)
            })
            .hover(|style| style.bg(cx.theme().colors().ghost_element_hover))
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered && this.selected_index != Some(ix) {
                    this.selected_index = Some(ix);
                    cx.notify();
                }
            }))
            .child(Label::new("Spawn Task…"))
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_spawn_modal(window, cx);
            }))
            .into_any_element()
    }

    fn render_task_item(
        &self,
        ix: usize,
        source_kind: &TaskSourceKind,
        task: &ResolvedTask,
        is_recent: bool,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let icon = task_source_icon(source_kind, cx);
        let tooltip_text = task_tooltip_text(source_kind, task);
        let tags_label = format_tags_label(&task.original_task().tags);
        let label = task.display_label();
        let source_kind = source_kind.clone();
        let task = task.clone();

        h_flex()
            .id(("spawn-task-menu-task", ix))
            .debug_selector(move || format!("spawn-task-menu-task-{}", ix))
            .items_center()
            .gap_1()
            .px_1()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .when(selected, |this| {
                this.bg(cx.theme().colors().ghost_element_selected)
            })
            .hover(|style| style.bg(cx.theme().colors().ghost_element_hover))
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered && this.selected_index != Some(ix) {
                    this.selected_index = Some(ix);
                    cx.notify();
                }
            }))
            .when_some(icon, |this, icon| this.child(icon))
            .child(Label::new(label).color(Color::Default).truncate().flex_1())
            .when_some(tags_label, |this, tags_label| {
                this.child(
                    Label::new(tags_label)
                        .color(Color::Muted)
                        .size(LabelSize::Small)
                        .flex_none(),
                )
            })
            .when(is_recent, |this| {
                this.child(
                    div().flex_none().child(
                        Icon::new(IconName::HistoryRerun)
                            .color(Color::Muted)
                            .size(IconSize::Small),
                    ),
                )
            })
            .when_some(tooltip_text, |this, tooltip_text| {
                this.tooltip(move |_, cx| Tooltip::simple(tooltip_text.clone(), cx))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.schedule_selected_task(source_kind.clone(), task.clone(), window, cx);
            }))
            .into_any_element()
    }
}

pub(crate) fn format_tags_label(tags: &[String]) -> Option<String> {
    (!tags.is_empty()).then(|| {
        truncate_and_trailoff(
            &tags
                .iter()
                .map(|tag| format!("#{tag}"))
                .collect::<Vec<_>>()
                .join(" "),
            MAX_TAGS_LINE_LEN,
        )
    })
}

pub(crate) fn task_source_icon(
    source_kind: &TaskSourceKind,
    cx: &App,
) -> Option<IconWithIndicator> {
    let icon = match source_kind {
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
    icon.map(|icon| {
        IconWithIndicator::new(icon, indicator)
            .indicator_border_color(Some(cx.theme().colors().border_transparent))
    })
}

pub(crate) fn task_tooltip_text(
    source_kind: &TaskSourceKind,
    resolved_task: &ResolvedTask,
) -> Option<String> {
    let template = resolved_task.original_task();
    let display_label = resolved_task.display_label();

    let mut tooltip_label_text =
        if display_label != &template.label || source_kind == &TaskSourceKind::UserInput {
            resolved_task.resolved_label.clone()
        } else {
            String::new()
        };

    if resolved_task.resolved.command_label != resolved_task.resolved_label {
        if !tooltip_label_text.trim().is_empty() {
            tooltip_label_text.push('\n');
        }
        tooltip_label_text.push_str(&resolved_task.resolved.command_label);
    }

    if !template.tags.is_empty() {
        if !tooltip_label_text.trim().is_empty() {
            tooltip_label_text.push_str("\n\n");
        }
        tooltip_label_text.push_str(
            &template
                .tags
                .iter()
                .map(|tag| format!("#{tag}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    (!tooltip_label_text.trim().is_empty()).then_some(tooltip_label_text)
}

/// Builds the spawnable task candidates for the current workspace state:
/// previously used tasks, LSP tasks, and current-language tasks, merged and
/// sorted the same way the tasks modal does, with LSP tasks that duplicate
/// already-used tasks filtered out. Returns `None` when the project has no
/// task inventory, along with the number of leading "recently used" candidates
/// so callers can restore modal history ordering.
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
        // LSP tasks can duplicate tasks that are already listed as used; drop
        // those, keyed the same way `Inventory::used_and_current_resolved_tasks`
        // deduplicates: resolved label + task id.
        let used_keys = used
            .iter()
            .map(|(_, task)| (task.resolved_label.as_str(), &task.id))
            .collect::<HashSet<(&str, &TaskId)>>();
        let lsp_candidates: Vec<(TaskSourceKind, ResolvedTask)> = lsp_tasks
            .into_iter()
            .flat_map(|(kind, tasks_with_locations)| {
                tasks_with_locations
                    .into_iter()
                    .filter(|(_, task)| {
                        !used_keys.contains(&(task.resolved_label.as_str(), &task.id))
                    })
                    .sorted_by_key(|(location, task)| {
                        (location.is_none(), task.resolved_label.clone())
                    })
                    .map(move |(_, task)| (kind.clone(), task))
            })
            .collect();

        let mut candidates = used;
        // todo(debugger): We're always adding lsp tasks here even if prefer_lsp is false
        candidates.extend(lsp_candidates);
        candidates.extend(
            current.into_iter().filter(|(task_kind, _)| {
                include_current_task(task_kind, add_current_language_tasks)
            }),
        );
        Some((used_len, candidates))
    })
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
    fn test_format_tags_label() {
        assert_eq!(format_tags_label(&[]), None);
        assert_eq!(
            format_tags_label(&["build".into(), "test".into()]),
            Some("#build #test".into())
        );
    }

    #[test]
    fn test_task_tooltip_text_tags_only_has_no_leading_newlines() {
        let context = task::TaskContext::default();
        let source_kind = TaskSourceKind::Language {
            name: "Rust".into(),
        };

        let plain = task::TaskTemplate {
            label: "echo".into(),
            command: "echo".into(),
            ..task::TaskTemplate::default()
        }
        .resolve_task("plain", &context)
        .expect("template should resolve");
        assert_eq!(task_tooltip_text(&source_kind, &plain), None);

        let tags_only = task::TaskTemplate {
            label: "echo".into(),
            command: "echo".into(),
            tags: vec!["build".into(), "test".into()],
            ..task::TaskTemplate::default()
        }
        .resolve_task("tags-only", &context)
        .expect("template should resolve");
        assert_eq!(
            task_tooltip_text(&source_kind, &tags_only),
            Some("#build\n#test".into())
        );

        let command_and_tags = task::TaskTemplate {
            label: "build".into(),
            command: "cargo".into(),
            args: vec!["build".into()],
            tags: vec!["build".into(), "test".into()],
            ..task::TaskTemplate::default()
        }
        .resolve_task("command-and-tags", &context)
        .expect("template should resolve");
        assert_eq!(
            task_tooltip_text(&source_kind, &command_and_tags),
            Some("cargo build\n\n#build\n#test".into())
        );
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
            assert_eq!(menu.selected_index(), Some(0));
            assert!(menu.shows_spawn_modal_item());
        });
    }

    #[gpui::test]
    async fn test_refresh_cancels_previous_load_and_tracks_recent_tasks(cx: &mut TestAppContext) {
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

        menu.update_in(cx, |menu, window, cx| {
            menu.refresh(window, cx);
            assert!(menu.refresh_task.is_some());
            menu.refresh(window, cx);
            assert!(menu.refresh_task.is_some());
        });
        cx.run_until_parked();

        let (kind, task) = menu.read_with(cx, |menu, _| {
            assert!(!menu.is_loading());
            assert!(menu.refresh_task.is_none());
            assert_eq!(menu.state, MenuState::Ready);
            assert_eq!(
                menu.cancelled_load_count
                    .load(std::sync::atomic::Ordering::SeqCst),
                1,
                "starting a new refresh should drop and cancel the previous load task"
            );
            assert_eq!(menu.finish_loading_count, 1);
            assert_eq!(menu.task_count(), 2);
            assert_eq!(menu.used_len, 0);
            assert_eq!(menu.selected_index(), Some(0));
            menu.tasks
                .first()
                .cloned()
                .expect("expected at least one task")
        });

        menu.update_in(cx, |menu, window, cx| {
            menu.schedule_selected_task(kind, task, window, cx);
        });
        cx.run_until_parked();

        menu.update_in(cx, |menu, window, cx| menu.refresh(window, cx));
        cx.run_until_parked();
        menu.read_with(cx, |menu, _| {
            assert_eq!(menu.state, MenuState::Ready);
            assert_eq!(menu.used_len, 1);
            assert!(menu.has_recent_divider());
        });
        assert_eq!(
            last_scheduled_task(&workspace, cx).display_label(),
            menu.read_with(cx, |menu, _| {
                menu.tasks
                    .first()
                    .map(|(_, task)| task.display_label().to_string())
                    .expect("expected at least one task")
            })
        );
    }

    #[gpui::test]
    async fn test_keyboard_navigation_and_confirm(cx: &mut TestAppContext) {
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

        menu.update_in(cx, |menu, window, cx| menu.refresh(window, cx));
        cx.run_until_parked();

        menu.update_in(cx, |menu, window, cx| {
            assert_eq!(menu.selected_index(), Some(0));
            menu.select_next(&menu::SelectNext, window, cx);
            assert_eq!(menu.selected_index(), Some(1));
            menu.select_next(&menu::SelectNext, window, cx);
            assert_eq!(menu.selected_index(), Some(2)); // "Spawn Task…"
            menu.select_next(&menu::SelectNext, window, cx);
            assert_eq!(menu.selected_index(), Some(0));
            menu.select_previous(&menu::SelectPrevious, window, cx);
            assert_eq!(menu.selected_index(), Some(2));
            menu.select_first(&menu::SelectFirst, window, cx);
            assert_eq!(menu.selected_index(), Some(0));
            menu.select_last(&menu::SelectLast, window, cx);
            assert_eq!(menu.selected_index(), Some(2));
            menu.select_previous(&menu::SelectPrevious, window, cx);
            assert_eq!(menu.selected_index(), Some(1));
            menu.confirm(&menu::Confirm, window, cx);
        });
        cx.run_until_parked();

        let expected = menu.read_with(cx, |menu, _| {
            menu.tasks
                .get(1)
                .map(|(_, task)| task.display_label().to_string())
                .expect("expected second task")
        });
        assert_eq!(
            last_scheduled_task(&workspace, cx).display_label(),
            expected
        );
    }

    #[gpui::test]
    async fn test_load_failed_state_when_candidates_missing(cx: &mut TestAppContext) {
        init_test(cx);
        let (_workspace, menu, cx) =
            init_workspace(json!({ "main.rs": "" }), path!("/empty"), cx).await;

        menu.update(cx, |menu, cx| {
            menu.finish_loading(None, cx);
        });
        menu.read_with(cx, |menu, _| {
            assert_eq!(menu.state, MenuState::LoadFailed);
            assert!(!menu.is_loading());
            assert_eq!(menu.task_count(), 0);
            assert_eq!(menu.selected_index(), Some(0));
            assert!(menu.shows_spawn_modal_item());
        });
    }

    #[gpui::test]
    async fn test_load_failed_and_empty_keyboard_confirm_dismisses(cx: &mut TestAppContext) {
        init_test(cx);
        let (_workspace, menu, cx) =
            init_workspace(json!({ "main.rs": "" }), path!("/empty"), cx).await;

        let dismissed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _subscription = {
            let dismissed_count = dismissed_count.clone();
            cx.update(|_window, cx| {
                cx.subscribe(&menu, move |_, _: &DismissEvent, _| {
                    dismissed_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })
            })
        };

        for (expected_state, finish_arg) in [
            (MenuState::LoadFailed, None),
            (MenuState::Ready, Some((0, Vec::new()))),
        ] {
            let before = dismissed_count.load(std::sync::atomic::Ordering::SeqCst);
            menu.update(cx, |menu, cx| {
                menu.finish_loading(finish_arg, cx);
            });
            menu.update_in(cx, |menu, window, cx| {
                assert_eq!(menu.state, expected_state);
                assert_eq!(menu.selectable_count(), 1);
                assert_eq!(menu.selected_index(), Some(0));
                assert!(menu.shows_spawn_modal_item());
                assert_eq!(menu.scroll_child_index(0), 1);

                menu.select_next(&menu::SelectNext, window, cx);
                assert_eq!(menu.selected_index(), Some(0));
                menu.select_previous(&menu::SelectPrevious, window, cx);
                assert_eq!(menu.selected_index(), Some(0));
                menu.select_first(&menu::SelectFirst, window, cx);
                assert_eq!(menu.selected_index(), Some(0));
                menu.select_last(&menu::SelectLast, window, cx);
                assert_eq!(menu.selected_index(), Some(0));

                menu.confirm(&menu::Confirm, window, cx);
            });
            cx.run_until_parked();
            assert_eq!(
                dismissed_count.load(std::sync::atomic::Ordering::SeqCst),
                before + 1,
                "confirming the fallback Spawn Task item in {expected_state:?} should dismiss the menu"
            );
        }
    }

    #[gpui::test]
    async fn test_non_selectable_states_ignore_navigation_and_confirm(cx: &mut TestAppContext) {
        init_test(cx);
        let (_workspace, menu, cx) =
            init_workspace(json!({ "main.rs": "" }), path!("/empty"), cx).await;

        let dismissed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _subscription = {
            let dismissed_count = dismissed_count.clone();
            cx.update(|_window, cx| {
                cx.subscribe(&menu, move |_, _: &DismissEvent, _| {
                    dismissed_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })
            })
        };

        for state in [
            MenuState::Loading,
            MenuState::CollaborativeGuest,
            MenuState::CannotSchedule,
        ] {
            menu.update_in(cx, |menu, window, cx| {
                menu.tasks.clear();
                menu.used_len = 0;
                menu.selected_index = None;
                menu.state = state;

                assert!(!menu.shows_spawn_modal_item(), "{state:?} must hide modal item");
                assert_eq!(menu.selectable_count(), 0, "{state:?} must have no selectable rows");
                assert_eq!(menu.selected_index(), None);

                menu.select_next(&menu::SelectNext, window, cx);
                menu.select_previous(&menu::SelectPrevious, window, cx);
                menu.select_first(&menu::SelectFirst, window, cx);
                menu.select_last(&menu::SelectLast, window, cx);
                menu.confirm(&menu::Confirm, window, cx);

                assert_eq!(
                    menu.selected_index(),
                    None,
                    "{state:?} navigation must keep selection empty"
                );
            });
            cx.run_until_parked();
        }
        assert_eq!(
            dismissed_count.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "confirming in non-selectable states must not dismiss the menu"
        );
    }
}

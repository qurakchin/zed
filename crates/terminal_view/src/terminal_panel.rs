use std::{
    any::Any,
    cmp,
    path::PathBuf,
    process::ExitStatus,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::{
    TerminalView, default_working_directory,
    persistence::{
        SerializedTerminalPanel, deserialize_terminal_panel,
        serialize_terminal_panel,
    },
};
use breadcrumbs::Breadcrumbs;
use collections::HashMap;
use db::kvp::KeyValueStore;
use futures::{channel::oneshot, future::join_all};
use gpui::{
    Action, Anchor, App, AsyncApp, AsyncWindowContext, ClickEvent, Context, ElementId, Entity,
    EntityId, EventEmitter, ExternalPaths, FocusHandle, Focusable, IntoElement, ParentElement,
    Pixels, Render, ScrollHandle, Styled, Subscription, Task, TaskExt, WeakEntity, Window, actions,
};
use itertools::Itertools;
use project::{Fs, Project, ProjectEntryId};

use settings::{
    DockPanelButtonPosition, Settings, TerminalDockPosition, TerminalTabBarLayout,
    TerminalTabBarSide,
};
use task::{RevealStrategy, RevealTarget, Shell, ShellBuilder, SpawnInTerminal, TaskId};
use terminal::{Terminal, terminal_settings::TerminalSettings};
use ui::{
    ButtonLike, Clickable, CommonAnimationExt, ContextMenu, ContextMenuEntry, ContextMenuItem,
    FluentBuilder, IconButtonShape, PopoverMenu, SplitButton, SplitButtonStyle, Tab, TabBar,
    TabOrientation, TabPosition, Toggleable, Tooltip, prelude::*, right_click_menu,
};
use util::{ResultExt, TryFutureExt, defer};
use workspace::{
    ActivateItem, ActivateLastItem, ActivateNextItem, ActivateNextPane, ActivatePane,
    ActivatePaneDown, ActivatePaneLeft, ActivatePaneRight, ActivatePaneUp, ActivatePreviousItem,
    ActivatePreviousPane, CloseActiveItem, CloseAllItems, CloseCleanItems, CloseItemsToTheLeft,
    CloseItemsToTheRight, CloseMultibufferItems, CloseOtherItems, DockSettings, DraggedSelection,
    DraggedTab, ItemId, MoveItemToPane, MoveItemToPaneInDirection, MovePaneDown, MovePaneLeft,
    MovePaneRight, MovePaneUp, Pane, PaneGroup, RevealInProjectPanel, SplitAndMoveDown,
    SplitAndMoveLeft, SplitAndMoveRight, SplitAndMoveUp, SplitDirection, SplitDown, SplitLeft,
    SplitMode, SplitRight, SplitUp, SwapItemLeft, SwapItemRight, SwapPaneDown, SwapPaneLeft,
    SwapPaneRight, SwapPaneUp, TogglePinTab, ToggleZoom, UnpinAllTabs, Workspace,
    dock::{DockHeaderContent, DockPosition, Panel, PanelEvent, PanelHandle},
    item::{ItemBufferKind, SerializableItem, TabContentParams},
    move_active_item, pane,
};

use anyhow::{Result, anyhow, bail};

const TERMINAL_PANEL_KEY: &str = "TerminalPanel";

actions!(
    terminal_panel,
    [
        /// Toggles the terminal panel.
        Toggle,
        /// Toggles focus on the terminal panel.
        ToggleFocus
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, _window, _: &mut Context<Workspace>| {
            workspace.register_action(TerminalPanel::new_terminal);
            workspace.register_action(TerminalPanel::open_terminal);
            workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
                if is_enabled_in_workspace(workspace, cx) {
                    workspace.toggle_panel_focus::<TerminalPanel>(window, cx);
                }
            });
            workspace.register_action(|workspace, _: &Toggle, window, cx| {
                if is_enabled_in_workspace(workspace, cx) {
                    if !workspace.toggle_panel_focus::<TerminalPanel>(window, cx) {
                        workspace.close_panel::<TerminalPanel>(window, cx);
                    }
                }
            });
        },
    )
    .detach();
}

#[derive(Clone, Copy, PartialEq)]
struct TabBarSettingsSnapshot {
    dock: TerminalDockPosition,
    tab_bar_layout: TerminalTabBarLayout,
    tab_bar_side: TerminalTabBarSide,
    tab_bar_width: Pixels,
    left_panel_buttons: DockPanelButtonPosition,
    bottom_panel_buttons: DockPanelButtonPosition,
    right_panel_buttons: DockPanelButtonPosition,
    terminal_button: bool,
    show_count_badge: bool,
    show_tab_bar_buttons: bool,
}

impl TabBarSettingsSnapshot {
    fn from_app(cx: &App) -> Self {
        let terminal_settings = TerminalSettings::get_global(cx);
        let dock_settings = DockSettings::get_global(cx);
        Self {
            dock: terminal_settings.dock,
            tab_bar_layout: terminal_settings.tab_bar_layout,
            tab_bar_side: terminal_settings.tab_bar_side,
            tab_bar_width: terminal_settings.tab_bar_width,
            left_panel_buttons: dock_settings.left_panel_buttons,
            bottom_panel_buttons: dock_settings.bottom_panel_buttons,
            right_panel_buttons: dock_settings.right_panel_buttons,
            terminal_button: terminal_settings.button,
            show_count_badge: terminal_settings.show_count_badge,
            show_tab_bar_buttons: workspace::TabBarSettings::get_global(cx).show_tab_bar_buttons,
        }
    }
}

static NEXT_TERMINAL_GROUP_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TerminalGroupId(u64);

impl TerminalGroupId {
    pub(crate) fn next() -> Self {
        Self(NEXT_TERMINAL_GROUP_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone)]
struct TerminalTabEntry {
    group_ix: usize,
    group_id: TerminalGroupId,
    pane: Entity<Pane>,
    item_id: EntityId,
    ix_in_pane: usize,
}

pub(crate) struct TerminalGroup {
    pub(crate) id: TerminalGroupId,
    pub(crate) group: PaneGroup,
    pub(crate) active_pane: Entity<Pane>,
}

#[derive(Clone)]
enum SpawnTarget {
    InitialEmptyPane {
        group_id: TerminalGroupId,
        pane_id: EntityId,
    },
    NewGroup,
    Split {
        group_id: TerminalGroupId,
        source_pane: WeakEntity<Pane>,
        direction: SplitDirection,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseScope {
    Active,
    Others,
    Left,
    Right,
    All,
    Clean,
    Multibuffer,
}

pub struct TerminalPanel {
    pub(crate) groups: Vec<TerminalGroup>,
    pub(crate) active_group_ix: usize,
    pub(crate) is_zoomed: bool,
    weak_self: WeakEntity<Self>,
    pub(crate) reserved_initial_pane: Option<EntityId>,
    focus_handle: FocusHandle,
    fs: Arc<dyn Fs>,
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    pending_serialization: Task<Option<()>>,
    pending_terminals_to_add: usize,
    restoring: bool,
    _restoration: Task<()>,
    deferred_tasks: HashMap<TaskId, Task<()>>,
    active: bool,
    tabs_scroll_handle: ScrollHandle,
    tab_bar_settings_snapshot: TabBarSettingsSnapshot,
    _subscriptions: Vec<Subscription>,
}

impl TerminalPanel {
    pub fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = workspace.project();
        let pane = new_terminal_pane(workspace.weak_handle(), project.clone(), false, window, cx);
        let group = TerminalGroup {
            id: TerminalGroupId::next(),
            group: PaneGroup::new(pane.clone()),
            active_pane: pane,
        };
        let tab_bar_settings_snapshot = TabBarSettingsSnapshot::from_app(cx);
        let mut terminal_panel = Self {
            groups: vec![group],
            active_group_ix: 0,
            is_zoomed: false,
            weak_self: cx.weak_entity(),
            reserved_initial_pane: None,
            focus_handle: cx.focus_handle(),
            fs: workspace.app_state().fs.clone(),
            workspace: workspace.weak_handle(),
            project: project.clone(),
            pending_serialization: Task::ready(None),
            pending_terminals_to_add: 0,
            restoring: false,
            _restoration: Task::ready(()),
            deferred_tasks: HashMap::default(),
            active: false,
            tabs_scroll_handle: ScrollHandle::new(),
            tab_bar_settings_snapshot,
            _subscriptions: Vec::new(),
        };
        terminal_panel._subscriptions =
            vec![cx.observe_global_in::<settings::SettingsStore>(window, {
                move |terminal_panel, _window, cx| {
                    // Track only settings that affect the panel's tab bar
                    // placement and geometry (`terminal.dock`,
                    // `terminal.tab_bar_layout`, `terminal.tab_bar_side`,
                    // `terminal.tab_bar_width`), the dock button placements for
                    // all three docks (`dock.left_panel_buttons`,
                    // `dock.bottom_panel_buttons`, `dock.right_panel_buttons`),
                    // the panel button metadata (`terminal.button`,
                    // `terminal.show_count_badge`), and
                    // `tab_bar.show_tab_bar_buttons`. When any of them changes,
                    // notify the panel and let the owning dock refresh through
                    // `PanelEvent::MetadataChanged` instead of a blanket
                    // settings-change subscription.
                    let next_snapshot = TabBarSettingsSnapshot::from_app(cx);
                    if next_snapshot != terminal_panel.tab_bar_settings_snapshot {
                        let layout_changed = next_snapshot.tab_bar_layout
                            != terminal_panel.tab_bar_settings_snapshot.tab_bar_layout;
                        terminal_panel.tab_bar_settings_snapshot = next_snapshot;
                        if layout_changed {
                            terminal_panel
                                .tabs_scroll_handle
                                .set_offset(Default::default());
                        }
                        cx.notify();
                        cx.emit(PanelEvent::MetadataChanged);
                    }
                }
            })];
        terminal_panel
    }

    pub(crate) fn clear_reserved_initial_pane(&mut self) {
        self.reserved_initial_pane = None;
    }

    fn active_group(&self) -> Option<&TerminalGroup> {
        self.groups.get(self.active_group_ix)
    }

    fn active_group_id(&self) -> Option<TerminalGroupId> {
        self.active_group().map(|group| group.id)
    }

    fn active_pane(&self) -> Option<Entity<Pane>> {
        self.active_group().map(|group| group.active_pane.clone())
    }

    pub(crate) fn group_ix_for_id(&self, id: TerminalGroupId) -> Option<usize> {
        self.groups.iter().position(|group| group.id == id)
    }

    fn group_ix_for_pane(&self, pane: &Entity<Pane>) -> Option<usize> {
        let pane_id = pane.entity_id();
        self.groups.iter().position(|group| {
            group
                .group
                .panes()
                .iter()
                .any(|candidate| candidate.entity_id() == pane_id)
        })
    }

    pub(crate) fn group_id_for_pane(&self, pane: &Entity<Pane>) -> Option<TerminalGroupId> {
        self.group_ix_for_pane(pane)
            .map(|ix| self.groups[ix].id)
    }

    fn all_page_panes(&self) -> Vec<Entity<Pane>> {
        let mut panes = Vec::new();
        for group in &self.groups {
            panes.extend(group.group.panes().into_iter().cloned());
        }
        panes
    }

    fn total_items(&self, cx: &App) -> usize {
        self.all_page_panes()
            .into_iter()
            .map(|pane| pane.read(cx).items_len())
            .sum()
    }

    fn has_terminals(&self, cx: &App) -> bool {
        self.total_items(cx) > 0
    }

    fn current_project(&self, cx: &App) -> Option<Entity<Project>> {
        self.workspace
            .upgrade()
            .map(|workspace| workspace.read(cx).project().clone())
    }

    fn allocate_new_terminal_target(&mut self, cx: &App) -> SpawnTarget {
        if self.groups.len() == 1
            && self.total_items(cx) == 0
            && self.reserved_initial_pane.is_none()
        {
            let group = &self.groups[0];
            if group.group.panes().len() == 1 {
                let pane = group.group.first_pane();
                if pane.read(cx).items_len() == 0 {
                    let pane_id = pane.entity_id();
                    self.reserved_initial_pane = Some(pane_id);
                    return SpawnTarget::InitialEmptyPane {
                        group_id: group.id,
                        pane_id,
                    };
                }
            }
        }
        SpawnTarget::NewGroup
    }

    fn release_spawn_target(&mut self, target: &SpawnTarget, cx: &mut Context<Self>) {
        let SpawnTarget::InitialEmptyPane { group_id, pane_id } = target
        else {
            return;
        };
        if self.reserved_initial_pane == Some(*pane_id) {
            self.reserved_initial_pane = None;
        }
        let Some(gix) = self.group_ix_for_id(*group_id) else {
            return;
        };
        let is_single_empty = {
            let group = &self.groups[gix];
            group.group.panes().len() == 1 && group.group.first_pane().read(cx).items_len() == 0
        };
        if is_single_empty && self.groups.len() > 1 {
            let active_id = self.groups.get(self.active_group_ix).map(|group| group.id);
            self.groups.remove(gix);
            if let Some(active_id) = active_id {
                self.active_group_ix = self
                    .groups
                    .iter()
                    .position(|group| group.id == active_id)
                    .unwrap_or(0);
            }
            cx.notify();
        }
    }

    fn materialize_target_pane(
        &mut self,
        target: &SpawnTarget,
        reveal: RevealStrategy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(Entity<Pane>, bool)> {
        let activate = reveal != RevealStrategy::Never;
        match target {
            SpawnTarget::InitialEmptyPane {
                group_id, pane_id, ..
            } => {
                let gix = self
                    .group_ix_for_id(*group_id)
                    .ok_or_else(|| anyhow!("initial terminal group was closed"))?;
                let pane = self.groups[gix].group.first_pane();
                if pane.entity_id() != *pane_id || pane.read(cx).items_len() > 0 {
                    bail!("initial terminal pane is no longer empty");
                }
                if self.reserved_initial_pane == Some(*pane_id) {
                    self.reserved_initial_pane = None;
                }
                self.groups[gix].active_pane = pane.clone();
                if activate {
                    self.active_group_ix = gix;
                }
                Ok((pane, activate))
            }
            SpawnTarget::NewGroup => {
                let project = self
                    .current_project(cx)
                    .ok_or_else(|| anyhow!("workspace closed"))?;
                let pane =
                    new_terminal_pane(self.workspace.clone(), project, self.is_zoomed, window, cx);
                let group_id = TerminalGroupId::next();
                self.groups.push(TerminalGroup {
                    id: group_id,
                    group: PaneGroup::new(pane.clone()),
                    active_pane: pane.clone(),
                });
                let new_ix = self.groups.len() - 1;
                if activate {
                    self.active_group_ix = new_ix;
                }
                Ok((pane, activate))
            }
            SpawnTarget::Split {
                group_id,
                source_pane,
                direction,
            } => {
                let gix = self
                    .group_ix_for_id(*group_id)
                    .ok_or_else(|| anyhow!("terminal group was closed"))?;
                let source = source_pane
                    .upgrade()
                    .ok_or_else(|| anyhow!("source terminal pane was closed"))?;
                if !self.groups[gix]
                    .group
                    .panes()
                    .iter()
                    .any(|pane| pane.entity_id() == source.entity_id())
                {
                    bail!("source terminal pane was closed");
                }
                let project = self
                    .current_project(cx)
                    .ok_or_else(|| anyhow!("workspace closed"))?;
                let new_pane =
                    new_terminal_pane(self.workspace.clone(), project, self.is_zoomed, window, cx);
                let group = &mut self.groups[gix];
                group.group.split(&source, &new_pane, *direction);
                if activate {
                    group.active_pane = new_pane.clone();
                    self.active_group_ix = gix;
                }
                Ok((new_pane, activate))
            }
        }
    }

    fn move_group(&mut self, source_gix: usize, insert_ix: usize) {
        if source_gix >= self.groups.len() || source_gix == insert_ix {
            return;
        }
        let active_id = self.groups.get(self.active_group_ix).map(|group| group.id);
        let group = self.groups.remove(source_gix);
        let mut target_ix = insert_ix;
        if source_gix < target_ix {
            target_ix -= 1;
        }
        target_ix = target_ix.min(self.groups.len());
        self.groups.insert(target_ix, group);
        if let Some(active_id) = active_id {
            self.active_group_ix = self
                .groups
                .iter()
                .position(|group| group.id == active_id)
                .unwrap_or(0);
        }
    }

    /// Splits `pane` out of a multi-pane source group into its own standalone
    /// group inserted at `insert_ix`, keeping the source group in place.
    fn unsplit_pane_into_new_group(
        &mut self,
        source_gix: usize,
        pane: &Entity<Pane>,
        insert_ix: usize,
    ) {
        if source_gix >= self.groups.len() {
            return;
        }
        let active_id = self.active_group_id();
        let was_active_pane = self.groups[source_gix].active_pane.entity_id() == pane.entity_id();
        if !self.groups[source_gix].group.remove(pane).unwrap_or(false) {
            return;
        }
        if was_active_pane {
            self.groups[source_gix].active_pane = self.groups[source_gix].group.first_pane();
        }
        let insert_ix = insert_ix.min(self.groups.len());
        self.groups.insert(
            insert_ix,
            TerminalGroup {
                id: TerminalGroupId::next(),
                group: PaneGroup::new(pane.clone()),
                active_pane: pane.clone(),
            },
        );
        if let Some(active_id) = active_id {
            self.active_group_ix = self.group_ix_for_id(active_id).unwrap_or(0);
        }
    }

    /// Drop indicator sides for a tab drag. Cross-group drops onto a
    /// multi-pane target snap to the target group's outer first/last boundary.
    fn strip_drop_indicator(
        &self,
        dragged_pane: &Entity<Pane>,
        dragged_is_terminal: bool,
        target_group_id: TerminalGroupId,
        target_pane: &Entity<Pane>,
    ) -> (bool, bool) {
        let Some(source_gix) = self.group_ix_for_pane(dragged_pane) else {
            // Terminal tabs dragged in from outside the strip insert after
            // the target group, matching `handle_external_tab_drop`.
            let Some(target_gix) = self.group_ix_for_id(target_group_id) else {
                return (false, false);
            };
            if self.groups[target_gix].group.panes().len() > 1
                && target_pane.entity_id() != self.groups[target_gix].group.last_pane().entity_id()
            {
                return (false, false);
            }
            return (false, dragged_is_terminal);
        };
        let Some(target_gix) = self.group_ix_for_id(target_group_id) else {
            return (false, false);
        };
        if source_gix == target_gix {
            if dragged_pane.entity_id() == target_pane.entity_id() {
                return (false, false);
            }
            let panes = self.groups[target_gix].group.panes();
            let source_pane_ix = panes
                .iter()
                .position(|pane| pane.entity_id() == dragged_pane.entity_id());
            let target_pane_ix = panes
                .iter()
                .position(|pane| pane.entity_id() == target_pane.entity_id());
            let (Some(source_pane_ix), Some(target_pane_ix)) = (source_pane_ix, target_pane_ix)
            else {
                return (false, false);
            };
            let source_before = source_pane_ix < target_pane_ix;
            return (!source_before, source_before);
        }
        let source_before = source_gix < target_gix;
        if self.groups[target_gix].group.panes().len() > 1 {
            let boundary_pane = if source_before {
                self.groups[target_gix].group.last_pane()
            } else {
                self.groups[target_gix].group.first_pane()
            };
            if target_pane.entity_id() != boundary_pane.entity_id() {
                return (false, false);
            }
        }
        (!source_before, source_before)
    }

    /// Whether the panel's tab bar action buttons are hosted in the dock
    /// header of the dock the panel currently sits in, on the same row as the
    /// dock's panel buttons.
    fn buttons_in_dock_header(&self, window: &Window, cx: &App) -> bool {
        let placement = match self.position(window, cx) {
            DockPosition::Left => DockSettings::get_global(cx).left_panel_buttons,
            DockPosition::Bottom => DockSettings::get_global(cx).bottom_panel_buttons,
            DockPosition::Right => DockSettings::get_global(cx).right_panel_buttons,
        };
        placement == DockPanelButtonPosition::DockHeader && !self.is_zoomed
    }

    /// Whether the unified tab bar is hosted in the dock header.
    ///
    /// The tab bar moves into the header only when the terminal sits in a dock
    /// whose panel buttons use dock-header placement, uses horizontal tabs, and
    /// is not zoomed. Otherwise it stays in the panel body. With vertical tabs
    /// the bar remains in the panel body, while its action buttons still move
    /// into the dock header.
    fn host_in_dock_header(&self, window: &Window, cx: &App) -> bool {
        self.buttons_in_dock_header(window, cx)
            && TerminalSettings::get_global(cx).tab_bar_layout == TerminalTabBarLayout::Horizontal
    }

    fn render_action_buttons_readonly(&self, anchor: Anchor, cx: &App) -> Option<AnyElement> {
        if !workspace::TabBarSettings::get_global(cx).show_tab_bar_buttons || self.restoring {
            return None;
        }

        let active_pane = self.active_pane();
        let split_context = active_pane.as_ref().and_then(|active_pane| {
            active_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .map(|terminal_view| terminal_view.read(cx).focus_handle.clone())
        });
        let split_menu_context = split_context.clone().or_else(|| {
            active_pane
                .as_ref()
                .map(|active_pane| active_pane.read(cx).focus_handle(cx))
        });
        let split_item_context_menu_handle = active_pane
            .as_ref()
            .map(|active_pane| active_pane.read(cx).split_item_context_menu_handle.clone());
        let zoomed = self.is_zoomed;
        let workspace = self.workspace.clone();
        let weak_self = self.weak_self.clone();
        let has_terminals = self.has_terminals(cx);

        Some(
            h_flex()
                .gap(DynamicSpacing::Base02.rems(cx))
                .child({
                    let new_terminal_button = IconButton::new("new-terminal", IconName::Plus)
                        .icon_size(IconSize::Small)
                        .tooltip(|_window, cx| {
                            Tooltip::for_action(
                                "New Terminal",
                                &workspace::NewTerminal::default(),
                                cx,
                            )
                        })
                        .on_click({
                            let workspace = workspace.clone();
                            let weak_self = weak_self.clone();
                            move |_, window, cx| {
                                let Some(workspace) = workspace.upgrade() else {
                                    return;
                                };
                                workspace.update(cx, |workspace, cx| {
                                    let working_directory =
                                        default_working_directory(workspace, cx);
                                    let _ = weak_self.update(cx, |panel, cx| {
                                        panel
                                            .add_terminal_shell(
                                                false,
                                                working_directory,
                                                RevealStrategy::Always,
                                                window,
                                                cx,
                                            )
                                            .detach_and_log_err(cx);
                                    });
                                });
                            }
                        });
                    // Without the task-spawn callbacks registered (e.g.
                    // `tasks_ui` not initialized), render the plain "New
                    // Terminal" button instead of a split button whose right
                    // half would be empty.
                    match cx.try_global::<workspace::SpawnTaskMenuCallbacks>() {
                        Some(callbacks) => SplitButton::new(
                            new_terminal_button,
                            div()
                                .debug_selector(|| "spawn-task".into())
                                .child((callbacks.render_button)(
                                    workspace.clone(),
                                    anchor,
                                    cx,
                                ))
                                .into_any_element(),
                        )
                        .style(SplitButtonStyle::Transparent)
                        .into_any_element(),
                        None => new_terminal_button.into_any_element(),
                    }
                })
                .when_some(split_menu_context.clone(), |this, split_menu_context| {
                    this.when_some(
                        split_item_context_menu_handle.clone(),
                        |this, split_item_context_menu_handle| {
                            this.child(
                                PopoverMenu::new("terminal-pane-tab-bar-split")
                                    .trigger_with_tooltip(
                                        IconButton::new("terminal-pane-split", IconName::Split)
                                            .icon_size(IconSize::Small)
                                            .disabled(!has_terminals),
                                        Tooltip::text("Split Pane"),
                                    )
                                    .anchor(Anchor::TopRight)
                                    .with_handle(split_item_context_menu_handle)
                                    .menu(move |window, cx| {
                                        ContextMenu::build(window, cx, |menu, _, _| {
                                            menu.context(split_menu_context.clone())
                                                .action(
                                                    "Split Right",
                                                    SplitRight::default().boxed_clone(),
                                                )
                                                .action(
                                                    "Split Left",
                                                    SplitLeft::default().boxed_clone(),
                                                )
                                                .action(
                                                    "Split Up",
                                                    SplitUp::default().boxed_clone(),
                                                )
                                                .action(
                                                    "Split Down",
                                                    SplitDown::default().boxed_clone(),
                                                )
                                        })
                                        .into()
                                    }),
                            )
                        },
                    )
                })
                .when_some(active_pane.clone(), |this, active_pane| {
                    this.child(
                        IconButton::new("toggle_zoom", IconName::Maximize)
                            .icon_size(IconSize::Small)
                            .disabled(!has_terminals)
                            .toggle_state(zoomed)
                            .selected_icon(IconName::Minimize)
                            .on_click({
                                let pane = active_pane.downgrade();
                                move |_, window, cx| {
                                    let Some(pane) = pane.upgrade() else {
                                        return;
                                    };
                                    pane.update(cx, |pane, cx| {
                                        pane.toggle_zoom(&workspace::ToggleZoom, window, cx);
                                    });
                                }
                            })
                            .tooltip(move |_window, cx| {
                                Tooltip::for_action(
                                    if zoomed { "Zoom Out" } else { "Zoom In" },
                                    &ToggleZoom,
                                    cx,
                                )
                            }),
                    )
                })
                .into_any_element(),
        )
    }

    /// Returns every item in the panel in display order: groups (pages), then
    /// panes in each group, then items in each pane. A split terminal therefore
    /// renders one tab per terminal instance, matching VS Code's terminal tabs.
    fn visible_tab_entries(&self, cx: &App) -> Vec<TerminalTabEntry> {
        let mut entries = Vec::new();
        for (group_ix, group) in self.groups.iter().enumerate() {
            for pane in group.group.panes() {
                for (ix_in_pane, item) in pane.read(cx).items().enumerate() {
                    entries.push(TerminalTabEntry {
                        group_ix,
                        group_id: group.id,
                        pane: pane.clone(),
                        item_id: item.item_id(),
                        ix_in_pane,
                    });
                }
            }
        }
        entries
    }

    fn show_tab_strip(&self, cx: &App) -> bool {
        self.visible_tab_entries(cx).len() > 1
    }

    fn active_tab_matches(
        active_group_id: Option<TerminalGroupId>,
        active_pane_id: Option<EntityId>,
        active_item_id: Option<EntityId>,
        entry: &TerminalTabEntry,
    ) -> bool {
        Some(entry.group_id) == active_group_id
            && Some(entry.pane.entity_id()) == active_pane_id
            && Some(entry.item_id) == active_item_id
    }

    fn render_tab_strip_children(
        &self,
        entries: &[TerminalTabEntry],
        tab_orientation: TabOrientation,
        element_prefix: &'static str,
        append_id: &'static str,
        show_append_target: bool,
        window: &Window,
        cx: &App,
    ) -> Vec<AnyElement> {
        let active_group_id = self.active_group_id();
        let active_pane_id = self.active_pane().map(|pane| pane.entity_id());
        let active_item_id = self.active_pane().and_then(|pane| {
            pane.read(cx)
                .active_item()
                .map(|item| item.item_id())
        });

        let mut rows: Vec<(&TerminalTabEntry, Box<dyn workspace::item::ItemHandle>)> = Vec::new();
        for entry in entries {
            if let Some(item) = entry.pane.read(cx).item_for_index(entry.ix_in_pane) {
                rows.push((entry, item.boxed_clone()));
            }
        }
        if rows.is_empty() {
            return Vec::new();
        }
        let item_handles: Vec<Box<dyn workspace::item::ItemHandle>> =
            rows.iter().map(|(_, item)| item.boxed_clone()).collect();
        let details = workspace::tab_details(&item_handles, window, cx);
        let active_entry_ix = rows.iter().position(|(entry, _)| {
            Self::active_tab_matches(
                active_group_id,
                active_pane_id,
                active_item_id,
                entry,
            )
        });
        let total_tabs = rows.len();
        let has_clean = rows.iter().any(|(_, item)| !item.is_dirty(cx));
        let has_multibuffer = rows
            .iter()
            .any(|(_, item)| item.buffer_kind(cx) == ItemBufferKind::Multibuffer);
        let weak_panel = self.weak_self.clone();

        let mut children = Vec::new();
        for (ix, (entry, item)) in rows.iter().enumerate() {
            let is_active = active_entry_ix == Some(ix);
            let ordering = match active_entry_ix {
                Some(active_ix) => ix.cmp(&active_ix),
                None => cmp::Ordering::Equal,
            };
            let strip_position = if ix == 0 {
                TabPosition::First
            } else if ix + 1 == total_tabs {
                TabPosition::Last
            } else {
                TabPosition::Middle(ordering)
            };
            let detail = details[ix];
            let item_id = entry.item_id;
            let group_id = entry.group_id;
            let pane = entry.pane.clone();
            let tab_id = ElementId::from((element_prefix, item_id));

            let tab = Tab::new(tab_id.clone())
                .orientation(tab_orientation)
                .position(strip_position)
                .toggle_state(is_active)
                .start_slot::<ui::Icon>(item.tab_icon(window, cx))
                .on_click({
                    let weak_panel = weak_panel.clone();
                    let pane = pane.clone();
                    let item_handle = item.boxed_clone();
                    move |event: &ClickEvent, window, cx| {
                        if event.click_count() > 1 {
                            let extra_actions =
                                item_handle.tab_extra_context_menu_actions(window, cx);
                            if let Some((_, action)) = extra_actions
                                .into_iter()
                                .find(|(label, _)| label.as_ref() == "Rename")
                            {
                                if !item_handle.handle_tab_context_menu_action(
                                    &*action, window, cx,
                                ) {
                                    let focus_handle = item_handle.item_focus_handle(cx);
                                    focus_handle.dispatch_action(&*action, window, cx);
                                }
                                return;
                            }
                        }
                        let _ = weak_panel.update(cx, |panel, cx| {
                            panel.activate_tab(group_id, &pane, item_id, true, window, cx);
                        });
                    }
                })
                .on_aux_click({
                    let pane = pane.clone();
                    move |event: &ClickEvent, window, cx| {
                        if !event.is_middle_click() {
                            return;
                        }
                        pane.update(cx, |pane, cx| {
                            pane.close_item_by_id(
                                item_id,
                                pane::SaveIntent::Skip,
                                window,
                                cx,
                            )
                            .detach_and_log_err(cx);
                        });
                        cx.stop_propagation();
                    }
                })
                .on_drag(
                    DraggedTab {
                        item: item.boxed_clone(),
                        pane: pane.clone(),
                        detail,
                        is_active,
                        ix: entry.ix_in_pane,
                    },
                    |tab, _, _, cx| cx.new(|_| tab.clone()),
                )
                .drag_over::<DraggedTab>({
                    let weak_panel = weak_panel.clone();
                    let target_pane = pane.clone();
                    let target_group_id = group_id;
                    move |tab, dragged_tab: &DraggedTab, _, cx| {
                        let mut styled_tab = tab.border_0();
                        let (before_target, after_target) = weak_panel
                            .read_with(cx, |panel, _| {
                                panel.strip_drop_indicator(
                                    &dragged_tab.pane,
                                    dragged_tab.item.downcast::<TerminalView>().is_some(),
                                    target_group_id,
                                    &target_pane,
                                )
                            })
                            .ok()
                            .unwrap_or((false, false));
                        if before_target || after_target {
                            styled_tab = styled_tab
                                .bg(cx.theme().colors().drop_target_background)
                                .border_color(cx.theme().colors().drop_target_border);
                        }
                        match tab_orientation {
                            TabOrientation::Horizontal => {
                                if before_target {
                                    styled_tab = styled_tab.border_l_2();
                                } else if after_target {
                                    styled_tab = styled_tab.border_r_2();
                                }
                            }
                            TabOrientation::Vertical | TabOrientation::VerticalRight => {
                                if before_target {
                                    styled_tab = styled_tab.border_t_2();
                                } else if after_target {
                                    styled_tab = styled_tab.border_b_2();
                                }
                            }
                        }
                        styled_tab
                    }
                })
                .drag_over::<DraggedSelection>(|tab, _, _, cx| {
                    tab.bg(cx.theme().colors().drop_target_background)
                })
                .drag_over::<ExternalPaths>(|tab, _, _, cx| {
                    tab.bg(cx.theme().colors().drop_target_background)
                })
                .drag_over::<ProjectEntryId>(|tab, _, _, cx| {
                    tab.bg(cx.theme().colors().drop_target_background)
                })
                .can_drop({
                    let pane = pane.clone();
                    move |dropped, window, cx| {
                        can_drop_terminal_payload(&pane, dropped, window, cx)
                    }
                })
                .on_drop({
                    let weak_panel = weak_panel.clone();
                    let target_pane = pane.clone();
                    move |dragged_tab: &DraggedTab, window, cx| {
                        let _ = weak_panel.update(cx, |panel, cx| {
                            panel.handle_strip_tab_drop(
                                dragged_tab,
                                group_id,
                                &target_pane,
                                window,
                                cx,
                            );
                        });
                    }
                })
                .on_drop({
                    let pane = pane.clone();
                    move |selection: &DraggedSelection, window, cx| {
                        handle_payload_drop_on_pane(&pane, selection, window, cx);
                    }
                })
                .on_drop({
                    let pane = pane.clone();
                    move |paths: &ExternalPaths, window, cx| {
                        handle_payload_drop_on_pane(&pane, paths, window, cx);
                    }
                })
                .on_drop({
                    let pane = pane.clone();
                    move |entry_id: &ProjectEntryId, window, cx| {
                        handle_payload_drop_on_pane(&pane, entry_id, window, cx);
                    }
                })
                .start_slot::<ui::Indicator>(workspace::render_item_indicator(
                    item.boxed_clone(),
                    cx,
                ))
                .end_slot(
                    IconButton::new(("close-terminal-tab", item_id), IconName::Close)
                        .shape(IconButtonShape::Square)
                        .icon_color(Color::Muted)
                        .size(ButtonSize::None)
                        .icon_size(IconSize::Small)
                        .on_click({
                            let pane = pane.clone();
                            move |_, window, cx| {
                                pane.update(cx, |pane, cx| {
                                    pane.close_item_by_id(
                                        item_id,
                                        pane::SaveIntent::Skip,
                                        window,
                                        cx,
                                    )
                                    .detach_and_log_err(cx);
                                });
                            }
                        }),
                )
                .child(item.tab_content(
                    TabContentParams {
                        detail: Some(detail),
                        selected: is_active,
                        preview: false,
                        deemphasized: false,
                        max_title_len: None,
                        truncate_title_middle: matches!(
                            tab_orientation,
                            TabOrientation::Vertical | TabOrientation::VerticalRight
                        ),
                    },
                    window,
                    cx,
                ));

            let menu_pane = pane.clone();
            let menu_weak_panel = weak_panel.clone();
            let menu_context = item.item_focus_handle(cx);
            let item_handle = item.boxed_clone();
            let has_left = ix > 0;
            let has_right = ix + 1 < total_tabs;
            let show_unsplit = self
                .groups
                .get(entry.group_ix)
                .is_some_and(|group| group.group.panes().len() > 1);
            let tab = right_click_menu(tab_id)
                .trigger(|_, _, _| tab)
                .menu(move |window, cx| {
                    let menu_item_handle = item_handle.clone();
                    let extra_actions = item_handle.tab_extra_context_menu_actions(window, cx);
                    let weak_panel = menu_weak_panel.clone();
                    let menu_pane = menu_pane.clone();
                    let make_close_entry = {
                        let menu_pane = menu_pane.clone();
                        move |label: &'static str,
                              action: Box<dyn gpui::Action>,
                              disabled: bool,
                              scope: CloseScope|
                              -> ContextMenuItem {
                            let weak_panel = weak_panel.clone();
                            let pane = menu_pane.clone();
                            ContextMenuItem::Entry(
                                ContextMenuEntry::new(label)
                                    .action(action)
                                    .disabled(disabled)
                                    .handler(move |window, cx| {
                                        let _ = weak_panel.update(cx, |panel, cx| {
                                            panel.close_tab_scope(
                                                Some((group_id, &pane, item_id)),
                                                scope,
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            )
                        }
                    };
                    ContextMenu::build(window, cx, |mut menu, _window, _cx| {
                        menu = menu.context(menu_context.clone());
                        menu = menu
                            .item(make_close_entry(
                                "Close",
                                Box::new(CloseActiveItem {
                                    save_intent: None,
                                    close_pinned: true,
                                }),
                                false,
                                CloseScope::Active,
                            ))
                            .item(make_close_entry(
                                "Close Others",
                                Box::new(CloseOtherItems::default()),
                                total_tabs <= 1,
                                CloseScope::Others,
                            ))
                            .when(has_multibuffer, |menu| {
                                menu.item(make_close_entry(
                                    "Close Multibuffers",
                                    Box::new(CloseMultibufferItems::default()),
                                    false,
                                    CloseScope::Multibuffer,
                                ))
                            })
                            .separator()
                            .item(make_close_entry(
                                "Close Left",
                                Box::new(CloseItemsToTheLeft::default()),
                                !has_left,
                                CloseScope::Left,
                            ))
                            .item(make_close_entry(
                                "Close Right",
                                Box::new(CloseItemsToTheRight::default()),
                                !has_right,
                                CloseScope::Right,
                            ))
                            .separator()
                            .item(make_close_entry(
                                "Close Clean",
                                Box::new(CloseCleanItems::default()),
                                !has_clean,
                                CloseScope::Clean,
                            ))
                            .item(make_close_entry(
                                "Close All",
                                Box::new(CloseAllItems::default()),
                                false,
                                CloseScope::All,
                            ));
                        if show_unsplit {
                            let weak_panel = menu_weak_panel.clone();
                            let pane = menu_pane.clone();
                            menu = menu.separator().entry(
                                "Unsplit",
                                None,
                                move |_window, cx| {
                                    let _ = weak_panel.update(cx, |panel, cx| {
                                        panel.unsplit_pane(group_id, &pane, cx);
                                    });
                                },
                            );
                        }
                        if !extra_actions.is_empty() {
                            menu = menu.separator();
                            for (label, action) in extra_actions {
                                let focus_handle = menu_context.clone();
                                let item_handle = menu_item_handle.clone();
                                let action_for_handler = action.boxed_clone();
                                menu = menu.item(ContextMenuItem::Entry(
                                    ContextMenuEntry::new(label)
                                        .action(action)
                                        .handler(move |window, cx| {
                                            if !item_handle.handle_tab_context_menu_action(
                                                &*action_for_handler,
                                                window,
                                                cx,
                                            ) {
                                                focus_handle.dispatch_action(
                                                    &*action_for_handler,
                                                    window,
                                                    cx,
                                                );
                                            }
                                        }),
                                ));
                            }
                        }
                        menu
                    })
                });
            children.push(tab.into_any_element());
        }

        if show_append_target {
            let active_pane = self.active_pane();
            let append = div()
                .id(append_id)
                .debug_selector(|| "terminal-tab-strip-append".into())
                .min_w_6()
                .h(Tab::container_height(cx))
                .flex_grow_1()
                .child("")
                .drag_over::<DraggedTab>(|bar, _, _, cx| {
                    bar.bg(cx.theme().colors().drop_target_background)
                })
                .drag_over::<DraggedSelection>(|bar, _, _, cx| {
                    bar.bg(cx.theme().colors().drop_target_background)
                })
                .drag_over::<ExternalPaths>(|bar, _, _, cx| {
                    bar.bg(cx.theme().colors().drop_target_background)
                })
                .drag_over::<ProjectEntryId>(|bar, _, _, cx| {
                    bar.bg(cx.theme().colors().drop_target_background)
                })
                .on_drop({
                    let weak_panel = weak_panel.clone();
                    move |dragged_tab: &DraggedTab, window, cx| {
                        let _ = weak_panel.update(cx, |panel, cx| {
                            panel.handle_append_tab_drop(dragged_tab, window, cx);
                        });
                    }
                })
                .when_some(active_pane.clone(), |this, pane| {
                    this.can_drop({
                        let pane = pane.clone();
                        move |dropped, window, cx| {
                            can_drop_terminal_payload(&pane, dropped, window, cx)
                        }
                    })
                    .on_drop({
                        let pane = pane.clone();
                        move |selection: &DraggedSelection, window, cx| {
                            handle_payload_drop_on_pane(&pane, selection, window, cx);
                        }
                    })
                    .on_drop({
                        let pane = pane.clone();
                        move |paths: &ExternalPaths, window, cx| {
                            handle_payload_drop_on_pane(&pane, paths, window, cx);
                        }
                    })
                    .on_drop({
                        let pane = pane.clone();
                        move |entry_id: &ProjectEntryId, window, cx| {
                            handle_payload_drop_on_pane(&pane, entry_id, window, cx);
                        }
                    })
                })
                .on_click({
                    let weak_panel = weak_panel.clone();
                    move |event: &ClickEvent, window, cx| {
                        if event.click_count() != 2 {
                            return;
                        }
                        let _ = weak_panel.update(cx, |panel, cx| {
                            let working_directory = panel
                                .workspace
                                .read_with(cx, |workspace, cx| {
                                    default_working_directory(workspace, cx)
                                })
                                .ok()
                                .flatten();
                            panel
                                .add_terminal_shell(
                                    false,
                                    working_directory,
                                    RevealStrategy::Always,
                                    window,
                                    cx,
                                )
                                .detach_and_log_err(cx);
                        });
                    }
                });
            children.push(append.into_any_element());
        }

        children
    }

    fn render_unified_tab_bar_readonly(
        &self,
        orientation: TerminalTabBarLayout,
        window: &Window,
        cx: &App,
    ) -> Option<AnyElement> {
        let entries = self.visible_tab_entries(cx);
        if entries.is_empty() {
            return None;
        }
        let settings = TerminalSettings::get_global(cx);
        let tab_bar_side = settings.tab_bar_side;
        let tab_bar_width = settings.tab_bar_width;
        let tab_orientation = match orientation {
            TerminalTabBarLayout::Horizontal => TabOrientation::Horizontal,
            TerminalTabBarLayout::Vertical => match tab_bar_side {
                TerminalTabBarSide::Left => TabOrientation::Vertical,
                TerminalTabBarSide::Right => TabOrientation::VerticalRight,
            },
        };
        let children = self.render_tab_strip_children(
            &entries,
            tab_orientation,
            "terminal-tab",
            "terminal-tab-strip-append",
            true,
            window,
            cx,
        );

        match orientation {
            TerminalTabBarLayout::Horizontal => {
                let buttons = self.render_action_buttons_readonly(Anchor::TopRight, cx);
                let tab_bar = TabBar::new("terminal-tab-bar")
                    .track_scroll(&self.tabs_scroll_handle)
                    .children(children);
                let tab_bar = match buttons {
                    Some(buttons) => tab_bar.end_child(buttons),
                    None => tab_bar,
                };
                Some(
                    div()
                        .debug_selector(|| "terminal-unified-tab-bar".into())
                        .flex()
                        .w_full()
                        .flex_none()
                        .child(tab_bar)
                        .into_any_element(),
                )
            }
            TerminalTabBarLayout::Vertical => {
                let border_color = cx.theme().colors().border;
                Some(
                    v_flex()
                        .id("terminal-vertical-tab-bar")
                        .debug_selector(|| "terminal-unified-tab-bar".into())
                        .flex_none()
                        .w(tab_bar_width)
                        .max_w(relative(0.5))
                        .h_full()
                        .bg(cx.theme().colors().tab_bar_background)
                        .when(tab_bar_side == TerminalTabBarSide::Left, |this| {
                            this.border_r_1()
                        })
                        .when(tab_bar_side == TerminalTabBarSide::Right, |this| {
                            this.border_l_1()
                        })
                        .border_color(border_color)
                        .child(
                            v_flex()
                                .id("terminal-vertical-tabs")
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .overflow_y_scroll()
                                .track_scroll(&self.tabs_scroll_handle)
                                .children(children),
                        )
                        .into_any_element(),
                )
            }
        }
    }

    /// Fixed horizontal action bar used when the tab strip is absent (single
    /// page) or when vertical tabs are used. The buttons never consume the
    /// vertical tab column or the terminal content area.
    fn render_fixed_action_bar(&self, cx: &App) -> Option<AnyElement> {
        let buttons = self.render_action_buttons_readonly(Anchor::TopRight, cx)?;
        Some(
            h_flex()
                .id("terminal-tab-bar-action-bar")
                .debug_selector(|| "terminal-tab-bar-action-bar".into())
                .flex_none()
                .w_full()
                .h(ui::Tab::container_height(cx))
                .px(DynamicSpacing::Base06.rems(cx))
                .justify_end()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .child(buttons)
                .into_any_element(),
        )
    }

    fn render_dock_header_tab_strip(&self, window: &Window, cx: &App) -> Option<AnyElement> {
        let entries = self.visible_tab_entries(cx);
        if entries.is_empty() {
            return None;
        }
        let children = self.render_tab_strip_children(
            &entries,
            TabOrientation::Horizontal,
            "dock-header-terminal-tab",
            "dock-header-terminal-tab-append",
            true,
            window,
            cx,
        );
        if children.is_empty() {
            return None;
        }
        Some(
            div()
                .debug_selector(|| "terminal-dock-header-tab-strip".into())
                .flex()
                .w_full()
                .flex_none()
                .child(
                    TabBar::new("terminal-dock-header-tab-bar")
                        .track_scroll(&self.tabs_scroll_handle)
                        .children(children),
                )
                .into_any_element(),
        )
    }

    fn serialization_key(workspace: &Workspace) -> Option<String> {
        workspace
            .database_id()
            .map(|id| i64::from(id).to_string())
            .or(workspace.session_id())
            .map(|id| format!("{:?}-{:?}", TERMINAL_PANEL_KEY, id))
    }

    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        let terminal_panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            cx.new(|cx| TerminalPanel::new(workspace, window, cx))
        })?;

        workspace
            .update(&mut cx, |workspace, _| {
                workspace.set_terminal_provider(TerminalProvider(terminal_panel.clone()))
            })
            .ok();

        terminal_panel.update_in(&mut cx, |panel, window, cx| {
            panel.restoring = true;
            panel._restoration = cx.spawn_in(window, {
                let workspace = workspace.clone();
                async move |terminal_panel, cx| {
                    let restored =
                        Self::restore_serialized_state(workspace, terminal_panel.clone(), cx)
                            .await
                            .log_err()
                            .unwrap_or(false);
                    let default_shell_task = terminal_panel
                        .update_in(cx, |terminal_panel, window, cx| {
                            terminal_panel.finish_restoration(restored, window, cx)
                        })
                        .ok()
                        .flatten();
                    if let Some(task) = default_shell_task {
                        task.await.log_err();
                    }
                }
            });
        })?;

        Ok(terminal_panel)
    }

    fn finish_restoration(
        &mut self,
        restored: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<WeakEntity<Terminal>>>> {
        self.restoring = false;
        let has_terminals = self.has_terminals(cx);
        if restored || has_terminals {
            self.serialize(cx);
        }
        cx.notify();
        if self.active && self.has_no_terminals(cx) {
            let working_directory = self
                .workspace
                .update(cx, |workspace, cx| default_working_directory(workspace, cx))
                .ok()
                .flatten();
            Some(self.add_terminal_shell(
                false,
                working_directory,
                RevealStrategy::Always,
                window,
                cx,
            ))
        } else {
            None
        }
    }

    async fn restore_serialized_state(
        workspace: WeakEntity<Workspace>,
        terminal_panel: WeakEntity<Self>,
        cx: &mut AsyncWindowContext,
    ) -> Result<bool> {
        let mut restored = false;
        if let Some((database_id, serialization_key, kvp)) = workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .database_id()
                    .zip(TerminalPanel::serialization_key(workspace))
                    .map(|(id, key)| (id, key, KeyValueStore::global(cx)))
            })
            .ok()
            .flatten()
            && let Some(serialized_panel) = cx
                .background_spawn(async move { kvp.read_kvp(&serialization_key) })
                .await
                .log_err()
                .flatten()
                .map(|panel| serde_json::from_str::<SerializedTerminalPanel>(&panel))
                .transpose()
                .log_err()
                .flatten()
        {
            let started_at = std::time::Instant::now();
            let deserialized = workspace
                .update_in(cx, |workspace, window, cx| {
                    deserialize_terminal_panel(
                        workspace.weak_handle(),
                        workspace.project().clone(),
                        database_id,
                        serialized_panel,
                        terminal_panel.clone(),
                        window,
                        cx,
                    )
                })?
                .await;
            if let Some(restored_terminals) = deserialized.log_err() {
                restored = restored_terminals > 0;
                log::debug!(
                    "terminal panel: restored {restored_terminals} serialized terminal(s) in {:?}",
                    started_at.elapsed()
                );
            }
        }

        // Since panels/docks are loaded outside from the workspace, we cleanup here, instead of through the workspace.
        let cleanup = workspace.update_in(cx, |workspace, window, cx| {
            let alive_item_ids = terminal_panel.upgrade().map(|terminal_panel| {
                terminal_panel
                    .read(cx)
                    .panes()
                    .into_iter()
                    .flat_map(|pane| pane.read(cx).items())
                    .map(|item| item.item_id().as_u64() as ItemId)
                    .collect::<Vec<_>>()
            });
            alive_item_ids
                .zip(workspace.database_id())
                .map(|(alive_item_ids, workspace_id)| {
                    let cleanup_task =
                        TerminalView::cleanup(workspace_id, alive_item_ids.clone(), window, cx);
                    (cleanup_task, alive_item_ids)
                })
        })?;
        if let Some((cleanup_task, alive_item_ids)) = cleanup {
            cleanup_task.await.log_err();
            terminal_panel
                .update(cx, |terminal_panel, cx| {
                    let terminals_to_reserialize = terminal_panel
                        .panes()
                        .into_iter()
                        .flat_map(|pane| {
                            pane.read(cx)
                                .items()
                                .filter(|item| {
                                    !alive_item_ids.contains(&(item.item_id().as_u64() as ItemId))
                                })
                                .filter_map(|item| item.act_as::<TerminalView>(cx))
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>();
                    for terminal_view in terminals_to_reserialize {
                        terminal_view.update(cx, |terminal_view, cx| {
                            terminal_view.mark_needs_serialize(cx)
                        });
                    }
                })
                .ok();
        }

        let should_focus = workspace
            .update_in(cx, |workspace, window, cx| {
                !workspace.has_active_modal(window, cx)
                    && terminal_panel.upgrade().is_some_and(|terminal_panel| {
                        workspace.active_item(cx).is_none()
                            && workspace
                                .is_dock_at_position_open(terminal_panel.position(window, cx), cx)
                    })
            })
            .unwrap_or(false);
        if should_focus {
            terminal_panel
                .update_in(cx, |panel, window, cx| {
                    if let Some(active_pane) = panel.active_pane() {
                        active_pane.update(cx, |pane, cx| {
                            pane.focus_active_item(window, cx);
                        });
                    }
                })
                .ok();
        }
        Ok(restored)
    }

    /// Returns the child index of the selected tab in the unified strip.
    ///
    /// The unified strip renders one child per entry in `visible_tab_entries`
    /// order, followed by the append drop target, so an entry's flat index is
    /// also its child index. An empty active pane has no selected tab and
    /// yields `None`.
    fn active_tab_child_index(&self, cx: &App) -> Option<usize> {
        let active_group_id = self.active_group_id();
        let active_pane_id = self.active_pane().map(|pane| pane.entity_id());
        let active_item_id = self
            .active_pane()
            .and_then(|pane| pane.read(cx).active_item().map(|item| item.item_id()));
        self.visible_tab_entries(cx)
            .iter()
            .position(|entry| {
                Self::active_tab_matches(
                    active_group_id,
                    active_pane_id,
                    active_item_id,
                    entry,
                )
            })
    }

    /// Keep the active tab visible in the unified strip.
    fn scroll_active_tab_into_view(&mut self, cx: &App) {
        if let Some(child_ix) = self.active_tab_child_index(cx) {
            self.tabs_scroll_handle.scroll_to_item(child_ix);
        }
    }

    pub(crate) fn rollback_failed_split_drop(
        &mut self,
        group_id: TerminalGroupId,
        new_pane: &Entity<Pane>,
        previous_active_pane: Entity<Pane>,
        previous_active_group_id: Option<TerminalGroupId>,
        cx: &mut Context<Self>,
    ) {
        let Some(gix) = self.group_ix_for_id(group_id) else {
            return;
        };
        let group = &mut self.groups[gix];
        if !group.group.remove(new_pane).unwrap_or(false) {
            return;
        }
        if group.active_pane.entity_id() == new_pane.entity_id() {
            group.active_pane = if group
                .group
                .panes()
                .iter()
                .any(|pane| pane.entity_id() == previous_active_pane.entity_id())
            {
                previous_active_pane
            } else {
                group.group.first_pane()
            };
        }
        if let Some(previous_active_group_id) = previous_active_group_id
            && let Some(ix) = self.group_ix_for_id(previous_active_group_id)
        {
            self.active_group_ix = ix;
        } else {
            self.active_group_ix = gix.min(self.groups.len().saturating_sub(1));
        }
        self.serialize(cx);
        cx.notify();
    }

    fn handle_pane_event(
        &mut self,
        pane: &Entity<Pane>,
        event: &pane::Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            pane::Event::ActivateItem { local, .. } => {
                let Some(gix) = self.group_ix_for_pane(pane) else {
                    return;
                };
                let is_active_pane = self
                    .active_pane()
                    .is_some_and(|active| active.entity_id() == pane.entity_id());
                if *local || is_active_pane {
                    self.active_group_ix = gix;
                    self.groups[gix].active_pane = pane.clone();
                    cx.notify();
                    self.scroll_active_tab_into_view(cx);
                }
                self.serialize(cx);
            }
            pane::Event::RemovedItem { item } => {
                // The workspace only emits item events for its center panes, so
                // forward them for the terminal panel's panes too, letting
                // listeners like the tab switcher see terminals being closed.
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |_, cx| {
                        cx.emit(workspace::Event::ItemRemoved {
                            item_id: item.item_id(),
                        })
                    });
                }
                self.serialize(cx);
            }
            pane::Event::Remove { focus_on_pane } => {
                let Some(gix) = self.group_ix_for_pane(pane) else {
                    cx.notify();
                    return;
                };
                let was_focused =
                    pane.read(cx).has_focus(window, cx) || self.focus_handle.is_focused(window);
                let pane_count = self.groups[gix].group.panes().len();
                if pane_count > 1 {
                    let _ = self.groups[gix].group.remove(pane);
                    let remaining: Vec<Entity<Pane>> = self.groups[gix]
                        .group
                        .panes()
                        .into_iter()
                        .cloned()
                        .collect();
                    let focus_target = focus_on_pane
                        .as_ref()
                        .filter(|candidate| {
                            remaining
                                .iter()
                                .any(|pane| pane.entity_id() == candidate.entity_id())
                        })
                        .cloned()
                        .or_else(|| {
                            remaining
                                .iter()
                                .find(|candidate| {
                                    candidate.entity_id()
                                        == self.groups[gix].active_pane.entity_id()
                                })
                                .cloned()
                        })
                        .or_else(|| remaining.last().cloned());
                    if let Some(focus_target) = focus_target {
                        self.groups[gix].active_pane = focus_target.clone();
                        if was_focused {
                            focus_target.focus_handle(cx).focus(window, cx);
                        }
                    }
                } else if self.groups.len() > 1 {
                    let active_id = self.active_group_id();
                    let removed_active = active_id == Some(self.groups[gix].id);
                    self.groups.remove(gix);
                    if let Some(active_id) = active_id
                        && !removed_active
                        && let Some(ix) = self.group_ix_for_id(active_id)
                    {
                        self.active_group_ix = ix;
                    } else {
                        self.active_group_ix = cmp::min(gix, self.groups.len() - 1);
                    }
                    if was_focused
                        && let Some(target) = self.active_pane()
                    {
                        target.focus_handle(cx).focus(window, cx);
                    }
                } else {
                    // Keep the unique empty placeholder pane/group instead of
                    // closing the panel; splits and zoom stay disabled until a
                    // terminal spawns again.
                    let was_zoomed = self.is_zoomed;
                    self.is_zoomed = false;
                    self.reserved_initial_pane = None;
                    pane.update(cx, |pane, cx| {
                        pane.set_zoomed(false, cx);
                    });
                    self.groups[0].active_pane = self.groups[0].group.first_pane();
                    self.active_group_ix = 0;
                    if was_zoomed {
                        cx.emit(PanelEvent::ZoomOut);
                    }
                }
                cx.notify();
            }
            pane::Event::ZoomIn => {
                self.is_zoomed = true;
                for pane in self.all_page_panes() {
                    pane.update(cx, |pane, cx| {
                        pane.set_zoomed(true, cx);
                    })
                }
                cx.emit(PanelEvent::ZoomIn);
                cx.notify();
            }
            pane::Event::ZoomOut => {
                self.is_zoomed = false;
                for pane in self.all_page_panes() {
                    pane.update(cx, |pane, cx| {
                        pane.set_zoomed(false, cx);
                    })
                }
                cx.emit(PanelEvent::ZoomOut);
                cx.notify();
            }
            pane::Event::AddItem { item } => {
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        item.added_to_pane(workspace, pane.clone(), window, cx);
                        cx.emit(workspace::Event::ItemAdded {
                            item: item.boxed_clone(),
                        });
                    })
                }
                self.serialize(cx);
            }
            &pane::Event::Split { direction, mode } => {
                match mode {
                    SplitMode::ClonePane | SplitMode::EmptyPane => {
                        let clone = matches!(mode, SplitMode::ClonePane);
                        if let Some(group_id) = self.group_id_for_pane(pane) {
                            self.add_split_terminal(
                                clone,
                                group_id,
                                pane.downgrade(),
                                direction,
                                RevealStrategy::Always,
                                window,
                                cx,
                            )
                            .detach_and_log_err(cx);
                        }
                    }
                    SplitMode::MovePane => {
                        self.split_move_active_item(pane, direction, window, cx);
                    }
                };
            }
            pane::Event::Focus => {
                if let Some(gix) = self.group_ix_for_pane(pane) {
                    self.active_group_ix = gix;
                    self.groups[gix].active_pane = pane.clone();
                    cx.notify();
                    self.scroll_active_tab_into_view(cx);
                }
            }
            pane::Event::ItemPinned | pane::Event::ItemUnpinned => {
                self.serialize(cx);
            }

            _ => {}
        }
    }

    fn add_split_terminal(
        &mut self,
        clone: bool,
        group_id: TerminalGroupId,
        source_pane: WeakEntity<Pane>,
        direction: SplitDirection,
        reveal_strategy: RevealStrategy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let Some(source) = source_pane.upgrade() else {
            return Task::ready(Err(anyhow!("source terminal pane was closed")));
        };
        let workspace = self.workspace.clone();
        let default_dir = self.workspace.upgrade().and_then(|workspace| {
            let workspace = workspace.read(cx);
            default_working_directory(workspace, cx)
        });
        let terminal_view = if clone {
            source
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
        } else {
            None
        };
        let working_directory = if clone {
            terminal_view
                .as_ref()
                .and_then(|view| view.read(cx).terminal().read(cx).working_directory())
                .or(default_dir)
        } else {
            default_dir
        };

        let target = SpawnTarget::Split {
            group_id,
            source_pane,
            direction,
        };
        let spawn_target = target.clone();
        self.spawn_pending_terminal(target, window, cx, async move |terminal_panel, cx| {
            if workspace.update(cx, |workspace, cx| !is_enabled_in_workspace(workspace, cx))? {
                anyhow::bail!("terminal not yet supported for collaborative projects");
            }
            let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
            let terminal = project
                .update(cx, |project, cx| match terminal_view {
                    Some(view) => project.clone_terminal(
                        &view.read(cx).terminal.clone(),
                        cx,
                        working_directory,
                    ),
                    None => project.create_terminal_shell(working_directory, cx),
                })
                .await;
            match terminal {
                Ok(terminal) => {
                    materialize_terminal_view(
                        workspace,
                        terminal_panel,
                        spawn_target,
                        terminal,
                        reveal_strategy,
                        cx,
                    )
                    .await
                }
                Err(error) => {
                    let message = error.to_string();
                    reveal_failed_terminal(
                        workspace,
                        terminal_panel,
                        spawn_target,
                        message,
                        reveal_strategy,
                        cx,
                    )
                    .await?;
                    Err(error)
                }
            }
        })
    }

    fn split_move_active_item(
        &mut self,
        pane: &Entity<Pane>,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(gix) = self.group_ix_for_pane(pane) else {
            return;
        };
        if self.groups[gix].group.panes().len() <= 1 {
            return;
        }
        let Some(item) = pane.update(cx, |pane, cx| pane.take_active_item(window, cx)) else {
            return;
        };
        let Some(project) = self.current_project(cx) else {
            return;
        };
        let new_pane =
            new_terminal_pane(self.workspace.clone(), project, self.is_zoomed, window, cx);
        new_pane.update(cx, |pane, cx| {
            pane.add_item(item, true, true, None, window, cx);
        });
        self.groups[gix].group.split(pane, &new_pane, direction);
        let _ = self.groups[gix].group.remove(pane);
        self.groups[gix].active_pane = new_pane.clone();
        self.active_group_ix = gix;
        window.focus(&new_pane.focus_handle(cx), cx);
        self.serialize(cx);
        cx.notify();
    }

    pub fn open_terminal(
        workspace: &mut Workspace,
        action: &workspace::OpenTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(terminal_panel) = workspace.panel::<Self>(cx) else {
            return;
        };

        terminal_panel
            .update(cx, |panel, cx| {
                panel.add_terminal_shell(
                    action.local,
                    Some(action.working_directory.clone()),
                    RevealStrategy::Always,
                    window,
                    cx,
                )
            })
            .detach_and_log_err(cx);
    }

    pub fn spawn_task(
        &mut self,
        task: &SpawnInTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Task::ready(Err(anyhow!("failed to read workspace")));
        };

        let project = workspace.read(cx).project().read(cx);

        if project.is_via_collab() {
            return Task::ready(Err(anyhow!("cannot spawn tasks as a guest")));
        }

        let remote_client = project.remote_client();
        let is_windows = project.path_style(cx).is_windows();
        let remote_shell = remote_client
            .as_ref()
            .and_then(|remote_client| remote_client.read(cx).shell());

        let shell = if let Some(remote_shell) = remote_shell
            && task.shell == Shell::System
        {
            Shell::Program(remote_shell)
        } else {
            task.shell.clone()
        };

        let task = prepare_task_for_spawn(task, &shell, is_windows);

        if task.allow_concurrent_runs && task.use_new_terminal {
            return self.spawn_in_new_terminal(task, window, cx);
        }

        let mut terminals_for_task = self.terminals_for_task(&task.full_label, cx);
        let Some(existing) = terminals_for_task.pop() else {
            return self.spawn_in_new_terminal(task, window, cx);
        };

        let (existing_item_index, task_pane, existing_terminal) = existing;
        if task.allow_concurrent_runs {
            return self.replace_terminal(
                task,
                task_pane,
                existing_item_index,
                existing_terminal,
                window,
                cx,
            );
        }

        let (tx, rx) = oneshot::channel();

        self.deferred_tasks.insert(
            task.id.clone(),
            cx.spawn_in(window, async move |terminal_panel, cx| {
                wait_for_terminals_tasks(terminals_for_task, cx).await;
                let task = terminal_panel.update_in(cx, |terminal_panel, window, cx| {
                    if task.use_new_terminal {
                        terminal_panel.spawn_in_new_terminal(task, window, cx)
                    } else {
                        terminal_panel.replace_terminal(
                            task,
                            task_pane,
                            existing_item_index,
                            existing_terminal,
                            window,
                            cx,
                        )
                    }
                });
                if let Ok(task) = task {
                    tx.send(task.await).ok();
                }
            }),
        );

        cx.spawn(async move |_, _| rx.await?)
    }

    fn spawn_in_new_terminal(
        &mut self,
        spawn_task: SpawnInTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let reveal = spawn_task.reveal;
        let reveal_target = spawn_task.reveal_target;
        match reveal_target {
            RevealTarget::Center => self
                .workspace
                .update(cx, |workspace, cx| {
                    Self::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_task(spawn_task, cx)
                    })
                })
                .unwrap_or_else(|e| Task::ready(Err(e))),
            RevealTarget::Dock => self.add_terminal_task(spawn_task, reveal, window, cx),
        }
    }

    /// Create a new Terminal in the current working directory or the user's home directory
    fn new_terminal(
        workspace: &mut Workspace,
        action: &workspace::NewTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let center_pane = workspace.active_pane();
        let center_pane_has_focus = center_pane.focus_handle(cx).contains_focused(window, cx);
        let active_center_item_is_terminal = center_pane
            .read(cx)
            .active_item()
            .is_some_and(|item| item.downcast::<TerminalView>().is_some());

        if center_pane_has_focus && active_center_item_is_terminal {
            let working_directory = default_working_directory(workspace, cx);
            let local = action.local;
            Self::add_center_terminal(workspace, window, cx, move |project, cx| {
                if local {
                    project.create_local_terminal(cx)
                } else {
                    project.create_terminal_shell(working_directory, cx)
                }
            })
            .detach_and_log_err(cx);
            return;
        }

        let Some(terminal_panel) = workspace.panel::<Self>(cx) else {
            return;
        };

        terminal_panel
            .update(cx, |this, cx| {
                this.add_terminal_shell(
                    action.local,
                    default_working_directory(workspace, cx),
                    RevealStrategy::Always,
                    window,
                    cx,
                )
            })
            .detach_and_log_err(cx);
    }

    fn terminals_for_task(
        &self,
        label: &str,
        cx: &mut App,
    ) -> Vec<(usize, Entity<Pane>, Entity<TerminalView>)> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Vec::new();
        };

        let pane_terminal_views = |pane: Entity<Pane>| {
            pane.read(cx)
                .items()
                .enumerate()
                .filter_map(|(index, item)| Some((index, item.act_as::<TerminalView>(cx)?)))
                .filter_map(|(index, terminal_view)| {
                    let task_state = terminal_view.read(cx).terminal().read(cx).task()?;
                    if &task_state.spawned_task.full_label == label {
                        Some((index, terminal_view))
                    } else {
                        None
                    }
                })
                .map(move |(index, terminal_view)| (index, pane.clone(), terminal_view))
        };

        self.all_page_panes()
            .into_iter()
            .flat_map(pane_terminal_views)
            .chain(
                workspace
                    .read(cx)
                    .panes()
                    .iter()
                    .cloned()
                    .flat_map(pane_terminal_views),
            )
            .sorted_by_key(|(_, _, terminal_view)| terminal_view.entity_id())
            .collect()
    }

    fn activate_terminal_view(
        &mut self,
        pane: &Entity<Pane>,
        item_index: usize,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(gix) = self.group_ix_for_pane(pane) {
            self.active_group_ix = gix;
            self.groups[gix].active_pane = pane.clone();
        }
        pane.update(cx, |pane, cx| {
            pane.activate_item(item_index, true, focus, window, cx)
        });
        self.serialize(cx);
        cx.notify();
    }

    pub fn add_center_terminal(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
        create_terminal: impl FnOnce(
            &mut Project,
            &mut Context<Project>,
        ) -> Task<Result<Entity<Terminal>>>
        + 'static,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        if !is_enabled_in_workspace(workspace, cx) {
            return Task::ready(Err(anyhow!(
                "terminal not yet supported for remote projects"
            )));
        }
        let project = workspace.project().downgrade();
        cx.spawn_in(window, async move |workspace, cx| {
            let terminal = project.update(cx, create_terminal)?.await?;

            workspace.update_in(cx, |workspace, window, cx| {
                let terminal_view = cx.new(|cx| {
                    TerminalView::new(
                        terminal.clone(),
                        workspace.weak_handle(),
                        workspace.database_id(),
                        workspace.project().downgrade(),
                        window,
                        cx,
                    )
                });
                // Don't steal focus from an open modal (e.g. the command palette):
                // a background terminal can finish starting up after the user has
                // moved on, and focusing it would dismiss whatever they opened.
                let focus_item = !workspace.has_active_modal(window, cx);
                workspace.add_item_to_active_pane(
                    Box::new(terminal_view),
                    None,
                    focus_item,
                    window,
                    cx,
                );
            })?;
            Ok(terminal.downgrade())
        })
    }

    pub fn add_terminal_task(
        &mut self,
        task: SpawnInTerminal,
        reveal_strategy: RevealStrategy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let workspace = self.workspace.clone();
        let target = self.allocate_new_terminal_target(cx);
        let spawn_target = target.clone();
        self.spawn_pending_terminal(target, window, cx, async move |terminal_panel, cx| {
            if workspace.update(cx, |workspace, cx| !is_enabled_in_workspace(workspace, cx))? {
                anyhow::bail!("terminal not yet supported for remote projects");
            }
            let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
            let terminal = project
                .update(cx, |project, cx| project.create_terminal_task(task, cx))
                .await?;
            materialize_terminal_view(
                workspace,
                terminal_panel,
                spawn_target,
                terminal,
                reveal_strategy,
                cx,
            )
            .await
        })
    }

    fn add_terminal_shell(
        &mut self,
        force_local: bool,
        cwd: Option<PathBuf>,
        reveal_strategy: RevealStrategy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let workspace = self.workspace.clone();
        let target = self.allocate_new_terminal_target(cx);
        let spawn_target = target.clone();
        self.spawn_pending_terminal(target, window, cx, async move |terminal_panel, cx| {
            if workspace.update(cx, |workspace, cx| !is_enabled_in_workspace(workspace, cx))? {
                anyhow::bail!("terminal not yet supported for collaborative projects");
            }
            let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
            let terminal = if force_local {
                project
                    .update(cx, |project, cx| project.create_local_terminal(cx))
                    .await
            } else {
                project
                    .update(cx, |project, cx| project.create_terminal_shell(cwd, cx))
                    .await
            };
            match terminal {
                Ok(terminal) => {
                    materialize_terminal_view(
                        workspace,
                        terminal_panel,
                        spawn_target,
                        terminal,
                        reveal_strategy,
                        cx,
                    )
                    .await
                }
                Err(error) => {
                    let message = error.to_string();
                    reveal_failed_terminal(
                        workspace,
                        terminal_panel,
                        spawn_target,
                        message,
                        reveal_strategy,
                        cx,
                    )
                    .await?;
                    Err(error)
                }
            }
        })
    }

    fn spawn_pending_terminal(
        &mut self,
        target: SpawnTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
        create_terminal: impl AsyncFnOnce(
            WeakEntity<Self>,
            &mut AsyncWindowContext,
        ) -> Result<WeakEntity<Terminal>>
        + 'static,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        self.pending_terminals_to_add += 1;
        cx.notify();
        let cancel_target = target.clone();
        let decrement_when_cancelled = defer({
            let terminal_panel = cx.weak_entity();
            let cx = cx.to_async();
            move || {
                cx.spawn(async move |cx| {
                    terminal_panel
                        .update(cx, |terminal_panel, cx| {
                            terminal_panel.release_spawn_target(&cancel_target, cx);
                            terminal_panel.finish_pending_terminal(cx);
                        })
                        .ok();
                })
                .detach();
            }
        });
        cx.spawn_in(window, async move |terminal_panel, cx| {
            let result = create_terminal(terminal_panel.clone(), cx).await;
            decrement_when_cancelled.abort();
            let failed = result.is_err();
            terminal_panel
                .update(cx, |terminal_panel, cx| {
                    if failed {
                        terminal_panel.release_spawn_target(&target, cx);
                    }
                    terminal_panel.finish_pending_terminal(cx);
                    if result.is_ok() {
                        terminal_panel.serialize(cx);
                    }
                })
                .ok();
            result
        })
    }

    fn finish_pending_terminal(&mut self, cx: &mut Context<Self>) {
        self.pending_terminals_to_add = self.pending_terminals_to_add.saturating_sub(1);
        cx.notify();
    }

    pub(crate) fn serialize(&mut self, cx: &mut Context<Self>) {
        if self.restoring {
            return;
        }
        let Some(serialization_key) = self
            .workspace
            .read_with(cx, |workspace, _| {
                TerminalPanel::serialization_key(workspace)
            })
            .ok()
            .flatten()
        else {
            return;
        };
        let kvp = KeyValueStore::global(cx);
        self.pending_serialization = cx.spawn(async move |terminal_panel, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
            let terminal_panel = terminal_panel.upgrade()?;
            let serialized = terminal_panel.update(cx, |terminal_panel, cx| {
                serialize_terminal_panel(terminal_panel, cx)
            });
            cx.background_spawn(
                async move {
                    kvp.write_kvp(serialization_key, serde_json::to_string(&serialized)?)
                        .await?;
                    anyhow::Ok(())
                }
                .log_err(),
            )
            .await;
            Some(())
        });
    }

    fn replace_terminal(
        &self,
        spawn_task: SpawnInTerminal,
        task_pane: Entity<Pane>,
        terminal_item_index: usize,
        terminal_to_replace: Entity<TerminalView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        let reveal = spawn_task.reveal;
        let task_workspace = self.workspace.clone();
        cx.spawn_in(window, async move |terminal_panel, cx| {
            let project = terminal_panel.update(cx, |this, cx| {
                this.workspace
                    .update(cx, |workspace, _| workspace.project().clone())
            })??;
            let new_terminal = project
                .update(cx, |project, cx| {
                    project.create_terminal_task(spawn_task, cx)
                })
                .await?;
            terminal_to_replace.update_in(cx, |terminal_to_replace, window, cx| {
                terminal_to_replace.set_terminal(new_terminal.clone(), window, cx);
            })?;

            let reveal_target = terminal_panel.update(cx, |panel, _| {
                if panel
                    .panes()
                    .iter()
                    .any(|p| p.entity_id() == task_pane.entity_id())
                {
                    RevealTarget::Dock
                } else {
                    RevealTarget::Center
                }
            })?;

            match reveal {
                RevealStrategy::Always => match reveal_target {
                    RevealTarget::Center => {
                        task_workspace.update_in(cx, |workspace, window, cx| {
                            let did_activate = workspace.activate_item(
                                &terminal_to_replace,
                                true,
                                true,
                                window,
                                cx,
                            );

                            anyhow::ensure!(did_activate, "Failed to retrieve terminal pane");

                            anyhow::Ok(())
                        })??;
                    }
                    RevealTarget::Dock => {
                        terminal_panel.update_in(cx, |terminal_panel, window, cx| {
                            terminal_panel.activate_terminal_view(
                                &task_pane,
                                terminal_item_index,
                                true,
                                window,
                                cx,
                            )
                        })?;

                        cx.spawn(async move |cx| {
                            task_workspace
                                .update_in(cx, |workspace, window, cx| {
                                    workspace.focus_panel::<Self>(window, cx)
                                })
                                .ok()
                        })
                        .detach();
                    }
                },
                RevealStrategy::NoFocus => match reveal_target {
                    RevealTarget::Center => {
                        task_workspace.update_in(cx, |workspace, window, cx| {
                            workspace.active_pane().focus_handle(cx).focus(window, cx);
                        })?;
                    }
                    RevealTarget::Dock => {
                        terminal_panel.update_in(cx, |terminal_panel, window, cx| {
                            terminal_panel.activate_terminal_view(
                                &task_pane,
                                terminal_item_index,
                                false,
                                window,
                                cx,
                            )
                        })?;

                        cx.spawn(async move |cx| {
                            task_workspace
                                .update_in(cx, |workspace, window, cx| {
                                    workspace.open_panel::<Self>(window, cx)
                                })
                                .ok()
                        })
                        .detach();
                    }
                },
                RevealStrategy::Never => {}
            }

            Ok(new_terminal.downgrade())
        })
    }

    fn has_no_terminals(&self, cx: &App) -> bool {
        self.total_items(cx) == 0 && self.pending_terminals_to_add == 0
    }

    /// Returns all panes in the terminal panel.
    pub fn panes(&self) -> Vec<&Entity<Pane>> {
        let mut panes = Vec::new();
        for group in &self.groups {
            panes.extend(group.group.panes());
        }
        panes
    }

    /// Returns all non-empty terminal selections from all terminal views in all panes.
    pub fn terminal_selections(&self, cx: &App) -> Vec<String> {
        self.all_page_panes()
            .iter()
            .flat_map(|pane| {
                pane.read(cx).items().filter_map(|item| {
                    let terminal_view = item.downcast::<crate::TerminalView>()?;
                    terminal_view
                        .read(cx)
                        .terminal()
                        .read(cx)
                        .selection_text()
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned)
                })
            })
            .collect()
    }

    fn is_enabled(&self, cx: &App) -> bool {
        self.workspace.upgrade().is_some() && self.project.read(cx).supports_terminal(cx)
    }

    fn activate_pane_in_direction(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_pane) = self.active_pane() {
            let target = self
                .groups
                .get_mut(self.active_group_ix)
                .and_then(|group| {
                    group
                        .group
                        .find_pane_in_direction(&active_pane, direction, cx)
                        .cloned()
                });
            if let Some(target) = target {
                window.focus(&target.focus_handle(cx), cx);
                return;
            }
        }
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.activate_pane_in_direction(direction, window, cx)
            })
            .ok();
    }

    fn swap_pane_in_direction(&mut self, direction: SplitDirection, cx: &mut Context<Self>) {
        let Some(active_pane) = self.active_pane() else {
            return;
        };
        let to = self
            .groups
            .get_mut(self.active_group_ix)
            .and_then(|group| {
                group
                    .group
                    .find_pane_in_direction(&active_pane, direction, cx)
                    .cloned()
            });
        if let Some(to) = to {
            self.groups[self.active_group_ix]
                .group
                .swap(&active_pane, &to);
            self.serialize(cx);
            cx.notify();
        }
    }

    fn move_pane_to_border(&mut self, direction: SplitDirection, cx: &mut Context<Self>) {
        let Some(active_pane) = self.active_pane() else {
            return;
        };
        if let Some(group) = self.groups.get_mut(self.active_group_ix)
            && group
                .group
                .move_to_border(&active_pane, direction)
                .unwrap_or(false)
        {
            self.serialize(cx);
            cx.notify();
        }
    }

    fn activate_tab(
        &mut self,
        group_id: TerminalGroupId,
        pane: &Entity<Pane>,
        item_id: EntityId,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(gix) = self.group_ix_for_id(group_id) else {
            return;
        };
        if !self.groups[gix]
            .group
            .panes()
            .iter()
            .any(|candidate| candidate.entity_id() == pane.entity_id())
        {
            return;
        }
        let Some(ix) = pane
            .read(cx)
            .items()
            .position(|item| item.item_id() == item_id)
        else {
            return;
        };
        self.active_group_ix = gix;
        self.groups[gix].active_pane = pane.clone();
        pane.update(cx, |pane, cx| {
            pane.activate_item(ix, true, focus, window, cx);
        });
        self.scroll_active_tab_into_view(cx);
        self.serialize(cx);
        cx.notify();
    }

    fn active_entry_index(&self, cx: &App) -> Option<usize> {
        let entries = self.visible_tab_entries(cx);
        let active_group_id = self.active_group_id();
        let active_pane_id = self.active_pane().map(|pane| pane.entity_id());
        let active_item_id = self
            .active_pane()
            .and_then(|pane| pane.read(cx).active_item().map(|item| item.item_id()));
        entries.iter().position(|entry| {
            Self::active_tab_matches(
                active_group_id,
                active_pane_id,
                active_item_id,
                entry,
            )
        })
    }

    fn close_tab_scope(
        &mut self,
        reference: Option<(TerminalGroupId, &Entity<Pane>, EntityId)>,
        scope: CloseScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = self.visible_tab_entries(cx);
        if entries.is_empty() {
            return;
        }
        let ref_ix = match reference {
            Some((group_id, pane, item_id)) => entries.iter().position(|entry| {
                entry.group_id == group_id
                    && entry.pane.entity_id() == pane.entity_id()
                    && entry.item_id == item_id
            }),
            None => self.active_entry_index(cx),
        };
        let Some(ref_ix) = ref_ix else {
            return;
        };
        let targets: Vec<(Entity<Pane>, EntityId)> = entries
            .iter()
            .enumerate()
            .filter_map(|(ix, entry)| {
                let matches = match scope {
                    CloseScope::Active => ix == ref_ix,
                    CloseScope::Others => ix != ref_ix,
                    CloseScope::Left => ix < ref_ix,
                    CloseScope::Right => ix > ref_ix,
                    CloseScope::All => true,
                    CloseScope::Clean => entry
                        .pane
                        .read(cx)
                        .item_for_index(entry.ix_in_pane)
                        .is_some_and(|item| !item.is_dirty(cx)),
                    CloseScope::Multibuffer => entry
                        .pane
                        .read(cx)
                        .item_for_index(entry.ix_in_pane)
                        .is_some_and(|item| {
                            item.buffer_kind(cx) == ItemBufferKind::Multibuffer
                        }),
                };
                matches.then(|| (entry.pane.clone(), entry.item_id))
            })
            .collect();
        for (pane, item_id) in targets {
            pane.update(cx, |pane, cx| {
                // Terminal panel panes only hold terminal views, which never
                // need a save prompt when closed in batches.
                pane.close_item_by_id(item_id, pane::SaveIntent::Skip, window, cx)
                    .detach_and_log_err(cx);
            });
        }
        self.serialize(cx);
        cx.notify();
    }

    fn activate_item_offset(
        &mut self,
        forward: bool,
        wrap_around: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = self.visible_tab_entries(cx);
        let len = entries.len();
        if len == 0 {
            return;
        }
        let current = self.active_entry_index(cx);
        let target_ix = match (current, forward, wrap_around) {
            (Some(ix), true, true) => Some((ix + 1) % len),
            (Some(ix), true, false) => (ix + 1 < len).then_some(ix + 1),
            (Some(ix), false, true) => Some(ix.checked_sub(1).unwrap_or(len - 1)),
            (Some(ix), false, false) => ix.checked_sub(1),
            (None, true, _) => Some(0),
            (None, false, _) => Some(len - 1),
        };
        if let Some(target_ix) = target_ix
            && let Some(entry) = entries.get(target_ix)
        {
            let entry = entry.clone();
            self.activate_tab(
                entry.group_id,
                &entry.pane,
                entry.item_id,
                true,
                window,
                cx,
            );
        }
    }

    fn activate_item_at(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = self.visible_tab_entries(cx);
        if let Some(entry) = entries.get(index).cloned() {
            self.activate_tab(
                entry.group_id,
                &entry.pane,
                entry.item_id,
                true,
                window,
                cx,
            );
        }
    }

    fn swap_active_item(&mut self, left: bool, cx: &mut Context<Self>) {
        let entries = self.visible_tab_entries(cx);
        let Some(active_ix) = self.active_entry_index(cx) else {
            return;
        };
        let neighbor_ix = if left {
            active_ix.checked_sub(1)
        } else {
            (active_ix + 1 < entries.len()).then_some(active_ix + 1)
        };
        let Some(neighbor_ix) = neighbor_ix else {
            return;
        };
        let active_entry = entries[active_ix].clone();
        let other_entry = entries[neighbor_ix].clone();
        if active_entry.group_id == other_entry.group_id {
            if active_entry.pane.entity_id() != other_entry.pane.entity_id()
                && let Some(gix) = self.group_ix_for_id(active_entry.group_id)
            {
                self.groups[gix]
                    .group
                    .swap(&active_entry.pane, &other_entry.pane);
                self.serialize(cx);
                cx.notify();
            }
        } else {
            let (Some(active_gix), Some(other_gix)) = (
                self.group_ix_for_id(active_entry.group_id),
                self.group_ix_for_id(other_entry.group_id),
            ) else {
                return;
            };
            self.groups.swap(active_gix, other_gix);
            self.active_group_ix = self
                .group_ix_for_id(active_entry.group_id)
                .unwrap_or(self.active_group_ix);
            self.serialize(cx);
            cx.notify();
        }
    }

    fn reveal_in_project_panel(
        &mut self,
        action: &RevealInProjectPanel,
        cx: &mut Context<Self>,
    ) {
        let entry_id = action.entry_id.map(ProjectEntryId::from_proto);
        let active_project_path = self
            .active_pane()
            .and_then(|pane| pane.read(cx).active_item())
            .and_then(|item| item.project_path(cx));
        let Some(project) = self.current_project(cx) else {
            return;
        };
        project
            .update(cx, |project, cx| {
                let entry_id = entry_id.or_else(|| {
                    active_project_path
                        .as_ref()
                        .and_then(|path| project.entry_for_path(path, cx))
                        .map(|entry| entry.id)
                });
                if let Some(entry_id) = entry_id
                    && project
                        .worktree_for_entry(entry_id, cx)
                        .is_some_and(|worktree| worktree.read(cx).is_visible())
                {
                    return cx.emit(project::Event::RevealInProjectPanel(entry_id));
                }
                cx.emit(project::Event::ActivateProjectPanel);
            });
    }

    fn unsplit_pane(
        &mut self,
        group_id: TerminalGroupId,
        pane: &Entity<Pane>,
        cx: &mut Context<Self>,
    ) {
        let Some(gix) = self.group_ix_for_id(group_id) else {
            return;
        };
        if self.groups[gix].group.panes().len() <= 1 {
            return;
        }
        let active_id = self.active_group_id();
        let was_active = self.groups[gix].active_pane.entity_id() == pane.entity_id();
        let _ = self.groups[gix].group.remove(pane);
        if !self.groups[gix]
            .group
            .panes()
            .iter()
            .any(|candidate| {
                candidate.entity_id() == self.groups[gix].active_pane.entity_id()
            })
        {
            self.groups[gix].active_pane = self.groups[gix].group.first_pane();
        }
        let insert_ix = (gix + 1).min(self.groups.len());
        self.groups.insert(
            insert_ix,
            TerminalGroup {
                id: TerminalGroupId::next(),
                group: PaneGroup::new(pane.clone()),
                active_pane: pane.clone(),
            },
        );
        if was_active {
            self.active_group_ix = insert_ix;
        } else if let Some(active_id) = active_id
            && let Some(ix) = self.group_ix_for_id(active_id)
        {
            self.active_group_ix = ix;
        }
        self.serialize(cx);
        cx.notify();
    }

    fn handle_strip_tab_drop(
        &mut self,
        dragged_tab: &DraggedTab,
        target_group_id: TerminalGroupId,
        target_pane: &Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target_gix) = self.group_ix_for_id(target_group_id) else {
            return;
        };
        if !self.groups[target_gix]
            .group
            .panes()
            .iter()
            .any(|pane| pane.entity_id() == target_pane.entity_id())
        {
            return;
        }
        let Some(source_gix) = self.group_ix_for_pane(&dragged_tab.pane) else {
            self.handle_external_tab_drop(dragged_tab, target_gix, target_pane, window, cx);
            return;
        };
        if source_gix == target_gix {
            if dragged_tab.pane.entity_id() != target_pane.entity_id() {
                self.groups[target_gix]
                    .group
                    .swap(&dragged_tab.pane, target_pane);
                self.serialize(cx);
                cx.notify();
            }
            return;
        }
        // Multi-pane groups only snap as an atomic unit from their outer
        // boundary; drops onto inner panes are ignored and show no indicator.
        if self.groups[target_gix].group.panes().len() > 1 {
            let source_before = source_gix < target_gix;
            let boundary_pane = if source_before {
                self.groups[target_gix].group.last_pane()
            } else {
                self.groups[target_gix].group.first_pane()
            };
            if target_pane.entity_id() != boundary_pane.entity_id() {
                return;
            }
        }
        let insert_ix = if source_gix < target_gix {
            target_gix + 1
        } else {
            target_gix
        };
        let target_is_standalone = self.groups[target_gix].group.panes().len() == 1;
        let source_is_split = self.groups[source_gix].group.panes().len() > 1;
        if target_is_standalone && source_is_split {
            // Dropping a tab from a split group onto a standalone tab splits
            // it out into its own standalone group and inserts it adjacent to
            // the target.
            self.unsplit_pane_into_new_group(source_gix, &dragged_tab.pane, insert_ix);
        } else {
            // Multi-pane groups are atomic from the 1D strip; only whole
            // groups are reordered.
            self.move_group(source_gix, insert_ix);
        }
        self.serialize(cx);
        cx.notify();
    }

    fn handle_external_tab_drop(
        &mut self,
        dragged_tab: &DraggedTab,
        target_gix: usize,
        target_pane: &Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if dragged_tab.item.downcast::<TerminalView>().is_some() {
            self.insert_external_terminal_group(dragged_tab, target_gix + 1, window, cx);
        } else {
            handle_payload_drop_on_pane(target_pane, dragged_tab, window, cx);
        }
    }

    fn insert_external_terminal_group(
        &mut self,
        dragged_tab: &DraggedTab,
        insert_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.current_project(cx) else {
            return;
        };
        let new_pane =
            new_terminal_pane(self.workspace.clone(), project, self.is_zoomed, window, cx);
        let group_id = TerminalGroupId::next();
        let previous_active_id = self.active_group_id();
        let insert_ix = insert_ix.min(self.groups.len());
        self.groups.insert(
            insert_ix,
            TerminalGroup {
                id: group_id,
                group: PaneGroup::new(new_pane.clone()),
                active_pane: new_pane.clone(),
            },
        );
        self.active_group_ix = insert_ix;
        let source = dragged_tab.pane.clone();
        let item_id = dragged_tab.item.item_id();
        let weak_self = self.weak_self.clone();
        cx.notify();
        window
            .spawn(cx, async move |cx| {
                cx.update(|window, cx| {
                    workspace::move_item(&source, &new_pane, item_id, 0, true, window, cx);
                    if new_pane.read(cx).items_len() > 0 {
                        return;
                    }
                    // Moving the item failed (e.g. the dragged terminal was
                    // closed before the drop landed); roll back the empty
                    // group so panes always belong to non-empty groups.
                    let _ = weak_self.update(cx, |panel, cx| {
                        let Some(gix) = panel.group_ix_for_id(group_id) else {
                            return;
                        };
                        panel.groups.remove(gix);
                        if let Some(previous_active_id) = previous_active_id
                            && let Some(ix) = panel.group_ix_for_id(previous_active_id)
                        {
                            panel.active_group_ix = ix;
                        } else {
                            panel.active_group_ix =
                                cmp::min(gix, panel.groups.len().saturating_sub(1));
                        }
                        panel.serialize(cx);
                        cx.notify();
                    });
                })
                .ok();
            })
            .detach();
    }

    fn handle_append_tab_drop(
        &mut self,
        dragged_tab: &DraggedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source_gix) = self.group_ix_for_pane(&dragged_tab.pane) else {
            if dragged_tab.item.downcast::<TerminalView>().is_some() {
                let insert_ix = self.groups.len();
                self.insert_external_terminal_group(dragged_tab, insert_ix, window, cx);
            } else if let Some(active_pane) = self.active_pane() {
                handle_payload_drop_on_pane(&active_pane, dragged_tab, window, cx);
            }
            return;
        };
        if source_gix + 1 >= self.groups.len() {
            return;
        }
        self.move_group(source_gix, self.groups.len());
        self.serialize(cx);
        cx.notify();
    }
}

/// Prepares a `SpawnInTerminal` by computing the command, args, and command_label
/// based on the shell configuration. This is a pure function that can be tested
/// without spawning actual terminals.
pub fn prepare_task_for_spawn(
    task: &SpawnInTerminal,
    shell: &Shell,
    is_windows: bool,
) -> SpawnInTerminal {
    let builder = ShellBuilder::new(shell, is_windows);
    let command_label = builder.command_label(task.command.as_deref().unwrap_or(""));
    let (command, args) = builder.build_no_quote(task.command.clone(), &task.args);

    SpawnInTerminal {
        command_label,
        command: Some(command),
        args,
        ..task.clone()
    }
}

fn is_enabled_in_workspace(workspace: &Workspace, cx: &App) -> bool {
    workspace.project().read(cx).supports_terminal(cx)
}

fn can_drop_terminal_payload(
    pane: &Entity<Pane>,
    dropped: &dyn Any,
    _window: &mut Window,
    cx: &mut App,
) -> bool {
    if let Some(tab) = dropped.downcast_ref::<DraggedTab>() {
        if tab.item.downcast::<TerminalView>().is_some() {
            return true;
        }
        if tab.item.project_path(cx).is_none() {
            return false;
        }
    } else {
        let allowed_payload = dropped.downcast_ref::<ExternalPaths>().is_some()
            || dropped.downcast_ref::<ProjectEntryId>().is_some()
            || dropped.downcast_ref::<DraggedSelection>().is_some();
        if !allowed_payload {
            return false;
        }
    }
    pane.read_with(cx, |pane, cx| {
        pane.active_item()
            .and_then(|item| item.downcast::<TerminalView>())
            .is_some_and(|view| !view.read(cx).is_read_only())
    })
}

fn handle_payload_drop_on_pane(
    pane: &Entity<Pane>,
    dropped: &dyn Any,
    window: &mut Window,
    cx: &mut App,
) {
    if !can_drop_terminal_payload(pane, dropped, window, cx) {
        return;
    }
    pane.update(cx, |pane, cx| {
        let Some(active_item) = pane.active_item() else {
            return;
        };
        active_item.handle_drop(pane, dropped, window, cx);
    });
}

async fn materialize_terminal_view(
    workspace: WeakEntity<Workspace>,
    panel_weak: WeakEntity<TerminalPanel>,
    target: SpawnTarget,
    terminal: Entity<Terminal>,
    reveal: RevealStrategy,
    cx: &mut AsyncWindowContext,
) -> Result<WeakEntity<Terminal>> {
    let workspace_entity = workspace
        .upgrade()
        .ok_or_else(|| anyhow!("workspace closed"))?;
    let (workspace_weak, database_id, project_weak, can_focus) =
        workspace_entity.update_in(cx, |workspace, window, cx| -> Result<_> {
            Ok((
                workspace.weak_handle(),
                workspace.database_id(),
                workspace.project().downgrade(),
                !workspace.has_active_modal(window, cx),
            ))
        })??;
    let panel_entity = panel_weak
        .upgrade()
        .ok_or_else(|| anyhow!("terminal panel closed"))?;
    let activate = panel_entity.update_in(cx, |panel, window, cx| -> Result<bool> {
        let (pane, activate) = panel.materialize_target_pane(&target, reveal, window, cx)?;
        let take_focus = activate && matches!(reveal, RevealStrategy::Always) && can_focus;
        let terminal_view = cx.new(|cx| {
            TerminalView::new(
                terminal.clone(),
                workspace_weak,
                database_id,
                project_weak,
                window,
                cx,
            )
        });
        pane.update(cx, |pane, cx| {
            pane.add_item(
                Box::new(terminal_view),
                activate,
                take_focus,
                None,
                window,
                cx,
            );
        });
        panel.serialize(cx);
        cx.notify();
        Ok(activate)
    })??;
    if activate {
        let _ = workspace_entity.update_in(cx, |workspace, window, cx| {
            match reveal {
                RevealStrategy::Always => {
                    if can_focus {
                        let _ = workspace.focus_panel::<TerminalPanel>(window, cx);
                    }
                }
                RevealStrategy::NoFocus => {
                    let _ = workspace.open_panel::<TerminalPanel>(window, cx);
                }
                RevealStrategy::Never => {}
            }
        });
    }
    Ok(terminal.downgrade())
}

async fn reveal_failed_terminal(
    workspace: WeakEntity<Workspace>,
    panel_weak: WeakEntity<TerminalPanel>,
    target: SpawnTarget,
    error: String,
    reveal: RevealStrategy,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let workspace_entity = workspace
        .upgrade()
        .ok_or_else(|| anyhow!("workspace closed"))?;
    let can_focus = workspace_entity.update_in(cx, |workspace, window, cx| -> Result<bool> {
        Ok(!workspace.has_active_modal(window, cx))
    })??;
    let panel_entity = panel_weak
        .upgrade()
        .ok_or_else(|| anyhow!("terminal panel closed"))?;
    let activate = panel_entity.update_in(cx, |panel, window, cx| -> Result<bool> {
        let (pane, activate) = panel.materialize_target_pane(&target, reveal, window, cx)?;
        let take_focus = activate && matches!(reveal, RevealStrategy::Always) && can_focus;
        let failed = cx.new(|cx| FailedToSpawnTerminal {
            error,
            focus_handle: cx.focus_handle(),
        });
        pane.update(cx, |pane, cx| {
            pane.add_item(Box::new(failed), activate, take_focus, None, window, cx);
        });
        panel.serialize(cx);
        cx.notify();
        Ok(activate)
    })??;
    if activate {
        let _ = workspace_entity.update_in(cx, |workspace, window, cx| {
            match reveal {
                RevealStrategy::Always => {
                    if can_focus {
                        let _ = workspace.focus_panel::<TerminalPanel>(window, cx);
                    }
                }
                RevealStrategy::NoFocus => {
                    let _ = workspace.open_panel::<TerminalPanel>(window, cx);
                }
                RevealStrategy::Never => {}
            }
        });
    }
    Ok(())
}

pub fn new_terminal_pane(
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    zoomed: bool,
    window: &mut Window,
    cx: &mut Context<TerminalPanel>,
) -> Entity<Pane> {
    let pane_weak_slot: Arc<OnceLock<WeakEntity<Pane>>> = Arc::new(OnceLock::new());
    let pane_weak_for_predicate = pane_weak_slot.clone();
    let pane = cx.new(|cx| {
        let mut pane = Pane::new(
            workspace.clone(),
            project.clone(),
            Default::default(),
            Some(Arc::new(
                move |dragged_item: &dyn Any, _window: &mut Window, cx: &mut App| {
                    if let Some(tab) = dragged_item.downcast_ref::<DraggedTab>() {
                        if tab.item.downcast::<TerminalView>().is_some() {
                            return true;
                        }
                        if tab.item.project_path(cx).is_none() {
                            return false;
                        }
                    } else {
                        let allowed_payload =
                            dragged_item.downcast_ref::<ExternalPaths>().is_some()
                                || dragged_item.downcast_ref::<ProjectEntryId>().is_some()
                                || dragged_item.downcast_ref::<DraggedSelection>().is_some();
                        if !allowed_payload {
                            return false;
                        }
                    }
                    let Some(pane) =
                        pane_weak_for_predicate.get().and_then(|weak| weak.upgrade())
                    else {
                        return false;
                    };
                    pane.read_with(cx, |pane, cx| {
                        pane.active_item()
                            .and_then(|item| item.downcast::<TerminalView>())
                            .is_some_and(|view| !view.read(cx).is_read_only())
                    })
                },
            )),
            workspace::NewTerminal::default().boxed_clone(),
            false,
            window,
            cx,
        );
        pane.set_single_item_mode(true);
        pane.set_zoomed(zoomed, cx);
        pane.display_nav_history_buttons(None);
        pane.set_should_display_tab_bar(|_, _| false);
        pane.set_zoom_out_on_close(false);
        pane.set_can_split(Some(Arc::new(|_pane, dragged_item, _window, _cx| {
            dragged_item
                .downcast_ref::<DraggedTab>()
                .is_some_and(|tab| tab.item.downcast::<TerminalView>().is_some())
        })));

        let toolbar = pane.toolbar().clone();
        if let Some(callbacks) = cx.try_global::<workspace::PaneSearchBarCallbacks>() {
            let languages = Some(project.read(cx).languages().clone());
            (callbacks.setup_search_bar)(languages, &toolbar, window, cx);
        }
        let breadcrumbs = cx.new(|_| Breadcrumbs::new());
        toolbar.update(cx, |toolbar, cx| {
            toolbar.add_item(breadcrumbs, window, cx);
        });

        pane
    });
    let _ = pane_weak_slot.set(pane.downgrade());

    cx.subscribe_in(&pane, window, TerminalPanel::handle_pane_event)
        .detach();
    cx.observe(&pane, |_, _, cx| cx.notify()).detach();

    pane
}

async fn wait_for_terminals_tasks(
    terminals_for_task: Vec<(usize, Entity<Pane>, Entity<TerminalView>)>,
    cx: &mut AsyncApp,
) {
    let pending_tasks = terminals_for_task.iter().map(|(_, _, terminal)| {
        terminal.update(cx, |terminal_view, cx| {
            terminal_view
                .terminal()
                .update(cx, |terminal, cx| terminal.wait_for_completed_task(cx))
        })
    });
    join_all(pending_tasks).await;
}

struct FailedToSpawnTerminal {
    error: String,
    focus_handle: FocusHandle,
}

impl Focusable for FailedToSpawnTerminal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for FailedToSpawnTerminal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let popover_menu = PopoverMenu::new("settings-popover")
            .trigger(
                IconButton::new("icon-button-popover", IconName::ChevronDown)
                    .icon_size(IconSize::XSmall),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |context_menu, _, _| {
                    context_menu
                        .action("Open Settings", zed_actions::OpenSettings.boxed_clone())
                        .action(
                            "Edit settings.json",
                            zed_actions::OpenSettingsFile.boxed_clone(),
                        )
                }))
            })
            .anchor(Anchor::TopRight)
            .offset(gpui::Point {
                x: px(0.0),
                y: px(2.0),
            });

        v_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .p_4()
            .items_center()
            .justify_center()
            .bg(cx.theme().colors().editor_background)
            .child(
                v_flex()
                    .max_w_112()
                    .items_center()
                    .justify_center()
                    .text_center()
                    .child(Label::new("Failed to spawn terminal"))
                    .child(
                        Label::new(self.error.to_string())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .mb_4(),
                    )
                    .child(SplitButton::new(
                        ButtonLike::new("open-settings-ui")
                            .child(Label::new("Edit Settings").size(LabelSize::Small))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(zed_actions::OpenSettings.boxed_clone(), cx);
                            }),
                        popover_menu.into_any_element(),
                    )),
            )
    }
}

impl EventEmitter<()> for FailedToSpawnTerminal {}

impl workspace::Item for FailedToSpawnTerminal {
    type Event = ();

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        SharedString::new_static("Failed to spawn terminal")
    }
}

impl EventEmitter<PanelEvent> for TerminalPanel {}

impl Render for TerminalPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_pane = self.active_pane();
        let registrar = cx
            .try_global::<workspace::PaneSearchBarCallbacks>()
            .map(|callbacks| match &active_pane {
                Some(pane) => {
                    (callbacks.wrap_div_with_search_actions)(div(), pane.clone())
                }
                None => div(),
            })
            .unwrap_or_else(div);
        let no_items_in_panes = self.total_items(cx) == 0;
        let waiting_for_terminals = self.restoring || self.pending_terminals_to_add > 0;
        let restoring_placeholder = (waiting_for_terminals && no_items_in_panes).then(|| {
            let label = if self.restoring {
                "Restoring terminals…"
            } else {
                "Starting terminal…"
            };
            h_flex()
                .absolute()
                .inset_0()
                .justify_center()
                .gap_2()
                .child(
                    Icon::new(IconName::ArrowCircle)
                        .color(Color::Muted)
                        .size(IconSize::Small)
                        .with_rotate_animation(2),
                )
                .child(Label::new(label).color(Color::Muted))
        });
        let tab_bar_layout = TerminalSettings::get_global(cx).tab_bar_layout;
        let show_tab_strip = self.show_tab_strip(cx);
        let unified_tab_bar =
            if show_tab_strip && !self.host_in_dock_header(window, cx) {
                self.render_unified_tab_bar_readonly(tab_bar_layout, window, cx)
            } else {
                None
            };
        let fixed_action_bar = if !self.restoring
            && !self.buttons_in_dock_header(window, cx)
            && (tab_bar_layout == TerminalTabBarLayout::Vertical || !show_tab_strip)
        {
            self.render_fixed_action_bar(cx)
        } else {
            None
        };
        self.workspace
            .update(cx, |workspace, cx| {
                let follower_states = HashMap::default();
                let weak_workspace = workspace.weak_handle();
                let center = if let Some(active_pane) = active_pane.as_ref() {
                    let render_context = workspace::PaneRenderContext {
                        follower_states: &follower_states,
                        active_call: workspace.active_call(),
                        active_pane,
                        app_state: workspace.app_state(),
                        project: workspace.project(),
                        workspace: &weak_workspace,
                    };
                    self.groups[self.active_group_ix]
                        .group
                        .render(workspace.zoomed_item(), None, &render_context, window, cx)
                        .into_any_element()
                } else {
                    div().into_any_element()
                };
                let content = match tab_bar_layout {
                    TerminalTabBarLayout::Horizontal => v_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .relative()
                        .when_some(unified_tab_bar, |this, tab_bar| this.child(tab_bar))
                        .when_some(fixed_action_bar, |this, bar| this.child(bar))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_h_0()
                                .relative()
                                .child(center)
                                .when_some(restoring_placeholder, |this, placeholder| {
                                    this.child(placeholder)
                                }),
                        )
                        .into_any_element(),
                    TerminalTabBarLayout::Vertical => {
                        let tab_bar_side = TerminalSettings::get_global(cx).tab_bar_side;
                        let content_area = v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .relative()
                            .child(center)
                            .when_some(restoring_placeholder, |this, placeholder| {
                                this.child(placeholder)
                            })
                            .into_any_element();
                        let mut row = h_flex().flex_1().min_h_0().w_full().relative();
                        match tab_bar_side {
                            TerminalTabBarSide::Left => {
                                row = row.when_some(unified_tab_bar, |this, tab_bar| {
                                    this.child(tab_bar)
                                });
                                row = row.child(content_area);
                            }
                            TerminalTabBarSide::Right => {
                                row = row.child(content_area);
                                row = row.when_some(unified_tab_bar, |this, tab_bar| {
                                    this.child(tab_bar)
                                });
                            }
                        }
                        v_flex()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .relative()
                            .when_some(fixed_action_bar, |this, bar| this.child(bar))
                            .child(row)
                            .into_any_element()
                    }
                };
                registrar
                    .track_focus(&self.focus_handle)
                    .size_full()
                    .relative()
                    .flex()
                    .flex_col()
                    .child(content)
            })
            .ok()
            .map(|div| {
                div.on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneLeft, window, cx| {
                        terminal_panel.activate_pane_in_direction(SplitDirection::Left, window, cx);
                    })
                })
                .on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneRight, window, cx| {
                        terminal_panel.activate_pane_in_direction(
                            SplitDirection::Right,
                            window,
                            cx,
                        );
                    })
                })
                .on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneUp, window, cx| {
                        terminal_panel.activate_pane_in_direction(SplitDirection::Up, window, cx);
                    })
                })
                .on_action({
                    cx.listener(|terminal_panel, _: &ActivatePaneDown, window, cx| {
                        terminal_panel.activate_pane_in_direction(SplitDirection::Down, window, cx);
                    })
                })
                .on_action(
                    cx.listener(|terminal_panel, _action: &ActivateNextPane, window, cx| {
                        let panes = terminal_panel
                            .groups
                            .get(terminal_panel.active_group_ix)
                            .map(|group| {
                                group.group.panes().into_iter().cloned().collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        if panes.is_empty() {
                            return;
                        }
                        let active_id =
                            terminal_panel.active_pane().map(|pane| pane.entity_id());
                        let current_ix = active_id.and_then(|active_id| {
                            panes
                                .iter()
                                .position(|pane| pane.entity_id() == active_id)
                        });
                        let next_ix = match current_ix {
                            Some(ix) => (ix + 1) % panes.len(),
                            None => 0,
                        };
                        let next_pane = panes[next_ix].clone();
                        if let Some(gix) = terminal_panel.group_ix_for_pane(&next_pane) {
                            terminal_panel.active_group_ix = gix;
                            terminal_panel.groups[gix].active_pane = next_pane.clone();
                        }
                        window.focus(&next_pane.focus_handle(cx), cx);
                    }),
                )
                .on_action(cx.listener(
                    |terminal_panel, _action: &ActivatePreviousPane, window, cx| {
                        let panes = terminal_panel
                            .groups
                            .get(terminal_panel.active_group_ix)
                            .map(|group| {
                                group.group.panes().into_iter().cloned().collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        if panes.is_empty() {
                            return;
                        }
                        let active_id =
                            terminal_panel.active_pane().map(|pane| pane.entity_id());
                        let current_ix = active_id.and_then(|active_id| {
                            panes
                                .iter()
                                .position(|pane| pane.entity_id() == active_id)
                        });
                        let prev_ix = match current_ix {
                            Some(ix) => ix.checked_sub(1).unwrap_or(panes.len() - 1),
                            None => panes.len() - 1,
                        };
                        let prev_pane = panes[prev_ix].clone();
                        if let Some(gix) = terminal_panel.group_ix_for_pane(&prev_pane) {
                            terminal_panel.active_group_ix = gix;
                            terminal_panel.groups[gix].active_pane = prev_pane.clone();
                        }
                        window.focus(&prev_pane.focus_handle(cx), cx);
                    },
                ))
                .on_action(
                    cx.listener(|terminal_panel, action: &ActivatePane, window, cx| {
                        let panes = terminal_panel
                            .groups
                            .get(terminal_panel.active_group_ix)
                            .map(|group| {
                                group.group.panes().into_iter().cloned().collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        if let Some(pane) = panes.get(action.0).cloned() {
                            if let Some(gix) = terminal_panel.group_ix_for_pane(&pane) {
                                terminal_panel.active_group_ix = gix;
                                terminal_panel.groups[gix].active_pane = pane.clone();
                            }
                            window.focus(&pane.focus_handle(cx), cx);
                        }
                    }),
                )
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneLeft, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Left, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneRight, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Right, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneUp, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Up, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &SwapPaneDown, _, cx| {
                    terminal_panel.swap_pane_in_direction(SplitDirection::Down, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneLeft, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Left, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneRight, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Right, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneUp, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Up, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &MovePaneDown, _, cx| {
                    terminal_panel.move_pane_to_border(SplitDirection::Down, cx);
                }))
                .on_action(
                    cx.listener(|terminal_panel, action: &MoveItemToPane, window, cx| {
                        let Some(target_pane) = terminal_panel
                            .groups
                            .get(terminal_panel.active_group_ix)
                            .and_then(|group| {
                                group.group.panes().get(action.destination).cloned()
                            })
                        else {
                            return;
                        };
                        let Some(source_pane) = terminal_panel.active_pane() else {
                            return;
                        };
                        if source_pane.entity_id() != target_pane.entity_id()
                            && target_pane.read(cx).items_len() > 0
                        {
                            return;
                        }
                        move_active_item(
                            &source_pane,
                            &target_pane,
                            action.focus,
                            true,
                            window,
                            cx,
                        );
                    }),
                )
                .on_action(cx.listener(
                    |terminal_panel, action: &MoveItemToPaneInDirection, window, cx| {
                        let Some(source_pane) = terminal_panel.active_pane() else {
                            return;
                        };
                        let active_group_ix = terminal_panel.active_group_ix;
                        let destination_pane = terminal_panel
                            .groups
                            .get_mut(active_group_ix)
                            .and_then(|group| {
                                group
                                    .group
                                    .find_pane_in_direction(
                                        &source_pane,
                                        action.direction,
                                        cx,
                                    )
                                    .cloned()
                            });
                        if let Some(destination_pane) = destination_pane {
                            if source_pane.entity_id() != destination_pane.entity_id()
                                && destination_pane.read(cx).items_len() > 0
                            {
                                return;
                            }
                            move_active_item(
                                &source_pane,
                                &destination_pane,
                                action.focus,
                                true,
                                window,
                                cx,
                            );
                        }
                    },
                ))
                .on_action(cx.listener(
                    |terminal_panel, _: &SplitAndMoveLeft, window, cx| {
                        if let Some(active_pane) = terminal_panel.active_pane() {
                            terminal_panel.split_move_active_item(
                                &active_pane,
                                SplitDirection::Left,
                                window,
                                cx,
                            );
                        }
                    },
                ))
                .on_action(cx.listener(
                    |terminal_panel, _: &SplitAndMoveRight, window, cx| {
                        if let Some(active_pane) = terminal_panel.active_pane() {
                            terminal_panel.split_move_active_item(
                                &active_pane,
                                SplitDirection::Right,
                                window,
                                cx,
                            );
                        }
                    },
                ))
                .on_action(cx.listener(
                    |terminal_panel, _: &SplitAndMoveUp, window, cx| {
                        if let Some(active_pane) = terminal_panel.active_pane() {
                            terminal_panel.split_move_active_item(
                                &active_pane,
                                SplitDirection::Up,
                                window,
                                cx,
                            );
                        }
                    },
                ))
                .on_action(cx.listener(
                    |terminal_panel, _: &SplitAndMoveDown, window, cx| {
                        if let Some(active_pane) = terminal_panel.active_pane() {
                            terminal_panel.split_move_active_item(
                                &active_pane,
                                SplitDirection::Down,
                                window,
                                cx,
                            );
                        }
                    },
                ))
                .on_action(cx.listener(
                    |terminal_panel, action: &ActivateNextItem, window, cx| {
                        terminal_panel.activate_item_offset(
                            true,
                            action.wrap_around,
                            window,
                            cx,
                        );
                    },
                ))
                .on_action(cx.listener(
                    |terminal_panel, action: &ActivatePreviousItem, window, cx| {
                        terminal_panel.activate_item_offset(
                            false,
                            action.wrap_around,
                            window,
                            cx,
                        );
                    },
                ))
                .on_action(cx.listener(|terminal_panel, _: &ActivateLastItem, window, cx| {
                    let len = terminal_panel.visible_tab_entries(cx).len();
                    if len > 0 {
                        terminal_panel.activate_item_at(len - 1, window, cx);
                    }
                }))
                .on_action(cx.listener(|terminal_panel, action: &ActivateItem, window, cx| {
                    terminal_panel.activate_item_at(action.0, window, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &CloseActiveItem, window, cx| {
                    terminal_panel.close_tab_scope(None, CloseScope::Active, window, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &CloseOtherItems, window, cx| {
                    terminal_panel.close_tab_scope(None, CloseScope::Others, window, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &CloseItemsToTheLeft, window, cx| {
                    terminal_panel.close_tab_scope(None, CloseScope::Left, window, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &CloseItemsToTheRight, window, cx| {
                    terminal_panel.close_tab_scope(None, CloseScope::Right, window, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &CloseAllItems, window, cx| {
                    terminal_panel.close_tab_scope(None, CloseScope::All, window, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &CloseCleanItems, window, cx| {
                    terminal_panel.close_tab_scope(None, CloseScope::Clean, window, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &CloseMultibufferItems, window, cx| {
                    terminal_panel.close_tab_scope(None, CloseScope::Multibuffer, window, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &SwapItemLeft, _, cx| {
                    terminal_panel.swap_active_item(true, cx);
                }))
                .on_action(cx.listener(|terminal_panel, _: &SwapItemRight, _, cx| {
                    terminal_panel.swap_active_item(false, cx);
                }))
                .on_action(cx.listener(|terminal_panel, action: &RevealInProjectPanel, _, cx| {
                    terminal_panel.reveal_in_project_panel(action, cx);
                }))
                .on_action(cx.listener(|_, _: &TogglePinTab, _, _| {}))
                .on_action(cx.listener(|_, _: &UnpinAllTabs, _, _| {}))
            })
            .unwrap_or_else(|| div())
    }
}

impl Focusable for TerminalPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for TerminalPanel {
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.active_pane()
            .map(|pane| pane.focus_handle(cx))
            .unwrap_or_else(|| self.focus_handle.clone())
    }

    fn position(&self, _window: &Window, cx: &App) -> DockPosition {
        TerminalSettings::get_global(cx).dock.into()
    }

    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }

    fn starts_open(&self, _: &Window, cx: &App) -> bool {
        TerminalSettings::get_global(cx).starts_open
    }

    fn set_position(
        &mut self,
        position: DockPosition,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            let dock = match position {
                DockPosition::Left => TerminalDockPosition::Left,
                DockPosition::Bottom => TerminalDockPosition::Bottom,
                DockPosition::Right => TerminalDockPosition::Right,
            };
            settings.terminal.get_or_insert_default().dock = Some(dock);
        });
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        let settings = TerminalSettings::get_global(cx);
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => settings.default_width,
            DockPosition::Bottom => settings.default_height,
        }
    }

    fn supports_flexible_size(&self) -> bool {
        true
    }

    fn has_flexible_size(&self, _window: &Window, cx: &App) -> bool {
        TerminalSettings::get_global(cx).flexible
    }

    fn set_flexible_size(&mut self, flexible: bool, _window: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings.terminal.get_or_insert_default().flexible = Some(flexible);
        });
    }

    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        self.is_zoomed
    }

    fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.is_zoomed = zoomed;
        for pane in self.all_page_panes() {
            pane.update(cx, |pane, cx| {
                pane.set_zoomed(zoomed, cx);
            })
        }
        cx.notify();
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        let old_active = self.active;
        self.active = active;
        if !active || old_active == active || self.restoring || !self.has_no_terminals(cx) {
            return;
        }
        cx.defer_in(window, |this, window, cx| {
            let Ok(kind) = this
                .workspace
                .update(cx, |workspace, cx| default_working_directory(workspace, cx))
            else {
                return;
            };

            this.add_terminal_shell(false, kind, RevealStrategy::Always, window, cx)
                .detach_and_log_err(cx)
        })
    }

    fn icon_label(&self, _window: &Window, cx: &App) -> Option<String> {
        if !TerminalSettings::get_global(cx).show_count_badge {
            return None;
        }
        let count = self.total_items(cx);
        if count == 0 {
            None
        } else {
            Some(count.to_string())
        }
    }

    fn persistent_name() -> &'static str {
        "TerminalPanel"
    }

    fn panel_key() -> &'static str {
        TERMINAL_PANEL_KEY
    }

    fn icon(&self, _window: &Window, cx: &App) -> Option<IconName> {
        if (self.is_enabled(cx) || !self.has_no_terminals(cx))
            && TerminalSettings::get_global(cx).button
        {
            Some(IconName::TerminalAlt)
        } else {
            None
        }
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Terminal Panel")
    }

    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(Toggle)
    }

    fn pane(&self) -> Option<Entity<Pane>> {
        self.active_pane()
    }

    fn render_dock_header_content(
        &self,
        _position: DockPosition,
        window: &Window,
        cx: &App,
    ) -> Option<DockHeaderContent> {
        if !self.buttons_in_dock_header(window, cx) {
            return None;
        }
        if TerminalSettings::get_global(cx).tab_bar_layout
            == TerminalTabBarLayout::Horizontal
        {
            let show_tab_strip = self.show_tab_strip(cx);
            let center = show_tab_strip
                .then(|| self.render_dock_header_tab_strip(window, cx))
                .flatten();
            Some(DockHeaderContent {
                center,
                actions: self.render_action_buttons_readonly(Anchor::TopRight, cx),
                draw_bottom_border: !show_tab_strip,
            })
        } else {
            // Vertical tabs stay in the panel body; only the action buttons
            // move into the header.
            Some(DockHeaderContent {
                center: None,
                actions: self.render_action_buttons_readonly(Anchor::TopRight, cx),
                draw_bottom_border: true,
            })
        }
    }

    fn activation_priority(&self) -> u32 {
        2
    }

    fn hide_button_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.terminal.get_or_insert_default().button = Some(false);
        }))
    }
}

struct TerminalProvider(Entity<TerminalPanel>);

impl workspace::TerminalProvider for TerminalProvider {
    fn spawn(
        &self,
        task: SpawnInTerminal,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Option<Result<ExitStatus>>> {
        let terminal_panel = self.0.clone();
        window.spawn(cx, async move |cx| {
            let terminal = terminal_panel
                .update_in(cx, |terminal_panel, window, cx| {
                    terminal_panel.spawn_task(&task, window, cx)
                })
                .ok()?
                .await;
            match terminal {
                Ok(terminal) => {
                    let exit_status = terminal
                        .read_with(cx, |terminal, cx| terminal.wait_for_completed_task(cx))
                        .ok()?
                        .await?;
                    Some(Ok(exit_status))
                }
                Err(e) => Some(Err(e)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        num::NonZero,
        path::Path,
        rc::Rc,
    };

    use super::*;
    use crate::persistence::{
        SerializedItems, SerializedPane, SerializedPaneGroup, SerializedTerminalPanel,
    };
    use gpui::{
        Axis, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, TestAppContext,
        UpdateGlobal as _, VisualTestContext,
    };
    use pretty_assertions::assert_eq;
    use project::FakeFs;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use workspace::item::test::TestItem;
    use workspace::{Item, MultiWorkspace, SaveIntent, SelectedEntry, WorkspaceId};

    macro_rules! panel_items {
        ($panel:expr, $cx:expr) => {
            $panel.read_with($cx, |panel, cx| {
                let items: usize = panel
                    .panes()
                    .into_iter()
                    .map(|pane| pane.read(cx).items_len())
                    .sum();
                items
            })
        };
    }

    #[test]
    fn test_prepare_empty_task() {
        let input = SpawnInTerminal::default();
        let shell = Shell::System;

        let result = prepare_task_for_spawn(&input, &shell, false);

        let expected_shell = util::get_system_shell();
        assert_eq!(result.env, HashMap::default());
        assert_eq!(result.cwd, None);
        assert_eq!(result.shell, Shell::System);
        assert_eq!(
            result.command,
            Some(expected_shell.clone()),
            "Empty tasks should spawn a -i shell"
        );
        assert_eq!(result.args, Vec::<String>::new());
        assert_eq!(
            result.command_label, expected_shell,
            "We show the shell launch for empty commands"
        );
    }

    #[gpui::test]
    async fn test_bypass_max_tabs_limit(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        set_max_tabs(cx, Some(3));

        for _ in 0..5 {
            let task = window_handle
                .update(cx, |_, window, cx| {
                    terminal_panel.update(cx, |panel, cx| {
                        panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                    })
                })
                .unwrap();
            task.await.unwrap();
        }

        cx.run_until_parked();

        let item_count = panel_items!(&terminal_panel, cx);

        assert_eq!(
            item_count, 5,
            "Terminal panel should bypass max_tabs limit and have all 5 terminals"
        );
    }

    #[gpui::test]
    async fn test_unified_tab_bar_host_in_dock_header(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        let is_promoted = |cx: &mut TestAppContext| {
            window_handle
                .update(cx, |_, window, cx| {
                    terminal_panel.read_with(cx, |panel, cx| panel.host_in_dock_header(window, cx))
                })
                .unwrap()
        };
        assert!(
            !is_promoted(cx),
            "tab bar should stay in the panel with the default status bar placement"
        );

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.dock.get_or_insert_default().bottom_panel_buttons =
                    Some(settings::DockPanelButtonPosition::DockHeader);
            });
        });
        cx.run_until_parked();
        assert!(
            is_promoted(cx),
            "tab bar should move into the dock header when buttons live there"
        );

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    workspace::dock::Panel::set_zoomed(panel, true, window, cx);
                })
            })
            .unwrap();
        assert!(
            !is_promoted(cx),
            "a zoomed terminal panel should keep the tab bar inside its own body"
        );
        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    workspace::dock::Panel::set_zoomed(panel, false, window, cx);
                })
            })
            .unwrap();
        assert!(
            is_promoted(cx),
            "unzooming the terminal pane should restore the dock header tab bar"
        );

        for dock_position in [TerminalDockPosition::Left, TerminalDockPosition::Right] {
            cx.update_global(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.terminal.get_or_insert_default().dock = Some(dock_position);
                });
            });
            cx.run_until_parked();
            assert!(
                !is_promoted(cx),
                "terminal panel docked at {dock_position:?} should not host its tab bar in the dock header with status bar buttons"
            );

            cx.update_global(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    let dock_settings = settings.dock.get_or_insert_default();
                    match dock_position {
                        TerminalDockPosition::Left => {
                            dock_settings.left_panel_buttons =
                                Some(settings::DockPanelButtonPosition::DockHeader)
                        }
                        TerminalDockPosition::Right => {
                            dock_settings.right_panel_buttons =
                                Some(settings::DockPanelButtonPosition::DockHeader)
                        }
                        TerminalDockPosition::Bottom => {
                            dock_settings.bottom_panel_buttons =
                                Some(settings::DockPanelButtonPosition::DockHeader)
                        }
                    }
                });
            });
            cx.run_until_parked();
            assert!(
                is_promoted(cx),
                "terminal panel docked at {dock_position:?} should host its tab bar in the dock header when its buttons live there"
            );

            cx.update_global(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    let dock_settings = settings.dock.get_or_insert_default();
                    match dock_position {
                        TerminalDockPosition::Left => {
                            dock_settings.left_panel_buttons =
                                Some(settings::DockPanelButtonPosition::StatusBar)
                        }
                        TerminalDockPosition::Right => {
                            dock_settings.right_panel_buttons =
                                Some(settings::DockPanelButtonPosition::StatusBar)
                        }
                        TerminalDockPosition::Bottom => {
                            dock_settings.bottom_panel_buttons =
                                Some(settings::DockPanelButtonPosition::StatusBar)
                        }
                    }
                });
            });
            cx.run_until_parked();
            assert!(
                !is_promoted(cx),
                "terminal panel docked at {dock_position:?} should return to the panel body when its buttons move back to the status bar"
            );
        }

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.terminal.get_or_insert_default().dock = Some(TerminalDockPosition::Bottom);
                settings.terminal.get_or_insert_default().tab_bar_layout =
                    Some(settings::TerminalTabBarLayout::Vertical);
            });
        });
        cx.run_until_parked();
        assert!(
            !is_promoted(cx),
            "vertical tab bar should stay in the panel body, not the dock header"
        );

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.terminal.get_or_insert_default().tab_bar_layout =
                    Some(settings::TerminalTabBarLayout::Horizontal);
                settings.dock.get_or_insert_default().bottom_panel_buttons =
                    Some(settings::DockPanelButtonPosition::StatusBar);
            });
        });
        cx.run_until_parked();
        assert!(
            !is_promoted(cx),
            "tab bar should return to the panel when buttons move back to the status bar"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_prepare_script_like_task() {
        let user_command = r#"REPO_URL=$(git remote get-url origin | sed -e \"s/^git@\\(.*\\):\\(.*\\)\\.git$/https:\\/\\/\\1\\/\\2/\"); COMMIT_SHA=$(git log -1 --format=\"%H\" -- \"${ZED_RELATIVE_FILE}\"); echo \"${REPO_URL}/blob/${COMMIT_SHA}/${ZED_RELATIVE_FILE}#L${ZED_ROW}-$(echo $(($(wc -l <<< \"$ZED_SELECTED_TEXT\") + $ZED_ROW - 1)))\" | xclip -selection clipboard"#.to_string();
        let expected_cwd = PathBuf::from("/some/work");

        let input = SpawnInTerminal {
            command: Some(user_command.clone()),
            cwd: Some(expected_cwd.clone()),
            ..SpawnInTerminal::default()
        };
        let shell = Shell::System;

        let result = prepare_task_for_spawn(&input, &shell, false);

        let system_shell = util::get_system_shell();
        assert_eq!(result.env, HashMap::default());
        assert_eq!(result.cwd, Some(expected_cwd));
        assert_eq!(result.shell, Shell::System);
        assert_eq!(result.command, Some(system_shell.clone()));
        assert_eq!(
            result.args,
            vec!["-i".to_string(), "-c".to_string(), user_command.clone()],
            "User command should have been moved into the arguments, as we're spawning a new -i shell",
        );
        assert_eq!(
            result.command_label,
            format!(
                "{system_shell} {interactive}-c '{user_command}'",
                interactive = if cfg!(windows) { "" } else { "-i " }
            ),
            "We want to show to the user the entire command spawned"
        );
    }

    #[gpui::test]
    async fn renders_error_if_default_shell_fails(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.terminal.get_or_insert_default().project.shell =
                        Some(settings::Shell::Program("__nonexistent_shell__".to_owned()));
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Always,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap_err();

        window_handle
            .update(cx, |_, _, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    assert!(
                        terminal_panel
                            .active_pane()
                            .unwrap()
                            .read(cx)
                            .items()
                            .any(|item| item.downcast::<FailedToSpawnTerminal>().is_some()),
                        "should spawn `FailedToSpawnTerminal` pane"
                    );
                    assert_eq!(terminal_panel.pending_terminals_to_add, 0);
                })
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_failed_task_spawn_does_not_leak_pending_terminal_count(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_task(
                        SpawnInTerminal {
                            command: Some("__nonexistent_program__".to_owned()),
                            ..SpawnInTerminal::default()
                        },
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap_err();

        cx.run_until_parked();
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(terminal_panel.pending_terminals_to_add, 0);
            assert_eq!(terminal_panel.active_pane().unwrap().read(cx).items_len(), 0);
        });
    }

    #[gpui::test]
    async fn test_pending_terminal_count_tracks_spawn_lifecycle(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        let task = window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    let task =
                        terminal_panel.add_terminal_shell(false, None, RevealStrategy::Never, window, cx);
                    assert_eq!(
                        terminal_panel.pending_terminals_to_add, 1,
                        "pending count should be incremented synchronously to avoid double default terminal spawns"
                    );
                    assert!(!terminal_panel.has_no_terminals(cx));
                    task
                })
            })
            .unwrap();
        task.await.unwrap();

        cx.run_until_parked();
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(terminal_panel.pending_terminals_to_add, 0);
            assert_eq!(terminal_panel.active_pane().unwrap().read(cx).items_len(), 1);
        });
    }

    #[gpui::test]
    async fn test_pending_terminal_count_resets_when_spawn_cancelled(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    let task = terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    );
                    assert_eq!(terminal_panel.pending_terminals_to_add, 1);
                    drop(task);
                })
            })
            .unwrap();

        cx.run_until_parked();
        terminal_panel.read_with(cx, |terminal_panel, _| {
            assert_eq!(terminal_panel.pending_terminals_to_add, 0);
        });
    }

    #[gpui::test]
    async fn test_load_without_serialized_state_does_not_persist_empty_state(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let serialization_key = window_handle
            .update(cx, |multi_workspace, _, cx| {
                TerminalPanel::serialization_key(multi_workspace.workspace().read(cx)).unwrap()
            })
            .unwrap();

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().downgrade();
                window.spawn(cx, async move |cx| {
                    TerminalPanel::load(workspace, cx.clone()).await
                })
            })
            .unwrap()
            .await
            .unwrap();

        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();

        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert!(!terminal_panel.restoring);
            assert_eq!(terminal_panel.active_pane().unwrap().read(cx).items_len(), 0);
        });
        let serialized_state = cx
            .update(|cx| KeyValueStore::global(cx))
            .read_kvp(&serialization_key)
            .unwrap();
        assert_eq!(serialized_state, None);
    }

    #[gpui::test]
    async fn test_terminal_added_during_restore_is_serialized_after_restore(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let serialization_key = window_handle
            .update(cx, |multi_workspace, _, cx| {
                TerminalPanel::serialization_key(multi_workspace.workspace().read(cx)).unwrap()
            })
            .unwrap();

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.restoring = true;
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();

        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        let suppressed_state = cx
            .update(|cx| KeyValueStore::global(cx))
            .read_kvp(&serialization_key)
            .unwrap();
        assert_eq!(
            suppressed_state, None,
            "serialization should stay suppressed while the panel is restoring"
        );

        let default_shell_task = window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.finish_restoration(false, window, cx)
                })
            })
            .unwrap();
        assert!(
            default_shell_task.is_none(),
            "no default terminal should spawn when a terminal already exists"
        );

        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        let serialized_state = cx
            .update(|cx| KeyValueStore::global(cx))
            .read_kvp(&serialization_key)
            .unwrap();
        assert!(
            serialized_state.is_some(),
            "terminal added during restore must be serialized once restoration finishes"
        );
    }

    #[gpui::test]
    async fn test_legacy_serialized_restore_keeps_interim_terminal_active(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        let interim_item_id = terminal_panel.read_with(cx, |terminal_panel, cx| {
            let pane = terminal_panel.active_pane().unwrap().read(cx);
            assert_eq!(pane.items_len(), 1);
            pane.active_item().unwrap().item_id()
        });

        let restored_items = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let project = workspace.read(cx).project().clone();
                deserialize_terminal_panel(
                    workspace.downgrade(),
                    project,
                    WorkspaceId::default(),
                    SerializedTerminalPanel {
                        items: SerializedItems::NoSplits(vec![12345]),
                        active_item_id: Some(12345),
                        pages: Vec::new(),
                        active_page: 0,
                    },
                    terminal_panel.downgrade(),
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();

        assert_eq!(restored_items, 1);
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(
                terminal_panel.groups.len(),
                2,
                "legacy restore must expand into a single-terminal group and append the interim group"
            );
            let restored_pane = terminal_panel.groups[0].active_pane.clone();
            assert_eq!(restored_pane.read(cx).items_len(), 1);
            assert_ne!(
                restored_pane.read(cx).active_item().map(|item| item.item_id()),
                Some(interim_item_id),
                "legacy archive item must be restored into its own group"
            );
            let interim_pane = terminal_panel.groups[1].active_pane.clone();
            assert_eq!(interim_pane.read(cx).items_len(), 1);
            assert_eq!(
                interim_pane.read(cx).active_item().map(|item| item.item_id()),
                Some(interim_item_id),
                "interim terminal must be preserved in its own appended group"
            );
            assert_eq!(
                terminal_panel.active_pane().unwrap(),
                restored_pane,
                "restored active page should become active when no interim terminal is focused"
            );
        });
    }

    #[gpui::test]
    async fn test_split_restore_keeps_unfocused_interim_group_appended(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        false,
                        None,
                        RevealStrategy::Never,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        let interim_pane =
            terminal_panel.read_with(cx, |terminal_panel, _| {
                terminal_panel.active_pane().unwrap()
            });

        let restored_items = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let project = workspace.read(cx).project().clone();
                deserialize_terminal_panel(
                    workspace.downgrade(),
                    project,
                    WorkspaceId::default(),
                    SerializedTerminalPanel {
                        items: SerializedItems::WithSplits(SerializedPaneGroup::Pane(
                            SerializedPane {
                                active: true,
                                children: vec![12345],
                                active_item: Some(12345),
                                pinned_count: 0,
                            },
                        )),
                        active_item_id: None,
                        pages: Vec::new(),
                        active_page: 0,
                    },
                    terminal_panel.downgrade(),
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();

        assert_eq!(restored_items, 1);
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(
                terminal_panel.groups.len(),
                2,
                "restored group and interim group must both survive as independent groups"
            );
            let active_group = &terminal_panel.groups[terminal_panel.active_group_ix];
            assert_eq!(
                active_group.group.panes().len(),
                1,
                "restored split group must keep its own panes"
            );
            let interim_group = terminal_panel
                .groups
                .iter()
                .find(|group| {
                    group
                        .group
                        .panes()
                        .iter()
                        .any(|pane| **pane == interim_pane)
                })
                .expect("interim pane must be appended as its own group");
            assert_eq!(interim_group.group.panes().len(), 1);
            assert_eq!(interim_pane.read(cx).items_len(), 1);
            assert_ne!(
                terminal_panel.active_pane().unwrap(),
                interim_pane,
                "unfocused interim pane must not become the active pane"
            );
        });
    }

    #[gpui::test]
    async fn test_local_terminal_in_local_project(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();

        let result = window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    terminal_panel.add_terminal_shell(
                        true,
                        None,
                        RevealStrategy::Always,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;

        assert!(
            result.is_ok(),
            "local terminal should successfully create in local project"
        );
    }

    struct FocusOnlyModal {
        focus_handle: gpui::FocusHandle,
    }
    impl gpui::EventEmitter<gpui::DismissEvent> for FocusOnlyModal {}
    impl gpui::Focusable for FocusOnlyModal {
        fn focus_handle(&self, _: &gpui::App) -> gpui::FocusHandle {
            self.focus_handle.clone()
        }
    }
    impl Render for FocusOnlyModal {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui::div().track_focus(&self.focus_handle)
        }
    }
    impl workspace::ModalView for FocusOnlyModal {}

    async fn open_center_display_terminal(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) {
        workspace
            .update_in(cx, |workspace, window, cx| {
                TerminalPanel::add_center_terminal(workspace, window, cx, |_, cx| {
                    let terminal = cx.new(|cx| {
                        terminal::TerminalBuilder::new_display_only(
                            terminal::terminal_settings::CursorShape::default(),
                            terminal::terminal_settings::AlternateScroll::On,
                            None,
                            0,
                            cx.background_executor(),
                            util::paths::PathStyle::local(),
                        )
                        .subscribe(cx)
                    });
                    gpui::Task::ready(Ok(terminal))
                })
            })
            .await
            .unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_center_terminal_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.has_active_modal(window, cx));
            assert!(
                modal_focus_handle.is_focused(window),
                "the modal should hold focus before the terminal is created"
            );
        });

        open_center_display_terminal(&workspace, cx).await;

        workspace.update_in(cx, |_, window, _| {
            assert!(
                modal_focus_handle.is_focused(window),
                "a background center terminal must not steal focus from an active modal"
            );
        });
    }

    #[gpui::test]
    async fn test_center_terminal_takes_focus_without_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        open_center_display_terminal(&workspace, cx).await;

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.has_active_modal(window, cx));
            let terminal_view = workspace
                .active_pane()
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("the new center terminal should be the active item");
            assert!(
                terminal_view.focus_handle(cx).contains_focused(window, cx),
                "with no modal open, a new center terminal should take focus"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_terminal_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .expect("Failed to read workspace");
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a panel terminal");
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.has_active_modal(window, cx),
                "a panel terminal that finishes spawning must not dismiss an active modal"
            );
            assert!(
                modal_focus_handle.is_focused(window),
                "a panel terminal that finishes spawning must not steal focus from an active modal"
            );
        });
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(
                terminal_panel.active_pane().unwrap().read(cx).items_len(),
                1,
                "the terminal should still be added to the panel"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_terminal_takes_focus_without_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a panel terminal");
        cx.run_until_parked();

        terminal_panel.update_in(cx, |terminal_panel, window, cx| {
            let terminal_view = terminal_panel
                .active_pane()
                .unwrap()
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("the new terminal should be the active panel item");
            assert!(
                terminal_view.focus_handle(cx).contains_focused(window, cx),
                "with no modal open, a new panel terminal should take focus"
            );
        });
    }

    #[gpui::test]
    async fn test_task_terminal_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .expect("Failed to read workspace");
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_task(echo_task(), RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a task terminal");
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.has_active_modal(window, cx),
                "a task terminal that finishes spawning must not dismiss an active modal"
            );
            assert!(
                modal_focus_handle.is_focused(window),
                "a task terminal that finishes spawning must not steal focus from an active modal"
            );
        });
        terminal_panel.read_with(cx, |terminal_panel, cx| {
            assert_eq!(
                terminal_panel.active_pane().unwrap().read(cx).items_len(),
                1,
                "the task terminal should still be added to the panel"
            );
        });
    }

    #[gpui::test]
    async fn test_task_terminal_takes_focus_without_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_task(echo_task(), RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to spawn a task terminal");
        cx.run_until_parked();

        terminal_panel.update_in(cx, |terminal_panel, window, cx| {
            let terminal_view = terminal_panel
                .active_pane()
                .unwrap()
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("the new task terminal should be the active panel item");
            assert!(
                terminal_view.focus_handle(cx).contains_focused(window, cx),
                "with no modal open, a new task terminal should take focus"
            );
        });
    }

    #[gpui::test]
    async fn test_finished_restoration_keeps_focus_on_active_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .expect("Failed to read workspace");
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |terminal_panel, window, cx| {
                terminal_panel.add_terminal_shell(false, None, RevealStrategy::Never, window, cx)
            })
            .await
            .expect("Failed to spawn a panel terminal");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.open_panel::<TerminalPanel>(window, cx);
        });
        cx.run_until_parked();

        let modal_focus_handle = workspace.update_in(cx, |workspace, window, cx| {
            let focus_handle = cx.focus_handle();
            workspace.toggle_modal(window, cx, {
                let focus_handle = focus_handle.clone();
                move |_, _| FocusOnlyModal { focus_handle }
            });
            focus_handle
        });
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.active_item(cx).is_none()
                    && workspace
                        .is_dock_at_position_open(terminal_panel.read(cx).position(window, cx), cx),
                "the restoration focus conditions should hold, otherwise this test is vacuous"
            );
        });

        window_handle
            .update(cx, |_, window, cx| {
                let workspace = workspace.downgrade();
                let terminal_panel = terminal_panel.downgrade();
                window.spawn(cx, async move |cx| {
                    TerminalPanel::restore_serialized_state(workspace, terminal_panel, cx).await
                })
            })
            .expect("Failed to restore serialized state")
            .await
            .expect("Failed to restore serialized state");
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.has_active_modal(window, cx),
                "finishing restoration must not dismiss an active modal"
            );
            assert!(
                modal_focus_handle.is_focused(window),
                "finishing restoration must not steal focus from an active modal"
            );
        });
    }

    // On Windows `echo` is a shell builtin rather than an executable, so spawning it directly fails.
    fn echo_task() -> SpawnInTerminal {
        let (command, args) = if cfg!(windows) {
            ("cmd.exe", vec!["/C".to_owned(), "echo".to_owned()])
        } else {
            ("echo", Vec::new())
        };
        SpawnInTerminal {
            command: Some(command.to_owned()),
            args,
            ..SpawnInTerminal::default()
        }
    }

    async fn init_workspace_with_panel(
        cx: &mut TestAppContext,
    ) -> (gpui::WindowHandle<MultiWorkspace>, Entity<TerminalPanel>) {
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                    workspace.add_panel(panel.clone(), window, cx);
                    panel
                })
            })
            .expect("Failed to initialize workspace with terminal panel");

        (window_handle, terminal_panel)
    }

    /// Terminals added to the panel live in per-page panes, so this test verifies
    /// the panel forwards `workspace::Event::ItemAdded` and `ItemRemoved` for
    /// those panes, tracks them across pages, and emits pane-level removal events.
    #[gpui::test]
    async fn test_panel_terminals_track_items_across_pages(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let added_items = Rc::new(RefCell::new(Vec::new()));
        let removed_workspace_items = Rc::new(RefCell::new(Vec::new()));
        let _workspace_subscription = window_handle
            .update(cx, |_, _window, cx| {
                let added_items = added_items.clone();
                let removed_workspace_items = removed_workspace_items.clone();
                cx.subscribe(&workspace, move |_, _, event: &workspace::Event, _| {
                    match event {
                        workspace::Event::ItemAdded { item } => {
                            added_items.borrow_mut().push(item.item_id())
                        }
                        workspace::Event::ItemRemoved { item_id } => {
                            removed_workspace_items.borrow_mut().push(*item_id)
                        }
                        _ => {}
                    }
                })
            })
            .unwrap();

        for _ in 0..2 {
            window_handle
                .update(cx, |_, window, cx| {
                    terminal_panel.update(cx, |panel, cx| {
                        panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                    })
                })
                .expect("Failed to update workspace")
                .await
                .expect("Failed to create panel terminal");
        }
        cx.run_until_parked();
        let added_item_ids = terminal_panel.read_with(cx, |panel, cx| {
            panel
                .visible_tab_entries(cx)
                .into_iter()
                .map(|entry| entry.item_id)
                .collect::<Vec<_>>()
        });
        assert_eq!(
            *added_items.borrow(),
            added_item_ids,
            "panel terminals should forward workspace ItemAdded events"
        );

        let entries = terminal_panel.read_with(cx, |panel, cx| {
            panel
                .visible_tab_entries(cx)
                .into_iter()
                .map(|entry| (entry.pane.clone(), entry.item_id))
                .collect::<Vec<_>>()
        });
        let item_ids: Vec<EntityId> = entries.iter().map(|(_, item_id)| *item_id).collect();
        assert_eq!(
            item_ids.len(),
            2,
            "each terminal should land in its own pane across pages"
        );

        let removed_items = Rc::new(RefCell::new(Vec::new()));
        let _subscriptions: Vec<_> = window_handle
            .update(cx, |_, _window, cx| {
                entries
                    .iter()
                    .map(|(pane, _)| {
                        let removed_items = removed_items.clone();
                        cx.subscribe(pane, move |_, _, event: &pane::Event, _| match event {
                            pane::Event::RemovedItem { item } => {
                                removed_items.borrow_mut().push(item.item_id())
                            }
                            _ => {}
                        })
                    })
                    .collect()
            })
            .unwrap();

        let (first_pane, first_item_id) = entries[0].clone();
        window_handle
            .update(cx, |_, window, cx| {
                first_pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(first_item_id, SaveIntent::Skip, window, cx)
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to close panel terminal");
        cx.run_until_parked();

        assert_eq!(*removed_items.borrow(), vec![first_item_id]);
        assert_eq!(
            *removed_workspace_items.borrow(),
            vec![first_item_id],
            "panel terminals should forward workspace ItemRemoved events"
        );
        let remaining = terminal_panel.read_with(cx, |panel, cx| {
            panel
                .visible_tab_entries(cx)
                .into_iter()
                .map(|entry| entry.item_id)
                .collect::<Vec<_>>()
        });
        assert_eq!(remaining, vec![item_ids[1]]);
    }

    #[gpui::test]
    async fn test_terminal_panel_starts_open_follows_setting(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    assert!(
                        !terminal_panel.starts_open(window, cx),
                        "terminal panel should not start open by default"
                    );
                });
            })
            .expect("Failed to read terminal panel starts_open default");

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.terminal.get_or_insert_default().starts_open = Some(true);
            });
        });

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |terminal_panel, cx| {
                    assert!(
                        terminal_panel.starts_open(window, cx),
                        "terminal panel should start open when configured"
                    );
                });
            })
            .expect("Failed to read configured terminal panel starts_open");
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_panel_by_default(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane().unwrap().read(cx).items_len());
        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");

        cx.run_until_parked();

        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane().unwrap().read(cx).items_len());
        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "Terminal should be added to the panel when no center terminal is focused"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "Center pane should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_center_when_center_terminal_focused(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_shell(None, cx)
                    })
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create center terminal");
        cx.run_until_parked();

        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        assert_eq!(center_items_before, 1, "Center pane should have 1 terminal");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let active_item = workspace
                        .active_pane()
                        .read(cx)
                        .active_item()
                        .expect("Center pane should have an active item");
                    let terminal_view = active_item
                        .downcast::<TerminalView>()
                        .expect("Active center item should be a TerminalView");
                    window.focus(&terminal_view.focus_handle(cx), cx);
                })
            })
            .expect("Failed to focus terminal view");
        cx.run_until_parked();

        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane().unwrap().read(cx).items_len());

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");
        cx.run_until_parked();

        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane().unwrap().read(cx).items_len());

        assert_eq!(
            center_items_after,
            center_items_before + 1,
            "New terminal should be added to the center pane"
        );
        assert_eq!(
            panel_items_after, panel_items_before,
            "Terminal panel should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_panel_when_panel_focused(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |_, window, cx| {
                window.focus(&terminal_panel.read(cx).focus_handle(cx), cx);
            })
            .expect("Failed to focus terminal panel");
        cx.run_until_parked();

        let panel_items_before = panel_items!(&terminal_panel, cx);

        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");
        cx.run_until_parked();

        let panel_items_after = panel_items!(&terminal_panel, cx);
        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "New terminal should be added to the panel when panel is focused"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "Center pane should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_local_terminal_opens_in_center_when_center_terminal_focused(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_shell(None, cx)
                    })
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create center terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let active_item = workspace
                        .active_pane()
                        .read(cx)
                        .active_item()
                        .expect("Center pane should have an active item");
                    let terminal_view = active_item
                        .downcast::<TerminalView>()
                        .expect("Active center item should be a TerminalView");
                    window.focus(&terminal_view.focus_handle(cx), cx);
                })
            })
            .expect("Failed to focus terminal view");
        cx.run_until_parked();

        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        let panel_items_before =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane().unwrap().read(cx).items_len());

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal { local: true },
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal with local=true");
        cx.run_until_parked();

        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");
        let panel_items_after =
            terminal_panel.read_with(cx, |panel, cx| panel.active_pane().unwrap().read(cx).items_len());

        assert_eq!(
            center_items_after,
            center_items_before + 1,
            "New local terminal should be added to the center pane"
        );
        assert_eq!(
            panel_items_after, panel_items_before,
            "Terminal panel should not gain a new terminal"
        );
    }

    #[gpui::test]
    async fn test_new_terminal_opens_in_panel_when_panel_focused_and_center_has_terminal(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_shell(None, cx)
                    })
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create center terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
            })
            .expect("Failed to update workspace")
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();

        window_handle
            .update(cx, |_, window, cx| {
                window.focus(&terminal_panel.read(cx).focus_handle(cx), cx);
            })
            .expect("Failed to focus terminal panel");
        cx.run_until_parked();

        let panel_items_before = panel_items!(&terminal_panel, cx);
        let center_items_before = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    TerminalPanel::new_terminal(
                        workspace,
                        &workspace::NewTerminal::default(),
                        window,
                        cx,
                    );
                })
            })
            .expect("Failed to dispatch new_terminal");
        cx.run_until_parked();

        let panel_items_after = panel_items!(&terminal_panel, cx);
        let center_items_after = window_handle
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items_len()
            })
            .expect("Failed to read center pane items");

        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "New terminal should go to panel when panel is focused, even if center has a terminal"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "Center pane should not gain a new terminal when panel is focused"
        );
    }

    async fn init_workspace_with_panel_and_files(
        files: serde_json::Value,
        root: &str,
        cx: &mut TestAppContext,
    ) -> (
        gpui::WindowHandle<MultiWorkspace>,
        Entity<TerminalPanel>,
        Entity<Workspace>,
    ) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(root, files).await;
        let project = Project::test(fs, [Path::new(root)], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

        let terminal_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                    workspace.add_panel(panel.clone(), window, cx);
                    panel
                })
            })
            .expect("Failed to initialize workspace with terminal panel");
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("Failed to read workspace");

        (window_handle, terminal_panel, workspace)
    }


    fn draw(cx: &mut VisualTestContext) {
        // The test window only lays out elements when explicitly drawn, and
        // deferred popovers take a couple of frames to mount and focus.
        for _ in 0..3 {
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
                window.draw(cx).clear(cx);
            });
            cx.run_until_parked();
        }
    }

    fn last_scheduled_task(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> task::ResolvedTask {
        let inventory = workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .project()
                    .read(cx)
                    .task_store()
                    .read(cx)
                    .task_inventory()
                    .cloned()
            })
            .expect("project should have a task inventory");
        let (_, task) = inventory
            .read_with(cx, |inventory, _| inventory.last_scheduled_task(None))
            .expect("a task should have been scheduled");
        task
    }

    const TASKS_JSON: &str = r#"[
        {
            "label": "print worktree root",
            "command": "echo",
            "args": ["$ZED_WORKTREE_ROOT"]
        }
    ]"#;

    #[gpui::test]
    async fn test_tab_bar_new_terminal_button_creates_panel_terminal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();
        draw(cx);

        let new_terminal_button = cx
            .debug_bounds("ICON-Plus")
            .expect("new terminal button should render in the focused terminal tab bar");
        let spawn_task_trigger = cx
            .debug_bounds("spawn-task")
            .expect("spawn task trigger should render next to the new terminal button");
        assert!(
            spawn_task_trigger.left() >= new_terminal_button.right(),
            "spawn task trigger should be laid out to the right of the primary button"
        );

        let panel_items_before = panel_items!(&terminal_panel, cx);
        let panel_pages_before =
            terminal_panel.read_with(cx, |panel, _| panel.groups.len());
        let center_items_before = workspace.read_with(cx, |workspace, cx| {
            workspace.active_pane().read(cx).items_len()
        });

        cx.simulate_click(new_terminal_button.center(), Modifiers::none());
        cx.run_until_parked();

        let panel_items_after = panel_items!(&terminal_panel, cx);
        let panel_pages_after =
            terminal_panel.read_with(cx, |panel, _| panel.groups.len());
        let center_items_after = workspace.read_with(cx, |workspace, cx| {
            workspace.active_pane().read(cx).items_len()
        });
        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "clicking the split button's primary button should add a terminal to the panel"
        );
        assert_eq!(
            panel_pages_after,
            panel_pages_before + 1,
            "clicking + from a non-empty page should create a new terminal page"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "clicking the split button's primary button should not add a terminal to the center pane"
        );
    }

    #[gpui::test]
    async fn test_tab_bar_renders_plain_new_terminal_button_without_task_callbacks(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        // Initialize everything except `tasks_ui` so the
        // `SpawnTaskMenuCallbacks` global is absent and the tab bar must fall
        // back to a plain "New Terminal" button instead of a split button.
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();
        draw(cx);

        let new_terminal_button = cx
            .debug_bounds("ICON-Plus")
            .expect("new terminal button should render without task-spawn callbacks");
        assert!(
            cx.debug_bounds("spawn-task").is_none(),
            "the split button's spawn-task half should not render without task-spawn callbacks"
        );

        let panel_items_before = panel_items!(&terminal_panel, cx);
        cx.simulate_click(new_terminal_button.center(), Modifiers::none());
        cx.run_until_parked();

        let panel_items_after = panel_items!(&terminal_panel, cx);
        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "clicking the fallback button should still add a terminal to the panel"
        );
    }

    #[gpui::test]
    async fn test_tab_bar_spawn_task_menu_lists_and_schedules_task(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, workspace) = init_workspace_with_panel_and_files(
            json!({
                ".zed": { "tasks.json": TASKS_JSON },
                "main.rs": "",
            }),
            path!("/project"),
            cx,
        )
        .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();

        let terminal_focus = terminal_panel.update_in(cx, |panel, window, cx| {
            let terminal_view = panel
                .active_pane()
                .unwrap()
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("panel terminal should be active");
            let focus_handle = terminal_view.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
            focus_handle
        });
        cx.run_until_parked();
        draw(cx);

        let spawn_task_trigger = cx
            .debug_bounds("spawn-task")
            .expect("spawn task trigger should render in the focused terminal tab bar");
        cx.simulate_click(spawn_task_trigger.center(), Modifiers::none());
        cx.run_until_parked();
        draw(cx);

        let task_item = cx
            .debug_bounds("spawn-task-menu-task-0")
            .expect("worktree task should be rendered in the spawn task menu");
        assert!(
            cx.debug_bounds("spawn-task-menu-task-1").is_none(),
            "task menu should list only the single worktree task from .zed/tasks.json"
        );
        cx.simulate_click(task_item.center(), Modifiers::none());
        cx.run_until_parked();
        draw(cx);

        let scheduled = last_scheduled_task(&workspace, cx);
        assert_eq!(scheduled.display_label(), "print worktree root");
        assert_eq!(scheduled.resolved.args, vec![path!("/project").to_string()]);
        assert_eq!(
            scheduled.resolved.cwd.as_deref(),
            Some(Path::new(path!("/project")))
        );
        assert!(
            cx.debug_bounds("spawn-task-menu-task-0").is_none(),
            "clicking a task should dismiss the spawn task menu"
        );
        assert!(
            cx.update(|window, cx| terminal_focus.contains_focused(window, cx)),
            "dismissing the spawn task menu should return focus to the terminal"
        );
    }

    #[gpui::test]
    async fn test_tab_bar_spawn_task_menu_escape_restores_terminal_focus(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        cx.update(|cx| {
            cx.bind_keys([gpui::KeyBinding::new("escape", menu::Cancel, None)]);
        });

        let (window_handle, terminal_panel, _workspace) = init_workspace_with_panel_and_files(
            json!({
                ".zed": { "tasks.json": TASKS_JSON },
                "main.rs": "",
            }),
            path!("/project"),
            cx,
        )
        .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();

        let terminal_focus = terminal_panel.update_in(cx, |panel, window, cx| {
            let terminal_view = panel
                .active_pane()
                .unwrap()
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("panel terminal should be active");
            let focus_handle = terminal_view.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
            focus_handle
        });
        cx.run_until_parked();

        for open_index in 0..2 {
            draw(cx);
            let spawn_task_trigger = cx
                .debug_bounds("spawn-task")
                .expect("spawn task trigger should render in the focused terminal tab bar");
            cx.simulate_click(spawn_task_trigger.center(), Modifiers::none());
            cx.run_until_parked();
            draw(cx);
            assert!(
                cx.debug_bounds("spawn-task-menu-task-0").is_some(),
                "task list should render real tasks instead of the empty state"
            );
            assert!(
                !cx.update(|window, cx| terminal_focus.contains_focused(window, cx)),
                "the opened task menu should move focus away from the terminal"
            );

            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            draw(cx);
            assert!(
                cx.debug_bounds("spawn-task-menu-task-0").is_none(),
                "escape should dismiss the spawn task menu on open #{open_index}"
            );
            assert!(
                cx.update(|window, cx| terminal_focus.contains_focused(window, cx)),
                "escape should return focus to the terminal on open #{open_index}"
            );
        }
    }

    #[gpui::test]
    async fn test_tab_bar_spawn_task_menu_uses_unified_strip_for_split_panes(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();

        let first_pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        let group_id = terminal_panel.read_with(cx, |panel, _| panel.active_group_id().unwrap());
        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_split_terminal(
                    false,
                    group_id,
                    first_pane.downgrade(),
                    SplitDirection::Right,
                    RevealStrategy::Always,
                    window,
                    cx,
                )
            })
            .await
            .expect("failed to create second terminal pane");
        terminal_panel.update_in(cx, |panel, window, cx| {
            let active_pane = first_pane.clone();
            panel.groups[panel.active_group_ix].active_pane = active_pane.clone();
            let terminal_view = active_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("panel terminal should be active");
            let focus_handle = terminal_view.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
            cx.notify();
        });
        cx.run_until_parked();
        draw(cx);

        let spawn_task_trigger = cx
            .debug_bounds("spawn-task")
            .expect("spawn task trigger should render in the focused terminal tab bar");
        cx.simulate_click(spawn_task_trigger.center(), Modifiers::none());
        cx.run_until_parked();
        draw(cx);

        let half_width = cx.update(|window, _| window.viewport_size().width / 2.0);
        let new_terminal_bounds = cx
            .debug_bounds("ICON-Plus")
            .expect("the fixed action bar should keep rendering its buttons");
        assert!(
            new_terminal_bounds.center().x > half_width,
            "single-page terminal action buttons sit at the trailing edge of the fixed action bar"
        );
        assert!(
            cx.debug_bounds("terminal-tab-bar-action-bar").is_none(),
            "split panes should use the unified tab strip instead of the fixed action bar"
        );
        assert!(
            cx.debug_bounds("terminal-unified-tab-bar").is_some(),
            "a single page with split panes must render the unified tab strip"
        );
    }

    #[gpui::test]
    async fn test_vertical_tab_bar_layout(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        for _ in 0..2 {
            terminal_panel
                .update_in(cx, |panel, window, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
                .await
                .expect("Failed to create panel terminal");
        }
        cx.run_until_parked();
        draw(cx);

        let horizontal_bounds = cx
            .debug_bounds("terminal-unified-tab-bar")
            .expect("unified tab bar should render in horizontal mode");
        assert!(
            horizontal_bounds.size.width > px(360.),
            "horizontal tab bar should span the panel width, got {:?}",
            horizontal_bounds
        );
        assert!(
            cx.debug_bounds("terminal-tab-bar-action-bar").is_none(),
            "horizontal multi-page tabs keep the action buttons in the tab bar"
        );

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.terminal.get_or_insert_default().tab_bar_layout =
                    Some(settings::TerminalTabBarLayout::Vertical);
            });
        });
        cx.run_until_parked();
        draw(cx);

        let vertical_bounds = cx
            .debug_bounds("terminal-unified-tab-bar")
            .expect("unified tab bar should render in vertical mode");
        assert!(
            vertical_bounds.size.width >= px(179.) && vertical_bounds.size.width <= px(181.),
            "vertical tab bar should be 180px wide, got {:?}",
            vertical_bounds
        );
        assert!(
            vertical_bounds.size.height > horizontal_bounds.size.height,
            "vertical tab bar should span the panel height ({:?}) instead of one horizontal row ({:?})",
            vertical_bounds,
            horizontal_bounds
        );

        let action_bar = cx
            .debug_bounds("terminal-tab-bar-action-bar")
            .expect("vertical tabs should render the fixed action bar");
        assert!(
            action_bar.size.width > px(360.),
            "fixed action bar must span the full panel width, got {:?}",
            action_bar
        );
        assert!(
            action_bar.bottom() <= vertical_bounds.top(),
            "fixed action bar must sit above the vertical tab column: bar {:?}, tabs {:?}",
            action_bar,
            vertical_bounds
        );
        let plus = cx
            .debug_bounds("ICON-Plus")
            .expect("buttons should render in the fixed action bar");
        assert!(
            plus.top() >= action_bar.top()
                && plus.bottom() <= action_bar.bottom()
                && plus.center().x > action_bar.center().x,
            "buttons should sit at the trailing edge of the fixed action bar: button {:?}, bar {:?}",
            plus,
            action_bar
        );

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                let terminal = settings.terminal.get_or_insert_default();
                terminal.tab_bar_side = Some(settings::TerminalTabBarSide::Right);
                terminal.tab_bar_width = Some(settings::PixelSetting(240.0));
            });
        });
        cx.run_until_parked();
        draw(cx);

        let right_bounds = cx
            .debug_bounds("terminal-unified-tab-bar")
            .expect("unified tab bar should render on the right side");
        assert!(
            right_bounds.size.width >= px(239.) && right_bounds.size.width <= px(241.),
            "vertical tab bar should honor tab_bar_width, got {:?}",
            right_bounds
        );
        assert!(
            right_bounds.left() > vertical_bounds.left() + px(100.),
            "right-side tab bar should move to the other side of the content: left side {:?}, right side {:?}",
            vertical_bounds,
            right_bounds
        );

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                let terminal = settings.terminal.get_or_insert_default();
                terminal.tab_bar_side = Some(settings::TerminalTabBarSide::Left);
                terminal.tab_bar_width = Some(settings::PixelSetting(180.0));
                terminal.tab_bar_layout = Some(settings::TerminalTabBarLayout::Horizontal);
            });
        });
        cx.run_until_parked();
        draw(cx);
        let restored_bounds = cx
            .debug_bounds("terminal-unified-tab-bar")
            .expect("unified tab bar should render after returning to horizontal mode");
        assert!(
            restored_bounds.size.width > px(360.)
                && restored_bounds.size.height == horizontal_bounds.size.height,
            "tab bar should return to its horizontal geometry, got {:?}",
            restored_bounds
        );
        assert!(
            cx.debug_bounds("terminal-tab-bar-action-bar").is_none(),
            "returning to horizontal multi-page mode should remove the fixed action bar"
        );
    }

    #[gpui::test]
    async fn test_vertical_tab_bar_buttons_hosted_in_dock_header(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        for _ in 0..2 {
            terminal_panel
                .update_in(cx, |panel, window, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
                .await
                .expect("Failed to create panel terminal");
        }
        cx.run_until_parked();
        draw(cx);

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.dock.get_or_insert_default().bottom_panel_buttons =
                    Some(settings::DockPanelButtonPosition::DockHeader);
                settings.terminal.get_or_insert_default().tab_bar_layout =
                    Some(settings::TerminalTabBarLayout::Vertical);
            });
        });
        cx.run_until_parked();
        if !workspace.read_with(cx, |workspace, cx| {
            workspace.bottom_dock().read(cx).is_open()
        }) {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.toggle_dock(DockPosition::Bottom, window, cx);
            });
            cx.run_until_parked();
        }
        draw(cx);

        let panel_icon = cx
            .debug_bounds("ICON-TerminalAlt")
            .expect("terminal panel icon should render in the dock header");
        let plus = cx
            .debug_bounds("ICON-Plus")
            .expect("tab bar buttons should render alongside the dock header panel buttons");
        assert!(
            (plus.center().y - panel_icon.center().y).abs() <= px(2.),
            "tab bar buttons should share the dock header row with the panel buttons: button {:?}, panel icon {:?}",
            plus,
            panel_icon
        );
        let half_width = cx.update(|window, _| window.viewport_size().width / 2.0);
        assert!(
            plus.center().x > half_width,
            "vertical dock header buttons should be right-aligned to match horizontal mode: button {:?}, half width {:?}",
            plus,
            half_width
        );
        let vertical_bounds = cx
            .debug_bounds("terminal-unified-tab-bar")
            .expect("vertical tab bar should stay in the panel body");
        assert!(
            plus.center().y < vertical_bounds.top(),
            "tab bar buttons should sit in the dock header above the vertical tab bar: button {:?}, bar {:?}",
            plus,
            vertical_bounds
        );
        assert!(
            cx.debug_bounds("terminal-tab-bar-action-bar").is_none(),
            "dock-header placement must not also render the in-body action bar"
        );
    }

    #[gpui::test]
    async fn test_dock_header_tab_strip_hosted_in_dock_header(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        for _ in 0..2 {
            terminal_panel
                .update_in(cx, |panel, window, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
                .await
                .expect("Failed to create panel terminal");
        }
        cx.run_until_parked();

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.dock.get_or_insert_default().bottom_panel_buttons =
                    Some(settings::DockPanelButtonPosition::DockHeader);
            });
        });
        cx.run_until_parked();
        if !workspace.read_with(cx, |workspace, cx| {
            workspace.bottom_dock().read(cx).is_open()
        }) {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.toggle_dock(DockPosition::Bottom, window, cx);
            });
            cx.run_until_parked();
        }
        cx.run_until_parked();
        draw(cx);

        assert!(
            cx.debug_bounds("terminal-dock-header-tab-strip").is_some(),
            "horizontal tab strip should render in the dock header center slot"
        );
        assert!(
            cx.debug_bounds("terminal-unified-tab-bar").is_none(),
            "the in-body unified tab bar should not render while the tab strip is hosted in the dock header"
        );
        let panel_icon = cx
            .debug_bounds("ICON-TerminalAlt")
            .expect("terminal panel icon should render in the dock header");
        let plus = cx
            .debug_bounds("ICON-Plus")
            .expect("tab bar buttons should render alongside the dock header panel buttons");
        assert!(
            (plus.center().y - panel_icon.center().y).abs() <= px(2.),
            "tab bar buttons should share the dock header row with the panel buttons"
        );
        assert!(
            plus.center().x > panel_icon.center().x,
            "tab bar buttons should render to the right of the panel buttons"
        );
    }

    #[gpui::test]
    async fn test_dock_header_placement_hides_status_bar_icon(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();
        draw(cx);

        assert!(
            cx.debug_bounds("ICON-TerminalAlt").is_some(),
            "terminal icon should render in the status bar with the default placement"
        );

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.dock.get_or_insert_default().bottom_panel_buttons =
                    Some(settings::DockPanelButtonPosition::DockHeader);
            });
        });
        cx.run_until_parked();
        draw(cx);

        if !workspace.read_with(cx, |workspace, cx| {
            workspace.bottom_dock().read(cx).is_open()
        }) {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.toggle_dock(DockPosition::Bottom, window, cx);
            });
            cx.run_until_parked();
            draw(cx);
        }
        assert!(
            cx.debug_bounds("ICON-TerminalAlt").is_some(),
            "terminal icon should render in the dock header while the dock is open"
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_dock(DockPosition::Bottom, window, cx);
        });
        cx.run_until_parked();
        draw(cx);
        assert!(
            cx.debug_bounds("ICON-TerminalAlt").is_none(),
            "status bar must not render the terminal icon with dock header placement, even while the dock is closed"
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_dock(DockPosition::Bottom, window, cx);
        });
        cx.run_until_parked();
        draw(cx);
        assert!(
            cx.debug_bounds("ICON-TerminalAlt").is_some(),
            "reopening the dock should restore its header panel button"
        );
    }

    #[gpui::test]
    async fn test_unified_tab_bar_hides_buttons_when_disabled(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();
        draw(cx);
        assert!(
            cx.debug_bounds("ICON-Plus").is_some(),
            "unified tab bar buttons should render by default"
        );

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .tab_bar
                    .get_or_insert_default()
                    .show_tab_bar_buttons = Some(false);
            });
        });
        cx.run_until_parked();
        draw(cx);
        assert!(
            cx.debug_bounds("ICON-Plus").is_none(),
            "show_tab_bar_buttons=false should hide the whole unified button group"
        );

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .tab_bar
                    .get_or_insert_default()
                    .show_tab_bar_buttons = Some(true);
            });
        });
        cx.run_until_parked();
        draw(cx);
        assert!(
            cx.debug_bounds("ICON-Plus").is_some(),
            "enabling show_tab_bar_buttons should restore the unified buttons"
        );
    }

    #[gpui::test]
    async fn test_tab_bar_spawn_task_menu_empty_state_offers_modal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();
        draw(cx);

        let spawn_task_trigger = cx
            .debug_bounds("spawn-task")
            .expect("spawn task trigger should render in the focused terminal tab bar");
        cx.simulate_click(spawn_task_trigger.center(), Modifiers::none());
        cx.run_until_parked();
        draw(cx);

        assert!(
            cx.debug_bounds("spawn-task-menu-task-0").is_none(),
            "an empty task project should not list task items"
        );
        let modal_fallback = cx
            .debug_bounds("spawn-task-menu-open-modal")
            .expect("an empty task list should still offer the Spawn Task… modal fallback");
        cx.simulate_click(modal_fallback.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(
            workspace.read_with(cx, |workspace, cx| workspace
                .active_modal::<tasks_ui::TasksModal>(cx)
                .is_some()),
            "clicking the Spawn Task… fallback should open the tasks modal"
        );
    }

    #[gpui::test]
    async fn test_tab_bar_new_terminal_button_targets_panel_when_center_terminal_focused(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create panel terminal");
        workspace
            .update_in(cx, |workspace, window, cx| {
                TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                    project.create_terminal_shell(None, cx)
                })
            })
            .await
            .expect("Failed to create center terminal");
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            let terminal_view = workspace
                .active_pane()
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("center terminal should be active");
            window.focus(&terminal_view.focus_handle(cx), cx);
        });
        cx.run_until_parked();
        draw(cx);

        let panel_items_before = panel_items!(&terminal_panel, cx);
        let center_items_before = workspace.read_with(cx, |workspace, cx| {
            workspace.active_pane().read(cx).items_len()
        });

        let new_terminal_button = cx
            .debug_bounds("ICON-Plus")
            .expect("new terminal button should render in the terminal tab bar");
        cx.simulate_click(new_terminal_button.center(), Modifiers::none());
        cx.run_until_parked();

        let panel_items_after = panel_items!(&terminal_panel, cx);
        let center_items_after = workspace.read_with(cx, |workspace, cx| {
            workspace.active_pane().read(cx).items_len()
        });
        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "clicking the panel + button must add a terminal to the panel even when a center terminal is focused"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "clicking the panel + button must not add a terminal to the center pane"
        );
    }

    #[gpui::test]
    async fn test_external_strip_drop_target_double_click_targets_panel_when_center_terminal_focused(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        for _ in 0..2 {
            terminal_panel
                .update_in(cx, |panel, window, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
                .await
                .expect("Failed to create panel terminal");
        }
        workspace
            .update_in(cx, |workspace, window, cx| {
                TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                    project.create_terminal_shell(None, cx)
                })
            })
            .await
            .expect("Failed to create center terminal");
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            let terminal_view = workspace
                .active_pane()
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .expect("center terminal should be active");
            window.focus(&terminal_view.focus_handle(cx), cx);
        });
        cx.run_until_parked();
        draw(cx);

        let panel_items_before = panel_items!(&terminal_panel, cx);
        let center_items_before = workspace.read_with(cx, |workspace, cx| {
            workspace.active_pane().read(cx).items_len()
        });

        let drop_target = cx
            .debug_bounds("terminal-tab-strip-append")
            .expect("terminal tab strip append target should render in the terminal tab bar");
        cx.simulate_event(MouseDownEvent {
            position: drop_target.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::none(),
            click_count: 2,
            first_mouse: false,
        });
        cx.run_until_parked();
        cx.simulate_event(MouseUpEvent {
            position: drop_target.center(),
            button: MouseButton::Left,
            modifiers: Modifiers::none(),
            click_count: 2,
        });
        cx.run_until_parked();

        let panel_items_after = panel_items!(&terminal_panel, cx);
        let center_items_after = workspace.read_with(cx, |workspace, cx| {
            workspace.active_pane().read(cx).items_len()
        });
        assert_eq!(
            panel_items_after,
            panel_items_before + 1,
            "double-clicking the panel drop target must add a terminal to the panel even when a center terminal is focused"
        );
        assert_eq!(
            center_items_after, center_items_before,
            "double-clicking the panel drop target must not add a terminal to the center pane"
        );
    }

    #[gpui::test]
    async fn test_split_page_renders_tab_per_terminal_and_switches_with_page_tabs(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create first panel terminal");
        cx.run_until_parked();

        let first_pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        let group_id = terminal_panel.read_with(cx, |panel, _| panel.active_group_id().unwrap());
        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_split_terminal(
                    false,
                    group_id,
                    first_pane.downgrade(),
                    SplitDirection::Right,
                    RevealStrategy::Always,
                    window,
                    cx,
                )
            })
            .await
            .expect("Failed to create second terminal pane");
        cx.run_until_parked();

        let tab_entries = terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 1, "split panes stay in one page");
            assert_eq!(panel.groups[panel.active_group_ix].group.panes().len(), 2);
            assert!(panel.show_tab_strip(cx));
            panel.visible_tab_entries(cx)
        });
        assert_eq!(
            tab_entries.len(),
            2,
            "each terminal in a split page renders its own tab"
        );
        assert!(tab_entries.iter().all(|entry| entry.group_ix == 0));
        assert_ne!(tab_entries[0].item_id, tab_entries[1].item_id);

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create second page terminal");
        cx.run_until_parked();
        draw(cx);

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 2);
            assert_eq!(panel.active_group_ix, 1);
            assert_eq!(panel.groups[panel.active_group_ix].group.panes().len(), 1);
            assert!(
                panel.groups[0].group.panes().len() == 2,
                "the hidden split page must keep both panes"
            );
            let entries = panel.visible_tab_entries(cx);
            assert_eq!(
                entries.len(),
                3,
                "split page terminals plus the second page terminal must render three tabs"
            );
            assert_eq!(
                entries
                    .iter()
                    .map(|entry| entry.group_ix)
                    .collect::<Vec<_>>(),
                vec![0, 0, 1]
            );
        });

        terminal_panel.update_in(cx, |panel, _, cx| {
            panel.active_group_ix = 0;
            panel.serialize(cx);
            cx.notify();
        });
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.active_group_ix, 0);
            assert_eq!(panel.groups[panel.active_group_ix].group.panes().len(), 2);
            assert_eq!(panel.groups[1].group.panes().len(), 1);
            let entries = panel.visible_tab_entries(cx);
            assert_eq!(entries.len(), 3);
            assert_eq!(
                entries
                    .iter()
                    .map(|entry| entry.group_ix)
                    .collect::<Vec<_>>(),
                vec![0, 0, 1]
            );
            assert!(
                entries
                    .iter()
                    .all(|entry| entry.pane.read(cx).items_len() > 0),
                "every tab entry must belong to a non-empty pane"
            );
        });
    }

    #[gpui::test]
    async fn test_vertical_tab_bar_clamps_extreme_widths(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        for _ in 0..2 {
            terminal_panel
                .update_in(cx, |panel, window, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
                .await
                .expect("Failed to create panel terminal");
        }
        cx.run_until_parked();

        for (raw_width, expected_clamped) in [
            (0.0, px(terminal::terminal_settings::MIN_TAB_BAR_WIDTH)),
            (40.0, px(terminal::terminal_settings::MIN_TAB_BAR_WIDTH)),
            (10000.0, px(terminal::terminal_settings::MAX_TAB_BAR_WIDTH)),
        ] {
            cx.update_global(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    let terminal = settings.terminal.get_or_insert_default();
                    terminal.tab_bar_layout = Some(settings::TerminalTabBarLayout::Vertical);
                    terminal.tab_bar_width = Some(settings::PixelSetting(raw_width));
                });
            });
            cx.run_until_parked();
            draw(cx);

            let bar_bounds = cx
                .debug_bounds("terminal-unified-tab-bar")
                .expect("vertical tab bar should stay visible for extreme widths");
            let half_width = cx.update(|window, _| window.viewport_size().width / 2.0);
            let expected = expected_clamped.min(half_width);
            assert!(
                (bar_bounds.size.width - expected).abs() <= px(1.),
                "raw width {raw_width} should clamp to {expected:?}, got {:?}",
                bar_bounds.size.width
            );
            assert!(
                bar_bounds.size.width <= half_width + px(1.),
                "vertical tab bar should not exceed half the viewport width: bar {:?}, half {:?}",
                bar_bounds,
                half_width
            );
        }
    }

    fn dragged_tab_for(pane: &Entity<Pane>, cx: &mut VisualTestContext) -> DraggedTab {
        let item = pane.read_with(cx, |pane, _| {
            pane.active_item()
                .expect("pane should have an active item")
        });
        DraggedTab {
            pane: pane.clone(),
            item,
            ix: 0,
            detail: 0,
            is_active: true,
        }
    }

    fn pane_active_item_id(pane: &Entity<Pane>, cx: &mut VisualTestContext) -> EntityId {
        pane.read_with(cx, |pane, _| {
            pane.active_item()
                .expect("pane should have an active item")
                .item_id()
        })
    }

    fn strip_indicator(
        terminal_panel: &Entity<TerminalPanel>,
        dragged: &Entity<Pane>,
        target_group_id: TerminalGroupId,
        target: &Entity<Pane>,
        cx: &mut VisualTestContext,
    ) -> (bool, bool) {
        terminal_panel.read_with(cx, |panel, _| {
            panel.strip_drop_indicator(dragged, true, target_group_id, target)
        })
    }

    async fn add_panel_terminal(terminal_panel: &Entity<TerminalPanel>, cx: &mut VisualTestContext) {
        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
            })
            .await
            .expect("Failed to create panel terminal");
        cx.run_until_parked();
    }

    async fn split_panel_terminal(
        terminal_panel: &Entity<TerminalPanel>,
        group_id: TerminalGroupId,
        source_pane: &Entity<Pane>,
        direction: SplitDirection,
        cx: &mut VisualTestContext,
    ) {
        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_split_terminal(
                    false,
                    group_id,
                    source_pane.downgrade(),
                    direction,
                    RevealStrategy::Always,
                    window,
                    cx,
                )
            })
            .await
            .expect("Failed to split panel terminal");
        cx.run_until_parked();
    }

    fn activate_panel_tab_offset(
        terminal_panel: &Entity<TerminalPanel>,
        forward: bool,
        wrap_around: bool,
        cx: &mut VisualTestContext,
    ) {
        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.activate_item_offset(forward, wrap_around, window, cx);
        });
        cx.run_until_parked();
    }

    fn assert_panel_active_tab(
        terminal_panel: &Entity<TerminalPanel>,
        expected_group_ix: usize,
        expected_pane: &Entity<Pane>,
        label: &str,
        cx: &mut VisualTestContext,
    ) {
        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.active_group_ix, expected_group_ix, "{label}");
            let active_pane = panel
                .active_pane()
                .expect("panel should have an active pane");
            assert_eq!(
                active_pane.entity_id(),
                expected_pane.entity_id(),
                "{label}"
            );
            let active_item_id = active_pane
                .read(cx)
                .active_item()
                .expect("active pane should have an active item")
                .item_id();
            let entry = panel
                .visible_tab_entries(cx)
                .into_iter()
                .find(|entry| entry.pane.entity_id() == expected_pane.entity_id())
                .expect("expected pane should be visible in the tab strip");
            assert_eq!(active_item_id, entry.item_id, "{label}");
        });
    }

    #[gpui::test]
    async fn test_tab_shortcuts_cycle_across_splits_and_groups(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        let group0_id = terminal_panel.read_with(cx, |panel, _| panel.active_group_id().unwrap());
        let pane_a = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        split_panel_terminal(&terminal_panel, group0_id, &pane_a, SplitDirection::Right, cx).await;
        let pane_b = terminal_panel.read_with(cx, |panel, _| panel.groups[0].active_pane.clone());
        add_panel_terminal(&terminal_panel, cx).await;
        let pane_c = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());

        assert_ne!(pane_a.entity_id(), pane_b.entity_id());
        assert_ne!(pane_b.entity_id(), pane_c.entity_id());

        let entries = terminal_panel.read_with(cx, |panel, cx| panel.visible_tab_entries(cx));
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries
                .iter()
                .map(|entry| (entry.group_ix, entry.pane.entity_id()))
                .collect::<Vec<_>>(),
            vec![
                (0, pane_a.entity_id()),
                (0, pane_b.entity_id()),
                (1, pane_c.entity_id()),
            ]
        );
        assert_panel_active_tab(
            &terminal_panel,
            1,
            &pane_c,
            "new group tab starts active",
            cx,
        );

        activate_panel_tab_offset(&terminal_panel, true, true, cx);
        assert_panel_active_tab(
            &terminal_panel,
            0,
            &pane_a,
            "forward wrap should cross groups to the first tab",
            cx,
        );

        activate_panel_tab_offset(&terminal_panel, false, true, cx);
        assert_panel_active_tab(
            &terminal_panel,
            1,
            &pane_c,
            "backward wrap should cross groups to the last tab",
            cx,
        );

        activate_panel_tab_offset(&terminal_panel, true, false, cx);
        assert_panel_active_tab(
            &terminal_panel,
            1,
            &pane_c,
            "forward without wrap should stay on the last tab",
            cx,
        );

        activate_panel_tab_offset(&terminal_panel, false, false, cx);
        assert_panel_active_tab(
            &terminal_panel,
            0,
            &pane_b,
            "backward without wrap should cross from the new group into the split group",
            cx,
        );

        activate_panel_tab_offset(&terminal_panel, false, false, cx);
        assert_panel_active_tab(
            &terminal_panel,
            0,
            &pane_a,
            "backward without wrap should move within the split group",
            cx,
        );

        activate_panel_tab_offset(&terminal_panel, false, false, cx);
        assert_panel_active_tab(
            &terminal_panel,
            0,
            &pane_a,
            "backward without wrap should stay on the first tab",
            cx,
        );

        activate_panel_tab_offset(&terminal_panel, true, false, cx);
        assert_panel_active_tab(
            &terminal_panel,
            0,
            &pane_b,
            "forward without wrap should move within the split group",
            cx,
        );

        activate_panel_tab_offset(&terminal_panel, true, false, cx);
        assert_panel_active_tab(
            &terminal_panel,
            1,
            &pane_c,
            "forward without wrap should cross into the new group",
            cx,
        );
    }

    #[gpui::test]
    async fn test_strip_drop_swaps_same_group_and_unsplits_across_groups(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        let pane_a = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        let group0_id = terminal_panel.read_with(cx, |panel, _| panel.active_group_id().unwrap());
        split_panel_terminal(&terminal_panel, group0_id, &pane_a, SplitDirection::Right, cx).await;
        let pane_b = terminal_panel.read_with(cx, |panel, _| panel.groups[0].active_pane.clone());
        add_panel_terminal(&terminal_panel, cx).await;
        let pane_c = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        let group1_id = terminal_panel.read_with(cx, |panel, _| panel.active_group_id().unwrap());
        assert_ne!(group0_id, group1_id);

        let external_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let external_item = dragged_tab_for(&pane_a, cx).item;
        let external_terminal_tab = DraggedTab {
            pane: external_pane.clone(),
            item: external_item,
            ix: 0,
            detail: 0,
            is_active: true,
        };
        assert_eq!(
            terminal_panel.read_with(cx, |panel, _| {
                panel.strip_drop_indicator(
                    &external_terminal_tab.pane,
                    external_terminal_tab
                        .item
                        .downcast::<TerminalView>()
                        .is_some(),
                    group1_id,
                    &pane_c,
                )
            }),
            (false, true),
            "external terminal tab shows an after indicator on the target tab"
        );

        assert_eq!(
            terminal_panel.read_with(cx, |panel, _| {
                panel.strip_drop_indicator(
                    &external_terminal_tab.pane,
                    true,
                    group0_id,
                    &pane_a,
                )
            }),
            (false, false),
            "external terminal tab over an inner pane of a split group shows no indicator"
        );
        assert_eq!(
            terminal_panel.read_with(cx, |panel, _| {
                panel.strip_drop_indicator(
                    &external_terminal_tab.pane,
                    true,
                    group0_id,
                    &pane_b,
                )
            }),
            (false, true),
            "external terminal tab over the last pane of a split group shows an after indicator"
        );

        assert_eq!(
            strip_indicator(&terminal_panel, &pane_a, group1_id, &pane_c, cx),
            (false, true),
            "earlier group tab dropped on later standalone tab shows an after indicator"
        );
        assert_eq!(
            strip_indicator(&terminal_panel, &pane_c, group0_id, &pane_a, cx),
            (true, false),
            "later group tab dropped on the first pane of an earlier split group shows a before indicator"
        );
        assert_eq!(
            strip_indicator(&terminal_panel, &pane_c, group0_id, &pane_b, cx),
            (false, false),
            "cross-group drop onto an inner pane of a split group shows no indicator"
        );
        assert_eq!(
            strip_indicator(&terminal_panel, &pane_a, group0_id, &pane_b, cx),
            (false, true),
            "same-group forward drop shows an after indicator"
        );
        assert_eq!(
            strip_indicator(&terminal_panel, &pane_b, group0_id, &pane_a, cx),
            (true, false),
            "same-group backward drop shows a before indicator"
        );
        assert_eq!(
            strip_indicator(&terminal_panel, &pane_a, group0_id, &pane_a, cx),
            (false, false),
            "self drop shows no indicator"
        );

        let dragged_a = dragged_tab_for(&pane_a, cx);
        let dragged_c = dragged_tab_for(&pane_c, cx);

        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.handle_strip_tab_drop(&dragged_a, group0_id, &pane_b, window, cx);
        });
        cx.run_until_parked();
        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 2);
            let panes = panel.groups[0].group.panes();
            assert_eq!(panes.len(), 2);
            assert_eq!(
                panes[0].entity_id(),
                pane_b.entity_id(),
                "same-group drop should swap the dragged pane into the target slot"
            );
            assert_eq!(panes[1].entity_id(), pane_a.entity_id());
            assert_eq!(
                panel.groups[0]
                    .group
                    .panes()
                    .into_iter()
                    .map(|pane| pane.read(cx).items_len())
                    .collect::<Vec<_>>(),
                vec![1, 1]
            );
        });

        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.handle_strip_tab_drop(&dragged_c, group0_id, &pane_b, window, cx);
        });
        cx.run_until_parked();
        terminal_panel.read_with(cx, |panel, _| {
            assert_eq!(panel.groups.len(), 2);
            assert_eq!(
                panel.groups[0].id, group1_id,
                "dropping a standalone group before a multi-pane group reorders the whole group"
            );
            assert_eq!(panel.groups[1].id, group0_id);
            assert_eq!(panel.groups[0].group.panes().len(), 1);
            assert_eq!(panel.groups[1].group.panes().len(), 2);
        });

        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.handle_strip_tab_drop(&dragged_a, group1_id, &pane_c, window, cx);
        });
        cx.run_until_parked();
        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 3);
            let new_group_id = panel.groups[0].id;
            assert_ne!(new_group_id, group0_id);
            assert_ne!(new_group_id, group1_id);
            assert_eq!(panel.groups[1].id, group1_id);
            assert_eq!(panel.groups[2].id, group0_id);
            assert_eq!(
                panel.groups[0].group.panes()[0].entity_id(),
                pane_a.entity_id(),
                "dropping a split tab onto a standalone tab should unsplit it into its own group"
            );
            assert_eq!(panel.groups[1].group.panes()[0].entity_id(), pane_c.entity_id());
            assert_eq!(panel.groups[2].group.panes()[0].entity_id(), pane_b.entity_id());
            assert_eq!(panel.groups[2].group.panes().len(), 1);
            for group in &panel.groups {
                assert_eq!(group.group.panes().len(), 1);
                assert_eq!(group.group.panes()[0].read(cx).items_len(), 1);
            }
            assert_eq!(
                panel.active_group_ix, 1,
                "active group should follow the previously active group id"
            );
            assert_eq!(panel.active_pane().unwrap().entity_id(), pane_c.entity_id());
        });
    }

    #[gpui::test]
    async fn test_close_scopes_close_tabs_across_groups(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        add_panel_terminal(&terminal_panel, cx).await;
        add_panel_terminal(&terminal_panel, cx).await;

        let (first_group_id, first_pane, first_item_id) =
            terminal_panel.read_with(cx, |panel, cx| {
                assert_eq!(panel.groups.len(), 3);
                let entries = panel.visible_tab_entries(cx);
                assert_eq!(entries.len(), 3);
                (
                    panel.groups[0].id,
                    panel.groups[0].active_pane.clone(),
                    entries[0].item_id,
                )
            });

        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.close_tab_scope(
                Some((first_group_id, &first_pane, first_item_id)),
                CloseScope::Others,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.groups.len(),
                1,
                "closing other tabs must prune the groups that became empty"
            );
            assert_eq!(panel.active_group_ix, 0);
            assert_eq!(
                panel.active_pane().unwrap().entity_id(),
                first_pane.entity_id()
            );
            let entries = panel.visible_tab_entries(cx);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].item_id, first_item_id);
        });

        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.close_tab_scope(
                Some((first_group_id, &first_pane, first_item_id)),
                CloseScope::All,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.groups.len(),
                1,
                "closing all tabs keeps one placeholder group"
            );
            assert_eq!(panel.total_items(cx), 0);
            assert_eq!(panel.pending_terminals_to_add, 0);
            assert_eq!(panel.reserved_initial_pane, None);
            assert!(panel.visible_tab_entries(cx).is_empty());
        });
    }

    #[gpui::test]
    async fn test_zoom_state_preserved_when_adding_new_terminal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        terminal_panel.update_in(cx, |panel, window, cx| {
            workspace::dock::Panel::set_zoomed(panel, true, window, cx);
        });
        cx.run_until_parked();
        assert!(terminal_panel.read_with(cx, |panel, _| panel.is_zoomed));

        add_panel_terminal(&terminal_panel, cx).await;
        terminal_panel.read_with(cx, |panel, cx| {
            assert!(
                panel.is_zoomed,
                "panel zoom flag must survive adding a new group"
            );
            assert_eq!(panel.groups.len(), 2);
            for group in &panel.groups {
                for pane in group.group.panes() {
                    assert!(
                        pane.read(cx).is_zoomed(),
                        "every group pane must remain zoomed after adding a terminal"
                    );
                }
            }
        });

        let group1_id = terminal_panel.read_with(cx, |panel, _| panel.groups[1].id);
        let pane_b = terminal_panel.read_with(cx, |panel, _| panel.groups[1].active_pane.clone());
        split_panel_terminal(&terminal_panel, group1_id, &pane_b, SplitDirection::Down, cx).await;
        terminal_panel.read_with(cx, |panel, cx| {
            assert!(panel.is_zoomed);
            let panes = panel.all_page_panes();
            assert_eq!(panes.len(), 3);
            for pane in panes {
                assert!(
                    pane.read(cx).is_zoomed(),
                    "split pane created while zoomed must stay zoomed"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_closing_last_terminal_while_zoomed_emits_zoom_out(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        terminal_panel.update_in(cx, |panel, window, cx| {
            workspace::dock::Panel::set_zoomed(panel, true, window, cx);
        });
        cx.run_until_parked();
        assert!(terminal_panel.read_with(cx, |panel, _| panel.is_zoomed));

        let zoom_out = Rc::new(Cell::new(false));
        let _subscription = cx.update(|_, cx| {
            let zoom_out = zoom_out.clone();
            cx.subscribe(&terminal_panel, move |_, event: &PanelEvent, _| {
                if matches!(event, PanelEvent::ZoomOut) {
                    zoom_out.set(true);
                }
            })
        });

        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        let item_id = pane_active_item_id(&pane, cx);
        pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(item_id, SaveIntent::Skip, window, cx)
        })
        .await
        .unwrap();
        cx.run_until_parked();

        assert!(
            zoom_out.get(),
            "closing the last terminal while zoomed should emit PanelEvent::ZoomOut"
        );
        terminal_panel.read_with(cx, |panel, cx| {
            assert!(!panel.is_zoomed);
            assert_eq!(panel.total_items(cx), 0);
            assert_eq!(panel.reserved_initial_pane, None);
        });
    }

    #[gpui::test]
    async fn test_reveal_strategy_never_does_not_activate_or_focus(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        let pane_a = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        let item_a_id = pane_active_item_id(&pane_a, cx);
        let focus_a = terminal_panel.read_with(cx, |_, cx| {
            pane_a
                .read(cx)
                .active_item()
                .unwrap()
                .downcast::<TerminalView>()
                .unwrap()
                .focus_handle(cx)
        });
        cx.update(|window, cx| window.focus(&focus_a, cx));
        cx.run_until_parked();
        assert!(cx.update(|window, cx| focus_a.contains_focused(window, cx)));

        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Never, window, cx)
            })
            .await
            .expect("Failed to create background terminal");
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 2);
            assert_eq!(
                panel.active_group_ix, 0,
                "Never reveal must not switch the active group"
            );
            let active_pane = panel.active_pane().unwrap();
            assert_eq!(active_pane.entity_id(), pane_a.entity_id());
            assert_eq!(
                active_pane.read(cx).active_item().unwrap().item_id(),
                item_a_id
            );
            let background_pane = panel.groups[1].active_pane.clone();
            assert_eq!(background_pane.read(cx).items_len(), 1);
            assert_eq!(panel.groups[1].group.panes().len(), 1);
        });
        assert!(
            cx.update(|window, cx| focus_a.contains_focused(window, cx)),
            "Never reveal must not steal focus from the focused terminal"
        );
    }

    #[gpui::test]
    async fn test_background_group_tab_rename_action(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        terminal_panel
            .update_in(cx, |panel, window, cx| {
                panel.add_terminal_shell(false, None, RevealStrategy::Never, window, cx)
            })
            .await
            .expect("Failed to create background panel terminal");
        cx.run_until_parked();

        let (background_group_ix, background_pane) = terminal_panel.read_with(cx, |panel, _| {
            assert_eq!(
                panel.active_group_ix, 0,
                "the second terminal should stay in a background group"
            );
            assert_eq!(panel.groups.len(), 2);
            (1, panel.groups[1].active_pane.clone())
        });
        assert_ne!(background_group_ix, 0);
        let item_handle = background_pane.read_with(cx, |pane, _| {
            pane.active_item()
                .expect("background pane should have a terminal")
                .boxed_clone()
        });
        let terminal_view = item_handle
            .downcast::<TerminalView>()
            .expect("background tab should be a TerminalView");

        cx.update(|window, cx| {
            let extra_actions = item_handle.tab_extra_context_menu_actions(window, cx);
            let (_, action) = extra_actions
                .into_iter()
                .find(|(label, _)| label.as_ref() == "Rename")
                .expect("terminal tab should expose Rename");
            assert!(
                item_handle.handle_tab_context_menu_action(&*action, window, cx),
                "background tab Rename should be handled directly"
            );
        });
        cx.run_until_parked();
        draw(cx);

        assert!(
            terminal_view.read_with(cx, |view, _| view.is_renaming()),
            "Rename on a background tab should open the rename editor"
        );
        assert!(
            cx.update(|window, cx| terminal_view
                .read(cx)
                .rename_editor_is_focused(window, cx)),
            "rename editor in the background tab should receive focus"
        );

        cx.simulate_keystrokes("renamed");
        cx.update(|window, cx| window.dispatch_action(menu::Confirm.boxed_clone(), cx));
        cx.run_until_parked();

        assert!(
            !terminal_view.read_with(cx, |view, _| view.is_renaming()),
            "Confirm should finish renaming"
        );
        assert_eq!(
            terminal_view.read_with(cx, |view, cx| view
                .tab_content_text(0, cx)
                .to_string()),
            "renamed",
            "the committed title should be shown on the background tab"
        );
    }

    #[gpui::test]
    async fn test_center_pane_inactive_terminal_tab_rename_action(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, _terminal_panel, workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        for _ in 0..2 {
            window_handle
                .update(cx, |multi_workspace, window, cx| {
                    multi_workspace.workspace().update(cx, |workspace, cx| {
                        TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                            project.create_terminal_shell(None, cx)
                        })
                    })
                })
                .expect("Failed to update workspace")
                .await
                .expect("Failed to create center terminal");
        }
        cx.run_until_parked();

        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        let (active_item_id, inactive_handle) = workspace.read_with(cx, |workspace, cx| {
            let pane = workspace.active_pane();
            let active_item_id = pane
                .read(cx)
                .active_item()
                .expect("center pane should have an active terminal")
                .item_id();
            let mut items = pane
                .read(cx)
                .items()
                .map(|item| item.boxed_clone())
                .collect::<Vec<_>>();
            assert_eq!(items.len(), 2, "center pane should have two terminal tabs");
            let inactive = items
                .drain(..)
                .find(|item| item.item_id() != active_item_id)
                .expect("center pane should have an inactive tab");
            (active_item_id, inactive)
        });
        assert_ne!(inactive_handle.item_id(), active_item_id);
        let terminal_view = inactive_handle
            .downcast::<TerminalView>()
            .expect("inactive center tab should be a TerminalView");

        cx.update(|window, cx| {
            let extra_actions = inactive_handle.tab_extra_context_menu_actions(window, cx);
            let (_, action) = extra_actions
                .into_iter()
                .find(|(label, _)| label.as_ref() == "Rename")
                .expect("terminal tab should expose Rename");
            assert!(
                inactive_handle.handle_tab_context_menu_action(&*action, window, cx),
                "inactive center tab Rename should be handled directly"
            );
        });
        cx.run_until_parked();
        draw(cx);

        assert!(
            terminal_view.read_with(cx, |view, _| view.is_renaming()),
            "Rename on an inactive center tab should open the rename editor"
        );
        assert!(
            cx.update(|window, cx| terminal_view
                .read(cx)
                .rename_editor_is_focused(window, cx)),
            "rename editor in the inactive center tab should receive focus"
        );
    }

    #[gpui::test]
    async fn test_can_drop_rejects_non_terminal_and_read_only_payloads(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        let pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());

        let paths = ExternalPaths(vec![PathBuf::from("/tmp/zed-drop")].into());
        let entry_id = ProjectEntryId::from_proto(7);
        let selected = SelectedEntry {
            worktree_id: project::WorktreeId::from_usize(0),
            entry_id,
        };
        let selection = DraggedSelection {
            active_selection: selected,
            marked_selections: vec![selected].into(),
        };
        let terminal_tab = dragged_tab_for(&pane, cx);
        let non_terminal_item = cx.update(|_, cx| cx.new(|cx| TestItem::new(cx)));
        let non_terminal_tab = DraggedTab {
            pane: pane.clone(),
            item: Box::new(non_terminal_item),
            ix: 0,
            detail: 0,
            is_active: false,
        };
        let arbitrary = 42u32;

        assert!(cx.update(|window, cx| can_drop_terminal_payload(&pane, &paths, window, cx)));
        assert!(cx.update(|window, cx| can_drop_terminal_payload(&pane, &entry_id, window, cx)));
        assert!(cx.update(|window, cx| can_drop_terminal_payload(&pane, &selection, window, cx)));
        assert!(
            cx.update(|window, cx| can_drop_terminal_payload(&pane, &terminal_tab, window, cx))
        );
        assert!(
            !cx.update(|window, cx| can_drop_terminal_payload(&pane, &non_terminal_tab, window, cx)),
            "non-terminal tabs must be rejected by the terminal pane drop predicate"
        );
        assert!(
            !cx.update(|window, cx| can_drop_terminal_payload(&pane, &arbitrary, window, cx)),
            "unrelated payloads must be rejected by the terminal pane drop predicate"
        );

        let read_only_pane = terminal_panel.update_in(cx, |panel, window, cx| {
            let workspace = panel.workspace.clone();
            let project = panel
                .current_project(cx)
                .expect("workspace should have a project");
            let pane = new_terminal_pane(workspace.clone(), project.clone(), false, window, cx);
            let read_only_view = cx.new(|cx| {
                let terminal = cx.new(|cx| {
                    terminal::TerminalBuilder::new_display_only(
                        terminal::terminal_settings::CursorShape::default(),
                        terminal::terminal_settings::AlternateScroll::On,
                        None,
                        0,
                        cx.background_executor(),
                        util::paths::PathStyle::local(),
                    )
                    .subscribe(cx)
                });
                TerminalView::new(
                    terminal,
                    workspace,
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
                .with_read_only(true)
            });
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(read_only_view), true, false, None, window, cx);
            });
            pane
        });
        cx.run_until_parked();
        assert!(
            read_only_pane.read_with(cx, |pane, cx| {
                pane.items_len() == 1
                    && pane
                        .active_item()
                        .and_then(|item| item.downcast::<TerminalView>())
                        .is_some_and(|view| view.read(cx).is_read_only())
            }),
            "read-only terminal view should be the pane's active item"
        );
        assert!(
            !cx.update(|window, cx| can_drop_terminal_payload(&read_only_pane, &paths, window, cx)),
            "read-only terminal must reject dropped paths"
        );
        assert!(
            !cx.update(|window, cx| can_drop_terminal_payload(&read_only_pane, &entry_id, window, cx)),
            "read-only terminal must reject dropped project entries"
        );
        assert!(
            !cx.update(|window, cx| can_drop_terminal_payload(&read_only_pane, &selection, window, cx)),
            "read-only terminal must reject dropped selections"
        );
        let handled = read_only_pane.update_in(cx, |pane, window, cx| {
            pane.item_for_index(0)
                .expect("read-only pane should have an item")
                .handle_drop(pane, &paths, window, cx)
        });
        assert!(
            !handled,
            "read-only terminal view must reject incoming drops"
        );
        assert_eq!(
            read_only_pane.read_with(cx, |pane, _| pane.items_len()),
            1
        );
    }

    #[gpui::test]
    async fn test_single_item_pane_rejects_canvas_tab_drop(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        let pane_a = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        add_panel_terminal(&terminal_panel, cx).await;
        let pane_b = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        let item_a_id = pane_active_item_id(&pane_a, cx);
        let item_b_id = pane_active_item_id(&pane_b, cx);
        let dragged_b = dragged_tab_for(&pane_b, cx);

        pane_a.update_in(cx, |pane, window, cx| {
            pane.handle_tab_drop(&dragged_b, 0, true, window, cx);
        });
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, _| {
            assert_eq!(
                panel.groups.len(),
                2,
                "canvas tab drop must not split or create groups"
            );
        });
        assert_eq!(pane_a.read_with(cx, |pane, _| pane.items_len()), 1);
        assert_eq!(pane_active_item_id(&pane_a, cx), item_a_id);
        assert_eq!(pane_b.read_with(cx, |pane, _| pane.items_len()), 1);
        assert_eq!(pane_active_item_id(&pane_b, cx), item_b_id);
    }

    #[gpui::test]
    async fn test_background_pane_close_does_not_steal_focus(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        let pane_a = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        add_panel_terminal(&terminal_panel, cx).await;
        let pane_b = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        let item_b_id = pane_active_item_id(&pane_b, cx);

        activate_panel_tab_offset(&terminal_panel, false, true, cx);
        let focus_a = terminal_panel.read_with(cx, |_, cx| {
            pane_a
                .read(cx)
                .active_item()
                .unwrap()
                .downcast::<TerminalView>()
                .unwrap()
                .focus_handle(cx)
        });
        cx.update(|window, cx| window.focus(&focus_a, cx));
        cx.run_until_parked();
        assert!(cx.update(|window, cx| focus_a.contains_focused(window, cx)));

        pane_b
            .update_in(cx, |pane, window, cx| {
                pane.close_item_by_id(item_b_id, SaveIntent::Skip, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.groups.len(),
                1,
                "emptied background group should be pruned"
            );
            assert_eq!(panel.active_group_ix, 0);
            assert_eq!(
                panel.active_pane().unwrap().entity_id(),
                pane_a.entity_id()
            );
            assert_eq!(pane_a.read(cx).items_len(), 1);
        });
        assert!(
            cx.update(|window, cx| focus_a.contains_focused(window, cx)),
            "closing a background pane must not steal focus"
        );

        let group0_id = terminal_panel.read_with(cx, |panel, _| panel.active_group_id().unwrap());
        split_panel_terminal(&terminal_panel, group0_id, &pane_a, SplitDirection::Right, cx).await;
        let (left_pane, right_pane) = terminal_panel.read_with(cx, |panel, _| {
            let panes = panel.groups[0].group.panes();
            assert_eq!(panes.len(), 2);
            (panes[0].clone(), panes[1].clone())
        });
        assert_eq!(left_pane.entity_id(), pane_a.entity_id());

        let focus_left = terminal_panel.read_with(cx, |_, cx| {
            left_pane
                .read(cx)
                .active_item()
                .unwrap()
                .downcast::<TerminalView>()
                .unwrap()
                .focus_handle(cx)
        });
        cx.update(|window, cx| window.focus(&focus_left, cx));
        cx.run_until_parked();
        assert!(cx.update(|window, cx| focus_left.contains_focused(window, cx)));

        let right_item_id = pane_active_item_id(&right_pane, cx);
        right_pane
            .update_in(cx, |pane, window, cx| {
                pane.close_item_by_id(right_item_id, SaveIntent::Skip, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 1);
            assert_eq!(panel.groups[0].group.panes().len(), 1);
            assert_eq!(
                panel.groups[0].active_pane.entity_id(),
                left_pane.entity_id()
            );
            assert_eq!(left_pane.read(cx).items_len(), 1);
        });
        assert!(
            cx.update(|window, cx| focus_left.contains_focused(window, cx)),
            "closing a background split pane must not steal focus"
        );
    }

    #[gpui::test]
    async fn test_background_split_group_pane_close_does_not_steal_focus(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        // Group 0 holds a focused terminal; group 1 is a background split
        // group with two terminals.
        add_panel_terminal(&terminal_panel, cx).await;
        let pane_a = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        add_panel_terminal(&terminal_panel, cx).await;
        let pane_b = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        let group1_id = terminal_panel.read_with(cx, |panel, _| panel.active_group_id().unwrap());
        split_panel_terminal(&terminal_panel, group1_id, &pane_b, SplitDirection::Right, cx).await;
        let pane_c = terminal_panel.read_with(cx, |panel, _| panel.groups[1].active_pane.clone());
        let item_c_id = pane_active_item_id(&pane_c, cx);

        activate_panel_tab_offset(&terminal_panel, true, true, cx);
        assert_panel_active_tab(
            &terminal_panel,
            0,
            &pane_a,
            "focus should wrap back to group 0's terminal",
            cx,
        );
        let focus_a = terminal_panel.read_with(cx, |_, cx| {
            pane_a
                .read(cx)
                .active_item()
                .unwrap()
                .downcast::<TerminalView>()
                .unwrap()
                .focus_handle(cx)
        });
        cx.update(|window, cx| window.focus(&focus_a, cx));
        cx.run_until_parked();
        assert!(cx.update(|window, cx| focus_a.contains_focused(window, cx)));

        pane_c
            .update_in(cx, |pane, window, cx| {
                pane.close_item_by_id(item_c_id, SaveIntent::Skip, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 2, "background split group should remain");
            assert_eq!(panel.active_group_ix, 0);
            assert_eq!(
                panel.active_pane().unwrap().entity_id(),
                pane_a.entity_id()
            );
            assert_eq!(panel.groups[1].group.panes().len(), 1);
            assert_eq!(
                panel.groups[1].active_pane.entity_id(),
                pane_b.entity_id()
            );
            assert_eq!(pane_b.read(cx).items_len(), 1);
        });
        assert!(
            cx.update(|window, cx| focus_a.contains_focused(window, cx)),
            "closing a pane in a background split group must not steal focus"
        );
    }

    #[gpui::test]
    async fn test_split_drop_rolls_back_when_move_item_fails(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        let pane_a = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        add_panel_terminal(&terminal_panel, cx).await;
        let pane_b = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        let group_b_id = terminal_panel.read_with(cx, |panel, _| panel.active_group_id().unwrap());
        let dragged_tab = dragged_tab_for(&pane_a, cx);
        let item_a_id = dragged_tab.item.item_id();

        pane_b.update(cx, |pane, _| {
            pane.drag_split_direction = Some(SplitDirection::Right);
        });
        let handled = pane_b.update_in(cx, |pane, window, cx| {
            pane.item_for_index(0)
                .expect("target pane should have a terminal")
                .handle_drop(pane, &dragged_tab, window, cx)
        });
        assert!(
            handled,
            "terminal tab drop on a split edge should be accepted"
        );

        // Remove the source terminal synchronously before the deferred split
        // task runs, so `workspace::move_item` finds nothing to move.
        pane_a.update_in(cx, |pane, window, cx| {
            pane.remove_item(item_a_id, true, false, window, cx);
        });
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 2);
            assert_eq!(panel.groups[1].group.panes().len(), 1);
            assert_eq!(
                panel.groups[1].active_pane.entity_id(),
                pane_b.entity_id()
            );
            assert_eq!(panel.active_group_ix, 1);
            assert_eq!(panel.active_group_id(), Some(group_b_id));
            assert_eq!(
                panel.active_pane().unwrap().entity_id(),
                pane_b.entity_id()
            );
            assert_eq!(pane_b.read(cx).items_len(), 1);
        });
    }

    #[gpui::test]
    async fn test_split_drop_rollback_keeps_active_pane_in_group(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        let pane_a = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        split_panel_terminal(
            &terminal_panel,
            terminal_panel.read_with(cx, |panel, _| panel.active_group_id().unwrap()),
            &pane_a,
            SplitDirection::Right,
            cx,
        )
        .await;
        let group_id = terminal_panel.read_with(cx, |panel, _| panel.active_group_id().unwrap());
        let pane_b = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        split_panel_terminal(
            &terminal_panel,
            group_id,
            &pane_a,
            SplitDirection::Left,
            cx,
        )
        .await;
        let new_pane = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());

        // Simulate the active pane closing after the left split was inserted
        // and before the failed move rolls back, leaving the new pane first.
        terminal_panel.update(cx, |panel, _| {
            let group = panel
                .groups
                .iter_mut()
                .find(|group| group.id == group_id)
                .expect("split group should exist");
            assert!(group.group.remove(&pane_a).unwrap_or(false));
            assert_eq!(group.active_pane.entity_id(), new_pane.entity_id());
            assert_eq!(group.group.first_pane().entity_id(), new_pane.entity_id());
        });
        terminal_panel.update_in(cx, |panel, _window, cx| {
            panel.rollback_failed_split_drop(
                group_id,
                &new_pane,
                pane_a.clone(),
                Some(group_id),
                cx,
            );
        });

        terminal_panel.read_with(cx, |panel, cx| {
            let group = panel
                .groups
                .iter()
                .find(|group| group.id == group_id)
                .expect("split group should still exist");
            assert!(
                !group
                    .group
                    .panes()
                    .iter()
                    .any(|pane| pane.entity_id() == new_pane.entity_id()),
                "failed split pane must be removed"
            );
            assert_eq!(group.group.panes().len(), 1);
            assert_eq!(group.active_pane.entity_id(), pane_b.entity_id());
            assert_eq!(group.group.first_pane().entity_id(), pane_b.entity_id());
            assert_eq!(pane_b.read(cx).items_len(), 1);
        });
    }

    #[gpui::test]
    async fn test_external_terminal_group_rolls_back_when_move_fails(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);

        add_panel_terminal(&terminal_panel, cx).await;
        let pane_a = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        add_panel_terminal(&terminal_panel, cx).await;
        let pane_b = terminal_panel.read_with(cx, |panel, _| panel.active_pane().unwrap());
        let group_b_id = terminal_panel.read_with(cx, |panel, _| panel.active_group_id().unwrap());

        // Simulate a drop whose dragged terminal disappeared from its source
        // pane before the async move landed; `move_item` silently returns.
        let mut dragged_tab = dragged_tab_for(&pane_a, cx);
        dragged_tab.pane = pane_b.clone();
        terminal_panel.update_in(cx, |panel, window, cx| {
            let insert_ix = panel.groups.len();
            panel.insert_external_terminal_group(&dragged_tab, insert_ix, window, cx);
            assert_eq!(panel.groups.len(), 3);
            assert_eq!(panel.active_group_ix, 2);
        });
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.groups.len(),
                2,
                "empty group created for a failed move must be removed"
            );
            assert_eq!(panel.active_group_ix, 1);
            assert_eq!(panel.active_group_id(), Some(group_b_id));
            assert_eq!(
                panel.active_pane().unwrap().entity_id(),
                pane_b.entity_id()
            );
            assert_eq!(pane_b.read(cx).items_len(), 1);
            assert!(
                panel
                    .groups
                    .iter()
                    .all(|group| group.group.panes().iter().all(|pane| pane.read(cx).items_len() > 0)),
                "panel must not keep empty groups"
            );
        });

        // Dropping at the front must also roll back and restore the previous
        // active group by id rather than by index.
        terminal_panel.update_in(cx, |panel, window, cx| {
            panel.insert_external_terminal_group(&dragged_tab, 0, window, cx);
            assert_eq!(panel.groups.len(), 3);
            assert_eq!(panel.active_group_ix, 0);
        });
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 2);
            assert_eq!(panel.active_group_ix, 1);
            assert_eq!(panel.active_group_id(), Some(group_b_id));
            assert_eq!(
                panel.active_pane().unwrap().entity_id(),
                pane_b.entity_id()
            );
            assert_eq!(pane_b.read(cx).items_len(), 1);
        });
    }

    #[gpui::test]
    async fn test_persistence_round_trip_preserves_groups_splits_and_active_page(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel, _workspace) =
            init_workspace_with_panel_and_files(json!({ "main.rs": "" }), path!("/project"), cx)
                .await;

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();
        let (pane_a, group0_id) = terminal_panel.read_with(cx, |panel, _| {
            (
                panel.active_pane().unwrap(),
                panel.active_group_id().unwrap(),
            )
        });
        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    panel.add_split_terminal(
                        false,
                        group0_id,
                        pane_a.downgrade(),
                        SplitDirection::Right,
                        RevealStrategy::Always,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();
        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    panel.add_terminal_shell(false, None, RevealStrategy::Always, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();

        let original_item_ids = terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 2);
            assert_eq!(panel.active_group_ix, 1);
            panel
                .visible_tab_entries(cx)
                .into_iter()
                .map(|entry| entry.item_id)
                .collect::<Vec<_>>()
        });
        assert_eq!(original_item_ids.len(), 3);

        let serialized =
            terminal_panel.read_with(cx, |panel, cx| serialize_terminal_panel(panel, cx));
        assert_eq!(serialized.pages.len(), 2);
        assert_eq!(serialized.active_page, 1);
        assert!(matches!(
            serialized.items,
            SerializedItems::WithSplits(_)
        ));
        match &serialized.pages[0] {
            SerializedPaneGroup::Group {
                axis,
                flexes,
                children,
            } => {
                assert_eq!(axis.0, Axis::Horizontal);
                assert_eq!(children.len(), 2);
                let flexes = flexes
                    .as_ref()
                    .expect("split group should carry normalized flexes");
                assert_eq!(flexes.len(), 2);
                let sum: f32 = flexes.iter().sum();
                let expected_sum = children.len() as f32;
                assert!(
                    (sum - expected_sum).abs() < 1e-4,
                    "serialized flexes should sum to {expected_sum}, got {sum}"
                );
                let mut active_count = 0;
                for child in children {
                    match child {
                        SerializedPaneGroup::Pane(pane) => {
                            assert_eq!(pane.children.len(), 1);
                            assert_eq!(pane.pinned_count, 0);
                            active_count += usize::from(pane.active);
                        }
                        other => panic!("split children should be panes, got {other:?}"),
                    }
                }
                assert_eq!(active_count, 1, "exactly one split pane should be active");
            }
            other => panic!("first page should serialize as a split group, got {other:?}"),
        }
        match &serialized.pages[1] {
            SerializedPaneGroup::Pane(pane) => {
                assert_eq!(pane.children.len(), 1);
                assert_eq!(pane.pinned_count, 0);
                assert!(pane.active);
            }
            other => panic!("second page should serialize as a standalone pane, got {other:?}"),
        }

        let serialized_json = serde_json::to_string(&serialized).unwrap();
        let parsed: SerializedTerminalPanel = serde_json::from_str(&serialized_json).unwrap();
        assert_eq!(parsed.pages.len(), 2);
        assert_eq!(parsed.active_page, 1);
        assert!(matches!(parsed.items, SerializedItems::WithSplits(_)));

        let dest_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();
        let restored = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let project = workspace.read(cx).project().clone();
                deserialize_terminal_panel(
                    workspace.downgrade(),
                    project,
                    WorkspaceId::default(),
                    parsed,
                    dest_panel.downgrade(),
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(restored, 3);

        dest_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 2);
            assert_eq!(panel.groups[0].group.panes().len(), 2);
            assert_eq!(panel.groups[1].group.panes().len(), 1);
            assert_eq!(panel.active_group_ix, 1);
            for group in &panel.groups {
                for pane in group.group.panes() {
                    assert_eq!(pane.read(cx).items_len(), 1);
                }
            }
            let entries = panel.visible_tab_entries(cx);
            assert_eq!(entries.len(), 3);
            for entry in entries {
                assert!(
                    !original_item_ids.contains(&entry.item_id),
                    "restored terminals should receive fresh item ids"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_pure_task_page_serialize_restore_creates_no_zombie_shell(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        init_test(cx);

        let (window_handle, terminal_panel) = init_workspace_with_panel(cx).await;

        window_handle
            .update(cx, |_, window, cx| {
                terminal_panel.update(cx, |panel, cx| {
                    panel.add_terminal_task(echo_task(), RevealStrategy::Always, window, cx)
                })
            })
            .unwrap()
            .await
            .expect("Failed to spawn task terminal");
        cx.run_until_parked();

        terminal_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 1);
            let pane = panel.active_pane().unwrap();
            assert_eq!(pane.read(cx).items_len(), 1);
            let terminal_view = pane
                .read(cx)
                .active_item()
                .unwrap()
                .downcast::<TerminalView>()
                .unwrap();
            assert!(
                terminal_view.read(cx).terminal().read(cx).task().is_some(),
                "echo task terminal should be task-backed"
            );
        });

        let serialized =
            terminal_panel.read_with(cx, |panel, cx| serialize_terminal_panel(panel, cx));
        assert!(
            serialized.pages.is_empty(),
            "pure task pages should not serialize any page"
        );
        match &serialized.items {
            SerializedItems::NoSplits(ids) => {
                assert!(
                    ids.is_empty(),
                    "task-backed terminals should be pruned from serialized items"
                );
            }
            other => panic!("expected NoSplits for an all-task page, got {other:?}"),
        }

        let dest_panel = window_handle
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    cx.new(|cx| TerminalPanel::new(workspace, window, cx))
                })
            })
            .unwrap();
        let restored = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let project = workspace.read(cx).project().clone();
                deserialize_terminal_panel(
                    workspace.downgrade(),
                    project,
                    WorkspaceId::default(),
                    serialized,
                    dest_panel.downgrade(),
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            restored, 0,
            "pure task page restore must not materialize any terminal"
        );
        dest_panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.groups.len(), 1);
            assert_eq!(panel.total_items(cx), 0);
            assert_eq!(panel.pending_terminals_to_add, 0);
            assert_eq!(panel.reserved_initial_pane, None);
            let pane = panel.active_pane().unwrap();
            assert_eq!(pane.read(cx).items_len(), 0);
            assert!(
                pane.read(cx).active_item().is_none(),
                "no zombie shell or failed terminal placeholder should be created"
            );
        });
    }

    fn set_max_tabs(cx: &mut TestAppContext, value: Option<usize>) {
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.max_tabs = value.map(|v| NonZero::new(v).unwrap())
            });
        });
    }

    pub fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
            tasks_ui::init(cx);
        });
    }
}

use crate::focus_follows_mouse::FocusFollowsMouse as _;
use crate::persistence::model::DockData;
use crate::status_bar::HideStatusItem;
use crate::workspace_settings::DockSettings;
use crate::{DraggedDock, Event, ModalLayer, Pane, WorkspaceSettings};
use crate::{Workspace, status_bar::StatusItemView};
use anyhow::Context as _;
use client::proto;
use db::kvp::KeyValueStore;

use gpui::{
    Action, Anchor, AnyElement, AnyView, App, Axis, Context, Empty, Entity, EntityId, EventEmitter,
    FocusHandle, Focusable, IntoElement, KeyContext, MouseButton, MouseDownEvent, MouseUpEvent,
    ParentElement, Render, Role, SharedString, StyleRefinement, Styled, Subscription, WeakEntity,
    Window, deferred, div, px,
};
use serde::{Deserialize, Serialize};
use settings::{DockPanelButtonPosition, Settings, SettingsStore, TerminalDockPosition};
use std::sync::Arc;
use ui::{
    ContextMenu, CountBadge, Divider, DividerColor, IconButton, Tooltip, prelude::*,
    right_click_menu,
};
use util::ResultExt as _;

pub(crate) const RESIZE_HANDLE_SIZE: Pixels = px(6.);

pub enum PanelEvent {
    ZoomIn,
    ZoomOut,
    Activate,
    Close,
    /// Emitted by a panel when metadata affecting the dock header or the
    /// panel buttons changes (e.g., tab bar settings), so the owning dock can
    /// re-render without a blanket settings-change refresh.
    MetadataChanged,
}

pub use proto::PanelId;

/// Panel-owned content rendered inside a dock header, in the `center` and
/// `actions` slots. See [`Panel::render_dock_header_content`].
pub struct DockHeaderContent {
    /// Stretchy slot between the dock's panel toggle buttons and the actions
    /// slot, such as the panel's tab bar. Takes the remaining header width;
    /// implementations that need scrolling should scroll internally.
    pub center: Option<AnyElement>,
    /// Fixed-width slot always pinned to the far end of the header, such as
    /// the panel's action buttons.
    pub actions: Option<AnyElement>,
    /// Whether the header should draw its own bottom border. Set to `false`
    /// when the center slot draws its own bottom border (e.g., a `TabBar`)
    /// to avoid a double border.
    pub draw_bottom_border: bool,
}

pub trait Panel: Focusable + EventEmitter<PanelEvent> + Render + Sized {
    fn persistent_name() -> &'static str;
    fn panel_key() -> &'static str;
    /// The `Focusable::focus_handle` root identifies the panel's subtree for containment checks
    /// and must be tracked by the panel's root element. This method returns the handle that should
    /// receive focus when the panel is activated, such as a filter, commit, or message editor; it
    /// must be a focus-tree descendant of the root or containment checks such as Zen-mode auto-close
    /// and toggle-focus will misbehave.
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.focus_handle(cx)
    }
    fn position(&self, window: &Window, cx: &App) -> DockPosition;
    fn position_is_valid(&self, position: DockPosition) -> bool;
    fn set_position(&mut self, position: DockPosition, window: &mut Window, cx: &mut Context<Self>);
    fn default_size(&self, window: &Window, cx: &App) -> Pixels;
    fn min_size(&self, _window: &Window, _cx: &App) -> Option<Pixels> {
        None
    }
    fn initial_size_state(&self, _window: &Window, _cx: &App) -> PanelSizeState {
        PanelSizeState::default()
    }
    fn size_state_changed(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn supports_flexible_size(&self) -> bool {
        false
    }
    fn has_flexible_size(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn set_flexible_size(
        &mut self,
        _flexible: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName>;
    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str>;
    fn toggle_action(&self) -> Box<dyn Action>;
    fn icon_label(&self, _window: &Window, _: &App) -> Option<String> {
        None
    }
    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn starts_open(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn set_zoomed(&mut self, _zoomed: bool, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn set_active(&mut self, _active: bool, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn pane(&self) -> Option<Entity<Pane>> {
        None
    }
    /// Renders the panel-owned content shown in the dock header: the
    /// `center` slot (such as the panel's tab bar) stretches between the
    /// dock's panel toggle buttons and the `actions` slot, which is always
    /// pinned to the far end. Called for panels in every dock position.
    /// Return `None` to render a plain header with only the toggle buttons.
    ///
    /// Rendering happens while the owning `Dock` renders, so implementations
    /// must be read-only: no `Entity::update`, no `cx.notify()`.
    fn render_dock_header_content(
        &self,
        _position: DockPosition,
        _window: &Window,
        _cx: &App,
    ) -> Option<DockHeaderContent> {
        None
    }
    fn remote_id() -> Option<proto::PanelId> {
        None
    }
    fn activation_priority(&self) -> u32;
    fn enabled(&self, _cx: &App) -> bool {
        true
    }
    /// Returns metadata describing how to hide this panel's button from the
    /// status bar by writing to user settings. Implementors should return
    /// `None` if the panel button cannot be hidden through settings.
    fn hide_button_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}

pub trait PanelHandle: Send + Sync {
    fn panel_id(&self) -> EntityId;
    fn persistent_name(&self) -> &'static str;
    fn panel_key(&self) -> &'static str;
    fn position(&self, window: &Window, cx: &App) -> DockPosition;
    fn position_is_valid(&self, position: DockPosition, cx: &App) -> bool;
    fn set_position(&self, position: DockPosition, window: &mut Window, cx: &mut App);
    fn is_zoomed(&self, window: &Window, cx: &App) -> bool;
    fn set_zoomed(&self, zoomed: bool, window: &mut Window, cx: &mut App);
    fn set_active(&self, active: bool, window: &mut Window, cx: &mut App);
    fn remote_id(&self) -> Option<proto::PanelId>;
    fn pane(&self, cx: &App) -> Option<Entity<Pane>>;
    /// Renders the panel-owned content shown in the dock header. See
    /// [`Panel::render_dock_header_content`]; must be read-only.
    fn render_dock_header_content(
        &self,
        _position: DockPosition,
        _window: &Window,
        _cx: &App,
    ) -> Option<DockHeaderContent> {
        None
    }
    fn default_size(&self, window: &Window, cx: &App) -> Pixels;
    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels>;
    fn initial_size_state(&self, window: &Window, cx: &App) -> PanelSizeState;
    fn size_state_changed(&self, window: &mut Window, cx: &mut App);
    fn supports_flexible_size(&self, cx: &App) -> bool;
    fn has_flexible_size(&self, window: &Window, cx: &App) -> bool;
    fn set_flexible_size(&self, flexible: bool, window: &mut Window, cx: &mut App);
    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName>;
    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str>;
    fn toggle_action(&self, window: &Window, cx: &App) -> Box<dyn Action>;
    fn icon_label(&self, window: &Window, cx: &App) -> Option<String>;
    fn panel_focus_handle(&self, cx: &App) -> FocusHandle;
    /// See `Panel::activation_focus_handle`.
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle;
    fn to_any(&self) -> AnyView;
    fn activation_priority(&self, cx: &App) -> u32;
    fn enabled(&self, cx: &App) -> bool;
    fn hide_button_setting(&self, cx: &App) -> Option<HideStatusItem>;
    fn move_to_next_position(&self, window: &mut Window, cx: &mut App) {
        let current_position = self.position(window, cx);
        let next_position = [
            DockPosition::Left,
            DockPosition::Bottom,
            DockPosition::Right,
        ]
        .into_iter()
        .filter(|position| self.position_is_valid(*position, cx))
        .skip_while(|valid_position| *valid_position != current_position)
        .nth(1)
        .unwrap_or(DockPosition::Left);

        self.set_position(next_position, window, cx);
    }
}

impl<T> PanelHandle for Entity<T>
where
    T: Panel,
{
    fn panel_id(&self) -> EntityId {
        Entity::entity_id(self)
    }

    fn persistent_name(&self) -> &'static str {
        T::persistent_name()
    }

    fn panel_key(&self) -> &'static str {
        T::panel_key()
    }

    fn position(&self, window: &Window, cx: &App) -> DockPosition {
        self.read(cx).position(window, cx)
    }

    fn position_is_valid(&self, position: DockPosition, cx: &App) -> bool {
        self.read(cx).position_is_valid(position)
    }

    fn set_position(&self, position: DockPosition, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_position(position, window, cx))
    }

    fn is_zoomed(&self, window: &Window, cx: &App) -> bool {
        self.read(cx).is_zoomed(window, cx)
    }

    fn set_zoomed(&self, zoomed: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_zoomed(zoomed, window, cx))
    }

    fn set_active(&self, active: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_active(active, window, cx))
    }

    fn pane(&self, cx: &App) -> Option<Entity<Pane>> {
        self.read(cx).pane()
    }

    fn render_dock_header_content(
        &self,
        position: DockPosition,
        window: &Window,
        cx: &App,
    ) -> Option<DockHeaderContent> {
        self.read(cx)
            .render_dock_header_content(position, window, cx)
    }

    fn remote_id(&self) -> Option<PanelId> {
        T::remote_id()
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        self.read(cx).default_size(window, cx)
    }

    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        self.read(cx).min_size(window, cx)
    }

    fn initial_size_state(&self, window: &Window, cx: &App) -> PanelSizeState {
        self.read(cx).initial_size_state(window, cx)
    }

    fn size_state_changed(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.size_state_changed(window, cx))
    }

    fn supports_flexible_size(&self, cx: &App) -> bool {
        self.read(cx).supports_flexible_size()
    }

    fn has_flexible_size(&self, window: &Window, cx: &App) -> bool {
        self.read(cx).has_flexible_size(window, cx)
    }

    fn set_flexible_size(&self, flexible: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_flexible_size(flexible, window, cx))
    }

    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName> {
        self.read(cx).icon(window, cx)
    }

    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str> {
        self.read(cx).icon_tooltip(window, cx)
    }

    fn toggle_action(&self, _: &Window, cx: &App) -> Box<dyn Action> {
        self.read(cx).toggle_action()
    }

    fn icon_label(&self, window: &Window, cx: &App) -> Option<String> {
        self.read(cx).icon_label(window, cx)
    }

    fn to_any(&self) -> AnyView {
        self.clone().into()
    }

    fn panel_focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).activation_focus_handle(cx)
    }

    fn activation_priority(&self, cx: &App) -> u32 {
        self.read(cx).activation_priority()
    }

    fn enabled(&self, cx: &App) -> bool {
        self.read(cx).enabled(cx)
    }

    fn hide_button_setting(&self, cx: &App) -> Option<HideStatusItem> {
        self.read(cx).hide_button_setting(cx)
    }
}

impl From<&dyn PanelHandle> for AnyView {
    fn from(val: &dyn PanelHandle) -> Self {
        val.to_any()
    }
}

/// A container with a fixed [`DockPosition`] adjacent to a certain widown edge.
/// Can contain multiple panels and show/hide itself with all contents.
pub struct Dock {
    position: DockPosition,
    panel_entries: Vec<PanelEntry>,
    workspace: WeakEntity<Workspace>,
    is_open: bool,
    active_panel_index: Option<usize>,
    focus_handle: FocusHandle,
    header_focus_handle: FocusHandle,
    restoration: DockRestoreState,
    zoom_layer_open: bool,
    modal_layer: Entity<ModalLayer>,
    _subscriptions: Vec<Subscription>,
}

enum DockRestoreState {
    Restoring { pending: Option<DockData> },
    Finished,
}

impl DockRestoreState {
    fn pending(&self) -> Option<&DockData> {
        match self {
            Self::Restoring { pending } => pending.as_ref(),
            Self::Finished => None,
        }
    }

    fn discard_pending(&mut self) {
        if let Self::Restoring { pending } = self {
            *pending = None;
        }
    }
}

impl Focusable for Dock {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DockPosition {
    Left,
    Bottom,
    Right,
}

impl From<settings::DockPosition> for DockPosition {
    fn from(value: settings::DockPosition) -> Self {
        match value {
            settings::DockPosition::Left => Self::Left,
            settings::DockPosition::Bottom => Self::Bottom,
            settings::DockPosition::Right => Self::Right,
        }
    }
}

impl Into<settings::DockPosition> for DockPosition {
    fn into(self) -> settings::DockPosition {
        match self {
            Self::Left => settings::DockPosition::Left,
            Self::Bottom => settings::DockPosition::Bottom,
            Self::Right => settings::DockPosition::Right,
        }
    }
}

impl From<TerminalDockPosition> for DockPosition {
    fn from(value: TerminalDockPosition) -> Self {
        match value {
            TerminalDockPosition::Left => DockPosition::Left,
            TerminalDockPosition::Bottom => DockPosition::Bottom,
            TerminalDockPosition::Right => DockPosition::Right,
        }
    }
}

impl DockPosition {
    fn label(&self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Bottom => "Bottom",
            Self::Right => "Right",
        }
    }

    pub fn axis(&self) -> Axis {
        match self {
            Self::Left | Self::Right => Axis::Horizontal,
            Self::Bottom => Axis::Vertical,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PanelSizeState {
    pub size: Option<Pixels>,
    #[serde(default)]
    pub flex: Option<f32>,
}

/// Snapshot of the metadata a panel's toggle button renders (`icon`,
/// `icon_tooltip`, `icon_label`). Stored per panel entry so the dock can tell
/// whether a settings change actually affects what its header renders, and
/// refresh only then.
#[derive(Clone, PartialEq)]
struct PanelIconMetadata {
    icon: Option<ui::IconName>,
    tooltip: Option<&'static str>,
    label: Option<String>,
}

impl PanelIconMetadata {
    fn of(panel: &dyn PanelHandle, window: &Window, cx: &App) -> Self {
        Self {
            icon: panel.icon(window, cx),
            tooltip: panel.icon_tooltip(window, cx),
            label: panel.icon_label(window, cx),
        }
    }
}

struct PanelEntry {
    panel: Arc<dyn PanelHandle>,
    size_state: PanelSizeState,
    icon_metadata: PanelIconMetadata,
    _subscriptions: [Subscription; 4],
}

pub struct PanelButtons {
    dock: Entity<Dock>,
    _settings_subscription: Subscription,
}

pub(crate) const PANEL_SIZE_STATE_KEY: &str = "dock_panel_size";

fn panel_uses_flexible_width(
    position: DockPosition,
    panel: &dyn PanelHandle,
    window: &Window,
    cx: &App,
) -> bool {
    position.axis() == Axis::Horizontal && panel.has_flexible_size(window, cx)
}

fn resize_panel_entry(
    position: DockPosition,
    entry: &mut PanelEntry,
    size: Option<Pixels>,
    flex: Option<f32>,
    window: &mut Window,
    cx: &mut App,
) -> (&'static str, PanelSizeState) {
    let size = size.map(|size| size.max(RESIZE_HANDLE_SIZE).round());
    let uses_flexible_width = panel_uses_flexible_width(position, entry.panel.as_ref(), window, cx);
    if uses_flexible_width {
        entry.size_state.flex = flex;
    } else {
        entry.size_state.size = size;
    }
    entry.panel.size_state_changed(window, cx);
    (entry.panel.panel_key(), entry.size_state)
}

impl Dock {
    pub fn new(
        position: DockPosition,
        modal_layer: Entity<ModalLayer>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let focus_handle = cx.focus_handle();
        let workspace = cx.entity();
        let dock = cx.new(|cx| {
            let header_focus_handle = cx.focus_handle();
            let focus_subscription =
                cx.on_focus(&focus_handle, window, |dock: &mut Dock, window, cx| {
                    if let Some(active_entry) = dock.active_panel_entry() {
                        active_entry
                            .panel
                            .activation_focus_handle(cx)
                            .focus(window, cx)
                    }
                });
            let zoom_subscription = cx.subscribe(&workspace, |dock, workspace, e: &Event, cx| {
                if matches!(e, Event::ZoomChanged) {
                    let is_zoomed = workspace.read(cx).zoomed.is_some();
                    if dock.zoom_layer_open != is_zoomed {
                        dock.zoom_layer_open = is_zoomed;
                        cx.notify();
                    }
                }
            });
            let mut last_placement = panel_button_placement(position, cx);
            let mut last_focus_follows_mouse = WorkspaceSettings::get_global(cx).focus_follows_mouse;
            let settings_subscription = cx.observe_global::<SettingsStore>(move |_, cx| {
                let placement = panel_button_placement(position, cx);
                let focus_follows_mouse = WorkspaceSettings::get_global(cx).focus_follows_mouse;
                if should_notify_dock_on_settings_change(
                    last_placement,
                    placement,
                    focus_follows_mouse != last_focus_follows_mouse,
                ) {
                    last_placement = placement;
                    last_focus_follows_mouse = focus_follows_mouse;
                    cx.notify();
                }
            });
            Self {
                position,
                workspace: workspace.downgrade(),
                panel_entries: Default::default(),
                active_panel_index: None,
                is_open: false,
                focus_handle: focus_handle.clone(),
                header_focus_handle,
                _subscriptions: vec![
                    focus_subscription,
                    zoom_subscription,
                    settings_subscription,
                ],
                restoration: DockRestoreState::Restoring { pending: None },
                zoom_layer_open: false,
                modal_layer,
            }
        });

        cx.on_focus_in(&focus_handle, window, {
            let dock = dock.downgrade();
            move |workspace, window, cx| {
                let Some(dock) = dock.upgrade() else {
                    return;
                };
                let Some(panel) = dock.read(cx).active_panel() else {
                    return;
                };
                if panel.is_zoomed(window, cx) {
                    workspace.zoomed = Some(panel.to_any().downgrade());
                    workspace.zoomed_position = Some(position);
                } else {
                    workspace.zoomed = None;
                    workspace.zoomed_position = None;
                }
                cx.emit(Event::ZoomChanged);
                workspace.dismiss_zoomed_items_to_reveal(Some(position), window, cx);
                workspace.update_active_view_for_followers(window, cx)
            }
        })
        .detach();

        cx.observe_in(&dock, window, move |workspace, dock, window, cx| {
            if dock.read(cx).is_open()
                && let Some(panel) = dock.read(cx).active_panel()
                && panel.is_zoomed(window, cx)
            {
                let next_zoomed = panel.to_any().downgrade();
                if workspace.zoomed.as_ref() != Some(&next_zoomed)
                    || workspace.zoomed_position != Some(position)
                {
                    workspace.zoomed = Some(next_zoomed);
                    workspace.zoomed_position = Some(position);
                    cx.emit(Event::ZoomChanged);
                }
                return;
            }
            if workspace.zoomed_position == Some(position) {
                workspace.zoomed = None;
                workspace.zoomed_position = None;
                cx.emit(Event::ZoomChanged);
            }
        })
        .detach();

        // Panels render their toggle buttons from settings-backed metadata
        // (`icon`, `icon_tooltip`, `icon_label`). Panels that observe their own
        // button settings refresh the dock through the `cx.observe` subscription
        // added in `add_panel`, but not every panel does; keep a metadata
        // snapshot per entry so a dock refreshes when — and only when — what
        // its header actually renders changed.
        dock.update(cx, |dock, cx| {
            let subscription =
                cx.observe_global_in::<SettingsStore>(window, move |dock, window, cx| {
                    let mut metadata_changed = false;
                    for entry in dock.panel_entries.iter_mut() {
                        let next = PanelIconMetadata::of(entry.panel.as_ref(), window, cx);
                        if next != entry.icon_metadata {
                            entry.icon_metadata = next;
                            metadata_changed = true;
                        }
                    }
                    if metadata_changed
                        && dock.is_open
                        && panel_button_placement(position, cx)
                            == DockPanelButtonPosition::DockHeader
                    {
                        cx.notify();
                    }
                });
            dock._subscriptions.push(subscription);
        });

        dock
    }

    pub fn position(&self) -> DockPosition {
        self.position
    }

    pub fn is_open(&self) -> bool {
        self.is_open
    }

    fn resizable(&self, cx: &App) -> bool {
        !(self.zoom_layer_open || self.modal_layer.read(cx).has_active_modal())
    }

    pub fn panel<T: Panel>(&self) -> Option<Entity<T>> {
        self.panel_entries
            .iter()
            .find_map(|entry| entry.panel.to_any().downcast().ok())
    }

    pub fn panel_index_for_type<T: Panel>(&self) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.to_any().downcast::<T>().is_ok())
    }

    pub fn panel_index_for_persistent_name(&self, ui_name: &str, _cx: &App) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.persistent_name() == ui_name)
    }

    pub fn panel_index_for_proto_id(&self, panel_id: PanelId) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.remote_id() == Some(panel_id))
    }

    pub fn panel_for_id(&self, panel_id: EntityId) -> Option<&Arc<dyn PanelHandle>> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel_id)
            .map(|entry| &entry.panel)
    }

    pub fn first_enabled_panel_idx(&mut self, cx: &mut Context<Self>) -> anyhow::Result<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.enabled(cx))
            .with_context(|| {
                format!(
                    "Couldn't find any enabled panel for the {} dock.",
                    self.position.label()
                )
            })
    }

    /// Whether any panel in this dock is enabled. Used to disable titlebar
    /// dock toggle buttons when there is nothing to show.
    pub fn has_enabled_panel(&self, cx: &App) -> bool {
        self.panel_entries.iter().any(|entry| entry.panel.enabled(cx))
    }

    fn active_panel_entry(&self) -> Option<&PanelEntry> {
        self.active_panel_index
            .and_then(|index| self.panel_entries.get(index))
    }

    fn active_panel_entry_mut(&mut self) -> Option<&mut PanelEntry> {
        self.active_panel_index
            .and_then(|index| self.panel_entries.get_mut(index))
    }

    pub fn active_panel_index(&self) -> Option<usize> {
        self.active_panel_index
    }

    pub fn set_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open != self.is_open {
            self.restoration.discard_pending();
        }
        self.set_open_internal(open, window, cx);
    }

    fn set_open_internal(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open != self.is_open {
            self.is_open = open;
            if let Some(active_panel) = self.active_panel_entry() {
                active_panel.panel.set_active(open, window, cx);
            }

            cx.notify();
        }
    }

    pub fn set_panel_zoomed(
        &mut self,
        panel: &AnyView,
        zoomed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for entry in &mut self.panel_entries {
            if entry.panel.panel_id() == panel.entity_id() {
                if zoomed != entry.panel.is_zoomed(window, cx) {
                    entry.panel.set_zoomed(zoomed, window, cx);
                }
            } else if entry.panel.is_zoomed(window, cx) {
                entry.panel.set_zoomed(false, window, cx);
            }
        }

        self.workspace
            .update(cx, |workspace, cx| {
                workspace.serialize_workspace(window, cx);
            })
            .ok();
        cx.notify();
    }

    pub fn zoom_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for entry in &mut self.panel_entries {
            if entry.panel.is_zoomed(window, cx) {
                entry.panel.set_zoomed(false, window, cx);
            }
        }
    }

    pub(crate) fn add_panel<T: Panel>(
        &mut self,
        panel: Entity<T>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let subscriptions = [
            cx.observe(&panel, |_, _, cx| cx.notify()),
            cx.observe_global_in::<SettingsStore>(window, {
                let workspace = workspace.clone();
                let panel = panel.clone();

                move |this, window, cx| {
                    let new_position = panel.read(cx).position(window, cx);
                    if new_position == this.position {
                        return;
                    }

                    let Ok(new_dock) = workspace.update(cx, |workspace, cx| {
                        if panel.is_zoomed(window, cx) {
                            workspace.zoomed_position = Some(new_position);
                        }
                        match new_position {
                            DockPosition::Left => &workspace.left_dock,
                            DockPosition::Bottom => &workspace.bottom_dock,
                            DockPosition::Right => &workspace.right_dock,
                        }
                        .clone()
                    }) else {
                        return;
                    };

                    let panel_id = Entity::entity_id(&panel);
                    let was_visible = this.is_open()
                        && this
                            .visible_panel()
                            .is_some_and(|active_panel| active_panel.panel_id() == panel_id);
                    let size_state = this
                        .panel_entries
                        .iter()
                        .find(|entry| entry.panel.panel_id() == panel_id)
                        .map(|entry| entry.size_state)
                        .unwrap_or_default();

                    let previous_axis = this.position.axis();
                    let next_axis = new_position.axis();
                    let size_state = if previous_axis == next_axis {
                        size_state
                    } else {
                        PanelSizeState::default()
                    };

                    if !this.remove_panel(&panel, window, cx) {
                        // Panel was already moved from this dock
                        return;
                    }

                    new_dock.update(cx, |new_dock, cx| {
                        let index =
                            new_dock.add_panel(panel.clone(), workspace.clone(), window, cx);
                        if let Some(added_panel) = new_dock.panel_for_id(panel_id).cloned() {
                            new_dock.set_panel_size_state(added_panel.as_ref(), size_state, cx);
                        }
                        if was_visible {
                            new_dock.set_open(true, window, cx);
                            new_dock.activate_panel(index, window, cx);
                        }
                    });

                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.serialize_workspace(window, cx);
                        })
                        .ok();
                }
            }),
            {
                let panel = panel.clone();
                let mut last_default_size = panel.read(cx).default_size(window, cx);

                cx.observe_global_in::<SettingsStore>(window, move |this, window, cx| {
                    let default_size = panel.read(cx).default_size(window, cx);
                    if default_size == last_default_size {
                        return;
                    }
                    last_default_size = default_size;

                    let panel_id = Entity::entity_id(&panel);
                    if let Some(entry) = this
                        .panel_entries
                        .iter_mut()
                        .find(|entry| entry.panel.panel_id() == panel_id)
                    {
                        entry.size_state.size = None;
                        entry.panel.size_state_changed(window, cx);
                        cx.notify();
                    }
                })
            },
            cx.subscribe_in(
                &panel,
                window,
                move |this, panel, event, window, cx| match event {
                    PanelEvent::ZoomIn => {
                        this.set_panel_zoomed(&panel.to_any(), true, window, cx);
                        if !PanelHandle::panel_focus_handle(panel, cx).contains_focused(window, cx)
                        {
                            window.focus(&panel.read(cx).activation_focus_handle(cx), cx);
                        }
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.zoomed = Some(panel.downgrade().into());
                                workspace.zoomed_position =
                                    Some(panel.read(cx).position(window, cx));
                                cx.emit(Event::ZoomChanged);
                            })
                            .ok();
                    }
                    PanelEvent::ZoomOut => {
                        this.set_panel_zoomed(&panel.to_any(), false, window, cx);
                        workspace
                            .update(cx, |workspace, cx| {
                                if workspace.zoomed_position == Some(this.position) {
                                    workspace.zoomed = None;
                                    workspace.zoomed_position = None;
                                    cx.emit(Event::ZoomChanged);
                                }
                                cx.notify();
                            })
                            .ok();
                    }
                    PanelEvent::Activate => {
                        if let Some(ix) = this
                            .panel_entries
                            .iter()
                            .position(|entry| entry.panel.panel_id() == Entity::entity_id(panel))
                        {
                            this.activate_panel(ix, window, cx);
                            this.set_open(true, window, cx);
                            window.focus(&panel.read(cx).activation_focus_handle(cx), cx);
                        }
                    }
                    PanelEvent::Close => {
                        if this
                            .visible_panel()
                            .is_some_and(|p| p.panel_id() == Entity::entity_id(panel))
                        {
                            this.set_open(false, window, cx);
                        }
                    }
                    PanelEvent::MetadataChanged => {
                        cx.notify();
                    }
                },
            ),
        ];

        let index = match self
            .panel_entries
            .binary_search_by_key(&panel.read(cx).activation_priority(), |entry| {
                entry.panel.activation_priority(cx)
            }) {
            Ok(ix) => {
                if cfg!(debug_assertions) {
                    panic!(
                        "Panels `{}` and `{}` have the same activation priority. Each panel must have a unique priority so the status bar order is deterministic.",
                        T::panel_key(),
                        self.panel_entries[ix].panel.panel_key()
                    );
                }
                ix
            }
            Err(ix) => ix,
        };
        if let Some(active_index) = self.active_panel_index.as_mut()
            && *active_index >= index
        {
            *active_index += 1;
        }
        let size_state = panel.read(cx).initial_size_state(window, cx);

        self.panel_entries.insert(
            index,
            PanelEntry {
                panel: Arc::new(panel.clone()),
                size_state,
                icon_metadata: PanelIconMetadata::of(&panel, window, cx),
                _subscriptions: subscriptions,
            },
        );

        self.replay_pending_serialized_state(window, cx);

        if panel.read(cx).starts_open(window, cx) {
            self.activate_panel_internal(index, window, cx);
            self.set_open_internal(true, window, cx);
        }

        cx.notify();
        index
    }

    pub(crate) fn restore_serialized_state(
        &mut self,
        serialized: DockData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &mut self.restoration {
            DockRestoreState::Restoring { pending } => {
                *pending = Some(serialized);
                self.replay_pending_serialized_state(window, cx);
            }
            DockRestoreState::Finished => {
                let active_panel_missing = serialized
                    .active_panel
                    .as_deref()
                    .filter(|_| serialized.visible)
                    .is_some_and(|name| self.panel_index_for_persistent_name(name, cx).is_none());
                if !active_panel_missing {
                    self.apply_serialized_state(&serialized, window, cx);
                }
            }
        }
    }

    fn replay_pending_serialized_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(serialized) = self.restoration.pending().cloned() else {
            return;
        };
        let waiting_for_active_panel = serialized
            .active_panel
            .as_deref()
            .filter(|_| serialized.visible)
            .is_some_and(|name| self.panel_index_for_persistent_name(name, cx).is_none());
        if waiting_for_active_panel {
            self.set_open_internal(serialized.visible, window, cx);
        } else {
            self.apply_serialized_state(&serialized, window, cx);
            self.restoration.discard_pending();
        }
    }

    fn apply_serialized_state(
        &mut self,
        serialized: &DockData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_panel) = serialized
            .active_panel
            .as_deref()
            .filter(|_| serialized.visible)
            && let Some(idx) = self.panel_index_for_persistent_name(active_panel, cx)
        {
            self.activate_panel_internal(idx, window, cx);
        }
        if serialized.zoom
            && let Some(panel) = self.active_panel()
        {
            panel.set_zoomed(true, window, cx)
        }
        self.set_open_internal(serialized.visible, window, cx);
    }

    pub(crate) fn finish_restoration(&mut self) {
        self.restoration = DockRestoreState::Finished;
    }

    pub fn remove_panel<T: Panel>(
        &mut self,
        panel: &Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(panel_ix) = self
            .panel_entries
            .iter()
            .position(|entry| entry.panel.panel_id() == Entity::entity_id(panel))
        {
            if let Some(active_panel_index) = self.active_panel_index.as_mut() {
                match panel_ix.cmp(active_panel_index) {
                    std::cmp::Ordering::Less => {
                        *active_panel_index -= 1;
                    }
                    std::cmp::Ordering::Equal => {
                        self.active_panel_index = None;
                        self.set_open(false, window, cx);
                    }
                    std::cmp::Ordering::Greater => {}
                }
            }

            self.panel_entries.remove(panel_ix);
            cx.notify();

            true
        } else {
            false
        }
    }

    pub fn panels_len(&self) -> usize {
        self.panel_entries.len()
    }

    pub fn activate_panel(&mut self, panel_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if Some(panel_ix) != self.active_panel_index {
            self.restoration.discard_pending();
        }
        self.activate_panel_internal(panel_ix, window, cx);
    }

    fn activate_panel_internal(
        &mut self,
        panel_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if Some(panel_ix) != self.active_panel_index {
            if let Some(active_panel) = self.active_panel_entry() {
                active_panel.panel.set_active(false, window, cx);
            }

            self.active_panel_index = Some(panel_ix);
            if let Some(active_panel) = self.active_panel_entry() {
                active_panel.panel.set_active(true, window, cx);
            }

            cx.notify();
        }
    }

    pub fn visible_panel(&self) -> Option<&Arc<dyn PanelHandle>> {
        let entry = self.visible_entry()?;
        Some(&entry.panel)
    }

    pub fn active_panel(&self) -> Option<&Arc<dyn PanelHandle>> {
        let panel_entry = self.active_panel_entry()?;
        Some(&panel_entry.panel)
    }

    fn visible_entry(&self) -> Option<&PanelEntry> {
        if self.is_open {
            self.active_panel_entry()
        } else {
            None
        }
    }

    pub fn zoomed_panel(&self, window: &Window, cx: &App) -> Option<Arc<dyn PanelHandle>> {
        let entry = self.visible_entry()?;
        if entry.panel.is_zoomed(window, cx) {
            Some(entry.panel.clone())
        } else {
            None
        }
    }

    /// Panel buttons focus this before dispatching their action. A zoomed panel isn't rendered
    /// inside its dock, so the dock's own handle would be outside the frame and the action dropped.
    pub(crate) fn panel_button_focus_handle(&self, window: &Window, cx: &App) -> FocusHandle {
        self.zoomed_panel(window, cx)
            .map(|panel| panel.panel_focus_handle(cx))
            .unwrap_or_else(|| self.focus_handle.clone())
    }

    pub fn active_panel_size(&self) -> Option<PanelSizeState> {
        if self.is_open {
            self.active_panel_entry().map(|entry| entry.size_state)
        } else {
            None
        }
    }

    pub fn stored_panel_size(
        &self,
        panel: &dyn PanelHandle,
        window: &Window,
        cx: &App,
    ) -> Option<Pixels> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
            .map(|entry| {
                entry
                    .size_state
                    .size
                    .unwrap_or_else(|| entry.panel.default_size(window, cx))
            })
    }

    pub fn stored_panel_size_state(&self, panel: &dyn PanelHandle) -> Option<PanelSizeState> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
            .map(|entry| entry.size_state)
    }

    pub fn stored_active_panel_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        if self.is_open {
            self.active_panel_entry().map(|entry| {
                entry
                    .size_state
                    .size
                    .unwrap_or_else(|| entry.panel.default_size(window, cx))
            })
        } else {
            None
        }
    }

    pub fn set_panel_size_state(
        &mut self,
        panel: &dyn PanelHandle,
        size_state: PanelSizeState,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(entry) = self
            .panel_entries
            .iter_mut()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
        {
            entry.size_state = size_state;
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn toggle_panel_flexible_size(
        &mut self,
        panel: &dyn PanelHandle,
        current_size: Option<Pixels>,
        current_flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self
            .panel_entries
            .iter_mut()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
        else {
            return;
        };
        let currently_flexible = entry.panel.has_flexible_size(window, cx);
        if currently_flexible {
            entry.size_state.size = current_size;
        } else {
            entry.size_state.flex = current_flex;
        }
        let panel_key = entry.panel.panel_key();
        let size_state = entry.size_state;
        let workspace = self.workspace.clone();
        entry
            .panel
            .set_flexible_size(!currently_flexible, window, cx);
        entry.panel.size_state_changed(window, cx);
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    workspace.persist_panel_size_state(panel_key, size_state, cx);
                });
            }
        });
        cx.notify();
    }

    fn resize_active_panel(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let position = self.position;
        if let Some(entry) = self.active_panel_entry_mut() {
            let (panel_key, size_state) =
                resize_panel_entry(position, entry, size, flex, window, cx);

            let workspace = self.workspace.clone();
            cx.defer(move |cx| {
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        workspace.persist_panel_size_state(panel_key, size_state, cx);
                    });
                }
            });
            cx.notify();
        }
    }

    /// Resizes the active panel and, when this dock is included in
    /// `resize_all_panels_in_dock`, all panels using the same sizing mode.
    pub fn resize_panel_sizes(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.should_resize_all_panels(cx) {
            self.resize_all_panels(size, flex, window, cx);
        } else {
            self.resize_active_panel(size, flex, window, cx);
        }
    }

    /// Resets the active panel and, when this dock is included in
    /// `resize_all_panels_in_dock`, all panels using the same sizing mode.
    pub fn reset_panel_sizes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.should_resize_all_panels(cx) {
            self.reset_all_panel_sizes(window, cx);
        } else {
            self.reset_active_panel_size(window, cx);
        }
    }

    fn reset_active_panel_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = PanelSizeState::default();
        self.resize_active_panel(state.size, state.flex, window, cx);
    }

    fn reset_all_panel_sizes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active_entry) = self.active_panel_entry() else {
            return;
        };
        let size =
            (!panel_uses_flexible_width(self.position, active_entry.panel.as_ref(), window, cx))
                .then(|| active_entry.panel.default_size(window, cx));
        self.resize_all_panels(size, None, window, cx);
    }

    fn should_resize_all_panels(&self, cx: &App) -> bool {
        WorkspaceSettings::get_global(cx)
            .resize_all_panels_in_dock
            .contains(&self.position)
    }

    fn resize_all_panels(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active_panel_index) = self.active_panel_index else {
            return;
        };

        let active_panel_uses_flexible_width = {
            let Some(active_entry) = self.panel_entries.get(active_panel_index) else {
                return;
            };
            panel_uses_flexible_width(self.position, active_entry.panel.as_ref(), window, cx)
        };
        let mut size_states_to_persist = Vec::new();
        for entry in &mut self.panel_entries {
            if panel_uses_flexible_width(self.position, entry.panel.as_ref(), window, cx)
                == active_panel_uses_flexible_width
            {
                size_states_to_persist.push(resize_panel_entry(
                    self.position,
                    entry,
                    size,
                    flex,
                    window,
                    cx,
                ));
            }
        }

        let workspace = self.workspace.clone();
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    for (panel_key, size_state) in size_states_to_persist {
                        workspace.persist_panel_size_state(panel_key, size_state, cx);
                    }
                });
            }
        });

        cx.notify();
    }

    pub fn toggle_action(&self) -> Box<dyn Action> {
        match self.position {
            DockPosition::Left => crate::ToggleLeftDock.boxed_clone(),
            DockPosition::Bottom => crate::ToggleBottomDock.boxed_clone(),
            DockPosition::Right => crate::ToggleRightDock.boxed_clone(),
        }
    }

    fn dispatch_context(cx: &App) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("Dock");

        dispatch_context
    }

    pub fn clamp_panel_size(&mut self, max_size: Pixels, window: &Window, cx: &mut Context<Self>) {
        let max_size = (max_size - RESIZE_HANDLE_SIZE).abs();
        let mut clamped = false;
        for entry in &mut self.panel_entries {
            let uses_flexible_width =
                panel_uses_flexible_width(self.position, entry.panel.as_ref(), window, cx);
            if uses_flexible_width {
                continue;
            }

            let size = entry
                .size_state
                .size
                .unwrap_or_else(|| entry.panel.default_size(window, cx));
            if size > max_size {
                entry.size_state.size = Some(max_size.max(RESIZE_HANDLE_SIZE));
                clamped = true;
            }
        }
        if clamped {
            cx.notify();
        }
    }

    pub(crate) fn load_persisted_size_state(
        workspace: &Workspace,
        panel_key: &'static str,
        cx: &App,
    ) -> Option<PanelSizeState> {
        let workspace_id = workspace
            .database_id()
            .map(|id| i64::from(id).to_string())
            .or(workspace.session_id())?;
        let kvp = KeyValueStore::global(cx);
        let scope = kvp.scoped(PANEL_SIZE_STATE_KEY);
        scope
            .read(&format!("{workspace_id}:{panel_key}"))
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str::<PanelSizeState>(&json).log_err())
    }

    fn move_header_item_focus(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::status_bar::move_focus_within_toolbar(&self.header_focus_handle, forward, window, cx);
        cx.notify();
    }
}

impl Render for Dock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dispatch_context = Self::dispatch_context(cx);
        if let Some(entry) = self.visible_entry() {
            let position = self.position;
            let header_enabled =
                panel_button_placement(position, cx) == DockPanelButtonPosition::DockHeader;
            let header =
                header_enabled.then(|| render_dock_header(self, cx.entity(), position, window, cx));
            let create_resize_handle = || {
                let handle = div()
                    .id("resize-handle")
                    .on_drag(DraggedDock(position), |dock, _, _, cx| {
                        cx.stop_propagation();
                        cx.new(|_| dock.clone())
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|dock, e: &MouseUpEvent, window, cx| {
                            if e.click_count == 2 {
                                dock.reset_panel_sizes(window, cx);
                                dock.workspace
                                    .update(cx, |workspace, cx| {
                                        workspace.serialize_workspace(window, cx);
                                    })
                                    .ok();
                                cx.stop_propagation();
                            }
                        }),
                    )
                    .occlude();
                match self.position() {
                    DockPosition::Left => deferred(
                        handle
                            .absolute()
                            .right(-RESIZE_HANDLE_SIZE / 2.)
                            .top(px(0.))
                            .h_full()
                            .w(RESIZE_HANDLE_SIZE)
                            .cursor_col_resize(),
                    ),
                    DockPosition::Bottom => deferred(
                        handle
                            .absolute()
                            .top(-RESIZE_HANDLE_SIZE / 2.)
                            .left(px(0.))
                            .w_full()
                            .h(RESIZE_HANDLE_SIZE)
                            .cursor_row_resize(),
                    ),
                    DockPosition::Right => deferred(
                        handle
                            .absolute()
                            .top(px(0.))
                            .left(-RESIZE_HANDLE_SIZE / 2.)
                            .h_full()
                            .w(RESIZE_HANDLE_SIZE)
                            .cursor_col_resize(),
                    ),
                }
            };

            let mut root = div()
                .id("dock-panel")
                .key_context(dispatch_context)
                .track_focus(&self.focus_handle(cx))
                .focus_follows_mouse(WorkspaceSettings::get_global(cx).focus_follows_mouse, cx)
                .flex()
                .bg(cx.theme().colors().panel_background)
                .border_color(cx.theme().colors().border)
                .overflow_hidden()
                .map(|this| match (header_enabled, self.position().axis()) {
                    // Width and height are always set on the workspace wrapper in
                    // render_dock, so fill whatever space the wrapper provides.
                    (true, _) | (false, Axis::Vertical) => this.w_full().h_full().flex_col(),
                    (false, Axis::Horizontal) => this.w_full().h_full().flex_row(),
                })
                .map(|this| match self.position() {
                    DockPosition::Left => this.border_r_1(),
                    DockPosition::Right => this.border_l_1(),
                    DockPosition::Bottom => this.border_t_1(),
                });

            if let Some(header) = header {
                root = root.child(header);
            }

            root = root.child({
                let panel_content = || {
                    entry
                        .panel
                        .to_any()
                        .cached(StyleRefinement::default().v_flex().size_full())
                };
                if header_enabled {
                    // With a header the dock root is always a column flex
                    // container, so the panel wrapper's main axis is vertical.
                    div().flex_1().min_h_0().child(panel_content())
                } else {
                    div()
                        .map(|this| match position.axis() {
                            Axis::Horizontal => this.w_full().h_full(),
                            Axis::Vertical => this.h_full().w_full(),
                        })
                        .child(panel_content())
                }
            });

            root.when(self.resizable(cx), |this| {
                this.child(create_resize_handle())
            })
            .into_any_element()
        } else {
            div()
                .id("dock-panel")
                .key_context(dispatch_context)
                .track_focus(&self.focus_handle(cx))
                .into_any_element()
        }
    }
}

impl PanelButtons {
    pub fn new(dock: Entity<Dock>, cx: &mut Context<Self>) -> Self {
        cx.observe(&dock, |_, _, cx| cx.notify()).detach();
        let settings_subscription = cx.observe_global::<SettingsStore>(|_, cx| cx.notify());
        Self {
            dock,
            _settings_subscription: settings_subscription,
        }
    }
}

fn panel_button_placement(position: DockPosition, cx: &App) -> DockPanelButtonPosition {
    let settings = DockSettings::get_global(cx);
    match position {
        DockPosition::Left => settings.left_panel_buttons,
        DockPosition::Bottom => settings.bottom_panel_buttons,
        DockPosition::Right => settings.right_panel_buttons,
    }
}

fn should_notify_dock_on_settings_change(
    last_placement: DockPanelButtonPosition,
    placement: DockPanelButtonPosition,
    focus_follows_mouse_changed: bool,
) -> bool {
    // In DockHeader mode, panels push their own metadata changes through
    // `PanelEvent::MetadataChanged`, so unrelated settings changes no longer
    // need to refresh the dock.
    placement != last_placement || focus_follows_mouse_changed
}

/// Panel buttons render in the status bar only when the configured placement
/// is [`DockPanelButtonPosition::StatusBar`]. [`DockPanelButtonPosition::DockHeader`]
/// never falls back to the status bar.
fn should_render_panel_buttons_in_status_bar(placement: DockPanelButtonPosition) -> bool {
    placement == DockPanelButtonPosition::StatusBar
}

fn panel_menu_anchor_and_attach(
    placement: DockPanelButtonPosition,
    dock_position: DockPosition,
) -> (Anchor, Anchor) {
    match (placement, dock_position) {
        (DockPanelButtonPosition::StatusBar, DockPosition::Left) => {
            (Anchor::BottomLeft, Anchor::TopLeft)
        }
        (DockPanelButtonPosition::StatusBar, DockPosition::Bottom | DockPosition::Right) => {
            (Anchor::BottomRight, Anchor::TopRight)
        }
        (DockPanelButtonPosition::DockHeader, DockPosition::Left) => {
            (Anchor::TopLeft, Anchor::BottomLeft)
        }
        (DockPanelButtonPosition::DockHeader, DockPosition::Right) => {
            (Anchor::TopRight, Anchor::BottomRight)
        }
        (DockPanelButtonPosition::DockHeader, DockPosition::Bottom) => {
            (Anchor::BottomLeft, Anchor::TopLeft)
        }
    }
}

/// Builds a dock's panel buttons for `placement`.
///
/// Takes the [`Dock`] by reference instead of reading it from `cx`, so it can be
/// called from `Dock::render` without re-entering the entity being rendered.
fn render_dock_panel_buttons(
    dock: &Dock,
    dock_entity: Entity<Dock>,
    placement: DockPanelButtonPosition,
    window: &mut Window,
    cx: &App,
) -> AnyElement {
    let active_index = dock.active_panel_index;
    let is_open = dock.is_open;
    let dock_position = dock.position;

    let (menu_anchor, menu_attach) = panel_menu_anchor_and_attach(placement, dock_position);

    // Only offer "hide from status bar" when the buttons actually live in the
    // status bar; in DockHeader mode there is no status-bar entry to hide.
    let show_hide_entry = placement == DockPanelButtonPosition::StatusBar;

    let workspace = dock.workspace.clone();
    let mut buttons: Vec<_> = dock
        .panel_entries
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| {
            let icon = entry.panel.icon(window, cx)?;
            let icon_tooltip = entry
                .panel
                .icon_tooltip(window, cx)
                .ok_or_else(|| {
                    anyhow::anyhow!("can't render a panel button without an icon tooltip")
                })
                .log_err()?;
            let name = entry.panel.persistent_name();
            let panel = entry.panel.clone();
            let supports_flexible = panel.supports_flexible_size(cx);
            let currently_flexible = panel.has_flexible_size(window, cx);
            let dock_for_menu = dock_entity.clone();
            let workspace_for_menu = workspace.clone();

            let is_active_button = Some(i) == active_index && is_open;
            let (action, tooltip) = if is_active_button {
                let action = dock.toggle_action();

                let tooltip: SharedString = format!("Close {} Dock", dock.position.label()).into();

                (action, tooltip)
            } else {
                let action = entry.panel.toggle_action(window, cx);

                (action, icon_tooltip.into())
            };

            let focus_handle = dock.panel_button_focus_handle(window, cx);
            let icon_label = entry.panel.icon_label(window, cx);

            Some(
                right_click_menu(name)
                    .menu(move |window, cx| {
                        const POSITIONS: [DockPosition; 3] = [
                            DockPosition::Left,
                            DockPosition::Right,
                            DockPosition::Bottom,
                        ];

                        let panel_hide = show_hide_entry
                            .then(|| panel.hide_button_setting(cx))
                            .flatten();
                        ContextMenu::build(window, cx, |mut menu, _, cx| {
                            let mut has_position_entries = false;
                            for position in POSITIONS {
                                if panel.position_is_valid(position, cx) {
                                    let is_current = position == dock_position;
                                    let panel = panel.clone();
                                    menu = menu.toggleable_entry(
                                        format!("Dock {}", position.label()),
                                        is_current,
                                        IconPosition::Start,
                                        None,
                                        move |window, cx| {
                                            if !is_current {
                                                panel.set_position(position, window, cx);
                                            }
                                        },
                                    );
                                    has_position_entries = true;
                                }
                            }
                            if supports_flexible {
                                if has_position_entries {
                                    menu = menu.separator();
                                }
                                let panel_for_flex = panel.clone();
                                let dock_for_flex = dock_for_menu.clone();
                                let workspace_for_flex = workspace_for_menu.clone();
                                menu = menu.toggleable_entry(
                                    "Flex Width",
                                    currently_flexible,
                                    IconPosition::Start,
                                    None,
                                    move |window, cx| {
                                        if !currently_flexible {
                                            if let Some(ws) = workspace_for_flex.upgrade() {
                                                ws.update(cx, |workspace, cx| {
                                                    workspace.toggle_dock_panel_flexible_size(
                                                        &dock_for_flex,
                                                        panel_for_flex.as_ref(),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }
                                        }
                                    },
                                );
                                let panel_for_fixed = panel.clone();
                                let dock_for_fixed = dock_for_menu.clone();
                                let workspace_for_fixed = workspace_for_menu.clone();
                                menu = menu.toggleable_entry(
                                    "Fixed Width",
                                    !currently_flexible,
                                    IconPosition::Start,
                                    None,
                                    move |window, cx| {
                                        if currently_flexible {
                                            if let Some(ws) = workspace_for_fixed.upgrade() {
                                                ws.update(cx, |workspace, cx| {
                                                    workspace.toggle_dock_panel_flexible_size(
                                                        &dock_for_fixed,
                                                        panel_for_fixed.as_ref(),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }
                                        }
                                    },
                                );
                            }
                            if let Some(hide) = panel_hide {
                                menu = crate::status_bar::add_hide_button_entry(
                                    menu.separator(),
                                    hide,
                                );
                            }
                            menu
                        })
                    })
                    .anchor(menu_anchor)
                    .attach(menu_attach)
                    .trigger(move |is_active, _window, _cx| {
                        // Include active state in element ID to invalidate the cached
                        // tooltip when panel state changes (e.g., via keyboard shortcut)
                        let button = IconButton::new((name, is_active_button as u64), icon)
                            .icon_size(IconSize::Small)
                            .toggle_state(is_active_button)
                            .tab_index(0isize)
                            .aria_label(icon_tooltip)
                            .on_click({
                                let action = action.boxed_clone();
                                move |_, window, cx| {
                                    window.focus(&focus_handle, cx);
                                    window.dispatch_action(action.boxed_clone(), cx)
                                }
                            })
                            .when(!is_active, |this| {
                                this.tooltip(move |_window, cx| {
                                    Tooltip::for_action(tooltip.clone(), &*action, cx)
                                })
                            });

                        div().relative().flex_none().child(button).when_some(
                            icon_label
                                .clone()
                                .filter(|_| !is_active_button)
                                .and_then(|label| label.parse::<usize>().ok()),
                            |this, count| this.child(CountBadge::new(count)),
                        )
                    }),
            )
        })
        .collect();

    if dock_position == DockPosition::Right {
        buttons.reverse();
    }

    match placement {
        DockPanelButtonPosition::StatusBar => {
            let has_buttons = !buttons.is_empty();
            h_flex()
                .gap_1()
                .when(
                    has_buttons
                        && (dock_position == DockPosition::Bottom
                            || dock_position == DockPosition::Right),
                    |this| this.child(Divider::vertical().color(DividerColor::Border)),
                )
                .children(buttons)
                .when(has_buttons && dock_position == DockPosition::Left, |this| {
                    this.child(Divider::vertical().color(DividerColor::Border))
                })
                .into_any_element()
        }
        DockPanelButtonPosition::DockHeader => h_flex()
            .flex_none()
            .gap_1()
            .items_center()
            .children(buttons)
            .into_any_element(),
    }
}

fn render_dock_header(
    dock: &Dock,
    dock_entity: Entity<Dock>,
    position: DockPosition,
    window: &mut Window,
    cx: &mut Context<Dock>,
) -> AnyElement {
    let buttons = render_dock_panel_buttons(
        dock,
        dock_entity,
        DockPanelButtonPosition::DockHeader,
        window,
        cx,
    );
    let content = dock_header_content(dock, position, window, cx);
    let header_focus_handle = dock.header_focus_handle.clone();
    let (header_id, header_label) = match position {
        DockPosition::Left => ("left-dock-header", "Left dock header"),
        DockPosition::Right => ("right-dock-header", "Right dock header"),
        DockPosition::Bottom => ("bottom-dock-header", "Bottom dock header"),
    };
    let draw_bottom_border = content
        .as_ref()
        .map_or(true, |content| content.draw_bottom_border);

    let mut header = h_flex()
        .id(header_id)
        .track_focus(&header_focus_handle)
        .role(Role::Toolbar)
        .aria_label(header_label)
        .tab_group()
        .on_key_down(
            cx.listener(|dock, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                // Arrow keys belong to the focused editor while renaming a tab
                // inline (or navigating text); don't hijack them for header
                // navigation while an editor is in the context stack.
                if window
                    .context_stack()
                    .iter()
                    .any(|context| context.contains("Editor"))
                {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "right" => {
                        dock.move_header_item_focus(true, window, cx);
                        cx.stop_propagation();
                    }
                    "left" => {
                        dock.move_header_item_focus(false, window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }),
        )
        .w_full()
        .flex_none()
        .h(ui::Tab::container_height(cx))
        .items_center()
        .when(position == DockPosition::Right, |this| this.justify_end())
        .px_1()
        .border_color(cx.theme().colors().border)
        .when(draw_bottom_border, |this| this.border_b_1())
        .child(
            div()
                .flex()
                .items_center()
                .flex_none()
                .h_full()
                .when(!draw_bottom_border, |this| {
                    this.border_b_1().border_color(cx.theme().colors().border)
                })
                .child(buttons),
        );

    if let Some(content) = content {
        let has_center = content.center.is_some();
        if let Some(center) = content.center {
            header = header.child(
                div()
                    .id("dock-header-tab-bar")
                    .flex_1()
                    .min_w_0()
                    .child(center),
            );
        }
        if let Some(actions) = content.actions {
            // Without a center slot, the actions still need to pin to the
            // right edge of the header, so let them expand and justify end.
            let mut actions_container = div()
                .id("dock-header-actions")
                .flex()
                .items_center()
                .h_full()
                .when(!draw_bottom_border, |this| {
                    this.border_b_1().border_color(cx.theme().colors().border)
                });
            if has_center {
                actions_container = actions_container.flex_none();
            } else {
                actions_container = actions_container.flex_1().justify_end();
            }
            header = header.child(actions_container.child(actions));
        }
    }

    header.into_any_element()
}

/// The active panel's dock header content, rendered for every dock position.
fn dock_header_content(
    dock: &Dock,
    position: DockPosition,
    window: &Window,
    cx: &App,
) -> Option<DockHeaderContent> {
    dock.active_panel_entry()
        .and_then(|entry| entry.panel.render_dock_header_content(position, window, cx))
}

impl Render for PanelButtons {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dock = self.dock.read(cx);
        if !should_render_panel_buttons_in_status_bar(panel_button_placement(dock.position, cx)) {
            return Empty.into_any_element();
        }

        render_dock_panel_buttons(
            dock,
            self.dock.clone(),
            DockPanelButtonPosition::StatusBar,
            window,
            cx,
        )
    }
}

impl StatusItemView for PanelButtons {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn crate::ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        // Nothing to do, panel buttons don't depend on the active center item
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // Panel buttons are hidden on a per-panel basis through each panel
        // button's own context menu.
        None
    }

    fn is_visible(&self, cx: &App) -> bool {
        let dock = self.dock.read(cx);
        !dock.panel_entries.is_empty()
            && should_render_panel_buttons_in_status_bar(panel_button_placement(dock.position, cx))
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test {
    use super::*;
    use gpui::{App, Context, Window, actions, div};

    pub struct TestPanel {
        pub position: DockPosition,
        pub zoomed: bool,
        pub active: bool,
        /// Keeps track of the values provided to [`Self::set_active`], to allow
        /// inspecting whether the panel was activated or deactivated.
        pub activation_history: Vec<bool>,
        pub focus_handle: FocusHandle,
        pub activation_focus_handle: Option<FocusHandle>,
        pub default_size: Pixels,
        pub flexible: bool,
        pub activation_priority: u32,
        pub pane: Option<Entity<Pane>>,
    }
    actions!(test_only, [ToggleTestPanel]);

    impl EventEmitter<PanelEvent> for TestPanel {}

    impl TestPanel {
        pub fn new(position: DockPosition, activation_priority: u32, cx: &mut App) -> Self {
            Self {
                position,
                zoomed: false,
                active: false,
                activation_history: Vec::new(),
                focus_handle: cx.focus_handle(),
                activation_focus_handle: None,
                default_size: px(300.),
                flexible: false,
                activation_priority,
                pane: None,
            }
        }

        pub fn new_flexible(
            position: DockPosition,
            activation_priority: u32,
            cx: &mut App,
        ) -> Self {
            Self {
                flexible: true,
                ..Self::new(position, activation_priority, cx)
            }
        }

        pub fn new_with_activation_child(
            position: DockPosition,
            activation_priority: u32,
            cx: &mut App,
        ) -> Self {
            Self {
                activation_focus_handle: Some(cx.focus_handle()),
                ..Self::new(position, activation_priority, cx)
            }
        }
    }

    impl Render for TestPanel {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("test")
                .track_focus(&self.focus_handle(cx))
                .children(self.activation_focus_handle.iter().map(|focus_handle| {
                    div().id("test-activation-child").track_focus(focus_handle)
                }))
        }
    }

    impl Panel for TestPanel {
        fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
            self.activation_focus_handle
                .clone()
                .unwrap_or_else(|| self.focus_handle(cx))
        }

        fn persistent_name() -> &'static str {
            "TestPanel"
        }

        fn panel_key() -> &'static str {
            "TestPanel"
        }

        fn position(&self, _window: &Window, _: &App) -> super::DockPosition {
            self.position
        }

        fn position_is_valid(&self, _: super::DockPosition) -> bool {
            true
        }

        fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
            self.position = position;
            cx.update_global::<SettingsStore, _>(|_, _| {});
        }

        fn default_size(&self, _window: &Window, _: &App) -> Pixels {
            self.default_size
        }

        fn initial_size_state(&self, _window: &Window, _: &App) -> PanelSizeState {
            PanelSizeState {
                size: None,
                flex: None,
            }
        }

        fn supports_flexible_size(&self) -> bool {
            self.flexible
        }

        fn has_flexible_size(&self, _window: &Window, _: &App) -> bool {
            self.flexible
        }

        fn set_flexible_size(
            &mut self,
            flexible: bool,
            _window: &mut Window,
            _cx: &mut Context<Self>,
        ) {
            self.flexible = flexible;
        }

        fn icon(&self, _window: &Window, _: &App) -> Option<ui::IconName> {
            None
        }

        fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
            None
        }

        fn toggle_action(&self) -> Box<dyn Action> {
            ToggleTestPanel.boxed_clone()
        }

        fn is_zoomed(&self, _window: &Window, _: &App) -> bool {
            self.zoomed
        }

        fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, _cx: &mut Context<Self>) {
            self.zoomed = zoomed;
        }

        fn set_active(&mut self, active: bool, _window: &mut Window, _cx: &mut Context<Self>) {
            self.active = active;
            self.activation_history.push(active);
        }

        fn activation_priority(&self) -> u32 {
            self.activation_priority
        }

        fn pane(&self) -> Option<Entity<Pane>> {
            self.pane.clone()
        }
    }

    impl Focusable for TestPanel {
        fn focus_handle(&self, _cx: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use settings::DockPanelButtonPosition;

    #[gpui::test]
    fn test_panel_button_placement_reads_each_dock_setting(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });

        cx.update(|cx| {
            assert_eq!(
                panel_button_placement(DockPosition::Left, cx),
                DockPanelButtonPosition::StatusBar
            );
            assert_eq!(
                panel_button_placement(DockPosition::Right, cx),
                DockPanelButtonPosition::StatusBar
            );
            assert_eq!(
                panel_button_placement(DockPosition::Bottom, cx),
                DockPanelButtonPosition::StatusBar
            );
        });

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.dock.get_or_insert_default().right_panel_buttons =
                        Some(DockPanelButtonPosition::DockHeader);
                });
            });
        });

        cx.update(|cx| {
            assert_eq!(
                panel_button_placement(DockPosition::Left, cx),
                DockPanelButtonPosition::StatusBar
            );
            assert_eq!(
                panel_button_placement(DockPosition::Right, cx),
                DockPanelButtonPosition::DockHeader
            );
            assert_eq!(
                panel_button_placement(DockPosition::Bottom, cx),
                DockPanelButtonPosition::StatusBar
            );
        });

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    let dock = settings.dock.get_or_insert_default();
                    dock.left_panel_buttons = Some(DockPanelButtonPosition::DockHeader);
                    dock.bottom_panel_buttons = Some(DockPanelButtonPosition::DockHeader);
                });
            });
        });

        cx.update(|cx| {
            assert_eq!(
                panel_button_placement(DockPosition::Left, cx),
                DockPanelButtonPosition::DockHeader
            );
            assert_eq!(
                panel_button_placement(DockPosition::Right, cx),
                DockPanelButtonPosition::DockHeader
            );
            assert_eq!(
                panel_button_placement(DockPosition::Bottom, cx),
                DockPanelButtonPosition::DockHeader
            );
        });
    }

    #[test]
    fn test_should_notify_dock_on_settings_change() {
        assert!(!should_notify_dock_on_settings_change(
            DockPanelButtonPosition::StatusBar,
            DockPanelButtonPosition::StatusBar,
            false,
        ));
        assert!(should_notify_dock_on_settings_change(
            DockPanelButtonPosition::StatusBar,
            DockPanelButtonPosition::StatusBar,
            true,
        ));
        assert!(should_notify_dock_on_settings_change(
            DockPanelButtonPosition::StatusBar,
            DockPanelButtonPosition::DockHeader,
            false,
        ));
        assert!(should_notify_dock_on_settings_change(
            DockPanelButtonPosition::DockHeader,
            DockPanelButtonPosition::StatusBar,
            false,
        ));
        assert!(
            !should_notify_dock_on_settings_change(
                DockPanelButtonPosition::DockHeader,
                DockPanelButtonPosition::DockHeader,
                false,
            ),
            "unrelated settings changes must not refresh a dock in DockHeader mode"
        );
    }

    #[gpui::test]
    async fn test_dock_header_notifies_on_settings_change(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        cx.run_until_parked();

        let bottom_notifications = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let left_notifications = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let _subscriptions = workspace.update(cx, |workspace, cx| {
            let bottom_dock = workspace.bottom_dock().clone();
            let left_dock = workspace.left_dock().clone();
            let bottom_notifications = bottom_notifications.clone();
            let left_notifications = left_notifications.clone();
            vec![
                cx.observe(&bottom_dock, move |_, _, _| {
                    bottom_notifications.set(bottom_notifications.get() + 1);
                }),
                cx.observe(&left_dock, move |_, _, _| {
                    left_notifications.set(left_notifications.get() + 1);
                }),
            ]
        });

        let update_unrelated_setting = |show: bool, cx: &mut gpui::VisualTestContext| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.tab_bar.get_or_insert_default().show = Some(show);
                });
            });
            cx.run_until_parked();
        };

        let before_bottom = bottom_notifications.get();
        let before_left = left_notifications.get();
        update_unrelated_setting(false, cx);
        assert_eq!(bottom_notifications.get(), before_bottom);
        assert_eq!(left_notifications.get(), before_left);

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.dock.get_or_insert_default().bottom_panel_buttons =
                    Some(DockPanelButtonPosition::DockHeader);
            });
        });
        cx.run_until_parked();
        assert!(bottom_notifications.get() > before_bottom);
        assert_eq!(left_notifications.get(), before_left);

        let before_bottom = bottom_notifications.get();
        update_unrelated_setting(true, cx);
        assert_eq!(
            bottom_notifications.get(),
            before_bottom,
            "unrelated settings changes must not refresh a dock in DockHeader mode; \
             panels push `PanelEvent::MetadataChanged` instead"
        );
        assert_eq!(left_notifications.get(), before_left);

        let before_bottom = bottom_notifications.get();
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.dock.get_or_insert_default().bottom_panel_buttons =
                    Some(DockPanelButtonPosition::StatusBar);
            });
        });
        cx.run_until_parked();
        assert!(bottom_notifications.get() > before_bottom);

        let before_bottom = bottom_notifications.get();
        update_unrelated_setting(false, cx);
        assert_eq!(bottom_notifications.get(), before_bottom);
        assert_eq!(left_notifications.get(), before_left);
    }

    #[test]
    fn test_should_render_panel_buttons_in_status_bar() {
        assert!(should_render_panel_buttons_in_status_bar(
            DockPanelButtonPosition::StatusBar
        ));
        assert!(
            !should_render_panel_buttons_in_status_bar(DockPanelButtonPosition::DockHeader),
            "DockHeader placement must never fall back to the status bar"
        );
    }

    #[test]
    fn test_panel_menu_anchor_and_attach() {
        assert_eq!(
            panel_menu_anchor_and_attach(DockPanelButtonPosition::StatusBar, DockPosition::Left),
            (Anchor::BottomLeft, Anchor::TopLeft)
        );
        assert_eq!(
            panel_menu_anchor_and_attach(DockPanelButtonPosition::StatusBar, DockPosition::Right),
            (Anchor::BottomRight, Anchor::TopRight)
        );
        assert_eq!(
            panel_menu_anchor_and_attach(DockPanelButtonPosition::StatusBar, DockPosition::Bottom),
            (Anchor::BottomRight, Anchor::TopRight)
        );
        assert_eq!(
            panel_menu_anchor_and_attach(DockPanelButtonPosition::DockHeader, DockPosition::Left),
            (Anchor::TopLeft, Anchor::BottomLeft)
        );
        assert_eq!(
            panel_menu_anchor_and_attach(DockPanelButtonPosition::DockHeader, DockPosition::Right),
            (Anchor::TopRight, Anchor::BottomRight)
        );
        assert_eq!(
            panel_menu_anchor_and_attach(DockPanelButtonPosition::DockHeader, DockPosition::Bottom),
            (Anchor::BottomLeft, Anchor::TopLeft)
        );
    }

    #[test]
    fn test_dock_panel_button_position_deserialization() {
        assert_eq!(
            serde_json::from_str::<DockPanelButtonPosition>(r#""status_bar""#).ok(),
            Some(DockPanelButtonPosition::StatusBar)
        );
        assert_eq!(
            serde_json::from_str::<DockPanelButtonPosition>(r#""dock_header""#).ok(),
            Some(DockPanelButtonPosition::DockHeader)
        );
    }

    gpui::actions!(dock_header_test_only, [ToggleFirstHeaderPanel, ToggleSecondHeaderPanel]);

    struct HeaderTestPanel<const INDEX: usize> {
        position: DockPosition,
        zoomed: bool,
        focus_handle: FocusHandle,
    }

    impl<const INDEX: usize> HeaderTestPanel<INDEX> {
        fn new(position: DockPosition, cx: &mut App) -> Self {
            Self {
                position,
                zoomed: false,
                focus_handle: cx.focus_handle(),
            }
        }
    }

    impl<const INDEX: usize> EventEmitter<PanelEvent> for HeaderTestPanel<INDEX> {}

    impl<const INDEX: usize> Focusable for HeaderTestPanel<INDEX> {
        fn focus_handle(&self, _cx: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }

    impl<const INDEX: usize> Render for HeaderTestPanel<INDEX> {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id(("header-test-panel", INDEX))
                .track_focus(&self.focus_handle(cx))
        }
    }

    impl<const INDEX: usize> Panel for HeaderTestPanel<INDEX> {
        fn persistent_name() -> &'static str {
            if INDEX == 0 {
                "FirstHeaderPanel"
            } else {
                "SecondHeaderPanel"
            }
        }

        fn panel_key() -> &'static str {
            Self::persistent_name()
        }

        fn position(&self, _window: &Window, _cx: &App) -> DockPosition {
            self.position
        }

        fn position_is_valid(&self, _position: DockPosition) -> bool {
            true
        }

        fn set_position(
            &mut self,
            position: DockPosition,
            _window: &mut Window,
            _cx: &mut Context<Self>,
        ) {
            self.position = position;
        }

        fn default_size(&self, _window: &Window, _cx: &App) -> Pixels {
            px(240.)
        }

        fn icon(&self, _window: &Window, _cx: &App) -> Option<ui::IconName> {
            Some(if INDEX == 0 {
                ui::IconName::Terminal
            } else {
                ui::IconName::MagnifyingGlass
            })
        }

        fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
            Some(if INDEX == 0 {
                "First Header Panel"
            } else {
                "Second Header Panel"
            })
        }

        fn toggle_action(&self) -> Box<dyn Action> {
            if INDEX == 0 {
                ToggleFirstHeaderPanel.boxed_clone()
            } else {
                ToggleSecondHeaderPanel.boxed_clone()
            }
        }

        fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
            self.zoomed
        }

        fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, _cx: &mut Context<Self>) {
            self.zoomed = zoomed;
        }

        fn activation_priority(&self) -> u32 {
            100 + INDEX as u32
        }
    }

    #[gpui::test]
    async fn test_dock_header_hides_status_bar_buttons(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let redraw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };

        let (bottom_dock, panel_buttons, first_panel) =
            workspace.update_in(cx, |workspace, window, cx| {
                let first_panel = cx.new(|cx| HeaderTestPanel::<0>::new(DockPosition::Bottom, cx));
                let second_panel =
                    cx.new(|cx| HeaderTestPanel::<1>::new(DockPosition::Bottom, cx));
                workspace.add_panel(first_panel.clone(), window, cx);
                workspace.add_panel(second_panel, window, cx);
                let bottom_dock = workspace.bottom_dock().clone();
                bottom_dock.update(cx, |dock, cx| {
                    dock.activate_panel(0, window, cx);
                    dock.set_open(true, window, cx);
                });
                let panel_buttons = cx.new(|cx| PanelButtons::new(bottom_dock.clone(), cx));
                (bottom_dock, panel_buttons, first_panel)
            });
        redraw(cx);

        let status_bar_icon_y = cx
            .debug_bounds("ICON-Terminal")
            .expect("panel button should render in status bar by default")
            .origin
            .y;

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.dock.get_or_insert_default().bottom_panel_buttons =
                    Some(DockPanelButtonPosition::DockHeader);
            });
        });
        redraw(cx);
        assert!(
            !panel_buttons.read_with(cx, |buttons, cx| buttons.is_visible(cx)),
            "status bar panel buttons should hide when the dock header is active"
        );
        let header_icon_y = cx
            .debug_bounds("ICON-Terminal")
            .expect("panel button should render in dock header")
            .origin
            .y;
        assert!(
            header_icon_y < status_bar_icon_y,
            "dock header button should render above the status bar"
        );

        // No fallback: closing the dock hides the buttons entirely instead of
        // moving them back to the status bar.
        bottom_dock.update_in(cx, |dock, window, cx| dock.set_open(false, window, cx));
        redraw(cx);
        assert!(
            !panel_buttons.read_with(cx, |buttons, cx| buttons.is_visible(cx)),
            "status bar panel buttons must not reappear when the dock is closed"
        );
        assert!(cx.debug_bounds("ICON-Terminal").is_none());

        // Re-open with active panel -> back in dock header.
        bottom_dock.update_in(cx, |dock, window, cx| {
            dock.activate_panel(0, window, cx);
            dock.set_open(true, window, cx);
        });
        redraw(cx);
        assert!(!panel_buttons.read_with(cx, |buttons, cx| buttons.is_visible(cx)));
        assert!(
            cx.debug_bounds("ICON-Terminal")
                .expect("panel button should return to dock header")
                .origin
                .y
                < status_bar_icon_y
        );

        // No fallback: an open dock with no active panel renders no header,
        // and the buttons stay out of the status bar.
        bottom_dock.update(cx, |dock, cx| {
            dock.active_panel_index = None;
            cx.notify();
        });
        redraw(cx);
        assert!(
            !panel_buttons.read_with(cx, |buttons, cx| buttons.is_visible(cx)),
            "status bar panel buttons must not appear when the dock has no active panel"
        );
        assert!(cx.debug_bounds("ICON-Terminal").is_none());

        // Restore active panel -> back in dock header.
        bottom_dock.update_in(cx, |dock, window, cx| dock.activate_panel(0, window, cx));
        redraw(cx);
        assert!(!panel_buttons.read_with(cx, |buttons, cx| buttons.is_visible(cx)));
        assert!(cx.debug_bounds("ICON-Terminal").is_some());

        // No fallback: while a zoom layer is open the buttons don't move to
        // the status bar either.
        first_panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
        redraw(cx);
        assert!(
            bottom_dock.read_with(cx, |dock, _| dock.zoom_layer_open),
            "dock should track open zoom layer"
        );
        assert!(
            !panel_buttons.read_with(cx, |buttons, cx| buttons.is_visible(cx)),
            "status bar panel buttons must not appear while a zoom layer is open"
        );

        // Exit zoom -> back in dock header.
        first_panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomOut));
        redraw(cx);
        assert!(!bottom_dock.read_with(cx, |dock, _| dock.zoom_layer_open));
        assert!(!panel_buttons.read_with(cx, |buttons, cx| buttons.is_visible(cx)));
        assert!(
            cx.debug_bounds("ICON-Terminal")
                .expect("panel button should return to dock header after exiting zoom")
                .origin
                .y
                < status_bar_icon_y
        );
    }

    #[gpui::test]
    async fn test_dock_header_arrow_key_focus(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut settings_store = SettingsStore::test(cx);
            settings_store.update_user_settings(cx, |settings| {
                settings.dock.get_or_insert_default().bottom_panel_buttons =
                    Some(DockPanelButtonPosition::DockHeader);
            });
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let redraw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };

        let bottom_dock = workspace.update_in(cx, |workspace, window, cx| {
            let first_panel = cx.new(|cx| HeaderTestPanel::<0>::new(DockPosition::Bottom, cx));
            let second_panel = cx.new(|cx| HeaderTestPanel::<1>::new(DockPosition::Bottom, cx));
            workspace.add_panel(first_panel, window, cx);
            workspace.add_panel(second_panel, window, cx);
            let bottom_dock = workspace.bottom_dock().clone();
            bottom_dock.update(cx, |dock, cx| {
                dock.activate_panel(0, window, cx);
                dock.set_open(true, window, cx);
            });
            bottom_dock
        });
        redraw(cx);

        assert!(cx.debug_bounds("ICON-Terminal").is_some());
        assert!(cx.debug_bounds("ICON-MagnifyingGlass").is_some());

        let header_focus_handle =
            bottom_dock.read_with(cx, |dock, _| dock.header_focus_handle.clone());
        let first_focus = workspace.update_in(cx, |_, window, cx| {
            window.focus(&header_focus_handle, cx);
            window.focus_next(cx);
            let focused = window
                .focused(cx)
                .expect("first dock header button should receive focus");
            assert_ne!(focused, header_focus_handle);
            assert!(
                header_focus_handle.contains(&focused, window),
                "focused button should reside within the dock header toolbar"
            );
            focused
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("right");
        cx.run_until_parked();
        let second_focus = workspace.update_in(cx, |_, window, cx| {
            let focused = window
                .focused(cx)
                .expect("second dock header button should receive focus");
            assert_ne!(focused, first_focus);
            assert!(
                header_focus_handle.contains(&focused, window),
                "right arrow should keep focus inside dock header"
            );
            focused
        });

        cx.simulate_keystrokes("right");
        cx.run_until_parked();
        workspace.update_in(cx, |_, window, cx| {
            assert_eq!(
                window.focused(cx),
                Some(second_focus),
                "right arrow should clamp at the last dock header button"
            );
        });

        cx.simulate_keystrokes("left");
        cx.run_until_parked();
        workspace.update_in(cx, |_, window, cx| {
            assert_eq!(
                window.focused(cx),
                Some(first_focus.clone()),
                "left arrow should move back to the first dock header button"
            );
        });

        cx.simulate_keystrokes("left");
        cx.run_until_parked();
        workspace.update_in(cx, |_, window, cx| {
            assert_eq!(
                window.focused(cx),
                Some(first_focus),
                "left arrow should clamp at the first dock header button"
            );
        });
    }
}

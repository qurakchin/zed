use std::sync::Arc;

use editor::actions::{Backtab, Tab};
use fs::Fs;
use gpui::{
    Action, App, AppContext as _, AsyncWindowContext, ClickEvent, Context, Entity, EventEmitter,
    FocusHandle, Focusable, IntoElement, KeyContext, ParentElement, Pixels, Render, Styled,
    Subscription, WeakEntity, Window, actions, div, px,
};
use menu::Confirm;
use ui::{CommonAnimationExt, IconButton, IconButtonShape, Toggleable, Tooltip, prelude::*};
use workspace::{
    Panel, Workspace,
    dock::{DockPosition, PanelEvent},
    item::Item as _,
    searchable::Direction,
};

use crate::{
    ReplaceAll, ReplaceNext, SearchOption, SearchOptions, SearchPanelSettings, SelectNextMatch,
    SelectPreviousMatch, ToggleCaseSensitive, ToggleIncludeIgnored, ToggleRegex, ToggleReplace,
    ToggleWholeWord,
    project_search::{
        ActiveSettings, ProjectSearch, ProjectSearchView, SearchSurfaceMode,
        ToggleAllSearchResults, ToggleFilters, ToggleFocus as ProjectSearchToggleFocus,
    },
    search_bar::{
        ActionButtonState, compact_input_base_styles, input_base_styles, render_compact_text_input,
        render_local_action_button_with_size, render_text_input,
    },
};
use settings::{DockSide, Settings, SettingsStore};
use theme_settings::ThemeSettings;

actions!(
    search_panel,
    [
        /// Toggles focus on the search panel.
        ToggleFocus,
        /// Opens the file containing the active match in the center pane.
        OpenSelectedMatch,
        /// Opens the current search in the center-pane editable search view.
        OpenInSearchEditor,
    ]
);

const SEARCH_PANEL_KEY: &str = "SearchPanel";

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<SearchPanel>(window, cx);
        });
    })
    .detach();
}

/// The left-dock search page. It owns an independent
/// [`ProjectSearchView`] instance so the search state machine, replacement
/// flow, history and result rendering are shared with the center-pane search
/// instead of duplicated here.
pub struct SearchPanel {
    search_view: Entity<ProjectSearchView>,
    fs: Arc<dyn Fs>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl SearchPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> anyhow::Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let project = workspace.project().clone();
            let fs = workspace.app_state().fs.clone();
            let workspace_handle = cx.entity().downgrade();
            // Mirror the center-pane search: restore the per-project options
            // persisted by any search view toggle, so both views stay in sync.
            let settings = cx
                .global::<ActiveSettings>()
                .0
                .get(&project.downgrade())
                .cloned();
            let search =
                cx.new(|cx| ProjectSearch::new(project.clone(), workspace_handle.clone(), cx));
            let search_view = cx.new(|cx| {
                ProjectSearchView::new(workspace_handle.clone(), search, window, cx, settings)
            });
            // The panel does not add the search view as a pane item, so wire the
            // results editor into the workspace explicitly. Without this, result
            // navigation has no workspace context.
            let initial_settings = *SearchPanelSettings::get_global(cx);
            search_view.update(cx, |view, cx| {
                view.added_to_workspace(workspace, window, cx);
                view.set_surface_mode(SearchSurfaceMode::SidePanelNavigator, window, cx);
                view.apply_panel_settings(&initial_settings, None, cx);
            });
            cx.new(|cx| SearchPanel::new(search_view, fs, initial_settings, cx))
        })
    }

    fn new(
        search_view: Entity<ProjectSearchView>,
        fs: Arc<dyn Fs>,
        initial_settings: SearchPanelSettings,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.observe(&search_view, |_, _, cx| cx.notify());
        let mut previous_settings = initial_settings;
        let mut previous_buffer_font_size = ThemeSettings::get_global(cx).buffer_font_size(cx);
        let settings_subscription = cx.observe_global::<SettingsStore>({
            let search_view = search_view.clone();
            move |_, cx| {
                let panel_settings = *SearchPanelSettings::get_global(cx);
                let buffer_font_size = ThemeSettings::get_global(cx).buffer_font_size(cx);
                let settings_changed = panel_settings != previous_settings;
                let font_size_changed = buffer_font_size != previous_buffer_font_size;
                let mut compact_results_changed = false;

                if settings_changed {
                    let old_settings = previous_settings;
                    compact_results_changed =
                        old_settings.compact_results != panel_settings.compact_results;
                    previous_settings = panel_settings;
                    search_view.update(cx, |view, cx| {
                        view.apply_panel_settings(&panel_settings, Some(&old_settings), cx);
                    });
                    if old_settings.compact_layout != panel_settings.compact_layout {
                        cx.notify();
                    }
                }
                if font_size_changed {
                    previous_buffer_font_size = buffer_font_size;
                    if panel_settings.compact_results && !compact_results_changed {
                        search_view.update(cx, |view, cx| {
                            view.update_compact_results_font_size(cx);
                        });
                    }
                }
            }
        });
        // Zooming changes the BufferFontSize global without touching the
        // settings store, so observe it explicitly to keep the compact
        // results font size in sync.
        let buffer_font_size_subscription = theme_settings::observe_buffer_font_size_adjustment(
            cx,
            {
                let search_view = search_view.clone();
                move |_, cx| {
                    if SearchPanelSettings::get_global(cx).compact_results {
                        search_view.update(cx, |view, cx| {
                            view.update_compact_results_font_size(cx);
                        });
                    }
                }
            },
        );
        Self {
            search_view,
            fs,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![
                subscription,
                settings_subscription,
                buffer_font_size_subscription,
            ],
        }
    }

    fn toggle_search_option(
        &mut self,
        option: SearchOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.search_view.update(cx, |view, cx| {
            view.panel_toggle_search_option(option, window, cx);
        });
    }

    fn toggle_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.toggle_filters_ui(&ToggleFilters, window, cx);
        });
    }

    fn toggle_replace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.toggle_replace(&ToggleReplace, window, cx);
        });
    }

    fn toggle_all_search_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.toggle_all_search_results(&ToggleAllSearchResults, window, cx);
        });
    }

    fn select_match(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.select_match(direction, window, cx);
        });
    }

    fn replace_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.replace_next(&ReplaceNext, window, cx);
        });
    }

    fn replace_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.replace_all(&ReplaceAll, window, cx);
        });
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.confirm_search(window, cx);
        });
    }

    fn toggle_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.panel_toggle_focus(window, cx);
        });
    }

    fn cycle_field(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.cycle_field(direction, window, cx);
        });
    }

    fn next_history_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.next_history_query(window, cx);
        });
    }

    fn previous_history_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.previous_history_query(window, cx);
        });
    }

    fn on_toggle_focus(
        &mut self,
        _: &ProjectSearchToggleFocus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_focus(window, cx);
    }

    fn on_tab(&mut self, _: &Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_field(Direction::Next, window, cx);
    }

    fn on_backtab(&mut self, _: &Backtab, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_field(Direction::Prev, window, cx);
    }

    fn on_toggle_filters(
        &mut self,
        _: &ToggleFilters,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_filters(window, cx);
    }

    fn on_toggle_all_search_results(
        &mut self,
        _: &ToggleAllSearchResults,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_all_search_results(window, cx);
    }

    fn on_toggle_replace(
        &mut self,
        _: &ToggleReplace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_replace(window, cx);
    }

    fn on_toggle_case_sensitive(
        &mut self,
        _: &ToggleCaseSensitive,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_search_option(SearchOptions::CASE_SENSITIVE, window, cx);
    }

    fn on_toggle_whole_word(
        &mut self,
        _: &ToggleWholeWord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_search_option(SearchOptions::WHOLE_WORD, window, cx);
    }

    fn on_toggle_regex(&mut self, _: &ToggleRegex, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_search_option(SearchOptions::REGEX, window, cx);
    }

    fn on_toggle_include_ignored(
        &mut self,
        _: &ToggleIncludeIgnored,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_search_option(SearchOptions::INCLUDE_IGNORED, window, cx);
    }

    fn on_confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm(window, cx);
    }

    fn on_replace_next(&mut self, _: &ReplaceNext, window: &mut Window, cx: &mut Context<Self>) {
        self.replace_next(window, cx);
    }

    fn on_replace_all(&mut self, _: &ReplaceAll, window: &mut Window, cx: &mut Context<Self>) {
        self.replace_all(window, cx);
    }

    fn on_select_next(&mut self, _: &SelectNextMatch, window: &mut Window, cx: &mut Context<Self>) {
        self.select_match(Direction::Next, window, cx);
    }

    fn on_select_prev(
        &mut self,
        _: &SelectPreviousMatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_match(Direction::Prev, window, cx);
    }

    fn on_next_history(
        &mut self,
        _: &crate::NextHistoryQuery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.next_history_query(window, cx);
    }

    fn on_previous_history(
        &mut self,
        _: &crate::PreviousHistoryQuery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.previous_history_query(window, cx);
    }

    fn open_selected_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.open_active_match(true, window, cx);
        });
    }

    fn open_in_search_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parts = self.search_view.read(cx).panel_parts(cx);
        let query = parts.query_editor.read(cx).text(cx);
        if query.is_empty() {
            return;
        }
        // The replacement text is not carried over: DeploySearch has no
        // replacement field, so the center view starts with an empty one.
        let mut action = workspace::DeploySearch::default();
        action.query = Some(query);
        action.replace_enabled = parts.replace_enabled;
        action.regex = Some(parts.search_options.contains(SearchOptions::REGEX));
        action.case_sensitive = Some(parts.search_options.contains(SearchOptions::CASE_SENSITIVE));
        action.whole_word = Some(parts.search_options.contains(SearchOptions::WHOLE_WORD));
        action.include_ignored =
            Some(parts.search_options.contains(SearchOptions::INCLUDE_IGNORED));
        if parts.filters_enabled {
            action.included_files = Some(parts.included_files_editor.read(cx).text(cx));
            action.excluded_files = Some(parts.excluded_files_editor.read(cx).text(cx));
        }
        let Some(workspace) = self.search_view.read(cx).workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            ProjectSearchView::deploy_search(workspace, &action, window, cx);
        });
    }

    fn on_open_selected_match(
        &mut self,
        _: &OpenSelectedMatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_selected_match(window, cx);
    }

    fn on_open_in_search_editor(
        &mut self,
        _: &OpenInSearchEditor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_in_search_editor(window, cx);
    }

    fn render_panel_input(
        editor: &Entity<editor::Editor>,
        border_color: gpui::Hsla,
        color_override: Option<Color>,
        compact_layout: bool,
        pad_vertical: bool,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let content = div()
            .flex_1()
            .min_w_0()
            .when(pad_vertical, |this| this.py_1())
            .child(if compact_layout {
                render_compact_text_input(editor, color_override, cx).into_any_element()
            } else {
                render_text_input(editor, color_override, cx).into_any_element()
            });
        if compact_layout {
            compact_input_base_styles(border_color, |div| div.w_full()).child(content)
        } else {
            input_base_styles(border_color, |div| div.w_full()).child(content)
        }
    }

    fn render_option_button(
        id: &'static str,
        option: SearchOption,
        active: SearchOptions,
        focus_handle: FocusHandle,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let action = option.to_toggle_action();
        let label = option.label();
        IconButton::new(id, option.icon())
            .shape(IconButtonShape::Square)
            .when(compact, |this| this.icon_size(IconSize::Small))
            .toggle_state(active.contains(option.as_options()))
            .tooltip(move |_window, cx| Tooltip::for_action_in(label, action, &focus_handle, cx))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.toggle_search_option(option.as_options(), window, cx);
            }))
    }
}

impl Focusable for SearchPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for SearchPanel {}

impl Panel for SearchPanel {
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        let parts = self.search_view.read(cx).panel_parts(cx);
        parts.query_editor.focus_handle(cx)
    }

    fn persistent_name() -> &'static str {
        "Search Panel"
    }

    fn panel_key() -> &'static str {
        SEARCH_PANEL_KEY
    }

    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        match SearchPanelSettings::get_global(cx).dock {
            DockSide::Left => DockPosition::Left,
            DockSide::Right => DockPosition::Right,
        }
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        if !self.position_is_valid(position) {
            return;
        }
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            let dock = match position {
                DockPosition::Left | DockPosition::Bottom => DockSide::Left,
                DockPosition::Right => DockSide::Right,
            };
            settings.search_panel.get_or_insert_default().dock = Some(dock);
        });
    }

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(300.)
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        SearchPanelSettings::get_global(cx)
            .button
            .then_some(IconName::MagnifyingGlass)
    }

    fn icon_tooltip(&self, _window: &Window, _: &App) -> Option<&'static str> {
        Some("Open Search")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn starts_open(&self, _window: &Window, _: &App) -> bool {
        false
    }

    fn activation_priority(&self) -> u32 {
        4
    }

    fn hide_button_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.search_panel.get_or_insert_default().button = Some(false);
        }))
    }
}

impl Render for SearchPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let parts = self.search_view.read(cx).panel_parts(cx);
        let query_focus = parts.query_editor.focus_handle(cx);
        let replacement_focus = parts.replacement_editor.focus_handle(cx);
        let in_replace = parts.replace_enabled && replacement_focus.is_focused(window);
        let in_search_editor = !in_replace
            && [
                &parts.query_editor,
                &parts.included_files_editor,
                &parts.excluded_files_editor,
            ]
            .into_iter()
            .any(|editor| editor.focus_handle(cx).is_focused(window));

        let in_results = parts.results_editor.focus_handle(cx).is_focused(window);

        let mut key_context = KeyContext::default();
        key_context.add(SEARCH_PANEL_KEY);
        if in_replace {
            key_context.add("in_replace");
        }
        if in_search_editor {
            key_context.add("in_search_editor");
        }
        if in_results {
            key_context.add("in_results");
        }

        let compact_layout = SearchPanelSettings::get_global(cx).compact_layout;
        let border_color = cx.theme().colors().border;
        let error_color = Color::Error.color(cx);
        let query_border = if parts.query_error.is_some() {
            error_color
        } else {
            border_color
        };
        let filter_border = if parts.filter_error.is_some() {
            error_color
        } else {
            border_color
        };
        let color_override = parts.no_results_error.then_some(Color::Error);

        let query_row = Self::render_panel_input(
            &parts.query_editor,
            query_border,
            color_override,
            compact_layout,
            true,
            cx,
        );

        let query_error_line = parts.query_error.clone().map(|error| {
            Label::new(error)
                .size(LabelSize::Small)
                .color(Color::Error)
                .ml_1()
        });

        let replace_line = parts.replace_enabled.then(|| {
            Self::render_panel_input(
                &parts.replacement_editor,
                border_color,
                None,
                compact_layout,
                true,
                cx,
            )
        });

        let filter_line = parts.filters_enabled.then(|| {
            let included_row = Self::render_panel_input(
                &parts.included_files_editor,
                filter_border,
                None,
                compact_layout,
                false,
                cx,
            );
            let excluded_row = Self::render_panel_input(
                &parts.excluded_files_editor,
                filter_border,
                None,
                compact_layout,
                false,
                cx,
            );
            v_flex()
                .gap_1()
                .w_full()
                .child(included_row)
                .child(excluded_row)
        });

        let filter_error_line = parts.filter_error.clone().map(|error| {
            Label::new(error)
                .size(LabelSize::Small)
                .color(Color::Error)
                .ml_1()
        });

        let match_text = parts
            .active_match_index
            .and_then(|index| {
                let index = index + 1;
                if parts.match_count > 0 {
                    debug_assert!(parts.match_count >= index);
                    if parts.limit_reached {
                        Some(format!("{index}/{}+", parts.match_count))
                    } else {
                        Some(format!("{index}/{}", parts.match_count))
                    }
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "0/0".to_string());

        let (expand_icon, expand_tooltip) = if parts.is_collapsed {
            (IconName::ChevronUpDown, "Expand All Search Results")
        } else {
            (IconName::ChevronDownUp, "Collapse All Search Results")
        };

        let mut controls = h_flex()
            .w_full()
            .flex_wrap()
            .items_center()
            .gap_0p5()
            .child(Self::render_option_button(
                "search-panel-case-sensitive",
                SearchOption::CaseSensitive,
                parts.search_options,
                query_focus.clone(),
                compact_layout,
                cx,
            ))
            .child(Self::render_option_button(
                "search-panel-whole-word",
                SearchOption::WholeWord,
                parts.search_options,
                query_focus.clone(),
                compact_layout,
                cx,
            ))
            .child(Self::render_option_button(
                "search-panel-regex",
                SearchOption::Regex,
                parts.search_options,
                query_focus.clone(),
                compact_layout,
                cx,
            ))
            .child({
                let focus = query_focus.clone();
                IconButton::new("search-panel-toggle-filters", IconName::Filter)
                    .shape(IconButtonShape::Square)
                    .when(compact_layout, |this| this.icon_size(IconSize::Small))
                    .toggle_state(parts.filters_enabled)
                    .tooltip(move |_window, cx| {
                        Tooltip::for_action_in("Toggle Filters", &ToggleFilters, &focus, cx)
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.toggle_filters(window, cx);
                    }))
            })
            .child(render_local_action_button_with_size(
                "search-panel-toggle-replace",
                IconName::Replace,
                parts.replace_enabled.then_some(ActionButtonState::Toggled),
                "Toggle Replace",
                &ToggleReplace,
                query_focus.clone(),
                compact_layout,
                cx,
                Self::on_toggle_replace,
            ))
            .child(render_local_action_button_with_size(
                "search-panel-expand-all",
                expand_icon,
                None,
                expand_tooltip,
                &ToggleAllSearchResults,
                query_focus.clone(),
                compact_layout,
                cx,
                Self::on_toggle_all_search_results,
            ))
            .child(
                IconButton::new("search-panel-open-in-search-editor", IconName::Maximize)
                    .shape(IconButtonShape::Square)
                    .when(compact_layout, |this| this.icon_size(IconSize::Small))
                    .tooltip(Tooltip::text("Open in Search Editor"))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.open_in_search_editor(window, cx);
                    })),
            )
            .when(parts.filters_enabled, |this| {
                this.child(
                    IconButton::new("search-panel-opened-only", IconName::FolderSearch)
                        .shape(IconButtonShape::Square)
                        .when(compact_layout, |this| this.icon_size(IconSize::Small))
                        .toggle_state(parts.included_opened_only)
                        .tooltip(Tooltip::text("Only Search Open Files"))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.search_view.update(cx, |view, cx| {
                                view.panel_toggle_opened_only(window, cx);
                            });
                        })),
                )
                .child(Self::render_option_button(
                    "search-panel-include-ignored",
                    SearchOption::IncludeIgnored,
                    parts.search_options,
                    query_focus.clone(),
                    compact_layout,
                    cx,
                ))
            });

        let nav_disabled = parts
            .active_match_index
            .is_none()
            .then_some(ActionButtonState::Disabled);
        let nav = h_flex()
            .items_center()
            .gap_0p5()
            .child(render_local_action_button_with_size(
                "search-panel-prev",
                IconName::ChevronLeft,
                nav_disabled,
                "Select Previous Match",
                &SelectPreviousMatch,
                query_focus.clone(),
                compact_layout,
                cx,
                Self::on_select_prev,
            ))
            .child(render_local_action_button_with_size(
                "search-panel-next",
                IconName::ChevronRight,
                nav_disabled,
                "Select Next Match",
                &SelectNextMatch,
                query_focus.clone(),
                compact_layout,
                cx,
                Self::on_select_next,
            ))
            .child(
                h_flex()
                    .id("search-panel-matches")
                    .gap_1()
                    .min_w(px(40.))
                    .child(
                        Label::new(match_text)
                            .size(LabelSize::Small)
                            .when(parts.active_match_index.is_some(), |this| {
                                this.color(Color::Disabled)
                            }),
                    )
                    .when(parts.is_search_underway, |this| {
                        this.child(
                            Icon::new(IconName::ArrowCircle)
                                .color(Color::Accent)
                                .size(IconSize::Small)
                                .with_rotate_animation(2)
                                .into_any_element(),
                        )
                    })
                    .when(parts.limit_reached, |this| {
                        this.tooltip(Tooltip::text(
                            "Search Limits Reached\nTry narrowing your search",
                        ))
                    }),
            )
            .when(parts.replace_enabled, |this| {
                this.child(render_local_action_button_with_size(
                    "search-panel-replace-next",
                    IconName::ReplaceNext,
                    parts
                        .is_search_underway
                        .then_some(ActionButtonState::Disabled),
                    "Replace Next Match",
                    &ReplaceNext,
                    replacement_focus.clone(),
                    compact_layout,
                    cx,
                    Self::on_replace_next,
                ))
                .child(render_local_action_button_with_size(
                    "search-panel-replace-all",
                    IconName::ReplaceAll,
                    None,
                    "Replace All Matches",
                    &ReplaceAll,
                    replacement_focus.clone(),
                    compact_layout,
                    cx,
                    Self::on_replace_all,
                ))
            });
        controls = controls.child(nav);
        let control_bar = controls;

        v_flex()
            .id("search-panel")
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .key_context(key_context)
            .capture_action(cx.listener(Self::on_tab))
            .capture_action(cx.listener(Self::on_backtab))
            .on_action(cx.listener(Self::on_toggle_focus))
            .on_action(cx.listener(Self::on_toggle_filters))
            .on_action(cx.listener(Self::on_toggle_all_search_results))
            .on_action(cx.listener(Self::on_toggle_replace))
            .on_action(cx.listener(Self::on_toggle_case_sensitive))
            .on_action(cx.listener(Self::on_toggle_whole_word))
            .on_action(cx.listener(Self::on_toggle_regex))
            .when(parts.filters_enabled, |this| {
                this.on_action(cx.listener(Self::on_toggle_include_ignored))
            })
            .on_action(cx.listener(Self::on_confirm))
            .on_action(cx.listener(Self::on_replace_next))
            .on_action(cx.listener(Self::on_replace_all))
            .on_action(cx.listener(Self::on_select_next))
            .on_action(cx.listener(Self::on_select_prev))
            .on_action(cx.listener(Self::on_open_selected_match))
            .on_action(cx.listener(Self::on_open_in_search_editor))
            .on_action(cx.listener(Self::on_next_history))
            .on_action(cx.listener(Self::on_previous_history))
            .child(
                v_flex()
                    .flex_none()
                    .gap_1()
                    .p_1p5()
                    .w_full()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .when(compact_layout, |this| this.gap_0p5().p_1())
                    .child(query_row)
                    .children(query_error_line)
                    .children(replace_line)
                    .children(filter_line)
                    .children(filter_error_line)
                    .child(control_bar),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(self.search_view.clone()),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use editor::SoftWrap;
    use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext};
    use multi_buffer::MultiBufferOffset;
    use project::{FakeFs, Project, ProjectPath};
    use serde_json::json;
    use settings::SettingsStore;
    use util::{path, rel_path::rel_path};
    use workspace::{MultiWorkspace, NewSearch};

    use super::*;
    use crate::project_search::{ProjectSearchBar, ProjectSearchViewParts};

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);

            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .editor
                        .search
                        .get_or_insert_default()
                        .search_on_type = Some(false);
                });
            });
        });
    }

    async fn init_search_panel(
        files: serde_json::Value,
        cx: &mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        Entity<SearchPanel>,
        Entity<Project>,
        VisualTestContext,
    ) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/dir"), files).await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        let workspace_weak = workspace.downgrade();
        let panel = window
            .update(cx, |_, window, cx| {
                cx.spawn_in(window, async move |_this, cx| {
                    SearchPanel::load(workspace_weak, cx.clone()).await
                })
            })
            .unwrap()
            .await
            .expect("failed to load search panel");

        window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.add_panel(panel.clone(), window, cx);
                    let search_bar = cx.new(|_| ProjectSearchBar::new());
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.toolbar().update(cx, |toolbar, cx| {
                            toolbar.add_item(search_bar, window, cx);
                        });
                    });
                });
            })
            .unwrap();

        let cx = VisualTestContext::from_window(window.into(), cx);
        (workspace, panel, project, cx)
    }

    fn finish_search(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.executor().advance_clock(
            editor::SELECTION_HIGHLIGHT_DEBOUNCE_TIMEOUT + Duration::from_millis(100),
        );
        cx.run_until_parked();
    }

    fn panel_parts(
        panel: &Entity<SearchPanel>,
        cx: &mut VisualTestContext,
    ) -> ProjectSearchViewParts {
        panel.read_with(cx, |panel, cx| panel.search_view.read(cx).panel_parts(cx))
    }

    #[test]
    fn test_panel_identity_and_priority() {
        assert_eq!(<SearchPanel as Panel>::persistent_name(), "Search Panel");
        assert_eq!(<SearchPanel as Panel>::panel_key(), SEARCH_PANEL_KEY);
        assert_eq!(SEARCH_PANEL_KEY, "SearchPanel");
        let action = ToggleFocus;
        assert_eq!(action.name(), "search_panel::ToggleFocus");
    }

    #[cfg(target_os = "macos")]
    const PANEL_TOGGLE_KEY: &str = "cmd-shift-f";
    #[cfg(not(target_os = "macos"))]
    const PANEL_TOGGLE_KEY: &str = "ctrl-shift-f";

    #[cfg(target_os = "macos")]
    const PANEL_REGEX_KEY: &str = "alt-cmd-g";
    #[cfg(target_os = "windows")]
    const PANEL_REGEX_KEY: &str = "alt-r";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    const PANEL_REGEX_KEY: &str = "alt-ctrl-g";

    #[cfg(target_os = "macos")]
    const PANEL_REPLACE_ALL_KEY: &str = "cmd-enter";
    #[cfg(not(target_os = "macos"))]
    const PANEL_REPLACE_ALL_KEY: &str = "ctrl-alt-enter";

    #[gpui::test]
    async fn test_default_keymaps_bind_search_panel_actions(cx: &mut TestAppContext) {
        init_test(cx);
        for (platform, keymap) in [
            (
                "macos",
                include_str!("../../../assets/keymaps/default-macos.json"),
            ),
            (
                "linux",
                include_str!("../../../assets/keymaps/default-linux.json"),
            ),
            (
                "windows",
                include_str!("../../../assets/keymaps/default-windows.json"),
            ),
        ] {
            let sections: Vec<serde_json::Value> = settings::parse_json_with_comments(keymap)
                .expect("default keymap should be valid JSONC");
            let panel_sections = sections
                .iter()
                .filter(|section| {
                    section["context"]
                        .as_str()
                        .is_some_and(|context| context.contains("SearchPanel"))
                })
                .collect::<Vec<_>>();
            assert_eq!(
                panel_sections.len(),
                5,
                "{platform}: expected SearchPanel, SearchPanel > Editor, in_results, in_search_editor and in_replace blocks"
            );

            let workspace_section = sections
                .iter()
                .find(|section| section["context"] == "Workspace")
                .unwrap_or_else(|| panic!("{platform}: missing Workspace keymap section"));
            let global_toggle_key = if platform == "macos" {
                "cmd-k f"
            } else {
                "ctrl-k f"
            };
            assert_eq!(
                workspace_section["bindings"][global_toggle_key], "search_panel::ToggleFocus",
                "{platform}: Workspace should bind global search_panel::ToggleFocus"
            );

            let base = panel_sections
                .iter()
                .find(|section| section["context"] == "SearchPanel")
                .unwrap();
            let focus_key = if platform == "macos" {
                "cmd-shift-f"
            } else {
                "ctrl-shift-f"
            };
            assert_eq!(
                base["bindings"][focus_key], "search_panel::ToggleFocus",
                "{platform}: panel toggle shortcut"
            );
            assert_eq!(
                base["bindings"]["escape"], "project_search::ToggleFocus",
                "{platform}: escape should toggle focus"
            );
            // Keystroke modifiers are order-insensitive, so `ctrl-alt-g` and
            // `alt-ctrl-g` collide even though their raw strings differ.
            let normalize_key = |key: &str| {
                let mut parts = key.split('-').collect::<Vec<_>>();
                let key_name = parts.pop().unwrap_or_default();
                parts.sort_unstable();
                parts.push(key_name);
                parts.join("-")
            };
            let mut normalized_keys = std::collections::HashSet::new();
            for key in base["bindings"].as_object().unwrap().keys() {
                assert!(
                    normalized_keys.insert(normalize_key(key)),
                    "{platform}: duplicate SearchPanel binding for {key}"
                );
            }
            assert!(
                base["bindings"]
                    .as_object()
                    .unwrap()
                    .values()
                    .any(|action| action.as_str() == Some("project_search::ToggleFilters")),
                "{platform}: SearchPanel should bind ToggleFilters"
            );
            match platform {
                "macos" => {
                    assert_eq!(base["bindings"]["cmd-g"], "search::SelectNextMatch");
                    assert_eq!(
                        base["bindings"]["cmd-shift-g"],
                        "search::SelectPreviousMatch"
                    );
                    assert_eq!(base["bindings"]["alt-cmd-c"], "search::ToggleCaseSensitive");
                    assert_eq!(base["bindings"]["alt-cmd-w"], "search::ToggleWholeWord");
                }
                "linux" => {
                    assert_eq!(base["bindings"]["f3"], "search::SelectNextMatch");
                    assert_eq!(base["bindings"]["shift-f3"], "search::SelectPreviousMatch");
                    assert_eq!(base["bindings"]["alt-c"], "search::ToggleCaseSensitive");
                    assert_eq!(base["bindings"]["alt-w"], "search::ToggleWholeWord");
                    assert_eq!(base["bindings"]["alt-r"], "search::ToggleRegex");
                    assert_eq!(base["bindings"]["alt-ctrl-g"], "search::ToggleRegex");
                }
                "windows" => {
                    assert_eq!(base["bindings"]["f3"], "search::SelectNextMatch");
                    assert_eq!(base["bindings"]["shift-f3"], "search::SelectPreviousMatch");
                    assert_eq!(base["bindings"]["alt-c"], "search::ToggleCaseSensitive");
                    assert_eq!(base["bindings"]["alt-w"], "search::ToggleWholeWord");
                    assert_eq!(base["bindings"]["alt-r"], "search::ToggleRegex");
                }
                _ => unreachable!(),
            }

            let generic_editor = panel_sections
                .iter()
                .find(|section| section["context"] == "SearchPanel > Editor")
                .unwrap();
            assert_eq!(
                generic_editor["bindings"]["escape"], "project_search::ToggleFocus",
                "{platform}: escape should toggle focus from any SearchPanel editor"
            );

            let results_section = panel_sections
                .iter()
                .find(|section| section["context"] == "SearchPanel && in_results > Editor")
                .unwrap();
            assert_eq!(
                results_section["bindings"]["enter"], "search_panel::OpenSelectedMatch",
                "{platform}: enter in the results should open the active match"
            );

            let search_editor = panel_sections
                .iter()
                .find(|section| section["context"] == "SearchPanel && in_search_editor > Editor")
                .unwrap();
            assert!(
                search_editor["bindings"].get("escape").is_none(),
                "{platform}: in_search_editor inherits escape from SearchPanel > Editor"
            );
            assert_eq!(
                search_editor["bindings"]["enter"], "menu::Confirm",
                "{platform}: enter in search inputs should confirm"
            );
            assert_eq!(
                search_editor["bindings"]["up"],
                "search::PreviousHistoryQuery"
            );
            assert_eq!(
                search_editor["bindings"]["down"],
                "search::NextHistoryQuery"
            );

            let replace_editor = panel_sections
                .iter()
                .find(|section| section["context"] == "SearchPanel && in_replace > Editor")
                .unwrap();
            assert_eq!(
                replace_editor["bindings"]["enter"], "search::ReplaceNext",
                "{platform}: enter in replace input should replace next"
            );
            assert!(
                replace_editor["bindings"].get("escape").is_none(),
                "{platform}: in_replace inherits escape from SearchPanel > Editor"
            );

            // Every action referenced by the SearchPanel blocks must resolve to
            // a registered action, so typos in action names fail the build.
            let action_names = panel_sections
                .iter()
                .flat_map(|section| section["bindings"].as_object().unwrap().values())
                .map(|action| match action {
                    serde_json::Value::String(name) => name.clone(),
                    serde_json::Value::Array(parts) => parts[0].as_str().unwrap().to_string(),
                    _ => panic!("unexpected SearchPanel binding value: {action}"),
                })
                .collect::<Vec<_>>();
            assert!(
                !action_names
                    .iter()
                    .any(|name| name == "project_search::OpenTextFinder"),
                "{platform}: OpenTextFinder must not be bound in SearchPanel because opening a \
                 text finder from the dock would mount the panel's view as a center pane item"
            );
            cx.update(|cx| {
                for action_name in action_names {
                    assert!(
                        cx.build_action(&action_name, None).is_ok(),
                        "{platform}: SearchPanel keymap references unregistered action {action_name}"
                    );
                }
            });
        }
    }

    #[gpui::test]
    async fn test_panel_load_metadata_workspace_wiring_and_focus(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\none\nONEROUS\n"}), cx).await;
        let cx = &mut cx;
        let workspace_id = workspace.entity_id();

        workspace.update_in(cx, |workspace, window, cx| {
            let panel_ref = panel.read(cx);
            assert_eq!(panel_ref.position(window, cx), DockPosition::Left);
            assert!(panel_ref.position_is_valid(DockPosition::Left));
            assert!(panel_ref.position_is_valid(DockPosition::Right));
            assert!(!panel_ref.position_is_valid(DockPosition::Bottom));
            assert_eq!(panel_ref.default_size(window, cx), px(300.));
            assert_eq!(panel_ref.icon(window, cx), Some(IconName::MagnifyingGlass));
            assert_eq!(panel_ref.icon_tooltip(window, cx), Some("Open Search"));
            assert!(!panel_ref.starts_open(window, cx));
            assert_eq!(panel_ref.activation_priority(), 4);
            assert_eq!(
                panel_ref.toggle_action().name(),
                "search_panel::ToggleFocus"
            );

            let parts = panel_ref.search_view.read(cx).panel_parts(cx);
            let query_focus = parts.query_editor.focus_handle(cx);
            assert_eq!(panel_ref.activation_focus_handle(cx), query_focus);

            let view = panel_ref.search_view.read(cx);
            assert_eq!(
                view.results_editor()
                    .read(cx)
                    .workspace()
                    .map(|w| w.entity_id()),
                Some(workspace_id),
                "panel search results editor must be wired into the workspace"
            );
            assert_eq!(
                view.workspace.upgrade().map(|w| w.entity_id()),
                Some(workspace_id)
            );
            let _ = workspace;
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.toggle_panel_focus::<SearchPanel>(window, cx));
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            let query_focus = panel
                .read(cx)
                .search_view
                .read(cx)
                .panel_parts(cx)
                .query_editor
                .read(cx)
                .focus_handle(cx);
            assert!(
                query_focus.is_focused(window),
                "opening the panel should focus the query editor"
            );
            assert!(panel.read(cx).focus_handle(cx).contains_focused(window, cx));
            assert!(workspace.left_dock().read(cx).is_open());
        });
    }

    #[gpui::test]
    async fn test_panel_search_options_and_history(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\none\nONEROUS\n"}), cx).await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);

        let parts = panel_parts(&panel, cx);
        assert_eq!(parts.match_count, 3);
        assert!(parts.active_match_index.is_some());
        assert_eq!(
            parts
                .query_editor
                .read_with(cx, |editor, cx| editor.text(cx)),
            "ONE"
        );

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_search_option(SearchOptions::CASE_SENSITIVE, window, cx);
        });
        finish_search(cx);
        let parts = panel_parts(&panel, cx);
        assert!(parts.search_options.contains(SearchOptions::CASE_SENSITIVE));
        assert_eq!(
            parts.match_count, 2,
            "case sensitive should only match exact ONE"
        );

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_search_option(SearchOptions::WHOLE_WORD, window, cx);
            panel.toggle_search_option(SearchOptions::REGEX, window, cx);
            panel.toggle_search_option(SearchOptions::INCLUDE_IGNORED, window, cx);
        });
        finish_search(cx);
        let parts = panel_parts(&panel, cx);
        assert!(parts.search_options.contains(SearchOptions::WHOLE_WORD));
        assert!(parts.search_options.contains(SearchOptions::REGEX));
        assert!(
            parts
                .search_options
                .contains(SearchOptions::INCLUDE_IGNORED)
        );
        assert_eq!(
            parts.match_count, 1,
            "case sensitive whole word ONE matches only the exact token"
        );

        // Filters and replace visibility are panel-level state.
        assert!(!parts.filters_enabled);
        assert!(!parts.replace_enabled);
        panel.update_in(cx, |panel, window, cx| panel.toggle_filters(window, cx));
        panel.update_in(cx, |panel, window, cx| panel.toggle_replace(window, cx));
        cx.run_until_parked();
        let parts = panel_parts(&panel, cx);
        assert!(parts.filters_enabled);
        assert!(parts.replace_enabled);

        // History: clear query, focus query editor, then step back to the last search.
        let query_focus = parts
            .query_editor
            .read_with(cx, |editor, cx| editor.focus_handle(cx));
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("", window, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<SearchPanel>(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        workspace.update_in(cx, |_workspace, window, _cx| {
            assert!(
                query_focus.is_focused(window),
                "query editor should be focused before stepping through history"
            );
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.previous_history_query(window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            parts
                .query_editor
                .read_with(cx, |editor, cx| editor.text(cx)),
            "ONE"
        );
    }

    #[gpui::test]
    async fn test_panel_replace_all(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\none\nONEROUS\n"}), cx).await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        assert_eq!(panel_parts(&panel, cx).match_count, 3);

        panel.update_in(cx, |panel, window, cx| panel.toggle_replace(window, cx));
        cx.run_until_parked();
        let parts = panel_parts(&panel, cx);
        assert!(parts.replace_enabled);
        parts
            .replacement_editor
            .update_in(cx, |editor, window, cx| editor.set_text("TWO", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.replace_all(window, cx));
        cx.run_until_parked();

        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("a.txt")), cx)
            })
            .await
            .unwrap();
        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.text()),
            "TWO\nTWO\nTWOROUS\n"
        );
        let _ = workspace;
    }

    #[gpui::test]
    async fn test_panel_keymap_contexts_and_toggle_focus(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(bindings);
        });
        let (workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\none\nONEROUS\n"}), cx).await;
        let cx = &mut cx;

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<SearchPanel>(window, cx);
        });
        cx.run_until_parked();

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        cx.run_until_parked();

        // SearchPanel key context toggles the regex option.
        cx.simulate_keystrokes(PANEL_REGEX_KEY);
        cx.run_until_parked();
        assert!(
            panel_parts(&panel, cx)
                .search_options
                .contains(SearchOptions::REGEX),
            "{PANEL_REGEX_KEY} in the SearchPanel context should toggle regex"
        );

        // SearchPanel && in_search_editor > Editor context runs the search on enter.
        cx.simulate_keystrokes("enter");
        finish_search(cx);
        assert_eq!(panel_parts(&panel, cx).match_count, 3);

        // Tab/Backtab cycle through the visible fields, including the replacement
        // and filters inputs once they are enabled.
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_replace(window, cx);
            panel.toggle_filters(window, cx);
        });
        cx.run_until_parked();
        let parts = panel_parts(&panel, cx);
        let query_focus = parts
            .query_editor
            .read_with(cx, |editor, cx| editor.focus_handle(cx));
        let replacement_focus = parts
            .replacement_editor
            .read_with(cx, |editor, cx| editor.focus_handle(cx));
        let include_focus = parts
            .included_files_editor
            .read_with(cx, |editor, cx| editor.focus_handle(cx));
        let exclude_focus = parts
            .excluded_files_editor
            .read_with(cx, |editor, cx| editor.focus_handle(cx));
        workspace.update_in(cx, |_workspace, window, cx| {
            window.focus(&query_focus, cx);
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        workspace.update_in(cx, |_workspace, window, _cx| {
            assert!(
                replacement_focus.is_focused(window),
                "tab moves to replacement"
            );
        });
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        workspace.update_in(cx, |_workspace, window, _cx| {
            assert!(
                include_focus.is_focused(window),
                "tab moves to include filter"
            );
        });
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        workspace.update_in(cx, |_workspace, window, _cx| {
            assert!(
                exclude_focus.is_focused(window),
                "tab moves to exclude filter"
            );
        });
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        workspace.update_in(cx, |_workspace, window, _cx| {
            assert!(
                query_focus.is_focused(window),
                "tab wraps back to the query"
            );
        });
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        workspace.update_in(cx, |_workspace, window, _cx| {
            assert!(
                exclude_focus.is_focused(window),
                "shift-tab wraps to exclude"
            );
        });
        workspace.update_in(cx, |_workspace, window, cx| {
            window.focus(&query_focus, cx);
        });
        cx.run_until_parked();

        // Escape moves from the query to the results, and from the results back
        // to the query.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        workspace.update_in(cx, |_workspace, window, cx| {
            let results_focus = panel
                .read(cx)
                .search_view
                .read(cx)
                .results_editor()
                .read(cx)
                .focus_handle(cx);
            assert!(
                results_focus.is_focused(window),
                "escape should move focus into the results editor"
            );
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        workspace.update_in(cx, |_workspace, window, _cx| {
            assert!(
                query_focus.is_focused(window),
                "escape in the results should focus the query editor"
            );
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        workspace.update_in(cx, |_workspace, window, cx| {
            let results_focus = panel
                .read(cx)
                .search_view
                .read(cx)
                .results_editor()
                .read(cx)
                .focus_handle(cx);
            assert!(results_focus.is_focused(window));
        });

        // Expand results before pressing Tab so the keystroke reaches the
        // results editor itself instead of a folded fallback cursor position.
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_all_search_results(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(folded_buffer_count(&panel, cx), 0);

        // Tab while focus is in the read-only results editor should propagate
        // past cycle_field, but must not modify the source: editor::Tab is a
        // no-op on a read-only editor.
        let initial_results_text = panel.read_with(cx, |panel, cx| {
            panel.search_view.read(cx).results_editor().read(cx).text(cx)
        });
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        workspace.update_in(cx, |_workspace, window, cx| {
            let results_editor = panel
                .read(cx)
                .search_view
                .read(cx)
                .results_editor()
                .clone();
            let results_focus = results_editor.read(cx).focus_handle(cx);
            assert!(
                results_focus.is_focused(window),
                "tab in the results editor should keep focus in the results editor"
            );
            assert_eq!(
                results_editor.read(cx).text(cx),
                initial_results_text,
                "tab in the read-only results editor must not edit the source"
            );
        });

        // The panel toggle shortcut while the panel is focused toggles focus
        // back to the center, without deploying a new center search.
        cx.simulate_keystrokes(PANEL_TOGGLE_KEY);
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                !panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "{PANEL_TOGGLE_KEY} should move focus out of the panel"
            );
            assert!(
                workspace
                    .active_pane()
                    .read(cx)
                    .focus_handle(cx)
                    .contains_focused(window, cx),
                "focus should return to the center pane"
            );
            assert!(
                workspace
                    .active_item(cx)
                    .and_then(|item| item.downcast::<ProjectSearchView>())
                    .is_none(),
                "{PANEL_TOGGLE_KEY} should toggle the panel, not deploy center search"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_center_bar_not_stolen_by_panel_binding(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(bindings);
        });
        let (workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        workspace.update_in(cx, |_workspace, window, cx| {
            window.dispatch_action(NewSearch::default().boxed_clone(), cx);
        });
        cx.run_until_parked();

        let center_view = workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .active_item(cx)
                    .and_then(|item| item.downcast::<ProjectSearchView>())
            })
            .expect("center search view should be active");
        let center_view_id = center_view.entity_id();
        let center_query_focus = center_view.read_with(cx, |view, cx| {
            view.panel_parts(cx)
                .query_editor
                .read_with(cx, |editor, cx| editor.focus_handle(cx))
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        workspace.update_in(cx, |_workspace, window, cx| {
            window.focus(&center_query_focus, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|window, _| {
            assert!(
                center_query_focus.is_focused(window),
                "center query editor should start focused"
            );
        });

        cx.simulate_keystrokes(PANEL_TOGGLE_KEY);
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                !panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "{PANEL_TOGGLE_KEY} in the center search bar must not focus the search panel"
            );
            assert!(
                center_query_focus.is_focused(window),
                "focus should stay on the center search bar's query editor"
            );
            let active_id = workspace
                .active_item(cx)
                .expect("center search view should stay active")
                .item_id();
            assert_eq!(
                active_id, center_view_id,
                "{PANEL_TOGGLE_KEY} in the center search bar must keep the same center search view"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_escape_works_with_center_search_deployed(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(bindings);
        });
        let (workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        workspace.update_in(cx, |_workspace, window, cx| {
            window.dispatch_action(NewSearch::default().boxed_clone(), cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<SearchPanel>(window, cx);
        });
        cx.run_until_parked();

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);

        let query_focus = panel_parts(&panel, cx)
            .query_editor
            .read_with(cx, |editor, cx| editor.focus_handle(cx));
        workspace.update_in(cx, |_workspace, window, cx| {
            window.focus(&query_focus, cx);
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        workspace.update_in(cx, |_workspace, window, cx| {
            let results_focus = panel
                .read(cx)
                .search_view
                .read(cx)
                .results_editor()
                .read(cx)
                .focus_handle(cx);
            assert!(
                results_focus.is_focused(window),
                "escape in the panel should stay within the panel even when center search is deployed"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_state_is_independent_from_center_search(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        let panel_query = panel_parts(&panel, cx).query_editor;
        panel_query.update_in(cx, |editor, window, cx| {
            editor.set_text("panel-query", window, cx)
        });

        workspace.update_in(cx, |_workspace, window, cx| {
            window.dispatch_action(NewSearch::default().boxed_clone(), cx);
        });
        cx.run_until_parked();

        let center_view = workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .active_item(cx)
                    .and_then(|item| item.downcast::<ProjectSearchView>())
            })
            .expect("center search view should be active");
        let center_query = center_view.read_with(cx, |view, cx| view.panel_parts(cx).query_editor);
        assert_ne!(
            center_query.entity_id(),
            panel_query.entity_id(),
            "panel and center search must own separate query editors"
        );
        assert_eq!(
            center_query.read_with(cx, |editor, cx| editor.text(cx)),
            "",
            "opening center search must not copy the panel query"
        );
        assert_eq!(
            panel_query.read_with(cx, |editor, cx| editor.text(cx)),
            "panel-query"
        );

        // Switching the panel out of focus and back keeps its query state.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<SearchPanel>(window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<SearchPanel>(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            panel_query.read_with(cx, |editor, cx| editor.text(cx)),
            "panel-query"
        );
    }

    #[gpui::test]
    async fn test_panel_replace_keyboard_in_replace_context(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(bindings);
        });
        let (workspace, panel, project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\none\nONEROUS\n"}), cx).await;
        let cx = &mut cx;

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<SearchPanel>(window, cx);
        });
        cx.run_until_parked();

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        cx.simulate_keystrokes("enter");
        finish_search(cx);
        assert_eq!(panel_parts(&panel, cx).match_count, 3);

        panel.update_in(cx, |panel, window, cx| panel.toggle_replace(window, cx));
        cx.run_until_parked();
        let parts = panel_parts(&panel, cx);
        parts
            .replacement_editor
            .update_in(cx, |editor, window, cx| editor.set_text("XXX", window, cx));
        let replacement_focus = parts
            .replacement_editor
            .read_with(cx, |editor, cx| editor.focus_handle(cx));
        workspace.update_in(cx, |_workspace, window, cx| {
            window.focus(&replacement_focus, cx);
        });
        cx.run_until_parked();

        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("a.txt")), cx)
            })
            .await
            .unwrap();

        // Enter inside the replacement editor replaces the active match.
        cx.simulate_keystrokes("enter");
        finish_search(cx);
        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.text()),
            "XXX\none\nONEROUS\n",
            "enter in the in_replace context should run ReplaceNext"
        );

        // The replace-all shortcut replaces every remaining match.
        cx.simulate_keystrokes(PANEL_REPLACE_ALL_KEY);
        finish_search(cx);
        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.text()),
            "XXX\nXXX\nXXXROUS\n",
            "{PANEL_REPLACE_ALL_KEY} in the in_replace context should run ReplaceAll"
        );
    }

    #[gpui::test]
    async fn test_panel_notifies_when_search_view_changes(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<SearchPanel>(window, cx);
        });
        cx.run_until_parked();

        let notify_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let notify_count_for_callback = notify_count.clone();
        let _subscription = cx.cx.update(|cx| {
            cx.observe(&panel, move |_, _| {
                notify_count_for_callback.set(notify_count_for_callback.get() + 1);
            })
        });
        cx.run_until_parked();
        let baseline = notify_count.get();

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);

        assert!(
            notify_count.get() > baseline,
            "view changes should propagate through the panel's observe subscription"
        );
    }

    #[gpui::test]
    async fn test_panel_loads_and_persists_active_settings(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_search_option(SearchOptions::CASE_SENSITIVE, window, cx);
            panel.toggle_filters(window, cx);
        });
        cx.run_until_parked();
        assert!(
            panel_parts(&panel, cx)
                .search_options
                .contains(SearchOptions::CASE_SENSITIVE)
        );

        let workspace_weak = workspace.downgrade();
        let second_panel = cx
            .update(|window, cx| {
                window.spawn(cx, async move |cx| {
                    SearchPanel::load(workspace_weak, cx.clone()).await
                })
            })
            .await
            .expect("second search panel should load");
        cx.run_until_parked();

        let second_parts = panel_parts(&second_panel, cx);
        assert!(
            second_parts
                .search_options
                .contains(SearchOptions::CASE_SENSITIVE),
            "a freshly loaded search panel should restore persisted search options"
        );
        assert!(
            second_parts.filters_enabled,
            "a freshly loaded search panel should restore persisted filters"
        );
    }

    fn folded_buffer_count(panel: &Entity<SearchPanel>, cx: &mut VisualTestContext) -> usize {
        panel.read_with(cx, |panel, cx| {
            panel
                .search_view
                .read(cx)
                .results_editor()
                .read(cx)
                .folded_buffers(cx)
                .len()
        })
    }

    fn update_search_panel_settings(
        cx: &mut VisualTestContext,
        update: impl FnOnce(&mut settings::SearchPanelSettingsContent),
    ) {
        cx.cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    update(settings.search_panel.get_or_insert_default());
                });
            });
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_panel_auto_folds_results_and_toggles_all(cx: &mut TestAppContext) {
        init_test(cx);
        let (_workspace, panel, _project, mut cx) = init_search_panel(
            json!({
                "a.txt": "first ONE line\nsecond ONE line\n",
                "b.txt": "only ONE here\n"
            }),
            cx,
        )
        .await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);

        assert_eq!(panel_parts(&panel, cx).match_count, 3);
        assert_eq!(
            folded_buffer_count(&panel, cx),
            2,
            "confirmed side-panel search should collapse every matching file"
        );

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_all_search_results(window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            folded_buffer_count(&panel, cx),
            0,
            "toggle-all should expand collapsed search results"
        );

        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        assert_eq!(
            folded_buffer_count(&panel, cx),
            2,
            "a new confirmed search should collapse results again"
        );
    }

    #[gpui::test]
    async fn test_panel_auto_folds_single_file_results(cx: &mut TestAppContext) {
        init_test(cx);
        let (_workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\nsecond ONE\nunmatched line\n"}), cx).await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);

        assert_eq!(panel_parts(&panel, cx).match_count, 2);
        assert_eq!(
            folded_buffer_count(&panel, cx),
            1,
            "single-file search results should still collapse"
        );
    }

    #[gpui::test]
    async fn test_panel_auto_fold_respects_settings_and_search_phase(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .editor
                        .search
                        .get_or_insert_default()
                        .search_on_type = Some(true);
                });
            });
        });
        let (_workspace, panel, _project, mut cx) = init_search_panel(
            json!({
                "a.txt": "first ONE line\nsecond ONE line\n",
                "b.txt": "only one here\n"
            }),
            cx,
        )
        .await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        assert_eq!(
            panel_parts(&panel, cx).match_count,
            3,
            "typing should have produced tentative results"
        );
        assert_eq!(
            folded_buffer_count(&panel, cx),
            0,
            "unconfirmed search-on-type results must stay expanded"
        );

        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        assert_eq!(
            folded_buffer_count(&panel, cx),
            2,
            "confirming the search should collapse results"
        );

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_all_search_results(window, cx)
        });
        cx.run_until_parked();
        assert_eq!(folded_buffer_count(&panel, cx), 0);

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_search_option(SearchOptions::CASE_SENSITIVE, window, cx);
        });
        finish_search(cx);
        assert_eq!(
            panel_parts(&panel, cx).match_count,
            2,
            "changing options should refresh the existing query"
        );
        assert_eq!(
            folded_buffer_count(&panel, cx),
            0,
            "refreshing an existing query must not collapse results again"
        );
    }

    #[gpui::test]
    async fn test_panel_auto_fold_disabled_and_suppressed_for_replace(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .search_panel
                        .get_or_insert_default()
                        .collapse_results_by_default = Some(false);
                    settings.workspace.autosave = Some(settings::AutosaveSetting::OnFocusChange);
                });
            });
        });
        let (_workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\nONE\n"}), cx).await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        assert_eq!(
            folded_buffer_count(&panel, cx),
            0,
            "collapse_results_by_default = false should keep results expanded"
        );

        update_search_panel_settings(cx, |settings| {
            settings.collapse_results_by_default = Some(true);
        });

        panel.update_in(cx, |panel, window, cx| panel.toggle_replace(window, cx));
        cx.run_until_parked();
        panel_parts(&panel, cx)
            .replacement_editor
            .update_in(cx, |editor, window, cx| editor.set_text("TWO", window, cx));
        panel_parts(&panel, cx)
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.replace_all(window, cx));
        finish_search(cx);
        assert_eq!(
            panel_parts(&panel, cx).match_count,
            2,
            "replace-all should search the stale query before replacing"
        );
        assert_eq!(
            folded_buffer_count(&panel, cx),
            0,
            "a search started by replace-all should not auto-collapse"
        );

        panel_parts(&panel, cx)
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("TWO", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        assert_eq!(
            folded_buffer_count(&panel, cx),
            1,
            "a later confirmed search should auto-collapse again"
        );
    }

    #[gpui::test]
    async fn test_panel_settings_apply_to_results_editor_and_hot_reload(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.soft_wrap =
                        Some(settings::SoftWrap::EditorWidth);
                });
            });
        });
        let (_workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        let results_editor = panel.read_with(cx, |panel, cx| {
            panel.search_view.read(cx).results_editor().clone()
        });
        let results_mode = |cx: &mut VisualTestContext| {
            results_editor.read_with(cx, |editor, cx| {
                (editor.soft_wrap_mode(cx), editor.line_numbers_enabled(cx))
            })
        };

        assert_eq!(
            results_mode(cx),
            (SoftWrap::None, false),
            "compact results default to no wrapping and hidden line numbers"
        );

        update_search_panel_settings(cx, |settings| {
            settings.compact_results = Some(false);
            settings.show_result_line_numbers = Some(true);
        });
        assert_eq!(
            results_mode(cx),
            (SoftWrap::EditorWidth, true),
            "disabling compact results should restore wrapping and show line numbers"
        );

        update_search_panel_settings(cx, |settings| {
            settings.compact_results = Some(true);
            settings.show_result_line_numbers = Some(false);
        });
        assert_eq!(
            results_mode(cx),
            (SoftWrap::None, false),
            "re-enabling compact results should reapply compact styling"
        );
    }

    #[gpui::test]
    async fn test_panel_ignores_open_text_finder(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        let landing_focus = panel.read_with(cx, |panel, cx| {
            panel.search_view.read(cx).focus_handle(cx)
        });
        workspace.update_in(cx, |_workspace, window, cx| {
            window.focus(&landing_focus, cx);
            window.dispatch_action(
                crate::project_search::OpenTextFinder.boxed_clone(),
                cx,
            );
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _window, cx| {
            assert!(
                workspace
                    .active_item(cx)
                    .and_then(|item| item.downcast::<ProjectSearchView>())
                    .is_none(),
                "OpenTextFinder from side-panel landing page must not mount it in center pane"
            );
            assert!(
                !panel
                    .read(cx)
                    .search_view
                    .read(cx)
                    .entity
                    .read(cx)
                    .project_search_turning_into_text_finder
                    .load(std::sync::atomic::Ordering::SeqCst),
                "side-panel search must not enter text finder mode from landing page"
            );
        });

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);

        let results_focus = panel.read_with(cx, |panel, cx| {
            panel
                .search_view
                .read(cx)
                .results_editor()
                .read(cx)
                .focus_handle(cx)
        });
        workspace.update_in(cx, |_workspace, window, cx| {
            window.focus(&results_focus, cx);
            window.dispatch_action(
                crate::project_search::OpenTextFinder.boxed_clone(),
                cx,
            );
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _window, cx| {
            assert!(
                workspace
                    .active_item(cx)
                    .and_then(|item| item.downcast::<ProjectSearchView>())
                    .is_none(),
                "OpenTextFinder from side-panel results must not mount it in center pane"
            );
            assert!(
                !panel
                    .read(cx)
                    .search_view
                    .read(cx)
                    .entity
                    .read(cx)
                    .project_search_turning_into_text_finder
                    .load(std::sync::atomic::Ordering::SeqCst),
                "side-panel search must not enter text finder mode from results"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_on_type_focus_folds_and_manual_expand_prevents_refold(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .editor
                        .search
                        .get_or_insert_default()
                        .search_on_type = Some(true);
                });
            });
        });
        let (workspace, panel, _project, mut cx) = init_search_panel(
            json!({
                "a.txt": "first ONE line\nsecond ONE line\n",
                "b.txt": "only one here\n"
            }),
            cx,
        )
        .await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        assert_eq!(panel_parts(&panel, cx).match_count, 3);

        // Focus listeners are dispatched during a frame, and the search panel
        // starts closed, so open and draw it before focusing the results.
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.toggle_panel_focus::<SearchPanel>(window, cx));
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        let results_editor = panel.read_with(cx, |panel, cx| {
            panel.search_view.read(cx).results_editor().clone()
        });
        let results_focus =
            results_editor.read_with(cx, |editor, cx| editor.focus_handle(cx));
        let selections_before =
            results_editor.read_with(cx, |editor, _| editor.selections.count());
        cx.update(|window, cx| {
            window.focus(&results_focus, cx);
            window.draw(cx).clear(cx);
        });
        finish_search(cx);

        assert_eq!(
            folded_buffer_count(&panel, cx),
            2,
            "focusing results confirms an on-type search, which should auto-fold"
        );
        assert_eq!(
            results_editor.read_with(cx, |editor, _| editor.selections.count()),
            selections_before,
            "focusing results after search-on-type must preserve selections"
        );

        cx.cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .editor
                        .search
                        .get_or_insert_default()
                        .search_on_type = Some(false);
                });
            });
        });
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        assert_eq!(
            folded_buffer_count(&panel, cx),
            2,
            "explicit manual confirm should still auto-fold"
        );

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_all_search_results(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(folded_buffer_count(&panel, cx), 0);

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_search_option(SearchOptions::CASE_SENSITIVE, window, cx);
        });
        finish_search(cx);
        assert_eq!(
            folded_buffer_count(&panel, cx),
            0,
            "toggling search options with search_on_type = false must refresh without refolding"
        );
    }

    #[gpui::test]
    async fn test_panel_unrelated_settings_do_not_override_soft_wrap(cx: &mut TestAppContext) {
        init_test(cx);
        let (_workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        let results_editor = panel.read_with(cx, |panel, cx| {
            panel.search_view.read(cx).results_editor().clone()
        });
        assert_eq!(
            results_editor.read_with(cx, |editor, cx| editor.soft_wrap_mode(cx)),
            SoftWrap::None
        );

        results_editor.update_in(cx, |editor, _window, cx| {
            editor.set_soft_wrap_mode_override(Some(settings::SoftWrap::EditorWidth), cx);
        });
        cx.run_until_parked();

        cx.cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.tab_size =
                        std::num::NonZeroU32::new(8);
                });
            });
        });
        cx.run_until_parked();
        assert_eq!(
            results_editor.read_with(cx, |editor, cx| editor.soft_wrap_mode(cx)),
            SoftWrap::EditorWidth,
            "changing an unrelated global setting must not overwrite manual soft wrap"
        );

        update_search_panel_settings(cx, |settings| {
            settings.compact_layout = Some(false);
        });
        assert_eq!(
            results_editor.read_with(cx, |editor, cx| editor.soft_wrap_mode(cx)),
            SoftWrap::EditorWidth,
            "changing compact_layout must not overwrite manual soft wrap"
        );
    }

    #[gpui::test]
    async fn test_panel_compact_results_font_size_scales_with_floor(cx: &mut TestAppContext) {
        init_test(cx);
        let set_buffer_font_size = |size: f32, cx: &mut TestAppContext| {
            cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.theme.buffer_font_size = Some(settings::FontSize(size));
                    });
                });
            });
            cx.run_until_parked();
        };

        set_buffer_font_size(20.0, cx);
        cx.update(|cx| {
            assert_eq!(
                ProjectSearchView::compact_results_font_size(cx),
                px(17.0),
                "20px buffer font should scale to 17px"
            );
        });

        set_buffer_font_size(11.0, cx);
        cx.update(|cx| {
            assert_eq!(
                ProjectSearchView::compact_results_font_size(cx),
                px(10.0),
                "11px buffer font should clamp at the 10px floor"
            );
        });

        set_buffer_font_size(8.0, cx);
        cx.update(|cx| {
            assert_eq!(
                ProjectSearchView::compact_results_font_size(cx),
                px(8.0),
                "sub-floor buffer font must not be enlarged by compact mode"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_side_panel_results_are_read_only(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);

        let results_editor = panel.read_with(cx, |panel, cx| {
            panel.search_view.read(cx).results_editor().clone()
        });
        assert!(
            results_editor.read_with(cx, |editor, cx| editor.read_only(cx)),
            "the side-panel results editor must be read-only"
        );

        let text_before = results_editor.read_with(cx, |editor, cx| editor.text(cx));
        let results_focus = results_editor.read_with(cx, |editor, cx| editor.focus_handle(cx));
        cx.update(|window, cx| {
            window.focus(&results_focus, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("xyz");
        finish_search(cx);
        assert_eq!(
            results_editor.read_with(cx, |editor, cx| editor.text(cx)),
            text_before,
            "typing in the read-only side-panel results must not edit the source"
        );

        // The center-pane search view keeps editable results.
        workspace.update_in(cx, |workspace, window, cx| {
            ProjectSearchView::deploy_search(
                workspace,
                &workspace::DeploySearch {
                    query: Some("ONE".into()),
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        finish_search(cx);
        let center_view = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_pane()
                .read(cx)
                .items()
                .find_map(|item| item.act_as::<ProjectSearchView>(cx))
                .expect("center search view should be deployed")
        });
        let center_editor = center_view.read_with(cx, |view, _cx| view.results_editor().clone());
        assert!(
            !center_editor.read_with(cx, |editor, cx| editor.read_only(cx)),
            "center-pane search results must stay editable"
        );
    }

    #[gpui::test]
    async fn test_panel_open_active_match_opens_file_in_center(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, _project, mut cx) = init_search_panel(
            json!({"a.txt": "ONE\n", "b.txt": "other\n"}),
            cx,
        )
        .await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);

        panel.update_in(cx, |panel, window, cx| {
            panel.open_selected_match(window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, _window, cx| {
            let item = workspace
                .active_item(cx)
                .expect("opening the active match should focus an item");
            let opened = item
                .act_as::<editor::Editor>(cx)
                .expect("the active match should open a file editor");
            assert_eq!(
                opened.read_with(cx, |editor, cx| editor.title(cx).into_owned()),
                "a.txt",
                "the active match should open its file in the center pane"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_replace_all_persists_clean_buffers(cx: &mut TestAppContext) {
        init_test(cx);
        let (_workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n", "b.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        panel.update_in(cx, |panel, window, cx| panel.toggle_replace(window, cx));
        parts
            .replacement_editor
            .update_in(cx, |editor, window, cx| editor.set_text("TWO", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.replace_all(window, cx));
        finish_search(cx);

        let results_editor = panel.read_with(cx, |panel, cx| {
            panel.search_view.read(cx).results_editor().clone()
        });
        assert!(
            results_editor.read_with(cx, |editor, cx| editor.text(cx)).contains("TWO"),
            "replace all should rewrite every match"
        );
        let dirty = results_editor.read_with(cx, |editor, cx| {
            let multibuffer = editor.buffer().read(cx);
            multibuffer
                .snapshot(cx)
                .all_buffer_ids()
                .map(|id| multibuffer.buffer(id).unwrap())
                .any(|buffer| buffer.read(cx).is_dirty())
        });
        assert!(
            !dirty,
            "clean buffers must be saved to disk by replace all, leaving no dirty drafts"
        );
    }

    #[gpui::test]
    async fn test_panel_replace_all_keeps_dirty_open_draft(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .open_path(
                    ProjectPath {
                        worktree_id,
                        path: rel_path("a.txt").into(),
                    },
                    None,
                    true,
                    window,
                    cx,
                )
                .detach();
        });
        cx.run_until_parked();
        let editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.act_as::<editor::Editor>(cx))
                .expect("a.txt should be open")
        });
        editor.update_in(cx, |editor, _window, cx| {
            editor.edit([(MultiBufferOffset(0)..MultiBufferOffset(0), "DRAFT\n")], cx);
        });
        cx.run_until_parked();
        assert!(
            editor.read_with(cx, |editor, cx| editor
                .active_buffer(cx)
                .map(|buffer| buffer.read(cx).is_dirty())
                .unwrap_or(false)),
            "the center-pane draft should be dirty before replacing"
        );

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        panel.update_in(cx, |panel, window, cx| panel.toggle_replace(window, cx));
        parts
            .replacement_editor
            .update_in(cx, |editor, window, cx| editor.set_text("TWO", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.replace_all(window, cx));
        finish_search(cx);

        assert!(
            editor.read_with(cx, |editor, cx| editor
                .active_buffer(cx)
                .map(|buffer| buffer.read(cx).is_dirty())
                .unwrap_or(false)),
            "replace all must not discard an unsaved center-pane draft"
        );
        let text = editor.read_with(cx, |editor, cx| editor.text(cx));
        assert!(
            text.contains("TWO") && text.contains("DRAFT"),
            "the replacement must land in the open draft without dropping its edits"
        );
    }

    #[gpui::test]
    async fn test_panel_replace_all_attaches_dirty_unopened_buffer(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        // Make the buffer dirty without opening it in a pane.
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("a.txt")), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "DRAFT\n")], None, cx);
        });
        cx.run_until_parked();

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        panel.update_in(cx, |panel, window, cx| panel.toggle_replace(window, cx));
        parts
            .replacement_editor
            .update_in(cx, |editor, window, cx| editor.set_text("TWO", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.replace_all(window, cx));
        finish_search(cx);

        assert!(
            buffer.read_with(cx, |buffer, _| buffer.is_dirty()),
            "the unsaved draft must stay dirty and must not be saved over"
        );
        workspace.update_in(cx, |workspace, _window, cx| {
            let attached = workspace.items(cx).any(|item| {
                item.buffer_kind(cx) == workspace::item::ItemBufferKind::Singleton
                    && item
                        .project_path(cx)
                        .is_some_and(|path| path.path.as_ref() == rel_path("a.txt"))
            });
            assert!(
                attached,
                "a dirty unopened buffer must be attached to a pane so save/close track it"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_compact_results_font_size_follows_buffer_font_zoom(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (_workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        update_search_panel_settings(cx, |settings| {
            settings.compact_results = Some(true);
        });
        let results_editor = panel.read_with(cx, |panel, cx| {
            panel.search_view.read(cx).results_editor().clone()
        });
        let before = results_editor.read_with(cx, |editor, _| {
            editor
                .text_style_refinement()
                .and_then(|refinement| refinement.font_size)
                .map(|size| format!("{size:?}"))
        });
        assert!(
            before.is_some(),
            "compact results should set a font size refinement"
        );

        cx.cx.update(|cx| {
            theme_settings::adjust_buffer_font_size(cx, |_| px(20.0));
        });
        cx.run_until_parked();

        let after = results_editor.read_with(cx, |editor, _| {
            editor
                .text_style_refinement()
                .and_then(|refinement| refinement.font_size)
                .map(|size| format!("{size:?}"))
        });
        assert_ne!(
            before,
            after,
            "zooming the buffer font size must update the compact results font size"
        );
    }

    #[gpui::test]
    async fn test_panel_toggle_focus_imports_single_line_selection(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, project, mut cx) =
            init_search_panel(json!({"a.txt": "hello world\nsecond line\n"}), cx).await;
        let cx = &mut cx;
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .open_path(
                    ProjectPath {
                        worktree_id,
                        path: rel_path("a.txt").into(),
                    },
                    None,
                    true,
                    window,
                    cx,
                )
                .detach();
        });
        cx.run_until_parked();
        let editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.act_as::<editor::Editor>(cx))
                .expect("a.txt should be open")
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(
                editor::SelectionEffects::no_scroll(),
                window,
                cx,
                |s| s.select_ranges([MultiBufferOffset(0)..MultiBufferOffset(5)]),
            );
        });
        cx.run_until_parked();

        panel.update_in(cx, |panel, window, cx| {
            panel.search_view.update(cx, |view, cx| view.focus_query_editor(window, cx));
        });
        cx.run_until_parked();
        let parts = panel_parts(&panel, cx);
        assert_eq!(
            parts.query_editor.read_with(cx, |editor, cx| editor.text(cx)),
            "hello",
            "activating the search query should import a single-line selection"
        );

        // A multi-line selection must not be imported.
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("", window, cx));
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(
                editor::SelectionEffects::no_scroll(),
                window,
                cx,
                |s| s.select_ranges([MultiBufferOffset(0)..MultiBufferOffset(18)]),
            );
        });
        let editor_focus = editor.read_with(cx, |editor, cx| editor.focus_handle(cx));
        cx.update(|window, cx| {
            window.focus(&editor_focus, cx);
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.search_view.update(cx, |view, cx| view.focus_query_editor(window, cx));
        });
        cx.run_until_parked();
        assert_eq!(
            parts.query_editor.read_with(cx, |editor, cx| editor.text(cx)),
            "",
            "multi-line selections must not be imported into the query"
        );
    }

    #[gpui::test]
    async fn test_panel_replace_next_invalid_query_does_not_suppress_later_fold(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (_workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\none\n"}), cx).await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_search_option(SearchOptions::REGEX, window, cx);
            panel.confirm(window, cx);
        });
        finish_search(cx);
        assert_eq!(folded_buffer_count(&panel, cx), 1);

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_all_search_results(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(folded_buffer_count(&panel, cx), 0);

        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("(", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.replace_next(window, cx));
        finish_search(cx);

        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("one", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        assert_eq!(
            folded_buffer_count(&panel, cx),
            1,
            "an invalid regex in replace_next must not suppress auto-fold for the next search"
        );
    }

    #[gpui::test]
    async fn test_panel_replace_next_and_select_match_unfold_folded_buffers(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (_workspace, panel, project, mut cx) = init_search_panel(
            json!({
                "a.txt": "ONE\n",
                "b.txt": "ONE\n",
                "c.txt": "ONE\n",
            }),
            cx,
        )
        .await;
        let cx = &mut cx;

        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let a_buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("a.txt")), cx)
            })
            .await
            .unwrap();
        let b_buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("b.txt")), cx)
            })
            .await
            .unwrap();
        let c_buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("c.txt")), cx)
            })
            .await
            .unwrap();
        let a_id = a_buffer.read_with(cx, |buffer, _| buffer.remote_id());
        let b_id = b_buffer.read_with(cx, |buffer, _| buffer.remote_id());
        let c_id = c_buffer.read_with(cx, |buffer, _| buffer.remote_id());

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        assert_eq!(panel_parts(&panel, cx).match_count, 3);
        assert_eq!(folded_buffer_count(&panel, cx), 3);

        panel.update_in(cx, |panel, window, cx| panel.toggle_replace(window, cx));
        parts
            .replacement_editor
            .update_in(cx, |editor, window, cx| editor.set_text("TWO", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.replace_next(window, cx));
        cx.run_until_parked();

        assert_eq!(a_buffer.read_with(cx, |buffer, _| buffer.text()), "TWO\n");
        assert_eq!(b_buffer.read_with(cx, |buffer, _| buffer.text()), "ONE\n");
        assert_eq!(c_buffer.read_with(cx, |buffer, _| buffer.text()), "ONE\n");

        let is_folded = |buffer_id, cx: &mut VisualTestContext| {
            panel.read_with(cx, |panel, cx| {
                panel
                    .search_view
                    .read(cx)
                    .results_editor()
                    .read(cx)
                    .is_buffer_folded(buffer_id, cx)
            })
        };
        assert!(
            !is_folded(a_id, cx),
            "replace_next must unfold the buffer it replaces instead of editing hidden lines"
        );
        assert!(
            !is_folded(b_id, cx),
            "replace_next advances to the next match and must unfold its buffer"
        );
        assert!(
            is_folded(c_id, cx),
            "unvisited result buffers should remain folded"
        );

        panel.update_in(cx, |panel, window, cx| {
            panel.select_match(Direction::Next, window, cx);
        });
        cx.run_until_parked();
        assert!(
            !is_folded(c_id, cx),
            "select_match must unfold the target buffer when jumping to a folded match"
        );
        let selected_buffer_ids = panel.read_with(cx, |panel, cx| {
            let editor = panel.search_view.read(cx).results_editor().read(cx);
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let range = editor.selections.newest_anchor().range();
            snapshot.buffer_ids_for_range(range).collect::<Vec<_>>()
        });
        assert_eq!(
            selected_buffer_ids,
            vec![c_id],
            "select_match should place the selection in c.txt"
        );
    }

    #[gpui::test]
    async fn test_panel_hide_button_setting_and_icon_visibility(cx: &mut TestAppContext) {
        init_test(cx);
        let (_workspace, panel, project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        let fs = project.read_with(cx, |project, _| project.fs().clone());
        cx.cx.update(|cx| {
            <dyn Fs>::set_global(fs.clone(), cx);
            assert!(SearchPanelSettings::get_global(cx).button);
        });
        cx.update(|window, cx| {
            assert_eq!(panel.read(cx).icon(window, cx), Some(IconName::MagnifyingGlass));
            assert_eq!(panel.read(cx).icon_tooltip(window, cx), Some("Open Search"));
        });

        let hide_button = panel
            .read_with(cx, |panel, cx| panel.hide_button_setting(cx))
            .expect("search panel should expose hide_button_setting");
        cx.cx.update(|cx| hide_button.apply(cx));
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();

        cx.cx.update(|cx| {
            assert!(!SearchPanelSettings::get_global(cx).button);
        });
        cx.update(|window, cx| {
            assert_eq!(panel.read(cx).icon(window, cx), None);
            assert_eq!(panel.read(cx).icon_tooltip(window, cx), Some("Open Search"));
        });

        let settings_text = SettingsStore::load_settings(&fs)
            .await
            .expect("settings file should be readable from fake fs");
        let parsed: serde_json::Value = settings::parse_json_with_comments(&settings_text)
            .expect("persisted settings should be valid JSONC");
        assert_eq!(parsed["search_panel"]["button"], json!(false));
    }

    #[gpui::test]
    async fn test_panel_set_position_persists_and_respects_initial_setting(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, panel, project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        let fs = project.read_with(cx, |project, _| project.fs().clone());
        cx.update(|window, cx| {
            assert_eq!(SearchPanelSettings::get_global(cx).dock, DockSide::Left);
            assert_eq!(panel.read(cx).position(window, cx), DockPosition::Left);
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.set_position(DockPosition::Bottom, window, cx);
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert_eq!(SearchPanelSettings::get_global(cx).dock, DockSide::Left);
            assert_eq!(panel.read(cx).position(window, cx), DockPosition::Left);
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.set_position(DockPosition::Right, window, cx);
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();

        cx.update(|window, cx| {
            assert_eq!(SearchPanelSettings::get_global(cx).dock, DockSide::Right);
            assert_eq!(panel.read(cx).position(window, cx), DockPosition::Right);
            assert!(
                workspace
                    .read(cx)
                    .right_dock()
                    .read(cx)
                    .panel::<SearchPanel>()
                    .is_some(),
                "moving search panel to right should place it in the right dock"
            );
            assert!(
                workspace
                    .read(cx)
                    .left_dock()
                    .read(cx)
                    .panel::<SearchPanel>()
                    .is_none(),
                "moving search panel to right should remove it from the left dock"
            );
        });

        let settings_text = SettingsStore::load_settings(&fs)
            .await
            .expect("settings file should be readable from fake fs");
        let parsed: serde_json::Value = settings::parse_json_with_comments(&settings_text)
            .expect("persisted settings should be valid JSONC");
        assert_eq!(parsed["search_panel"]["dock"], json!("right"));

        let workspace_weak = workspace.downgrade();
        let second_panel = cx
            .update(|window, cx| {
                window.spawn(cx, async move |cx| {
                    SearchPanel::load(workspace_weak, cx.clone()).await
                })
            })
            .await
            .expect("second search panel should load");
        cx.update(|window, cx| {
            assert_eq!(
                second_panel.read(cx).position(window, cx),
                DockPosition::Right,
                "a freshly loaded search panel should initialize its position from settings"
            );
        });
    }

    #[gpui::test]
    async fn test_panel_option_toggle_refreshes_when_dirty(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .editor
                        .search
                        .get_or_insert_default()
                        .search_on_type = Some(true);
                    settings.workspace.autosave = Some(settings::AutosaveSetting::Off);
                });
            });
        });
        let (_workspace, panel, project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\none\n"}), cx).await;
        let cx = &mut cx;

        let parts = panel_parts(&panel, cx);
        parts
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);
        assert_eq!(panel_parts(&panel, cx).match_count, 2);
        assert_eq!(folded_buffer_count(&panel, cx), 1);

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_all_search_results(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(folded_buffer_count(&panel, cx), 0);

        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("a.txt")), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "prefix ")], None, cx);
        });
        cx.run_until_parked();
        assert!(
            panel.read_with(cx, |panel, cx| {
                panel
                    .search_view
                    .read(cx)
                    .results_editor()
                    .read(cx)
                    .is_dirty(cx)
            }),
            "results editor should be dirty before toggling search option"
        );

        panel.update_in(cx, |panel, window, cx| {
            panel.toggle_search_option(SearchOptions::CASE_SENSITIVE, window, cx);
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Don't Save");
        finish_search(cx);

        assert_eq!(
            panel_parts(&panel, cx).match_count,
            1,
            "dirty option toggle should refresh after dismissing the save prompt"
        );
        assert_eq!(
            folded_buffer_count(&panel, cx),
            0,
            "dirty option refresh must not re-fold expanded results"
        );
    }

    #[gpui::test]
    async fn test_panel_compact_layout_hot_reload_notifies_search_view(cx: &mut TestAppContext) {
        init_test(cx);
        let (_workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\n"}), cx).await;
        let cx = &mut cx;

        let search_view = panel.read_with(cx, |panel, _| panel.search_view.clone());
        let notify_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let notify_count_for_callback = notify_count.clone();
        let _subscription = cx.cx.update(|cx| {
            cx.observe(&search_view, move |_, _| {
                notify_count_for_callback.set(notify_count_for_callback.get() + 1);
            })
        });
        cx.run_until_parked();
        let baseline = notify_count.get();

        update_search_panel_settings(cx, |settings| {
            settings.compact_layout = Some(false);
        });
        let after_disable = notify_count.get();
        assert!(
            after_disable > baseline,
            "toggling compact_layout to false should notify ProjectSearchView"
        );

        update_search_panel_settings(cx, |settings| {
            settings.compact_layout = Some(true);
        });
        assert!(
            notify_count.get() > after_disable,
            "toggling compact_layout back to true should notify ProjectSearchView"
        );
    }

    #[gpui::test]
    async fn test_panel_settings_do_not_affect_center_search_view(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.soft_wrap =
                        Some(settings::SoftWrap::EditorWidth);
                });
            });
        });
        let (workspace, panel, _project, mut cx) =
            init_search_panel(json!({"a.txt": "ONE\none\n"}), cx).await;
        let cx = &mut cx;

        workspace.update_in(cx, |_workspace, window, cx| {
            window.dispatch_action(NewSearch::default().boxed_clone(), cx);
        });
        cx.run_until_parked();

        let center_view = workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .active_item(cx)
                    .and_then(|item| item.downcast::<ProjectSearchView>())
            })
            .expect("center search view should be active");

        let panel_results_editor = panel.read_with(cx, |panel, cx| {
            panel.search_view.read(cx).results_editor().clone()
        });
        let center_results_editor =
            center_view.read_with(cx, |view, _cx| view.results_editor().clone());
        let editor_mode = |editor: &Entity<editor::Editor>, cx: &mut VisualTestContext| {
            editor.read_with(cx, |editor, cx| {
                (editor.soft_wrap_mode(cx), editor.line_numbers_enabled(cx))
            })
        };

        assert_eq!(editor_mode(&panel_results_editor, cx), (SoftWrap::None, false));
        assert_eq!(
            editor_mode(&center_results_editor, cx),
            (SoftWrap::EditorWidth, true)
        );

        panel_parts(&panel, cx)
            .query_editor
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        panel.update_in(cx, |panel, window, cx| panel.confirm(window, cx));
        finish_search(cx);

        center_view
            .read_with(cx, |view, cx| view.panel_parts(cx).query_editor)
            .update_in(cx, |editor, window, cx| editor.set_text("ONE", window, cx));
        center_view.update_in(cx, |view, window, cx| view.confirm_search(window, cx));
        finish_search(cx);

        assert_eq!(folded_buffer_count(&panel, cx), 1);
        assert_eq!(
            center_results_editor.read_with(cx, |editor, cx| editor.folded_buffers(cx).len()),
            0,
            "collapse_results_by_default must not fold center-pane search results"
        );

        update_search_panel_settings(cx, |settings| {
            settings.compact_results = Some(false);
            settings.show_result_line_numbers = Some(true);
        });
        assert_eq!(
            editor_mode(&panel_results_editor, cx),
            (SoftWrap::EditorWidth, true)
        );
        assert_eq!(
            editor_mode(&center_results_editor, cx),
            (SoftWrap::EditorWidth, true)
        );

        update_search_panel_settings(cx, |settings| {
            settings.compact_results = Some(true);
            settings.show_result_line_numbers = Some(false);
        });
        assert_eq!(editor_mode(&panel_results_editor, cx), (SoftWrap::None, false));
        assert_eq!(
            editor_mode(&center_results_editor, cx),
            (SoftWrap::EditorWidth, true),
            "search_panel settings must not alter center-pane search results styling"
        );
    }
}

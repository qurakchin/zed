use editor::actions::{Backtab, Tab};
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
        ActiveSettings, ProjectSearch, ProjectSearchView, ToggleAllSearchResults, ToggleFilters,
        ToggleFocus as ProjectSearchToggleFocus,
    },
    search_bar::{
        ActionButtonState, compact_input_base_styles, input_base_styles, render_compact_text_input,
        render_local_action_button_with_size, render_text_input,
    },
};
use settings::{Settings, SettingsStore};

actions!(
    search_panel,
    [
        /// Toggles focus on the search panel.
        ToggleFocus,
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
    position: DockPosition,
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
            search_view.update(cx, |view, cx| {
                view.added_to_workspace(workspace, window, cx);
                view.set_in_side_panel(true, window, cx);
                let panel_settings = *SearchPanelSettings::get_global(cx);
                view.apply_panel_settings(&panel_settings, cx);
            });
            cx.new(|cx| SearchPanel::new(search_view, cx))
        })
    }

    fn new(search_view: Entity<ProjectSearchView>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&search_view, |_, _, cx| cx.notify());
        let settings_subscription = cx.observe_global::<SettingsStore>({
            let search_view = search_view.clone();
            move |_, cx| {
                let panel_settings = *SearchPanelSettings::get_global(cx);
                search_view.update(cx, |view, cx| {
                    view.apply_panel_settings(&panel_settings, cx);
                });
            }
        });
        Self {
            search_view,
            position: DockPosition::Left,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![subscription, settings_subscription],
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
            view.panel_confirm(window, cx);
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
            view.panel_next_history_query(window, cx);
        });
    }

    fn previous_history_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_view.update(cx, |view, cx| {
            view.panel_previous_history_query(window, cx);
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

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        self.position
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        if self.position_is_valid(position) {
            self.position = position;
            cx.notify();
        }
    }

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(300.)
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::MagnifyingGlass)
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

        let mut key_context = KeyContext::default();
        key_context.add(SEARCH_PANEL_KEY);
        if in_replace {
            key_context.add("in_replace");
        }
        if in_search_editor {
            key_context.add("in_search_editor");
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

        let query_row = if compact_layout {
            compact_input_base_styles(query_border, |div| div.w_full()).child(
                div()
                    .flex_1()
                    .min_w_0()
                    .py_1()
                    .child(render_compact_text_input(
                        &parts.query_editor,
                        color_override,
                        cx,
                    )),
            )
        } else {
            input_base_styles(query_border, |div| div.w_full()).child(
                div().flex_1().min_w_0().py_1().child(render_text_input(
                    &parts.query_editor,
                    color_override,
                    cx,
                )),
            )
        };

        let query_error_line = parts.query_error.clone().map(|error| {
            Label::new(error)
                .size(LabelSize::Small)
                .color(Color::Error)
                .ml_1()
        });

        let replace_line = parts.replace_enabled.then(|| {
            if compact_layout {
                compact_input_base_styles(border_color, |div| div.w_full()).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .py_1()
                        .child(render_compact_text_input(
                            &parts.replacement_editor,
                            None,
                            cx,
                        )),
                )
            } else {
                input_base_styles(border_color, |div| div.w_full()).child(
                    div().flex_1().min_w_0().py_1().child(render_text_input(
                        &parts.replacement_editor,
                        None,
                        cx,
                    )),
                )
            }
        });

        let filter_line = parts.filters_enabled.then(|| {
            let included_row = if compact_layout {
                compact_input_base_styles(filter_border, |div| div.w_full()).child(
                    div().flex_1().min_w_0().child(render_compact_text_input(
                        &parts.included_files_editor,
                        None,
                        cx,
                    )),
                )
            } else {
                input_base_styles(filter_border, |div| div.w_full()).child(
                    div().flex_1().min_w_0().child(render_text_input(
                        &parts.included_files_editor,
                        None,
                        cx,
                    )),
                )
            };
            let excluded_row = if compact_layout {
                compact_input_base_styles(filter_border, |div| div.w_full()).child(
                    div().flex_1().min_w_0().child(render_compact_text_input(
                        &parts.excluded_files_editor,
                        None,
                        cx,
                    )),
                )
            } else {
                input_base_styles(filter_border, |div| div.w_full()).child(
                    div().flex_1().min_w_0().child(render_text_input(
                        &parts.excluded_files_editor,
                        None,
                        cx,
                    )),
                )
            };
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
                nav_disabled.clone(),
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
            .on_action(cx.listener(Self::on_toggle_include_ignored))
            .on_action(cx.listener(Self::on_confirm))
            .on_action(cx.listener(Self::on_replace_next))
            .on_action(cx.listener(Self::on_replace_all))
            .on_action(cx.listener(Self::on_select_next))
            .on_action(cx.listener(Self::on_select_prev))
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
    use project::{FakeFs, Project};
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

    fn parse_keymap_sections(keymap: &str) -> Vec<serde_json::Value> {
        let stripped = keymap
            .lines()
            .map(|line| {
                let mut in_string = false;
                let mut escaped = false;
                for (index, ch) in line.char_indices() {
                    if ch == '"' && !escaped {
                        in_string = !in_string;
                    } else if !in_string && !escaped && line[index..].starts_with("//") {
                        return &line[..index];
                    }
                    escaped = ch == '\\' && !escaped;
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut without_trailing_commas = String::with_capacity(stripped.len());
        let chars = stripped.chars().collect::<Vec<_>>();
        let mut in_string = false;
        let mut escaped = false;
        for (index, &ch) in chars.iter().enumerate() {
            if ch == '"' && !escaped {
                in_string = !in_string;
            }
            if !in_string && ch == ',' {
                let next = chars[index + 1..]
                    .iter()
                    .find(|c| !c.is_whitespace())
                    .copied();
                if matches!(next, Some('}') | Some(']')) {
                    escaped = ch == '\\' && !escaped;
                    continue;
                }
            }
            without_trailing_commas.push(ch);
            escaped = ch == '\\' && !escaped;
            if !in_string {
                escaped = false;
            }
        }
        serde_json::from_str(&without_trailing_commas).expect("default keymap should be valid JSON")
    }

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
            let sections = parse_keymap_sections(keymap);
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
                4,
                "{platform}: expected SearchPanel, SearchPanel > Editor, in_search_editor and in_replace blocks"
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
            assert!(
                base["bindings"]
                    .as_object()
                    .unwrap()
                    .values()
                    .any(|action| action.as_str() == Some("project_search::ToggleFilters")),
                "{platform}: SearchPanel should bind ToggleFilters"
            );

            let generic_editor = panel_sections
                .iter()
                .find(|section| section["context"] == "SearchPanel > Editor")
                .unwrap();
            assert_eq!(
                generic_editor["bindings"]["escape"], "project_search::ToggleFocus",
                "{platform}: escape should toggle focus from any SearchPanel editor"
            );

            let search_editor = panel_sections
                .iter()
                .find(|section| section["context"] == "SearchPanel && in_search_editor > Editor")
                .unwrap();
            assert_eq!(
                search_editor["bindings"]["escape"], "project_search::ToggleFocus",
                "{platform}: escape in search inputs should toggle focus"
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
            assert_eq!(
                replace_editor["bindings"]["escape"], "project_search::ToggleFocus",
                "{platform}: escape in replace input should toggle focus"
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

        // Tab while focus is in the results must be consumed instead of moving
        // focus out of the panel.
        cx.simulate_keystrokes("tab");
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
                "tab in the results should not let focus escape the search panel"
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
}

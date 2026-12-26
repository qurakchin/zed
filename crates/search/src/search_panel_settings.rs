use settings::{DockSide, RegisterSetting, Settings, SettingsContent};

#[derive(Clone, Copy, Debug, PartialEq, Eq, RegisterSetting)]
pub struct SearchPanelSettings {
    pub button: bool,
    pub dock: DockSide,
    pub compact_layout: bool,
    pub compact_results: bool,
    pub show_result_line_numbers: bool,
    pub collapse_results_by_default: bool,
}

impl Settings for SearchPanelSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        let content = content.search_panel.as_ref().unwrap();
        SearchPanelSettings {
            button: content.button.unwrap_or(true),
            dock: content.dock.unwrap_or(DockSide::Left),
            compact_layout: content.compact_layout.unwrap(),
            compact_results: content.compact_results.unwrap(),
            show_result_line_numbers: content.show_result_line_numbers.unwrap(),
            collapse_results_by_default: content.collapse_results_by_default.unwrap(),
        }
    }
}

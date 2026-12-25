use settings::{RegisterSetting, Settings, SettingsContent};

#[derive(Clone, Copy, Debug, RegisterSetting)]
pub struct SearchPanelSettings {
    pub compact_layout: bool,
    pub compact_results: bool,
    pub show_result_line_numbers: bool,
    pub collapse_results_by_default: bool,
}

impl Settings for SearchPanelSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        let content = content.search_panel.clone().unwrap();
        SearchPanelSettings {
            compact_layout: content.compact_layout.unwrap(),
            compact_results: content.compact_results.unwrap(),
            show_result_line_numbers: content.show_result_line_numbers.unwrap(),
            collapse_results_by_default: content.collapse_results_by_default.unwrap(),
        }
    }
}

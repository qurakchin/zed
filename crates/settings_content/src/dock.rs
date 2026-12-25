use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom, with_fallible_options};

/// Where the buttons for a dock's panels are shown.
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum DockPanelButtonPosition {
    /// Show the buttons in the status bar.
    #[default]
    StatusBar,
    /// Show the buttons in the dock's own header.
    DockHeader,
}

/// Configuration for dock panels.
#[with_fallible_options]
#[derive(Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema, MergeFrom, Debug)]
pub struct DockSettingsContent {
    /// Where to show the left dock's panel buttons.
    ///
    /// Default: "status_bar"
    pub left_panel_buttons: Option<DockPanelButtonPosition>,
    /// Where to show the bottom dock's panel buttons.
    ///
    /// Default: "status_bar"
    pub bottom_panel_buttons: Option<DockPanelButtonPosition>,
    /// Where to show the right dock's panel buttons.
    ///
    /// Default: "status_bar"
    pub right_panel_buttons: Option<DockPanelButtonPosition>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_right_panel_buttons_setting() {
        let default: DockSettingsContent = serde_json::from_value(json!({})).unwrap();
        assert_eq!(default.right_panel_buttons, None);

        let header: DockSettingsContent =
            serde_json::from_value(json!({"right_panel_buttons": "dock_header"})).unwrap();
        assert_eq!(
            header.right_panel_buttons,
            Some(DockPanelButtonPosition::DockHeader)
        );

        let status_bar: DockSettingsContent =
            serde_json::from_value(json!({"right_panel_buttons": "status_bar"})).unwrap();
        assert_eq!(
            status_bar.right_panel_buttons,
            Some(DockPanelButtonPosition::StatusBar)
        );

        assert!(
            serde_json::from_value::<DockSettingsContent>(
                json!({"right_panel_buttons": "nowhere"})
            )
            .is_err()
        );
    }
}

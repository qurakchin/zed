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
    ///
    /// The buttons never fall back to the status bar: they are hidden while
    /// the dock is closed, has no active panel, or a zoom layer is open.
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
    fn test_panel_buttons_settings() {
        let cases: [(&str, fn(&DockSettingsContent) -> Option<DockPanelButtonPosition>); 3] = [
            ("left_panel_buttons", |content| content.left_panel_buttons),
            ("bottom_panel_buttons", |content| {
                content.bottom_panel_buttons
            }),
            ("right_panel_buttons", |content| content.right_panel_buttons),
        ];

        for (field, getter) in cases {
            let default: DockSettingsContent = serde_json::from_value(json!({})).unwrap();
            assert_eq!(getter(&default), None, "{field} should default to None");

            let header: DockSettingsContent =
                serde_json::from_value(json!({ field: "dock_header" })).unwrap();
            assert_eq!(
                getter(&header),
                Some(DockPanelButtonPosition::DockHeader),
                "{field} should deserialize dock_header"
            );

            let status_bar: DockSettingsContent =
                serde_json::from_value(json!({ field: "status_bar" })).unwrap();
            assert_eq!(
                getter(&status_bar),
                Some(DockPanelButtonPosition::StatusBar),
                "{field} should deserialize status_bar"
            );

            assert!(
                serde_json::from_value::<DockSettingsContent>(json!({ field: "nowhere" })).is_err(),
                "{field} should reject invalid placement"
            );
        }
    }
}

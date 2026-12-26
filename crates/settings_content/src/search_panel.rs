use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom, with_fallible_options};

use crate::DockSide;

/// Configuration for the side-panel search view.
#[with_fallible_options]
#[derive(Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema, MergeFrom, Debug)]
pub struct SearchPanelSettingsContent {
    /// Whether to show the search panel button in the status bar.
    ///
    /// Default: true
    pub button: Option<bool>,
    /// The position of the search panel.
    ///
    /// Default: left
    pub dock: Option<DockSide>,
    /// Use a compact layout for the search panel's header and controls.
    ///
    /// Default: true
    pub compact_layout: Option<bool>,
    /// Use compact text styling and no soft-wrapping for search results.
    ///
    /// Default: true
    pub compact_results: Option<bool>,
    /// Whether to show line numbers in search results.
    ///
    /// Default: false
    pub show_result_line_numbers: Option<bool>,
    /// Collapse search results by default once a search completes.
    ///
    /// Default: true
    pub collapse_results_by_default: Option<bool>,
}

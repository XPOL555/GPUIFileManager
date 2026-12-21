//! How a folder is shown. Lives outside the UI so settings can keep it without
//! depending on a particular toolkit.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
    #[default]
    Details,
    Tree,
    List,
    MediumIcons,
    LargeIcons,
    ExtraLargeIcons,
    /// Photos flipping by on top of the details list, like the old Finder.
    CoverFlow,
}

impl ViewMode {
    /// Smallest to largest, the order of Ctrl + mouse wheel.
    pub const ALL: [ViewMode; 7] = [
        ViewMode::Details,
        ViewMode::Tree,
        ViewMode::List,
        ViewMode::MediumIcons,
        ViewMode::LargeIcons,
        ViewMode::ExtraLargeIcons,
        ViewMode::CoverFlow,
    ];

    /// The views showing the details table (the cover flow shows it under the covers).
    pub fn is_table(self) -> bool {
        matches!(self, ViewMode::Details | ViewMode::Tree | ViewMode::CoverFlow)
    }

    pub fn step(self, delta: i32) -> Self {
        Self::ALL[(self as i32 + delta).clamp(0, Self::ALL.len() as i32 - 1) as usize]
    }

    /// Position on the vertical picker slider: 0 (details) at the bottom.
    pub fn slider_value(self) -> f32 {
        self as usize as f32
    }

    pub fn from_slider(value: f32) -> Self {
        Self::ALL[(value.round() as usize).min(Self::ALL.len() - 1)]
    }
}

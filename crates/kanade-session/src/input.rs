// SPDX-License-Identifier: MIT
use serde::{Deserialize, Serialize};

/// The width of a space typed while nothing is composed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceCharacterForm {
    /// Fullwidth in a fullwidth input mode, halfwidth in a halfwidth one.
    InputMode,
    FullWidth,
    /// The application receives the key and types its own space.
    #[default]
    HalfWidth,
}
impl SpaceCharacterForm {
    pub const ALL: [Self; 3] = [Self::InputMode, Self::FullWidth, Self::HalfWidth];
}

/// How a physical numeric keypad types digits and operators.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NumpadCharacterForm {
    /// Keep the native frontend's behavior from before the keypad was distinguished.
    #[default]
    PlatformDefault,
    InputMode,
    FullWidth,
    HalfWidth,
    DirectInput,
}

/// What `,` and `.` type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PunctuationMethod {
    #[default]
    ToutenKuten,
    CommaPeriod,
    ToutenPeriod,
    CommaKuten,
}
impl PunctuationMethod {
    pub const ALL: [Self; 4] = [
        Self::ToutenKuten,
        Self::CommaPeriod,
        Self::ToutenPeriod,
        Self::CommaKuten,
    ];
    /// The characters typed by `,` and `.`, in that order.
    pub const fn marks(self) -> [char; 2] {
        match self {
            Self::ToutenKuten => ['、', '。'],
            Self::CommaPeriod => ['，', '．'],
            Self::ToutenPeriod => ['、', '．'],
            Self::CommaKuten => ['，', '。'],
        }
    }
}

/// What `[`, `]` and `/` type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolMethod {
    #[default]
    CornerBracketMiddleDot,
    SquareBracketSlash,
    CornerBracketSlash,
    SquareBracketMiddleDot,
}
impl SymbolMethod {
    pub const ALL: [Self; 4] = [
        Self::CornerBracketMiddleDot,
        Self::SquareBracketSlash,
        Self::CornerBracketSlash,
        Self::SquareBracketMiddleDot,
    ];
    /// The characters typed by `[`, `]` and `/`, in that order.
    pub const fn marks(self) -> [char; 3] {
        match self {
            Self::CornerBracketMiddleDot => ['「', '」', '・'],
            Self::SquareBracketSlash => ['［', '］', '／'],
            Self::CornerBracketSlash => ['「', '」', '／'],
            Self::SquareBracketMiddleDot => ['［', '］', '・'],
        }
    }
}

/// Sources and maximum number of candidates offered while still composing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct SuggestionSettings {
    pub history: bool,
    pub dictionary: bool,
    pub size: u32,
}
impl Default for SuggestionSettings {
    fn default() -> Self {
        Self {
            history: true,
            dictionary: true,
            size: 3,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct InputSettings {
    pub space: SpaceCharacterForm,
    pub numpad: NumpadCharacterForm,
    pub punctuation: PunctuationMethod,
    pub symbols: SymbolMethod,
    pub suggestions: SuggestionSettings,
}
impl InputSettings {
    pub const fn fullwidth_idle_space(&self) -> bool {
        !matches!(self.space, SpaceCharacterForm::HalfWidth)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// The name a value has in a settings file.
    fn name(value: impl Serialize) -> String {
        match serde_json::to_value(value).unwrap() {
            serde_json::Value::String(name) => name,
            other => panic!("{other} is not a name"),
        }
    }
    #[test]
    fn names_in_settings_files_do_not_change() {
        assert_eq!(
            SpaceCharacterForm::ALL.map(name),
            ["input_mode", "full_width", "half_width"]
        );
        assert_eq!(
            PunctuationMethod::ALL.map(name),
            [
                "touten_kuten",
                "comma_period",
                "touten_period",
                "comma_kuten"
            ]
        );
        assert_eq!(
            SymbolMethod::ALL.map(name),
            [
                "corner_bracket_middle_dot",
                "square_bracket_slash",
                "corner_bracket_slash",
                "square_bracket_middle_dot"
            ]
        );
        // A name this version does not know is refused, not replaced.
        for unknown in ["\"wide\"", "\"TOUTEN_KUTEN\"", "0", "true", "null"] {
            assert!(serde_json::from_str::<SpaceCharacterForm>(unknown).is_err());
            assert!(serde_json::from_str::<PunctuationMethod>(unknown).is_err());
            assert!(serde_json::from_str::<SymbolMethod>(unknown).is_err());
        }
    }
    #[test]
    fn the_default_types_what_was_typed_before_there_was_a_choice() {
        let settings = InputSettings::default();
        // An idle Space went to the application.
        assert_eq!(settings.space, SpaceCharacterForm::HalfWidth);
        assert!(!settings.fullwidth_idle_space());
        assert_eq!(settings.punctuation.marks(), ['、', '。']);
        assert_eq!(settings.symbols.marks(), ['「', '」', '・']);
        for space in [SpaceCharacterForm::InputMode, SpaceCharacterForm::FullWidth] {
            let settings = InputSettings {
                space,
                ..Default::default()
            };
            assert!(settings.fullwidth_idle_space());
        }
    }
}

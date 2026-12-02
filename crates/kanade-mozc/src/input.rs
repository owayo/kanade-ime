// SPDX-License-Identifier: MIT
//! How the worker types spaces, punctuation, symbols and keypad characters. The names are the
//! ones a settings file and the management interface carry, so they stay as
//! they are. Their upstream numbers are known to this crate only.
use crate::mozc::config::{Config, config};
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
impl SuggestionSettings {
    /// The pinned desktop predictor accepts one to nine suggestions.
    pub(crate) fn size(self) -> u32 {
        self.size.clamp(1, 9)
    }
    pub(crate) fn write(self, upstream: &mut Config, learning: bool) {
        upstream.use_history_suggest = Some(learning && self.history);
        upstream.use_dictionary_suggest = Some(self.dictionary);
        upstream.suggestions_size = Some(self.size());
    }
}

/// The settings a worker is started with and told when the user changes
/// them. The default types what Kanade typed before these could be chosen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct InputSettings {
    pub space: SpaceCharacterForm,
    pub numpad: NumpadCharacterForm,
    pub punctuation: PunctuationMethod,
    pub symbols: SymbolMethod,
    pub suggestions: SuggestionSettings,
}
impl InputSettings {
    /// Whether a Space typed while nothing is composed becomes a fullwidth
    /// space. Every key reaches the worker in hiragana mode, where following
    /// the input mode means fullwidth as well. The worker does not consume a
    /// halfwidth one: the application types it.
    pub const fn fullwidth_idle_space(&self) -> bool {
        !matches!(self.space, SpaceCharacterForm::HalfWidth)
    }
    /// Writes these settings into a configuration read from the worker. Every
    /// field that is not Kanade's stays as it was read.
    pub(crate) fn write(&self, upstream: &mut Config) {
        use config::{FundamentalCharacterForm as Width, PunctuationMethod as Marks};
        upstream.space_character_form = Some(match self.space {
            SpaceCharacterForm::InputMode => Width::FundamentalInputMode,
            SpaceCharacterForm::FullWidth => Width::FundamentalFullWidth,
            SpaceCharacterForm::HalfWidth => Width::FundamentalHalfWidth,
        } as i32);
        use config::NumpadCharacterForm as Pad;
        upstream.numpad_character_form = match self.numpad {
            NumpadCharacterForm::PlatformDefault => None,
            NumpadCharacterForm::InputMode => Some(Pad::NumpadInputMode as i32),
            NumpadCharacterForm::FullWidth => Some(Pad::NumpadFullWidth as i32),
            NumpadCharacterForm::HalfWidth => Some(Pad::NumpadHalfWidth as i32),
            NumpadCharacterForm::DirectInput => Some(Pad::NumpadDirectInput as i32),
        };
        upstream.punctuation_method = Some(match self.punctuation {
            PunctuationMethod::ToutenKuten => Marks::ToutenKuten,
            PunctuationMethod::CommaPeriod => Marks::CommaPeriod,
            PunctuationMethod::ToutenPeriod => Marks::ToutenPeriod,
            PunctuationMethod::CommaKuten => Marks::CommaKuten,
        } as i32);
        upstream.symbol_method = Some(match self.symbols {
            SymbolMethod::CornerBracketMiddleDot => config::SymbolMethod::CornerBracketMiddleDot,
            SymbolMethod::SquareBracketSlash => config::SymbolMethod::SquareBracketSlash,
            SymbolMethod::CornerBracketSlash => config::SymbolMethod::CornerBracketSlash,
            SymbolMethod::SquareBracketMiddleDot => config::SymbolMethod::SquareBracketMiddleDot,
        } as i32);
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
    /// The upstream configuration that results from these settings.
    fn written(settings: InputSettings) -> Config {
        let mut upstream = Config::default();
        settings.write(&mut upstream);
        upstream
    }
    #[test]
    fn every_value_is_written_as_the_upstream_value_of_its_name() {
        for space in SpaceCharacterForm::ALL {
            let upstream = written(InputSettings {
                space,
                ..Default::default()
            });
            assert_eq!(
                upstream.space_character_form().as_str_name(),
                format!("FUNDAMENTAL_{}", name(space).to_uppercase())
            );
        }
        for punctuation in PunctuationMethod::ALL {
            let upstream = written(InputSettings {
                punctuation,
                ..Default::default()
            });
            assert_eq!(
                upstream.punctuation_method().as_str_name(),
                name(punctuation).to_uppercase()
            );
        }
        for symbols in SymbolMethod::ALL {
            let upstream = written(InputSettings {
                symbols,
                ..Default::default()
            });
            assert_eq!(
                upstream.symbol_method().as_str_name(),
                name(symbols).to_uppercase()
            );
        }
    }
    #[test]
    fn keypad_choices_use_the_corresponding_upstream_values_and_can_be_reset() {
        let mut upstream = Config::default();
        for (form, expected) in [
            (NumpadCharacterForm::InputMode, "NUMPAD_INPUT_MODE"),
            (NumpadCharacterForm::FullWidth, "NUMPAD_FULL_WIDTH"),
            (NumpadCharacterForm::HalfWidth, "NUMPAD_HALF_WIDTH"),
            (NumpadCharacterForm::DirectInput, "NUMPAD_DIRECT_INPUT"),
        ] {
            InputSettings {
                numpad: form,
                ..Default::default()
            }
            .write(&mut upstream);
            assert_eq!(upstream.numpad_character_form().as_str_name(), expected);
        }
        InputSettings::default().write(&mut upstream);
        assert_eq!(upstream.numpad_character_form, None);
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
        // Punctuation and symbols are the upstream defaults; the space is not.
        let upstream = Config::default();
        let written = written(settings);
        assert_eq!(written.punctuation_method(), upstream.punctuation_method());
        assert_eq!(written.symbol_method(), upstream.symbol_method());
        assert_ne!(
            written.space_character_form(),
            upstream.space_character_form()
        );
        for space in [SpaceCharacterForm::InputMode, SpaceCharacterForm::FullWidth] {
            let settings = InputSettings {
                space,
                ..Default::default()
            };
            assert!(settings.fullwidth_idle_space());
        }
    }
    #[test]
    fn writing_keeps_every_other_field_of_the_configuration() {
        let read = Config {
            incognito_mode: Some(true),
            use_history_suggest: Some(false),
            suggestions_size: Some(7),
            ..Default::default()
        };
        let mut upstream = read.clone();
        InputSettings {
            space: SpaceCharacterForm::FullWidth,
            punctuation: PunctuationMethod::CommaPeriod,
            symbols: SymbolMethod::SquareBracketSlash,
            numpad: NumpadCharacterForm::DirectInput,
            ..Default::default()
        }
        .write(&mut upstream);
        let cleared = Config {
            space_character_form: None,
            numpad_character_form: None,
            punctuation_method: None,
            symbol_method: None,
            ..upstream
        };
        assert_eq!(cleared, read);
    }
}

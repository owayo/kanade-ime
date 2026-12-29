// SPDX-License-Identifier: MIT
use crate::{Reach, Stores, changes, decode_settings, settings_request};
use anyhow::{Context, Result, bail};
use kanade_engine::config::{Config, LearningExclusionsEdit, SettingsQuery};
use kanade_ipc::{Manage, StoreState, manage::Action};
use serde_json::Value;

pub(super) enum Edit {
    Settings(Config),
    Exclusions(LearningExclusionsEdit),
}

pub(super) enum Outcome {
    Rejected,
    Saved(Config, Reach),
    ReadBack(Option<(Config, Stores)>, &'static str),
}

/// None means the request was never sent or was explicitly refused. An
/// error after starting the write leaves the outcome unknown, even on EOF.
#[cfg(all(feature = "native", any(windows, target_os = "macos")))]
pub(super) fn exchange(request: Manage) -> Result<Option<(Value, Stores)>> {
    let Ok((stream, close)) = crate::connect_management(request.action) else {
        return Ok(None);
    };
    crate::send_management(stream, close, request)
}

pub(super) fn read(
    send: impl FnOnce(Manage) -> Result<Option<(Value, Stores)>>,
) -> Result<(Config, Stores)> {
    let (reply, stores) = send(settings_request()?)?.context("settings unavailable")?;
    let (config, stores) = decode_settings(reply, stores)?;
    // Config fills missing fields with defaults. A partial reply must not
    // turn an unknown exclusion list into an apparently empty one.
    if SettingsQuery::default()
        .select(&config)?
        .keys()
        .any(|key| !stores.supports_setting(key))
    {
        bail!("incomplete settings response");
    }
    config.validate()?;
    Ok((config, stores))
}

impl Edit {
    fn request(&self, previous: &Config) -> Result<Manage> {
        let (action, json) = match self {
            Self::Settings(config) => {
                config.validate()?;
                let changes = changes(previous, config)?;
                (
                    Action::SetSettings,
                    serde_json::json!({"changes": changes}).to_string(),
                )
            }
            Self::Exclusions(edit) => {
                edit.apply(previous)?;
                (Action::SetLearningExclusions, serde_json::to_string(edit)?)
            }
        };
        Ok(Manage {
            action: action as i32,
            json,
            ..Default::default()
        })
    }

    pub(super) fn save(
        self,
        previous: &Config,
        mut send: impl FnMut(Manage) -> Result<Option<(Value, Stores)>>,
    ) -> Outcome {
        let Ok(request) = self.request(previous) else {
            return Outcome::Rejected;
        };
        let reply = match send(request) {
            Ok(None) => return Outcome::Rejected,
            Ok(Some((reply, _))) => Some(reply),
            Err(_) => None,
        };
        if let Some(reply) = &reply {
            if reply["saved"] == false {
                return Outcome::Rejected;
            }
            if let Self::Settings(config) = &self
                && reply["saved"] == true
            {
                return Outcome::Saved(config.clone(), Reach::of(reply));
            }
        }
        // Exclusion replies carry only the legacy fields. Fetch negotiated
        // settings once, just as for a lost reply. Never repeat the edit.
        let current = read(send).ok();
        let readable = current
            .as_ref()
            .filter(|(_, stores)| stores.settings != StoreState::Unreadable);
        let notice = match (&self, readable) {
            (Self::Exclusions(edit), Some((config, _)))
                if config.learning_excluded_apps != edit.apps =>
            {
                "現在の除外一覧は送信した内容と異なります。読み直した一覧を確認してください。"
            }
            (Self::Exclusions(_), Some(_)) => {
                "読み直した除外一覧は変更内容と一致しています。必要なら入力ソースを切り替えてください。"
            }
            (Self::Settings(_), Some(_)) => {
                "保存の応答を確認できなかったため、現在の設定を読み直しました。"
            }
            (Self::Exclusions(edit), None)
                if reply.is_some_and(|value| {
                    value["learning_excluded_apps"] == serde_json::json!(edit.apps)
                }) =>
            {
                "除外設定の保存後に一覧を取得できませんでした。「更新」を押してください。"
            }
            (_, None) => "保存結果を確認できません。「更新」を押して設定を読み直してください。",
        };
        Outcome::ReadBack(current, notice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_ipc::{Failure, Response, response};
    use serde_json::json;

    fn font(size: f32) -> Config {
        Config {
            font_size: size,
            ..Config::default()
        }
    }

    fn current(config: &Config) -> Result<Option<(Value, Stores)>> {
        Ok(Some((Value::Object(config.fields()?), Stores::UNKNOWN)))
    }

    #[test]
    fn a_lost_reply_reads_the_current_settings_once_without_repeating_the_edit() {
        let mut requests = Vec::new();
        let outcome = Edit::Settings(font(20.0)).save(&font(19.0), |request| {
            requests.push(request.action());
            if request.action() == Action::SetSettings {
                assert_eq!(
                    serde_json::from_str::<Value>(&request.json).unwrap(),
                    json!({"changes":{"font_size":20.0}})
                );
                bail!("lost reply");
            }
            current(&font(20.0))
        });
        assert_eq!(requests, [Action::SetSettings, Action::GetSettings]);
        let Outcome::ReadBack(Some((config, stores)), _) = outcome else {
            panic!()
        };
        assert_eq!(config.font_size, 20.0);
        assert!(stores.supports_setting("live_delay_ms"));
    }

    #[test]
    fn a_refusal_keeps_the_previous_value_without_reading_or_retrying() {
        let previous = font(19.0);
        let mut requests = Vec::new();
        let outcome = Edit::Settings(font(20.0)).save(&previous, |request| {
            requests.push(request.action());
            Ok(None)
        });
        assert!(matches!(outcome, Outcome::Rejected));
        assert_eq!(requests, [Action::SetSettings]);
        assert_eq!(previous.font_size, 19.0);
    }

    #[test]
    fn an_unconfirmed_worker_update_is_still_a_confirmed_save() {
        let outcome = Edit::Settings(font(20.0)).save(&font(19.0), |request| {
            assert_eq!(request.action(), Action::SetSettings);
            Ok(Some((
                json!({"saved":true, "input":"unconfirmed"}),
                Stores::UNKNOWN,
            )))
        });
        assert!(
            matches!(outcome, Outcome::Saved(config, Reach::Unconfirmed) if config.font_size == 20.0)
        );
    }

    #[test]
    fn an_incomplete_read_back_requires_a_manual_refresh() {
        let mut requests = Vec::new();
        let outcome = Edit::Settings(font(20.0)).save(&font(19.0), |request| {
            requests.push(request.action());
            Ok(Some((json!({}), Stores::UNKNOWN)))
        });
        assert_eq!(requests, [Action::SetSettings, Action::GetSettings]);
        let Outcome::ReadBack(None, notice) = outcome else {
            panic!()
        };
        assert!(notice.contains("更新"));
        let (config, _) = read(|request| {
            assert_eq!(request.action(), Action::GetSettings);
            current(&font(20.0))
        })
        .unwrap();
        assert_eq!(config.font_size, 20.0);
    }

    #[test]
    fn a_concurrent_edit_after_an_exclusion_removal_displays_the_new_list() {
        let previous = Config {
            learning_excluded_apps: vec!["example.app".into()],
            ..Config::default()
        };
        let edit = LearningExclusionsEdit {
            previous: previous.learning_excluded_apps.clone(),
            apps: vec![],
        };
        let mut requests = Vec::new();
        let outcome = Edit::Exclusions(edit).save(&previous, |request| {
            requests.push(request.action());
            if request.action() == Action::SetLearningExclusions {
                bail!("lost reply");
            }
            current(&Config {
                learning_excluded_apps: vec!["other.app".into()],
                ..font(21.0)
            })
        });
        assert_eq!(
            requests,
            [Action::SetLearningExclusions, Action::GetSettings]
        );
        let Outcome::ReadBack(Some((config, _)), notice) = outcome else {
            panic!()
        };
        assert_eq!(config.learning_excluded_apps, ["other.app"]);
        assert_eq!(config.font_size, 21.0);
        assert!(notice.contains("異なります"));
    }

    #[test]
    fn an_unverified_exclusion_removal_cannot_publish_the_old_list() {
        let previous = Config {
            learning_excluded_apps: vec!["example.app".into()],
            ..Config::default()
        };
        for acknowledged in [false, true] {
            let edit = LearningExclusionsEdit {
                previous: previous.learning_excluded_apps.clone(),
                apps: vec![],
            };
            let mut requests = Vec::new();
            let outcome = Edit::Exclusions(edit).save(&previous, |request| {
                requests.push(request.action());
                if request.action() == Action::SetLearningExclusions && acknowledged {
                    return current(&Config::default());
                }
                bail!("disconnected");
            });
            assert_eq!(
                requests,
                [Action::SetLearningExclusions, Action::GetSettings]
            );
            let Outcome::ReadBack(None, notice) = outcome else {
                panic!()
            };
            assert!(notice.contains("更新"));
        }
    }

    #[test]
    fn a_reply_refusing_a_request_is_distinct_from_an_empty_stream() {
        let mut response = Vec::new();
        kanade_ipc::send(
            &mut response,
            &Response {
                body: Some(response::Body::Failure(Failure::default())),
            },
        )
        .unwrap();
        let refused =
            crate::receive_management(&mut response.as_slice(), Action::SetSettings).unwrap();
        assert!(refused.is_none());
        assert!(crate::receive_management(&mut std::io::empty(), Action::SetSettings).is_err());
    }

    #[test]
    fn missing_learning_targets_are_reported_without_echoing_input() {
        let mut reply = Vec::new();
        kanade_ipc::send(
            &mut reply,
            &Response {
                body: Some(response::Body::Failure(Failure {
                    code: kanade_ipc::failure::Code::Stale as i32,
                })),
            },
        )
        .unwrap();
        for (action, expected) in [
            (Action::DeleteLearning, "learning record not found"),
            (Action::UnblockReading, "reading is not blocked"),
        ] {
            let error = crate::receive_management(&mut reply.as_slice(), action)
                .err()
                .unwrap();
            assert_eq!(error.to_string(), expected);
        }
    }
}

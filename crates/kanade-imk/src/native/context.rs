// SPDX-License-Identifier: MIT
use kanade_ipc::{Context, MAX_CONTEXT, Privacy};

/// Defer client callbacks until the field permits each lookup.
pub(super) fn input_context(
    secure: bool,
    app_id: impl FnOnce() -> String,
    privacy_for_app: impl FnOnce(&str) -> Privacy,
    read_before: impl FnOnce() -> Option<String>,
) -> Context {
    if secure {
        return Context {
            privacy: Privacy::Password as i32,
            ..Default::default()
        };
    }
    let app = app_id();
    let privacy = privacy_for_app(&app);
    let mut context = Context {
        privacy: privacy as i32,
        app,
        ..Default::default()
    };
    if privacy == Privacy::Normal
        && let Some(text) = read_before().filter(|s| s.len() <= MAX_CONTEXT)
    {
        context.preceding_text = text;
        context.surrounding_available = true;
    }
    context
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_input_skips_both_the_application_and_the_document() {
        let context = input_context(
            true,
            || panic!("unexpected application lookup"),
            |_| panic!("unexpected policy lookup"),
            || panic!("unexpected document read"),
        );
        assert_eq!(context.privacy(), Privacy::Password);
        assert!(context.app.is_empty());
        assert!(context.preceding_text.is_empty());
        assert!(!context.surrounding_available);
    }

    #[test]
    fn protected_applications_never_read_the_document() {
        for privacy in [Privacy::Private, Privacy::Unknown, Privacy::Password] {
            let context = input_context(
                false,
                || "org.example.Editor".into(),
                |_| privacy,
                || panic!("unexpected document read"),
            );
            assert_eq!(context.privacy(), privacy);
            assert_eq!(context.app, "org.example.Editor");
            assert!(context.preceding_text.is_empty());
            assert!(!context.surrounding_available);
        }
    }

    #[test]
    fn normal_input_keeps_only_available_text_within_the_byte_limit() {
        for (text, available) in [
            (None, false),
            (Some(String::new()), true),
            (Some("a".repeat(MAX_CONTEXT)), true),
            (Some("あ".repeat(MAX_CONTEXT / 3 + 1)), false),
        ] {
            let context = input_context(
                false,
                || "org.example.Editor".into(),
                |app| {
                    assert_eq!(app, "org.example.Editor");
                    Privacy::Normal
                },
                || text.clone(),
            );
            assert_eq!(context.privacy(), Privacy::Normal);
            assert_eq!(context.surrounding_available, available);
            if available {
                assert_eq!(context.preceding_text, text.unwrap());
            } else {
                assert!(context.preceding_text.is_empty());
            }
        }
    }
}

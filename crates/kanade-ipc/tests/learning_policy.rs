use kanade_ipc::{frontend::*, *};
use prost::Message;
use std::{cell::Cell, io, rc::Rc};

struct Wire {
    welcome: Welcome,
    open: Rc<Cell<bool>>,
    expected_context: Option<Context>,
}
impl Transport for Wire {
    fn exchange(&mut self, request: &Request) -> io::Result<Response> {
        let (revision, event_seq, context) = match &request.body {
            Some(request::Body::Hello(hello)) => {
                assert!((hello.min_version..=hello.max_version).contains(&self.welcome.version));
                return Ok(Response {
                    body: Some(response::Body::Welcome(self.welcome.clone())),
                });
            }
            Some(request::Body::Key(key)) => (key.revision, key.event_seq, &key.context),
            Some(request::Body::Restore(restore)) => {
                assert_eq!(restore.reading, "あ");
                (restore.revision, restore.event_seq, &restore.context)
            }
            _ => panic!("unexpected input request"),
        };
        assert_eq!(context, &self.expected_context);
        let reading = if event_seq == 1 { "あ" } else { "あい" };
        Ok(Response {
            body: Some(response::Body::Key(KeyReply {
                revision,
                event_seq,
                consumed: true,
                preedit: Some(Preedit {
                    segments: vec![Segment {
                        reading: reading.into(),
                        value: reading.into(),
                        ..Default::default()
                    }],
                    cursor_utf16: utf16_len(reading),
                }),
                ..Default::default()
            })),
        })
    }
    fn notify(&mut self, request: &Request) -> io::Result<()> {
        assert!(matches!(&request.body, Some(request::Body::Ack(ack)) if ack.applied));
        Ok(())
    }
    fn is_open(&mut self) -> bool {
        self.open.get()
    }
}
fn wire(policy: Option<LearningPolicy>, legacy: Vec<String>) -> Wire {
    Wire {
        welcome: Welcome {
            // Exercise the allowlist fallback with a pre-policy engine.
            version: if policy.is_some() {
                LIVE_VERSION
            } else {
                OLDEST_VERSION
            },
            connection: 1,
            learning_apps: legacy,
            learning_policy: policy,
            key_policy: None,
            space_event: 0,
        },
        open: Rc::new(Cell::new(true)),
        expected_context: None,
    }
}
fn policy(enabled: bool, excluded: &[&str]) -> Option<LearningPolicy> {
    Some(LearningPolicy {
        enabled,
        excluded_apps: excluded.iter().map(|v| (*v).into()).collect(),
    })
}
#[test]
fn all_known_apps_are_normal_except_exclusions_and_unknown_identities() {
    let client = Client::connect(wire(policy(true, &["com.example.Secret"]), vec![])).unwrap();
    for app in [
        "com.example.First",
        "com.example.Second",
        "com.apple.TextEdit",
    ] {
        assert_eq!(client.privacy_for_app(app), Privacy::Normal);
    }
    for app in [
        "com.example.Secret",
        "",
        " ",
        "com.example.Editor\n",
        " editor",
    ] {
        assert_eq!(client.privacy_for_app(app), Privacy::Unknown);
    }
    assert_eq!(client.privacy_for_app(&"x".repeat(257)), Privacy::Unknown);
    let disabled =
        Client::connect(wire(policy(false, &[]), vec!["com.example.First".into()])).unwrap();
    assert_eq!(
        disabled.privacy_for_app("com.example.First"),
        Privacy::Unknown
    );
}
/// An update moves many a Windows program to a folder named after its version.
#[cfg(windows)]
#[test]
fn an_exclusion_outlives_an_update_of_the_program() {
    let privacy = |excluded: &str| {
        let client = Client::connect(wire(policy(true, &[excluded]), vec![])).unwrap();
        client.privacy_for_app(r"C:\Apps\chat\app-4.36.9\chat.exe")
    };
    for excluded in [
        r"C:\Apps\chat\app-4.36.9\chat.exe",
        r"C:\Apps\chat\app-4.35.126\chat.exe",
        "chat.exe",
    ] {
        assert_eq!(privacy(excluded), Privacy::Unknown, "{excluded}");
    }
    for excluded in [r"C:\Apps\mail\app-4.36.9\chat.exe", "mail.exe"] {
        assert_eq!(privacy(excluded), Privacy::Normal, "{excluded}");
    }
    // The frontend runs in the application. An exclusion can also name the
    // program by the path that the system has for this process.
    let own = std::env::current_exe().unwrap();
    let own = own.file_name().unwrap().to_str().unwrap();
    assert_eq!(privacy(own), Privacy::Unknown);
}
#[cfg(not(windows))]
#[test]
fn an_exclusion_names_one_identity_in_full() {
    let excluded = ["com.example.Chat-1.2"];
    let client = Client::connect(wire(policy(true, &excluded), vec![])).unwrap();
    assert_eq!(client.privacy_for_app(excluded[0]), Privacy::Unknown);
    for app in ["com.example.Chat-1.3", "com.example.chat-1.2", "Chat-1.2"] {
        assert_eq!(client.privacy_for_app(app), Privacy::Normal, "{app}");
    }
}
/// The engine learns a choice as made in the field of the last key, unless
/// it is told what the field is now. Older engines cannot be told.
#[test]
fn an_older_engine_gets_no_choice_from_a_field_that_has_turned_private() {
    struct Doc(usize);
    impl Document for Doc {
        fn apply(&mut self, _: &KeyReply) -> bool {
            self.0 += 1;
            true
        }
        fn finish_reading(&mut self, _: &str) -> bool {
            unreachable!()
        }
    }
    use Privacy::{Normal, Password, Private, Unknown};
    for (version, typed, now, allowed) in [
        (SELECT_PRIVACY_VERSION, Normal, Private, true),
        (SELECT_PRIVACY_VERSION, Normal, Unknown, true),
        (SELECT_PRIVACY_VERSION, Normal, Password, false),
        (CONVERSION_KEYS_VERSION, Normal, Normal, true),
        (CONVERSION_KEYS_VERSION, Normal, Private, false),
        (CONVERSION_KEYS_VERSION, Normal, Unknown, false),
        (RESTORE_CURSOR_VERSION, Normal, Normal, true),
        (RESTORE_CURSOR_VERSION, Normal, Private, false),
        (RESTORE_CURSOR_VERSION, Normal, Unknown, false),
        // It already knows not to learn from this field.
        (RESTORE_CURSOR_VERSION, Private, Private, true),
        (RESTORE_CURSOR_VERSION, Private, Password, false),
    ] {
        let mut peer = wire(policy(true, &[]), vec![]);
        peer.welcome.version = version;
        let context = Context {
            app: "com.example.Editor".into(),
            privacy: typed as i32,
            ..Default::default()
        };
        peer.expected_context = Some(context.clone());
        let mut client = Client::connect(peer).unwrap();
        let mut document = Doc(0);
        let key = Key {
            text: "a".into(),
            ..Default::default()
        };
        assert!(client.key(key, context, false, &mut document));
        let case = format!("version {version}, {typed:?} to {now:?}");
        assert_eq!(client.may_select(false, now), allowed, "{case}");
        // A suggestion is for an ordinary field only.
        assert_eq!(client.may_select(true, now), now == Normal, "{case}");
        // The stand-in ends the test if it is asked for a refused choice.
        if !allowed {
            assert!(!client.select(CandidateHandle::default(), now, &mut document));
            assert!(client.is_connected() && !client.is_held(), "{case}");
            assert_eq!(document.0, 1);
        }
    }
}
#[test]
fn keys_and_restore_share_the_utf8_application_limit() {
    #[derive(Default)]
    struct Doc(Vec<String>);
    impl Document for Doc {
        fn apply(&mut self, reply: &KeyReply) -> bool {
            self.0.push(surface(reply.preedit.as_ref().unwrap()));
            true
        }
        fn finish_reading(&mut self, _: &str) -> bool {
            unreachable!()
        }
    }
    for (suffix, bytes, privacy) in [("", 256, Privacy::Normal), ("2", 257, Privacy::Unknown)] {
        let app = format!(r"C:\{}\input{suffix}.exe", "あ".repeat(81));
        assert_eq!(app.len(), bytes);
        // Even an optimistic caller must not send an oversized identity or its context.
        let context = Context {
            app,
            privacy: Privacy::Normal as i32,
            preceding_text: "前".into(),
            surrounding_available: true,
        };
        let peer = |connection| {
            let mut peer = wire(policy(true, &[]), vec![]);
            peer.welcome.connection = connection;
            peer.expected_context = Some(if privacy == Privacy::Normal {
                context.clone()
            } else {
                Context::default()
            });
            peer
        };
        let first = peer(1);
        let open = first.open.clone();
        let mut client = Client::connect(first).unwrap();
        assert_eq!(client.privacy_for_app(&context.app), privacy);
        let mut doc = Doc::default();
        let key = |text: &str| Key {
            text: text.into(),
            ..Default::default()
        };
        assert!(client.key(key("a"), context.clone(), false, &mut doc));
        open.set(false);
        assert!(client.needs_transport() && client.is_held());
        client.reattach(peer(2)).unwrap();
        assert!(client.key(key("i"), context, false, &mut doc));
        assert_eq!(doc.0, ["あ", "あ", "あい"]);
        assert!(!client.is_held());
    }
}
#[test]
fn older_engine_scope_never_becomes_all_apps() {
    let client = Client::connect(wire(None, vec!["com.apple.TextEdit".into()])).unwrap();
    assert_eq!(
        client.privacy_for_app("com.apple.TextEdit"),
        Privacy::Normal
    );
    assert_eq!(
        client.privacy_for_app("com.example.Editor"),
        Privacy::Unknown
    );
    let client = Client::connect(wire(None, vec![])).unwrap();
    assert_eq!(
        client.privacy_for_app("com.apple.TextEdit"),
        Privacy::Unknown
    );
}
#[test]
fn reconnect_adopts_new_exclusions_without_changing_legacy_scope() {
    let first = wire(policy(true, &[]), vec![]);
    let open = first.open.clone();
    let mut client = Client::connect(first).unwrap();
    assert_eq!(
        client.privacy_for_app("com.example.Secret"),
        Privacy::Normal
    );
    open.set(false);
    assert!(client.needs_transport());
    client
        .reattach(wire(policy(true, &["com.example.Secret"]), vec![]))
        .unwrap();
    assert_eq!(
        client.privacy_for_app("com.example.Secret"),
        Privacy::Unknown
    );
    assert_eq!(
        client.privacy_for_app("com.example.Editor"),
        Privacy::Normal
    );
}
#[test]
fn old_welcome_decoders_get_an_empty_allowlist() {
    #[derive(Clone, PartialEq, Message)]
    struct OldWelcome {
        #[prost(uint32, tag = "1")]
        version: u32,
        #[prost(uint64, tag = "2")]
        connection: u64,
        #[prost(string, repeated, tag = "3")]
        learning_apps: Vec<String>,
    }
    let bytes = wire(policy(true, &["com.example.Secret"]), vec![])
        .welcome
        .encode_to_vec();
    let old = OldWelcome::decode(bytes.as_slice()).unwrap();
    assert_eq!(old.connection, 1);
    assert!(old.learning_apps.is_empty());
}

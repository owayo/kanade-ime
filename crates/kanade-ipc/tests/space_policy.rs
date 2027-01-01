// SPDX-License-Identifier: MIT
//! Ownership of Space and physical keypad keys on a live input connection.
use kanade_ipc::{frontend::*, *};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    io,
    rc::Rc,
};

/// What the engine answers a key with.
#[derive(Clone, Copy)]
enum Answer {
    /// Nothing changes; the application types the key.
    Declined,
    /// The key is committed as a fullwidth space.
    Fullwidth,
    /// The key joins a composition.
    Composed,
    /// The exchange fails.
    Lost,
}
/// An engine that publishes one setting in its welcome and another, if it
/// was changed meanwhile, in each reply.
struct Engine {
    welcome: Option<bool>,
    keypad: KeypadPolicy,
    event: u64,
    replies: Option<bool>,
    answers: VecDeque<Answer>,
    /// Whether each key was sent as the application's own.
    passed: Rc<RefCell<Vec<bool>>>,
    acks: Rc<Cell<usize>>,
    open: Rc<Cell<bool>>,
}
impl Engine {
    fn new(welcome: Option<bool>, replies: Option<bool>, answers: &[Answer]) -> Self {
        Self {
            welcome,
            keypad: KeypadPolicy::Unsupported,
            event: 0,
            replies,
            answers: answers.iter().copied().collect(),
            passed: Rc::default(),
            acks: Rc::default(),
            open: Rc::new(Cell::new(true)),
        }
    }
    /// The same setting in the welcome and in every reply.
    fn steady(idle_space: Option<bool>, answers: &[Answer]) -> Self {
        Self::new(idle_space, idle_space, answers)
    }
}
impl Transport for Engine {
    fn exchange(&mut self, request: &Request) -> io::Result<Response> {
        let key = match request.body.as_ref() {
            Some(request::Body::Hello(hello)) => {
                return Ok(Response {
                    body: Some(response::Body::Welcome(Welcome {
                        version: negotiate(hello).expect("compatible input protocol"),
                        space_event: self.event,
                        connection: 1,
                        learning_apps: vec![],
                        learning_policy: None,
                        key_policy: self.welcome.map(|idle_space| KeyPolicySummary {
                            enabled: true,
                            idle_space,
                            keypad_policy: self.keypad as i32,
                            ..Default::default()
                        }),
                    })),
                });
            }
            Some(request::Body::Key(key)) => key,
            other => panic!("unexpected request: {other:?}"),
        };
        self.passed.borrow_mut().push(key.passed_through);
        let answer = self.answers.pop_front().expect("a key nobody expected");
        let (consumed, composed, committed) = match answer {
            Answer::Lost => return Err(io::ErrorKind::BrokenPipe.into()),
            Answer::Declined => (false, false, false),
            Answer::Fullwidth => (true, false, true),
            Answer::Composed => (true, true, false),
        };
        // A key the application owns never changes the document.
        assert!(!key.passed_through || !consumed);
        Ok(Response {
            body: Some(response::Body::Key(KeyReply {
                revision: Some(Revision {
                    composition: key.event_seq,
                    ..key.revision.unwrap()
                }),
                event_seq: key.event_seq,
                state_revision: key.event_seq,
                consumed,
                preedit: Some(Preedit {
                    segments: if composed {
                        vec![Segment {
                            reading: "か".into(),
                            value: "か".into(),
                            ..Default::default()
                        }]
                    } else {
                        vec![]
                    },
                    ..Default::default()
                }),
                commit: committed.then(|| Commit {
                    value: "\u{3000}".into(),
                    ..Default::default()
                }),
                candidates: None,
                key_policy: Some(KeyPolicySummary {
                    enabled: true,
                    composing: composed,
                    idle_space: self.replies.unwrap_or(false),
                    keypad_policy: self.keypad as i32,
                    ..Default::default()
                }),
            })),
        })
    }
    fn notify(&mut self, _: &Request) -> io::Result<()> {
        self.acks.set(self.acks.get() + 1);
        Ok(())
    }
    fn is_open(&mut self) -> bool {
        self.open.get()
    }
}
#[derive(Default)]
struct Doc {
    text: String,
    marked: String,
    edits: usize,
}
impl Document for Doc {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        let marked = reply.preedit.as_ref().map(surface).unwrap_or_default();
        if reply.commit.is_some() || marked != self.marked {
            self.edits += 1;
        }
        if let Some(commit) = &reply.commit {
            self.text.push_str(&commit.value);
        }
        self.marked = marked;
        true
    }
    fn finish_reading(&mut self, reading: &str) -> bool {
        self.text.push_str(reading);
        self.marked.clear();
        self.edits += 1;
        true
    }
}
fn space(modifiers: u32) -> Key {
    Key {
        special: SpecialKey::Space as i32,
        modifiers,
        ..Default::default()
    }
}
fn special(key: SpecialKey) -> Key {
    Key {
        special: key as i32,
        ..Default::default()
    }
}
fn letter(text: &str, modifiers: u32) -> Key {
    Key {
        text: text.into(),
        modifiers,
        ..Default::default()
    }
}
fn context(privacy: Privacy) -> Context {
    Context {
        privacy: privacy as i32,
        ..Default::default()
    }
}
/// What a frontend returns to its host: whether the input method took the key.
fn press(client: &mut Client<Engine>, doc: &mut Doc, key: Key) -> bool {
    client.deliver(key, context(Privacy::Normal), doc)
}

#[test]
fn only_unmodified_physical_keypad_characters_follow_the_keypad_policy() {
    for fallback in [KeypadFallback::AsText, KeypadFallback::ToApplication] {
        for mode in [
            KeypadPolicy::Unsupported,
            KeypadPolicy::PlatformDefault,
            KeypadPolicy::Compose,
            KeypadPolicy::Direct,
        ] {
            for composing in [false, true] {
                let policy = KeyPolicySummary {
                    enabled: true,
                    composing,
                    keypad_policy: mode as i32,
                    ..Default::default()
                };
                let owns = match mode {
                    KeypadPolicy::Unsupported | KeypadPolicy::PlatformDefault => {
                        fallback == KeypadFallback::AsText
                    }
                    KeypadPolicy::Compose => true,
                    KeypadPolicy::Direct => composing,
                };
                for c in "0123456789.+-*/=,".chars() {
                    let mut key = Key {
                        keypad: fallback as i32,
                        ..letter(&c.to_string(), 0)
                    };
                    assert_eq!(policy.would_consume(&key), owns);
                    for modifier in [MOD_SHIFT, MOD_CONTROL, MOD_ALT, MOD_META] {
                        key.modifiers = modifier;
                        let native_shift = modifier == MOD_SHIFT
                            && fallback == KeypadFallback::AsText
                            && matches!(
                                mode,
                                KeypadPolicy::Unsupported | KeypadPolicy::PlatformDefault
                            );
                        assert_eq!(policy.would_consume(&key), native_shift);
                    }
                }
                assert!(policy.would_consume(&letter("1", 0)));
                assert!(!policy.would_consume(&Key {
                    keypad: fallback as i32,
                    ..letter("q", 0)
                }));
            }
        }
    }
}

#[test]
fn first_key_after_a_change_or_downgrade_is_delivered_once_with_its_native_fallback() {
    for fallback in [KeypadFallback::AsText, KeypadFallback::ToApplication] {
        // The first new-engine key resolves an idle Direct -> Compose change
        // in that same exchange. Older peers get the original native route.
        for mode in [KeypadPolicy::Direct, KeypadPolicy::Unsupported] {
            let consumed = mode != KeypadPolicy::Unsupported || fallback == KeypadFallback::AsText;
            let mut peer = Engine::steady(
                Some(false),
                &[if consumed {
                    Answer::Composed
                } else {
                    Answer::Declined
                }],
            );
            peer.keypad = mode;
            let passed = peer.passed.clone();
            let acks = peer.acks.clone();
            let mut client = Client::connect(peer).unwrap();
            let key = Key {
                keypad: fallback as i32,
                ..letter("1", 0)
            };
            let mut doc = Doc::default();
            assert_eq!(client.key_policy().keypad_policy(), mode);
            assert_eq!(press(&mut client, &mut doc, key), consumed);
            assert_eq!(*passed.borrow(), [!consumed]);
            assert_eq!(acks.get(), 1);
            assert_eq!(doc.edits, usize::from(consumed));
        }
    }
}

#[test]
fn an_idle_space_is_owned_only_unmodified_and_only_while_the_setting_says_so() {
    const MODIFIERS: [u32; 4] = [MOD_SHIFT, MOD_CONTROL, MOD_ALT, MOD_META];
    for enabled in [false, true] {
        for composing in [false, true] {
            for idle_space in [false, true] {
                let policy = KeyPolicySummary {
                    enabled,
                    composing,
                    idle_space,
                    ..Default::default()
                };
                let case = format!("{policy:?}");
                // The plain key converts a composition, as before. With
                // nothing composed its owner is the setting.
                assert_eq!(
                    policy.would_consume(&space(0)),
                    enabled && (composing || idle_space),
                    "{case}"
                );
                // The setting never claims a modified Space. During a
                // composition the modified key keeps the meaning it had:
                // Shift+Space converts, Control and Alt reach the keymap.
                for modifiers in [MOD_SHIFT, MOD_CONTROL, MOD_ALT, MOD_SHIFT | MOD_CONTROL] {
                    assert_eq!(
                        policy.would_consume(&space(modifiers)),
                        enabled && composing,
                        "{case} {modifiers}"
                    );
                }
                // A chord with Command or the Windows key is the system's,
                // whatever is composed.
                for extra in [0, MOD_SHIFT, MOD_CONTROL, MOD_ALT] {
                    assert!(!policy.would_consume(&space(MOD_META | extra)), "{case}");
                }
                // The setting changes nothing for any other key.
                let before = KeyPolicySummary {
                    idle_space: false,
                    ..policy
                };
                for modifiers in [0].into_iter().chain(MODIFIERS) {
                    let keys = [
                        letter("a", modifiers),
                        letter("u", modifiers),
                        letter(",", modifiers),
                        letter("ｱ", modifiers),
                        Key {
                            modifiers,
                            ..special(SpecialKey::Enter)
                        },
                        Key {
                            modifiers,
                            ..special(SpecialKey::Backspace)
                        },
                        Key {
                            modifiers,
                            ..special(SpecialKey::Tab)
                        },
                    ];
                    for key in keys {
                        assert_eq!(
                            policy.would_consume(&key),
                            before.would_consume(&key),
                            "{case} {key:?}"
                        );
                    }
                }
            }
        }
    }
    // A space that arrives as text is not the physical key, and a key that
    // starts a composition is still one that types a visible character.
    assert!(!is_plain_space(&letter(" ", 0)));
    assert!(!is_plain_space(&letter("\u{3000}", 0)));
    assert!(!is_plain_space(&space(MOD_SHIFT)));
    assert!(is_plain_space(&space(0)));
    assert!(!starts_composition(&space(0)));
    assert!(!starts_composition(&letter(" ", 0)));
}

#[cfg(windows)]
#[test]
fn an_idle_windows_client_observes_a_setting_change_without_a_key_exchange() {
    let published = windows::SpacePublisher::create(false).unwrap();
    let mut engine = Engine::steady(Some(false), &[]);
    engine.event = published.id;
    let client = Client::connect(engine).unwrap();
    for wide in [false, true, false] {
        published.publish(wide);
        assert_eq!(client.would_consume(&space(0), Privacy::Normal), wide);
        assert!(!client.would_consume(&space(MOD_SHIFT), Privacy::Normal));
        assert!(!client.would_consume(&space(0), Privacy::Password));
    }
}

#[test]
fn the_welcome_decides_the_first_space_of_a_connection() {
    for (welcome, owned) in [(None, false), (Some(false), false), (Some(true), true)] {
        let client = Client::connect(Engine::steady(welcome, &[])).unwrap();
        for privacy in [Privacy::Normal, Privacy::Unknown, Privacy::Private] {
            assert_eq!(
                client.would_consume(&space(0), privacy),
                owned,
                "{welcome:?}"
            );
            assert!(!client.would_consume(&space(MOD_SHIFT), privacy));
            assert!(!client.would_consume(&space(MOD_META), privacy));
            // Letters start a composition whatever the setting.
            assert!(client.would_consume(&letter("a", 0), privacy));
        }
        // A password field never reaches the engine.
        assert!(!client.would_consume(&space(0), Privacy::Password));
        assert_eq!(client.key_policy().idle_space, owned);
    }
}

#[test]
fn older_wire_messages_keep_their_input_session_and_pass_an_idle_space() {
    use prost::Message;
    // The v3 input hello offered versions 1–3. Its welcome carried the
    // selected version and connection epoch; the first key reply carried
    // only the 'enabled' bit when there was no composition.
    let hello = Hello::decode(&[0x08, 1, 0x10, 3][..]).unwrap();
    assert!(!hello.management_only);
    assert_eq!(negotiate(&hello), Some(3));
    let welcome = Welcome::decode(&[0x08, 3, 0x10, 7][..]).unwrap();
    assert_eq!(welcome.connection, 7);
    assert!(welcome.key_policy.is_none() && welcome.space_event == 0);
    let policy = KeyPolicySummary::decode(&[0x10, 1][..]).unwrap();
    assert!(!policy.would_consume(&space(0)));
}

#[test]
fn a_halfwidth_space_reaches_the_application_once_and_the_document_never() {
    for welcome in [None, Some(false)] {
        let engine = Engine::steady(welcome, &[Answer::Declined; 3]);
        let (passed, acks) = (engine.passed.clone(), engine.acks.clone());
        let mut client = Client::connect(engine).unwrap();
        let mut doc = Doc::default();
        // Each press, including each repeat of a held key, is the
        // application's: it types one space per press.
        for _ in 0..3 {
            assert!(!press(&mut client, &mut doc, space(0)));
        }
        assert_eq!(*passed.borrow(), [welcome.is_none(); 3]);
        assert_eq!(acks.get(), 3);
        assert_eq!((doc.text.as_str(), doc.edits), ("", 0));
    }
}

#[test]
fn a_fullwidth_space_is_one_document_edit_and_never_reaches_the_application() {
    let engine = Engine::steady(Some(true), &[Answer::Fullwidth; 3]);
    let (passed, acks) = (engine.passed.clone(), engine.acks.clone());
    let mut client = Client::connect(engine).unwrap();
    let mut doc = Doc::default();
    for _ in 0..3 {
        assert!(press(&mut client, &mut doc, space(0)));
    }
    assert_eq!(*passed.borrow(), [false, false, false]);
    assert_eq!(acks.get(), 3);
    assert_eq!(doc.text, "\u{3000}\u{3000}\u{3000}");
    assert_eq!(doc.edits, 3);
}

#[test]
fn a_reading_is_converted_by_space_whatever_the_setting() {
    for setting in [None, Some(false), Some(true)] {
        let engine = Engine::steady(setting, &[Answer::Composed, Answer::Composed]);
        let passed = engine.passed.clone();
        let mut client = Client::connect(engine).unwrap();
        let mut doc = Doc::default();
        assert!(press(&mut client, &mut doc, letter("k", 0)));
        // The composition owns the key; the idle rule is not consulted.
        assert!(client.would_consume(&space(0), Privacy::Normal));
        assert!(client.would_consume(&space(MOD_SHIFT), Privacy::Normal));
        assert!(!client.would_consume(&space(MOD_META), Privacy::Normal));
        assert!(press(&mut client, &mut doc, space(0)));
        assert_eq!(*passed.borrow(), [false, false], "{setting:?}");
        assert!(doc.text.is_empty());
    }
}

#[test]
fn a_setting_made_fullwidth_meanwhile_takes_the_first_space_once() {
    // The connection was welcomed while the space was halfwidth. The engine
    // applies the new width in the exchange for the first physical key.
    let engine = Engine::new(
        Some(false),
        Some(true),
        &[Answer::Fullwidth, Answer::Fullwidth],
    );
    let (passed, acks) = (engine.passed.clone(), engine.acks.clone());
    let mut client = Client::connect(engine).unwrap();
    let mut doc = Doc::default();
    assert!(!client.would_consume(&space(0), Privacy::Normal));
    // The input method takes the key after all: the application types
    // nothing, and the document gets exactly one fullwidth space.
    assert!(press(&mut client, &mut doc, space(0)));
    assert_eq!(*passed.borrow(), [false]);
    assert_eq!((doc.text.as_str(), doc.edits), ("\u{3000}", 1));
    assert_eq!(acks.get(), 1);
    // From then on the key is the input method's at once.
    assert!(client.would_consume(&space(0), Privacy::Normal));
    assert!(press(&mut client, &mut doc, space(0)));
    assert_eq!(*passed.borrow(), [false, false]);
    assert_eq!((doc.text.as_str(), doc.edits), ("\u{3000}\u{3000}", 2));
}

#[test]
fn a_setting_made_halfwidth_meanwhile_leaves_the_first_space_to_the_application() {
    let engine = Engine::new(
        Some(true),
        Some(false),
        &[Answer::Declined, Answer::Declined],
    );
    let (passed, acks) = (engine.passed.clone(), engine.acks.clone());
    let mut client = Client::connect(engine).unwrap();
    let mut doc = Doc::default();
    assert!(client.would_consume(&space(0), Privacy::Normal));
    // The worker declines the key, so the application types its own space.
    // Nothing is inserted by the input method as well.
    assert!(!press(&mut client, &mut doc, space(0)));
    assert_eq!(*passed.borrow(), [false]);
    assert_eq!((doc.text.as_str(), doc.edits), ("", 0));
    assert!(!client.would_consume(&space(0), Privacy::Normal));
    assert!(!press(&mut client, &mut doc, space(0)));
    assert_eq!(*passed.borrow(), [false, false]);
    assert_eq!(acks.get(), 2);
    assert_eq!((doc.text.as_str(), doc.edits), ("", 0));
}

#[test]
fn changing_the_policy_never_claims_an_unrelated_key() {
    let engine = Engine::new(Some(false), Some(true), &[Answer::Declined; 4]);
    let passed = engine.passed.clone();
    let mut client = Client::connect(engine).unwrap();
    let mut doc = Doc::default();
    // These keys are the application's under either setting. The reply that
    // brings the new policy does not make them the input method's.
    assert!(!press(&mut client, &mut doc, special(SpecialKey::Enter)));
    assert!(client.key_policy().idle_space);
    assert!(!press(&mut client, &mut doc, space(MOD_SHIFT)));
    assert!(!press(&mut client, &mut doc, space(MOD_META)));
    assert!(!press(&mut client, &mut doc, letter("s", MOD_CONTROL)));
    assert_eq!(*passed.borrow(), [true, true, true, true]);
    assert_eq!((doc.text.as_str(), doc.edits), ("", 0));
}

#[test]
fn a_lost_exchange_never_sends_the_space_twice() {
    for welcome in [false, true] {
        let engine = Engine::new(Some(welcome), Some(true), &[Answer::Lost]);
        let passed = engine.passed.clone();
        let mut client = Client::connect(engine).unwrap();
        let mut doc = Doc::default();
        // With nothing composed the key goes to the application, as every
        // key does while the engine is away.
        assert!(!press(&mut client, &mut doc, space(0)));
        assert_eq!(passed.borrow().len(), 1);
        assert!(!client.is_connected());
        assert!(!client.would_consume(&space(0), Privacy::Normal));
        assert!(!press(&mut client, &mut doc, space(0)));
        assert_eq!(passed.borrow().len(), 1);
        assert_eq!((doc.text.as_str(), doc.edits), ("", 0));
    }
}

#[test]
fn a_new_connection_brings_the_setting_before_its_first_key() {
    let first = Engine::steady(Some(false), &[]);
    let open = first.open.clone();
    let mut client = Client::connect(first).unwrap();
    assert!(!client.would_consume(&space(0), Privacy::Normal));
    // The engine was restarted, or the frontend reconnects on a focus change.
    open.set(false);
    assert!(client.needs_transport());
    assert!(!client.would_consume(&space(0), Privacy::Normal));
    let second = Engine::steady(Some(true), &[Answer::Fullwidth]);
    let passed = second.passed.clone();
    let reopened = second.open.clone();
    client.reattach(second).unwrap();
    assert!(client.would_consume(&space(0), Privacy::Normal));
    let mut doc = Doc::default();
    assert!(press(&mut client, &mut doc, space(0)));
    assert_eq!(*passed.borrow(), [false]);
    assert_eq!(doc.text, "\u{3000}");
    // An engine from before the setting welcomes without it.
    reopened.set(false);
    assert!(client.needs_transport());
    client.reattach(Engine::steady(None, &[])).unwrap();
    assert!(!client.would_consume(&space(0), Privacy::Normal));
}

#[test]
fn a_password_field_and_a_held_composition_are_untouched_by_the_setting() {
    let engine = Engine::steady(Some(true), &[Answer::Composed, Answer::Lost]);
    let passed = engine.passed.clone();
    let mut client = Client::connect(engine).unwrap();
    let mut doc = Doc::default();
    // In a password field nothing is sent, and the connection is given up.
    let secret = Engine::steady(Some(true), &[]);
    let unsent = secret.passed.clone();
    let mut guarded = Client::connect(secret).unwrap();
    assert!(!guarded.deliver(space(0), context(Privacy::Password), &mut doc));
    assert!(unsent.borrow().is_empty());
    assert!(!guarded.is_connected());
    // A composition whose session was lost keeps the Space for itself: it
    // neither passes nor types a fullwidth space.
    assert!(press(&mut client, &mut doc, letter("k", 0)));
    assert!(press(&mut client, &mut doc, letter("a", 0)));
    assert!(client.is_held());
    assert!(client.would_consume(&space(0), Privacy::Normal));
    assert!(press(&mut client, &mut doc, space(0)));
    assert_eq!(passed.borrow().len(), 2);
    assert_eq!(doc.marked, "か");
    assert!(doc.text.is_empty());
}

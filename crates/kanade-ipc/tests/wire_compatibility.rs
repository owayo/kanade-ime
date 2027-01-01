// SPDX-License-Identifier: MIT
//! Editing protocol fields retained for older frontends.
use kanade_ipc::{
    KeyPolicySummary, KeyReply, Management, Request, Reset, Response, StoreState, request, response,
};
use prost::Message;

#[test]
fn legacy_reset_and_its_ack_keep_their_wire_format() {
    // Request.reset (5) contains Reset.context (1). Native clients now reconnect.
    let request = Request::decode(&[0x2a, 0x02, 0x08, 0x02][..]).unwrap();
    assert_eq!(
        request.body,
        Some(request::Body::Reset(Reset { context: 2 }))
    );
    let ack = Response {
        body: Some(response::Body::Ack(true)),
    };
    assert_eq!(ack.encode_to_vec(), [0x18, 0x01]);
}

#[test]
fn older_frontends_can_read_the_state_revision_and_learning_flag() {
    // Use the original field numbers independently of the generated bindings.
    #[derive(Clone, PartialEq, Message)]
    struct OldKeyReply {
        #[prost(uint64, tag = "3")]
        state_revision: u64,
        #[prost(message, optional, tag = "8")]
        key_policy: Option<OldKeyPolicy>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct OldKeyPolicy {
        #[prost(bool, tag = "3")]
        can_undo_learning: bool,
    }

    for can_undo_learning in [false, true] {
        let reply = KeyReply {
            state_revision: 1 << 32,
            key_policy: Some(KeyPolicySummary {
                can_undo_learning,
                idle_space: !can_undo_learning,
                ..Default::default()
            }),
            ..Default::default()
        };
        let old = OldKeyReply::decode(reply.encode_to_vec().as_slice()).unwrap();
        assert_eq!(old.state_revision, reply.state_revision);
        assert_eq!(old.key_policy.unwrap().can_undo_learning, can_undo_learning);
    }
}

#[test]
fn a_settings_program_and_an_engine_of_different_versions_understand_each_other() {
    #[derive(Clone, PartialEq, Message)]
    struct OldManagement {
        #[prost(string, tag = "1")]
        json: String,
        #[prost(int32, tag = "3")]
        learning: i32,
    }
    let reply = Management {
        json: "{}".into(),
        learning: StoreState::Read as i32,
        learning_save_failed: true,
        learning_journal_skipped: true,
        ..Default::default()
    };
    let old = OldManagement::decode(reply.encode_to_vec().as_slice()).unwrap();
    assert_eq!((old.json.as_str(), old.learning), ("{}", 1));
    // An engine from before these fields reports neither.
    let reply = Management::decode(old.encode_to_vec().as_slice()).unwrap();
    assert_eq!(reply.learning(), StoreState::Read);
    assert!(!reply.learning_save_failed && !reply.learning_journal_skipped);
    // The fields 9 and 10.
    let reply = Management::decode(&[0x48, 0x01][..]).unwrap();
    assert!(reply.learning_save_failed && !reply.learning_journal_skipped);
    let reply = Management::decode(&[0x50, 0x01][..]).unwrap();
    assert!(!reply.learning_save_failed && reply.learning_journal_skipped);
}

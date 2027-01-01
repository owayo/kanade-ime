// SPDX-License-Identifier: MIT
use kanade_ipc::diagnostics::Event;

/// Failures of admitted requests and of the engine serving them. Refusing a
/// new connection at capacity is expected in some of the load tests.
pub fn troubled(event: &str) -> bool {
    let name = event.split(' ').next().unwrap_or_default();
    name.starts_with("fatal-")
        || [
            Event::RequestRejected,
            Event::RequestExpiredInQueue,
            Event::RequestAbandonedByConnection,
            Event::ConnectionThreadFailed,
            Event::ListenerFailed,
            Event::SyncFailed,
            Event::Panicked,
            Event::RecoveredFromPanic,
        ]
        .iter()
        .any(|event| event.code() == name)
}

#[test]
fn failure_records_can_include_details() {
    assert!(troubled(Event::FatalListenerLost.code()));
    assert!(troubled(&format!(
        "{} request=key code=unavailable",
        Event::RequestRejected.code()
    )));
    assert!(!troubled(Event::RustCoreStarted.code()));
    assert!(!troubled(Event::ConnectionRefusedAtCapacity.code()));
}

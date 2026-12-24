//! Two complete CatGuards talking to each other over real loopback sockets.

mod support;

use catguard_app::platform::http::WinHttpTransport;
use catguard_core::coordinator::{Command, NewTarget, Snapshot};
use catguard_core::http_client::{HttpRequest, HttpTransport, Method};
use catguard_core::protection::ProtectionKind;
use catguard_core::url::Url;
use catguard_core::webhook::auth::SignedParts;
use std::time::{Duration, Instant, SystemTime};
use support::{SECRET, TestApp};
use uuid::Uuid;

fn is(kind: ProtectionKind) -> impl Fn(&Snapshot) -> bool {
    move |snapshot| snapshot.protection.kind() == kind
}

/// Returns the target's ID.
fn add_target(sender: &TestApp, receiver: &TestApp, secret: &str) -> Uuid {
    let target = NewTarget {
        name: "Receiver".to_owned(),
        base_url: receiver.address(),
        source_id: "manual-sender".to_owned(),
        secret: secret.to_owned(),
    };
    let added = sender
        .events()
        .ask(|reply| Command::AddTarget(target, reply));
    assert_eq!(added, Some(true));
    // The reply comes before the new state is published.
    sender.wait_for("adding the target", |snapshot| {
        !snapshot.webhooks.targets.is_empty()
    });
    sender.runtime.snapshot().webhooks.targets[0].target.id
}

/// Sends a signed guard request the way a script would.
fn post(receiver: &TestApp, body: &str) -> (u16, String) {
    let path = "/v1/guard";
    let parts = SignedParts {
        method: "POST",
        path,
        body: body.as_bytes(),
    };
    let request = HttpRequest {
        method: Method::Post,
        url: Url::parse(&receiver.address()).unwrap().with_path(path),
        headers: parts.signed_headers(SECRET, SystemTime::now()),
        body: body.as_bytes().to_vec(),
        timeout: Duration::from_secs(5),
        max_response_bytes: 4_096,
    };
    let response = WinHttpTransport::new().unwrap().send(&request).unwrap();
    (response.status, String::from_utf8(response.body).unwrap())
}

#[test]
fn manual_arm_guards_the_peer_until_it_is_bypassed() {
    let (sender, receiver) = (TestApp::start(), TestApp::start());
    add_target(&sender, &receiver, SECRET);
    sender.events().command(Command::ArmManually);
    receiver.wait_for("guarding", is(ProtectionKind::Guarded));
    assert_eq!(
        receiver.runtime.snapshot().active_remote_sources,
        ["manual-sender"]
    );
    sender.events().command(Command::BeginBypass);
    receiver.wait_for("releasing", is(ProtectionKind::InputActive));
}

#[test]
fn incoming_webhooks_are_not_passed_on() {
    let (first, second) = (TestApp::start(), TestApp::start());
    add_target(&first, &second, SECRET);
    add_target(&second, &first, SECRET);
    first.events().command(Command::ArmManually);
    second.wait_for("guarding", is(ProtectionKind::Guarded));
    // An echo would have arrived long before this.
    std::thread::sleep(Duration::from_millis(300));
    assert!(first.runtime.snapshot().active_remote_sources.is_empty());
}

#[test]
fn quitting_releases_the_peer_within_the_time_limit() {
    let (sender, receiver) = (TestApp::start(), TestApp::start());
    add_target(&sender, &receiver, SECRET);
    sender.events().command(Command::ArmManually);
    receiver.wait_for("guarding", is(ProtectionKind::Guarded));
    let started = Instant::now();
    sender.runtime.shutdown();
    assert!(started.elapsed() < Duration::from_secs(2));
    receiver.wait_for("releasing", is(ProtectionKind::InputActive));
}

#[test]
fn testing_a_target_reports_success_and_a_wrong_secret() {
    let (sender, receiver) = (TestApp::start(), TestApp::start());
    let id = add_target(&sender, &receiver, SECRET);
    sender.events().command(Command::TestTarget(id));
    sender.wait_for("the test", |snapshot| {
        snapshot.webhooks.status_message.as_deref()
            == Some("Connected to “Receiver” (windows 1.2.3, input_active).")
    });

    let stranger = TestApp::start();
    let id = add_target(&stranger, &receiver, "a-different-secret-entirely");
    stranger.events().command(Command::TestTarget(id));
    stranger.wait_for("the refusal", |snapshot| {
        snapshot.webhooks.operational_issue().is_some()
    });
    assert_eq!(
        receiver.runtime.snapshot().protection.kind(),
        ProtectionKind::InputActive
    );
}

#[test]
fn a_script_can_lease_bypass_and_force_the_guard() {
    let receiver = TestApp::start();
    let lease = r#"{"source":"script","action":"on","ttlSeconds":30}"#;
    let (status, body) = post(&receiver, lease);
    assert_eq!(status, 200);
    assert!(body.contains(r#""protection":"guarded""#), "{body}");
    receiver.events().command(Command::BeginBypass);
    receiver.wait_for("the bypass", is(ProtectionKind::Bypassed));
    assert!(
        post(&receiver, lease)
            .1
            .contains(r#""protection":"bypassed""#)
    );
    let force = r#"{"source":"script","action":"on","forceRearm":true}"#;
    assert!(
        post(&receiver, force)
            .1
            .contains(r#""protection":"guarded""#)
    );
    let off = r#"{"source":"script","action":"off"}"#;
    assert!(
        post(&receiver, off)
            .1
            .contains(r#""protection":"input_active""#)
    );
}

#[test]
fn moving_the_listener_and_back_works_immediately() {
    let receiver = TestApp::start();
    let on = r#"{"source":"script","action":"on"}"#;
    for enabled in [false, true, false, true] {
        let command = Command::SetIncomingWebhooksEnabled(enabled);
        receiver.events().command(command);
        receiver.wait_for("the switch", |snapshot| {
            snapshot.webhooks.listening == enabled
        });
    }
    assert_eq!(post(&receiver, on).0, 200);
    // Rotating the secret drops the source and refuses the old secret.
    let rotated = receiver.events().ask(Command::GenerateIncomingSecret);
    assert!(rotated.flatten().is_some());
    assert_eq!(post(&receiver, on).0, 401);
    receiver.wait_for("releasing", is(ProtectionKind::InputActive));
}

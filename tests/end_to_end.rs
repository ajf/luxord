//! End-to-end tests: the real client, poller, dispatcher and MQTT payload
//! builders driven against a simulated controller over **real sockets**.
//!
//! The unit tests use the in-process transport, which skips HTTP entirely.
//! These exist to cover what that cannot: request framing, the response with
//! no `Content-Length`, a connection per request, and the behaviour of the
//! whole stack when the controller misbehaves at the socket level.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use luxord::bridge::Dispatcher;
use luxord::client::{Client, ClientConfig, Executor};
use luxord::http::HttpClient;
use luxord::mqtt::{
    AdminAction, ColorGroups, Command, DeviceInfo, Topics, discovery_messages, parse_command,
    state_messages,
};
use luxord::sim::{Faults, Simulator, server};
use luxord::state::{PollConfig, Poller, Snapshot};
use luxord::transport::TcpTransport;
use luxord::types::{Generation, GroupNumber, Hue, Intensity, Saturation, ThemeIndex};
use tokio::net::TcpListener;
use tokio::sync::watch;

/// A controller on a real port, plus the whole daemon stack wired to it.
struct Harness {
    client: Client,
    dispatcher: Dispatcher,
    snapshots: watch::Receiver<Snapshot>,
    sim: Arc<Mutex<Simulator>>,
    address: String,
}

async fn harness_with(sim: Simulator) -> Harness {
    let sim = Arc::new(Mutex::new(sim));
    // Port 0: the OS picks a free one, so concurrent tests cannot collide.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("addr").to_string();
    tokio::spawn(server::serve(listener, Arc::clone(&sim)));

    let transport = TcpTransport::new(address.clone(), Duration::from_secs(3)).expect("client");
    let (executor, client) = Executor::new(transport, ClientConfig::default());
    tokio::spawn(executor.run());

    let (poller, snapshots) = Poller::new(client.clone(), PollConfig::default());
    poller.poll_all().await;
    let dispatcher = Dispatcher::new(
        client.clone(),
        snapshots.clone(),
        poller.sender(),
        poller.refresh_handle(),
    );

    Harness {
        client,
        dispatcher,
        snapshots,
        sim,
        address,
    }
}

async fn harness() -> Harness {
    harness_with(
        Simulator::new()
            .with_name("lxtwo-670908805")
            .with_groups(&[("Front Path", 1, 0, 0), ("Uplights", 2, 0, 0)]),
    )
    .await
}

fn group(n: u8) -> GroupNumber {
    GroupNumber::new(n).unwrap()
}

fn with_sim<R>(sim: &Arc<Mutex<Simulator>>, f: impl FnOnce(&mut Simulator) -> R) -> R {
    let mut guard = match sim.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    f(&mut guard)
}

#[tokio::test]
async fn reads_the_controller_over_real_http() {
    let h = harness().await;
    let identity = h.client.controller_name().await.expect("identity");
    assert_eq!(identity.name, "lxtwo-670908805");
    assert_eq!(identity.generation, Generation::LxTwo);

    let snapshot = h.snapshots.borrow().clone();
    assert!(snapshot.online);
    assert_eq!(snapshot.groups.len(), 2);
    assert_eq!(snapshot.palette.len(), 10);
    assert_eq!(snapshot.capabilities.as_ref().unwrap().theme_slots, 40);
}

#[tokio::test]
async fn a_get_of_a_json_path_404s_over_the_wire() {
    // The protocol is POST-only; this is the behaviour that proves it.
    let h = harness().await;
    let client = HttpClient::new(Duration::from_secs(3)).expect("client");
    let response = client
        .post_json(&h.address, "/ControllerName.json", "{}")
        .await
        .expect("post");
    assert_eq!(response.code, 200);

    // And the same path with GET, via a raw request.
    let raw = raw_get(&h.address, "/ControllerName.json").await;
    assert!(raw.starts_with("HTTP/1.1 404"), "{raw}");
    assert!(raw.contains("File not found"), "{raw}");
}

#[tokio::test]
async fn the_http_client_reads_a_body_delimited_only_by_connection_close() {
    // The claim in src/http.rs: the controller sends no Content-Length and no
    // Transfer-Encoding, and reqwest reads that correctly. Asserted here rather
    // than argued in a comment, because it is the premise behind using a client
    // crate at all.
    let h = harness().await;

    let raw = raw_post(&h.address, "/ControllerName.json", "{}").await;
    let headers = raw
        .split("\r\n\r\n")
        .next()
        .unwrap_or_default()
        .to_lowercase();
    assert!(!headers.contains("content-length"), "{raw}");
    assert!(!headers.contains("transfer-encoding"), "{raw}");

    // The same request through reqwest: the whole body arrives intact.
    let client = HttpClient::new(Duration::from_secs(3)).expect("client");
    let response = client
        .post_json(&h.address, "/ControllerName.json", "{}")
        .await
        .expect("post");
    assert_eq!(response.code, 200);
    assert!(response.body.trim().starts_with('{'), "{}", response.body);
    assert!(response.body.trim().ends_with('}'), "{}", response.body);
    assert!(
        response.body.contains("lxtwo-670908805"),
        "{}",
        response.body
    );
}

#[tokio::test]
async fn responses_carry_no_content_length() {
    // The reason this project has a hand-written HTTP client. If the simulator
    // ever starts sending a length, the client's read-to-EOF path stops being
    // covered and this test is the canary.
    let h = harness().await;
    let raw = raw_post(&h.address, "/ControllerName.json", "{}").await;
    let headers = raw
        .split("\r\n\r\n")
        .next()
        .unwrap_or_default()
        .to_lowercase();
    assert!(!headers.contains("content-length"), "{raw}");
    assert!(headers.contains("connection: close"), "{raw}");
    assert!(raw.contains(r#""Status":0"#), "{raw}");
}

#[tokio::test]
async fn suffix_dispatch_survives_the_round_trip() {
    let h = harness().await;
    let client = HttpClient::new(Duration::from_secs(3)).expect("client");
    let direct = client
        .post_json(&h.address, "/ControllerName.json", "{}")
        .await
        .expect("direct");
    let prefixed = client
        .post_json(&h.address, "/WhateverControllerName.json", "{}")
        .await
        .expect("prefixed");
    assert_eq!(direct.body, prefixed.body);

    let typo = client
        .post_json(&h.address, "/ControllerNameX.json", "{}")
        .await
        .expect("typo");
    assert!(typo.body.contains(r#""Status":1"#), "{}", typo.body);
}

#[tokio::test(start_paused = true)]
async fn a_light_command_from_mqtt_reaches_the_controller() {
    let h = harness().await;
    let topics = Topics::new("luxor", "homeassistant", "luxor_test");

    let command = parse_command(
        &topics,
        "luxor/luxor_test/group/1/set",
        r#"{"state":"ON","brightness":128,"color":{"h":120.0,"s":100.0}}"#,
    )
    .expect("parse");
    h.dispatcher.apply(command).await.expect("apply");

    with_sim(&h.sim, |sim| {
        assert_eq!(sim.group_intensity(1), Some(50));
        // Group 1's reserved slot, and group 5 of the factory palette already
        // held (120,100) — so it is reused and nothing was written.
        assert_eq!(sim.group_color(1), Some(5));
        assert_eq!(sim.group_name(1), Some("Front Path"));
    });
}

#[tokio::test(start_paused = true)]
async fn the_published_state_round_trips_back_through_home_assistant() {
    let h = harness().await;
    let topics = Topics::new("luxor", "homeassistant", "luxor_test");
    let color_groups = ColorGroups::from_numbers([group(1)]);

    // Drive a change in, poll, and check the payload HA would receive.
    h.dispatcher
        .apply(Command::SetGroup {
            group: group(1),
            on: Some(true),
            intensity: Some(Intensity::new(75).unwrap()),
            color: Some((Hue::new(300).unwrap(), Saturation::new(60).unwrap())),
            wheel: None,
        })
        .await
        .expect("apply");

    let (poller, snapshots) = Poller::new(h.client.clone(), PollConfig::default());
    poller.poll_all().await;
    let snapshot = snapshots.borrow().clone();

    let messages = state_messages(
        &snapshot,
        &topics,
        &color_groups,
        ThemeIndex::new(0).unwrap(),
    );
    let state = messages
        .iter()
        .find(|message| message.topic.ends_with("group/1/state"))
        .expect("group 1 state");
    let payload: serde_json::Value = serde_json::from_str(&state.payload).expect("json");
    assert_eq!(payload["state"], "ON");
    assert_eq!(payload["brightness"], 191); // 75% of 255
    assert_eq!(payload["color"]["h"], 300.0);
    assert_eq!(payload["color"]["s"], 60.0);
}

#[tokio::test]
async fn discovery_announces_every_entity_a_fresh_controller_needs() {
    let h = harness().await;
    let topics = Topics::new("luxor", "homeassistant", "luxor_test");
    let device = DeviceInfo {
        node_id: "luxor_test".to_string(),
        display_name: "Landscape Lighting".to_string(),
        controller_name: "lxtwo-670908805".to_string(),
        generation: Generation::LxTwo,
    };
    let snapshot = h.snapshots.borrow().clone();
    let messages = discovery_messages(
        &snapshot,
        &topics,
        &device,
        &ColorGroups::from_numbers([group(1)]),
    );

    let topics_seen: Vec<&str> = messages.iter().map(|m| m.topic.as_str()).collect();
    for expected in [
        "homeassistant/light/luxor_test/group_1/config",
        "homeassistant/light/luxor_test/group_2/config",
        "homeassistant/select/luxor_test/theme/config",
        "homeassistant/button/luxor_test/illuminate_all/config",
        "homeassistant/button/luxor_test/extinguish_all/config",
        "homeassistant/button/luxor_test/save_to_theme/config",
        "homeassistant/number/luxor_test/save_target/config",
        "homeassistant/switch/luxor_test/flash_lights/config",
        "homeassistant/binary_sensor/luxor_test/themes_restricted/config",
    ] {
        assert!(topics_seen.contains(&expected), "missing {expected}");
    }
    // Every payload must be valid JSON, or HA silently ignores the entity.
    for message in &messages {
        serde_json::from_str::<serde_json::Value>(&message.payload)
            .unwrap_or_else(|error| panic!("{}: {error}", message.topic));
    }
}

#[tokio::test(start_paused = true)]
async fn a_theme_survives_a_save_and_reactivation() {
    // The durability path from protocol §6.1: set live state, save it into a
    // theme, disturb the lights, reactivate, and the saved state comes back.
    let h = harness().await;

    h.client
        .illuminate_group(group(1), Intensity::new(35).unwrap())
        .await
        .expect("set group 1");
    h.dispatcher
        .apply(Command::Admin(AdminAction::SaveToTheme {
            theme: 5,
            groups: None,
        }))
        .await
        .expect("save");

    h.client.extinguish_all().await.expect("all off");
    with_sim(&h.sim, |sim| assert_eq!(sim.group_intensity(1), Some(0)));

    h.client
        .illuminate_theme(ThemeIndex::new(5).unwrap(), true)
        .await
        .expect("activate");
    with_sim(&h.sim, |sim| assert_eq!(sim.group_intensity(1), Some(35)));
}

#[tokio::test(start_paused = true)]
async fn the_daemon_keeps_working_through_dropped_connections() {
    // Every third request vanishes at the socket level, as a Wi-Fi controller
    // in power-save does. Reads retry; the daemon stays online.
    let h = harness_with(
        Simulator::new()
            .with_groups(&[("Front", 1, 0, 0)])
            .with_faults(Faults {
                drop_every_nth: Some(3),
                ..Faults::default()
            }),
    )
    .await;

    let (poller, snapshots) = Poller::new(h.client.clone(), PollConfig::default());
    for _ in 0..6 {
        poller.poll_fast().await;
    }
    assert!(
        snapshots.borrow().online,
        "an intermittent controller is not an outage"
    );
}

#[tokio::test]
async fn an_unreachable_controller_is_reported_not_fatal() {
    // Nothing listening: the stack must come up, mark itself down, and keep
    // serving a snapshot rather than panicking or exiting.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("addr").to_string();
    drop(listener);

    let transport = TcpTransport::new(address, Duration::from_millis(200)).expect("client");
    let (executor, client) = Executor::new(transport, ClientConfig::default());
    tokio::spawn(executor.run());
    let (poller, snapshots) = Poller::new(client.clone(), PollConfig::default());

    for _ in 0..4 {
        poller.poll_all().await;
    }
    let snapshot = snapshots.borrow().clone();
    assert!(!snapshot.online);
    assert!(snapshot.poll_failures >= 3);
    assert!(snapshot.groups.is_empty());

    // And the exporter still renders.
    let body = luxord::metrics::render(&snapshot, &client.stats());
    assert!(body.contains("luxor_up 0\n"));
}

#[tokio::test]
async fn a_zd_controller_works_end_to_end_without_colour() {
    let h = harness_with(Simulator::zd().with_groups(&[("Path", 1, 50, 0)])).await;
    let snapshot = h.snapshots.borrow().clone();
    assert!(snapshot.online);
    assert!(snapshot.palette.is_empty());
    let caps = snapshot.capabilities.as_ref().expect("caps");
    assert!(!caps.color);
    assert_eq!(caps.theme_slots, 26);
    assert_eq!(caps.identity.generation, Generation::Zd);

    // The long-spelling group list parsed correctly over the wire.
    assert_eq!(snapshot.groups[0].intensity, Intensity::new(50).unwrap());
}

#[tokio::test(start_paused = true)]
async fn colour_changes_never_disturb_a_neighbouring_group() {
    let h = harness().await;
    for (number, hue) in [(1u8, 10u16), (2, 200)] {
        h.dispatcher
            .apply(Command::SetGroup {
                group: group(number),
                on: Some(true),
                intensity: Some(Intensity::new(80).unwrap()),
                color: Some((Hue::new(hue).unwrap(), Saturation::new(95).unwrap())),
                wheel: None,
            })
            .await
            .expect("apply");
    }

    with_sim(&h.sim, |sim| {
        assert_eq!(sim.group_color(1), Some(250));
        assert_eq!(sim.group_color(2), Some(249));
        assert_eq!(sim.palette_entry(250), Some((10, 95)));
        assert_eq!(sim.palette_entry(249), Some((200, 95)));
        // Factory presets untouched.
        assert_eq!(sim.palette_entry(4), Some((0, 100)));
        assert_eq!(sim.group_name(1), Some("Front Path"));
        assert_eq!(sim.group_name(2), Some("Uplights"));
    });
}

// -- raw request helpers -------------------------------------------------

async fn raw_post(address: &str, path: &str, body: &str) -> String {
    raw(
        address,
        &format!(
            "POST {path} HTTP/1.1\r\nHost: {address}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .await
}

async fn raw_get(address: &str, path: &str) -> String {
    raw(
        address,
        &format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"),
    )
    .await
}

async fn raw(address: &str, request: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("read");
    String::from_utf8_lossy(&response).into_owned()
}

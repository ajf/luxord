//! MQTT bridge and Home Assistant discovery (design §7).
//!
//! Home Assistant needs only its core `mqtt` integration: every entity is
//! announced with MQTT Discovery, so there is no custom component to hand-copy
//! into a config directory and no HACS involvement.
//!
//! The payload builders and the command parser are pure functions over a
//! [`Snapshot`], which is what makes them testable without a broker. The
//! runtime [`Bridge`] is the only part that needs one.
//!
//! Two Luxor-specific decisions show up in the entity model:
//!
//! - **Colour capability is declared, not discovered.** The protocol cannot
//!   report which fixtures have colour boards, so colour-capable groups come
//!   from configuration.
//! - **There are no schedule entities.** The controller exposes no schedule,
//!   program or clock API (protocol §6.1); the facepack owns the calendar.
//!   Scheduling belongs in Home Assistant automations driving these entities,
//!   and the `save_to_theme` command is what makes a change survive the
//!   facepack's next programmed event.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::schedule::{ScheduleTarget, Trigger};
use crate::state::Snapshot;
use crate::types::{
    ColorRef, Generation, GroupNumber, Hue, Intensity, Name, Saturation, ThemeIndex,
};

/// Topic layout. Everything hangs off a prefix plus a node id, so two
/// controllers can share a broker.
#[derive(Debug, Clone)]
pub struct Topics {
    pub prefix: String,
    pub discovery_prefix: String,
    pub node_id: String,
}

impl Topics {
    pub fn new(
        prefix: impl Into<String>,
        discovery_prefix: impl Into<String>,
        node_id: impl Into<String>,
    ) -> Self {
        Self {
            prefix: prefix.into(),
            discovery_prefix: discovery_prefix.into(),
            node_id: node_id.into(),
        }
    }

    fn base(&self) -> String {
        format!("{}/{}", self.prefix, self.node_id)
    }

    pub fn availability(&self) -> String {
        format!("{}/availability", self.base())
    }

    pub fn group_state(&self, group: GroupNumber) -> String {
        format!("{}/group/{}/state", self.base(), group.get())
    }

    pub fn group_command(&self, group: GroupNumber) -> String {
        format!("{}/group/{}/set", self.base(), group.get())
    }

    pub fn theme_state(&self) -> String {
        format!("{}/theme/state", self.base())
    }

    pub fn theme_command(&self) -> String {
        format!("{}/theme/set", self.base())
    }

    pub fn scene_command(&self, index: ThemeIndex) -> String {
        format!("{}/theme/{}/activate", self.base(), index.get())
    }

    pub fn flash_state(&self) -> String {
        format!("{}/flash/state", self.base())
    }

    pub fn flash_command(&self) -> String {
        format!("{}/flash/set", self.base())
    }

    pub fn button_command(&self, action: &str) -> String {
        format!("{}/command/{}", self.base(), action)
    }

    pub fn save_target_state(&self) -> String {
        format!("{}/save_target/state", self.base())
    }

    pub fn save_target_command(&self) -> String {
        format!("{}/save_target/set", self.base())
    }

    pub fn diagnostics(&self) -> String {
        format!("{}/diagnostics", self.base())
    }

    /// Schedule state: the controller's clock, sunrise/sunset, and every
    /// program, as JSON attributes.
    pub fn schedule(&self) -> String {
        format!("{}/schedule", self.base())
    }

    /// The JSON command channel for structural operations — group and theme
    /// CRUD, palette writes, fixture assignment. Entities for twenty rarely
    /// used admin actions would clutter Home Assistant; a documented command
    /// topic an automation or script publishes to does not.
    pub fn admin_command(&self) -> String {
        format!("{}/admin", self.base())
    }

    pub fn admin_result(&self) -> String {
        format!("{}/admin/result", self.base())
    }

    /// Every topic the bridge must subscribe to. Wildcards keep the
    /// subscription set constant as groups come and go.
    pub fn subscriptions(&self) -> Vec<String> {
        vec![
            format!("{}/group/+/set", self.base()),
            self.theme_command(),
            format!("{}/theme/+/activate", self.base()),
            self.flash_command(),
            format!("{}/command/+", self.base()),
            self.save_target_command(),
            self.admin_command(),
            // Home Assistant's birth message: it means HA restarted and has
            // forgotten every non-retained entity, so discovery is republished.
            format!("{}/status", self.discovery_prefix),
        ]
    }

    fn discovery_topic(&self, component: &str, object_id: &str) -> String {
        format!(
            "{}/{}/{}/{}/config",
            self.discovery_prefix, component, self.node_id, object_id
        )
    }

    pub fn ha_status(&self) -> String {
        format!("{}/status", self.discovery_prefix)
    }
}

/// The `Off` option in the theme select. Not a theme name; chosen because the
/// controller has no "no theme" state to report and HA selects need a value.
pub const THEME_OFF: &str = "Off";

/// Colour-wheel effect names, matching the controller's CW1..CW10.
pub fn wheel_effect_names() -> Vec<String> {
    (1..=10).map(|n| format!("CW{n}")).collect()
}

fn wheel_from_effect(effect: &str) -> Option<u8> {
    effect
        .strip_prefix("CW")
        .and_then(|n| n.parse::<u8>().ok())
        .filter(|n| (1..=10).contains(n))
}

fn effect_from_color(color: ColorRef) -> Option<String> {
    match color {
        ColorRef::Wheel(n) => Some(format!("CW{n}")),
        _ => None,
    }
}

/// Which groups the operator has declared colour-capable.
///
/// The API cannot tell us (protocol §3.3), so this comes from configuration.
/// An empty set with a colour-capable controller means "treat every group as
/// brightness-only", which is the safe default: offering a colour picker for a
/// monochrome fixture produces silent no-ops.
#[derive(Debug, Clone, Default)]
pub struct ColorGroups(BTreeSet<u8>);

impl ColorGroups {
    pub fn from_numbers(numbers: impl IntoIterator<Item = GroupNumber>) -> Self {
        Self(numbers.into_iter().map(|group| group.get()).collect())
    }

    pub fn contains(&self, group: GroupNumber) -> bool {
        self.0.contains(&group.get())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Identity for the Home Assistant device registry.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub node_id: String,
    pub display_name: String,
    pub controller_name: String,
    pub generation: Generation,
}

impl DeviceInfo {
    fn payload(&self) -> Value {
        json!({
            "identifiers": [self.node_id],
            "name": self.display_name,
            "manufacturer": "FX Luminaire",
            "model": match self.generation {
                Generation::Zd => "Luxor ZD",
                Generation::Zdc => "Luxor ZDC",
                Generation::LxTwo => "Luxor 2",
                Generation::Unknown => "Luxor",
            },
            // Deliberately not a version string: no method reports firmware
            // (protocol §6.2), and inventing one would be worse than saying so.
            "sw_version": "firmware not reported by the API",
            "serial_number": self.controller_name,
        })
    }
}

/// One MQTT publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub topic: String,
    pub payload: String,
    pub retain: bool,
}

impl Message {
    fn retained(topic: String, payload: String) -> Self {
        Self {
            topic,
            payload,
            retain: true,
        }
    }

    fn transient(topic: String, payload: String) -> Self {
        Self {
            topic,
            payload,
            retain: false,
        }
    }
}

/// Build every discovery payload for the current snapshot.
///
/// Retained, so Home Assistant finds the entities whenever it starts, and
/// republished on HA's birth message.
pub fn discovery_messages(
    snapshot: &Snapshot,
    topics: &Topics,
    device: &DeviceInfo,
    color_groups: &ColorGroups,
) -> Vec<Message> {
    let mut messages = Vec::new();
    let device_payload = device.payload();
    let availability = json!([{ "topic": topics.availability() }]);
    let supports_wheels = snapshot
        .capabilities
        .as_ref()
        .is_some_and(|caps| caps.color_wheels);

    for group in &snapshot.groups {
        let object_id = format!("group_{}", group.number.get());
        let colored = color_groups.contains(group.number);
        let mut config = json!({
            "schema": "json",
            "name": group.name.as_str(),
            "unique_id": format!("{}_{}", device.node_id, object_id),
            "object_id": format!("{}_{}", device.node_id, object_id),
            "state_topic": topics.group_state(group.number),
            "command_topic": topics.group_command(group.number),
            "availability": availability,
            "device": device_payload,
            "brightness": true,
            "brightness_scale": 255,
            "supported_color_modes": if colored { vec!["hs"] } else { vec!["brightness"] },
            "optimistic": false,
        });
        if colored && supports_wheels {
            config["effect"] = json!(true);
            config["effect_list"] = json!(wheel_effect_names());
        }
        messages.push(Message::retained(
            topics.discovery_topic("light", &object_id),
            config.to_string(),
        ));
    }

    // Theme selector: Off plus every theme the controller reports.
    let mut options = vec![THEME_OFF.to_string()];
    options.extend(snapshot.themes.iter().map(|theme| theme.name.to_string()));
    messages.push(Message::retained(
        topics.discovery_topic("select", "theme"),
        json!({
            "name": "Theme",
            "unique_id": format!("{}_theme", device.node_id),
            "state_topic": topics.theme_state(),
            "command_topic": topics.theme_command(),
            "options": options,
            "availability": availability,
            "device": device_payload,
        })
        .to_string(),
    ));

    // Each theme also as a scene, so automations can activate one directly
    // without round-tripping through the select's option names.
    for theme in &snapshot.themes {
        let object_id = format!("theme_{}", theme.index.get());
        messages.push(Message::retained(
            topics.discovery_topic("scene", &object_id),
            json!({
                "name": format!("Theme: {}", theme.name),
                "unique_id": format!("{}_{}", device.node_id, object_id),
                "command_topic": topics.scene_command(theme.index),
                "payload_on": "ON",
                "availability": availability,
                "device": device_payload,
            })
            .to_string(),
        ));
    }

    // Buttons. "All on" is named for what it does — 75 %, not full.
    for (object_id, name) in [
        ("illuminate_all", "All lights on (75%)"),
        ("extinguish_all", "All lights off"),
        ("refresh", "Refresh from controller"),
    ] {
        messages.push(Message::retained(
            topics.discovery_topic("button", object_id),
            json!({
                "name": name,
                "unique_id": format!("{}_{}", device.node_id, object_id),
                "command_topic": topics.button_command(object_id),
                "payload_press": "PRESS",
                "availability": availability,
                "device": device_payload,
            })
            .to_string(),
        ));
    }

    // Fixture-assignment mode. Diagnostic, because leaving it on makes the
    // group list lie (protocol §4.6).
    messages.push(Message::retained(
        topics.discovery_topic("switch", "flash_lights"),
        json!({
            "name": "Fixture assignment mode",
            "unique_id": format!("{}_flash_lights", device.node_id),
            "state_topic": topics.flash_state(),
            "command_topic": topics.flash_command(),
            "payload_on": "ON",
            "payload_off": "OFF",
            "entity_category": "config",
            "availability": availability,
            "device": device_payload,
        })
        .to_string(),
    ));

    // Which theme "save current state" writes to.
    let slots = snapshot
        .capabilities
        .as_ref()
        .map_or(u16::from(ThemeIndex::MAX_KNOWN) + 1, |caps| {
            u16::from(caps.theme_slots)
        });
    messages.push(Message::retained(
        topics.discovery_topic("number", "save_target"),
        json!({
            "name": "Save-to-theme target",
            "unique_id": format!("{}_save_target", device.node_id),
            "state_topic": topics.save_target_state(),
            "command_topic": topics.save_target_command(),
            "min": 0,
            "max": slots.saturating_sub(1),
            "step": 1,
            "mode": "box",
            "entity_category": "config",
            "availability": availability,
            "device": device_payload,
        })
        .to_string(),
    ));
    messages.push(Message::retained(
        topics.discovery_topic("button", "save_to_theme"),
        json!({
            "name": "Save current state to theme",
            "unique_id": format!("{}_save_to_theme", device.node_id),
            "command_topic": topics.button_command("save_to_theme"),
            "payload_press": "PRESS",
            "entity_category": "config",
            "availability": availability,
            "device": device_payload,
        })
        .to_string(),
    ));

    // Diagnostics, all off one JSON topic.
    let diagnostics: [(&str, &str, Option<&str>); 5] = [
        ("controller", "Controller", None),
        ("generation", "Generation", None),
        ("theme_slots", "Theme slots", None),
        ("poll_failures", "Poll failures", Some("total")),
        ("rssi", "Signal strength", Some("dBm")),
    ];
    for (key, name, unit) in diagnostics {
        let mut config = json!({
            "name": name,
            "unique_id": format!("{}_{}", device.node_id, key),
            "state_topic": topics.diagnostics(),
            "value_template": format!("{{{{ value_json.{key} }}}}"),
            "entity_category": "diagnostic",
            "availability": availability,
            "device": device_payload,
        });
        if let Some(unit) = unit {
            config["unit_of_measurement"] = json!(unit);
            if key == "rssi" {
                config["device_class"] = json!("signal_strength");
                config["state_class"] = json!("measurement");
            } else {
                config["state_class"] = json!("total_increasing");
            }
        }
        messages.push(Message::retained(
            topics.discovery_topic("sensor", key),
            config.to_string(),
        ));
    }

    // Scheduling. Read-only in Home Assistant by design: the facepack's
    // programs are what actually run the installation, and the write shape is
    // inferred rather than confirmed (protocol §4.7).
    if snapshot
        .capabilities
        .as_ref()
        .is_some_and(|caps| caps.schedules)
    {
        messages.push(Message::retained(
            topics.discovery_topic("sensor", "schedule_programs"),
            json!({
                "name": "Schedule programs",
                "unique_id": format!("{}_schedule_programs", device.node_id),
                "state_topic": topics.schedule(),
                "value_template": "{{ value_json.programs | count }}",
                "json_attributes_topic": topics.schedule(),
                "icon": "mdi:calendar-clock",
                "entity_category": "diagnostic",
                "availability": availability,
                "device": device_payload,
            })
            .to_string(),
        ));
    }

    if snapshot
        .capabilities
        .as_ref()
        .is_some_and(|caps| caps.clock)
    {
        for (key, name, template, icon, extra) in [
            (
                "controller_clock",
                "Controller clock",
                "{{ value_json.clock }}",
                "mdi:clock-outline",
                None,
            ),
            (
                "sunrise",
                "Sunrise",
                "{{ value_json.sunrise }}",
                "mdi:weather-sunset-up",
                None,
            ),
            (
                "sunset",
                "Sunset",
                "{{ value_json.sunset }}",
                "mdi:weather-sunset-down",
                None,
            ),
            (
                "clock_skew",
                "Clock drift",
                "{{ value_json.clock_skew_seconds }}",
                "mdi:clock-alert-outline",
                Some("s"),
            ),
        ] {
            let mut config = json!({
                "name": name,
                "unique_id": format!("{}_{}", device.node_id, key),
                "state_topic": topics.schedule(),
                "value_template": template,
                "icon": icon,
                "entity_category": "diagnostic",
                "availability": availability,
                "device": device_payload,
            });
            if let Some(unit) = extra {
                config["unit_of_measurement"] = json!(unit);
                config["state_class"] = json!("measurement");
            }
            messages.push(Message::retained(
                topics.discovery_topic("sensor", key),
                config.to_string(),
            ));
        }
    }

    messages.push(Message::retained(
        topics.discovery_topic("binary_sensor", "themes_restricted"),
        json!({
            "name": "Theme editing restricted",
            "unique_id": format!("{}_themes_restricted", device.node_id),
            "state_topic": topics.diagnostics(),
            "value_template": "{{ 'ON' if value_json.themes_restricted else 'OFF' }}",
            "payload_on": "ON",
            "payload_off": "OFF",
            "entity_category": "diagnostic",
            "availability": availability,
            "device": device_payload,
        })
        .to_string(),
    ));

    messages
}

/// Build the state payloads for the current snapshot.
pub fn state_messages(
    snapshot: &Snapshot,
    topics: &Topics,
    color_groups: &ColorGroups,
    save_target: ThemeIndex,
) -> Vec<Message> {
    let mut messages = Vec::new();

    for group in &snapshot.groups {
        let mut payload = json!({
            "state": if group.is_on() { "ON" } else { "OFF" },
            "brightness": group.intensity.to_ha_brightness(),
        });

        if color_groups.contains(group.number) {
            // Only claim a colour mode when the colour is actually known: a
            // wheel or a DMX group has no hue/saturation to report, and
            // inventing one would show the wrong swatch in the UI.
            if let Some(entry) = snapshot.group_color(group.number) {
                payload["color_mode"] = json!("hs");
                payload["color"] = json!({
                    "h": f64::from(entry.hue.get()),
                    "s": f64::from(entry.saturation.get()),
                });
            }
            if let Some(effect) = effect_from_color(group.color) {
                payload["effect"] = json!(effect);
            }
        }

        messages.push(Message::retained(
            topics.group_state(group.number),
            payload.to_string(),
        ));
    }

    let theme_name = snapshot
        .active_theme
        .and_then(|index| snapshot.theme(index))
        .map_or(THEME_OFF.to_string(), |theme| theme.name.to_string());
    messages.push(Message::retained(topics.theme_state(), theme_name));

    messages.push(Message::retained(
        topics.save_target_state(),
        save_target.get().to_string(),
    ));

    let diagnostics = json!({
        "controller": snapshot
            .capabilities
            .as_ref()
            .map_or("unknown".to_string(), |caps| caps.identity.name.clone()),
        "generation": snapshot
            .capabilities
            .as_ref()
            .map_or("unknown", |caps| caps.identity.generation.as_str()),
        "theme_slots": snapshot.capabilities.as_ref().map_or(0, |caps| caps.theme_slots),
        "themes_restricted": snapshot.themes_restricted,
        "poll_failures": snapshot.poll_failures,
        "rssi": snapshot
            .capabilities
            .as_ref()
            .and_then(|caps| caps.identity.rssi),
        "online": snapshot.online,
    });
    messages.push(Message::retained(
        topics.diagnostics(),
        diagnostics.to_string(),
    ));

    let programs: Vec<Value> = snapshot
        .programs
        .iter()
        .map(|program| {
            json!({
                "program": program.index.get(),
                "letter": program.index.facepack_letter(),
                "days": program.days.as_array(),
                "every_day": program.days.is_every_day(),
                "exclusive": program.exclusive,
                "start_date": program.start_date.to_wire(),
                "end_date": program.end_date.to_wire(),
                "summary": program.summary(),
                "entries": program
                    .entries
                    .iter()
                    .map(|entry| {
                        json!({
                            "trigger": entry.trigger.to_string(),
                            "at": entry.at.to_wire(),
                            "target": entry.target.to_string(),
                            "intensity": entry.intensity.get(),
                            "color": entry.color.to_wire(),
                        })
                    })
                    .collect::<Vec<_>>(),
            })
        })
        .collect();

    let schedule = json!({
        "programs": programs,
        "entry_count": snapshot.schedule_entry_count(),
        "clock": snapshot
            .time
            .as_ref()
            .map(|time| format!("{} {}", time.date, time.time)),
        "sunrise": snapshot.time.as_ref().and_then(|time| time.sunrise.clone()),
        "sunset": snapshot.time.as_ref().and_then(|time| time.sunset.clone()),
        "dst": snapshot.time.as_ref().map(|time| time.dst),
        "auto_dst": snapshot.time.as_ref().map(|time| time.auto_dst),
        "utc_offset_hours": snapshot.time.as_ref().map(|time| time.utc_offset_hours),
        "clock_skew_seconds": snapshot.clock_skew_seconds,
        // Said plainly, because it is the one thing a reader will want to know
        // and cannot find out from anywhere else.
        "clock_settable": false,
    });
    messages.push(Message::retained(topics.schedule(), schedule.to_string()));

    messages
}

pub fn availability_message(topics: &Topics, online: bool) -> Message {
    Message::retained(
        topics.availability(),
        if online { "online" } else { "offline" }.to_string(),
    )
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// A Home Assistant light JSON-schema command.
#[derive(Debug, Clone, Deserialize)]
struct LightCommand {
    state: Option<String>,
    brightness: Option<u16>,
    color: Option<LightColor>,
    effect: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct LightColor {
    h: Option<f64>,
    s: Option<f64>,
}

/// Structural operations, as published to the admin topic.
///
/// Flattened into one tagged enum so the whole configuration surface is one
/// documented schema rather than twenty topics.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AdminAction {
    GroupAdd {
        group: u8,
        name: String,
        #[serde(default)]
        color: u16,
    },
    GroupRename {
        from: String,
        to: String,
    },
    GroupDelete {
        name: String,
    },
    GroupReorder {
        order: Vec<u8>,
    },
    GroupSetColor {
        group: u8,
        hue: u16,
        saturation: u8,
    },
    ThemeAdd {
        theme: u8,
        name: String,
    },
    ThemeRename {
        from: String,
        to: String,
    },
    ThemeDelete {
        name: String,
    },
    ThemeReorder {
        order: Vec<u8>,
    },
    ThemeClear {
        theme: u8,
    },
    /// Replace a theme's definition outright.
    ThemeSet {
        theme: u8,
        groups: Vec<AdminThemeGroup>,
    },
    /// Capture the live state into a theme — the only durable write
    /// (protocol §6.1).
    SaveToTheme {
        theme: u8,
        #[serde(default)]
        groups: Option<Vec<u8>>,
    },
    ColorSlotSet {
        slot: u8,
        hue: u16,
        saturation: u8,
    },
    /// Replace a schedule program.
    ///
    /// Needs `allow_destructive`: the request shape is inferred from the read
    /// shape rather than confirmed against hardware, and a wrong guess
    /// rewrites the schedule that actually runs the installation.
    ScheduleSet {
        program: u8,
        #[serde(default)]
        start_date: Option<String>,
        #[serde(default)]
        end_date: Option<String>,
        #[serde(default)]
        exclusive: bool,
        /// Seven flags. Weekday ordering is unconfirmed (protocol §4.7), so
        /// they are passed through positionally.
        #[serde(default)]
        days: Option<Vec<u8>>,
        entries: Vec<AdminScheduleEntry>,
    },
    /// Empty a schedule program. Also needs `allow_destructive`.
    ScheduleClear {
        program: u8,
    },
    AssignLight {
        serial: u32,
        group: u8,
    },
    /// Wipes every group. Requires `allow_destructive` *and* an explicit
    /// confirmation string, because no accidental publish should be able to
    /// erase a lighting installation's programming.
    GroupListClear {
        confirm: String,
    },
    ThemeListClear {
        confirm: String,
    },
}

/// The confirmation string the two wipe actions demand.
pub const DESTRUCTIVE_CONFIRMATION: &str = "yes-really-wipe";

/// One entry of a schedule program, in the admin payload.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AdminScheduleEntry {
    /// `time`, `sunrise` or `sunset`.
    pub trigger: String,
    /// `"HH:MM"` for `time`; `"+HH:MM"`/`"-HH:MM"` for the astronomic
    /// triggers.
    pub at: String,
    /// `all`, `group:<n>` or `theme:<n>`.
    pub target: String,
    pub intensity: u8,
    #[serde(default)]
    pub color: u16,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub struct AdminThemeGroup {
    pub group: u8,
    pub intensity: u8,
    #[serde(default)]
    pub color: u16,
}

/// A parsed inbound MQTT message.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    SetGroup {
        group: GroupNumber,
        on: Option<bool>,
        intensity: Option<Intensity>,
        color: Option<(Hue, Saturation)>,
        wheel: Option<u8>,
    },
    SelectTheme(Option<String>),
    ActivateScene(ThemeIndex),
    FlashLights(bool),
    IlluminateAll,
    ExtinguishAll,
    Refresh,
    SaveToTarget,
    SetSaveTarget(ThemeIndex),
    Admin(AdminAction),
    /// Home Assistant restarted; republish discovery.
    HomeAssistantOnline,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    #[error("unrecognised topic {0}")]
    UnknownTopic(String),
    #[error("payload was not valid JSON: {0}")]
    Json(String),
    #[error("{0}")]
    Invalid(String),
}

/// Parse one inbound message. Pure, so the whole command surface is tested
/// without a broker.
pub fn parse_command(topics: &Topics, topic: &str, payload: &str) -> Result<Command, CommandError> {
    if topic == topics.ha_status() {
        // "online" is the birth message; "offline" is HA's own LWT and means
        // nothing needs doing.
        return if payload.trim().eq_ignore_ascii_case("online") {
            Ok(Command::HomeAssistantOnline)
        } else {
            Err(CommandError::Invalid(format!(
                "ignoring home assistant status '{payload}'"
            )))
        };
    }

    if topic == topics.theme_command() {
        let wanted = payload.trim();
        return Ok(Command::SelectTheme(
            (wanted != THEME_OFF).then(|| wanted.to_string()),
        ));
    }

    if topic == topics.flash_command() {
        return Ok(Command::FlashLights(
            payload.trim().eq_ignore_ascii_case("ON"),
        ));
    }

    if topic == topics.save_target_command() {
        let index: u8 = payload
            .trim()
            // HA numbers arrive as "3" or "3.0" depending on the step.
            .split('.')
            .next()
            .unwrap_or_default()
            .parse()
            .map_err(|_| CommandError::Invalid(format!("not a theme index: '{payload}'")))?;
        let index =
            ThemeIndex::new(index).map_err(|error| CommandError::Invalid(error.to_string()))?;
        return Ok(Command::SetSaveTarget(index));
    }

    if topic == topics.admin_command() {
        let action: AdminAction =
            serde_json::from_str(payload).map_err(|error| CommandError::Json(error.to_string()))?;
        return Ok(Command::Admin(action));
    }

    let base = format!("{}/{}", topics.prefix, topics.node_id);
    if let Some(rest) = topic.strip_prefix(&format!("{base}/")) {
        if let Some(group) = rest
            .strip_prefix("group/")
            .and_then(|rest| rest.strip_suffix("/set"))
        {
            return parse_group_command(group, payload);
        }
        if let Some(index) = rest
            .strip_prefix("theme/")
            .and_then(|rest| rest.strip_suffix("/activate"))
        {
            let index: u8 = index
                .parse()
                .map_err(|_| CommandError::Invalid(format!("not a theme index: '{index}'")))?;
            let index =
                ThemeIndex::new(index).map_err(|error| CommandError::Invalid(error.to_string()))?;
            return Ok(Command::ActivateScene(index));
        }
        if let Some(action) = rest.strip_prefix("command/") {
            return match action {
                "illuminate_all" => Ok(Command::IlluminateAll),
                "extinguish_all" => Ok(Command::ExtinguishAll),
                "refresh" => Ok(Command::Refresh),
                "save_to_theme" => Ok(Command::SaveToTarget),
                other => Err(CommandError::UnknownTopic(format!("command/{other}"))),
            };
        }
    }

    Err(CommandError::UnknownTopic(topic.to_string()))
}

fn parse_group_command(group: &str, payload: &str) -> Result<Command, CommandError> {
    let number: u8 = group
        .parse()
        .map_err(|_| CommandError::Invalid(format!("not a group number: '{group}'")))?;
    let number =
        GroupNumber::new(number).map_err(|error| CommandError::Invalid(error.to_string()))?;

    let command: LightCommand =
        serde_json::from_str(payload).map_err(|error| CommandError::Json(error.to_string()))?;

    let on = command
        .state
        .as_deref()
        .map(|state| state.eq_ignore_ascii_case("ON"));

    // HA sends brightness 0..=255; the controller takes 0..=100.
    let intensity = command
        .brightness
        .map(|brightness| Intensity::from_ha_brightness(brightness.min(255) as u8));

    let color = match command.color {
        Some(LightColor {
            h: Some(h),
            s: Some(s),
        }) => {
            // Hue wraps rather than erroring: HA's colour wheel can hand back
            // exactly 360, which is the controller's empty-slot sentinel.
            let hue = Hue::new((h.round().rem_euclid(360.0)) as u16)
                .map_err(|error| CommandError::Invalid(error.to_string()))?;
            let saturation = Saturation::new(s.round().clamp(0.0, 100.0) as u8)
                .map_err(|error| CommandError::Invalid(error.to_string()))?;
            Some((hue, saturation))
        }
        _ => None,
    };

    let wheel = command.effect.as_deref().and_then(wheel_from_effect);

    Ok(Command::SetGroup {
        group: number,
        on,
        intensity,
        color,
        wheel,
    })
}

/// Outcome of an admin action, published to the result topic so an automation
/// can tell whether its publish worked.
pub fn admin_result(action: &AdminAction, outcome: Result<&str, &str>) -> Message {
    let payload = match outcome {
        Ok(detail) => json!({ "ok": true, "action": action, "detail": detail }),
        Err(error) => json!({ "ok": false, "action": action, "error": error }),
    };
    Message::transient(String::new(), payload.to_string())
}

/// Validate a destructive admin action before it reaches the controller.
pub fn check_destructive(action: &AdminAction) -> Result<(), CommandError> {
    let confirm = match action {
        AdminAction::GroupListClear { confirm } | AdminAction::ThemeListClear { confirm } => {
            confirm
        }
        _ => return Ok(()),
    };
    if confirm == DESTRUCTIVE_CONFIRMATION {
        Ok(())
    } else {
        Err(CommandError::Invalid(format!(
            "destructive action needs \"confirm\": \"{DESTRUCTIVE_CONFIRMATION}\""
        )))
    }
}

/// Resolve a theme name coming from the HA select back to its index.
pub fn theme_index_by_name(snapshot: &Snapshot, name: &str) -> Option<ThemeIndex> {
    snapshot
        .themes
        .iter()
        .find(|theme| theme.name.as_str() == name)
        .map(|theme| theme.index)
}

/// Parse an admin schedule trigger name.
pub fn parse_trigger(raw: &str) -> Result<Trigger, CommandError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "time" | "fixed" | "clock" => Ok(Trigger::FixedTime),
        "sunrise" => Ok(Trigger::Sunrise),
        "sunset" => Ok(Trigger::Sunset),
        other => Err(CommandError::Invalid(format!(
            "trigger must be time, sunrise or sunset, not '{other}'"
        ))),
    }
}

/// Parse an admin schedule target: `all`, `group:<n>` or `theme:<n>`.
pub fn parse_schedule_target(raw: &str) -> Result<ScheduleTarget, CommandError> {
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("all") || raw.eq_ignore_ascii_case("all groups") {
        return Ok(ScheduleTarget::AllGroups);
    }
    let (kind, number) = raw.split_once(':').ok_or_else(|| {
        CommandError::Invalid(format!(
            "target must be all, group:<n> or theme:<n>, not '{raw}'"
        ))
    })?;
    let number: u8 = number
        .trim()
        .parse()
        .map_err(|_| CommandError::Invalid(format!("'{number}' is not a number")))?;
    match kind.trim().to_ascii_lowercase().as_str() {
        "group" => GroupNumber::new(number)
            .map(ScheduleTarget::Group)
            .map_err(|error| CommandError::Invalid(error.to_string())),
        "theme" => ThemeIndex::new(number)
            .map(ScheduleTarget::Theme)
            .map_err(|error| CommandError::Invalid(error.to_string())),
        other => Err(CommandError::Invalid(format!(
            "target kind must be group or theme, not '{other}'"
        ))),
    }
}

/// Build a [`Name`] from an admin payload, surfacing the controller's silent
/// 19-character truncation as information rather than a surprise.
pub fn admin_name(raw: &str) -> Result<(Name, Option<String>), CommandError> {
    let name = Name::new(raw).map_err(|error| CommandError::Invalid(error.to_string()))?;
    let note = Name::was_truncated(raw).then(|| {
        format!(
            "name truncated to {} characters: '{}'",
            Name::MAX_LEN,
            name.as_str()
        )
    });
    Ok((name, note))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Capabilities;
    use crate::state::Snapshot;
    use crate::types::{ColorSlot, ControllerIdentity, Group, PaletteEntry, ThemeListEntry};
    use std::sync::Arc;

    fn topics() -> Topics {
        Topics::new("luxor", "homeassistant", "luxor_test")
    }

    fn device() -> DeviceInfo {
        DeviceInfo {
            node_id: "luxor_test".to_string(),
            display_name: "Landscape Lighting".to_string(),
            controller_name: "lxtwo-1".to_string(),
            generation: Generation::LxTwo,
        }
    }

    fn group_number(n: u8) -> GroupNumber {
        GroupNumber::new(n).unwrap()
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            capabilities: Some(Arc::new(Capabilities {
                identity: ControllerIdentity {
                    name: "lxtwo-1".to_string(),
                    generation: Generation::LxTwo,
                    connection: Some("WiFi".to_string()),
                    rssi: Some(53),
                },
                color: true,
                color_wheels: true,
                valid_themes: true,
                theme_slots: 40,
                themes_restricted: false,
                schedules: true,
                clock: true,
            })),
            groups: vec![
                Group {
                    number: group_number(1),
                    name: Name::new("Front Path").unwrap(),
                    intensity: Intensity::new(50).unwrap(),
                    color: ColorRef::Slot(ColorSlot::new(250).unwrap()),
                },
                Group {
                    number: group_number(2),
                    name: Name::new("Uplights").unwrap(),
                    intensity: Intensity::OFF,
                    color: ColorRef::None,
                },
            ],
            themes: vec![ThemeListEntry {
                index: ThemeIndex::new(0).unwrap(),
                name: Name::new("Evening").unwrap(),
                on: false,
            }],
            palette: vec![PaletteEntry {
                slot: ColorSlot::new(250).unwrap(),
                hue: Hue::new(120).unwrap(),
                saturation: Saturation::new(80).unwrap(),
            }],
            online: true,
            ..Snapshot::default()
        }
    }

    fn find<'a>(messages: &'a [Message], needle: &str) -> &'a Message {
        messages
            .iter()
            .find(|message| message.topic.contains(needle))
            .unwrap_or_else(|| panic!("no message for {needle}"))
    }

    #[test]
    fn subscriptions_use_wildcards_so_they_never_change() {
        let subs = topics().subscriptions();
        assert!(subs.contains(&"luxor/luxor_test/group/+/set".to_string()));
        assert!(subs.contains(&"luxor/luxor_test/theme/+/activate".to_string()));
        assert!(subs.contains(&"luxor/luxor_test/command/+".to_string()));
        assert!(subs.contains(&"homeassistant/status".to_string()));
    }

    #[test]
    fn colour_groups_get_hs_and_brightness_only_groups_do_not() {
        let snapshot = snapshot();
        let color_groups = ColorGroups::from_numbers([group_number(1)]);
        let messages = discovery_messages(&snapshot, &topics(), &device(), &color_groups);

        let colored: Value =
            serde_json::from_str(&find(&messages, "light/luxor_test/group_1").payload).unwrap();
        assert_eq!(colored["supported_color_modes"], json!(["hs"]));
        assert_eq!(colored["effect"], json!(true));
        assert_eq!(colored["effect_list"].as_array().unwrap().len(), 10);

        let mono: Value =
            serde_json::from_str(&find(&messages, "light/luxor_test/group_2").payload).unwrap();
        assert_eq!(mono["supported_color_modes"], json!(["brightness"]));
        assert!(mono["effect"].is_null(), "no effects without colour");
    }

    #[test]
    fn discovery_is_retained_so_ha_finds_it_after_a_restart() {
        let messages =
            discovery_messages(&snapshot(), &topics(), &device(), &ColorGroups::default());
        assert!(messages.iter().all(|message| message.retain));
    }

    #[test]
    fn the_theme_select_offers_off_plus_every_theme() {
        let messages =
            discovery_messages(&snapshot(), &topics(), &device(), &ColorGroups::default());
        let select: Value =
            serde_json::from_str(&find(&messages, "select/luxor_test/theme").payload).unwrap();
        assert_eq!(select["options"], json!(["Off", "Evening"]));
    }

    #[test]
    fn the_all_on_button_says_seventy_five_percent() {
        let messages =
            discovery_messages(&snapshot(), &topics(), &device(), &ColorGroups::default());
        let button: Value =
            serde_json::from_str(&find(&messages, "button/luxor_test/illuminate_all").payload)
                .unwrap();
        // The protocol's biggest trap, surfaced in the UI rather than hidden.
        assert_eq!(button["name"], json!("All lights on (75%)"));
    }

    #[test]
    fn the_device_admits_firmware_is_unknown() {
        let messages =
            discovery_messages(&snapshot(), &topics(), &device(), &ColorGroups::default());
        let light: Value =
            serde_json::from_str(&find(&messages, "light/luxor_test/group_1").payload).unwrap();
        assert_eq!(light["device"]["model"], json!("Luxor 2"));
        assert_eq!(
            light["device"]["sw_version"],
            json!("firmware not reported by the API")
        );
    }

    #[test]
    fn the_save_target_range_follows_measured_capacity() {
        let messages =
            discovery_messages(&snapshot(), &topics(), &device(), &ColorGroups::default());
        let number: Value =
            serde_json::from_str(&find(&messages, "number/luxor_test/save_target").payload)
                .unwrap();
        assert_eq!(number["max"], json!(39));
    }

    #[test]
    fn group_state_reports_brightness_and_resolved_colour() {
        let snapshot = snapshot();
        let messages = state_messages(
            &snapshot,
            &topics(),
            &ColorGroups::from_numbers([group_number(1)]),
            ThemeIndex::new(0).unwrap(),
        );

        let on: Value = serde_json::from_str(&find(&messages, "group/1/state").payload).unwrap();
        assert_eq!(on["state"], json!("ON"));
        assert_eq!(on["brightness"], json!(128)); // 50% of 255, rounded
        assert_eq!(on["color_mode"], json!("hs"));
        assert_eq!(on["color"]["h"], json!(120.0));
        assert_eq!(on["color"]["s"], json!(80.0));

        let off: Value = serde_json::from_str(&find(&messages, "group/2/state").payload).unwrap();
        assert_eq!(off["state"], json!("OFF"));
        assert!(off["color"].is_null());
    }

    #[test]
    fn a_wheel_group_reports_an_effect_and_no_colour() {
        let mut snapshot = snapshot();
        snapshot.groups[0].color = ColorRef::Wheel(3);
        let messages = state_messages(
            &snapshot,
            &topics(),
            &ColorGroups::from_numbers([group_number(1)]),
            ThemeIndex::new(0).unwrap(),
        );
        let state: Value = serde_json::from_str(&find(&messages, "group/1/state").payload).unwrap();
        assert_eq!(state["effect"], json!("CW3"));
        // No hue is knowable for a wheel, so none is claimed.
        assert!(state["color"].is_null());
        assert!(state["color_mode"].is_null());
    }

    #[test]
    fn a_dmx_group_claims_no_colour_either() {
        let mut snapshot = snapshot();
        snapshot.groups[0].color = ColorRef::Dmx;
        let messages = state_messages(
            &snapshot,
            &topics(),
            &ColorGroups::from_numbers([group_number(1)]),
            ThemeIndex::new(0).unwrap(),
        );
        let state: Value = serde_json::from_str(&find(&messages, "group/1/state").payload).unwrap();
        assert!(state["color"].is_null());
        assert!(state["effect"].is_null());
    }

    #[test]
    fn diagnostics_carry_identity_and_counters() {
        let mut snapshot = snapshot();
        snapshot.poll_failures = 7;
        let messages = state_messages(
            &snapshot,
            &topics(),
            &ColorGroups::default(),
            ThemeIndex::new(0).unwrap(),
        );
        let diag: Value = serde_json::from_str(&find(&messages, "diagnostics").payload).unwrap();
        assert_eq!(diag["controller"], json!("lxtwo-1"));
        assert_eq!(diag["generation"], json!("lxtwo"));
        assert_eq!(diag["theme_slots"], json!(40));
        assert_eq!(diag["poll_failures"], json!(7));
        assert_eq!(diag["rssi"], json!(53));
    }

    #[test]
    fn theme_state_is_off_when_nothing_matches() {
        let messages = state_messages(
            &snapshot(),
            &topics(),
            &ColorGroups::default(),
            ThemeIndex::new(0).unwrap(),
        );
        assert_eq!(find(&messages, "theme/state").payload, "Off");
    }

    #[test]
    fn availability_payloads_are_the_lwt_words() {
        assert_eq!(availability_message(&topics(), true).payload, "online");
        assert_eq!(availability_message(&topics(), false).payload, "offline");
        assert!(availability_message(&topics(), true).retain);
    }

    // -- command parsing ---------------------------------------------------

    #[test]
    fn parses_a_light_command() {
        let command = parse_command(
            &topics(),
            "luxor/luxor_test/group/3/set",
            r#"{"state":"ON","brightness":255,"color":{"h":120.0,"s":100.0}}"#,
        )
        .unwrap();
        assert_eq!(
            command,
            Command::SetGroup {
                group: group_number(3),
                on: Some(true),
                intensity: Some(Intensity::new(100).unwrap()),
                color: Some((Hue::new(120).unwrap(), Saturation::new(100).unwrap())),
                wheel: None,
            }
        );
    }

    #[test]
    fn parses_an_off_command_without_brightness() {
        let command = parse_command(
            &topics(),
            "luxor/luxor_test/group/1/set",
            r#"{"state":"OFF"}"#,
        )
        .unwrap();
        match command {
            Command::SetGroup { on, intensity, .. } => {
                assert_eq!(on, Some(false));
                assert!(intensity.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn hue_360_from_the_ha_colour_wheel_wraps_to_zero() {
        // 360 paired with saturation 100 is the controller's empty-slot
        // sentinel, so it must never reach the wire.
        let command = parse_command(
            &topics(),
            "luxor/luxor_test/group/1/set",
            r#"{"state":"ON","color":{"h":360.0,"s":100.0}}"#,
        )
        .unwrap();
        match command {
            Command::SetGroup { color, .. } => {
                assert_eq!(color.unwrap().0, Hue::new(0).unwrap());
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_an_effect_as_a_colour_wheel() {
        let command = parse_command(
            &topics(),
            "luxor/luxor_test/group/1/set",
            r#"{"state":"ON","effect":"CW7"}"#,
        )
        .unwrap();
        match command {
            Command::SetGroup { wheel, .. } => assert_eq!(wheel, Some(7)),
            other => panic!("unexpected {other:?}"),
        }
        // Out-of-range wheels are ignored rather than sent.
        let command = parse_command(
            &topics(),
            "luxor/luxor_test/group/1/set",
            r#"{"state":"ON","effect":"CW11"}"#,
        )
        .unwrap();
        match command {
            Command::SetGroup { wheel, .. } => assert_eq!(wheel, None),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_theme_selection_and_off() {
        assert_eq!(
            parse_command(&topics(), "luxor/luxor_test/theme/set", "Evening").unwrap(),
            Command::SelectTheme(Some("Evening".to_string()))
        );
        assert_eq!(
            parse_command(&topics(), "luxor/luxor_test/theme/set", "Off").unwrap(),
            Command::SelectTheme(None)
        );
    }

    #[test]
    fn parses_scenes_buttons_and_the_flash_switch() {
        assert_eq!(
            parse_command(&topics(), "luxor/luxor_test/theme/4/activate", "ON").unwrap(),
            Command::ActivateScene(ThemeIndex::new(4).unwrap())
        );
        assert_eq!(
            parse_command(
                &topics(),
                "luxor/luxor_test/command/illuminate_all",
                "PRESS"
            )
            .unwrap(),
            Command::IlluminateAll
        );
        assert_eq!(
            parse_command(
                &topics(),
                "luxor/luxor_test/command/extinguish_all",
                "PRESS"
            )
            .unwrap(),
            Command::ExtinguishAll
        );
        assert_eq!(
            parse_command(&topics(), "luxor/luxor_test/command/save_to_theme", "PRESS").unwrap(),
            Command::SaveToTarget
        );
        assert_eq!(
            parse_command(&topics(), "luxor/luxor_test/flash/set", "ON").unwrap(),
            Command::FlashLights(true)
        );
    }

    #[test]
    fn parses_a_number_entity_payload_in_either_form() {
        assert_eq!(
            parse_command(&topics(), "luxor/luxor_test/save_target/set", "5").unwrap(),
            Command::SetSaveTarget(ThemeIndex::new(5).unwrap())
        );
        // HA sends "5.0" when the step is a float.
        assert_eq!(
            parse_command(&topics(), "luxor/luxor_test/save_target/set", "5.0").unwrap(),
            Command::SetSaveTarget(ThemeIndex::new(5).unwrap())
        );
        assert!(parse_command(&topics(), "luxor/luxor_test/save_target/set", "99").is_err());
    }

    #[test]
    fn reacts_to_the_home_assistant_birth_message_only() {
        assert_eq!(
            parse_command(&topics(), "homeassistant/status", "online").unwrap(),
            Command::HomeAssistantOnline
        );
        assert!(parse_command(&topics(), "homeassistant/status", "offline").is_err());
    }

    #[test]
    fn parses_every_admin_action() {
        let cases = [
            r#"{"action":"group_add","group":3,"name":"Path","color":0}"#,
            r#"{"action":"group_rename","from":"Path","to":"Front Path"}"#,
            r#"{"action":"group_delete","name":"Path"}"#,
            r#"{"action":"group_reorder","order":[2,1]}"#,
            r#"{"action":"group_set_color","group":1,"hue":270,"saturation":80}"#,
            r#"{"action":"theme_add","theme":2,"name":"Party"}"#,
            r#"{"action":"theme_rename","from":"Party","to":"Dinner"}"#,
            r#"{"action":"theme_delete","name":"Dinner"}"#,
            r#"{"action":"theme_reorder","order":[1,0]}"#,
            r#"{"action":"theme_clear","theme":2}"#,
            r#"{"action":"theme_set","theme":1,"groups":[{"group":1,"intensity":40,"color":250}]}"#,
            r#"{"action":"save_to_theme","theme":1}"#,
            r#"{"action":"save_to_theme","theme":1,"groups":[1,2]}"#,
            r#"{"action":"color_slot_set","slot":200,"hue":10,"saturation":90}"#,
            r#"{"action":"assign_light","serial":123456,"group":2}"#,
            r#"{"action":"group_list_clear","confirm":"yes-really-wipe"}"#,
        ];
        for payload in cases {
            let command = parse_command(&topics(), "luxor/luxor_test/admin", payload)
                .unwrap_or_else(|e| panic!("{payload} failed: {e}"));
            assert!(matches!(command, Command::Admin(_)), "{payload}");
        }
    }

    #[test]
    fn destructive_actions_need_the_confirmation_string() {
        let wrong: AdminAction =
            serde_json::from_str(r#"{"action":"theme_list_clear","confirm":"ok"}"#).unwrap();
        assert!(check_destructive(&wrong).is_err());

        let right: AdminAction =
            serde_json::from_str(r#"{"action":"theme_list_clear","confirm":"yes-really-wipe"}"#)
                .unwrap();
        assert!(check_destructive(&right).is_ok());

        // Non-destructive actions pass through untouched.
        let benign: AdminAction =
            serde_json::from_str(r#"{"action":"theme_clear","theme":1}"#).unwrap();
        assert!(check_destructive(&benign).is_ok());
    }

    #[test]
    fn rejects_rubbish_without_panicking() {
        assert!(matches!(
            parse_command(&topics(), "luxor/luxor_test/group/0/set", "{}"),
            Err(CommandError::Invalid(_))
        ));
        assert!(matches!(
            parse_command(&topics(), "luxor/luxor_test/group/1/set", "not json"),
            Err(CommandError::Json(_))
        ));
        assert!(matches!(
            parse_command(&topics(), "luxor/luxor_test/admin", r#"{"action":"nope"}"#),
            Err(CommandError::Json(_))
        ));
        assert!(matches!(
            parse_command(&topics(), "some/other/topic", ""),
            Err(CommandError::UnknownTopic(_))
        ));
    }

    #[test]
    fn admin_names_report_the_controllers_truncation() {
        let (name, note) = admin_name("Front Path").unwrap();
        assert_eq!(name.as_str(), "Front Path");
        assert!(note.is_none());

        let (name, note) = admin_name("an-extremely-long-group-name").unwrap();
        assert_eq!(name.as_str().chars().count(), 18);
        assert!(note.unwrap().contains("truncated"));
    }

    #[test]
    fn the_schedule_payload_carries_programs_and_the_clock() {
        use crate::schedule::{
            ControllerTime, DayMask, Program, ProgramIndex, ScheduleEntry, ScheduleTarget,
            SeasonDate, Trigger, TriggerAt,
        };

        let mut snapshot = snapshot();
        snapshot.programs = vec![Program {
            index: ProgramIndex::new(0).unwrap(),
            start_date: SeasonDate::None,
            end_date: SeasonDate::None,
            exclusive: false,
            days: DayMask::EVERY_DAY,
            entries: vec![ScheduleEntry {
                trigger: Trigger::Sunset,
                at: TriggerAt::Offset { minutes: -30 },
                target: ScheduleTarget::AllGroups,
                color: ColorRef::None,
                intensity: Intensity::new(100).unwrap(),
            }],
        }];
        snapshot.time = Some(ControllerTime {
            date: "11/28/2026".to_string(),
            time: "17:28:34".to_string(),
            dst: true,
            auto_dst: true,
            utc_offset_hours: -8.0,
            sunrise: Some("06:29".to_string()),
            sunset: Some("16:43".to_string()),
        });
        snapshot.clock_skew_seconds = Some(-1);

        let messages = state_messages(
            &snapshot,
            &topics(),
            &ColorGroups::default(),
            ThemeIndex::new(0).unwrap(),
        );
        let payload: Value = serde_json::from_str(&find(&messages, "/schedule").payload).unwrap();

        assert_eq!(payload["entry_count"], json!(1));
        assert_eq!(payload["clock"], json!("11/28/2026 17:28:34"));
        assert_eq!(payload["sunrise"], json!("06:29"));
        assert_eq!(payload["sunset"], json!("16:43"));
        assert_eq!(payload["clock_skew_seconds"], json!(-1));
        assert_eq!(payload["utc_offset_hours"], json!(-8.0));
        // The gap, stated in the payload rather than left to be discovered.
        assert_eq!(payload["clock_settable"], json!(false));

        let program = &payload["programs"][0];
        assert_eq!(program["program"], json!(0));
        assert_eq!(program["letter"], json!("A"));
        assert_eq!(program["every_day"], json!(true));
        assert_eq!(program["entries"][0]["trigger"], json!("sunset"));
        assert_eq!(program["entries"][0]["at"], json!("-00:30"));
        assert_eq!(program["entries"][0]["target"], json!("all groups"));
        assert_eq!(program["entries"][0]["intensity"], json!(100));
    }

    #[test]
    fn schedule_entities_appear_only_when_the_firmware_has_them() {
        let messages =
            discovery_messages(&snapshot(), &topics(), &device(), &ColorGroups::default());
        let seen: Vec<&str> = messages.iter().map(|m| m.topic.as_str()).collect();
        assert!(seen.contains(&"homeassistant/sensor/luxor_test/schedule_programs/config"));
        assert!(seen.contains(&"homeassistant/sensor/luxor_test/controller_clock/config"));
        assert!(seen.contains(&"homeassistant/sensor/luxor_test/sunrise/config"));
        assert!(seen.contains(&"homeassistant/sensor/luxor_test/clock_skew/config"));

        // A firmware without the scheduling methods gets no schedule entities
        // rather than entities that never populate.
        let mut without = snapshot();
        if let Some(caps) = without.capabilities.as_mut() {
            let mut updated = (**caps).clone();
            updated.schedules = false;
            updated.clock = false;
            *caps = Arc::new(updated);
        }
        let messages = discovery_messages(&without, &topics(), &device(), &ColorGroups::default());
        let seen: Vec<&str> = messages.iter().map(|m| m.topic.as_str()).collect();
        assert!(!seen.iter().any(|topic| topic.contains("schedule_programs")));
        assert!(!seen.iter().any(|topic| topic.contains("controller_clock")));
    }

    #[test]
    fn parses_schedule_admin_actions() {
        for payload in [
            r#"{"action":"schedule_set","program":3,"entries":[{"trigger":"sunset","at":"-00:30","target":"all","intensity":100}]}"#,
            r#"{"action":"schedule_set","program":3,"days":[1,0,1,0,1,0,1],"start_date":"none","end_date":"none","exclusive":false,"entries":[]}"#,
            r#"{"action":"schedule_clear","program":4}"#,
        ] {
            let command = parse_command(&topics(), "luxor/luxor_test/admin", payload)
                .unwrap_or_else(|e| panic!("{payload}: {e}"));
            assert!(matches!(command, Command::Admin(_)), "{payload}");
        }
    }

    #[test]
    fn parses_schedule_triggers_and_targets() {
        use crate::schedule::{ScheduleTarget, Trigger};
        assert_eq!(parse_trigger("time").unwrap(), Trigger::FixedTime);
        assert_eq!(parse_trigger("Sunrise").unwrap(), Trigger::Sunrise);
        assert_eq!(parse_trigger("SUNSET").unwrap(), Trigger::Sunset);
        assert!(parse_trigger("dusk").is_err());

        assert_eq!(
            parse_schedule_target("all").unwrap(),
            ScheduleTarget::AllGroups
        );
        assert_eq!(
            parse_schedule_target("group:7").unwrap(),
            ScheduleTarget::Group(GroupNumber::new(7).unwrap())
        );
        assert_eq!(
            parse_schedule_target("theme: 2").unwrap(),
            ScheduleTarget::Theme(ThemeIndex::new(2).unwrap())
        );
        assert!(parse_schedule_target("group:0").is_err());
        assert!(parse_schedule_target("zone:1").is_err());
        assert!(parse_schedule_target("7").is_err());
    }

    #[test]
    fn resolves_a_theme_name_from_the_select() {
        let snapshot = snapshot();
        assert_eq!(
            theme_index_by_name(&snapshot, "Evening"),
            Some(ThemeIndex::new(0).unwrap())
        );
        assert_eq!(theme_index_by_name(&snapshot, "Nope"), None);
    }
}

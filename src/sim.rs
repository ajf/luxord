//! A simulated Luxor controller.
//!
//! Built from `docs/luxor-protocol.md` and shipped two ways: in-process behind
//! [`crate::transport::LuxorTransport`] for integration tests, and as the
//! `simluxor` binary serving real HTTP so the actual daemon can run against a
//! controller that isn't there.
//!
//! It deliberately reproduces the firmware's *misbehaviour*, because that is
//! what client code has to survive:
//!
//! - method dispatch by path **suffix** (protocol §1.2);
//! - fixture commands inside the 1 s window are **silently dropped** while
//!   still answering `Status:0` (§1.3);
//! - `IlluminateAll` means 75 %, not 100 %, and silently clears every group's
//!   colour assignment (§4.4);
//! - `FlashLights` lights fixtures **without** `GroupListGet` reflecting it
//!   (§4.6);
//! - `ThemeGet` answers `Status:0` for an empty-but-existing slot and
//!   `Status:251` past capacity (§3.2);
//! - the delete method is `GroupListDelete`, despite the firmware's own
//!   diagnostic page calling a misspelled `GroupListtDelete` that does not
//!   exist (§4.2);
//! - and the response encoder's exact whitespace, so the client's parser is
//!   exercised against the real shape rather than a tidy one.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use serde::Deserialize;

use crate::transport::{LuxorTransport, TransportError};
use crate::types::Generation;

/// Minimum spacing the real controller enforces on fixture-pushing commands.
pub const FIXTURE_WINDOW: Duration = Duration::from_secs(1);

/// Methods the simulator implements, longest-first so suffix matching resolves
/// unambiguously.
const METHODS: &[&str] = &[
    "GetScheduleList",
    "ColorWheelListGet",
    "ThemeListReorder",
    "GroupListDelete",
    "GroupListReorder",
    "ThemeListRename",
    "GroupListRename",
    "IlluminateGroup",
    "IlluminateTheme",
    "GetValidThemes",
    "ThemeListDelete",
    "ControllerName",
    "GroupListClear",
    "ThemeListClear",
    "ExtinguishAll",
    "IlluminateAll",
    "GroupListEdit",
    "ThemeListAdd",
    "ColorListGet",
    "ColorListSet",
    "GroupListGet",
    "ThemeListGet",
    "GroupListAdd",
    "AssignLight",
    "FlashLights",
    "ThemeClear",
    "ThemeGet",
    "ThemeSet",
    "GetSchedule",
    "SetSchedule",
    "ClearSchedule",
    "GetTimeDate",
];

#[derive(Debug, Clone)]
struct SimGroup {
    name: String,
    number: u8,
    intensity: u8,
    color: u16,
}

/// A schedule program, stored the way the wire carries it.
#[derive(Debug, Clone)]
struct SimProgram {
    start_date: String,
    end_date: String,
    exclusive: u8,
    days: Vec<u8>,
    /// `(Type, TimeOrOffset, GroupOrTheme, Number, Color, Intensity)`.
    entries: Vec<(u8, String, u8, u8, u16, u8)>,
}

impl Default for SimProgram {
    fn default() -> Self {
        Self {
            start_date: "none".to_string(),
            end_date: "none".to_string(),
            exclusive: 0,
            days: vec![1; 7],
            entries: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct SimTheme {
    name: String,
    groups: Vec<(u8, u8, u16)>,
    on: bool,
}

/// Fault injection, so error paths are exercised rather than hoped about.
#[derive(Debug, Clone, Default)]
pub struct Faults {
    /// Drop every Nth request entirely, as Wi-Fi power-save does.
    pub drop_every_nth: Option<u32>,
    /// Fail the next N requests, then behave.
    pub fail_next: u32,
    /// Refuse everything until cleared.
    pub offline: bool,
}

/// The simulated controller's state and behaviour.
#[derive(Debug)]
pub struct Simulator {
    controller_name: String,
    generation: Generation,
    conn_type: Option<String>,
    rssi: Option<i32>,
    groups: Vec<SimGroup>,
    themes: BTreeMap<u8, SimTheme>,
    palette: BTreeMap<u8, (u16, u8)>,
    restricted: bool,
    flash_mode: bool,
    theme_capacity: u8,
    programs: BTreeMap<u8, SimProgram>,
    program_capacity: u8,
    /// The clock, as the controller would report it. Fixed rather than taken
    /// from the host so golden tests stay deterministic.
    clock: (String, String, u8, u8, f64, String, String),
    last_fixture_command: Option<Instant>,
    /// Set when a fixture command was dropped for arriving too soon. Tests
    /// assert on this; the protocol gives a client no way to see it.
    pub dropped_fixture_commands: u32,
    pub requests: u32,
    faults: Faults,
}

impl Default for Simulator {
    fn default() -> Self {
        Self::new()
    }
}

impl Simulator {
    /// A freshly commissioned Luxor 2: one group, one empty theme, the ten
    /// factory palette entries. This is the state the live controller was in,
    /// so `docs/luxor-protocol.md` "Validation values" is reproduced exactly.
    pub fn new() -> Self {
        let mut themes = BTreeMap::new();
        themes.insert(
            0,
            SimTheme {
                name: "New".to_string(),
                groups: vec![(1, 100, 4)],
                on: false,
            },
        );

        let palette = [
            (1u8, (43u16, 38u8)),
            (2, (35, 21)),
            (3, (180, 0)),
            (4, (0, 100)),
            (5, (120, 100)),
            (6, (235, 100)),
            (7, (0, 25)),
            (8, (120, 25)),
            (9, (200, 25)),
            (10, (275, 25)),
        ]
        .into_iter()
        .collect();

        Self {
            controller_name: "lxtwo-000000000".to_string(),
            generation: Generation::LxTwo,
            conn_type: Some("WiFi".to_string()),
            rssi: Some(53),
            groups: vec![SimGroup {
                name: "Group 1".to_string(),
                number: 1,
                intensity: 100,
                color: 0,
            }],
            themes,
            palette,
            restricted: false,
            flash_mode: false,
            theme_capacity: 40,
            // Program 0 ships with the factory astronomic schedule: on half an
            // hour before sunset, off at midnight, on again at 05:00, off half
            // an hour after sunrise.
            programs: BTreeMap::from([(
                0,
                SimProgram {
                    entries: vec![
                        (3, "-00:30".to_string(), 0, 255, 0, 100),
                        (1, "00:00".to_string(), 0, 255, 0, 0),
                        (1, "05:00".to_string(), 0, 255, 0, 75),
                        (2, "+00:30".to_string(), 0, 255, 0, 0),
                    ],
                    ..SimProgram::default()
                },
            )]),
            program_capacity: 26,
            clock: (
                "11/28/2026".to_string(),
                "17:28:34".to_string(),
                1,
                1,
                -8.0,
                "06:29".to_string(),
                "16:43".to_string(),
            ),
            last_fixture_command: None,
            dropped_fixture_commands: 0,
            requests: 0,
            faults: Faults::default(),
        }
    }

    /// A ZD: no colour methods, long field spellings, 26 theme slots.
    pub fn zd() -> Self {
        let mut sim = Self::new();
        sim.controller_name = "luxor-000000000".to_string();
        sim.generation = Generation::Zd;
        sim.conn_type = None;
        sim.rssi = None;
        sim.theme_capacity = 26;
        sim.palette.clear();
        sim
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.controller_name = name.into();
        self.generation = Generation::from_controller_name(&self.controller_name);
        self
    }

    pub fn with_faults(mut self, faults: Faults) -> Self {
        self.faults = faults;
        self
    }

    pub fn with_restricted(mut self, restricted: bool) -> Self {
        self.restricted = restricted;
        self
    }

    pub fn with_groups(mut self, groups: &[(&str, u8, u8, u16)]) -> Self {
        self.groups = groups
            .iter()
            .map(|(name, number, intensity, color)| SimGroup {
                name: (*name).to_string(),
                number: *number,
                intensity: *intensity,
                color: *color,
            })
            .collect();
        self
    }

    pub fn set_faults(&mut self, faults: Faults) {
        self.faults = faults;
    }

    pub fn group_intensity(&self, number: u8) -> Option<u8> {
        self.groups
            .iter()
            .find(|g| g.number == number)
            .map(|g| g.intensity)
    }

    pub fn group_color(&self, number: u8) -> Option<u16> {
        self.groups
            .iter()
            .find(|g| g.number == number)
            .map(|g| g.color)
    }

    pub fn group_name(&self, number: u8) -> Option<&str> {
        self.groups
            .iter()
            .find(|g| g.number == number)
            .map(|g| g.name.as_str())
    }

    pub fn palette_entry(&self, slot: u8) -> Option<(u16, u8)> {
        self.palette.get(&slot).copied()
    }

    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    pub fn theme_groups(&self, index: u8) -> Option<Vec<(u8, u8, u16)>> {
        self.themes.get(&index).map(|t| t.groups.clone())
    }

    pub fn flash_mode(&self) -> bool {
        self.flash_mode
    }

    /// The stored entries of a program, for assertions.
    pub fn program_entries(&self, program: u8) -> Option<usize> {
        self.programs.get(&program).map(|p| p.entries.len())
    }

    pub fn program_days(&self, program: u8) -> Option<Vec<u8>> {
        self.programs.get(&program).map(|p| p.days.clone())
    }

    pub fn set_clock(&mut self, date: &str, time: &str) {
        self.clock.0 = date.to_string();
        self.clock.1 = time.to_string();
    }

    /// Move the pacing clock back so a test need not sleep for a real second.
    pub fn advance_fixture_window(&mut self) {
        self.last_fixture_command = None;
    }

    /// GET is only served for the embedded web assets; every `.json` path
    /// answers 404, which is how we know the API is POST-only.
    pub fn handle_get(&self, path: &str) -> (u16, &'static str, String) {
        match path {
            "/" | "/index.htm" => (
                200,
                "text/html",
                "<html><body>Luxor (simulated)</body></html>".to_string(),
            ),
            "/luxor.js" => (
                200,
                "application/javascript",
                "/* simulated diagnostic page */".to_string(),
            ),
            _ => (404, "text/html", "404: File not found".to_string()),
        }
    }

    /// Handle one POST. Returns the response body; the status is always 200,
    /// exactly as the controller behaves.
    pub fn handle(&mut self, path: &str, body: &str) -> String {
        self.requests += 1;

        let Some(method) = Self::resolve(path) else {
            return status_only(1);
        };

        // Fixture-pushing commands arriving inside the window are accepted and
        // then thrown away. The caller cannot tell: the status is still 0.
        let pushes = matches!(
            method,
            "IlluminateGroup" | "IlluminateTheme" | "IlluminateAll" | "ExtinguishAll"
        );
        if pushes {
            let too_soon = self
                .last_fixture_command
                .is_some_and(|last| last.elapsed() < FIXTURE_WINDOW);
            if too_soon {
                self.dropped_fixture_commands += 1;
                return status_only(0);
            }
            self.last_fixture_command = Some(Instant::now());
        }

        match method {
            "ControllerName" => self.controller_name_response(),
            "GroupListGet" => self.group_list_response(0),
            "GroupListAdd" => self.group_list_add(body),
            "GroupListEdit" => self.group_list_edit(body),
            "GroupListDelete" => self.group_list_delete(body),
            "GroupListRename" => self.group_list_rename(body),
            "GroupListReorder" => self.group_list_reorder(body),
            "GroupListClear" => {
                self.groups.clear();
                self.group_list_response(0)
            }
            "ThemeListGet" => self.theme_list_response(),
            "GetValidThemes" => self.valid_themes_response(),
            "ThemeGet" => self.theme_get(body),
            "ThemeSet" => self.theme_set(body),
            "ThemeClear" => self.theme_clear(body),
            "ThemeListAdd" => self.theme_list_add(body),
            "ThemeListDelete" => self.theme_list_delete(body),
            "ThemeListRename" => self.theme_list_rename(body),
            "ThemeListReorder" => self.theme_list_reorder(body),
            "ThemeListClear" => {
                if self.restricted {
                    return status_only(252);
                }
                self.themes.clear();
                status_only(0)
            }
            "IlluminateGroup" => self.illuminate_group(body),
            "IlluminateTheme" => self.illuminate_theme(body),
            "IlluminateAll" => {
                for group in &mut self.groups {
                    group.intensity = 75;
                    // Observed on hardware: this clears the colour assignment
                    // as well. ExtinguishAll does not, so it is specific to
                    // this method rather than a broadcast side effect.
                    group.color = 0;
                }
                status_only(0)
            }
            "ExtinguishAll" => {
                for group in &mut self.groups {
                    group.intensity = 0;
                }
                for theme in self.themes.values_mut() {
                    theme.on = false;
                }
                self.flash_mode = false;
                status_only(0)
            }
            "ColorListGet" => self.color_list_response(),
            "ColorListSet" => self.color_list_set(body),
            "ColorWheelListGet" => {
                if !self.generation.supports_color() {
                    return status_only(1);
                }
                r#"{ "Status":0, "ListSize":10, "CWList": [] }"#.to_string()
            }
            "FlashLights" => self.flash_lights(body),
            "AssignLight" => self.assign_light(body),
            "GetSchedule" => self.get_schedule(body),
            "GetScheduleList" => self.get_schedule_list(),
            "SetSchedule" => self.set_schedule(body),
            "ClearSchedule" => self.clear_schedule(body),
            "GetTimeDate" => self.get_time_date(),
            _ => status_only(1),
        }
    }

    /// Resolve a path the way the firmware does: by longest matching **suffix**
    /// of the method name, ignoring whatever precedes it.
    fn resolve(path: &str) -> Option<&'static str> {
        let name = path.trim_start_matches('/').strip_suffix(".json")?;
        METHODS
            .iter()
            .filter(|method| name.ends_with(**method))
            .max_by_key(|method| method.len())
            .copied()
    }

    // -- responses ---------------------------------------------------------

    fn controller_name_response(&self) -> String {
        let mut out = format!(
            "{{ \"Status\":0, \"Controller\":\"{}\"",
            self.controller_name
        );
        if let Some(conn) = &self.conn_type {
            out.push_str(&format!(", \"ConnType\":\"{conn}\""));
        }
        if let Some(rssi) = self.rssi {
            out.push_str(&format!(", \"RSSI\":{rssi}"));
        }
        out.push_str(" }");
        out
    }

    fn group_list_response(&self, status: u16) -> String {
        let short = self.generation.supports_color();
        let items: Vec<String> = self
            .groups
            .iter()
            .map(|group| {
                if short {
                    format!(
                        "\"Name\":\"{}\", \"Grp\":{}, \"Inten\":{}, \"Colr\":{}",
                        group.name, group.number, group.intensity, group.color
                    )
                } else {
                    format!(
                        "\"Name\":\"{}\", \"GroupNumber\":{}, \"Intensity\":{}",
                        group.name, group.number, group.intensity
                    )
                }
            })
            .collect();
        format!(
            "{{ \"Status\":{status}, \"GroupList\": {} }}",
            object_array(&items)
        )
    }

    fn theme_list_response(&self) -> String {
        let items: Vec<String> = self
            .themes
            .iter()
            .map(|(index, theme)| {
                format!(
                    "\"Name\":\"{}\", \"ThemeIndex\":{}, \"OnOff\":{}",
                    theme.name,
                    index,
                    u8::from(theme.on)
                )
            })
            .collect();
        format!(
            "{{ \"Status\":0, \"Restricted\":{}, \"ThemeList\": {} }}",
            u8::from(self.restricted),
            object_array(&items)
        )
    }

    fn valid_themes_response(&self) -> String {
        let indexes: Vec<String> = self
            .themes
            .iter()
            .filter(|(_, theme)| !theme.groups.is_empty())
            .map(|(index, _)| index.to_string())
            .collect();
        if indexes.is_empty() {
            r#"{ "Status":0, "ThemeIndexes": [] }"#.to_string()
        } else {
            format!(
                "{{ \"Status\":0, \"ThemeIndexes\": [ {} ] }}",
                indexes.join(", ")
            )
        }
    }

    fn color_list_response(&self) -> String {
        if !self.generation.supports_color() {
            return status_only(1);
        }
        let items: Vec<String> = self
            .palette
            .iter()
            .map(|(slot, (hue, sat))| format!("\"C\":{slot}, \"Hue\":{hue}, \"Sat\":{sat}"))
            .collect();
        format!(
            "{{ \"Status\":0, \"ListSize\":250, \"ColorList\": {} }}",
            object_array(&items)
        )
    }

    // -- mutations ---------------------------------------------------------

    fn illuminate_group(&mut self, body: &str) -> String {
        #[derive(Deserialize)]
        struct Req {
            #[serde(rename = "GroupNumber")]
            group_number: u8,
            #[serde(rename = "Intensity")]
            intensity: u8,
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        if req.intensity > 100 {
            return status_only(102);
        }
        match self
            .groups
            .iter_mut()
            .find(|g| g.number == req.group_number)
        {
            Some(group) => {
                group.intensity = req.intensity;
                status_only(0)
            }
            None => status_only(242),
        }
    }

    fn illuminate_theme(&mut self, body: &str) -> String {
        #[derive(Deserialize)]
        struct Req {
            // The firmware's own page sends this as a string; accept both.
            #[serde(rename = "ThemeIndex")]
            theme_index: serde_json::Value,
            #[serde(rename = "OnOff")]
            on_off: u8,
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        let Some(index) = value_as_u8(&req.theme_index) else {
            return status_only(251);
        };
        if index >= self.theme_capacity {
            return status_only(251);
        }
        let Some(theme) = self.themes.get(&index).cloned() else {
            return status_only(251);
        };
        if req.on_off == 0 {
            for group in &mut self.groups {
                group.intensity = 0;
            }
        } else {
            for (number, intensity, color) in &theme.groups {
                if let Some(group) = self.groups.iter_mut().find(|g| g.number == *number) {
                    group.intensity = *intensity;
                    group.color = *color;
                }
            }
        }
        if let Some(theme) = self.themes.get_mut(&index) {
            theme.on = req.on_off != 0;
        }
        status_only(0)
    }

    fn group_list_add(&mut self, body: &str) -> String {
        #[derive(Deserialize)]
        struct Req {
            #[serde(rename = "Name")]
            name: String,
            #[serde(rename = "GroupNumber")]
            group_number: u8,
            #[serde(rename = "Color", default)]
            color: u16,
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        if req.group_number == 0 || req.group_number > 250 {
            return status_only(242);
        }
        let name = truncate_name(&req.name);
        if self.groups.iter().any(|g| g.number == req.group_number) {
            return status_only(205);
        }
        if self.groups.iter().any(|g| g.name == name) {
            return status_only(202);
        }
        self.groups.push(SimGroup {
            name,
            number: req.group_number,
            intensity: 0,
            color: req.color,
        });
        status_only(0)
    }

    fn group_list_edit(&mut self, body: &str) -> String {
        #[derive(Deserialize)]
        struct Req {
            #[serde(rename = "Name")]
            name: String,
            #[serde(rename = "GroupNumber")]
            group_number: u8,
            #[serde(rename = "Color", default)]
            color: u16,
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        let name = truncate_name(&req.name);
        // A full-record upsert, name included — which is exactly why a client
        // must read before it writes.
        match self
            .groups
            .iter_mut()
            .find(|g| g.number == req.group_number)
        {
            Some(group) => {
                group.name = name;
                group.color = req.color;
                status_only(0)
            }
            // 201, not 242. Observed live: editing a group absent from the list
            // is a precondition failure, not a bad group number — the number can
            // be perfectly valid and driving real fixtures; it is the list
            // *entry* that is missing. GroupListAdd first.
            None => status_only(201),
        }
    }

    fn group_list_delete(&mut self, body: &str) -> String {
        let Some(name) = parse_named(body, "Name") else {
            return status_only(101);
        };
        let before = self.groups.len();
        self.groups.retain(|g| g.name != name);
        if self.groups.len() == before {
            status_only(201)
        } else {
            status_only(0)
        }
    }

    fn group_list_rename(&mut self, body: &str) -> String {
        let (Some(old), Some(new)) = (parse_named(body, "OldName"), parse_named(body, "NewName"))
        else {
            return status_only(101);
        };
        let new = truncate_name(&new);
        if self.groups.iter().any(|g| g.name == new) {
            return status_only(202);
        }
        match self.groups.iter_mut().find(|g| g.name == old) {
            Some(group) => {
                group.name = new;
                status_only(0)
            }
            None => status_only(201),
        }
    }

    fn group_list_reorder(&mut self, body: &str) -> String {
        #[derive(Deserialize)]
        struct Req {
            #[serde(rename = "GroupNumbers")]
            group_numbers: Vec<u8>,
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        let mut wanted = req.group_numbers.clone();
        wanted.sort_unstable();
        let mut have: Vec<u8> = self.groups.iter().map(|g| g.number).collect();
        have.sort_unstable();
        if wanted != have {
            return status_only(201);
        }
        let mut reordered = Vec::with_capacity(self.groups.len());
        for number in &req.group_numbers {
            if let Some(group) = self.groups.iter().find(|g| g.number == *number) {
                reordered.push(group.clone());
            }
        }
        self.groups = reordered;
        status_only(0)
    }

    fn theme_get(&self, body: &str) -> String {
        #[derive(Deserialize, Default)]
        struct Req {
            #[serde(rename = "ThemeIndex")]
            theme_index: Option<serde_json::Value>,
        }
        let req: Req = serde_json::from_str(body).unwrap_or_default();
        // A missing ThemeIndex answers 251, same as one past capacity.
        let Some(index) = req.theme_index.as_ref().and_then(value_as_u8) else {
            return r#"{ "Status":251, "Groups": [] }"#.to_string();
        };
        if index >= self.theme_capacity {
            return r#"{ "Status":251, "Groups": [] }"#.to_string();
        }
        let items: Vec<String> = self
            .themes
            .get(&index)
            .map(|theme| {
                theme
                    .groups
                    .iter()
                    .map(|(number, intensity, color)| {
                        format!(
                            "\"GroupNumber\":{number}, \"Intensity\":{intensity}, \"Color\":{color}"
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        // An existing-but-empty slot and an unoccupied-but-valid slot are
        // indistinguishable here, and both answer Status 0.
        format!("{{ \"Status\":0, \"Groups\": {} }}", object_array(&items))
    }

    fn theme_set(&mut self, body: &str) -> String {
        #[derive(Deserialize)]
        struct Group {
            #[serde(rename = "GroupNumber")]
            group_number: u8,
            #[serde(rename = "Intensity")]
            intensity: u8,
            #[serde(rename = "Color", default)]
            color: u16,
        }
        #[derive(Deserialize)]
        struct Req {
            #[serde(rename = "ThemeIndex")]
            theme_index: u8,
            #[serde(rename = "Groups")]
            groups: Vec<Group>,
        }
        if self.restricted {
            return status_only(252);
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        if req.theme_index >= self.theme_capacity {
            return status_only(243);
        }
        let entry = self.themes.entry(req.theme_index).or_default();
        entry.groups = req
            .groups
            .into_iter()
            .map(|g| (g.group_number, g.intensity, g.color))
            .collect();
        status_only(0)
    }

    fn theme_clear(&mut self, body: &str) -> String {
        if self.restricted {
            return status_only(252);
        }
        #[derive(Deserialize)]
        struct Req {
            #[serde(rename = "ThemeIndex")]
            theme_index: u8,
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        if req.theme_index >= self.theme_capacity {
            return status_only(243);
        }
        if let Some(theme) = self.themes.get_mut(&req.theme_index) {
            theme.groups.clear();
        }
        status_only(0)
    }

    fn theme_list_add(&mut self, body: &str) -> String {
        if self.restricted {
            return status_only(252);
        }
        #[derive(Deserialize)]
        struct Req {
            #[serde(rename = "ThemeIndex")]
            theme_index: u8,
            #[serde(rename = "Name")]
            name: String,
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        if req.theme_index >= self.theme_capacity {
            return status_only(243);
        }
        let name = truncate_name(&req.name);
        if self.themes.values().any(|t| t.name == name) {
            return status_only(202);
        }
        let entry = self.themes.entry(req.theme_index).or_default();
        entry.name = name;
        status_only(0)
    }

    fn theme_list_delete(&mut self, body: &str) -> String {
        // The documented behaviour here is 102, not 252 — the one place the
        // controller reports a restricted theme edit as an invalid request.
        if self.restricted {
            return status_only(102);
        }
        let Some(name) = parse_named(body, "Name") else {
            return status_only(101);
        };
        let before = self.themes.len();
        self.themes.retain(|_, theme| theme.name != name);
        if self.themes.len() == before {
            status_only(201)
        } else {
            status_only(0)
        }
    }

    fn theme_list_rename(&mut self, body: &str) -> String {
        if self.restricted {
            return status_only(252);
        }
        let (Some(old), Some(new)) = (parse_named(body, "OldName"), parse_named(body, "NewName"))
        else {
            return status_only(101);
        };
        let new = truncate_name(&new);
        if self.themes.values().any(|t| t.name == new) {
            return status_only(202);
        }
        match self.themes.values_mut().find(|t| t.name == old) {
            Some(theme) => {
                theme.name = new;
                status_only(0)
            }
            None => status_only(201),
        }
    }

    fn theme_list_reorder(&mut self, body: &str) -> String {
        if self.restricted {
            return status_only(252);
        }
        #[derive(Deserialize)]
        struct Req {
            #[serde(rename = "ThemeIndexes")]
            theme_indexes: Vec<u8>,
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        let mut wanted = req.theme_indexes.clone();
        wanted.sort_unstable();
        let mut have: Vec<u8> = self.themes.keys().copied().collect();
        have.sort_unstable();
        if wanted != have {
            return status_only(201);
        }
        status_only(0)
    }

    fn color_list_set(&mut self, body: &str) -> String {
        if !self.generation.supports_color() {
            return status_only(1);
        }
        #[derive(Deserialize)]
        struct Req {
            #[serde(rename = "C")]
            slot: u16,
            #[serde(rename = "Hue")]
            hue: u16,
            #[serde(rename = "Sat")]
            saturation: u16,
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        if req.slot == 0 || req.slot > 250 || req.hue > 359 || req.saturation > 100 {
            return status_only(151);
        }
        self.palette
            .insert(req.slot as u8, (req.hue, req.saturation as u8));
        status_only(0)
    }

    fn flash_lights(&mut self, body: &str) -> String {
        #[derive(Deserialize)]
        struct Req {
            #[serde(rename = "OnOff")]
            on_off: u8,
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        // Note what is *not* happening: no group intensity changes. The real
        // controller lights fixtures here without GroupListGet reflecting it.
        self.flash_mode = req.on_off != 0;
        status_only(0)
    }

    fn assign_light(&mut self, body: &str) -> String {
        #[derive(Deserialize)]
        struct Req {
            #[serde(rename = "SerialNumber")]
            serial_number: u32,
            #[serde(rename = "GroupNumber")]
            group_number: u8,
        }
        let Ok(req) = serde_json::from_str::<Req>(body) else {
            return status_only(101);
        };
        if req.serial_number == 0 {
            return status_only(102);
        }
        if !self.groups.iter().any(|g| g.number == req.group_number) {
            return status_only(242);
        }
        status_only(0)
    }

    // -- schedules and the clock ------------------------------------------

    fn get_schedule(&self, body: &str) -> String {
        #[derive(Deserialize, Default)]
        struct Req {
            #[serde(rename = "Program")]
            program: Option<u8>,
        }
        let req: Req = serde_json::from_str(body).unwrap_or_default();
        // A missing Program, or one past capacity, is reported as an
        // unparseable request rather than a range error.
        let Some(program) = req.program else {
            return status_only(101);
        };
        if program >= self.program_capacity {
            return status_only(101);
        }
        let stored = self.programs.get(&program).cloned().unwrap_or_default();
        let items: Vec<String> = stored
            .entries
            .iter()
            .map(|(kind, at, namespace, number, color, intensity)| {
                format!(
                    "\"Type\":{kind}, \"TimeOrOffset\":\"{at}\", \"GroupOrTheme\":{namespace}, \"Number\":{number}, \"Color\":{color}, \"Intensity\":{intensity}"
                )
            })
            .collect();
        format!(
            "{{ \"Status\":0, \"Program\":{program}, \"StartDate\":\"{}\", \"EndDate\":\"{}\", \"Exclusive\":{}, \"Days\": {}, \"Entries\":{}, \"Schedule\": {} }}",
            stored.start_date,
            stored.end_date,
            stored.exclusive,
            number_array(&stored.days),
            stored.entries.len(),
            object_array(&items)
        )
    }

    fn get_schedule_list(&self) -> String {
        // Only programs with entries are listed, the same way GetValidThemes
        // reports only populated theme slots.
        let items: Vec<String> = self
            .programs
            .iter()
            .filter(|(_, program)| !program.entries.is_empty())
            .map(|(index, program)| {
                format!(
                    "\"ProgramIndex\":{index}, \"StartDate\":\"{}\", \"EndDate\":\"{}\", \"Exclusive\":{}, \"Days\": {}",
                    program.start_date,
                    program.end_date,
                    program.exclusive,
                    number_array(&program.days)
                )
            })
            .collect();
        format!(
            "{{ \"Status\":0, \"ListSize\":{}, \"ScheduleList\": {} }}",
            items.len(),
            object_array(&items)
        )
    }

    fn set_schedule(&mut self, body: &str) -> String {
        #[derive(Deserialize)]
        struct Entry {
            #[serde(rename = "Type")]
            kind: u8,
            #[serde(rename = "TimeOrOffset")]
            at: String,
            #[serde(rename = "GroupOrTheme")]
            namespace: u8,
            #[serde(rename = "Number")]
            number: u8,
            #[serde(rename = "Color", default)]
            color: u16,
            #[serde(rename = "Intensity")]
            intensity: u8,
        }
        #[derive(Deserialize, Default)]
        struct Req {
            #[serde(rename = "Program")]
            program: Option<u8>,
            #[serde(rename = "StartDate", default)]
            start_date: Option<String>,
            #[serde(rename = "EndDate", default)]
            end_date: Option<String>,
            #[serde(rename = "Exclusive", default)]
            exclusive: u8,
            #[serde(rename = "Days", default)]
            days: Vec<u8>,
            #[serde(rename = "Schedule", default)]
            schedule: Vec<Entry>,
        }
        let req: Req = serde_json::from_str(body).unwrap_or_default();
        // Observed from the live controller: an empty body answers 243.
        let Some(program) = req.program else {
            return status_only(243);
        };
        if program >= self.program_capacity {
            return status_only(243);
        }
        let entry = self.programs.entry(program).or_default();
        if let Some(start) = req.start_date {
            entry.start_date = start;
        }
        if let Some(end) = req.end_date {
            entry.end_date = end;
        }
        entry.exclusive = req.exclusive;
        if !req.days.is_empty() {
            entry.days = req.days;
        }
        entry.entries = req
            .schedule
            .into_iter()
            .map(|e| (e.kind, e.at, e.namespace, e.number, e.color, e.intensity))
            .collect();
        status_only(0)
    }

    fn clear_schedule(&mut self, body: &str) -> String {
        #[derive(Deserialize, Default)]
        struct Req {
            #[serde(rename = "Program")]
            program: Option<u8>,
        }
        let req: Req = serde_json::from_str(body).unwrap_or_default();
        // Observed from the live controller: an empty body answers 244, a code
        // that appears in no published status list.
        let Some(program) = req.program else {
            return status_only(244);
        };
        if program >= self.program_capacity {
            return status_only(244);
        }
        if let Some(entry) = self.programs.get_mut(&program) {
            entry.entries.clear();
        }
        status_only(0)
    }

    fn get_time_date(&self) -> String {
        let (date, time, dst, auto, offset, sunrise, sunset) = &self.clock;
        // UTCOffset is sent with three decimal places, which is how half-hour
        // zones are expressed.
        format!(
            "{{ \"Status\":0, \"Date\":\"{date}\", \"Time\":\"{time}\", \"DST\":{dst}, \"Auto\":{auto}, \"UTCOffset\":{offset:.3}, \"Sunrise\":\"{sunrise}\", \"Sunset\":\"{sunset}\" }}"
        )
    }

    /// Whether this request should fail at the transport layer rather than
    /// produce a response. Exposed as
    /// [`Simulator::should_drop_for_test`] for the `simluxor` binary, which
    /// drops the connection instead of answering.
    pub fn should_drop_for_test(&mut self) -> bool {
        self.should_fail()
    }

    fn should_fail(&mut self) -> bool {
        if self.faults.offline {
            return true;
        }
        if self.faults.fail_next > 0 {
            self.faults.fail_next -= 1;
            return true;
        }
        if let Some(nth) = self.faults.drop_every_nth
            && nth > 0
            && (self.requests + 1).is_multiple_of(nth)
        {
            self.requests += 1;
            return true;
        }
        false
    }
}

/// Format an array of pre-rendered object bodies the way the controller's own
/// encoder does: `[ {"a":1 }, { "b":2 }]`.
///
/// The asymmetry is real — the first element has no space after its brace and
/// later ones do — and it is reproduced so the client parser is exercised
/// against the actual byte shape instead of a tidied-up one.
fn object_array(items: &[String]) -> String {
    if items.is_empty() {
        return "[]".to_string();
    }
    let mut out = String::from("[ ");
    for (i, item) in items.iter().enumerate() {
        if i == 0 {
            out.push_str(&format!("{{{item} }}"));
        } else {
            out.push_str(&format!(", {{ {item} }}"));
        }
    }
    out.push(']');
    out
}

/// Format a numeric array the way the controller does: `[ 1, 1, 1 ]`.
fn number_array(values: &[u8]) -> String {
    if values.is_empty() {
        return "[]".to_string();
    }
    let rendered: Vec<String> = values.iter().map(ToString::to_string).collect();
    format!("[ {} ]", rendered.join(", "))
}

fn status_only(status: u16) -> String {
    format!("{{ \"Status\":{status} }}")
}

fn truncate_name(name: &str) -> String {
    name.chars().take(crate::types::Name::MAX_LEN).collect()
}

/// Pull one string field out of a body without a dedicated struct — the
/// several `{"Name": ...}` shapes do not each deserve one.
fn parse_named(body: &str, field: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get(field)?
        .as_str()
        .map(ToString::to_string)
}

/// The firmware's diagnostic page sends `ThemeIndex` as a JSON string; the app
/// sends a number. Accept either.
fn value_as_u8(value: &serde_json::Value) -> Option<u8> {
    match value {
        serde_json::Value::Number(n) => n.as_u64().and_then(|v| u8::try_from(v).ok()),
        serde_json::Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Drives a [`Simulator`] through the transport trait, so integration tests
/// exercise the real client against a real protocol implementation with no
/// socket involved.
#[derive(Debug, Clone)]
pub struct SimTransport {
    sim: Arc<Mutex<Simulator>>,
}

impl SimTransport {
    pub fn new(sim: Simulator) -> Self {
        Self {
            sim: Arc::new(Mutex::new(sim)),
        }
    }

    pub fn shared(&self) -> Arc<Mutex<Simulator>> {
        Arc::clone(&self.sim)
    }

    /// Inspect or adjust the simulated controller mid-test.
    pub fn with<R>(&self, f: impl FnOnce(&mut Simulator) -> R) -> R {
        let mut sim = match self.sim.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut sim)
    }
}

impl LuxorTransport for SimTransport {
    fn request(
        &mut self,
        path: &str,
        body: &str,
    ) -> impl Future<Output = Result<String, TransportError>> + Send {
        let result = self.with(|sim| {
            if sim.should_fail() {
                Err(TransportError::Simulated(format!(
                    "injected failure for {path}"
                )))
            } else {
                Ok(sim.handle(path, body))
            }
        });
        std::future::ready(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reproduces_the_live_validation_values() {
        let mut sim = Simulator::new().with_name("lxtwo-000000000");

        assert_eq!(
            sim.handle("/ControllerName.json", "{}"),
            r#"{ "Status":0, "Controller":"lxtwo-000000000", "ConnType":"WiFi", "RSSI":53 }"#
        );
        assert_eq!(
            sim.handle("/GroupListGet.json", "{}"),
            r#"{ "Status":0, "GroupList": [ {"Name":"Group 1", "Grp":1, "Inten":100, "Colr":0 }] }"#
        );
        assert_eq!(
            sim.handle("/ThemeListGet.json", "{}"),
            r#"{ "Status":0, "Restricted":0, "ThemeList": [ {"Name":"New", "ThemeIndex":0, "OnOff":0 }] }"#
        );
        assert_eq!(
            sim.handle("/GetValidThemes.json", "{}"),
            r#"{ "Status":0, "ThemeIndexes": [ 0 ] }"#
        );
        assert_eq!(
            sim.handle("/ThemeGet.json", r#"{"ThemeIndex":0}"#),
            r#"{ "Status":0, "Groups": [ {"GroupNumber":1, "Intensity":100, "Color":4 }] }"#
        );
        assert_eq!(
            sim.handle("/ThemeGet.json", r#"{"ThemeIndex":1}"#),
            r#"{ "Status":0, "Groups": [] }"#
        );
        assert_eq!(
            sim.handle("/ColorWheelListGet.json", "{}"),
            r#"{ "Status":0, "ListSize":10, "CWList": [] }"#
        );
        assert_eq!(sim.handle("/Nonsense.json", "{}"), r#"{ "Status":1 }"#);
    }

    #[test]
    fn reproduces_the_factory_palette_byte_for_byte() {
        let mut sim = Simulator::new();
        let expected = r#"{ "Status":0, "ListSize":250, "ColorList": [ {"C":1, "Hue":43, "Sat":38 }, { "C":2, "Hue":35, "Sat":21 }, { "C":3, "Hue":180, "Sat":0 }, { "C":4, "Hue":0, "Sat":100 }, { "C":5, "Hue":120, "Sat":100 }, { "C":6, "Hue":235, "Sat":100 }, { "C":7, "Hue":0, "Sat":25 }, { "C":8, "Hue":120, "Sat":25 }, { "C":9, "Hue":200, "Sat":25 }, { "C":10, "Hue":275, "Sat":25 }] }"#;
        assert_eq!(sim.handle("/ColorListGet.json", "{}"), expected);
    }

    #[test]
    fn theme_capacity_is_forty_and_past_it_is_251() {
        let mut sim = Simulator::new();
        for index in 0..40 {
            let body = sim.handle("/ThemeGet.json", &format!(r#"{{"ThemeIndex":{index}}}"#));
            assert!(body.contains(r#""Status":0"#), "index {index}: {body}");
        }
        for index in 40..45 {
            let body = sim.handle("/ThemeGet.json", &format!(r#"{{"ThemeIndex":{index}}}"#));
            assert!(body.contains(r#""Status":251"#), "index {index}: {body}");
        }
        // A missing key behaves like an out-of-range index.
        assert!(
            sim.handle("/ThemeGet.json", "{}")
                .contains(r#""Status":251"#)
        );
    }

    #[test]
    fn dispatches_by_suffix_like_the_firmware() {
        let mut sim = Simulator::new();
        let direct = sim.handle("/ThemeGet.json", r#"{"ThemeIndex":0}"#);
        let prefixed = sim.handle("/XXThemeGet.json", r#"{"ThemeIndex":0}"#);
        let longer = sim.handle("/ZZZThemeGet.json", r#"{"ThemeIndex":0}"#);
        assert_eq!(direct, prefixed);
        assert_eq!(direct, longer);
        assert_eq!(
            sim.handle("/FooControllerName.json", "{}"),
            sim.handle("/ControllerName.json", "{}")
        );
        // A trailing typo does not match, and is reported as unknown.
        assert_eq!(sim.handle("/ThemeGetZZ.json", "{}"), r#"{ "Status":1 }"#);
        assert_eq!(
            sim.handle("/ColorListGetXX.json", "{}"),
            r#"{ "Status":1 }"#
        );
    }

    #[test]
    fn the_misspelled_delete_from_the_diagnostic_page_does_not_exist() {
        let mut sim = Simulator::new();
        // /luxor.js calls this. It answers Status 1 on real hardware, so the
        // page's delete button is simply broken.
        assert_eq!(
            sim.handle("/GroupListtDelete.json", r#"{"Name":"Group 1"}"#),
            r#"{ "Status":1 }"#
        );
        assert_eq!(sim.group_count(), 1);
        // The correctly spelled method is the real one.
        assert_eq!(
            sim.handle("/GroupListDelete.json", r#"{"Name":"Group 1"}"#),
            r#"{ "Status":0 }"#
        );
        assert_eq!(sim.group_count(), 0);
    }

    #[test]
    fn fixture_commands_inside_the_window_are_silently_dropped() {
        let mut sim = Simulator::new();
        assert_eq!(
            sim.handle(
                "/IlluminateGroup.json",
                r#"{"GroupNumber":1,"Intensity":10}"#
            ),
            r#"{ "Status":0 }"#
        );
        assert_eq!(sim.group_intensity(1), Some(10));

        // Second command arrives too soon: status still says 0, nothing changes.
        assert_eq!(
            sim.handle(
                "/IlluminateGroup.json",
                r#"{"GroupNumber":1,"Intensity":90}"#
            ),
            r#"{ "Status":0 }"#
        );
        assert_eq!(sim.group_intensity(1), Some(10));
        assert_eq!(sim.dropped_fixture_commands, 1);

        sim.advance_fixture_window();
        sim.handle(
            "/IlluminateGroup.json",
            r#"{"GroupNumber":1,"Intensity":90}"#,
        );
        assert_eq!(sim.group_intensity(1), Some(90));
    }

    #[test]
    fn illuminate_all_means_seventy_five_percent() {
        let mut sim = Simulator::new().with_groups(&[("a", 1, 0, 0), ("b", 2, 0, 0)]);
        sim.handle("/IlluminateAll.json", "{}");
        assert_eq!(sim.group_intensity(1), Some(75));
        assert_eq!(sim.group_intensity(2), Some(75));
    }

    #[test]
    fn illuminate_all_also_discards_the_colour_assignment() {
        // Found the hard way: a group set to a colour read back as colourless
        // straight after an IlluminateAll, with nothing else in between.
        let mut sim = Simulator::new().with_groups(&[("a", 1, 100, 5), ("b", 2, 100, 7)]);
        sim.handle("/IlluminateAll.json", "{}");
        assert_eq!(sim.group_color(1), Some(0));
        assert_eq!(sim.group_color(2), Some(0));
    }

    #[test]
    fn extinguish_all_preserves_the_colour_assignment() {
        // The contrast that makes the above specific to IlluminateAll rather
        // than a property of the broadcast commands in general.
        let mut sim = Simulator::new().with_groups(&[("a", 1, 100, 5)]);
        sim.handle("/ExtinguishAll.json", "{}");
        assert_eq!(sim.group_intensity(1), Some(0));
        assert_eq!(sim.group_color(1), Some(5));
    }

    #[test]
    fn extinguish_all_also_exits_flash_mode() {
        let mut sim = Simulator::new();
        sim.handle("/FlashLights.json", r#"{"OnOff":1}"#);
        assert!(sim.flash_mode());
        sim.advance_fixture_window();
        sim.handle("/ExtinguishAll.json", "{}");
        assert!(!sim.flash_mode());
        assert_eq!(sim.group_intensity(1), Some(0));
    }

    #[test]
    fn flash_mode_is_invisible_to_the_group_list() {
        let mut sim = Simulator::new().with_groups(&[("a", 1, 0, 0)]);
        sim.handle("/FlashLights.json", r#"{"OnOff":1}"#);
        // Fixtures are lit in reality; the API still reports zero.
        assert!(
            sim.handle("/GroupListGet.json", "{}")
                .contains(r#""Inten":0"#)
        );
    }

    #[test]
    fn editing_an_unlisted_group_is_a_precondition_failure() {
        // A group number can be valid and driving real fixtures while absent
        // from the naming table (protocol §3.1). Editing it then fails with
        // 201, and the caller must GroupListAdd first — which is precisely
        // what makes colour unreachable for an unlisted group, since the
        // colour lives in the list record.
        let mut sim = Simulator::new();
        assert_eq!(
            sim.handle(
                "/GroupListEdit.json",
                r#"{"Name":"Group 26","GroupNumber":26,"Color":4}"#
            ),
            r#"{ "Status":201 }"#
        );
        assert_eq!(sim.group_count(), 1, "nothing should have been created");

        // Add it, and the colour lands.
        assert_eq!(
            sim.handle(
                "/GroupListAdd.json",
                r#"{"Name":"Group 26","GroupNumber":26,"Color":4}"#
            ),
            r#"{ "Status":0 }"#
        );
        assert_eq!(sim.group_color(26), Some(4));
    }

    #[test]
    fn group_edit_clobbers_the_name_when_the_caller_guesses() {
        let mut sim = Simulator::new();
        assert_eq!(sim.group_name(1), Some("Group 1"));
        sim.handle(
            "/GroupListEdit.json",
            r#"{"Name":"","GroupNumber":1,"Color":7}"#,
        );
        // The upsert hazard the protocol doc warns about, demonstrated.
        assert_eq!(sim.group_name(1), Some(""));
        assert_eq!(sim.group_color(1), Some(7));
    }

    #[test]
    fn add_rejects_duplicate_numbers_and_names() {
        let mut sim = Simulator::new();
        assert!(
            sim.handle(
                "/GroupListAdd.json",
                r#"{"Name":"New","GroupNumber":1,"Color":0}"#
            )
            .contains("205")
        );
        assert!(
            sim.handle(
                "/GroupListAdd.json",
                r#"{"Name":"Group 1","GroupNumber":2,"Color":0}"#
            )
            .contains("202")
        );
        assert!(
            sim.handle(
                "/GroupListAdd.json",
                r#"{"Name":"Path","GroupNumber":2,"Color":0}"#
            )
            .contains(r#""Status":0"#)
        );
        assert_eq!(sim.group_count(), 2);
    }

    #[test]
    fn color_set_range_checks_report_151() {
        let mut sim = Simulator::new();
        assert!(
            sim.handle("/ColorListSet.json", r#"{"C":0,"Hue":0,"Sat":0}"#)
                .contains("151")
        );
        assert!(
            sim.handle("/ColorListSet.json", r#"{"C":251,"Hue":0,"Sat":0}"#)
                .contains("151")
        );
        assert!(
            sim.handle("/ColorListSet.json", r#"{"C":1,"Hue":360,"Sat":0}"#)
                .contains("151")
        );
        assert!(
            sim.handle("/ColorListSet.json", r#"{"C":1,"Hue":0,"Sat":101}"#)
                .contains("151")
        );
        assert!(
            sim.handle("/ColorListSet.json", r#"{"C":250,"Hue":120,"Sat":100}"#)
                .contains(r#""Status":0"#)
        );
        assert_eq!(sim.palette_entry(250), Some((120, 100)));
    }

    #[test]
    fn restricted_blocks_theme_writes() {
        let mut sim = Simulator::new().with_restricted(true);
        assert!(
            sim.handle("/ThemeListGet.json", "{}")
                .contains(r#""Restricted":1"#)
        );
        assert!(
            sim.handle("/ThemeSet.json", r#"{"ThemeIndex":0,"Groups":[]}"#)
                .contains("252")
        );
        assert!(
            sim.handle("/ThemeListAdd.json", r#"{"ThemeIndex":1,"Name":"x"}"#)
                .contains("252")
        );
        // The documented oddity: delete reports 102 rather than 252.
        assert!(
            sim.handle("/ThemeListDelete.json", r#"{"Name":"New"}"#)
                .contains("102")
        );
    }

    #[test]
    fn a_zd_has_no_colour_methods_and_long_spellings() {
        let mut sim = Simulator::zd();
        assert_eq!(sim.handle("/ColorListGet.json", "{}"), r#"{ "Status":1 }"#);
        assert_eq!(
            sim.handle("/ColorWheelListGet.json", "{}"),
            r#"{ "Status":1 }"#
        );
        let groups = sim.handle("/GroupListGet.json", "{}");
        assert!(groups.contains("\"GroupNumber\":1"), "{groups}");
        assert!(groups.contains("\"Intensity\":100"), "{groups}");
        assert!(!groups.contains("Colr"), "{groups}");
        // 26 slots, not 40.
        assert!(
            sim.handle("/ThemeGet.json", r#"{"ThemeIndex":26}"#)
                .contains("251")
        );
    }

    #[test]
    fn theme_activation_applies_stored_intensity_and_colour() {
        let mut sim = Simulator::new().with_groups(&[("a", 1, 0, 0)]);
        sim.handle("/IlluminateTheme.json", r#"{"ThemeIndex":0,"OnOff":1}"#);
        assert_eq!(sim.group_intensity(1), Some(100));
        assert_eq!(sim.group_color(1), Some(4));
    }

    #[test]
    fn theme_index_accepts_a_string_like_the_firmware_page_sends() {
        let mut sim = Simulator::new().with_groups(&[("a", 1, 0, 0)]);
        let body = sim.handle("/IlluminateTheme.json", r#"{"ThemeIndex":"0","OnOff":1}"#);
        assert_eq!(body, r#"{ "Status":0 }"#);
        assert_eq!(sim.group_intensity(1), Some(100));
    }

    #[test]
    fn reorder_requires_a_permutation() {
        let mut sim = Simulator::new().with_groups(&[("a", 1, 0, 0), ("b", 2, 0, 0)]);
        assert!(
            sim.handle("/GroupListReorder.json", r#"{"GroupNumbers":[1]}"#)
                .contains("201")
        );
        assert!(
            sim.handle("/GroupListReorder.json", r#"{"GroupNumbers":[2,1]}"#)
                .contains(r#""Status":0"#)
        );
    }

    #[test]
    fn get_is_only_for_web_assets() {
        let sim = Simulator::new();
        assert_eq!(sim.handle_get("/ControllerName.json").0, 404);
        assert_eq!(sim.handle_get("/").0, 200);
        assert_eq!(sim.handle_get("/luxor.js").0, 200);
    }

    #[test]
    fn reproduces_the_factory_schedule_byte_for_byte() {
        let mut sim = Simulator::new();
        let expected = r#"{ "Status":0, "Program":0, "StartDate":"none", "EndDate":"none", "Exclusive":0, "Days": [ 1, 1, 1, 1, 1, 1, 1 ], "Entries":4, "Schedule": [ {"Type":3, "TimeOrOffset":"-00:30", "GroupOrTheme":0, "Number":255, "Color":0, "Intensity":100 }, { "Type":1, "TimeOrOffset":"00:00", "GroupOrTheme":0, "Number":255, "Color":0, "Intensity":0 }, { "Type":1, "TimeOrOffset":"05:00", "GroupOrTheme":0, "Number":255, "Color":0, "Intensity":75 }, { "Type":2, "TimeOrOffset":"+00:30", "GroupOrTheme":0, "Number":255, "Color":0, "Intensity":0 }] }"#;
        assert_eq!(
            sim.handle("/GetSchedule.json", r#"{"Program":0}"#),
            expected
        );
    }

    #[test]
    fn reproduces_an_empty_program_byte_for_byte() {
        let mut sim = Simulator::new();
        let expected = r#"{ "Status":0, "Program":1, "StartDate":"none", "EndDate":"none", "Exclusive":0, "Days": [ 1, 1, 1, 1, 1, 1, 1 ], "Entries":0, "Schedule": [] }"#;
        assert_eq!(
            sim.handle("/GetSchedule.json", r#"{"Program":1}"#),
            expected
        );
    }

    #[test]
    fn reproduces_the_schedule_list_byte_for_byte() {
        let mut sim = Simulator::new();
        let expected = r#"{ "Status":0, "ListSize":1, "ScheduleList": [ {"ProgramIndex":0, "StartDate":"none", "EndDate":"none", "Exclusive":0, "Days": [ 1, 1, 1, 1, 1, 1, 1 ] }] }"#;
        assert_eq!(sim.handle("/GetScheduleList.json", "{}"), expected);
    }

    #[test]
    fn reproduces_the_clock_byte_for_byte() {
        let mut sim = Simulator::new();
        let expected = r#"{ "Status":0, "Date":"11/28/2026", "Time":"17:28:34", "DST":1, "Auto":1, "UTCOffset":-8.000, "Sunrise":"06:29", "Sunset":"16:43" }"#;
        assert_eq!(sim.handle("/GetTimeDate.json", "{}"), expected);
    }

    #[test]
    fn program_capacity_is_twenty_six_and_past_it_is_101() {
        let mut sim = Simulator::new();
        for program in 0..26 {
            let body = sim.handle("/GetSchedule.json", &format!(r#"{{"Program":{program}}}"#));
            assert!(body.contains(r#""Status":0"#), "program {program}: {body}");
        }
        for program in [26u8, 30, 31, 40] {
            let body = sim.handle("/GetSchedule.json", &format!(r#"{{"Program":{program}}}"#));
            assert!(
                body.contains(r#""Status":101"#),
                "program {program}: {body}"
            );
        }
    }

    #[test]
    fn a_missing_program_key_is_reported_per_method() {
        let mut sim = Simulator::new();
        // Each of the three answers a *different* code for the same mistake;
        // all three were observed on hardware.
        assert!(
            sim.handle("/GetSchedule.json", "{}")
                .contains(r#""Status":101"#)
        );
        assert!(
            sim.handle("/SetSchedule.json", "{}")
                .contains(r#""Status":243"#)
        );
        assert!(
            sim.handle("/ClearSchedule.json", "{}")
                .contains(r#""Status":244"#)
        );
    }

    #[test]
    fn there_is_no_method_to_set_the_clock() {
        // The gap this project cannot close: the clock is readable and not
        // writable. If a firmware ever adds one, this test fails and the
        // protocol doc needs revisiting.
        let mut sim = Simulator::new();
        for name in [
            "SetTimeDate",
            "SetTime",
            "SetDate",
            "SetClock",
            "SetDateTime",
            "SyncTime",
            "SetTimeZone",
        ] {
            assert_eq!(
                sim.handle(&format!("/{name}.json"), "{}"),
                r#"{ "Status":1 }"#,
                "{name} should not exist"
            );
        }
    }

    #[test]
    fn writing_and_clearing_a_program() {
        let mut sim = Simulator::new();
        let body = r#"{"Program":5,"StartDate":"none","EndDate":"none","Exclusive":0,
            "Days":[1,0,1,0,1,0,1],"Entries":1,
            "Schedule":[{"Type":3,"TimeOrOffset":"-00:15","GroupOrTheme":0,"Number":255,"Color":0,"Intensity":60}]}"#;
        assert_eq!(sim.handle("/SetSchedule.json", body), r#"{ "Status":0 }"#);
        assert_eq!(sim.program_entries(5), Some(1));
        assert_eq!(sim.program_days(5), Some(vec![1, 0, 1, 0, 1, 0, 1]));
        // Now it appears in the list.
        assert!(
            sim.handle("/GetScheduleList.json", "{}")
                .contains(r#""ProgramIndex":5"#)
        );

        assert_eq!(
            sim.handle("/ClearSchedule.json", r#"{"Program":5}"#),
            r#"{ "Status":0 }"#
        );
        assert_eq!(sim.program_entries(5), Some(0));
    }

    #[test]
    fn the_schedule_methods_are_suffix_dispatched_too() {
        let mut sim = Simulator::new();
        assert_eq!(
            sim.handle("/XXGetSchedule.json", r#"{"Program":0}"#),
            sim.handle("/GetSchedule.json", r#"{"Program":0}"#)
        );
        // And GetScheduleList must not be swallowed by GetSchedule: the
        // longest matching suffix wins.
        assert!(
            sim.handle("/GetScheduleList.json", "{}")
                .contains("ScheduleList")
        );
    }

    #[tokio::test]
    async fn sim_transport_injects_failures() {
        let transport = SimTransport::new(Simulator::new().with_faults(Faults {
            fail_next: 1,
            ..Faults::default()
        }));
        let mut t = transport.clone();
        assert!(t.request("/ControllerName.json", "{}").await.is_err());
        assert!(t.request("/ControllerName.json", "{}").await.is_ok());
    }
}

/// Serving the simulator over real HTTP.
///
/// Lives in the library rather than in the `simluxor` binary so the end-to-end
/// tests drive the same code the binary does — real sockets, real header
/// parsing, and in particular the real **absence** of `Content-Length`.
pub mod server {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::Simulator;

    const MAX_REQUEST_BYTES: usize = 64 * 1024;

    /// Accept connections until the listener errors or the task is dropped.
    pub async fn serve(listener: TcpListener, sim: Arc<Mutex<Simulator>>) {
        loop {
            let Ok((stream, _peer)) = listener.accept().await else {
                return;
            };
            let sim = Arc::clone(&sim);
            tokio::spawn(async move {
                let _ = handle_connection(stream, sim).await;
            });
        }
    }

    pub async fn handle_connection(
        mut stream: TcpStream,
        sim: Arc<Mutex<Simulator>>,
    ) -> std::io::Result<()> {
        let request = read_request(&mut stream).await?;
        let Some((method, path, body)) = parse_request(&request) else {
            return write_response(&mut stream, 400, "text/html", "400: Bad Request").await;
        };

        // An injected drop happens at the socket level: the client must see a
        // request that vanished, not a tidy error body.
        if lock(&sim).should_drop_for_test() {
            return Ok(());
        }

        if method == "GET" {
            let (code, content_type, body) = lock(&sim).handle_get(&path);
            return write_response(&mut stream, code, content_type, &body).await;
        }
        if method != "POST" {
            return write_response(&mut stream, 404, "text/html", "404: File not found").await;
        }

        let response = lock(&sim).handle(&path, &body);
        write_response(&mut stream, 200, "application/json", &response).await
    }

    fn lock(sim: &Arc<Mutex<Simulator>>) -> std::sync::MutexGuard<'_, Simulator> {
        match sim.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    async fn read_request(stream: &mut TcpStream) -> std::io::Result<String> {
        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 1024];
        loop {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read]);
            if buf.len() > MAX_REQUEST_BYTES {
                break;
            }
            if let Some(headers_end) = find(&buf, b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buf[..headers_end]).to_string();
                let content_length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buf.len() >= headers_end + 4 + content_length {
                    break;
                }
            }
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    fn parse_request(request: &str) -> Option<(String, String, String)> {
        let (headers, body) = request.split_once("\r\n\r\n").unwrap_or((request, ""));
        let mut parts = headers.lines().next()?.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        Some((method, path, body.to_string()))
    }

    /// Write the controller's exact header block: four headers, in this order,
    /// and **no `Content-Length`** — the body is delimited by the close.
    async fn write_response(
        stream: &mut TcpStream,
        code: u16,
        content_type: &str,
        body: &str,
    ) -> std::io::Result<()> {
        let reason = match code {
            200 => "OK",
            400 => "Bad Request",
            _ => "Not Found",
        };
        let head = format!(
            "HTTP/1.1 {code} {reason}\r\nConnection: close\r\nContent-Type: {content_type}\r\nCache-Control: no-cache\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body.as_bytes()).await?;
        stream.flush().await?;
        stream.shutdown().await
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        if needle.is_empty() || haystack.len() < needle.len() {
            return None;
        }
        haystack.windows(needle.len()).position(|w| w == needle)
    }
}

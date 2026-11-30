//! The wire boundary: method names, request bodies, response bodies
//! (protocol §4).
//!
//! Serde structs here mirror the controller's exact field spellings, including
//! the ones that differ by generation and the one method whose name is
//! misspelled in the firmware. Everything above this module uses
//! [`crate::types`]; conversion happens here and nowhere else.

use serde::{Deserialize, Serialize};

use crate::schedule::{
    ControllerTime, DayMask, Program, ProgramIndex, ScheduleEntry, ScheduleTarget, SeasonDate,
    Trigger, TriggerAt,
};
use crate::status::Status;
use crate::types::{
    ColorRef, ColorSlot, ControllerIdentity, DomainError, Generation, Group, GroupNumber, Hue,
    Intensity, Name, PaletteEntry, Saturation, ThemeGroup, ThemeIndex, ThemeListEntry,
};

/// Every method this client knows how to call.
///
/// The string form is what goes on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    ControllerName,
    GroupListGet,
    GroupListAdd,
    GroupListEdit,
    GroupListDelete,
    GroupListRename,
    GroupListReorder,
    GroupListClear,
    ThemeListGet,
    GetValidThemes,
    ThemeGet,
    ThemeSet,
    ThemeClear,
    ThemeListAdd,
    ThemeListDelete,
    ThemeListRename,
    ThemeListReorder,
    ThemeListClear,
    IlluminateGroup,
    IlluminateTheme,
    IlluminateAll,
    ExtinguishAll,
    ColorListGet,
    ColorListSet,
    ColorWheelListGet,
    FlashLights,
    AssignLight,
    // Scheduling and the clock. Verb-first, unlike most of the surface, and
    // undocumented outside this project — see `crate::schedule`.
    GetSchedule,
    GetScheduleList,
    SetSchedule,
    ClearSchedule,
    GetTimeDate,
}

impl Method {
    /// The method name as it must appear in the request path.
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::ControllerName => "ControllerName",
            Self::GroupListGet => "GroupListGet",
            Self::GroupListAdd => "GroupListAdd",
            Self::GroupListEdit => "GroupListEdit",
            Self::GroupListDelete => "GroupListDelete",
            Self::GroupListRename => "GroupListRename",
            Self::GroupListReorder => "GroupListReorder",
            Self::GroupListClear => "GroupListClear",
            Self::ThemeListGet => "ThemeListGet",
            Self::GetValidThemes => "GetValidThemes",
            Self::ThemeGet => "ThemeGet",
            Self::ThemeSet => "ThemeSet",
            Self::ThemeClear => "ThemeClear",
            Self::ThemeListAdd => "ThemeListAdd",
            Self::ThemeListDelete => "ThemeListDelete",
            Self::ThemeListRename => "ThemeListRename",
            Self::ThemeListReorder => "ThemeListReorder",
            Self::ThemeListClear => "ThemeListClear",
            Self::IlluminateGroup => "IlluminateGroup",
            Self::IlluminateTheme => "IlluminateTheme",
            Self::IlluminateAll => "IlluminateAll",
            Self::ExtinguishAll => "ExtinguishAll",
            Self::ColorListGet => "ColorListGet",
            Self::ColorListSet => "ColorListSet",
            Self::ColorWheelListGet => "ColorWheelListGet",
            Self::FlashLights => "FlashLights",
            Self::AssignLight => "AssignLight",
            Self::GetSchedule => "GetSchedule",
            Self::GetScheduleList => "GetScheduleList",
            Self::SetSchedule => "SetSchedule",
            Self::ClearSchedule => "ClearSchedule",
            Self::GetTimeDate => "GetTimeDate",
        }
    }

    /// Request path, e.g. `/IlluminateGroup.json`.
    pub fn path(self) -> String {
        format!("/{}.json", self.wire_name())
    }

    /// Whether this method pushes data to the fixtures. Those must be spaced at
    /// least [`crate::client::FIXTURE_COMMAND_SPACING`] apart or the controller
    /// silently drops them while still answering `Status:0` (protocol §1.3).
    pub fn pushes_to_fixtures(self) -> bool {
        matches!(
            self,
            Self::IlluminateGroup
                | Self::IlluminateTheme
                | Self::IlluminateAll
                | Self::ExtinguishAll
        )
    }

    /// Whether a timed-out call may have taken effect anyway. Reads are safe to
    /// retry; switching commands are not (protocol §1.3).
    pub fn is_retry_safe(self) -> bool {
        !self.mutates()
    }

    pub fn mutates(self) -> bool {
        !matches!(
            self,
            Self::ControllerName
                | Self::GroupListGet
                | Self::ThemeListGet
                | Self::GetValidThemes
                | Self::ThemeGet
                | Self::ColorListGet
                | Self::ColorWheelListGet
                | Self::GetSchedule
                | Self::GetScheduleList
                | Self::GetTimeDate
        )
    }

    /// Wipes the whole group or theme list. Gated behind config
    /// (`allow_destructive`) and never exercised against real hardware.
    pub fn is_destructive(self) -> bool {
        matches!(self, Self::GroupListClear | Self::ThemeListClear)
    }
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// `{}` — the body every parameterless method still expects.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Empty {}

#[derive(Debug, Clone, Serialize)]
pub struct IlluminateGroupReq {
    /// Long spelling, on every generation — even where the read path answers
    /// `Inten` (protocol §3.1).
    #[serde(rename = "GroupNumber")]
    pub group_number: u8,
    #[serde(rename = "Intensity")]
    pub intensity: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct IlluminateThemeReq {
    #[serde(rename = "ThemeIndex")]
    pub theme_index: u8,
    #[serde(rename = "OnOff")]
    pub on_off: u8,
}

/// Used by both `GroupListAdd` and `GroupListEdit`.
///
/// `GroupListEdit` is a **full-record upsert** — name, number and colour are all
/// written — so the caller must read the group first or clobber its name
/// (protocol §3.3).
#[derive(Debug, Clone, Serialize)]
pub struct GroupRecordReq {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "GroupNumber")]
    pub group_number: u8,
    #[serde(rename = "Color")]
    pub color: u16,
}

#[derive(Debug, Clone, Serialize)]
pub struct ByNameReq {
    #[serde(rename = "Name")]
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RenameReq {
    #[serde(rename = "OldName")]
    pub old_name: String,
    #[serde(rename = "NewName")]
    pub new_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct GroupReorderReq {
    #[serde(rename = "GroupNumbers")]
    pub group_numbers: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ThemeReorderReq {
    #[serde(rename = "ThemeIndexes")]
    pub theme_indexes: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ThemeIndexReq {
    #[serde(rename = "ThemeIndex")]
    pub theme_index: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct ThemeListAddReq {
    #[serde(rename = "ThemeIndex")]
    pub theme_index: u8,
    #[serde(rename = "Name")]
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ThemeSetReq {
    #[serde(rename = "ThemeIndex")]
    pub theme_index: u8,
    #[serde(rename = "Groups")]
    pub groups: Vec<ThemeGroupWire>,
}

/// A theme's per-group record. Long spellings here even on Luxor 2 — the theme
/// methods never adopted the short ones.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ThemeGroupWire {
    #[serde(rename = "GroupNumber")]
    pub group_number: u8,
    #[serde(rename = "Intensity")]
    pub intensity: u8,
    /// Absent on ZD-era firmware, which has no colour at all.
    #[serde(rename = "Color", default)]
    pub color: u16,
}

#[derive(Debug, Clone, Serialize)]
pub struct ColorListSetReq {
    #[serde(rename = "C")]
    pub slot: u8,
    #[serde(rename = "Hue")]
    pub hue: u16,
    #[serde(rename = "Sat")]
    pub saturation: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct OnOffReq {
    #[serde(rename = "OnOff")]
    pub on_off: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct AssignLightReq {
    #[serde(rename = "SerialNumber")]
    pub serial_number: u32,
    #[serde(rename = "GroupNumber")]
    pub group_number: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProgramReq {
    #[serde(rename = "Program")]
    pub program: u8,
}

/// `SetSchedule` body.
///
/// **Inferred, not verified.** The read shape is known exactly; this mirrors it
/// field for field, which is how every other Get/Set pair in this protocol
/// behaves. It has deliberately not been fired at live hardware, because a
/// wrong guess rewrites a real lighting schedule. Confirm with a capture of the
/// official app before trusting it.
#[derive(Debug, Clone, Serialize)]
pub struct SetScheduleReq {
    #[serde(rename = "Program")]
    pub program: u8,
    #[serde(rename = "StartDate")]
    pub start_date: String,
    #[serde(rename = "EndDate")]
    pub end_date: String,
    #[serde(rename = "Exclusive")]
    pub exclusive: u8,
    #[serde(rename = "Days")]
    pub days: Vec<u8>,
    #[serde(rename = "Entries")]
    pub entries: u8,
    #[serde(rename = "Schedule")]
    pub schedule: Vec<ScheduleEntryWire>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleEntryWire {
    #[serde(rename = "Type")]
    pub entry_type: u8,
    /// `"HH:MM"` for a fixed time, `"+HH:MM"`/`"-HH:MM"` for an astronomic
    /// offset. One field, two forms, disambiguated by `Type`.
    #[serde(rename = "TimeOrOffset")]
    pub time_or_offset: String,
    /// 0 selects the group namespace, 1 the theme namespace.
    #[serde(rename = "GroupOrTheme")]
    pub group_or_theme: u8,
    /// Member of that namespace; 255 with groups means every group.
    #[serde(rename = "Number")]
    pub number: u8,
    #[serde(rename = "Color", default)]
    pub color: u16,
    #[serde(rename = "Intensity")]
    pub intensity: u8,
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

/// The one field every response carries. Parsed first, so a non-zero status is
/// reported as a status rather than as a deserialisation failure of the fields
/// the controller omitted.
#[derive(Debug, Clone, Deserialize)]
pub struct StatusOnlyResp {
    #[serde(rename = "Status")]
    pub status: u16,
    /// Present on some firmware, absent on others.
    #[serde(rename = "StatusStr", default)]
    pub status_str: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ControllerNameResp {
    #[serde(rename = "Status")]
    pub status: u16,
    #[serde(rename = "Controller")]
    pub controller: String,
    #[serde(rename = "ConnType", default)]
    pub conn_type: Option<String>,
    #[serde(rename = "RSSI", default)]
    pub rssi: Option<i32>,
}

/// A group record as read back.
///
/// `Grp`/`Inten`/`Colr` on ZDC and Luxor 2, `GroupNumber`/`Intensity`/`Color` on
/// ZD. Both spellings are accepted because a client that assumes one breaks on
/// the other generation — a documented real-world failure.
#[derive(Debug, Clone, Deserialize)]
pub struct GroupWire {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Grp", alias = "GroupNumber")]
    pub group_number: u8,
    #[serde(rename = "Inten", alias = "Intensity")]
    pub intensity: u8,
    #[serde(rename = "Colr", alias = "Color", default)]
    pub color: u16,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GroupListResp {
    #[serde(rename = "Status")]
    pub status: u16,
    #[serde(rename = "GroupList", default)]
    pub group_list: Vec<GroupWire>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ThemeWire {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "ThemeIndex")]
    pub theme_index: u8,
    #[serde(rename = "OnOff", default)]
    pub on_off: u8,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ThemeListResp {
    #[serde(rename = "Status")]
    pub status: u16,
    /// Non-zero means the controller's setup menu has locked theme editing;
    /// theme writes will be refused. Checked before every theme mutation.
    #[serde(rename = "Restricted", default)]
    pub restricted: u8,
    #[serde(rename = "ThemeList", default)]
    pub theme_list: Vec<ThemeWire>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ValidThemesResp {
    #[serde(rename = "Status")]
    pub status: u16,
    #[serde(rename = "ThemeIndexes", default)]
    pub theme_indexes: Vec<u8>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ThemeGetResp {
    #[serde(rename = "Status")]
    pub status: u16,
    #[serde(rename = "Groups", default)]
    pub groups: Vec<ThemeGroupWire>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct ColorWire {
    #[serde(rename = "C")]
    pub slot: u8,
    #[serde(rename = "Hue")]
    pub hue: u16,
    #[serde(rename = "Sat")]
    pub saturation: u8,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ColorListResp {
    #[serde(rename = "Status")]
    pub status: u16,
    #[serde(rename = "ListSize", default)]
    pub list_size: u16,
    #[serde(rename = "ColorList", default)]
    pub color_list: Vec<ColorWire>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ColorWheelListResp {
    #[serde(rename = "Status")]
    pub status: u16,
    #[serde(rename = "ListSize", default)]
    pub list_size: u16,
    /// Entry structure is undocumented and was empty on every controller
    /// observed, so the raw JSON is kept rather than guessed at
    /// (protocol §6.4).
    #[serde(rename = "CWList", default)]
    pub cw_list: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GetScheduleResp {
    #[serde(rename = "Status")]
    pub status: u16,
    #[serde(rename = "Program")]
    pub program: u8,
    #[serde(rename = "StartDate", default)]
    pub start_date: String,
    #[serde(rename = "EndDate", default)]
    pub end_date: String,
    #[serde(rename = "Exclusive", default)]
    pub exclusive: u8,
    #[serde(rename = "Days", default)]
    pub days: Vec<u8>,
    /// The controller's own count. Trusted only as a cross-check against
    /// `Schedule.len()`.
    #[serde(rename = "Entries", default)]
    pub entries: u8,
    #[serde(rename = "Schedule", default)]
    pub schedule: Vec<ScheduleEntryWire>,
}

/// One entry of `GetScheduleList` — the per-program header, without entries.
#[derive(Debug, Clone, Deserialize)]
pub struct ScheduleListEntryWire {
    #[serde(rename = "ProgramIndex")]
    pub program_index: u8,
    #[serde(rename = "StartDate", default)]
    pub start_date: String,
    #[serde(rename = "EndDate", default)]
    pub end_date: String,
    #[serde(rename = "Exclusive", default)]
    pub exclusive: u8,
    #[serde(rename = "Days", default)]
    pub days: Vec<u8>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GetScheduleListResp {
    #[serde(rename = "Status")]
    pub status: u16,
    #[serde(rename = "ListSize", default)]
    pub list_size: u16,
    #[serde(rename = "ScheduleList", default)]
    pub schedule_list: Vec<ScheduleListEntryWire>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GetTimeDateResp {
    #[serde(rename = "Status")]
    pub status: u16,
    #[serde(rename = "Date")]
    pub date: String,
    #[serde(rename = "Time")]
    pub time: String,
    #[serde(rename = "DST", default)]
    pub dst: u8,
    /// Whether the controller applies DST itself.
    #[serde(rename = "Auto", default)]
    pub auto: u8,
    /// Hours east of UTC, fractional so half-hour zones work.
    #[serde(rename = "UTCOffset", default)]
    pub utc_offset: f64,
    #[serde(rename = "Sunrise", default)]
    pub sunrise: Option<String>,
    #[serde(rename = "Sunset", default)]
    pub sunset: Option<String>,
}

// ---------------------------------------------------------------------------
// Wire -> domain
// ---------------------------------------------------------------------------

/// A response that parsed, but whose contents are not representable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("field {field}: {source}")]
    Domain {
        field: &'static str,
        #[source]
        source: DomainError,
    },
}

fn domain<T>(field: &'static str, result: Result<T, DomainError>) -> Result<T, DecodeError> {
    result.map_err(|source| DecodeError::Domain { field, source })
}

impl StatusOnlyResp {
    pub fn decoded_status(&self) -> Status {
        Status::from_code(self.status)
    }
}

impl ControllerNameResp {
    pub fn into_identity(self) -> ControllerIdentity {
        ControllerIdentity {
            generation: Generation::from_controller_name(&self.controller),
            name: self.controller,
            connection: self.conn_type,
            rssi: self.rssi,
        }
    }
}

impl GroupWire {
    pub fn into_group(self) -> Result<Group, DecodeError> {
        Ok(Group {
            number: domain("Grp", GroupNumber::new(self.group_number))?,
            // A group with a blank name is legal on the controller even though
            // names are its delete/rename key; keep it addressable by number
            // rather than dropping the whole group.
            name: Name::new(&self.name).unwrap_or_else(|_| {
                Name::new(&format!("Group {}", self.group_number))
                    .unwrap_or_else(|_| Name::new("Group").expect("literal is non-empty"))
            }),
            intensity: domain("Inten", Intensity::new(self.intensity))?,
            color: ColorRef::from_wire(self.color),
        })
    }
}

impl ThemeWire {
    pub fn into_entry(self) -> Result<ThemeListEntry, DecodeError> {
        Ok(ThemeListEntry {
            index: domain("ThemeIndex", ThemeIndex::new(self.theme_index))?,
            name: Name::new(&self.name).unwrap_or_else(|_| {
                Name::new(&format!("Theme {}", self.theme_index))
                    .unwrap_or_else(|_| Name::new("Theme").expect("literal is non-empty"))
            }),
            on: self.on_off != 0,
        })
    }
}

impl ThemeGroupWire {
    pub fn into_theme_group(self) -> Result<ThemeGroup, DecodeError> {
        Ok(ThemeGroup {
            number: domain("GroupNumber", GroupNumber::new(self.group_number))?,
            intensity: domain("Intensity", Intensity::new(self.intensity))?,
            color: ColorRef::from_wire(self.color),
        })
    }

    pub fn from_theme_group(value: ThemeGroup) -> Self {
        Self {
            group_number: value.number.get(),
            intensity: value.intensity.get(),
            color: value.color.to_wire(),
        }
    }
}

impl ColorWire {
    /// Returns `None` for the empty-slot sentinel rather than a bogus red
    /// (protocol §3.3).
    pub fn into_entry(self) -> Result<Option<PaletteEntry>, DecodeError> {
        if PaletteEntry::is_empty_sentinel(self.hue, self.saturation) {
            return Ok(None);
        }
        Ok(Some(PaletteEntry {
            slot: domain("C", ColorSlot::new(self.slot))?,
            hue: domain("Hue", Hue::new(self.hue))?,
            saturation: domain("Sat", Saturation::new(self.saturation))?,
        }))
    }
}

impl ScheduleEntryWire {
    pub fn into_entry(self) -> Result<ScheduleEntry, DecodeError> {
        let trigger = Trigger::from_wire(self.entry_type);
        Ok(ScheduleEntry {
            trigger,
            at: domain(
                "TimeOrOffset",
                TriggerAt::parse(&self.time_or_offset, trigger),
            )?,
            target: ScheduleTarget::from_wire(self.group_or_theme, self.number),
            color: ColorRef::from_wire(self.color),
            intensity: domain("Intensity", Intensity::new(self.intensity))?,
        })
    }

    pub fn from_entry(entry: ScheduleEntry) -> Self {
        let (group_or_theme, number) = entry.target.to_wire();
        Self {
            entry_type: entry.trigger.to_wire(),
            time_or_offset: entry.at.to_wire(),
            group_or_theme,
            number,
            color: entry.color.to_wire(),
            intensity: entry.intensity.get(),
        }
    }
}

impl GetScheduleResp {
    pub fn into_program(self) -> Result<Program, DecodeError> {
        let index = domain("Program", ProgramIndex::new(self.program))?;
        let entries = self
            .schedule
            .into_iter()
            .map(ScheduleEntryWire::into_entry)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Program {
            index,
            start_date: SeasonDate::from_wire(&self.start_date),
            end_date: SeasonDate::from_wire(&self.end_date),
            exclusive: self.exclusive != 0,
            days: DayMask::from_wire(&self.days),
            entries,
        })
    }
}

impl GetTimeDateResp {
    pub fn into_controller_time(self) -> ControllerTime {
        ControllerTime {
            date: self.date,
            time: self.time,
            dst: self.dst != 0,
            auto_dst: self.auto != 0,
            utc_offset_hours: self.utc_offset,
            sunrise: self.sunrise.filter(|value| !value.trim().is_empty()),
            sunset: self.sunset.filter(|value| !value.trim().is_empty()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every fixture below is a verbatim response from the live controller;
    // see docs/luxor-protocol.md "Validation values".

    #[test]
    fn the_delete_method_uses_the_api_spelling_not_the_javascript_one() {
        // The controller's own /luxor.js calls "GroupListtDelete.json", with
        // two Ts, and that was documented here as a firmware quirk. It is not:
        // the API implements the correctly spelled method, and the misspelled
        // path answers Status 1. The typo is a bug in the factory diagnostic
        // page, whose delete button therefore does nothing.
        assert_eq!(Method::GroupListDelete.wire_name(), "GroupListDelete");
        assert_eq!(Method::GroupListDelete.path(), "/GroupListDelete.json");
    }

    #[test]
    fn classifies_pacing_and_retry_safety() {
        assert!(Method::IlluminateGroup.pushes_to_fixtures());
        assert!(Method::ExtinguishAll.pushes_to_fixtures());
        assert!(!Method::GroupListGet.pushes_to_fixtures());
        assert!(!Method::ColorListSet.pushes_to_fixtures());

        assert!(Method::GroupListGet.is_retry_safe());
        assert!(!Method::IlluminateGroup.is_retry_safe());
        assert!(Method::GroupListClear.is_destructive());
        assert!(!Method::GroupListDelete.is_destructive());
    }

    #[test]
    fn parses_controller_name() {
        let body =
            r#"{ "Status":0, "Controller":"lxtwo-000000000", "ConnType":"WiFi", "RSSI":53 }"#;
        let resp: ControllerNameResp = serde_json::from_str(body).unwrap();
        assert_eq!(resp.status, 0);
        let identity = resp.into_identity();
        assert_eq!(identity.generation, Generation::LxTwo);
        assert_eq!(identity.connection.as_deref(), Some("WiFi"));
        assert_eq!(identity.rssi, Some(53));
    }

    #[test]
    fn parses_short_spelling_group_list() {
        let body = r#"{ "Status":0, "GroupList": [ {"Name":"Group 1", "Grp":1, "Inten":100, "Colr":0 }] }"#;
        let resp: GroupListResp = serde_json::from_str(body).unwrap();
        let group = resp
            .group_list
            .into_iter()
            .next()
            .unwrap()
            .into_group()
            .unwrap();
        assert_eq!(group.number.get(), 1);
        assert_eq!(group.intensity.get(), 100);
        assert_eq!(group.color, ColorRef::None);
        assert_eq!(group.name.as_str(), "Group 1");
    }

    #[test]
    fn parses_long_spelling_group_list_too() {
        // A ZD answers with the long spellings. Same parser, no branch.
        let body = r#"{ "Status":0, "GroupList": [ {"Name":"Path",
            "GroupNumber":7, "Intensity":55, "Color":4 }] }"#;
        let resp: GroupListResp = serde_json::from_str(body).unwrap();
        let group = resp
            .group_list
            .into_iter()
            .next()
            .unwrap()
            .into_group()
            .unwrap();
        assert_eq!(group.number.get(), 7);
        assert_eq!(group.intensity.get(), 55);
        assert_eq!(group.color, ColorRef::Slot(ColorSlot::new(4).unwrap()));
    }

    #[test]
    fn parses_theme_list_with_restricted_flag() {
        let body = r#"{ "Status":0, "Restricted":0, "ThemeList": [ {"Name":"New", "ThemeIndex":0, "OnOff":0 }] }"#;
        let resp: ThemeListResp = serde_json::from_str(body).unwrap();
        assert_eq!(resp.restricted, 0);
        let entry = resp
            .theme_list
            .into_iter()
            .next()
            .unwrap()
            .into_entry()
            .unwrap();
        assert_eq!(entry.index.get(), 0);
        assert!(!entry.on);
    }

    #[test]
    fn parses_theme_definition() {
        let body = r#"{ "Status":0, "Groups": [ {"GroupNumber":1, "Intensity":100, "Color":4 }] }"#;
        let resp: ThemeGetResp = serde_json::from_str(body).unwrap();
        let tg = resp.groups[0].into_theme_group().unwrap();
        assert_eq!(tg.number.get(), 1);
        assert_eq!(tg.color, ColorRef::Slot(ColorSlot::new(4).unwrap()));
    }

    #[test]
    fn an_error_response_still_decodes_instead_of_failing_to_parse() {
        // The controller answers errors with the payload fields missing or
        // empty. If those responses failed to deserialise, every status would
        // be reported as a parse error and the actual complaint would be lost
        // — which is why the client checks Status against a status-only view
        // before decoding the full type.
        let over: ThemeGetResp = serde_json::from_str(r#"{ "Status":251, "Groups": [] }"#).unwrap();
        assert_eq!(Status::from_code(over.status), Status::BadThemeIndex);

        // The payload key absent entirely, not merely empty.
        let bare: ThemeGetResp = serde_json::from_str(r#"{ "Status":251 }"#).unwrap();
        assert_eq!(Status::from_code(bare.status), Status::BadThemeIndex);
        assert!(bare.groups.is_empty());

        let bare: GroupListResp = serde_json::from_str(r#"{ "Status":242 }"#).unwrap();
        assert_eq!(Status::from_code(bare.status), Status::BadGroupNumber);

        let bare: ColorListResp = serde_json::from_str(r#"{ "Status":1 }"#).unwrap();
        assert!(bare.color_list.is_empty());
    }

    #[test]
    fn parses_the_factory_palette() {
        let body = r#"{ "Status":0, "ListSize":250, "ColorList": [ {"C":1, "Hue":43, "Sat":38 },
            { "C":2, "Hue":35, "Sat":21 }, { "C":3, "Hue":180, "Sat":0 },
            { "C":4, "Hue":0, "Sat":100 }, { "C":5, "Hue":120, "Sat":100 },
            { "C":6, "Hue":235, "Sat":100 }, { "C":7, "Hue":0, "Sat":25 },
            { "C":8, "Hue":120, "Sat":25 }, { "C":9, "Hue":200, "Sat":25 },
            { "C":10, "Hue":275, "Sat":25 }] }"#;
        let resp: ColorListResp = serde_json::from_str(body).unwrap();
        assert_eq!(resp.list_size, 250);
        assert_eq!(resp.color_list.len(), 10);
        let first = resp.color_list[0].into_entry().unwrap().unwrap();
        assert_eq!(first.slot.get(), 1);
        assert_eq!(first.hue.get(), 43);
        assert_eq!(first.saturation.get(), 38);
    }

    #[test]
    fn drops_empty_palette_slots() {
        let sentinel = ColorWire {
            slot: 99,
            hue: 360,
            saturation: 100,
        };
        assert_eq!(sentinel.into_entry().unwrap(), None);
    }

    #[test]
    fn colour_wheel_entries_of_any_shape_survive_parsing() {
        // CWList's entry structure is undocumented: every controller seen so
        // far returns it empty, so there is nothing to model. It is therefore
        // typed as raw JSON on purpose, and whatever a populated one turns out
        // to contain must round-trip rather than fail the whole response.
        // Tightening this into a struct is the mistake this test exists to
        // catch.
        let body = r#"{ "Status":0, "ListSize":10, "CWList": [
            {"CW":1, "Speed":5, "Colors":[1,2,3]}, 7, "whatever", null ] }"#;
        let resp: ColorWheelListResp = serde_json::from_str(body).unwrap();
        assert_eq!(resp.cw_list.len(), 4);
        assert_eq!(resp.cw_list[0]["Speed"], 5);
    }

    #[test]
    fn unknown_method_body_parses_as_status_only() {
        let resp: StatusOnlyResp = serde_json::from_str(r#"{ "Status":1 }"#).unwrap();
        assert!(resp.decoded_status().is_unsupported());
        assert!(resp.status_str.is_none());
    }

    #[test]
    fn requests_serialise_with_long_field_spellings() {
        let body = serde_json::to_string(&IlluminateGroupReq {
            group_number: 3,
            intensity: 40,
        })
        .unwrap();
        assert_eq!(body, r#"{"GroupNumber":3,"Intensity":40}"#);

        let body = serde_json::to_string(&ColorListSetReq {
            slot: 250,
            hue: 120,
            saturation: 100,
        })
        .unwrap();
        assert_eq!(body, r#"{"C":250,"Hue":120,"Sat":100}"#);
    }
}

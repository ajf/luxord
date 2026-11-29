//! Schedule programs and the controller clock (protocol §4.7).
//!
//! This surface is **not documented anywhere else**. Every published
//! description of the Luxor protocol — and this project's own first probe —
//! concluded that scheduling was unreachable over the network, because the
//! obvious names (`ScheduleGet`, `ScheduleListGet`, `ProgramListGet`) all
//! answer `Status:1`.
//!
//! They were the wrong names. The scheduling methods are **verb-first**
//! (`GetSchedule`, `GetScheduleList`, `GetTimeDate`, `SetSchedule`,
//! `ClearSchedule`), the same convention as `GetValidThemes`, and
//! `GetSchedule` takes a `Program` key rather than an index named after a
//! schedule.
//!
//! So the facepack's astronomic clock *is* reachable: programs can be read and
//! written, and the controller's time, DST state, UTC offset and computed
//! sunrise/sunset can be read.
//!
//! What is still missing is any way to **set** the clock: no `SetTimeDate`,
//! `SetTime`, `SetDateTime`, `SyncTime` or `SetTimeZone` exists. The clock is
//! set at the facepack. That is why [`ControllerTime::skew_seconds`] exists —
//! if the daemon cannot correct the clock, the least it can do is tell you
//! when it has drifted.

use std::fmt;

use crate::types::{ColorRef, DomainError, GroupNumber, Intensity, ThemeIndex};

/// A schedule program slot.
///
/// 26 slots answer (`Program` 0..=25); 26 and above return
/// `Status::UnparseableRequest`. Measured by bisection against hardware — the
/// same count as the ZD/ZDC theme table, which is probably not a coincidence.
///
/// Note that FX Luminaire's own documentation describes only seven programs,
/// "A" through "G": the wire protocol exposes considerably more slots than the
/// facepack UI labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProgramIndex(u8);

impl ProgramIndex {
    /// Highest slot observed to answer.
    pub const MAX: u8 = 25;

    pub fn new(value: u8) -> Result<Self, DomainError> {
        if value <= Self::MAX {
            Ok(Self(value))
        } else {
            Err(DomainError::ProgramIndex(u16::from(value)))
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }

    /// The facepack labels the first seven programs A..G.
    pub fn facepack_letter(self) -> Option<char> {
        (self.0 < 7).then(|| (b'A' + self.0) as char)
    }
}

impl fmt::Display for ProgramIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.facepack_letter() {
            Some(letter) => write!(f, "{}({letter})", self.0),
            None => write!(f, "{}", self.0),
        }
    }
}

/// What fires a schedule entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Wire `Type` 1 — a wall-clock time.
    FixedTime,
    /// Wire `Type` 2 — relative to sunrise.
    Sunrise,
    /// Wire `Type` 3 — relative to sunset.
    Sunset,
    /// Preserved rather than discarded; the type space is not fully mapped.
    Other(u8),
}

impl Trigger {
    pub fn from_wire(value: u8) -> Self {
        match value {
            1 => Self::FixedTime,
            2 => Self::Sunrise,
            3 => Self::Sunset,
            other => Self::Other(other),
        }
    }

    pub fn to_wire(self) -> u8 {
        match self {
            Self::FixedTime => 1,
            Self::Sunrise => 2,
            Self::Sunset => 3,
            Self::Other(value) => value,
        }
    }

    pub fn is_astronomic(self) -> bool {
        matches!(self, Self::Sunrise | Self::Sunset)
    }
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FixedTime => f.write_str("time"),
            Self::Sunrise => f.write_str("sunrise"),
            Self::Sunset => f.write_str("sunset"),
            Self::Other(value) => write!(f, "type{value}"),
        }
    }
}

/// When an entry fires: a wall-clock time, or a signed offset from an
/// astronomic event.
///
/// Both forms share one wire field, `TimeOrOffset`, distinguished by `Type`:
/// `"05:00"` for a fixed time, `"-00:30"` or `"+00:30"` for an offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerAt {
    Clock {
        hour: u8,
        minute: u8,
    },
    /// Signed minutes relative to sunrise or sunset.
    Offset {
        minutes: i16,
    },
}

impl TriggerAt {
    /// Parse `TimeOrOffset`, using `Type` to decide which form it is.
    ///
    /// The leading sign corroborates but does not decide: a fixed time is
    /// written without one, and an offset of zero could legitimately appear
    /// either way.
    pub fn parse(raw: &str, trigger: Trigger) -> Result<Self, DomainError> {
        let raw = raw.trim();
        let bad = || DomainError::TriggerTime(raw.to_string());

        let (sign, digits) = match raw.strip_prefix('-') {
            Some(rest) => (-1i16, rest),
            None => match raw.strip_prefix('+') {
                Some(rest) => (1, rest),
                None => (1, raw),
            },
        };
        let (hours, minutes) = digits.split_once(':').ok_or_else(bad)?;
        let hours: i16 = hours.parse().map_err(|_| bad())?;
        let minutes: i16 = minutes.parse().map_err(|_| bad())?;
        if !(0..60).contains(&minutes) {
            return Err(bad());
        }

        if trigger.is_astronomic() {
            Ok(Self::Offset {
                minutes: sign * (hours * 60 + minutes),
            })
        } else {
            if !(0..24).contains(&hours) {
                return Err(bad());
            }
            Ok(Self::Clock {
                hour: hours as u8,
                minute: minutes as u8,
            })
        }
    }

    /// Render back to the wire form. Offsets always carry an explicit sign,
    /// which is how the controller writes them.
    pub fn to_wire(self) -> String {
        match self {
            Self::Clock { hour, minute } => format!("{hour:02}:{minute:02}"),
            Self::Offset { minutes } => {
                let sign = if minutes < 0 { '-' } else { '+' };
                let absolute = minutes.abs();
                format!("{sign}{:02}:{:02}", absolute / 60, absolute % 60)
            }
        }
    }
}

impl fmt::Display for TriggerAt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_wire())
    }
}

/// What an entry acts on.
///
/// `GroupOrTheme` selects the namespace and `Number` the member; `Number` 255
/// with the group namespace means every group, which is how the factory
/// default program is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleTarget {
    AllGroups,
    Group(GroupNumber),
    Theme(ThemeIndex),
    /// An unmapped namespace/number combination, kept verbatim so a round trip
    /// does not silently rewrite it.
    Other {
        namespace: u8,
        number: u8,
    },
}

impl ScheduleTarget {
    pub const ALL_GROUPS: u8 = 255;

    pub fn from_wire(namespace: u8, number: u8) -> Self {
        match namespace {
            0 if number == Self::ALL_GROUPS => Self::AllGroups,
            0 => match GroupNumber::new(number) {
                Ok(group) => Self::Group(group),
                Err(_) => Self::Other { namespace, number },
            },
            1 => match ThemeIndex::new(number) {
                Ok(theme) => Self::Theme(theme),
                Err(_) => Self::Other { namespace, number },
            },
            _ => Self::Other { namespace, number },
        }
    }

    /// `(GroupOrTheme, Number)`.
    pub fn to_wire(self) -> (u8, u8) {
        match self {
            Self::AllGroups => (0, Self::ALL_GROUPS),
            Self::Group(group) => (0, group.get()),
            Self::Theme(theme) => (1, theme.get()),
            Self::Other { namespace, number } => (namespace, number),
        }
    }
}

impl fmt::Display for ScheduleTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllGroups => f.write_str("all groups"),
            Self::Group(group) => write!(f, "group {group}"),
            Self::Theme(theme) => write!(f, "theme {theme}"),
            Self::Other { namespace, number } => write!(f, "ns{namespace}/{number}"),
        }
    }
}

/// Which days a program runs on.
///
/// Seven flags, as the controller sends them. **Which weekday index 0 is has
/// not been determined** — the only system observed had all seven set, so
/// there was nothing to correlate. Until a capture settles it, the mask is
/// carried through positionally and never relabelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayMask([bool; 7]);

impl DayMask {
    pub const EVERY_DAY: Self = Self([true; 7]);

    pub fn from_wire(values: &[u8]) -> Self {
        let mut days = [false; 7];
        for (slot, value) in days.iter_mut().zip(values.iter()) {
            *slot = *value != 0;
        }
        Self(days)
    }

    pub fn to_wire(self) -> Vec<u8> {
        self.0.iter().map(|day| u8::from(*day)).collect()
    }

    pub fn as_array(self) -> [bool; 7] {
        self.0
    }

    pub fn is_every_day(self) -> bool {
        self.0.iter().all(|day| *day)
    }

    pub fn count(self) -> usize {
        self.0.iter().filter(|day| **day).count()
    }
}

impl fmt::Display for DayMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_every_day() {
            return f.write_str("every day");
        }
        let flags: String = self
            .0
            .iter()
            .map(|day| if *day { '1' } else { '0' })
            .collect();
        write!(f, "days[{flags}]")
    }
}

/// One scheduled action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleEntry {
    pub trigger: Trigger,
    pub at: TriggerAt,
    pub target: ScheduleTarget,
    pub color: ColorRef,
    pub intensity: Intensity,
}

impl fmt::Display for ScheduleEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} -> {} at {}%",
            self.trigger, self.at, self.target, self.intensity
        )
    }
}

/// A seasonal date bound. The controller writes `"none"` when unset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeasonDate {
    None,
    /// Kept as the controller's own string. Only `"none"` has been observed on
    /// hardware, so no format is assumed for the set case.
    On(String),
}

impl SeasonDate {
    pub fn from_wire(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("none") {
            Self::None
        } else {
            Self::On(raw.trim().to_string())
        }
    }

    pub fn to_wire(&self) -> String {
        match self {
            Self::None => "none".to_string(),
            Self::On(value) => value.clone(),
        }
    }

    pub fn is_set(&self) -> bool {
        matches!(self, Self::On(_))
    }
}

/// A complete schedule program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub index: ProgramIndex,
    pub start_date: SeasonDate,
    pub end_date: SeasonDate,
    /// Non-zero on the wire. Semantics not confirmed; the facepack's programme
    /// model has an "exclusive" notion, and the flag is carried through rather
    /// than interpreted.
    pub exclusive: bool,
    pub days: DayMask,
    pub entries: Vec<ScheduleEntry>,
}

impl Program {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// A one-line summary, for logs and the MQTT attribute payload.
    pub fn summary(&self) -> String {
        if self.is_empty() {
            return format!("program {} empty", self.index);
        }
        let entries: Vec<String> = self.entries.iter().map(ToString::to_string).collect();
        format!(
            "program {} {}, {} entr{}: {}",
            self.index,
            self.days,
            self.entries.len(),
            if self.entries.len() == 1 { "y" } else { "ies" },
            entries.join("; ")
        )
    }
}

/// The controller's clock, as it reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct ControllerTime {
    /// `MM/DD/YYYY`, verbatim.
    pub date: String,
    /// `HH:MM:SS`, verbatim, in the controller's local time.
    pub time: String,
    pub dst: bool,
    /// Whether the controller manages DST itself.
    pub auto_dst: bool,
    /// Hours east of UTC; negative for the Americas. Fractional, so
    /// half-hour zones work.
    pub utc_offset_hours: f64,
    /// Sunrise and sunset computed by the controller from its configured
    /// location. `HH:MM`.
    pub sunrise: Option<String>,
    pub sunset: Option<String>,
}

impl ControllerTime {
    /// How far the controller's clock is from ours, in seconds; positive means
    /// the controller is ahead.
    ///
    /// This is the only thing a network client can do about the clock: there is
    /// no method to set it (see the module docs), so the drift is reported and
    /// a human fixes it at the facepack. Returns `None` if the reported date or
    /// time cannot be parsed.
    pub fn skew_seconds(&self, now: chrono::DateTime<chrono::Utc>) -> Option<i64> {
        let naive = chrono::NaiveDateTime::parse_from_str(
            &format!("{} {}", self.date.trim(), self.time.trim()),
            "%m/%d/%Y %H:%M:%S",
        )
        .ok()?;
        // The controller reports local time; convert it to UTC with the offset
        // it also reports, rather than assuming the host shares its zone.
        let offset_seconds = (self.utc_offset_hours * 3600.0).round() as i64;
        let controller_utc = naive.and_utc() - chrono::TimeDelta::seconds(offset_seconds);
        Some((controller_utc - now).num_seconds())
    }

    /// Minutes past midnight for a `HH:MM` field, for charting.
    pub fn minutes_past_midnight(value: &str) -> Option<u32> {
        let (hours, minutes) = value.trim().split_once(':')?;
        let hours: u32 = hours.parse().ok()?;
        let minutes: u32 = minutes.parse().ok()?;
        (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ColorSlot;

    #[test]
    fn program_slots_run_to_twenty_five() {
        assert!(ProgramIndex::new(0).is_ok());
        assert!(ProgramIndex::new(25).is_ok());
        // 26 is where the controller starts answering 101.
        assert!(ProgramIndex::new(26).is_err());
        assert!(ProgramIndex::new(30).is_err());
    }

    #[test]
    fn the_first_seven_programs_have_facepack_letters() {
        assert_eq!(ProgramIndex::new(0).unwrap().facepack_letter(), Some('A'));
        assert_eq!(ProgramIndex::new(6).unwrap().facepack_letter(), Some('G'));
        // The wire exposes far more slots than the facepack labels.
        assert_eq!(ProgramIndex::new(7).unwrap().facepack_letter(), None);
        assert_eq!(ProgramIndex::new(0).unwrap().to_string(), "0(A)");
        assert_eq!(ProgramIndex::new(9).unwrap().to_string(), "9");
    }

    #[test]
    fn trigger_types_round_trip() {
        for wire in [1u8, 2, 3, 7] {
            assert_eq!(Trigger::from_wire(wire).to_wire(), wire);
        }
        assert_eq!(Trigger::from_wire(1), Trigger::FixedTime);
        assert_eq!(Trigger::from_wire(2), Trigger::Sunrise);
        assert_eq!(Trigger::from_wire(3), Trigger::Sunset);
        assert!(!Trigger::FixedTime.is_astronomic());
        assert!(Trigger::Sunset.is_astronomic());
    }

    #[test]
    fn parses_the_factory_programs_time_fields() {
        // Exactly the four entries the live controller shipped in program 0.
        assert_eq!(
            TriggerAt::parse("-00:30", Trigger::Sunset).unwrap(),
            TriggerAt::Offset { minutes: -30 }
        );
        assert_eq!(
            TriggerAt::parse("00:00", Trigger::FixedTime).unwrap(),
            TriggerAt::Clock { hour: 0, minute: 0 }
        );
        assert_eq!(
            TriggerAt::parse("05:00", Trigger::FixedTime).unwrap(),
            TriggerAt::Clock { hour: 5, minute: 0 }
        );
        assert_eq!(
            TriggerAt::parse("+00:30", Trigger::Sunrise).unwrap(),
            TriggerAt::Offset { minutes: 30 }
        );
    }

    #[test]
    fn trigger_times_round_trip_to_the_wire_form() {
        for (raw, trigger) in [
            ("-00:30", Trigger::Sunset),
            ("+00:30", Trigger::Sunrise),
            ("+01:45", Trigger::Sunrise),
            ("-02:00", Trigger::Sunset),
        ] {
            let parsed = TriggerAt::parse(raw, trigger).unwrap();
            assert_eq!(parsed.to_wire(), raw, "{raw}");
        }
        for raw in ["00:00", "05:00", "23:59"] {
            let parsed = TriggerAt::parse(raw, Trigger::FixedTime).unwrap();
            assert_eq!(parsed.to_wire(), raw, "{raw}");
        }
    }

    #[test]
    fn an_unsigned_astronomic_offset_is_positive() {
        assert_eq!(
            TriggerAt::parse("00:15", Trigger::Sunset).unwrap(),
            TriggerAt::Offset { minutes: 15 }
        );
    }

    #[test]
    fn rejects_malformed_trigger_times() {
        assert!(TriggerAt::parse("", Trigger::FixedTime).is_err());
        assert!(TriggerAt::parse("0500", Trigger::FixedTime).is_err());
        assert!(TriggerAt::parse("05:99", Trigger::FixedTime).is_err());
        assert!(TriggerAt::parse("24:00", Trigger::FixedTime).is_err());
        assert!(TriggerAt::parse("xx:yy", Trigger::Sunset).is_err());
        // An astronomic offset beyond a day is still a legal duration.
        assert!(TriggerAt::parse("-25:00", Trigger::Sunset).is_ok());
    }

    #[test]
    fn target_255_means_every_group() {
        assert_eq!(ScheduleTarget::from_wire(0, 255), ScheduleTarget::AllGroups);
        assert_eq!(ScheduleTarget::AllGroups.to_wire(), (0, 255));
        assert_eq!(
            ScheduleTarget::from_wire(0, 3),
            ScheduleTarget::Group(GroupNumber::new(3).unwrap())
        );
        assert_eq!(
            ScheduleTarget::from_wire(1, 2),
            ScheduleTarget::Theme(ThemeIndex::new(2).unwrap())
        );
        // Group 0 is not a group, so it is preserved rather than coerced.
        assert_eq!(
            ScheduleTarget::from_wire(0, 0),
            ScheduleTarget::Other {
                namespace: 0,
                number: 0
            }
        );
        assert_eq!(ScheduleTarget::from_wire(9, 1).to_wire(), (9, 1));
    }

    #[test]
    fn day_masks_round_trip_positionally() {
        let mask = DayMask::from_wire(&[1, 1, 1, 1, 1, 1, 1]);
        assert!(mask.is_every_day());
        assert_eq!(mask.count(), 7);
        assert_eq!(mask.to_wire(), vec![1, 1, 1, 1, 1, 1, 1]);
        assert_eq!(mask.to_string(), "every day");

        let partial = DayMask::from_wire(&[1, 0, 1, 0, 1, 0, 1]);
        assert!(!partial.is_every_day());
        assert_eq!(partial.count(), 4);
        assert_eq!(partial.to_wire(), vec![1, 0, 1, 0, 1, 0, 1]);
        assert_eq!(partial.to_string(), "days[1010101]");

        // A short array from unexpected firmware must not panic.
        assert_eq!(DayMask::from_wire(&[1, 1]).count(), 2);
        assert_eq!(DayMask::from_wire(&[]).count(), 0);
    }

    #[test]
    fn season_dates_handle_the_none_sentinel() {
        assert_eq!(SeasonDate::from_wire("none"), SeasonDate::None);
        assert_eq!(SeasonDate::from_wire("NONE"), SeasonDate::None);
        assert!(!SeasonDate::from_wire("none").is_set());
        assert_eq!(SeasonDate::None.to_wire(), "none");

        let set = SeasonDate::from_wire("06/01");
        assert!(set.is_set());
        assert_eq!(set.to_wire(), "06/01");
    }

    #[test]
    fn program_summary_describes_the_factory_default() {
        let program = Program {
            index: ProgramIndex::new(0).unwrap(),
            start_date: SeasonDate::None,
            end_date: SeasonDate::None,
            exclusive: false,
            days: DayMask::EVERY_DAY,
            entries: vec![
                ScheduleEntry {
                    trigger: Trigger::Sunset,
                    at: TriggerAt::Offset { minutes: -30 },
                    target: ScheduleTarget::AllGroups,
                    color: ColorRef::None,
                    intensity: Intensity::new(100).unwrap(),
                },
                ScheduleEntry {
                    trigger: Trigger::Sunrise,
                    at: TriggerAt::Offset { minutes: 30 },
                    target: ScheduleTarget::AllGroups,
                    color: ColorRef::None,
                    intensity: Intensity::OFF,
                },
            ],
        };
        let summary = program.summary();
        assert!(summary.contains("program 0(A)"), "{summary}");
        assert!(summary.contains("every day"), "{summary}");
        assert!(
            summary.contains("sunset -00:30 -> all groups at 100%"),
            "{summary}"
        );
        assert!(
            summary.contains("sunrise +00:30 -> all groups at 0%"),
            "{summary}"
        );
    }

    #[test]
    fn an_empty_program_says_so() {
        let program = Program {
            index: ProgramIndex::new(4).unwrap(),
            start_date: SeasonDate::None,
            end_date: SeasonDate::None,
            exclusive: false,
            days: DayMask::EVERY_DAY,
            entries: vec![],
        };
        assert!(program.is_empty());
        assert_eq!(program.summary(), "program 4(E) empty");
    }

    #[test]
    fn colour_survives_a_schedule_entry() {
        let entry = ScheduleEntry {
            trigger: Trigger::FixedTime,
            at: TriggerAt::Clock {
                hour: 20,
                minute: 0,
            },
            target: ScheduleTarget::Group(GroupNumber::new(2).unwrap()),
            color: ColorRef::Slot(ColorSlot::new(250).unwrap()),
            intensity: Intensity::new(60).unwrap(),
        };
        assert_eq!(entry.color.to_wire(), 250);
        assert_eq!(entry.to_string(), "time 20:00 -> group 2 at 60%");
    }

    // -- clock -------------------------------------------------------------

    fn controller_time(date: &str, time: &str, offset: f64) -> ControllerTime {
        ControllerTime {
            date: date.to_string(),
            time: time.to_string(),
            dst: true,
            auto_dst: true,
            utc_offset_hours: offset,
            sunrise: Some("06:29".to_string()),
            sunset: Some("16:43".to_string()),
        }
    }

    #[test]
    fn computes_clock_skew_against_a_known_instant() {
        use chrono::TimeZone;
        // The live reading: 17:28:34 local at UTC-8, taken when UTC was
        // 2026-11-29 01:28:35 — a one-second skew.
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 11, 29, 1, 28, 35)
            .unwrap();
        let reported = controller_time("11/28/2026", "17:28:34", -8.0);
        assert_eq!(reported.skew_seconds(now), Some(-1));
    }

    #[test]
    fn skew_is_signed_and_offset_aware() {
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        // Controller an hour ahead.
        assert_eq!(
            controller_time("06/01/2026", "13:00:00", 0.0).skew_seconds(now),
            Some(3600)
        );
        // Same instant, expressed in a half-hour zone.
        assert_eq!(
            controller_time("06/01/2026", "17:30:00", 5.5).skew_seconds(now),
            Some(0)
        );
    }

    #[test]
    fn unparseable_clock_readings_do_not_panic() {
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        assert_eq!(controller_time("", "", 0.0).skew_seconds(now), None);
        assert_eq!(
            controller_time("2026-06-01", "12:00:00", 0.0).skew_seconds(now),
            None
        );
    }

    #[test]
    fn converts_sunrise_to_minutes_for_charting() {
        assert_eq!(ControllerTime::minutes_past_midnight("06:29"), Some(389));
        assert_eq!(ControllerTime::minutes_past_midnight("00:00"), Some(0));
        assert_eq!(ControllerTime::minutes_past_midnight("16:43"), Some(1003));
        assert_eq!(ControllerTime::minutes_past_midnight("25:00"), None);
        assert_eq!(ControllerTime::minutes_past_midnight("nope"), None);
    }
}

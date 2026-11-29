//! Controller status codes (protocol §2).
//!
//! Every response body carries a `Status`, and HTTP is always 200 — the body is
//! the only success signal. Codes reach 252, so the wire type is `u16`; the
//! widely circulated OpenAPI description types it `uint8` and cannot represent
//! most of the error range.

use std::fmt;

/// A decoded controller status.
///
/// `Other` keeps an unrecognised code rather than discarding it: the protocol
/// is firmware-dependent and undocumented, so an unknown code is data, not a
/// parse failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    /// Also the "not supported on this firmware" signal — the only feature
    /// detection available, since no method reports a firmware version.
    UnknownMethod,
    UnparseableRequest,
    InvalidRequest,
    ColorValueOutOfRange,
    PreconditionFailed,
    GroupNameInUse,
    GroupNumberInUse,
    ItemDoesNotExist,
    BadGroupNumber,
    ThemeIndexOutOfRange,
    /// Returned for a theme index at or past capacity, and for a request that
    /// omits `ThemeIndex` entirely.
    BadThemeIndex,
    ThemeChangesRestricted,
    /// Observed from `ClearSchedule` with no `Program` key. Appears in no
    /// published status list; named for where it was seen.
    BadProgramIndex,
    Other(u16),
}

impl Status {
    pub fn from_code(code: u16) -> Self {
        match code {
            0 => Self::Ok,
            1 => Self::UnknownMethod,
            101 => Self::UnparseableRequest,
            102 => Self::InvalidRequest,
            151 => Self::ColorValueOutOfRange,
            201 => Self::PreconditionFailed,
            202 => Self::GroupNameInUse,
            205 => Self::GroupNumberInUse,
            241 => Self::ItemDoesNotExist,
            242 => Self::BadGroupNumber,
            243 => Self::ThemeIndexOutOfRange,
            251 => Self::BadThemeIndex,
            252 => Self::ThemeChangesRestricted,
            244 => Self::BadProgramIndex,
            other => Self::Other(other),
        }
    }

    pub fn code(self) -> u16 {
        match self {
            Self::Ok => 0,
            Self::UnknownMethod => 1,
            Self::UnparseableRequest => 101,
            Self::InvalidRequest => 102,
            Self::ColorValueOutOfRange => 151,
            Self::PreconditionFailed => 201,
            Self::GroupNameInUse => 202,
            Self::GroupNumberInUse => 205,
            Self::ItemDoesNotExist => 241,
            Self::BadGroupNumber => 242,
            Self::ThemeIndexOutOfRange => 243,
            Self::BadThemeIndex => 251,
            Self::ThemeChangesRestricted => 252,
            Self::BadProgramIndex => 244,
            Self::Other(code) => code,
        }
    }

    pub fn is_ok(self) -> bool {
        matches!(self, Self::Ok)
    }

    /// True when the controller is telling us the method does not exist on this
    /// firmware. Capability detection hangs off this.
    pub fn is_unsupported(self) -> bool {
        matches!(self, Self::UnknownMethod)
    }

    /// Whether retrying the same request could plausibly succeed. State errors
    /// are deterministic; retrying them just wastes a second.
    pub fn is_retryable(self) -> bool {
        false
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Ok => "ok",
            Self::UnknownMethod => "unknown method",
            Self::UnparseableRequest => "unparseable request",
            Self::InvalidRequest => "invalid request",
            Self::ColorValueOutOfRange => "color value out of range",
            Self::PreconditionFailed => "precondition failed",
            Self::GroupNameInUse => "group name in use",
            Self::GroupNumberInUse => "group number in use",
            Self::ItemDoesNotExist => "item does not exist",
            Self::BadGroupNumber => "bad group number",
            Self::ThemeIndexOutOfRange => "theme index out of range",
            Self::BadThemeIndex => "bad theme index",
            Self::ThemeChangesRestricted => "theme changes restricted",
            Self::BadProgramIndex => "bad program index",
            Self::Other(_) => "unrecognised status",
        };
        write!(f, "{text} ({})", self.code())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_every_named_code() {
        for code in [
            0, 1, 101, 102, 151, 201, 202, 205, 241, 242, 243, 244, 251, 252,
        ] {
            let status = Status::from_code(code);
            assert_eq!(status.code(), code);
            assert!(
                !matches!(status, Status::Other(_)),
                "{code} decoded as Other"
            );
        }
    }

    #[test]
    fn keeps_unrecognised_codes() {
        assert_eq!(Status::from_code(777), Status::Other(777));
        assert_eq!(Status::from_code(777).code(), 777);
    }

    #[test]
    fn codes_beyond_u8_survive() {
        // The regression this type exists to prevent.
        assert_eq!(Status::from_code(251), Status::BadThemeIndex);
        assert_eq!(Status::from_code(252), Status::ThemeChangesRestricted);
    }
}

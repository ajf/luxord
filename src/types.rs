//! Domain types (protocol §3).
//!
//! Every closed set is an enum and every domain value is a newtype, so the
//! protocol's three different u8-shaped identities — group number, theme index,
//! palette slot — cannot be mixed up by accident. Validation happens here, at
//! the boundary, and once.

use std::fmt;

/// A domain value outside the range the controller accepts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DomainError {
    #[error("group number {0} out of range (1..=250)")]
    GroupNumber(u16),
    #[error("theme index {0} out of range (0..=39 on Luxor 2, 0..=25 on ZD/ZDC)")]
    ThemeIndex(u16),
    #[error("color slot {0} out of range (1..=250)")]
    ColorSlot(u16),
    #[error("hue {0} out of range (0..=359)")]
    Hue(u16),
    #[error("saturation {0} out of range (0..=100)")]
    Saturation(u16),
    #[error("intensity {0} out of range (0..=100)")]
    Intensity(u16),
    #[error("color wheel {0} out of range (1..=10)")]
    ColorWheel(u16),
    #[error("name is empty")]
    EmptyName,
    #[error("program index {0} out of range (0..=25)")]
    ProgramIndex(u16),
    #[error("'{0}' is not a time or offset")]
    TriggerTime(String),
}

macro_rules! bounded_u8 {
    ($name:ident, $lo:expr, $hi:expr, $err:ident, $doc:expr) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(u8);

        impl $name {
            pub const MIN: Self = Self($lo);
            pub const MAX: Self = Self($hi);

            pub fn new(value: u8) -> Result<Self, DomainError> {
                if ($lo..=$hi).contains(&value) {
                    Ok(Self(value))
                } else {
                    Err(DomainError::$err(u16::from(value)))
                }
            }

            pub const fn get(self) -> u8 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

bounded_u8!(
    GroupNumber,
    1,
    250,
    GroupNumber,
    "A group's addressable identity, 1..=250. Stable; the only safe key for a group.\n\nNot to be confused with the group's position in `GroupList`, which is\npresentational and changes under `GroupListReorder`."
);
bounded_u8!(
    Intensity,
    0,
    100,
    Intensity,
    "Brightness percentage, 0..=100. Zero is off."
);
bounded_u8!(
    Saturation,
    0,
    100,
    Saturation,
    "Palette saturation percentage, 0..=100."
);

impl Intensity {
    pub const OFF: Self = Self(0);
    /// What `IlluminateAll` actually produces — not 100 (protocol §4.4).
    pub const ILLUMINATE_ALL: Self = Self(75);

    pub fn is_off(self) -> bool {
        self.0 == 0
    }

    /// Home Assistant carries brightness as 0..=255; the controller as 0..=100.
    /// Both conversions round rather than truncate, so a round trip is stable
    /// for every input.
    pub fn from_ha_brightness(brightness: u8) -> Self {
        Self(((u16::from(brightness) * 100 + 127) / 255) as u8)
    }

    pub fn to_ha_brightness(self) -> u8 {
        ((u16::from(self.0) * 255 + 50) / 100) as u8
    }
}

/// A theme slot index. Capacity is firmware-dependent — 40 slots on Luxor 2,
/// 26 on ZD/ZDC — so the upper bound here is the widest known and real capacity
/// is discovered at runtime rather than assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ThemeIndex(u8);

impl ThemeIndex {
    pub const MAX_KNOWN: u8 = 39;

    pub fn new(value: u8) -> Result<Self, DomainError> {
        if value <= Self::MAX_KNOWN {
            Ok(Self(value))
        } else {
            Err(DomainError::ThemeIndex(u16::from(value)))
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

impl fmt::Display for ThemeIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// An index into the controller's 250-entry shared colour palette.
///
/// A slot is a shared resource: rewriting one recolours every group pointing at
/// it. See [`crate::palette`] for the reservation scheme that makes per-group
/// colour safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ColorSlot(u8);

impl ColorSlot {
    pub const MIN: Self = Self(1);
    pub const MAX: Self = Self(250);

    pub fn new(value: u8) -> Result<Self, DomainError> {
        if (1..=250).contains(&value) {
            Ok(Self(value))
        } else {
            Err(DomainError::ColorSlot(u16::from(value)))
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

impl fmt::Display for ColorSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Hue in degrees, 0..=359.
///
/// 360 is *not* a valid hue: paired with saturation 100 it is the controller's
/// empty-slot sentinel (protocol §3.3), so accepting it would turn "no colour
/// here" into "red".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hue(u16);

impl Hue {
    pub fn new(value: u16) -> Result<Self, DomainError> {
        if value <= 359 {
            Ok(Self(value))
        } else {
            Err(DomainError::Hue(value))
        }
    }

    pub const fn get(self) -> u16 {
        self.0
    }
}

impl fmt::Display for Hue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One palette entry: a slot holding a hue/saturation pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaletteEntry {
    pub slot: ColorSlot,
    pub hue: Hue,
    pub saturation: Saturation,
}

impl PaletteEntry {
    /// The controller marks an unused slot with hue 360 / saturation 100.
    /// `ColorListGet` normally omits empty slots, but not on every firmware.
    pub const EMPTY_SENTINEL: (u16, u8) = (360, 100);

    pub fn is_empty_sentinel(hue: u16, saturation: u8) -> bool {
        (hue, saturation) == Self::EMPTY_SENTINEL
    }
}

/// What a group's or theme record's colour field refers to.
///
/// The field is an *index*, not a colour, and its meaning is piecewise over the
/// u16 range. 65535 is why this is not a u8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorRef {
    /// No colour assigned — a monochrome fixture, or a colour-capable one with
    /// nothing set.
    None,
    Slot(ColorSlot),
    /// Animated preset CW1..=CW10, carried on the wire as 251..=260.
    Wheel(u8),
    /// The group is driven by DMX. Not switchable through this API.
    Dmx,
    /// Reserved or firmware-specific; preserved rather than discarded.
    Other(u16),
}

impl ColorRef {
    pub const WHEEL_BASE: u16 = 250;
    pub const DMX: u16 = 65535;

    pub fn from_wire(value: u16) -> Self {
        match value {
            0 => Self::None,
            1..=250 => match u8::try_from(value) {
                Ok(slot) => ColorSlot::new(slot)
                    .map(Self::Slot)
                    .unwrap_or(Self::Other(value)),
                Err(_) => Self::Other(value),
            },
            251..=260 => Self::Wheel((value - Self::WHEEL_BASE) as u8),
            Self::DMX => Self::Dmx,
            other => Self::Other(other),
        }
    }

    pub fn to_wire(self) -> u16 {
        match self {
            Self::None => 0,
            Self::Slot(slot) => u16::from(slot.get()),
            Self::Wheel(wheel) => Self::WHEEL_BASE + u16::from(wheel),
            Self::Dmx => Self::DMX,
            Self::Other(value) => value,
        }
    }

    pub fn wheel(index: u8) -> Result<Self, DomainError> {
        if (1..=10).contains(&index) {
            Ok(Self::Wheel(index))
        } else {
            Err(DomainError::ColorWheel(u16::from(index)))
        }
    }
}

/// A controller name, truncated to the controller's limit.
///
/// Names are a de-facto unique key: delete and rename address groups and themes
/// *by name*, and the controller enforces uniqueness. It truncates silently at
/// 19 characters, so truncating here keeps local state and controller state from
/// diverging over a long name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Name(String);

impl Name {
    /// Measured against hardware: a 19-character name came back stored as 18.
    /// Every published source says 19; they are wrong, or at least wrong for
    /// this firmware.
    pub const MAX_LEN: usize = 18;

    pub fn new(value: &str) -> Result<Self, DomainError> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(DomainError::EmptyName);
        }
        // Truncate on a char boundary: the limit is the controller's byte-ish
        // field width, and splitting a multi-byte char would send garbage.
        let truncated: String = trimmed.chars().take(Self::MAX_LEN).collect();
        Ok(Self(truncated))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True when the controller will have stored something different from what
    /// was asked for.
    pub fn was_truncated(original: &str) -> bool {
        original.trim().chars().count() > Self::MAX_LEN
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Controller generation, derived from the `Controller` name prefix. There is no
/// capability or version method (protocol §6.2), so this prefix plus
/// `Status::UnknownMethod` probing is the whole of capability discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Generation {
    /// `luxor-` — zoning and dimming, no colour.
    Zd,
    /// `lxzdc-` — zoning, dimming, colour.
    Zdc,
    /// `lxtwo-` — Luxor 2, colour, 40 theme slots.
    LxTwo,
    /// Unrecognised prefix. Treated as the newest generation, which is the
    /// forgiving choice: its field spellings are the short ones and its method
    /// set is the largest, and anything missing surfaces as `UnknownMethod`.
    Unknown,
}

impl Generation {
    pub fn from_controller_name(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("lxtwo-") {
            Self::LxTwo
        } else if lower.starts_with("lxzdc-") {
            Self::Zdc
        } else if lower.starts_with("luxor-") {
            Self::Zd
        } else {
            Self::Unknown
        }
    }

    /// Whether the colour methods exist at all. On a ZD they do not, and calling
    /// them is a protocol error rather than an empty result.
    pub fn supports_color(self) -> bool {
        !matches!(self, Self::Zd)
    }

    /// Theme slots this generation is documented to have. Only a starting point:
    /// real capacity is measured by probing `ThemeGet` (protocol §3.2).
    pub fn nominal_theme_slots(self) -> u8 {
        match self {
            Self::Zd | Self::Zdc => 26,
            Self::LxTwo | Self::Unknown => 40,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Zd => "zd",
            Self::Zdc => "zdc",
            Self::LxTwo => "lxtwo",
            Self::Unknown => "unknown",
        }
    }
}

/// A group as the controller reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub number: GroupNumber,
    pub name: Name,
    pub intensity: Intensity,
    pub color: ColorRef,
}

impl Group {
    pub fn is_on(&self) -> bool {
        !self.intensity.is_off()
    }
}

/// One `(group, intensity, colour)` record inside a theme definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeGroup {
    pub number: GroupNumber,
    pub intensity: Intensity,
    pub color: ColorRef,
}

/// A theme as it appears in the theme *list* — slot, name, nominal on/off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeListEntry {
    pub index: ThemeIndex,
    pub name: Name,
    /// The controller's notion of whether the theme is active. Unreliable; see
    /// protocol §3.2. Treated as a hint, never as truth.
    pub on: bool,
}

/// Controller identity, from `ControllerName`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerIdentity {
    pub name: String,
    pub generation: Generation,
    pub connection: Option<String>,
    /// Meaningless on a wired link; the controller reports it regardless.
    pub rssi: Option<i32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_number_rejects_zero_and_overflow() {
        assert!(GroupNumber::new(0).is_err());
        assert!(GroupNumber::new(1).is_ok());
        assert!(GroupNumber::new(250).is_ok());
    }

    #[test]
    fn theme_index_capacity_is_the_widest_known() {
        assert!(ThemeIndex::new(0).is_ok());
        assert!(ThemeIndex::new(39).is_ok());
        // 40 is where the live Luxor 2 starts answering BadThemeIndex.
        assert!(ThemeIndex::new(40).is_err());
    }

    #[test]
    fn hue_360_is_not_a_hue() {
        assert!(Hue::new(359).is_ok());
        assert!(Hue::new(360).is_err());
        assert!(PaletteEntry::is_empty_sentinel(360, 100));
        assert!(!PaletteEntry::is_empty_sentinel(0, 100));
    }

    #[test]
    fn color_ref_covers_the_whole_wire_range() {
        assert_eq!(ColorRef::from_wire(0), ColorRef::None);
        assert_eq!(
            ColorRef::from_wire(4),
            ColorRef::Slot(ColorSlot::new(4).unwrap())
        );
        assert_eq!(
            ColorRef::from_wire(250),
            ColorRef::Slot(ColorSlot::new(250).unwrap())
        );
        assert_eq!(ColorRef::from_wire(251), ColorRef::Wheel(1));
        assert_eq!(ColorRef::from_wire(260), ColorRef::Wheel(10));
        assert_eq!(ColorRef::from_wire(65535), ColorRef::Dmx);
        assert_eq!(ColorRef::from_wire(300), ColorRef::Other(300));
    }

    #[test]
    fn color_ref_round_trips() {
        for wire in [0u16, 1, 4, 250, 251, 260, 300, 65535] {
            assert_eq!(ColorRef::from_wire(wire).to_wire(), wire, "wire {wire}");
        }
    }

    #[test]
    fn brightness_round_trips_for_every_ha_value() {
        // Lossy by construction (256 values into 101), but must never drift on
        // a second round trip, or HA and the controller oscillate forever.
        for brightness in 0u8..=255 {
            let intensity = Intensity::from_ha_brightness(brightness);
            let back = intensity.to_ha_brightness();
            assert_eq!(
                Intensity::from_ha_brightness(back),
                intensity,
                "brightness {brightness} is unstable"
            );
        }
        assert_eq!(Intensity::from_ha_brightness(0), Intensity::OFF);
        assert_eq!(Intensity::from_ha_brightness(255).get(), 100);
    }

    #[test]
    fn generation_comes_from_the_name_prefix() {
        assert_eq!(
            Generation::from_controller_name("lxtwo-000000000"),
            Generation::LxTwo
        );
        assert_eq!(Generation::from_controller_name("lxzdc-1"), Generation::Zdc);
        assert_eq!(Generation::from_controller_name("luxor-1"), Generation::Zd);
        assert_eq!(Generation::from_controller_name("wat"), Generation::Unknown);
        assert!(!Generation::Zd.supports_color());
        assert!(Generation::LxTwo.supports_color());
        assert_eq!(Generation::LxTwo.nominal_theme_slots(), 40);
        assert_eq!(Generation::Zdc.nominal_theme_slots(), 26);
    }

    #[test]
    fn names_truncate_the_way_the_controller_does() {
        // 18 as a literal, deliberately. The limit is the controller's, not
        // ours to choose: asserting against Name::MAX_LEN would keep passing
        // if the constant drifted, while the hardware carried on truncating
        // and local state silently diverged from it.
        //
        // Worth knowing what this test could NOT catch: it was pinned to 19,
        // matching a constant inherited from community documentation, and both
        // were wrong. The pair agreed with each other and disagreed with the
        // hardware, which only showed up when a 19-character name came back
        // from a real controller stored as 18. A literal guards against
        // someone editing the constant; nothing but hardware guards against
        // the constant having been wrong all along.
        assert_eq!(Name::MAX_LEN, 18);
        let long = "a-very-long-group-name-indeed";
        let name = Name::new(long).unwrap();
        assert_eq!(name.as_str().chars().count(), 18);
        assert!(Name::was_truncated(long));
        assert!(!Name::was_truncated("Front Path"));
        assert!(Name::new("   ").is_err());
    }
}

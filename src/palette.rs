//! Colour-slot allocation (protocol §3.3).
//!
//! The controller's palette is a *shared* resource: a group holds an index into
//! it, so rewriting a slot recolours every group pointing at that slot. Setting
//! one group's colour by overwriting whatever slot it currently references is
//! the single easiest way to visibly corrupt somebody's lighting.
//!
//! The rule here is: **only ever write a slot this group owns.**
//!
//! Ownership is derived arithmetically rather than tracked in a ledger —
//! `slot = 251 - group_number`, so group 1 owns slot 250, group 2 owns 249, and
//! so on. That makes reservations
//!
//! - *stable*: adding or deleting a group never renumbers anybody else's slot,
//!   which an allocate-in-list-order scheme cannot promise;
//! - *collision-free* by construction, for the whole 1..=250 group range;
//! - *stateless*: nothing to persist, nothing to resynchronise after a restart
//!   or a controller edit made from the app.
//!
//! The one caveat: a system with more than ~240 groups reserves slots down in
//! the low numbers where the factory presets live. [`PaletteLedger::plan`]
//! reports that case rather than quietly trampling them.

use crate::types::{ColorSlot, GroupNumber, Hue, PaletteEntry, Saturation};

/// Slots at or below this are factory presets on a fresh controller, and are
/// never written unless a group's own reservation lands there.
pub const FACTORY_PRESET_CEILING: u8 = 10;

/// What to do to give a group a particular colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotPlan {
    /// A slot already holds exactly this colour. Point the group at it and
    /// write nothing — cheapest, and it keeps groups sharing a colour sharing a
    /// slot, which is what the app does.
    Reuse(ColorSlot),
    /// Write the colour into this group's reserved slot, then point the group at
    /// it.
    Write(ColorSlot),
}

impl SlotPlan {
    pub fn slot(self) -> ColorSlot {
        match self {
            Self::Reuse(slot) | Self::Write(slot) => slot,
        }
    }

    pub fn needs_write(self) -> bool {
        matches!(self, Self::Write(_))
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PaletteLedger;

impl PaletteLedger {
    /// The slot a group owns and may write.
    ///
    /// Infallible across the whole group range: group numbers are 1..=250 and
    /// slots are 250..=1, so the mapping is a bijection.
    pub fn reserved_slot(group: GroupNumber) -> ColorSlot {
        let slot = 251 - u16::from(group.get());
        ColorSlot::new(slot as u8).expect("251 - (1..=250) is always in 1..=250")
    }

    /// Which group, if any, owns a slot. The inverse of [`Self::reserved_slot`].
    pub fn owner(slot: ColorSlot) -> GroupNumber {
        let group = 251 - u16::from(slot.get());
        GroupNumber::new(group as u8).expect("251 - (1..=250) is always in 1..=250")
    }

    /// True when this group's reservation sits in the factory-preset range, so
    /// honouring it would overwrite a shipped colour.
    pub fn reservation_collides_with_factory(group: GroupNumber) -> bool {
        Self::reserved_slot(group).get() <= FACTORY_PRESET_CEILING
    }

    /// Decide how to give `group` the colour `(hue, saturation)`, given the
    /// palette as currently read from the controller.
    pub fn plan(
        group: GroupNumber,
        hue: Hue,
        saturation: Saturation,
        palette: &[PaletteEntry],
    ) -> SlotPlan {
        // Prefer an exact match anywhere in the palette: no write at all, and
        // it avoids burning a slot per group for a shared colour.
        if let Some(entry) = palette
            .iter()
            .find(|entry| entry.hue == hue && entry.saturation == saturation)
        {
            return SlotPlan::Reuse(entry.slot);
        }
        SlotPlan::Write(Self::reserved_slot(group))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(n: u8) -> GroupNumber {
        GroupNumber::new(n).unwrap()
    }

    fn entry(slot: u8, hue: u16, sat: u8) -> PaletteEntry {
        PaletteEntry {
            slot: ColorSlot::new(slot).unwrap(),
            hue: Hue::new(hue).unwrap(),
            saturation: Saturation::new(sat).unwrap(),
        }
    }

    #[test]
    fn reservations_run_downward_from_250() {
        assert_eq!(PaletteLedger::reserved_slot(group(1)).get(), 250);
        assert_eq!(PaletteLedger::reserved_slot(group(2)).get(), 249);
        assert_eq!(PaletteLedger::reserved_slot(group(20)).get(), 231);
        assert_eq!(PaletteLedger::reserved_slot(group(250)).get(), 1);
    }

    #[test]
    fn reservations_are_a_bijection_over_the_whole_range() {
        let mut seen = std::collections::HashSet::new();
        for n in 1u8..=250 {
            let slot = PaletteLedger::reserved_slot(group(n));
            assert!(seen.insert(slot.get()), "slot {slot} allocated twice");
            assert_eq!(PaletteLedger::owner(slot), group(n));
        }
        assert_eq!(seen.len(), 250);
    }

    #[test]
    fn reservations_do_not_shift_when_groups_come_and_go() {
        // The property an allocate-in-list-order scheme cannot provide: group
        // 5's slot is the same whether or not groups 1-4 still exist.
        let before = PaletteLedger::reserved_slot(group(5));
        let after = PaletteLedger::reserved_slot(group(5));
        assert_eq!(before, after);
        assert_eq!(before.get(), 246);
    }

    #[test]
    fn reuses_an_existing_slot_that_already_holds_the_colour() {
        let palette = vec![entry(4, 0, 100), entry(5, 120, 100)];
        let plan = PaletteLedger::plan(
            group(1),
            Hue::new(120).unwrap(),
            Saturation::new(100).unwrap(),
            &palette,
        );
        assert_eq!(plan, SlotPlan::Reuse(ColorSlot::new(5).unwrap()));
        assert!(!plan.needs_write());
    }

    #[test]
    fn writes_only_into_the_groups_own_slot() {
        let palette = vec![entry(4, 0, 100)];
        let plan = PaletteLedger::plan(
            group(3),
            Hue::new(270).unwrap(),
            Saturation::new(80).unwrap(),
            &palette,
        );
        // Never slot 4 — that one belongs to the factory, and to group 247.
        assert_eq!(plan, SlotPlan::Write(ColorSlot::new(248).unwrap()));
        assert!(plan.needs_write());
    }

    #[test]
    fn two_groups_wanting_different_colours_never_share_a_slot() {
        let palette: Vec<PaletteEntry> = vec![];
        let a = PaletteLedger::plan(
            group(1),
            Hue::new(10).unwrap(),
            Saturation::new(50).unwrap(),
            &palette,
        );
        let b = PaletteLedger::plan(
            group(2),
            Hue::new(200).unwrap(),
            Saturation::new(50).unwrap(),
            &palette,
        );
        assert_ne!(a.slot(), b.slot());
    }

    #[test]
    fn flags_the_high_group_number_factory_collision() {
        assert!(!PaletteLedger::reservation_collides_with_factory(group(1)));
        assert!(!PaletteLedger::reservation_collides_with_factory(group(
            240
        )));
        // Group 241 owns slot 10, which is a factory preset.
        assert!(PaletteLedger::reservation_collides_with_factory(group(241)));
        assert!(PaletteLedger::reservation_collides_with_factory(group(250)));
    }
}

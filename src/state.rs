//! Polling and the shared snapshot (design §5).
//!
//! The controller pushes nothing: there are no change notifications, so
//! everything is discovered by polling, and a change made from the official app
//! or by the facepack's own schedule shows up only on the next poll.
//!
//! Two cadences, because the costs differ by an order of magnitude: group
//! intensities change constantly and are one cheap call, while the palette,
//! theme list and every theme definition are many calls and change only when
//! somebody edits the system.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::client::{Capabilities, Client, ClientError};
use crate::schedule::{ControllerTime, Program, ProgramIndex};
use crate::types::{
    ColorRef, Group, GroupNumber, Intensity, PaletteEntry, ThemeGroup, ThemeIndex, ThemeListEntry,
};

/// Everything known about the controller at one moment. The poller is the only
/// writer; readers take it from a [`watch`] channel.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub capabilities: Option<Arc<Capabilities>>,
    pub groups: Vec<Group>,
    pub themes: Vec<ThemeListEntry>,
    pub theme_definitions: BTreeMap<u8, Vec<ThemeGroup>>,
    pub palette: Vec<PaletteEntry>,
    /// Schedule programs with entries. Read on the slow cadence: they change
    /// only when somebody edits them, but they are what actually drives the
    /// installation, so the daemon reports them even though it mostly cannot
    /// write them.
    pub programs: Vec<Program>,
    /// The controller's clock, DST state and computed sunrise/sunset.
    pub time: Option<ControllerTime>,
    /// Controller clock minus ours, in seconds. Worth surfacing because
    /// nothing in the protocol can correct it (see [`crate::schedule`]).
    pub clock_skew_seconds: Option<i64>,
    pub themes_restricted: bool,
    /// Which theme, if any, matches the live group levels. Inferred, because
    /// the controller's own `OnOff` flag is unreliable (protocol §3.2).
    pub active_theme: Option<ThemeIndex>,
    /// False once a poll cycle has failed, true again on the next success. This
    /// is what the MQTT availability topic reflects.
    pub online: bool,
    pub consecutive_failures: u32,
    pub last_success: Option<Instant>,
    pub poll_failures: u64,
    pub polls: u64,
}

impl Snapshot {
    pub fn group(&self, number: GroupNumber) -> Option<&Group> {
        self.groups.iter().find(|group| group.number == number)
    }

    pub fn theme(&self, index: ThemeIndex) -> Option<&ThemeListEntry> {
        self.themes.iter().find(|theme| theme.index == index)
    }

    pub fn program(&self, index: ProgramIndex) -> Option<&Program> {
        self.programs.iter().find(|program| program.index == index)
    }

    /// Total scheduled actions across every program — a single number that
    /// answers "is this installation actually scheduled?".
    pub fn schedule_entry_count(&self) -> usize {
        self.programs
            .iter()
            .map(|program| program.entries.len())
            .sum()
    }

    pub fn palette_entry(&self, slot: crate::types::ColorSlot) -> Option<&PaletteEntry> {
        self.palette.iter().find(|entry| entry.slot == slot)
    }

    /// Resolve a group's colour reference to an actual hue/saturation, if it
    /// points at a palette slot we have read.
    pub fn group_color(&self, number: GroupNumber) -> Option<PaletteEntry> {
        match self.group(number)?.color {
            ColorRef::Slot(slot) => self.palette_entry(slot).copied(),
            _ => None,
        }
    }

    /// Does a theme's stored definition match the live group levels?
    ///
    /// This is how "which theme is active" is answered. A theme counts as
    /// active when every group it names is at the stored intensity *and* every
    /// group it does not name is off — otherwise a theme covering one group of
    /// twenty would look active whenever that group happened to match.
    fn matches_live_state(&self, definition: &[ThemeGroup]) -> bool {
        if definition.is_empty() {
            return false;
        }
        for record in definition {
            let Some(group) = self.group(record.number) else {
                return false;
            };
            if group.intensity != record.intensity {
                return false;
            }
        }
        let named: Vec<GroupNumber> = definition.iter().map(|record| record.number).collect();
        self.groups
            .iter()
            .filter(|group| !named.contains(&group.number))
            .all(|group| group.intensity.is_off())
    }

    fn infer_active_theme(&mut self) {
        // Lowest matching index wins, so the answer is stable when two themes
        // happen to describe the same state.
        self.active_theme = self
            .theme_definitions
            .iter()
            .filter(|(_, definition)| self.matches_live_state(definition))
            .filter_map(|(index, _)| ThemeIndex::new(*index).ok())
            .min();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PollConfig {
    /// Group intensities and colours — one call.
    pub fast: Duration,
    /// Theme list, theme definitions, palette — many calls.
    pub slow: Duration,
    /// Consecutive failed cycles before the daemon reports itself offline.
    /// Above one, because a Wi-Fi controller in power-save drops the occasional
    /// request and a single miss is not an outage.
    pub failures_before_offline: u32,
}

impl Default for PollConfig {
    fn default() -> Self {
        Self {
            fast: Duration::from_secs(30),
            slow: Duration::from_secs(600),
            failures_before_offline: 3,
        }
    }
}

/// Asks the poller for an immediate full refresh.
///
/// Exists because a change made from the official app or the facepack is
/// invisible until the next poll, and waiting out the slow interval after
/// pressing a button in Home Assistant feels broken.
#[derive(Debug, Clone)]
pub struct RefreshHandle(mpsc::Sender<()>);

impl RefreshHandle {
    /// Non-blocking: if a refresh is already queued, this one is redundant.
    pub fn request(&self) {
        let _ = self.0.try_send(());
    }
}

/// Drives the polling cycles and publishes snapshots.
pub struct Poller {
    client: Client,
    config: PollConfig,
    tx: watch::Sender<Snapshot>,
    refresh_tx: mpsc::Sender<()>,
    refresh_rx: mpsc::Receiver<()>,
}

impl Poller {
    pub fn new(client: Client, config: PollConfig) -> (Self, watch::Receiver<Snapshot>) {
        let (tx, rx) = watch::channel(Snapshot::default());
        // Depth 1: a queued refresh already covers any further request made
        // before it runs.
        let (refresh_tx, refresh_rx) = mpsc::channel(1);
        (
            Self {
                client,
                config,
                tx,
                refresh_tx,
                refresh_rx,
            },
            rx,
        )
    }

    pub fn refresh_handle(&self) -> RefreshHandle {
        RefreshHandle(self.refresh_tx.clone())
    }

    /// Poll until cancelled. Never returns an error: a failed cycle is recorded
    /// in the snapshot and retried, because a landscape-lighting controller
    /// being briefly unreachable is routine and not a reason to exit.
    pub async fn run(mut self, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let mut fast = tokio::time::interval(self.config.fast);
        let mut slow = tokio::time::interval(self.config.slow);
        fast.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        slow.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        tracing::info!("poller shutting down");
                        return;
                    }
                }
                _ = slow.tick() => {
                    // The slow cycle includes the fast one's data, so there is
                    // no point doing both back to back.
                    self.poll_all().await;
                }
                _ = fast.tick() => {
                    self.poll_fast().await;
                }
                Some(()) = self.refresh_rx.recv() => {
                    self.poll_all().await;
                }
            }
        }
    }

    /// One full refresh: capabilities, groups, themes, every theme definition,
    /// palette. Used at startup and on the slow cadence.
    pub async fn poll_all(&self) {
        match self.collect_all().await {
            Ok(mut snapshot) => {
                snapshot.infer_active_theme();
                self.publish_success(snapshot);
            }
            Err(error) => self.publish_failure(&error),
        }
    }

    /// Just the group list — the one thing that changes on its own.
    pub async fn poll_fast(&self) {
        match self.client.group_list().await {
            Ok(groups) => {
                let mut snapshot = self.tx.borrow().clone();
                snapshot.groups = groups;
                snapshot.infer_active_theme();
                self.publish_success(snapshot);
            }
            Err(error) => self.publish_failure(&error),
        }
    }

    async fn collect_all(&self) -> Result<Snapshot, ClientError> {
        let capabilities = self.client.detect_capabilities().await?;
        let groups = self.client.group_list().await?;
        let (themes, themes_restricted) = self.client.theme_list().await?;

        // Only ask for definitions of themes that are actually populated —
        // GetValidThemes exists precisely to avoid 40 pointless calls.
        let populated = if capabilities.valid_themes {
            self.client.valid_themes().await?
        } else {
            themes.iter().map(|theme| theme.index).collect()
        };

        let mut theme_definitions = BTreeMap::new();
        for index in populated {
            match self.client.theme_get(index).await {
                Ok(definition) => {
                    theme_definitions.insert(index.get(), definition);
                }
                // One unreadable theme should not sink the whole cycle.
                Err(error) => tracing::warn!(theme = %index, %error, "theme definition unreadable"),
            }
        }

        let palette = if capabilities.color {
            self.client.color_list().await?
        } else {
            Vec::new()
        };

        // Scheduling is a capability, not an assumption: it is absent from
        // every published description of this protocol, and a firmware without
        // it answers Status:1.
        let programs = if capabilities.schedules {
            self.client
                .schedule_programs()
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "schedule programs unreadable");
                    Vec::new()
                })
        } else {
            Vec::new()
        };
        let time = if capabilities.clock {
            self.client.time_date().await.ok()
        } else {
            None
        };
        let clock_skew_seconds = time
            .as_ref()
            .and_then(|time| time.skew_seconds(chrono::Utc::now()));

        Ok(Snapshot {
            themes_restricted,
            capabilities: Some(Arc::new(capabilities)),
            groups,
            themes,
            theme_definitions,
            palette,
            programs,
            time,
            clock_skew_seconds,
            active_theme: None,
            online: true,
            consecutive_failures: 0,
            last_success: Some(Instant::now()),
            poll_failures: self.tx.borrow().poll_failures,
            polls: self.tx.borrow().polls + 1,
        })
    }

    fn publish_success(&self, mut snapshot: Snapshot) {
        snapshot.online = true;
        snapshot.consecutive_failures = 0;
        snapshot.last_success = Some(Instant::now());
        snapshot.polls = self.tx.borrow().polls + 1;
        let _ = self.tx.send(snapshot);
    }

    fn publish_failure(&self, error: &ClientError) {
        let mut snapshot = self.tx.borrow().clone();
        snapshot.consecutive_failures += 1;
        snapshot.poll_failures += 1;
        snapshot.polls += 1;
        // Stay "online" through the odd dropped request; a power-saving Wi-Fi
        // controller produces those routinely.
        if snapshot.consecutive_failures >= self.config.failures_before_offline {
            if snapshot.online {
                tracing::warn!(
                    failures = snapshot.consecutive_failures,
                    %error,
                    "controller unreachable; marking offline"
                );
            }
            snapshot.online = false;
        } else {
            tracing::debug!(
                failures = snapshot.consecutive_failures,
                %error,
                "poll failed; still considered online"
            );
        }
        let _ = self.tx.send(snapshot);
    }

    /// Apply a known group state immediately, without waiting for the next
    /// poll. Keeps Home Assistant's UI responsive after a command; the next
    /// poll is still the authority.
    pub fn apply_optimistic(
        tx: &watch::Sender<Snapshot>,
        group: GroupNumber,
        intensity: Option<Intensity>,
        color: Option<ColorRef>,
    ) {
        let mut snapshot = tx.borrow().clone();
        if let Some(existing) = snapshot.groups.iter_mut().find(|g| g.number == group) {
            if let Some(intensity) = intensity {
                existing.intensity = intensity;
            }
            if let Some(color) = color {
                existing.color = color;
            }
        }
        snapshot.infer_active_theme();
        let _ = tx.send(snapshot);
    }

    pub fn sender(&self) -> watch::Sender<Snapshot> {
        self.tx.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{ClientConfig, Executor};
    use crate::sim::{Faults, SimTransport, Simulator};
    use crate::types::Name;

    fn group(n: u8) -> GroupNumber {
        GroupNumber::new(n).unwrap()
    }

    fn intensity(v: u8) -> Intensity {
        Intensity::new(v).unwrap()
    }

    fn spawn(sim: Simulator) -> (Client, SimTransport) {
        let transport = SimTransport::new(sim);
        let (executor, client) = Executor::new(transport.clone(), ClientConfig::default());
        tokio::spawn(executor.run());
        (client, transport)
    }

    fn test_group(number: u8, name: &str, level: u8) -> Group {
        Group {
            number: group(number),
            name: Name::new(name).unwrap(),
            intensity: intensity(level),
            color: ColorRef::None,
        }
    }

    #[tokio::test]
    async fn a_full_poll_populates_everything() {
        let (client, _) = spawn(Simulator::new().with_name("lxtwo-1"));
        let (poller, rx) = Poller::new(client, PollConfig::default());
        poller.poll_all().await;

        let snapshot = rx.borrow().clone();
        assert!(snapshot.online);
        assert_eq!(snapshot.groups.len(), 1);
        assert_eq!(snapshot.themes.len(), 1);
        assert_eq!(snapshot.palette.len(), 10);
        assert_eq!(snapshot.theme_definitions.len(), 1);
        assert_eq!(snapshot.capabilities.unwrap().theme_slots, 40);
        assert!(!snapshot.themes_restricted);
    }

    #[tokio::test]
    async fn resolves_a_groups_colour_through_the_palette() {
        let (client, _) = spawn(Simulator::new().with_groups(&[("Front", 1, 100, 4)]));
        let (poller, rx) = Poller::new(client, PollConfig::default());
        poller.poll_all().await;

        let snapshot = rx.borrow().clone();
        let color = snapshot
            .group_color(group(1))
            .expect("slot 4 is in the palette");
        assert_eq!(color.hue.get(), 0);
        assert_eq!(color.saturation.get(), 100);
    }

    #[tokio::test]
    async fn a_group_pointing_at_no_colour_resolves_to_none() {
        let (client, _) = spawn(Simulator::new());
        let (poller, rx) = Poller::new(client, PollConfig::default());
        poller.poll_all().await;
        assert!(rx.borrow().group_color(group(1)).is_none());
    }

    #[test]
    fn active_theme_needs_unnamed_groups_to_be_off() {
        let mut snapshot = Snapshot {
            groups: vec![test_group(1, "Front", 50), test_group(2, "Path", 0)],
            ..Snapshot::default()
        };
        snapshot.theme_definitions.insert(
            0,
            vec![ThemeGroup {
                number: group(1),
                intensity: intensity(50),
                color: ColorRef::None,
            }],
        );
        snapshot.infer_active_theme();
        assert_eq!(snapshot.active_theme, Some(ThemeIndex::new(0).unwrap()));

        // Turn on a group the theme does not mention: no longer that theme.
        snapshot.groups[1].intensity = intensity(10);
        snapshot.infer_active_theme();
        assert_eq!(snapshot.active_theme, None);
    }

    #[test]
    fn manual_dimming_clears_the_theme_inference() {
        let mut snapshot = Snapshot {
            groups: vec![test_group(1, "Front", 50)],
            ..Snapshot::default()
        };
        snapshot.theme_definitions.insert(
            0,
            vec![ThemeGroup {
                number: group(1),
                intensity: intensity(50),
                color: ColorRef::None,
            }],
        );
        snapshot.infer_active_theme();
        assert!(snapshot.active_theme.is_some());

        snapshot.groups[0].intensity = intensity(51);
        snapshot.infer_active_theme();
        assert_eq!(
            snapshot.active_theme, None,
            "a nudged level is not the theme"
        );
    }

    #[test]
    fn an_empty_theme_is_never_active() {
        let mut snapshot = Snapshot {
            groups: vec![test_group(1, "Front", 0)],
            ..Snapshot::default()
        };
        snapshot.theme_definitions.insert(0, vec![]);
        snapshot.infer_active_theme();
        // Everything off would otherwise "match" an empty definition.
        assert_eq!(snapshot.active_theme, None);
    }

    #[tokio::test]
    async fn stays_online_through_an_isolated_failure() {
        let (client, transport) = spawn(Simulator::new());
        let (poller, rx) = Poller::new(client, PollConfig::default());
        poller.poll_all().await;
        assert!(rx.borrow().online);

        // Two failures: fewer than the threshold, so still online.
        transport.with(|sim| {
            sim.set_faults(Faults {
                offline: true,
                ..Faults::default()
            })
        });
        poller.poll_fast().await;
        poller.poll_fast().await;
        assert!(rx.borrow().online, "two misses is not an outage");
        assert_eq!(rx.borrow().consecutive_failures, 2);

        // The third crosses it.
        poller.poll_fast().await;
        assert!(!rx.borrow().online);
        assert_eq!(rx.borrow().poll_failures, 3);
    }

    #[tokio::test]
    async fn recovers_and_keeps_the_last_good_data_meanwhile() {
        let (client, transport) = spawn(Simulator::new().with_groups(&[("Front", 1, 42, 0)]));
        let (poller, rx) = Poller::new(client, PollConfig::default());
        poller.poll_all().await;

        transport.with(|sim| {
            sim.set_faults(Faults {
                offline: true,
                ..Faults::default()
            })
        });
        for _ in 0..4 {
            poller.poll_fast().await;
        }
        assert!(!rx.borrow().online);
        // Stale but present: better than blanking the entities.
        assert_eq!(rx.borrow().groups[0].intensity, intensity(42));

        transport.with(|sim| sim.set_faults(Faults::default()));
        poller.poll_fast().await;
        assert!(rx.borrow().online);
        assert_eq!(rx.borrow().consecutive_failures, 0);
    }

    #[tokio::test]
    async fn optimistic_updates_land_before_the_next_poll() {
        let (client, _) = spawn(Simulator::new().with_groups(&[("Front", 1, 0, 0)]));
        let (poller, rx) = Poller::new(client, PollConfig::default());
        poller.poll_all().await;
        assert_eq!(rx.borrow().groups[0].intensity, Intensity::OFF);

        Poller::apply_optimistic(&poller.sender(), group(1), Some(intensity(60)), None);
        assert_eq!(rx.borrow().groups[0].intensity, intensity(60));
    }

    #[tokio::test]
    async fn a_full_poll_reads_schedules_and_the_clock() {
        let (client, _) = spawn(Simulator::new());
        let (poller, rx) = Poller::new(client, PollConfig::default());
        poller.poll_all().await;

        let snapshot = rx.borrow().clone();
        let caps = snapshot.capabilities.as_ref().unwrap();
        assert!(caps.schedules, "the scheduling methods do exist");
        assert!(caps.clock);

        // Program 0's factory schedule: four entries.
        assert_eq!(snapshot.programs.len(), 1);
        assert_eq!(snapshot.schedule_entry_count(), 4);
        let program = snapshot
            .program(crate::schedule::ProgramIndex::new(0).unwrap())
            .expect("program 0");
        assert!(program.days.is_every_day());
        assert_eq!(program.entries[0].trigger, crate::schedule::Trigger::Sunset);
        assert_eq!(
            program.entries[0].at,
            crate::schedule::TriggerAt::Offset { minutes: -30 }
        );

        let time = snapshot.time.as_ref().expect("clock");
        assert_eq!(time.sunrise.as_deref(), Some("06:29"));
        assert_eq!(time.sunset.as_deref(), Some("16:43"));
        assert!(time.auto_dst);
        // The simulator's clock is fixed in the past, so the skew is large and
        // negative — the point is that it is computed at all.
        assert!(snapshot.clock_skew_seconds.is_some());
    }

    #[tokio::test]
    async fn a_zd_poll_skips_the_palette_rather_than_failing() {
        let (client, _) = spawn(Simulator::zd());
        let (poller, rx) = Poller::new(client, PollConfig::default());
        poller.poll_all().await;

        let snapshot = rx.borrow().clone();
        assert!(
            snapshot.online,
            "a colourless controller is not a broken one"
        );
        assert!(snapshot.palette.is_empty());
        assert!(!snapshot.capabilities.unwrap().color);
    }
}

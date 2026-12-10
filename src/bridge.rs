//! The MQTT runtime: broker plumbing plus command dispatch (design §7).
//!
//! [`Dispatcher`] turns a parsed [`Command`] into controller calls and holds no
//! MQTT state at all, so the whole command surface is exercised against the
//! simulator with no broker in the test suite. [`Bridge`] is the thin layer
//! that owns the connection.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use rumqttc::{AsyncClient, Event, Incoming, LastWill, MqttOptions, QoS};
use tokio::sync::{mpsc, watch};

use crate::client::{Client, ClientError};
use crate::config::MqttSection;
use crate::mqtt::{
    AdminAction, ColorGroups, Command, DeviceInfo, Message, Topics, availability_message,
    check_destructive, discovery_messages, state_messages,
};
use crate::palette::PaletteLedger;
use crate::schedule::{DayMask, Program, ProgramIndex, ScheduleEntry, SeasonDate, TriggerAt};
use crate::state::{Poller, RefreshHandle, Snapshot};
use crate::types::{ColorRef, GroupNumber, Hue, Intensity, Saturation, ThemeGroup, ThemeIndex};

/// Applies commands to the controller.
pub struct Dispatcher {
    client: Client,
    snapshots: watch::Receiver<Snapshot>,
    snapshot_tx: watch::Sender<Snapshot>,
    refresh: RefreshHandle,
    /// Which theme the "save current state" button writes to. Lives here
    /// rather than on the controller because the controller has nowhere to
    /// keep it.
    save_target: Arc<Mutex<ThemeIndex>>,
}

impl Dispatcher {
    pub fn new(
        client: Client,
        snapshots: watch::Receiver<Snapshot>,
        snapshot_tx: watch::Sender<Snapshot>,
        refresh: RefreshHandle,
    ) -> Self {
        Self {
            client,
            snapshots,
            snapshot_tx,
            refresh,
            save_target: Arc::new(Mutex::new(
                ThemeIndex::new(0).expect("0 is always a valid theme index"),
            )),
        }
    }

    pub fn save_target(&self) -> ThemeIndex {
        *self.lock_target()
    }

    fn lock_target(&self) -> std::sync::MutexGuard<'_, ThemeIndex> {
        match self.save_target.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Apply one command. The `Ok` string is a short human-readable account of
    /// what happened, used for the admin result topic and the log.
    pub async fn apply(&self, command: Command) -> Result<String, String> {
        match command {
            Command::SetGroup {
                group,
                on,
                intensity,
                color,
                wheel,
            } => self.set_group(group, on, intensity, color, wheel).await,

            Command::SelectTheme(Some(name)) => {
                let index = crate::mqtt::theme_index_by_name(&self.snapshots.borrow(), &name)
                    .ok_or_else(|| format!("no theme named '{name}'"))?;
                self.client
                    .illuminate_theme(index, true)
                    .await
                    .map_err(stringify)?;
                self.refresh.request();
                Ok(format!("activated theme {index} ('{name}')"))
            }
            Command::SelectTheme(None) | Command::ExtinguishAll => {
                self.client.extinguish_all().await.map_err(stringify)?;
                self.refresh.request();
                Ok("extinguished all groups".to_string())
            }
            Command::ActivateScene(index) => {
                self.client
                    .illuminate_theme(index, true)
                    .await
                    .map_err(stringify)?;
                self.refresh.request();
                Ok(format!("activated theme {index}"))
            }
            Command::IlluminateAll => {
                self.client.illuminate_all().await.map_err(stringify)?;
                self.refresh.request();
                // Named for what it does, not what the button suggests.
                Ok("all groups to 75%".to_string())
            }
            Command::FlashLights(on) => {
                self.client.flash_lights(on).await.map_err(stringify)?;
                Ok(format!(
                    "fixture assignment mode {}",
                    if on { "on" } else { "off" }
                ))
            }
            Command::Refresh | Command::HomeAssistantOnline => {
                self.refresh.request();
                Ok("refresh requested".to_string())
            }
            Command::SetSaveTarget(index) => {
                *self.lock_target() = index;
                Ok(format!("save target is theme {index}"))
            }
            Command::SaveToTarget => {
                let index = self.save_target();
                let saved = self
                    .client
                    .save_live_state_to_theme(index, None)
                    .await
                    .map_err(stringify)?;
                self.refresh.request();
                Ok(format!("saved {} group(s) into theme {index}", saved.len()))
            }
            Command::Admin(action) => self.admin(action).await,
        }
    }

    async fn set_group(
        &self,
        group: GroupNumber,
        on: Option<bool>,
        intensity: Option<Intensity>,
        color: Option<(Hue, Saturation)>,
        wheel: Option<u8>,
    ) -> Result<String, String> {
        let mut notes = Vec::new();

        // Colour first: setting it after the brightness would briefly show the
        // old colour at the new level.
        if let Some((hue, saturation)) = color {
            let slot = self
                .client
                .set_group_color(group, hue, saturation)
                .await
                .map_err(stringify)?;
            notes.push(format!("colour hue {hue} sat {saturation} in slot {slot}"));
        } else if let Some(wheel) = wheel {
            let existing = self
                .snapshots
                .borrow()
                .group(group)
                .map(|group| group.name.clone());
            let name = existing.ok_or_else(|| format!("group {group} is not known yet"))?;
            let color = ColorRef::wheel(wheel).map_err(|error| error.to_string())?;
            self.client
                .group_edit(group, &name, color)
                .await
                .map_err(stringify)?;
            notes.push(format!("colour wheel CW{wheel}"));
        }

        // Work out the intensity to send. "ON" with no brightness means
        // "restore something sensible", and the controller has no notion of a
        // previous level, so the last known one is used and full is the
        // fallback.
        let target = match (on, intensity) {
            (Some(false), _) => Some(Intensity::OFF),
            (_, Some(level)) if on != Some(false) => Some(level),
            (Some(true), None) => {
                let known = self
                    .snapshots
                    .borrow()
                    .group(group)
                    .map(|group| group.intensity);
                Some(match known {
                    Some(level) if !level.is_off() => level,
                    _ => Intensity::new(100).expect("100 is a valid intensity"),
                })
            }
            _ => None,
        };

        if let Some(level) = target {
            self.client
                .illuminate_group(group, level)
                .await
                .map_err(stringify)?;
            Poller::apply_optimistic(&self.snapshot_tx, group, Some(level), None);
            notes.push(format!("intensity {level}"));
        }

        if notes.is_empty() {
            return Ok(format!("group {group}: nothing to do"));
        }
        Ok(format!("group {group}: {}", notes.join(", ")))
    }

    async fn admin(&self, action: AdminAction) -> Result<String, String> {
        check_destructive(&action).map_err(|error| error.to_string())?;

        let outcome = match &action {
            AdminAction::GroupAdd { group, name, color } => {
                let group = number(*group)?;
                let (name, note) = crate::mqtt::admin_name(name).map_err(|e| e.to_string())?;
                self.client
                    .group_add(group, &name, ColorRef::from_wire(*color))
                    .await
                    .map_err(stringify)?;
                join_note(format!("added group {group} '{name}'"), note)
            }
            AdminAction::GroupRename { from, to } => {
                let (from_name, _) = crate::mqtt::admin_name(from).map_err(|e| e.to_string())?;
                let (to_name, note) = crate::mqtt::admin_name(to).map_err(|e| e.to_string())?;
                self.client
                    .group_rename(&from_name, &to_name)
                    .await
                    .map_err(stringify)?;
                join_note(format!("renamed '{from_name}' to '{to_name}'"), note)
            }
            AdminAction::GroupDelete { name } => {
                let (name, _) = crate::mqtt::admin_name(name).map_err(|e| e.to_string())?;
                self.client.group_delete(&name).await.map_err(stringify)?;
                format!("deleted group '{name}'")
            }
            AdminAction::GroupReorder { order } => {
                let order = numbers(order)?;
                self.client.group_reorder(&order).await.map_err(stringify)?;
                format!("reordered {} group(s)", order.len())
            }
            AdminAction::GroupSetColor {
                group,
                hue,
                saturation,
            } => {
                let group = number(*group)?;
                let hue = Hue::new(*hue).map_err(|e| e.to_string())?;
                let saturation = Saturation::new(*saturation).map_err(|e| e.to_string())?;
                let slot = self
                    .client
                    .set_group_color(group, hue, saturation)
                    .await
                    .map_err(stringify)?;
                format!("group {group} colour written to slot {slot}")
            }
            AdminAction::ThemeAdd { theme, name } => {
                let index = theme_index(*theme)?;
                let (name, note) = crate::mqtt::admin_name(name).map_err(|e| e.to_string())?;
                self.client
                    .theme_add(index, &name)
                    .await
                    .map_err(stringify)?;
                join_note(format!("added theme {index} '{name}'"), note)
            }
            AdminAction::ThemeRename { from, to } => {
                let (from_name, _) = crate::mqtt::admin_name(from).map_err(|e| e.to_string())?;
                let (to_name, note) = crate::mqtt::admin_name(to).map_err(|e| e.to_string())?;
                self.client
                    .theme_rename(&from_name, &to_name)
                    .await
                    .map_err(stringify)?;
                join_note(format!("renamed theme '{from_name}' to '{to_name}'"), note)
            }
            AdminAction::ThemeDelete { name } => {
                let (name, _) = crate::mqtt::admin_name(name).map_err(|e| e.to_string())?;
                self.client.theme_delete(&name).await.map_err(stringify)?;
                format!("deleted theme '{name}'")
            }
            AdminAction::ThemeReorder { order } => {
                let order = theme_indexes(order)?;
                self.client.theme_reorder(&order).await.map_err(stringify)?;
                format!("reordered {} theme(s)", order.len())
            }
            AdminAction::ThemeClear { theme } => {
                let index = theme_index(*theme)?;
                self.client.theme_clear(index).await.map_err(stringify)?;
                format!("cleared theme {index}")
            }
            AdminAction::ThemeSet { theme, groups } => {
                let index = theme_index(*theme)?;
                let mut records = Vec::with_capacity(groups.len());
                for record in groups {
                    records.push(ThemeGroup {
                        number: number(record.group)?,
                        intensity: Intensity::new(record.intensity)
                            .map_err(|error| error.to_string())?,
                        color: ColorRef::from_wire(record.color),
                    });
                }
                self.client
                    .theme_set(index, &records)
                    .await
                    .map_err(stringify)?;
                format!("theme {index} set to {} group(s)", records.len())
            }
            AdminAction::SaveToTheme { theme, groups } => {
                let index = theme_index(*theme)?;
                let only = match groups {
                    Some(list) => Some(numbers(list)?),
                    None => None,
                };
                let saved = self
                    .client
                    .save_live_state_to_theme(index, only.as_deref())
                    .await
                    .map_err(stringify)?;
                format!("saved {} group(s) into theme {index}", saved.len())
            }
            AdminAction::ColorSlotSet {
                slot,
                hue,
                saturation,
            } => {
                let slot = crate::types::ColorSlot::new(*slot).map_err(|e| e.to_string())?;
                // Writing a slot somebody else's group owns recolours that
                // group. Refuse rather than surprise them.
                let owner = PaletteLedger::owner(slot);
                if self.snapshots.borrow().group(owner).is_some() {
                    return Err(format!(
                        "slot {slot} is reserved for group {owner}; set that group's colour instead"
                    ));
                }
                let hue = Hue::new(*hue).map_err(|e| e.to_string())?;
                let saturation = Saturation::new(*saturation).map_err(|e| e.to_string())?;
                self.client
                    .color_slot_set(slot, hue, saturation)
                    .await
                    .map_err(stringify)?;
                format!("slot {slot} set to hue {hue} sat {saturation}")
            }
            AdminAction::AssignLight { serial, group } => {
                let group = number(*group)?;
                self.client
                    .assign_light(*serial, group)
                    .await
                    .map_err(stringify)?;
                format!("assigned fixture {serial} to group {group}")
            }
            AdminAction::ScheduleSet {
                program,
                start_date,
                end_date,
                exclusive,
                days,
                entries,
            } => {
                let index = program_index(*program)?;
                let mut records = Vec::with_capacity(entries.len());
                for entry in entries {
                    let trigger =
                        crate::mqtt::parse_trigger(&entry.trigger).map_err(|e| e.to_string())?;
                    records.push(ScheduleEntry {
                        trigger,
                        at: TriggerAt::parse(&entry.at, trigger)
                            .map_err(|error| error.to_string())?,
                        target: crate::mqtt::parse_schedule_target(&entry.target)
                            .map_err(|e| e.to_string())?,
                        color: ColorRef::from_wire(entry.color),
                        intensity: Intensity::new(entry.intensity)
                            .map_err(|error| error.to_string())?,
                    });
                }
                // Preserve whatever the program already says for any field the
                // caller left out: a partial payload must not blank the
                // seasonal dates or the day mask.
                let existing = self.snapshots.borrow().program(index).cloned();
                let program = Program {
                    index,
                    start_date: match start_date {
                        Some(value) => SeasonDate::from_wire(value),
                        None => existing
                            .as_ref()
                            .map_or(SeasonDate::None, |p| p.start_date.clone()),
                    },
                    end_date: match end_date {
                        Some(value) => SeasonDate::from_wire(value),
                        None => existing
                            .as_ref()
                            .map_or(SeasonDate::None, |p| p.end_date.clone()),
                    },
                    exclusive: *exclusive,
                    days: match days {
                        Some(values) => DayMask::from_wire(values),
                        None => existing.as_ref().map_or(DayMask::EVERY_DAY, |p| p.days),
                    },
                    entries: records,
                };
                self.client
                    .schedule_set(&program)
                    .await
                    .map_err(stringify)?;
                format!(
                    "schedule program {index} set to {} entr{}",
                    program.entries.len(),
                    if program.entries.len() == 1 {
                        "y"
                    } else {
                        "ies"
                    }
                )
            }
            AdminAction::ScheduleClear { program } => {
                let index = program_index(*program)?;
                self.client.schedule_clear(index).await.map_err(stringify)?;
                format!("cleared schedule program {index}")
            }
            AdminAction::GroupListClear { .. } => {
                self.client.group_list_clear().await.map_err(stringify)?;
                "cleared every group".to_string()
            }
            AdminAction::ThemeListClear { .. } => {
                self.client.theme_list_clear().await.map_err(stringify)?;
                "cleared every theme".to_string()
            }
        };

        // Structural changes invalidate the snapshot wholesale.
        self.refresh.request();
        Ok(outcome)
    }
}

fn stringify(error: ClientError) -> String {
    error.to_string()
}

fn join_note(text: String, note: Option<String>) -> String {
    match note {
        Some(note) => format!("{text} ({note})"),
        None => text,
    }
}

fn number(raw: u8) -> Result<GroupNumber, String> {
    GroupNumber::new(raw).map_err(|error| error.to_string())
}

fn numbers(raw: &[u8]) -> Result<Vec<GroupNumber>, String> {
    raw.iter().map(|value| number(*value)).collect()
}

fn program_index(raw: u8) -> Result<ProgramIndex, String> {
    ProgramIndex::new(raw).map_err(|error| error.to_string())
}

fn theme_index(raw: u8) -> Result<ThemeIndex, String> {
    ThemeIndex::new(raw).map_err(|error| error.to_string())
}

fn theme_indexes(raw: &[u8]) -> Result<Vec<ThemeIndex>, String> {
    raw.iter().map(|value| theme_index(*value)).collect()
}

/// Owns the broker connection and pumps messages in both directions.
pub struct Bridge {
    dispatcher: Dispatcher,
    snapshots: watch::Receiver<Snapshot>,
    topics: Topics,
    device: DeviceInfo,
    color_groups: ColorGroups,
    mqtt: AsyncClient,
}

impl Bridge {
    pub fn new(
        section: &MqttSection,
        password: Option<String>,
        dispatcher: Dispatcher,
        snapshots: watch::Receiver<Snapshot>,
        device: DeviceInfo,
    ) -> (Self, rumqttc::EventLoop) {
        let topics = section.topics();
        let mut options = MqttOptions::new(&section.client_id, &section.host, section.port);
        options.set_keep_alive(section.keep_alive());
        if let Some(username) = &section.username {
            options.set_credentials(username, password.unwrap_or_default());
        }
        // The broker publishes this for us if the daemon dies without saying
        // goodbye, so Home Assistant shows the entities unavailable rather
        // than keeping the last known state forever.
        options.set_last_will(LastWill::new(
            topics.availability(),
            "offline",
            QoS::AtLeastOnce,
            true,
        ));

        // The event loop is deliberately *not* a field: it holds a
        // `Box<dyn N>` that is not `Sync`, which would make `&Bridge` unable to
        // cross a task boundary and poison every `&self` helper below.
        let (mqtt, eventloop) = AsyncClient::new(options, 64);
        (
            Self {
                dispatcher,
                snapshots,
                topics,
                device,
                color_groups: section.color_groups(),
                mqtt,
            },
            eventloop,
        )
    }

    pub async fn run(self, eventloop: rumqttc::EventLoop, mut shutdown: watch::Receiver<bool>) {
        // The event loop gets its own task, and this one never awaits it.
        //
        // rumqttc only transmits queued packets while the loop is being
        // polled, and `AsyncClient::publish` blocks once its request channel
        // fills. Polling inside the same select! as the publishing meant that
        // announcing a real installation — 37 lights plus scenes, buttons and
        // sensors, comfortably past the channel's 64 — filled the channel,
        // blocked the publish, and so stopped the loop that would have drained
        // it. A deadlock on the first connect, on any system large enough.
        //
        // Separating them means publishes can await freely, because something
        // is always draining.
        //
        // That only holds if the pump itself never blocks. It used to forward
        // every packet into a bounded channel, PubAcks included: a state
        // publish of more than 64 QoS 1 messages, made while this loop was
        // busy publishing, filled the channel with acks, blocked the pump, and
        // so stopped the loop again. Keepalives stopped, the broker dropped
        // us and published the LWT, and nothing ever reconnected. So: forward
        // only the packets the bridge acts on, and never wait to forward them.
        let (incoming_tx, mut incoming) = mpsc::unbounded_channel::<Incoming>();
        let pump = tokio::spawn(async move {
            let mut eventloop = eventloop;
            loop {
                match eventloop.poll().await {
                    Ok(Event::Incoming(packet @ (Incoming::ConnAck(_) | Incoming::Publish(_)))) => {
                        if incoming_tx.send(packet).is_err() {
                            return; // bridge gone
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        // rumqttc reconnects on its own; log and let it.
                        tracing::warn!(%error, "mqtt connection error");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        });

        let mut snapshots = self.snapshots.clone();
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        // Say goodbye properly; the LWT is for the ungraceful
                        // case.
                        let _ = self
                            .publish(&availability_message(&self.topics, false))
                            .await;
                        let _ = self.mqtt.disconnect().await;
                        pump.abort();
                        tracing::info!("mqtt bridge shutting down");
                        return;
                    }
                }
                changed = snapshots.changed() => {
                    if changed.is_err() {
                        pump.abort();
                        return; // poller gone
                    }
                    self.publish_state().await;
                }
                packet = incoming.recv() => {
                    match packet {
                        Some(Incoming::ConnAck(_)) => {
                            tracing::info!("connected to broker");
                            self.on_connect().await;
                        }
                        Some(Incoming::Publish(publish)) => {
                            let topic = publish.topic.clone();
                            let payload =
                                String::from_utf8_lossy(&publish.payload).into_owned();
                            self.on_message(&topic, &payload).await;
                        }
                        Some(_) => {}
                        None => {
                            tracing::warn!("mqtt event pump stopped");
                            return;
                        }
                    }
                }
            }
        }
    }

    async fn on_connect(&self) {
        for topic in self.topics.subscriptions() {
            if let Err(error) = self.mqtt.subscribe(&topic, QoS::AtLeastOnce).await {
                tracing::warn!(%topic, %error, "subscribe failed");
            }
        }
        let _ = self
            .publish(&availability_message(&self.topics, true))
            .await;
        self.publish_discovery().await;
        self.publish_state().await;
    }

    async fn publish_discovery(&self) {
        let snapshot = self.snapshots.borrow().clone();
        let mut sent = 0usize;
        for message in discovery_messages(&snapshot, &self.topics, &self.device, &self.color_groups)
        {
            if let Err(error) = self.publish(&message).await {
                tracing::warn!(topic = %message.topic, %error, "discovery publish failed");
            } else {
                sent += 1;
            }
        }
        tracing::info!(entities = sent, "published discovery");
    }

    async fn publish_state(&self) {
        let snapshot = self.snapshots.borrow().clone();
        let messages = state_messages(
            &snapshot,
            &self.topics,
            &self.color_groups,
            self.dispatcher.save_target(),
        );
        for message in messages {
            if let Err(error) = self.publish(&message).await {
                tracing::warn!(topic = %message.topic, %error, "state publish failed");
            }
        }
        let _ = self
            .publish(&availability_message(&self.topics, snapshot.online))
            .await;
    }

    async fn on_message(&self, topic: &str, payload: &str) {
        let command = match crate::mqtt::parse_command(&self.topics, topic, payload) {
            Ok(command) => command,
            Err(error) => {
                tracing::debug!(%topic, %error, "ignoring message");
                return;
            }
        };

        let is_admin = matches!(command, Command::Admin(_));
        let republish = matches!(command, Command::HomeAssistantOnline);
        let described = format!("{command:?}");

        match self.dispatcher.apply(command).await {
            Ok(detail) => {
                tracing::info!(%detail, "command applied");
                if is_admin {
                    self.publish_admin_result(&described, Ok(&detail)).await;
                }
            }
            Err(error) => {
                tracing::warn!(%described, %error, "command failed");
                if is_admin {
                    self.publish_admin_result(&described, Err(&error)).await;
                }
            }
        }

        if republish {
            self.publish_discovery().await;
            self.publish_state().await;
        }
    }

    async fn publish_admin_result(&self, command: &str, outcome: Result<&str, &str>) {
        let payload = match outcome {
            Ok(detail) => serde_json::json!({ "ok": true, "command": command, "detail": detail }),
            Err(error) => serde_json::json!({ "ok": false, "command": command, "error": error }),
        };
        let message = Message {
            topic: self.topics.admin_result(),
            payload: payload.to_string(),
            retain: false,
        };
        if let Err(error) = self.publish(&message).await {
            tracing::warn!(%error, "admin result publish failed");
        }
    }

    async fn publish(&self, message: &Message) -> Result<(), rumqttc::ClientError> {
        self.mqtt
            .publish(
                &message.topic,
                QoS::AtLeastOnce,
                message.retain,
                message.payload.as_bytes(),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{ClientConfig, Executor};
    use crate::mqtt::AdminThemeGroup;
    use crate::sim::{SimTransport, Simulator};
    use crate::state::PollConfig;

    struct Harness {
        dispatcher: Dispatcher,
        sim: SimTransport,
        snapshots: watch::Receiver<Snapshot>,
    }

    async fn harness(sim: Simulator) -> Harness {
        let transport = SimTransport::new(sim);
        let (executor, client) = Executor::new(transport.clone(), ClientConfig::default());
        tokio::spawn(executor.run());
        let (poller, snapshots) = Poller::new(client.clone(), PollConfig::default());
        poller.poll_all().await;
        let dispatcher = Dispatcher::new(
            client,
            snapshots.clone(),
            poller.sender(),
            poller.refresh_handle(),
        );
        Harness {
            dispatcher,
            sim: transport,
            snapshots,
        }
    }

    async fn permissive_harness(sim: Simulator) -> Harness {
        let transport = SimTransport::new(sim);
        let (executor, client) = Executor::new(
            transport.clone(),
            ClientConfig {
                allow_destructive: true,
                ..ClientConfig::default()
            },
        );
        tokio::spawn(executor.run());
        let (poller, snapshots) = Poller::new(client.clone(), PollConfig::default());
        poller.poll_all().await;
        let dispatcher = Dispatcher::new(
            client,
            snapshots.clone(),
            poller.sender(),
            poller.refresh_handle(),
        );
        Harness {
            dispatcher,
            sim: transport,
            snapshots,
        }
    }

    fn group(n: u8) -> GroupNumber {
        GroupNumber::new(n).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn turning_a_light_on_with_brightness() {
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 0, 0)])).await;
        h.dispatcher
            .apply(Command::SetGroup {
                group: group(1),
                on: Some(true),
                intensity: Some(Intensity::from_ha_brightness(255)),
                color: None,
                wheel: None,
            })
            .await
            .unwrap();
        h.sim
            .with(|sim| assert_eq!(sim.group_intensity(1), Some(100)));
    }

    #[tokio::test(start_paused = true)]
    async fn off_wins_over_a_brightness_in_the_same_payload() {
        // HA can send {"state":"OFF","brightness":128}; honouring the
        // brightness would leave the light on.
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 80, 0)])).await;
        h.dispatcher
            .apply(Command::SetGroup {
                group: group(1),
                on: Some(false),
                intensity: Some(Intensity::new(50).unwrap()),
                color: None,
                wheel: None,
            })
            .await
            .unwrap();
        h.sim
            .with(|sim| assert_eq!(sim.group_intensity(1), Some(0)));
    }

    #[tokio::test(start_paused = true)]
    async fn on_without_brightness_restores_the_last_known_level() {
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 42, 0)])).await;
        h.dispatcher
            .apply(Command::SetGroup {
                group: group(1),
                on: Some(true),
                intensity: None,
                color: None,
                wheel: None,
            })
            .await
            .unwrap();
        h.sim
            .with(|sim| assert_eq!(sim.group_intensity(1), Some(42)));
    }

    #[tokio::test(start_paused = true)]
    async fn on_without_brightness_from_off_goes_to_full() {
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 0, 0)])).await;
        h.dispatcher
            .apply(Command::SetGroup {
                group: group(1),
                on: Some(true),
                intensity: None,
                color: None,
                wheel: None,
            })
            .await
            .unwrap();
        h.sim
            .with(|sim| assert_eq!(sim.group_intensity(1), Some(100)));
    }

    #[tokio::test(start_paused = true)]
    async fn setting_colour_and_brightness_together() {
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 0, 0)])).await;
        let detail = h
            .dispatcher
            .apply(Command::SetGroup {
                group: group(1),
                on: Some(true),
                intensity: Some(Intensity::new(60).unwrap()),
                color: Some((Hue::new(300).unwrap(), Saturation::new(70).unwrap())),
                wheel: None,
            })
            .await
            .unwrap();
        assert!(detail.contains("slot 250"), "{detail}");
        h.sim.with(|sim| {
            assert_eq!(sim.palette_entry(250), Some((300, 70)));
            assert_eq!(sim.group_color(1), Some(250));
            assert_eq!(sim.group_intensity(1), Some(60));
            assert_eq!(sim.group_name(1), Some("Front"));
        });
    }

    #[tokio::test(start_paused = true)]
    async fn an_effect_sets_a_colour_wheel_and_keeps_the_name() {
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 50, 0)])).await;
        h.dispatcher
            .apply(Command::SetGroup {
                group: group(1),
                on: None,
                intensity: None,
                color: None,
                wheel: Some(3),
            })
            .await
            .unwrap();
        h.sim.with(|sim| {
            assert_eq!(sim.group_color(1), Some(253));
            assert_eq!(sim.group_name(1), Some("Front"));
        });
    }

    #[tokio::test(start_paused = true)]
    async fn selecting_a_theme_by_name_and_turning_it_off() {
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 0, 0)])).await;
        h.dispatcher
            .apply(Command::SelectTheme(Some("New".to_string())))
            .await
            .unwrap();
        h.sim
            .with(|sim| assert_eq!(sim.group_intensity(1), Some(100)));

        h.dispatcher
            .apply(Command::SelectTheme(None))
            .await
            .unwrap();
        h.sim
            .with(|sim| assert_eq!(sim.group_intensity(1), Some(0)));
    }

    #[tokio::test]
    async fn an_unknown_theme_name_is_rejected_without_touching_the_controller() {
        let h = harness(Simulator::new()).await;
        let before = h.sim.with(|sim| sim.requests);
        let error = h
            .dispatcher
            .apply(Command::SelectTheme(Some("Nope".to_string())))
            .await
            .unwrap_err();
        assert!(error.contains("no theme named"));
        assert_eq!(h.sim.with(|sim| sim.requests), before);
    }

    #[tokio::test(start_paused = true)]
    async fn illuminate_all_reports_seventy_five_percent() {
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 0, 0)])).await;
        let detail = h.dispatcher.apply(Command::IlluminateAll).await.unwrap();
        assert!(detail.contains("75%"), "{detail}");
        h.sim
            .with(|sim| assert_eq!(sim.group_intensity(1), Some(75)));
    }

    #[tokio::test(start_paused = true)]
    async fn the_save_target_drives_save_to_theme() {
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 33, 0)])).await;
        assert_eq!(h.dispatcher.save_target().get(), 0);

        h.dispatcher
            .apply(Command::SetSaveTarget(ThemeIndex::new(7).unwrap()))
            .await
            .unwrap();
        assert_eq!(h.dispatcher.save_target().get(), 7);

        let detail = h.dispatcher.apply(Command::SaveToTarget).await.unwrap();
        assert!(detail.contains("theme 7"), "{detail}");
        h.sim.with(|sim| {
            assert_eq!(sim.theme_groups(7).unwrap(), vec![(1, 33, 0)]);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn admin_group_lifecycle() {
        let h = harness(Simulator::new()).await;

        h.dispatcher
            .apply(Command::Admin(AdminAction::GroupAdd {
                group: 5,
                name: "Trees".to_string(),
                color: 0,
            }))
            .await
            .unwrap();
        h.sim
            .with(|sim| assert_eq!(sim.group_name(5), Some("Trees")));

        h.dispatcher
            .apply(Command::Admin(AdminAction::GroupRename {
                from: "Trees".to_string(),
                to: "Oak Trees".to_string(),
            }))
            .await
            .unwrap();
        h.sim
            .with(|sim| assert_eq!(sim.group_name(5), Some("Oak Trees")));

        h.dispatcher
            .apply(Command::Admin(AdminAction::GroupDelete {
                name: "Oak Trees".to_string(),
            }))
            .await
            .unwrap();
        h.sim.with(|sim| assert!(sim.group_name(5).is_none()));
    }

    #[tokio::test(start_paused = true)]
    async fn admin_reports_the_controllers_name_truncation() {
        let h = harness(Simulator::new()).await;
        let detail = h
            .dispatcher
            .apply(Command::Admin(AdminAction::GroupAdd {
                group: 9,
                name: "a-really-long-name-that-will-not-fit".to_string(),
                color: 0,
            }))
            .await
            .unwrap();
        assert!(detail.contains("truncated"), "{detail}");
    }

    #[tokio::test(start_paused = true)]
    async fn admin_theme_set_and_clear() {
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 0, 0)])).await;
        h.dispatcher
            .apply(Command::Admin(AdminAction::ThemeSet {
                theme: 3,
                groups: vec![AdminThemeGroup {
                    group: 1,
                    intensity: 55,
                    color: 4,
                }],
            }))
            .await
            .unwrap();
        h.sim
            .with(|sim| assert_eq!(sim.theme_groups(3).unwrap(), vec![(1, 55, 4)]));

        h.dispatcher
            .apply(Command::Admin(AdminAction::ThemeClear { theme: 3 }))
            .await
            .unwrap();
        h.sim
            .with(|sim| assert!(sim.theme_groups(3).unwrap().is_empty()));
    }

    #[tokio::test(start_paused = true)]
    async fn refuses_to_write_a_palette_slot_another_group_owns() {
        // Slot 250 belongs to group 1. Writing it directly would silently
        // recolour that group.
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 0, 0)])).await;
        let error = h
            .dispatcher
            .apply(Command::Admin(AdminAction::ColorSlotSet {
                slot: 250,
                hue: 10,
                saturation: 10,
            }))
            .await
            .unwrap_err();
        assert!(error.contains("reserved for group 1"), "{error}");
        h.sim.with(|sim| assert_eq!(sim.palette_entry(250), None));
    }

    #[tokio::test(start_paused = true)]
    async fn allows_writing_an_unowned_palette_slot() {
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 0, 0)])).await;
        // Slot 200 maps to group 51, which does not exist.
        h.dispatcher
            .apply(Command::Admin(AdminAction::ColorSlotSet {
                slot: 200,
                hue: 10,
                saturation: 10,
            }))
            .await
            .unwrap();
        h.sim
            .with(|sim| assert_eq!(sim.palette_entry(200), Some((10, 10))));
    }

    #[tokio::test]
    async fn a_wipe_without_the_confirmation_string_is_refused() {
        let h = permissive_harness(Simulator::new()).await;
        let error = h
            .dispatcher
            .apply(Command::Admin(AdminAction::GroupListClear {
                confirm: "sure".to_string(),
            }))
            .await
            .unwrap_err();
        assert!(error.contains("yes-really-wipe"), "{error}");
        h.sim.with(|sim| assert_eq!(sim.group_count(), 1));
    }

    #[tokio::test]
    async fn a_wipe_needs_both_the_confirmation_and_the_config_flag() {
        // Confirmation present, but allow_destructive is off.
        let h = harness(Simulator::new()).await;
        let error = h
            .dispatcher
            .apply(Command::Admin(AdminAction::GroupListClear {
                confirm: "yes-really-wipe".to_string(),
            }))
            .await
            .unwrap_err();
        assert!(error.contains("allow_destructive"), "{error}");
        h.sim.with(|sim| assert_eq!(sim.group_count(), 1));

        // Both present: it goes through.
        let h = permissive_harness(Simulator::new()).await;
        h.dispatcher
            .apply(Command::Admin(AdminAction::GroupListClear {
                confirm: "yes-really-wipe".to_string(),
            }))
            .await
            .unwrap();
        h.sim.with(|sim| assert_eq!(sim.group_count(), 0));
    }

    #[tokio::test]
    async fn theme_writes_surface_the_restricted_flag_as_an_error() {
        let h = harness(Simulator::new().with_restricted(true)).await;
        let error = h
            .dispatcher
            .apply(Command::Admin(AdminAction::ThemeClear { theme: 0 }))
            .await
            .unwrap_err();
        assert!(error.contains("restricted"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn optimistic_state_appears_before_the_next_poll() {
        let h = harness(Simulator::new().with_groups(&[("Front", 1, 0, 0)])).await;
        h.dispatcher
            .apply(Command::SetGroup {
                group: group(1),
                on: Some(true),
                intensity: Some(Intensity::new(25).unwrap()),
                color: None,
                wheel: None,
            })
            .await
            .unwrap();
        // No poll has run since; the snapshot already reflects the command.
        assert_eq!(
            h.snapshots.borrow().group(group(1)).unwrap().intensity,
            Intensity::new(25).unwrap()
        );
    }

    #[tokio::test]
    async fn a_command_for_an_unknown_group_fails_cleanly() {
        let h = harness(Simulator::new()).await;
        let error = h
            .dispatcher
            .apply(Command::SetGroup {
                group: group(200),
                on: None,
                intensity: None,
                color: None,
                wheel: Some(1),
            })
            .await
            .unwrap_err();
        assert!(error.contains("not known yet"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn schedule_writes_need_allow_destructive() {
        // The request shape is inferred from the read shape, so the write is
        // gated rather than offered by default.
        let h = harness(Simulator::new()).await;
        let error = h
            .dispatcher
            .apply(Command::Admin(AdminAction::ScheduleClear { program: 3 }))
            .await
            .unwrap_err();
        assert!(error.contains("inferred"), "{error}");
        assert!(error.contains("allow_destructive"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_permitted_schedule_write_reaches_the_controller() {
        let h = permissive_harness(Simulator::new()).await;
        h.dispatcher
            .apply(Command::Admin(AdminAction::ScheduleSet {
                program: 3,
                start_date: None,
                end_date: None,
                exclusive: false,
                days: Some(vec![1, 0, 1, 0, 1, 0, 1]),
                entries: vec![crate::mqtt::AdminScheduleEntry {
                    trigger: "sunset".to_string(),
                    at: "-00:45".to_string(),
                    target: "all".to_string(),
                    intensity: 80,
                    color: 0,
                }],
            }))
            .await
            .unwrap();

        h.sim.with(|sim| {
            assert_eq!(sim.program_entries(3), Some(1));
            assert_eq!(sim.program_days(3), Some(vec![1, 0, 1, 0, 1, 0, 1]));
        });

        h.dispatcher
            .apply(Command::Admin(AdminAction::ScheduleClear { program: 3 }))
            .await
            .unwrap();
        h.sim
            .with(|sim| assert_eq!(sim.program_entries(3), Some(0)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_partial_schedule_payload_keeps_the_existing_day_mask() {
        let h = permissive_harness(Simulator::new()).await;
        // Program 0 ships with every day set; a payload that omits `days`
        // must not blank it.
        h.dispatcher
            .apply(Command::Admin(AdminAction::ScheduleSet {
                program: 0,
                start_date: None,
                end_date: None,
                exclusive: false,
                days: None,
                entries: vec![crate::mqtt::AdminScheduleEntry {
                    trigger: "time".to_string(),
                    at: "21:00".to_string(),
                    target: "group:1".to_string(),
                    intensity: 50,
                    color: 0,
                }],
            }))
            .await
            .unwrap();
        h.sim.with(|sim| {
            assert_eq!(sim.program_days(0), Some(vec![1, 1, 1, 1, 1, 1, 1]));
            assert_eq!(sim.program_entries(0), Some(1));
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_bad_schedule_trigger_is_rejected_before_the_wire() {
        let h = permissive_harness(Simulator::new()).await;
        let before = h.sim.with(|sim| sim.requests);
        let error = h
            .dispatcher
            .apply(Command::Admin(AdminAction::ScheduleSet {
                program: 1,
                start_date: None,
                end_date: None,
                exclusive: false,
                days: None,
                entries: vec![crate::mqtt::AdminScheduleEntry {
                    trigger: "dusk".to_string(),
                    at: "-00:30".to_string(),
                    target: "all".to_string(),
                    intensity: 100,
                    color: 0,
                }],
            }))
            .await
            .unwrap_err();
        assert!(error.contains("trigger must be"), "{error}");
        assert_eq!(h.sim.with(|sim| sim.requests), before);
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_assignment_rejects_a_bad_group_before_the_wire() {
        // Group 0 is not a group number. Caught locally, so the controller
        // never sees it.
        let h = harness(Simulator::new()).await;
        let before = h.sim.with(|sim| sim.requests);
        let error = h
            .dispatcher
            .apply(Command::Admin(AdminAction::AssignLight {
                serial: 654321,
                group: 0,
            }))
            .await
            .unwrap_err();
        assert!(error.contains("group number"), "{error}");
        assert_eq!(h.sim.with(|sim| sim.requests), before);
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_assignment_surfaces_an_unknown_group_from_the_controller() {
        // Group 200 is a valid number that does not exist on this controller,
        // so the rejection has to come back over the wire as status 242.
        let h = harness(Simulator::new()).await;
        let error = h
            .dispatcher
            .apply(Command::Admin(AdminAction::AssignLight {
                serial: 654321,
                group: 200,
            }))
            .await
            .unwrap_err();
        assert!(error.contains("242"), "{error}");
    }
}

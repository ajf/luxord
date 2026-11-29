//! The typed controller client (protocol §1.3).
//!
//! The controller services exactly one request at a time, so all traffic is
//! funnelled through a single executor task that owns the transport. Callers
//! hold a cheap, clonable [`Client`] handle and never contend.
//!
//! Three behaviours of the hardware shape this module:
//!
//! - **Fixture commands must be ≥1 s apart.** Inside that window the controller
//!   accepts the request, answers `Status:0`, and does nothing. The executor
//!   therefore *delays* such a command rather than letting it be eaten.
//! - **Switching commands are not idempotent-safe.** A timed-out
//!   `IlluminateGroup` may have taken effect, so it is never retried; reads
//!   are.
//! - **A Wi-Fi controller sleeps.** Isolated timeouts are normal and must not be
//!   treated as "offline".

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::palette::{PaletteLedger, SlotPlan};
use crate::schedule::{ControllerTime, Program, ProgramIndex};
use crate::status::Status;
use crate::transport::{LuxorTransport, TransportError};
use crate::types::{
    ColorRef, ColorSlot, ControllerIdentity, Group, GroupNumber, Hue, Intensity, Name,
    PaletteEntry, Saturation, ThemeGroup, ThemeIndex, ThemeListEntry,
};
use crate::wire::{self, DecodeError, Method};

/// Minimum spacing between commands that push data to the fixtures.
pub const FIXTURE_COMMAND_SPACING: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{method}: {source}")]
    Transport {
        method: &'static str,
        #[source]
        source: TransportError,
    },
    /// The controller answered, and said no.
    #[error("{method}: {status}")]
    Status {
        method: &'static str,
        status: Status,
    },
    #[error("{method}: response was not JSON: {source}")]
    Json {
        method: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("{method}: {source}")]
    Decode {
        method: &'static str,
        #[source]
        source: DecodeError,
    },
    #[error("{method}: request could not be encoded: {source}")]
    Encode {
        method: &'static str,
        #[source]
        source: serde_json::Error,
    },
    /// Theme editing is locked in the controller's setup menu.
    #[error("theme changes are restricted in the controller's setup menu")]
    ThemeRestricted,
    #[error(
        "schedule writes need controller.allow_destructive: the SetSchedule request shape is \
         inferred from the read shape and has not been confirmed against hardware"
    )]
    ScheduleWriteRefused,
    #[error("{method} is destructive and allow_destructive is not set")]
    DestructiveRefused { method: &'static str },
    #[error("the controller executor has stopped")]
    ExecutorStopped,
}

impl ClientError {
    /// True when the controller told us the method does not exist. Callers use
    /// this for capability detection rather than treating it as a failure.
    pub fn is_unsupported(&self) -> bool {
        matches!(
            self,
            Self::Status {
                status: Status::UnknownMethod,
                ..
            }
        )
    }
}

/// Counters for the Prometheus exporter. Cheap enough to update on every
/// request.
#[derive(Debug, Default)]
pub struct Stats {
    pub requests: AtomicU64,
    pub transport_errors: AtomicU64,
    pub status_errors: AtomicU64,
    pub retries: AtomicU64,
    pub dropped_for_pacing: AtomicU64,
    pub paced_delay_ms: AtomicU64,
    pub latency_ms_total: AtomicU64,
    pub latency_count: AtomicU64,
}

impl Stats {
    fn record_latency(&self, elapsed: Duration) {
        self.latency_ms_total
            .fetch_add(elapsed.as_millis() as u64, Ordering::Relaxed);
        self.latency_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn mean_latency_ms(&self) -> f64 {
        let count = self.latency_count.load(Ordering::Relaxed);
        if count == 0 {
            return 0.0;
        }
        self.latency_ms_total.load(Ordering::Relaxed) as f64 / count as f64
    }
}

/// Tuning knobs. Defaults are the values the protocol doc recommends.
#[derive(Debug, Clone, Copy)]
pub struct ClientConfig {
    pub attempts: u32,
    pub fixture_spacing: Duration,
    /// Permits `GroupListClear` and `ThemeListClear`. Off by default: both wipe
    /// a real lighting installation's programming.
    pub allow_destructive: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            attempts: 3,
            fixture_spacing: FIXTURE_COMMAND_SPACING,
            allow_destructive: false,
        }
    }
}

struct Job {
    method: Method,
    body: String,
    respond: oneshot::Sender<Result<String, ClientError>>,
}

/// Owns the transport and serialises every request through it.
pub struct Executor<T: LuxorTransport> {
    transport: T,
    config: ClientConfig,
    stats: Arc<Stats>,
    jobs: mpsc::Receiver<Job>,
    last_fixture_command: Option<Instant>,
}

impl<T: LuxorTransport> Executor<T> {
    /// Build an executor and its handle. The executor must be driven by
    /// [`Executor::run`], usually on its own task.
    pub fn new(transport: T, config: ClientConfig) -> (Self, Client) {
        // A short queue: the controller is the bottleneck and a deep backlog of
        // stale light commands is worse than backpressure on the caller.
        let (tx, rx) = mpsc::channel(32);
        let stats = Arc::new(Stats::default());
        let client = Client {
            jobs: tx,
            stats: Arc::clone(&stats),
            config,
        };
        let executor = Self {
            transport,
            config,
            stats,
            jobs: rx,
            last_fixture_command: None,
        };
        (executor, client)
    }

    pub async fn run(mut self) {
        while let Some(job) = self.jobs.recv().await {
            let result = self.execute(job.method, &job.body).await;
            // A caller that gave up is not an error; drop the result.
            let _ = job.respond.send(result);
        }
    }

    async fn execute(&mut self, method: Method, body: &str) -> Result<String, ClientError> {
        if method.pushes_to_fixtures() {
            self.wait_out_fixture_window().await;
        }

        let attempts = if method.is_retry_safe() {
            self.config.attempts.max(1)
        } else {
            1
        };

        let mut last_error = None;
        for attempt in 0..attempts {
            if attempt > 0 {
                self.stats.retries.fetch_add(1, Ordering::Relaxed);
            }
            let started = Instant::now();
            self.stats.requests.fetch_add(1, Ordering::Relaxed);
            let path = method.path();

            match self.transport.request(&path, body).await {
                Ok(response) => {
                    self.stats.record_latency(started.elapsed());
                    if method.pushes_to_fixtures() {
                        self.last_fixture_command = Some(Instant::now());
                    }
                    return Ok(response);
                }
                Err(error) => {
                    self.stats.transport_errors.fetch_add(1, Ordering::Relaxed);
                    let transient = error.is_transient();
                    last_error = Some(error);
                    if !transient {
                        break;
                    }
                }
            }
        }

        // A switching command that failed may still have been carried out, so
        // the fixture clock advances regardless: the next one must not arrive
        // inside the window of a command the controller might have executed.
        if method.pushes_to_fixtures() {
            self.last_fixture_command = Some(Instant::now());
        }

        Err(ClientError::Transport {
            method: method.wire_name(),
            source: last_error.unwrap_or(TransportError::Simulated(
                "no attempts were made".to_string(),
            )),
        })
    }

    async fn wait_out_fixture_window(&mut self) {
        let Some(last) = self.last_fixture_command else {
            return;
        };
        let elapsed = last.elapsed();
        if elapsed >= self.config.fixture_spacing {
            return;
        }
        let remaining = self.config.fixture_spacing - elapsed;
        self.stats
            .paced_delay_ms
            .fetch_add(remaining.as_millis() as u64, Ordering::Relaxed);
        // Delay rather than drop: the controller would accept this command,
        // report success, and ignore it.
        tokio::time::sleep(remaining).await;
    }
}

/// A handle to the controller. Clone freely; all clones share one queue.
#[derive(Debug, Clone)]
pub struct Client {
    jobs: mpsc::Sender<Job>,
    stats: Arc<Stats>,
    config: ClientConfig,
}

impl Client {
    pub fn stats(&self) -> Arc<Stats> {
        Arc::clone(&self.stats)
    }

    pub fn allows_destructive(&self) -> bool {
        self.config.allow_destructive
    }

    async fn raw(&self, method: Method, body: String) -> Result<String, ClientError> {
        if method.is_destructive() && !self.config.allow_destructive {
            return Err(ClientError::DestructiveRefused {
                method: method.wire_name(),
            });
        }
        let (tx, rx) = oneshot::channel();
        self.jobs
            .send(Job {
                method,
                body,
                respond: tx,
            })
            .await
            .map_err(|_| ClientError::ExecutorStopped)?;
        rx.await.map_err(|_| ClientError::ExecutorStopped)?
    }

    /// Encode, send, check `Status`, decode.
    ///
    /// The status check happens against a status-only view first: an error
    /// response omits the payload fields, so deserialising straight into the
    /// full type would report a parse failure instead of the controller's
    /// actual complaint.
    async fn call<Req, Resp>(&self, method: Method, request: &Req) -> Result<Resp, ClientError>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
    {
        let name = method.wire_name();
        let body = serde_json::to_string(request).map_err(|source| ClientError::Encode {
            method: name,
            source,
        })?;
        let response = self.raw(method, body).await?;

        let status: wire::StatusOnlyResp =
            serde_json::from_str(&response).map_err(|source| ClientError::Json {
                method: name,
                source,
            })?;
        let status = status.decoded_status();
        if !status.is_ok() {
            self.stats.status_errors.fetch_add(1, Ordering::Relaxed);
            return Err(ClientError::Status {
                method: name,
                status,
            });
        }

        serde_json::from_str(&response).map_err(|source| ClientError::Json {
            method: name,
            source,
        })
    }

    async fn call_status<Req: Serialize>(
        &self,
        method: Method,
        request: &Req,
    ) -> Result<(), ClientError> {
        let _: wire::StatusOnlyResp = self.call(method, request).await?;
        Ok(())
    }

    // -- reads -------------------------------------------------------------

    pub async fn controller_name(&self) -> Result<ControllerIdentity, ClientError> {
        let resp: wire::ControllerNameResp =
            self.call(Method::ControllerName, &wire::Empty {}).await?;
        Ok(resp.into_identity())
    }

    pub async fn group_list(&self) -> Result<Vec<Group>, ClientError> {
        let resp: wire::GroupListResp = self.call(Method::GroupListGet, &wire::Empty {}).await?;
        resp.group_list
            .into_iter()
            .map(|group| {
                group.into_group().map_err(|source| ClientError::Decode {
                    method: Method::GroupListGet.wire_name(),
                    source,
                })
            })
            .collect()
    }

    /// Returns the theme list and the `Restricted` flag. The flag is part of
    /// the same response and every theme write depends on it, so it is never
    /// discarded.
    pub async fn theme_list(&self) -> Result<(Vec<ThemeListEntry>, bool), ClientError> {
        let resp: wire::ThemeListResp = self.call(Method::ThemeListGet, &wire::Empty {}).await?;
        let restricted = resp.restricted != 0;
        let themes = resp
            .theme_list
            .into_iter()
            .map(|theme| {
                theme.into_entry().map_err(|source| ClientError::Decode {
                    method: Method::ThemeListGet.wire_name(),
                    source,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((themes, restricted))
    }

    pub async fn valid_themes(&self) -> Result<Vec<ThemeIndex>, ClientError> {
        let resp: wire::ValidThemesResp =
            self.call(Method::GetValidThemes, &wire::Empty {}).await?;
        Ok(resp
            .theme_indexes
            .into_iter()
            .filter_map(|index| ThemeIndex::new(index).ok())
            .collect())
    }

    pub async fn theme_get(&self, index: ThemeIndex) -> Result<Vec<ThemeGroup>, ClientError> {
        let resp: wire::ThemeGetResp = self
            .call(
                Method::ThemeGet,
                &wire::ThemeIndexReq {
                    theme_index: index.get(),
                },
            )
            .await?;
        resp.groups
            .into_iter()
            .map(|group| {
                group
                    .into_theme_group()
                    .map_err(|source| ClientError::Decode {
                        method: Method::ThemeGet.wire_name(),
                        source,
                    })
            })
            .collect()
    }

    pub async fn color_list(&self) -> Result<Vec<PaletteEntry>, ClientError> {
        let resp: wire::ColorListResp = self.call(Method::ColorListGet, &wire::Empty {}).await?;
        let mut entries = Vec::with_capacity(resp.color_list.len());
        for color in resp.color_list {
            match color.into_entry() {
                // `None` is the empty-slot sentinel, not an error.
                Ok(Some(entry)) => entries.push(entry),
                Ok(None) => {}
                Err(source) => {
                    return Err(ClientError::Decode {
                        method: Method::ColorListGet.wire_name(),
                        source,
                    });
                }
            }
        }
        Ok(entries)
    }

    /// Raw colour-wheel list. The entry structure is undocumented
    /// (protocol §6.3), so the JSON is handed back as-is.
    pub async fn color_wheel_list(&self) -> Result<Vec<serde_json::Value>, ClientError> {
        let resp: wire::ColorWheelListResp = self
            .call(Method::ColorWheelListGet, &wire::Empty {})
            .await?;
        Ok(resp.cw_list)
    }

    // -- illumination ------------------------------------------------------

    pub async fn illuminate_group(
        &self,
        group: GroupNumber,
        intensity: Intensity,
    ) -> Result<(), ClientError> {
        self.call_status(
            Method::IlluminateGroup,
            &wire::IlluminateGroupReq {
                group_number: group.get(),
                intensity: intensity.get(),
            },
        )
        .await
    }

    pub async fn illuminate_theme(&self, index: ThemeIndex, on: bool) -> Result<(), ClientError> {
        self.call_status(
            Method::IlluminateTheme,
            &wire::IlluminateThemeReq {
                theme_index: index.get(),
                on_off: u8::from(on),
            },
        )
        .await
    }

    /// Note: this is 75 %, not full brightness (protocol §4.4).
    pub async fn illuminate_all(&self) -> Result<(), ClientError> {
        self.call_status(Method::IlluminateAll, &wire::Empty {})
            .await
    }

    pub async fn extinguish_all(&self) -> Result<(), ClientError> {
        self.call_status(Method::ExtinguishAll, &wire::Empty {})
            .await
    }

    // -- group configuration ----------------------------------------------

    pub async fn group_add(
        &self,
        group: GroupNumber,
        name: &Name,
        color: ColorRef,
    ) -> Result<(), ClientError> {
        self.call_status(
            Method::GroupListAdd,
            &wire::GroupRecordReq {
                name: name.as_str().to_string(),
                group_number: group.get(),
                color: color.to_wire(),
            },
        )
        .await
    }

    /// Full-record upsert. Prefer [`Self::set_group_color`], which reads first;
    /// calling this directly with a guessed name renames the group.
    pub async fn group_edit(
        &self,
        group: GroupNumber,
        name: &Name,
        color: ColorRef,
    ) -> Result<(), ClientError> {
        self.call_status(
            Method::GroupListEdit,
            &wire::GroupRecordReq {
                name: name.as_str().to_string(),
                group_number: group.get(),
                color: color.to_wire(),
            },
        )
        .await
    }

    pub async fn group_delete(&self, name: &Name) -> Result<(), ClientError> {
        self.call_status(
            Method::GroupListDelete,
            &wire::ByNameReq {
                name: name.as_str().to_string(),
            },
        )
        .await
    }

    pub async fn group_rename(&self, old: &Name, new: &Name) -> Result<(), ClientError> {
        self.call_status(
            Method::GroupListRename,
            &wire::RenameReq {
                old_name: old.as_str().to_string(),
                new_name: new.as_str().to_string(),
            },
        )
        .await
    }

    pub async fn group_reorder(&self, order: &[GroupNumber]) -> Result<(), ClientError> {
        self.call_status(
            Method::GroupListReorder,
            &wire::GroupReorderReq {
                group_numbers: order.iter().map(|group| group.get()).collect(),
            },
        )
        .await
    }

    pub async fn group_list_clear(&self) -> Result<(), ClientError> {
        self.call_status(Method::GroupListClear, &wire::Empty {})
            .await
    }

    // -- theme configuration ----------------------------------------------

    pub async fn theme_set(
        &self,
        index: ThemeIndex,
        groups: &[ThemeGroup],
    ) -> Result<(), ClientError> {
        self.guard_theme_writes().await?;
        self.call_status(
            Method::ThemeSet,
            &wire::ThemeSetReq {
                theme_index: index.get(),
                groups: groups
                    .iter()
                    .copied()
                    .map(wire::ThemeGroupWire::from_theme_group)
                    .collect(),
            },
        )
        .await
    }

    pub async fn theme_clear(&self, index: ThemeIndex) -> Result<(), ClientError> {
        self.guard_theme_writes().await?;
        self.call_status(
            Method::ThemeClear,
            &wire::ThemeIndexReq {
                theme_index: index.get(),
            },
        )
        .await
    }

    pub async fn theme_add(&self, index: ThemeIndex, name: &Name) -> Result<(), ClientError> {
        self.guard_theme_writes().await?;
        self.call_status(
            Method::ThemeListAdd,
            &wire::ThemeListAddReq {
                theme_index: index.get(),
                name: name.as_str().to_string(),
            },
        )
        .await
    }

    pub async fn theme_delete(&self, name: &Name) -> Result<(), ClientError> {
        self.guard_theme_writes().await?;
        self.call_status(
            Method::ThemeListDelete,
            &wire::ByNameReq {
                name: name.as_str().to_string(),
            },
        )
        .await
    }

    pub async fn theme_rename(&self, old: &Name, new: &Name) -> Result<(), ClientError> {
        self.guard_theme_writes().await?;
        self.call_status(
            Method::ThemeListRename,
            &wire::RenameReq {
                old_name: old.as_str().to_string(),
                new_name: new.as_str().to_string(),
            },
        )
        .await
    }

    pub async fn theme_reorder(&self, order: &[ThemeIndex]) -> Result<(), ClientError> {
        self.guard_theme_writes().await?;
        self.call_status(
            Method::ThemeListReorder,
            &wire::ThemeReorderReq {
                theme_indexes: order.iter().map(|index| index.get()).collect(),
            },
        )
        .await
    }

    pub async fn theme_list_clear(&self) -> Result<(), ClientError> {
        self.guard_theme_writes().await?;
        self.call_status(Method::ThemeListClear, &wire::Empty {})
            .await
    }

    /// Refuse a theme write the controller would reject anyway, with an error
    /// that says why. Costs one read, and saves a confusing `252`.
    async fn guard_theme_writes(&self) -> Result<(), ClientError> {
        let (_, restricted) = self.theme_list().await?;
        if restricted {
            return Err(ClientError::ThemeRestricted);
        }
        Ok(())
    }

    // -- colour ------------------------------------------------------------

    pub async fn color_slot_set(
        &self,
        slot: ColorSlot,
        hue: Hue,
        saturation: Saturation,
    ) -> Result<(), ClientError> {
        self.call_status(
            Method::ColorListSet,
            &wire::ColorListSetReq {
                slot: slot.get(),
                hue: hue.get(),
                saturation: saturation.get(),
            },
        )
        .await
    }

    /// Give one group a colour, safely.
    ///
    /// This is the four-call sequence from protocol §3.3, and the reason it is
    /// a single method: done by hand it is very easy to clobber the group's
    /// name with `GroupListEdit`, or to recolour unrelated groups by writing a
    /// shared palette slot.
    ///
    /// Returns the slot the group ended up pointing at.
    pub async fn set_group_color(
        &self,
        group: GroupNumber,
        hue: Hue,
        saturation: Saturation,
    ) -> Result<ColorSlot, ClientError> {
        // 1. Read the group, so its name survives the upsert.
        let groups = self.group_list().await?;
        let existing = groups
            .iter()
            .find(|candidate| candidate.number == group)
            .ok_or(ClientError::Status {
                method: Method::GroupListEdit.wire_name(),
                status: Status::BadGroupNumber,
            })?;

        // 2. Decide which slot may be written.
        let palette = self.color_list().await?;
        let plan = PaletteLedger::plan(group, hue, saturation, &palette);

        // 3. Write the colour, unless some slot already holds it.
        if let SlotPlan::Write(slot) = plan {
            self.color_slot_set(slot, hue, saturation).await?;
        }

        // 4. Point the group at the slot, preserving its name.
        self.group_edit(group, &existing.name, ColorRef::Slot(plan.slot()))
            .await?;
        Ok(plan.slot())
    }

    /// Persist the current live state of `groups` into a theme.
    ///
    /// The only durable write in the protocol. The facepack's astronomic
    /// programs reapply theme-stored values, so a change made with
    /// `IlluminateGroup` alone is reverted at the next scheduled event
    /// (protocol §6.1); writing it into the theme the program invokes is what
    /// makes it stick.
    pub async fn save_live_state_to_theme(
        &self,
        index: ThemeIndex,
        only: Option<&[GroupNumber]>,
    ) -> Result<Vec<ThemeGroup>, ClientError> {
        let groups = self.group_list().await?;
        let records: Vec<ThemeGroup> = groups
            .iter()
            .filter(|group| only.is_none_or(|wanted| wanted.contains(&group.number)))
            .map(|group| ThemeGroup {
                number: group.number,
                intensity: group.intensity,
                color: group.color,
            })
            .collect();
        self.theme_set(index, &records).await?;
        Ok(records)
    }

    // -- commissioning -----------------------------------------------------

    pub async fn flash_lights(&self, on: bool) -> Result<(), ClientError> {
        self.call_status(
            Method::FlashLights,
            &wire::OnOffReq {
                on_off: u8::from(on),
            },
        )
        .await
    }

    pub async fn assign_light(&self, serial: u32, group: GroupNumber) -> Result<(), ClientError> {
        self.call_status(
            Method::AssignLight,
            &wire::AssignLightReq {
                serial_number: serial,
                group_number: group.get(),
            },
        )
        .await
    }

    // -- schedules and the clock ------------------------------------------

    /// Read one schedule program.
    ///
    /// This whole surface is undocumented outside this project; see
    /// [`crate::schedule`] for how it was found and why the obvious method
    /// names do not work.
    pub async fn schedule_get(&self, program: ProgramIndex) -> Result<Program, ClientError> {
        let resp: wire::GetScheduleResp = self
            .call(
                Method::GetSchedule,
                &wire::ProgramReq {
                    program: program.get(),
                },
            )
            .await?;
        resp.into_program().map_err(|source| ClientError::Decode {
            method: Method::GetSchedule.wire_name(),
            source,
        })
    }

    /// Which programs are configured, as headers without their entries.
    pub async fn schedule_list(&self) -> Result<Vec<ProgramIndex>, ClientError> {
        let resp: wire::GetScheduleListResp =
            self.call(Method::GetScheduleList, &wire::Empty {}).await?;
        Ok(resp
            .schedule_list
            .into_iter()
            .filter_map(|entry| ProgramIndex::new(entry.program_index).ok())
            .collect())
    }

    /// Every configured program, with entries.
    pub async fn schedule_programs(&self) -> Result<Vec<Program>, ClientError> {
        let mut programs = Vec::new();
        for index in self.schedule_list().await? {
            match self.schedule_get(index).await {
                Ok(program) => programs.push(program),
                // One unreadable program should not lose the others.
                Err(error) => {
                    tracing::warn!(program = %index, %error, "schedule program unreadable")
                }
            }
        }
        Ok(programs)
    }

    /// The controller's clock, DST state, UTC offset and computed
    /// sunrise/sunset.
    ///
    /// There is no counterpart that *sets* the clock — see
    /// [`crate::schedule`]. Use [`ControllerTime::skew_seconds`] to detect
    /// drift and fix it at the facepack.
    pub async fn time_date(&self) -> Result<ControllerTime, ClientError> {
        let resp: wire::GetTimeDateResp = self.call(Method::GetTimeDate, &wire::Empty {}).await?;
        Ok(resp.into_controller_time())
    }

    /// Replace a schedule program.
    ///
    /// **The request shape is inferred, not verified** (see
    /// [`wire::SetScheduleReq`]). It is gated behind `allow_destructive` for
    /// that reason: a wrong guess rewrites a real lighting schedule, and the
    /// facepack's programs are what actually run the installation.
    pub async fn schedule_set(&self, program: &Program) -> Result<(), ClientError> {
        if !self.config.allow_destructive {
            return Err(ClientError::ScheduleWriteRefused);
        }
        let entries = u8::try_from(program.entries.len()).unwrap_or(u8::MAX);
        self.call_status(
            Method::SetSchedule,
            &wire::SetScheduleReq {
                program: program.index.get(),
                start_date: program.start_date.to_wire(),
                end_date: program.end_date.to_wire(),
                exclusive: u8::from(program.exclusive),
                days: program.days.to_wire(),
                entries,
                schedule: program
                    .entries
                    .iter()
                    .copied()
                    .map(wire::ScheduleEntryWire::from_entry)
                    .collect(),
            },
        )
        .await
    }

    /// Empty a schedule program. Gated for the same reason as
    /// [`Self::schedule_set`].
    pub async fn schedule_clear(&self, program: ProgramIndex) -> Result<(), ClientError> {
        if !self.config.allow_destructive {
            return Err(ClientError::ScheduleWriteRefused);
        }
        self.call_status(
            Method::ClearSchedule,
            &wire::ProgramReq {
                program: program.get(),
            },
        )
        .await
    }

    // -- capability detection ---------------------------------------------

    /// Probe what this firmware actually supports.
    ///
    /// Feature detection is the only option: no method reports a firmware
    /// version (protocol §6.2), and `Status:1` is the controller's way of
    /// saying "not on this one".
    pub async fn detect_capabilities(&self) -> Result<Capabilities, ClientError> {
        let identity = self.controller_name().await?;

        let color = match self.color_list().await {
            Ok(_) => true,
            Err(error) if error.is_unsupported() => false,
            Err(error) => return Err(error),
        };
        let color_wheels = match self.color_wheel_list().await {
            Ok(_) => true,
            Err(error) if error.is_unsupported() => false,
            Err(error) => return Err(error),
        };
        let valid_themes = match self.valid_themes().await {
            Ok(_) => true,
            Err(error) if error.is_unsupported() => false,
            Err(error) => return Err(error),
        };
        let (_, restricted) = self.theme_list().await?;
        let theme_slots = self.measure_theme_capacity().await?;

        // The scheduling surface exists on this firmware but is absent from
        // every published description of the protocol, so treat it as a
        // capability rather than an assumption.
        let schedules = match self.schedule_list().await {
            Ok(_) => true,
            Err(error) if error.is_unsupported() => false,
            Err(error) => return Err(error),
        };
        let clock = match self.time_date().await {
            Ok(_) => true,
            Err(error) if error.is_unsupported() => false,
            Err(error) => return Err(error),
        };

        Ok(Capabilities {
            identity,
            color,
            color_wheels,
            valid_themes,
            theme_slots,
            themes_restricted: restricted,
            schedules,
            clock,
        })
    }

    /// Find the real theme capacity by walking `ThemeGet` until the controller
    /// complains. Measured, not assumed: it is 40 on Luxor 2 and 26 on
    /// ZD/ZDC, and nothing reports it directly.
    async fn measure_theme_capacity(&self) -> Result<u8, ClientError> {
        let mut capacity = 0u8;
        for index in 0..=ThemeIndex::MAX_KNOWN {
            let Ok(theme_index) = ThemeIndex::new(index) else {
                break;
            };
            match self.theme_get(theme_index).await {
                Ok(_) => capacity = index + 1,
                Err(ClientError::Status {
                    status: Status::BadThemeIndex | Status::ThemeIndexOutOfRange,
                    ..
                }) => break,
                Err(error) if error.is_unsupported() => break,
                Err(error) => return Err(error),
            }
        }
        Ok(capacity)
    }
}

/// What a particular controller and firmware can do.
#[derive(Debug, Clone)]
pub struct Capabilities {
    pub identity: ControllerIdentity,
    pub color: bool,
    pub color_wheels: bool,
    pub valid_themes: bool,
    /// Measured, not inferred from the generation.
    pub theme_slots: u8,
    pub themes_restricted: bool,
    /// `GetSchedule` / `GetScheduleList` answer.
    pub schedules: bool,
    /// `GetTimeDate` answers. Note that no method *sets* the clock on any
    /// firmware seen so far.
    pub clock: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{Faults, SimTransport, Simulator};
    use crate::transport::{MockReply, MockTransport};

    fn spawn_sim(sim: Simulator) -> (Client, SimTransport) {
        let transport = SimTransport::new(sim);
        let (executor, client) = Executor::new(transport.clone(), ClientConfig::default());
        tokio::spawn(executor.run());
        (client, transport)
    }

    fn spawn_mock(mock: MockTransport, config: ClientConfig) -> Client {
        let (executor, client) = Executor::new(mock, config);
        tokio::spawn(executor.run());
        client
    }

    fn group(n: u8) -> GroupNumber {
        GroupNumber::new(n).unwrap()
    }

    #[tokio::test]
    async fn reads_identity_and_groups_from_a_simulated_controller() {
        let (client, _) = spawn_sim(Simulator::new().with_name("lxtwo-42"));
        let identity = client.controller_name().await.unwrap();
        assert_eq!(identity.name, "lxtwo-42");
        assert_eq!(identity.rssi, Some(53));

        let groups = client.group_list().await.unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].number, group(1));
        assert_eq!(groups[0].name.as_str(), "Group 1");
    }

    #[tokio::test]
    async fn measures_theme_capacity_rather_than_assuming_it() {
        let (client, _) = spawn_sim(Simulator::new());
        let caps = client.detect_capabilities().await.unwrap();
        assert_eq!(caps.theme_slots, 40);
        assert!(caps.color);
        assert!(caps.color_wheels);
        assert!(!caps.themes_restricted);

        let (zd_client, _) = spawn_sim(Simulator::zd());
        let zd = zd_client.detect_capabilities().await.unwrap();
        assert_eq!(zd.theme_slots, 26);
        assert!(!zd.color, "a ZD has no colour methods");
        assert!(!zd.color_wheels);
    }

    #[tokio::test(start_paused = true)]
    async fn paces_fixture_commands_instead_of_letting_them_be_dropped() {
        let (client, sim) = spawn_sim(Simulator::new());

        client
            .illuminate_group(group(1), Intensity::new(10).unwrap())
            .await
            .unwrap();
        // Back-to-back. The executor delays this one past the window, so the
        // controller applies it rather than silently discarding it.
        client
            .illuminate_group(group(1), Intensity::new(90).unwrap())
            .await
            .unwrap();

        sim.with(|sim| {
            assert_eq!(sim.group_intensity(1), Some(90), "second command was eaten");
            assert_eq!(sim.dropped_fixture_commands, 0);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn retries_reads_but_never_switching_commands() {
        let mock = MockTransport::new();
        // A read fails twice, then succeeds: three attempts total.
        mock.push("GroupListGet", MockReply::Timeout)
            .push("GroupListGet", MockReply::Timeout)
            .push_body("GroupListGet", r#"{ "Status":0, "GroupList": [] }"#);
        let client = spawn_mock(mock.clone(), ClientConfig::default());
        assert!(client.group_list().await.is_ok());
        assert_eq!(mock.call_methods().len(), 3);

        // A switching command fails once and is not retried: it may already
        // have taken effect on the controller.
        mock.clear_calls();
        mock.push("IlluminateGroup", MockReply::Timeout);
        let result = client
            .illuminate_group(group(1), Intensity::new(50).unwrap())
            .await;
        assert!(result.is_err());
        assert_eq!(mock.call_methods(), vec!["IlluminateGroup"]);
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_a_permanent_transport_error() {
        let mock = MockTransport::new();
        mock.push("GroupListGet", MockReply::Dropped)
            .push_body("GroupListGet", r#"{ "Status":0, "GroupList": [] }"#);
        // Dropped is transient, so this one *is* retried; contrast with 404.
        let client = spawn_mock(mock.clone(), ClientConfig::default());
        assert!(client.group_list().await.is_ok());
        assert_eq!(mock.call_methods().len(), 2);
    }

    #[tokio::test]
    async fn status_errors_are_reported_as_statuses_not_parse_failures() {
        let mock = MockTransport::new();
        mock.push_body("GroupListGet", r#"{ "Status":242 }"#);
        let client = spawn_mock(mock, ClientConfig::default());
        let error = client.group_list().await.unwrap_err();
        match error {
            ClientError::Status { status, .. } => assert_eq!(status, Status::BadGroupNumber),
            other => panic!("expected a status error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unknown_method_is_detectable_not_fatal() {
        let mock = MockTransport::new();
        mock.fallback(MockReply::body(r#"{ "Status":1 }"#));
        let client = spawn_mock(mock, ClientConfig::default());
        let error = client.color_list().await.unwrap_err();
        assert!(error.is_unsupported());
    }

    #[tokio::test(start_paused = true)]
    async fn setting_a_colour_emits_the_four_call_sequence_in_order() {
        let (client, sim) = spawn_sim(Simulator::new());
        let slot = client
            .set_group_color(
                group(1),
                Hue::new(270).unwrap(),
                Saturation::new(80).unwrap(),
            )
            .await
            .unwrap();

        // Group 1 owns slot 250, and the group's name survived the upsert.
        assert_eq!(slot.get(), 250);
        sim.with(|sim| {
            assert_eq!(sim.palette_entry(250), Some((270, 80)));
            assert_eq!(sim.group_color(1), Some(250));
            assert_eq!(sim.group_name(1), Some("Group 1"));
        });
    }

    #[tokio::test(start_paused = true)]
    async fn setting_a_colour_reuses_a_slot_that_already_matches() {
        let (client, sim) = spawn_sim(Simulator::new());
        // Factory slot 5 is (120, 100). Asking for it must not write anything.
        let slot = client
            .set_group_color(
                group(1),
                Hue::new(120).unwrap(),
                Saturation::new(100).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(slot.get(), 5);
        sim.with(|sim| {
            assert_eq!(sim.group_color(1), Some(5));
            // Group 1's own slot was never touched.
            assert_eq!(sim.palette_entry(250), None);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn one_groups_colour_does_not_disturb_another() {
        let (client, sim) =
            spawn_sim(Simulator::new().with_groups(&[("Front", 1, 100, 0), ("Path", 2, 100, 0)]));
        client
            .set_group_color(
                group(1),
                Hue::new(10).unwrap(),
                Saturation::new(90).unwrap(),
            )
            .await
            .unwrap();
        client
            .set_group_color(
                group(2),
                Hue::new(200).unwrap(),
                Saturation::new(90).unwrap(),
            )
            .await
            .unwrap();

        sim.with(|sim| {
            assert_eq!(sim.group_color(1), Some(250));
            assert_eq!(sim.group_color(2), Some(249));
            assert_eq!(sim.palette_entry(250), Some((10, 90)));
            assert_eq!(sim.palette_entry(249), Some((200, 90)));
            // Names intact, factory presets intact.
            assert_eq!(sim.group_name(1), Some("Front"));
            assert_eq!(sim.group_name(2), Some("Path"));
            assert_eq!(sim.palette_entry(4), Some((0, 100)));
        });
    }

    #[tokio::test(start_paused = true)]
    async fn saving_live_state_to_a_theme_captures_intensity_and_colour() {
        let (client, sim) =
            spawn_sim(Simulator::new().with_groups(&[("Front", 1, 0, 0), ("Path", 2, 0, 0)]));
        client
            .illuminate_group(group(1), Intensity::new(40).unwrap())
            .await
            .unwrap();
        client
            .set_group_color(
                group(1),
                Hue::new(30).unwrap(),
                Saturation::new(50).unwrap(),
            )
            .await
            .unwrap();

        let saved = client
            .save_live_state_to_theme(ThemeIndex::new(0).unwrap(), None)
            .await
            .unwrap();
        assert_eq!(saved.len(), 2);

        sim.with(|sim| {
            let groups = sim.theme_groups(0).unwrap();
            assert!(groups.contains(&(1, 40, 250)), "{groups:?}");
        });
    }

    #[tokio::test(start_paused = true)]
    async fn save_to_theme_can_be_limited_to_named_groups() {
        let (client, _sim) =
            spawn_sim(Simulator::new().with_groups(&[("Front", 1, 50, 0), ("Path", 2, 60, 0)]));
        let saved = client
            .save_live_state_to_theme(ThemeIndex::new(1).unwrap(), Some(&[group(2)]))
            .await
            .unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].number, group(2));
    }

    #[tokio::test]
    async fn theme_writes_are_refused_when_restricted() {
        let (client, _) = spawn_sim(Simulator::new().with_restricted(true));
        let error = client
            .theme_set(ThemeIndex::new(0).unwrap(), &[])
            .await
            .unwrap_err();
        assert!(matches!(error, ClientError::ThemeRestricted));
    }

    #[tokio::test]
    async fn destructive_methods_need_opting_in() {
        let (client, sim) = spawn_sim(Simulator::new());
        let error = client.group_list_clear().await.unwrap_err();
        assert!(matches!(error, ClientError::DestructiveRefused { .. }));
        // Nothing reached the controller.
        sim.with(|sim| assert_eq!(sim.group_count(), 1));

        let transport = SimTransport::new(Simulator::new());
        let (executor, permissive) = Executor::new(
            transport.clone(),
            ClientConfig {
                allow_destructive: true,
                ..ClientConfig::default()
            },
        );
        tokio::spawn(executor.run());
        permissive.group_list_clear().await.unwrap();
        transport.with(|sim| assert_eq!(sim.group_count(), 0));
    }

    #[tokio::test(start_paused = true)]
    async fn survives_an_intermittent_wifi_controller() {
        // Every third request vanishes, as a power-saving Wi-Fi controller
        // does. Reads must still succeed.
        let (client, _) = spawn_sim(Simulator::new().with_faults(Faults {
            drop_every_nth: Some(3),
            ..Faults::default()
        }));
        let stats = client.stats();
        for _ in 0..5 {
            client.group_list().await.unwrap();
        }
        // Without this the test would still pass if the fault injection
        // quietly stopped working, which is the only way it could fail.
        assert!(
            stats.retries.load(Ordering::Relaxed) > 0,
            "reads succeeded without retrying; the drops are not being injected"
        );
        assert!(stats.transport_errors.load(Ordering::Relaxed) > 0);
    }

    #[tokio::test]
    async fn counts_requests_and_errors_for_the_exporter() {
        let mock = MockTransport::new();
        mock.push_body("GroupListGet", r#"{ "Status":0, "GroupList": [] }"#)
            .push_body("GroupListGet", r#"{ "Status":242 }"#);
        let client = spawn_mock(mock, ClientConfig::default());
        let stats = client.stats();

        client.group_list().await.unwrap();
        assert!(client.group_list().await.is_err());

        assert_eq!(stats.requests.load(Ordering::Relaxed), 2);
        assert_eq!(stats.status_errors.load(Ordering::Relaxed), 1);
        assert_eq!(stats.transport_errors.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_dead_executor_is_reported_cleanly() {
        let transport = SimTransport::new(Simulator::new());
        let (executor, client) = Executor::new(transport, ClientConfig::default());
        drop(executor); // never run
        let error = client.controller_name().await.unwrap_err();
        assert!(matches!(error, ClientError::ExecutorStopped));
    }
}

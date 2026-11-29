//! Prometheus exposition (design §6).
//!
//! Rendered by hand into the text format — the same judgement as the rest of
//! the dependency list: a handful of gauges and counters is less code than the
//! glue for a metrics framework, and the output is snapshot-testable.
//!
//! Every metric is `luxor_`-prefixed. `luxor_up` is the one to alert on: it is
//! zero while the controller is unreachable, which for a Wi-Fi device in
//! power-save means "several consecutive polls failed", not "one request was
//! dropped".

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::client::Stats;
use crate::schedule::ControllerTime;
use crate::state::Snapshot;

/// Render the exposition body for one snapshot.
pub fn render(snapshot: &Snapshot, stats: &Stats) -> String {
    let mut out = String::with_capacity(4096);

    metric(
        &mut out,
        "luxor_up",
        "gauge",
        "1 when the controller answered the most recent poll cycle.",
        &[("", u8::from(snapshot.online).to_string())],
    );

    metric(
        &mut out,
        "luxor_polls_total",
        "counter",
        "Poll cycles attempted.",
        &[("", snapshot.polls.to_string())],
    );
    metric(
        &mut out,
        "luxor_poll_failures_total",
        "counter",
        "Poll cycles that failed.",
        &[("", snapshot.poll_failures.to_string())],
    );
    metric(
        &mut out,
        "luxor_consecutive_poll_failures",
        "gauge",
        "Consecutive failed poll cycles; resets to zero on success.",
        &[("", snapshot.consecutive_failures.to_string())],
    );

    metric(
        &mut out,
        "luxor_requests_total",
        "counter",
        "Requests sent to the controller, including retries.",
        &[("", stats.requests.load(Ordering::Relaxed).to_string())],
    );
    metric(
        &mut out,
        "luxor_transport_errors_total",
        "counter",
        "Requests that failed below the protocol layer (timeout, refused, dropped).",
        &[(
            "",
            stats.transport_errors.load(Ordering::Relaxed).to_string(),
        )],
    );
    metric(
        &mut out,
        "luxor_status_errors_total",
        "counter",
        "Requests the controller answered with a non-zero Status.",
        &[("", stats.status_errors.load(Ordering::Relaxed).to_string())],
    );
    metric(
        &mut out,
        "luxor_retries_total",
        "counter",
        "Retried requests. Only read methods are ever retried.",
        &[("", stats.retries.load(Ordering::Relaxed).to_string())],
    );
    metric(
        &mut out,
        "luxor_request_latency_ms_mean",
        "gauge",
        "Mean controller response time in milliseconds.",
        &[("", format!("{:.1}", stats.mean_latency_ms()))],
    );
    metric(
        &mut out,
        "luxor_pacing_delay_ms_total",
        "counter",
        "Milliseconds spent waiting out the controller's 1s fixture-command window.",
        &[("", stats.paced_delay_ms.load(Ordering::Relaxed).to_string())],
    );

    // Per-group state. Labelled by number *and* name: the number is the stable
    // identity, the name is what a dashboard should show.
    let group_samples: Vec<(String, String)> = snapshot
        .groups
        .iter()
        .map(|group| {
            (
                format!(
                    "{{group=\"{}\",name=\"{}\"}}",
                    group.number.get(),
                    escape_label(group.name.as_str())
                ),
                group.intensity.get().to_string(),
            )
        })
        .collect();
    labelled_metric(
        &mut out,
        "luxor_group_intensity_percent",
        "gauge",
        "Group intensity, 0-100.",
        &group_samples,
    );

    let on_samples: Vec<(String, String)> = snapshot
        .groups
        .iter()
        .map(|group| {
            (
                format!(
                    "{{group=\"{}\",name=\"{}\"}}",
                    group.number.get(),
                    escape_label(group.name.as_str())
                ),
                u8::from(group.is_on()).to_string(),
            )
        })
        .collect();
    labelled_metric(
        &mut out,
        "luxor_group_on",
        "gauge",
        "1 when a group's intensity is above zero.",
        &on_samples,
    );

    metric(
        &mut out,
        "luxor_groups",
        "gauge",
        "Groups configured on the controller.",
        &[("", snapshot.groups.len().to_string())],
    );
    metric(
        &mut out,
        "luxor_themes",
        "gauge",
        "Themes configured on the controller.",
        &[("", snapshot.themes.len().to_string())],
    );
    metric(
        &mut out,
        "luxor_palette_entries",
        "gauge",
        "Populated colour-palette slots.",
        &[("", snapshot.palette.len().to_string())],
    );
    metric(
        &mut out,
        "luxor_themes_restricted",
        "gauge",
        "1 when theme editing is locked in the controller's setup menu.",
        &[("", u8::from(snapshot.themes_restricted).to_string())],
    );

    metric(
        &mut out,
        "luxor_schedule_programs",
        "gauge",
        "Schedule programs with at least one entry.",
        &[("", snapshot.programs.len().to_string())],
    );
    metric(
        &mut out,
        "luxor_schedule_entries",
        "gauge",
        "Scheduled actions across every program.",
        &[("", snapshot.schedule_entry_count().to_string())],
    );

    let program_samples: Vec<(String, String)> = snapshot
        .programs
        .iter()
        .map(|program| {
            (
                format!("{{program=\"{}\"}}", program.index.get()),
                program.entries.len().to_string(),
            )
        })
        .collect();
    if !program_samples.is_empty() {
        labelled_metric(
            &mut out,
            "luxor_schedule_program_entries",
            "gauge",
            "Entries in each configured schedule program.",
            &program_samples,
        );
    }

    if let Some(time) = &snapshot.time {
        // The headline clock metric. Nothing in the protocol can set the
        // controller's clock, so drift has to be fixed by hand at the
        // facepack — which means it needs to be visible.
        if let Some(skew) = snapshot.clock_skew_seconds {
            metric(
                &mut out,
                "luxor_clock_skew_seconds",
                "gauge",
                "Controller clock minus this host's clock. The API cannot set the controller's clock; drift is corrected at the facepack.",
                &[("", skew.to_string())],
            );
        }
        metric(
            &mut out,
            "luxor_clock_dst",
            "gauge",
            "1 when the controller reports daylight saving time in effect.",
            &[("", u8::from(time.dst).to_string())],
        );
        metric(
            &mut out,
            "luxor_clock_auto_dst",
            "gauge",
            "1 when the controller manages daylight saving itself.",
            &[("", u8::from(time.auto_dst).to_string())],
        );
        metric(
            &mut out,
            "luxor_clock_utc_offset_hours",
            "gauge",
            "Controller UTC offset in hours, east of UTC.",
            &[("", format!("{:.3}", time.utc_offset_hours))],
        );
        if let Some(minutes) = time
            .sunrise
            .as_deref()
            .and_then(ControllerTime::minutes_past_midnight)
        {
            metric(
                &mut out,
                "luxor_sunrise_minutes",
                "gauge",
                "Sunrise as computed by the controller, minutes past local midnight.",
                &[("", minutes.to_string())],
            );
        }
        if let Some(minutes) = time
            .sunset
            .as_deref()
            .and_then(ControllerTime::minutes_past_midnight)
        {
            metric(
                &mut out,
                "luxor_sunset_minutes",
                "gauge",
                "Sunset as computed by the controller, minutes past local midnight.",
                &[("", minutes.to_string())],
            );
        }
    }

    if let Some(caps) = &snapshot.capabilities {
        metric(
            &mut out,
            "luxor_theme_slots",
            "gauge",
            "Theme slots, measured by probing rather than assumed.",
            &[("", caps.theme_slots.to_string())],
        );
        if let Some(rssi) = caps.identity.rssi {
            metric(
                &mut out,
                "luxor_rssi",
                "gauge",
                "Controller Wi-Fi signal strength as reported by the controller.",
                &[("", rssi.to_string())],
            );
        }
        // An info-style metric: the interesting part is the labels, and the
        // generation is the only capability signal the protocol offers.
        labelled_metric(
            &mut out,
            "luxor_controller_info",
            "gauge",
            "Controller identity. Firmware version is deliberately absent: the API does not report it.",
            &[(
                format!(
                    "{{controller=\"{}\",generation=\"{}\",color=\"{}\"}}",
                    escape_label(&caps.identity.name),
                    caps.identity.generation.as_str(),
                    caps.color
                ),
                "1".to_string(),
            )],
        );
    }

    out
}

fn metric(out: &mut String, name: &str, kind: &str, help: &str, samples: &[(&str, String)]) {
    out.push_str(&format!("# HELP {name} {help}\n"));
    out.push_str(&format!("# TYPE {name} {kind}\n"));
    for (labels, value) in samples {
        out.push_str(&format!("{name}{labels} {value}\n"));
    }
}

fn labelled_metric(
    out: &mut String,
    name: &str,
    kind: &str,
    help: &str,
    samples: &[(String, String)],
) {
    out.push_str(&format!("# HELP {name} {help}\n"));
    out.push_str(&format!("# TYPE {name} {kind}\n"));
    for (labels, value) in samples {
        out.push_str(&format!("{name}{labels} {value}\n"));
    }
}

/// Escape a label value per the exposition format. Group names are
/// user-supplied, so a stray quote or backslash would otherwise produce a
/// corrupt scrape.
fn escape_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

/// Serve `/metrics` until shutdown.
pub async fn serve(
    listen: std::net::SocketAddr,
    snapshots: tokio::sync::watch::Receiver<Snapshot>,
    stats: Arc<Stats>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    use axum::Router;
    use axum::extract::State;
    use axum::http::header::CONTENT_TYPE;
    use axum::response::IntoResponse;
    use axum::routing::get;

    #[derive(Clone)]
    struct AppState {
        snapshots: tokio::sync::watch::Receiver<Snapshot>,
        stats: Arc<Stats>,
    }

    async fn metrics_handler(State(state): State<AppState>) -> impl IntoResponse {
        let snapshot = state.snapshots.borrow().clone();
        (
            [(CONTENT_TYPE, "text/plain; version=0.0.4")],
            render(&snapshot, &state.stats),
        )
    }

    let app = Router::new()
        .route("/metrics", get(metrics_handler))
        .route("/", get(|| async { "luxord: see /metrics" }))
        .with_state(AppState { snapshots, stats });

    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(%listen, "metrics listener up");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown.wait_for(|stop| *stop).await;
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Capabilities;
    use crate::types::{
        ColorRef, ControllerIdentity, Generation, Group, GroupNumber, Intensity, Name, ThemeIndex,
        ThemeListEntry,
    };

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
                    number: GroupNumber::new(1).unwrap(),
                    name: Name::new("Front Path").unwrap(),
                    intensity: Intensity::new(50).unwrap(),
                    color: ColorRef::None,
                },
                Group {
                    number: GroupNumber::new(2).unwrap(),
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
            online: true,
            polls: 12,
            poll_failures: 1,
            ..Snapshot::default()
        }
    }

    #[test]
    fn renders_the_expected_series() {
        let stats = Stats::default();
        stats.requests.fetch_add(40, Ordering::Relaxed);
        stats.status_errors.fetch_add(2, Ordering::Relaxed);
        let body = render(&snapshot(), &stats);

        assert!(body.contains("luxor_up 1\n"));
        assert!(body.contains("luxor_polls_total 12\n"));
        assert!(body.contains("luxor_poll_failures_total 1\n"));
        assert!(body.contains("luxor_requests_total 40\n"));
        assert!(body.contains("luxor_status_errors_total 2\n"));
        assert!(body.contains("luxor_groups 2\n"));
        assert!(body.contains("luxor_themes 1\n"));
        assert!(body.contains("luxor_theme_slots 40\n"));
        assert!(body.contains("luxor_rssi 53\n"));
        assert!(
            body.contains("luxor_group_intensity_percent{group=\"1\",name=\"Front Path\"} 50\n")
        );
        assert!(body.contains("luxor_group_on{group=\"2\",name=\"Uplights\"} 0\n"));
        assert!(body.contains(
            "luxor_controller_info{controller=\"lxtwo-1\",generation=\"lxtwo\",color=\"true\"} 1\n"
        ));
    }

    #[test]
    fn every_metric_has_help_and_type() {
        let body = render(&snapshot(), &Stats::default());
        let names: Vec<&str> = body
            .lines()
            .filter(|line| !line.starts_with('#') && !line.is_empty())
            .filter_map(|line| line.split(['{', ' ']).next())
            .collect();
        for name in names {
            assert!(
                body.contains(&format!("# HELP {name} ")),
                "{name} lacks HELP"
            );
            assert!(
                body.contains(&format!("# TYPE {name} ")),
                "{name} lacks TYPE"
            );
        }
    }

    #[test]
    fn down_renders_zero_and_keeps_the_last_known_groups() {
        let mut snapshot = snapshot();
        snapshot.online = false;
        snapshot.consecutive_failures = 4;
        let body = render(&snapshot, &Stats::default());
        assert!(body.contains("luxor_up 0\n"));
        assert!(body.contains("luxor_consecutive_poll_failures 4\n"));
        // Stale group values still render: a dashboard going blank is worse.
        assert!(body.contains("luxor_group_intensity_percent{group=\"1\""));
    }

    #[test]
    fn an_empty_snapshot_renders_without_capability_series() {
        let body = render(&Snapshot::default(), &Stats::default());
        assert!(body.contains("luxor_up 0\n"));
        assert!(body.contains("luxor_groups 0\n"));
        assert!(!body.contains("luxor_theme_slots"));
        assert!(!body.contains("luxor_controller_info"));
    }

    #[test]
    fn escapes_label_values() {
        // A group named with a quote would otherwise break the scrape.
        assert_eq!(escape_label(r#"Back "Yard""#), r#"Back \"Yard\""#);
        assert_eq!(escape_label(r"a\b"), r"a\\b");
        assert_eq!(escape_label("a\nb"), "a\\nb");
    }

    #[test]
    fn mean_latency_is_zero_before_any_request() {
        let stats = Stats::default();
        assert_eq!(stats.mean_latency_ms(), 0.0);
        let body = render(&Snapshot::default(), &stats);
        assert!(body.contains("luxor_request_latency_ms_mean 0.0\n"));
    }
}

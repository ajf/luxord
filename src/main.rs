//! luxord — the daemon. Wiring, supervision, shutdown.
//!
//! `anyhow` appears only here; every library module uses typed errors.

use std::sync::Arc;

use anyhow::{Context, Result};
use luxord::bridge::{Bridge, Dispatcher};
use luxord::client::Executor;
use luxord::config::Config;
use luxord::metrics;
use luxord::state::Poller;
use luxord::transport::TcpTransport;
use luxord::types::Generation;

const DEFAULT_CONFIG: &str = "/etc/luxord/config.toml";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("LUXORD_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config_path = std::env::var("LUXORD_CONFIG").unwrap_or_else(|_| DEFAULT_CONFIG.to_string());
    let config = Config::load(&config_path)
        .with_context(|| format!("loading configuration from {config_path}"))?;

    let target = config.controller_target();
    tracing::info!(controller = %target, "starting");

    let transport = TcpTransport::new(target.clone(), config.request_timeout())
        .context("building the controller HTTP client")?;
    let (executor, client) = Executor::new(transport, config.client_config());
    tokio::spawn(executor.run());

    let (poller, snapshots) = Poller::new(client.clone(), config.poll_config());
    let refresh = poller.refresh_handle();
    let snapshot_tx = poller.sender();

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut tasks = Vec::new();

    // The exporter comes up first. It renders fine from an empty snapshot, and
    // the first poll takes a few seconds against a real controller (the
    // capability probe walks every theme slot) — no reason to make a scrape
    // wait for that.
    if let Some(section) = config.metrics.clone().or_default_listen() {
        let stats: Arc<_> = client.stats();
        let snapshots = snapshots.clone();
        let shutdown = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(error) = metrics::serve(section.listen, snapshots, stats, shutdown).await {
                tracing::error!(%error, "metrics listener failed");
            }
        }));
    }

    // Then one synchronous cycle before any MQTT publishing, so Home
    // Assistant's first sight of the entities is real data rather than a blank
    // device. A controller that is asleep or absent must not stop the daemon:
    // it will be polled again shortly.
    poller.poll_all().await;

    let identity = snapshots
        .borrow()
        .capabilities
        .as_ref()
        .map(|caps| (caps.identity.name.clone(), caps.identity.generation));
    match &identity {
        Some((name, generation)) => {
            tracing::info!(controller = %name, generation = %generation.as_str(), "controller identified")
        }
        None => tracing::warn!(
            controller = %target,
            "controller did not answer the first poll; continuing and will retry"
        ),
    }

    if let Some(section) = config.mqtt.clone() {
        let password = section
            .resolve_password()
            .context("resolving the MQTT password")?;
        let (controller_name, generation) = identity
            .clone()
            .unwrap_or_else(|| (target.clone(), Generation::Unknown));
        let device = section.device_info(&controller_name, generation);
        if section.color_groups().is_empty() {
            // Worth saying out loud: the protocol cannot report which fixtures
            // have colour boards, so an empty list means no colour pickers.
            tracing::info!("no mqtt.color_groups configured; every group will be brightness-only");
        }
        let dispatcher = Dispatcher::new(
            client.clone(),
            snapshots.clone(),
            snapshot_tx.clone(),
            refresh.clone(),
        );
        let (bridge, eventloop) =
            Bridge::new(&section, password, dispatcher, snapshots.clone(), device);
        let shutdown = shutdown_rx.clone();
        tracing::info!(broker = %format!("{}:{}", section.host, section.port), "mqtt bridge enabled");
        tasks.push(tokio::spawn(async move {
            bridge.run(eventloop, shutdown).await
        }));
    } else {
        tracing::info!("no [mqtt] section; running as a Prometheus exporter only");
    }

    let poll_shutdown = shutdown_rx.clone();
    tasks.push(tokio::spawn(async move {
        poller.run(poll_shutdown).await;
    }));

    wait_for_signal().await;
    tracing::info!("shutting down");
    let _ = shutdown_tx.send(true);

    // Bounded: a broker that has stopped answering must not keep the process
    // alive past a stop request.
    let drain = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        for task in tasks {
            let _ = task.await;
        }
    });
    if drain.await.is_err() {
        tracing::warn!("some tasks did not stop within 5s; exiting anyway");
    }
    Ok(())
}

/// Metrics are on unless the operator removes the section *and* sets it to
/// nothing — the exporter is the one surface worth having by default.
trait MetricsDefault {
    fn or_default_listen(self) -> Option<luxord::config::MetricsSection>;
}

impl MetricsDefault for Option<luxord::config::MetricsSection> {
    fn or_default_listen(self) -> Option<luxord::config::MetricsSection> {
        Some(self.unwrap_or_default())
    }
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(error) => {
                tracing::error!(%error, "cannot listen for SIGTERM; waiting on ctrl-c only");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = term.recv() => tracing::info!("SIGTERM"),
            _ = tokio::signal::ctrl_c() => tracing::info!("SIGINT"),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

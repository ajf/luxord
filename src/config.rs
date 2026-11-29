//! Daemon configuration (design §8): TOML at `/etc/luxord/config.toml`.
//!
//! The controller's address has no default on purpose. It is site data, and
//! baking an address into the binary is how a tool ends up talking to the wrong
//! device on somebody else's network.
//!
//! An absent optional table disables that feature outright, rather than
//! enabling it with guessed settings: no `[mqtt]` means no broker connection,
//! no `[metrics]` means no listener.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

use crate::client::ClientConfig;
use crate::mqtt::{ColorGroups, DeviceInfo, Topics};
use crate::state::PollConfig;
use crate::types::{Generation, GroupNumber};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("parsing {path}: {source}")]
    Parse {
        path: String,
        #[source]
        source: toml::de::Error,
    },
    #[error("controller.address must not be empty")]
    EmptyAddress,
    #[error("poll intervals must be non-zero")]
    ZeroInterval,
    #[error("controller.timeout_seconds must be non-zero")]
    ZeroTimeout,
    #[error("controller.attempts must be at least 1")]
    ZeroAttempts,
    #[error("mqtt.host must not be empty")]
    EmptyMqttHost,
    #[error("mqtt.color_groups contains an invalid group number: {0}")]
    BadColorGroup(u16),
    #[error("mqtt.password_file {path}: {source}")]
    PasswordFile {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub controller: ControllerConfig,
    #[serde(default)]
    pub poll: PollSection,
    /// Absent → the MQTT bridge does not run. The daemon is then a
    /// Prometheus exporter and nothing else, which is a legitimate way to
    /// use it.
    pub mqtt: Option<MqttSection>,
    #[serde(default)]
    pub metrics: Option<MetricsSection>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerConfig {
    /// `host:port`, or `host` for the default port 80. No default.
    pub address: String,
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u64,
    #[serde(default = "default_attempts")]
    pub attempts: u32,
    /// Permits `GroupListClear` and `ThemeListClear`, which wipe the
    /// installation's programming. Off unless deliberately enabled.
    #[serde(default)]
    pub allow_destructive: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PollSection {
    #[serde(default = "default_fast_seconds")]
    pub fast_seconds: u64,
    #[serde(default = "default_slow_seconds")]
    pub slow_seconds: u64,
    #[serde(default = "default_failures_before_offline")]
    pub failures_before_offline: u32,
}

impl Default for PollSection {
    fn default() -> Self {
        Self {
            fast_seconds: default_fast_seconds(),
            slow_seconds: default_slow_seconds(),
            failures_before_offline: default_failures_before_offline(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MqttSection {
    pub host: String,
    #[serde(default = "default_mqtt_port")]
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    /// Read the password from a file instead of inlining it, so the config can
    /// be world-readable while the credential is not.
    pub password_file: Option<String>,
    #[serde(default = "default_client_id")]
    pub client_id: String,
    #[serde(default = "default_prefix")]
    pub prefix: String,
    #[serde(default = "default_discovery_prefix")]
    pub discovery_prefix: String,
    #[serde(default = "default_node_id")]
    pub node_id: String,
    #[serde(default = "default_device_name")]
    pub device_name: String,
    /// Groups whose fixtures have colour boards.
    ///
    /// Required because the protocol cannot report it (protocol §3.3): the
    /// controller will happily accept a colour for a monochrome group and
    /// nothing will happen. Listing them here is what decides whether Home
    /// Assistant shows a colour picker.
    #[serde(default)]
    pub color_groups: Vec<u16>,
    #[serde(default = "default_keep_alive_seconds")]
    pub keep_alive_seconds: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsSection {
    #[serde(default = "default_metrics_listen")]
    pub listen: SocketAddr,
}

impl Default for MetricsSection {
    fn default() -> Self {
        Self {
            listen: default_metrics_listen(),
        }
    }
}

fn default_timeout_seconds() -> u64 {
    3
}
fn default_attempts() -> u32 {
    3
}
fn default_fast_seconds() -> u64 {
    30
}
fn default_slow_seconds() -> u64 {
    600
}
fn default_failures_before_offline() -> u32 {
    3
}
fn default_mqtt_port() -> u16 {
    1883
}
fn default_client_id() -> String {
    "luxord".to_string()
}
fn default_prefix() -> String {
    "luxor".to_string()
}
fn default_discovery_prefix() -> String {
    "homeassistant".to_string()
}
fn default_node_id() -> String {
    "luxor".to_string()
}
fn default_device_name() -> String {
    "Luxor Landscape Lighting".to_string()
}
fn default_keep_alive_seconds() -> u64 {
    30
}
fn default_metrics_listen() -> SocketAddr {
    // Container-friendly: the quadlet gives the pod its own address, and
    // Prometheus scrapes it from the pod network.
    "0.0.0.0:9128"
        .parse()
        .expect("literal is a valid socket addr")
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            source,
        })?;
        let config: Self = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.display().to_string(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    pub fn from_str_validated(text: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: "<inline>".to_string(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.controller.address.trim().is_empty() {
            return Err(ConfigError::EmptyAddress);
        }
        if self.controller.timeout_seconds == 0 {
            return Err(ConfigError::ZeroTimeout);
        }
        if self.controller.attempts == 0 {
            return Err(ConfigError::ZeroAttempts);
        }
        if self.poll.fast_seconds == 0 || self.poll.slow_seconds == 0 {
            return Err(ConfigError::ZeroInterval);
        }
        if let Some(mqtt) = &self.mqtt {
            if mqtt.host.trim().is_empty() {
                return Err(ConfigError::EmptyMqttHost);
            }
            for group in &mqtt.color_groups {
                let valid = u8::try_from(*group)
                    .ok()
                    .and_then(|group| GroupNumber::new(group).ok())
                    .is_some();
                if !valid {
                    return Err(ConfigError::BadColorGroup(*group));
                }
            }
        }
        Ok(())
    }

    /// `host:port`, defaulting the port the way the protocol does.
    pub fn controller_target(&self) -> String {
        let address = self.controller.address.trim();
        if address.contains(':') {
            address.to_string()
        } else {
            format!("{address}:80")
        }
    }

    pub fn client_config(&self) -> ClientConfig {
        ClientConfig {
            attempts: self.controller.attempts,
            fixture_spacing: crate::client::FIXTURE_COMMAND_SPACING,
            allow_destructive: self.controller.allow_destructive,
        }
    }

    pub fn request_timeout(&self) -> Duration {
        Duration::from_secs(self.controller.timeout_seconds)
    }

    pub fn poll_config(&self) -> PollConfig {
        PollConfig {
            fast: Duration::from_secs(self.poll.fast_seconds),
            slow: Duration::from_secs(self.poll.slow_seconds),
            failures_before_offline: self.poll.failures_before_offline,
        }
    }
}

impl MqttSection {
    pub fn topics(&self) -> Topics {
        Topics::new(&self.prefix, &self.discovery_prefix, &self.node_id)
    }

    pub fn device_info(&self, controller_name: &str, generation: Generation) -> DeviceInfo {
        DeviceInfo {
            node_id: self.node_id.clone(),
            display_name: self.device_name.clone(),
            controller_name: controller_name.to_string(),
            generation,
        }
    }

    pub fn color_groups(&self) -> ColorGroups {
        let numbers: BTreeSet<u8> = self
            .color_groups
            .iter()
            .filter_map(|group| u8::try_from(*group).ok())
            .collect();
        ColorGroups::from_numbers(numbers.into_iter().filter_map(|n| GroupNumber::new(n).ok()))
    }

    /// The password, from `password` or `password_file`. The file form wins, so
    /// a deployment can leave the inline field out entirely.
    pub fn resolve_password(&self) -> Result<Option<String>, ConfigError> {
        if let Some(path) = &self.password_file {
            let text =
                std::fs::read_to_string(path).map_err(|source| ConfigError::PasswordFile {
                    path: path.clone(),
                    source,
                })?;
            return Ok(Some(text.trim().to_string()));
        }
        Ok(self.password.clone())
    }

    pub fn keep_alive(&self) -> Duration {
        Duration::from_secs(self.keep_alive_seconds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
        [controller]
        address = "203.0.113.10"
    "#;

    #[test]
    fn a_minimal_config_gets_sensible_defaults() {
        let config = Config::from_str_validated(MINIMAL).unwrap();
        assert_eq!(config.controller_target(), "203.0.113.10:80");
        assert_eq!(config.request_timeout(), Duration::from_secs(3));
        assert_eq!(config.poll_config().fast, Duration::from_secs(30));
        assert_eq!(config.poll_config().slow, Duration::from_secs(600));
        assert!(!config.client_config().allow_destructive);
        // No [mqtt] table: the bridge simply does not run.
        assert!(config.mqtt.is_none());
    }

    #[test]
    fn an_explicit_port_is_respected() {
        let config = Config::from_str_validated(
            r#"
            [controller]
            address = "203.0.113.10:8080"
        "#,
        )
        .unwrap();
        assert_eq!(config.controller_target(), "203.0.113.10:8080");
    }

    #[test]
    fn there_is_no_default_controller_address() {
        // A missing address must be an error, never a built-in guess.
        let error = Config::from_str_validated("[poll]\nfast_seconds = 10\n").unwrap_err();
        assert!(matches!(error, ConfigError::Parse { .. }));

        let error = Config::from_str_validated(
            r#"
            [controller]
            address = "  "
        "#,
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::EmptyAddress));
    }

    #[test]
    fn rejects_zero_intervals_timeouts_and_attempts() {
        for (table, expect_zero_interval) in [
            ("[poll]\nfast_seconds = 0", true),
            ("[poll]\nslow_seconds = 0", true),
        ] {
            let text = format!("{MINIMAL}\n{table}");
            let error = Config::from_str_validated(&text).unwrap_err();
            assert_eq!(
                matches!(error, ConfigError::ZeroInterval),
                expect_zero_interval,
                "{table}"
            );
        }

        let error = Config::from_str_validated(
            r#"
            [controller]
            address = "x"
            timeout_seconds = 0
        "#,
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::ZeroTimeout));

        let error = Config::from_str_validated(
            r#"
            [controller]
            address = "x"
            attempts = 0
        "#,
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::ZeroAttempts));
    }

    #[test]
    fn rejects_unknown_fields_rather_than_ignoring_them() {
        // A typo in a config file should fail loudly, not silently disable a
        // feature the operator thought they had configured.
        let error = Config::from_str_validated(
            r#"
            [controller]
            address = "x"
            timout_seconds = 5
        "#,
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::Parse { .. }));
    }

    #[test]
    fn validates_colour_group_numbers() {
        let error = Config::from_str_validated(
            r#"
            [controller]
            address = "x"

            [mqtt]
            host = "broker"
            color_groups = [1, 999]
        "#,
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::BadColorGroup(999)));

        let error = Config::from_str_validated(
            r#"
            [controller]
            address = "x"

            [mqtt]
            host = "broker"
            color_groups = [0]
        "#,
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::BadColorGroup(0)));
    }

    #[test]
    fn mqtt_defaults_and_derived_values() {
        let config = Config::from_str_validated(
            r#"
            [controller]
            address = "203.0.113.10"

            [mqtt]
            host = "broker.example"
            color_groups = [1, 3]
        "#,
        )
        .unwrap();
        let mqtt = config.mqtt.as_ref().unwrap();
        assert_eq!(mqtt.port, 1883);
        assert_eq!(mqtt.prefix, "luxor");
        assert_eq!(mqtt.discovery_prefix, "homeassistant");
        assert_eq!(mqtt.topics().availability(), "luxor/luxor/availability");

        let colors = mqtt.color_groups();
        assert!(colors.contains(GroupNumber::new(1).unwrap()));
        assert!(colors.contains(GroupNumber::new(3).unwrap()));
        assert!(!colors.contains(GroupNumber::new(2).unwrap()));
    }

    #[test]
    fn no_colour_groups_means_brightness_only() {
        let config = Config::from_str_validated(
            r#"
            [controller]
            address = "x"

            [mqtt]
            host = "broker"
        "#,
        )
        .unwrap();
        assert!(config.mqtt.as_ref().unwrap().color_groups().is_empty());
    }

    #[test]
    fn a_password_file_beats_an_inline_password() {
        let dir = std::env::temp_dir().join(format!("luxord-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mqtt.pass");
        std::fs::write(&path, "from-the-file\n").unwrap();

        let config = Config::from_str_validated(&format!(
            r#"
            [controller]
            address = "x"

            [mqtt]
            host = "broker"
            password = "inline"
            password_file = "{}"
        "#,
            path.display()
        ))
        .unwrap();

        let password = config.mqtt.as_ref().unwrap().resolve_password().unwrap();
        // Trailing newline stripped: a file written with `echo` is the normal
        // case and must not produce a password with a newline in it.
        assert_eq!(password.as_deref(), Some("from-the-file"));

        std::fs::remove_file(&path).ok();
        std::fs::remove_dir(&dir).ok();
    }

    #[test]
    fn a_missing_password_file_is_an_error_not_an_empty_password() {
        let config = Config::from_str_validated(
            r#"
            [controller]
            address = "x"

            [mqtt]
            host = "broker"
            password_file = "/nonexistent/luxord/mqtt.pass"
        "#,
        )
        .unwrap();
        let error = config
            .mqtt
            .as_ref()
            .unwrap()
            .resolve_password()
            .unwrap_err();
        assert!(matches!(error, ConfigError::PasswordFile { .. }));
    }

    #[test]
    fn destructive_operations_are_opt_in() {
        let config = Config::from_str_validated(
            r#"
            [controller]
            address = "x"
            allow_destructive = true
        "#,
        )
        .unwrap();
        assert!(config.client_config().allow_destructive);
    }
}

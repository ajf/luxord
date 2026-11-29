//! Map a controller's supported methods.
//!
//! Unsupported methods answer `Status:1`, which makes dictionary probing
//! possible. The complication is that **dispatch is by path suffix**
//! (protocol §1.2): any candidate ending in a real method name answers as that
//! method, so the naive "non-1 means it exists" test produces false positives.
//! `ScheduleThemeGet` looks real purely because it ends in `ThemeGet`.
//!
//! The guard: a candidate counts as a genuine method only if it answers *and*
//! no proper suffix of it answers. If a suffix answers, the candidate is an
//! alias of that suffix and is reported as a collision rather than a
//! discovery.
//!
//! This is also how the scheduling surface was found. `ScheduleGet`,
//! `ScheduleListGet` and `ProgramListGet` all answer `Status:1`, which is why
//! every published account of this protocol concluded that scheduling was
//! unreachable. The real names are verb-first — `GetSchedule`,
//! `GetScheduleList`, `GetTimeDate` — and `GetSchedule` wants a `Program` key,
//! so it answers `Status:101` to the empty body a probe sends. **A non-zero,
//! non-1 status is a discovery, not a failure**: it means the method exists and
//! did not like the arguments.
//!
//! **Read-only.** The built-in wordlist contains no mutating names, and
//! [`is_safe_candidate`] rejects anything verb-shaped — including from a
//! user-supplied wordlist. A probe run must never be able to change a lighting
//! installation.

use std::collections::BTreeMap;
use std::time::Duration;

use luxord::http::HttpClient;
use luxord::status::Status;

/// Candidate method names, read-only by construction.
///
/// Weighted towards the open question in protocol §6.1 — whether any schedule,
/// program, clock or astronomic method exists — because that is the one gap
/// where a discovery would change what a client can do.
const WORDLIST: &[&str] = &[
    // Known-good controls. If these do not answer, the run is misconfigured
    // and every negative result is meaningless.
    "ControllerName",
    "GroupListGet",
    "ThemeListGet",
    "ColorListGet",
    "GetValidThemes",
    "ThemeGet",
    "ColorWheelListGet",
    "GetSchedule",
    "GetScheduleList",
    "GetTimeDate",
    // Schedules and programs.
    "ScheduleGet",
    "ScheduleListGet",
    "SchedulesGet",
    "SchedulerGet",
    "GetSchedule",
    "GetSchedules",
    "GetValidSchedules",
    "ProgramGet",
    "ProgramListGet",
    "ProgramsGet",
    "GetProgram",
    "GetPrograms",
    "GetValidPrograms",
    "ProgramListGetSize",
    "EventGet",
    "EventListGet",
    "EventsGet",
    "GetEvents",
    "TimerGet",
    "TimerListGet",
    "TimersGet",
    "GetTimers",
    "CalendarGet",
    "DailyGet",
    "DailyListGet",
    "WeeklyGet",
    "WeekdayGet",
    "ActivityGet",
    "AutomationGet",
    "SequenceGet",
    "SequenceListGet",
    // Clock, timezone, location.
    "TimeGet",
    "GetTime",
    "TimesGet",
    "ClockGet",
    "GetClock",
    "DateGet",
    "DateTimeGet",
    "GetDateTime",
    "SystemTimeGet",
    "ControllerTimeGet",
    "RtcGet",
    "TimeZoneGet",
    "TimezoneGet",
    "GetTimeZone",
    "TzGet",
    "DstGet",
    "DaylightSavingGet",
    "LocationGet",
    "GetLocation",
    "LatLongGet",
    "LatitudeGet",
    "LongitudeGet",
    "GeoGet",
    "CoordinatesGet",
    "AstronomicGet",
    "AstroGet",
    "GetAstronomic",
    "SunGet",
    "SunriseGet",
    "SunsetGet",
    "SunriseSunsetGet",
    "DaylightGet",
    "OffsetGet",
    // Settings, status, identity, firmware.
    "SettingsGet",
    "GetSettings",
    "SetupGet",
    "GetSetup",
    "ConfigGet",
    "GetConfig",
    "ConfigurationGet",
    "SystemGet",
    "SystemListGet",
    "StatusGet",
    "GetStatus",
    "ControllerStatusGet",
    "SystemStatusGet",
    "StateGet",
    "DiagnosticsGet",
    "DiagnosticGet",
    "ErrorListGet",
    "FaultListGet",
    "LogGet",
    "LogListGet",
    "FirmwareVersionGet",
    "FirmwareGet",
    "VersionGet",
    "GetVersion",
    "ControllerVersionGet",
    "SoftwareVersionGet",
    "HardwareVersionGet",
    "BuildGet",
    "ModelGet",
    "SerialNumberGet",
    "SerialGet",
    "ControllerInfoGet",
    "InfoGet",
    "GetInfo",
    "CapabilitiesGet",
    "FeatureListGet",
    // Fixtures, assignment, zones.
    "AssignmentListGet",
    "AssignmentGet",
    "LightListGet",
    "LightGet",
    "FixtureListGet",
    "LightSourceGet",
    "LightSourceListGet",
    "SerialNumberListGet",
    "ZoneListGet",
    "ZoneGet",
    "RoomListGet",
    "RoomGet",
    "SceneListGet",
    "SceneGet",
    "GroupGet",
    "ColorGet",
    "ColorWheelGet",
    "WheelListGet",
    "DmxListGet",
    "DmxGet",
    // Network and cloud.
    "NetworkGet",
    "NetworkSettingsGet",
    "WiFiGet",
    "WiFiSettingsGet",
    "WifiStatusGet",
    "IpGet",
    "MacGet",
    "CloudGet",
    "CloudStatusGet",
    "RegistrationGet",
    // Security.
    "PasswordGet",
    "RestrictedGet",
    "LockGet",
    "PinGet",
    "UserListGet",
];

/// Verb-shaped fragments that could mutate the controller. A candidate
/// containing any of these is refused, whatever its source.
const UNSAFE_FRAGMENTS: &[&str] = &[
    "Set",
    "Add",
    "Edit",
    "Delete",
    "Clear",
    "Rename",
    "Reorder",
    "Assign",
    "Illuminate",
    "Extinguish",
    "Flash",
    "Write",
    "Save",
    "Store",
    "Apply",
    "Start",
    "Stop",
    "Reset",
    "Update",
    "Enable",
    "Disable",
    "Activate",
    "Toggle",
    "Restore",
    "Erase",
    "Format",
    "Reboot",
    "Restart",
    "Upgrade",
    "Remove",
    "Create",
    "Put",
    "Post",
    "Commit",
    "Learn",
    "Calibrate",
];

/// Whether a candidate is safe to send.
///
/// Matching is on **CamelCase tokens**, not substrings. A substring test looks
/// safer and is worse: it refuses `Settings`, `Setup` and `Assignment` because
/// they contain "Set" and "Assign", which silently excludes a whole class of
/// read method from discovery. (That bug shipped in this file's first version
/// and hid eight candidates.)
pub fn is_safe_candidate(name: &str) -> bool {
    !camel_tokens(name)
        .iter()
        .any(|token| UNSAFE_FRAGMENTS.contains(&token.as_str()))
}

/// Split a method name on CamelCase boundaries: `GroupListSet` ->
/// `["Group", "List", "Set"]`.
fn camel_tokens(name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in name.chars() {
        if ch.is_uppercase() && !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// The shortest known real method is 8 characters (`ThemeGet`); shorter
/// suffixes cannot alias anything, so the collision walk stops there.
const MIN_SUFFIX_LEN: usize = 7;

#[derive(Debug)]
enum Outcome {
    /// Answered, and no proper suffix does: a real method.
    Supported {
        status: Status,
        body: String,
    },
    /// Answered only because it ends in another method's name.
    Collision {
        aliases: String,
    },
    Unsupported,
    Failed {
        error: String,
    },
}

#[tokio::main]
async fn main() {
    let args = Args::parse();

    let mut candidates: Vec<String> = WORDLIST.iter().map(|name| name.to_string()).collect();
    if let Some(path) = &args.wordlist {
        match std::fs::read_to_string(path) {
            Ok(text) => candidates.extend(
                text.lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .map(ToString::to_string),
            ),
            Err(error) => {
                eprintln!("cannot read {path}: {error}");
                std::process::exit(1);
            }
        }
    }
    candidates.sort();
    candidates.dedup();

    let (safe, refused): (Vec<String>, Vec<String>) = candidates
        .into_iter()
        .partition(|name| is_safe_candidate(name));

    if !refused.is_empty() {
        eprintln!(
            "refusing {} candidate(s) that could mutate the controller: {}",
            refused.len(),
            refused.join(", ")
        );
    }

    eprintln!(
        "probing {} on {} candidate(s)\n",
        args.controller,
        safe.len()
    );

    let client = match HttpClient::new(args.timeout) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("cannot build an HTTP client: {error}");
            std::process::exit(1);
        }
    };

    let mut results: BTreeMap<String, Outcome> = BTreeMap::new();
    let mut probes = 0u32;

    for name in &safe {
        let outcome = probe(&args, &client, name, &mut probes).await;
        if !args.json {
            match &outcome {
                Outcome::Supported { status, body } => {
                    let note = if status.is_ok() {
                        ""
                    } else {
                        "  <- exists; needs arguments"
                    };
                    println!("  SUPPORTED   {name:<26} {status}{note}");
                    if args.verbose || !status.is_ok() {
                        println!("              {}", body.trim());
                    }
                }
                Outcome::Collision { aliases } => {
                    println!("  collision   {name:<26} (suffix-matches {aliases})")
                }
                Outcome::Unsupported => {
                    if args.verbose {
                        println!("  -           {name}");
                    }
                }
                Outcome::Failed { error } => println!("  FAILED      {name:<26} {error}"),
            }
        }
        results.insert(name.clone(), outcome);
    }

    let supported: Vec<&String> = results
        .iter()
        .filter(|(_, outcome)| matches!(outcome, Outcome::Supported { .. }))
        .map(|(name, _)| name)
        .collect();
    let collisions: Vec<&String> = results
        .iter()
        .filter(|(_, outcome)| matches!(outcome, Outcome::Collision { .. }))
        .map(|(name, _)| name)
        .collect();
    let failed = results
        .values()
        .filter(|outcome| matches!(outcome, Outcome::Failed { .. }))
        .count();

    // Controls must have answered, or the negatives prove nothing.
    let controls = ["ControllerName", "GroupListGet", "ThemeListGet"];
    let controls_ok = controls
        .iter()
        .all(|control| supported.iter().any(|name| name.as_str() == *control));

    if args.json {
        let json = serde_json::json!({
            "controller": args.controller,
            "probes": probes,
            "controls_answered": controls_ok,
            "supported": supported,
            "collisions": collisions
                .iter()
                .map(|name| {
                    let aliases = match results.get(*name) {
                        Some(Outcome::Collision { aliases }) => aliases.clone(),
                        _ => String::new(),
                    };
                    serde_json::json!({ "candidate": name, "aliases": aliases })
                })
                .collect::<Vec<_>>(),
            "failed": failed,
            "refused_unsafe": refused,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&json).unwrap_or_default()
        );
    } else {
        println!(
            "\n{probes} probe(s): {} supported, {} suffix-collision(s), {failed} failed",
            supported.len(),
            collisions.len()
        );
        if !controls_ok {
            println!(
                "\nWARNING: the known-good control methods did not all answer. \
                 Every negative result here is unreliable — check the address."
            );
        }
        let schedule_hits: Vec<&&String> = supported
            .iter()
            .filter(|name| {
                let lower = name.to_ascii_lowercase();
                [
                    "schedul", "program", "time", "clock", "astro", "sun", "event", "timer",
                ]
                .iter()
                .any(|needle| lower.contains(needle))
            })
            .collect();
        if schedule_hits.is_empty() {
            println!(
                "\nNo schedule, program, clock or astronomic method answered. \
                 This is the expected result (protocol §6.1): the facepack owns the calendar."
            );
        } else {
            println!(
                "\nNEW FINDING: schedule-adjacent methods answered: {schedule_hits:?}\n\
                 This contradicts protocol §6.1 — capture the exchange and update the spec."
            );
        }
    }
}

async fn probe(args: &Args, client: &HttpClient, name: &str, probes: &mut u32) -> Outcome {
    let (status, body) = match request(args, client, name, probes).await {
        Ok(pair) => pair,
        Err(error) => return Outcome::Failed { error },
    };

    if status.is_unsupported() {
        return Outcome::Unsupported;
    }

    // It answered. Now find out whether it answered as *itself* or as one of
    // its own suffixes.
    let chars: Vec<char> = name.chars().collect();
    for start in 1..chars.len() {
        let suffix: String = chars[start..].iter().collect();
        if suffix.chars().count() < MIN_SUFFIX_LEN {
            break;
        }
        match request(args, client, &suffix, probes).await {
            Ok((suffix_status, _)) if !suffix_status.is_unsupported() => {
                return Outcome::Collision { aliases: suffix };
            }
            Ok(_) => {}
            // A failed suffix probe leaves the question open; treating the
            // candidate as real would be the optimistic error, so say so.
            Err(error) => {
                return Outcome::Failed {
                    error: format!("suffix check for '{suffix}' failed: {error}"),
                };
            }
        }
    }

    Outcome::Supported { status, body }
}

async fn request(
    args: &Args,
    client: &HttpClient,
    name: &str,
    probes: &mut u32,
) -> Result<(Status, String), String> {
    *probes += 1;
    let path = format!("/{name}.json");
    let response = client
        .post_json(&args.controller, &path, "{}")
        .await
        .map_err(|error| error.to_string())?;
    if response.code != 200 {
        return Err(format!("HTTP {}", response.code));
    }
    let status = serde_json::from_str::<serde_json::Value>(&response.body)
        .ok()
        .and_then(|value| value.get("Status")?.as_u64())
        .map(|code| Status::from_code(code as u16))
        .ok_or_else(|| format!("no Status in response: {}", response.body.trim()))?;
    Ok((status, response.body))
}

struct Args {
    controller: String,
    timeout: Duration,
    wordlist: Option<String>,
    json: bool,
    verbose: bool,
}

impl Args {
    fn parse() -> Self {
        let mut controller = None;
        let mut timeout = Duration::from_secs(4);
        let mut wordlist = None;
        let mut json = false;
        let mut verbose = false;

        let mut argv = std::env::args().skip(1);
        while let Some(arg) = argv.next() {
            match arg.as_str() {
                "--controller" | "-c" => controller = argv.next(),
                "--timeout" => {
                    if let Some(seconds) = argv.next().and_then(|value| value.parse().ok()) {
                        timeout = Duration::from_secs(seconds);
                    }
                }
                "--wordlist" | "-w" => wordlist = argv.next(),
                "--json" => json = true,
                "--verbose" | "-v" => verbose = true,
                "--help" | "-h" => {
                    println!(
                        "luxor-probe — map a Luxor controller's supported methods (read-only)\n\n\
                         -c, --controller <host[:port]>   required\n\
                         -w, --wordlist <file>            extra candidates, one per line\n\
                             --timeout <seconds>          default 4\n\
                             --json                       machine-readable output\n\
                         -v, --verbose                    also list unsupported names\n\n\
                         Mutating candidate names are refused, from the built-in list and\n\
                         from --wordlist alike.\n"
                    );
                    std::process::exit(0);
                }
                other => {
                    eprintln!("unknown argument: {other}");
                    std::process::exit(2);
                }
            }
        }

        let Some(controller) = controller else {
            eprintln!("--controller is required (there is no default address)");
            std::process::exit(2);
        };
        let controller = if controller.contains(':') {
            controller
        } else {
            format!("{controller}:80")
        };

        Args {
            controller,
            timeout,
            wordlist,
            json,
            verbose,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_mutating_candidates() {
        for name in [
            "ColorListSet",
            "GroupListAdd",
            "GroupListEdit",
            "GroupListtDelete",
            "IlluminateGroup",
            "ExtinguishAll",
            "FlashLights",
            "AssignLight",
            "ThemeSet",
            "SetSchedule",
            "ClearSchedule",
        ] {
            assert!(!is_safe_candidate(name), "{name} should be refused");
        }
    }

    #[test]
    fn allows_noun_shaped_reads_that_merely_contain_a_verb() {
        // The substring-matching bug this test exists to prevent: all of these
        // contain "Set" or "Assign" and are all perfectly safe reads.
        for name in [
            "GetSettings",
            "SettingsGet",
            "SetupGet",
            "GetSetup",
            "AssignmentGet",
            "AssignmentListGet",
            "NetworkSettingsGet",
            "WiFiSettingsGet",
            "GetSchedule",
            "GetScheduleList",
            "GetTimeDate",
            "ControllerName",
            "ThemeGet",
        ] {
            assert!(is_safe_candidate(name), "{name} should be allowed");
        }
    }

    #[test]
    fn splits_camel_case() {
        assert_eq!(camel_tokens("GroupListSet"), vec!["Group", "List", "Set"]);
        assert_eq!(camel_tokens("GetSettings"), vec!["Get", "Settings"]);
        assert_eq!(camel_tokens("RSSI"), vec!["R", "S", "S", "I"]);
        assert!(camel_tokens("").is_empty());
    }

    #[test]
    fn the_builtin_wordlist_is_entirely_read_only() {
        for name in WORDLIST {
            assert!(
                is_safe_candidate(name),
                "{name} is in the wordlist but unsafe"
            );
        }
    }
}

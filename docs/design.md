# luxord — FX Luminaire Luxor bridge — implementation contract

Terse description of the system as built. The wire protocol it speaks is
`docs/luxor-protocol.md`; read that first, because almost every design decision
here is a response to something in it.

## 1. Problem statement

An FX Luminaire Luxor controller runs a landscape lighting installation from its
own facepack: groups of fixtures, colour themes, and an astronomic clock that
turns things on around sunset. It exposes an unauthenticated local HTTP/JSON API
and nothing else — no MQTT, no discovery protocol a home-automation platform can
consume, no push notifications of any kind.

`luxord` bridges that API to Home Assistant over MQTT, and exports the
controller's state to Prometheus.

## 2. Goals and non-goals

**Goals**

- Expose every group as a Home Assistant light — on/off, brightness, and colour
  where the fixtures support it — via MQTT Discovery, so Home Assistant needs
  only its core `mqtt` integration and no hand-installed component.
- Expose themes as a selector and as scenes.
- Expose the **configuration** surface: group and theme create/rename/delete/
  reorder, palette writes, theme composition, fixture assignment.
- Read and publish the **schedule programs and the controller clock** — the
  subsystem the protocol doc's §4.7 documents and no other implementation
  knows about.
- Serve Prometheus `/metrics` with typed `luxor_*` series, including the clock
  drift the protocol gives no way to correct.
- Survive a controller that is a Wi-Fi device in power-save: isolated dropped
  requests are routine, not an outage.
- Be fully testable with no hardware.

**Non-goals**

- No native Home Assistant custom component. MQTT Discovery makes it
  unnecessary.
- No scheduler of its own. The facepack owns the calendar and would race one;
  scheduling logic belongs in Home Assistant automations driving these entities.
  What `luxord` provides instead is `save_to_theme`, which makes a change
  survive the facepack's next programmed event.
- No fixture serial-number discovery. Serials are learned by the LAM dongle over
  the phone's audio port, an undocumented protocol outside this project's scope.
- No cloud path. Local network only.

## 3. Platform facts (validated — see docs/luxor-protocol.md)

The ones that shaped the code:

- **POST-only, no auth, no TLS**, and responses carry **no `Content-Length`** —
  the body ends when the connection closes. A legal HTTP/1.1 framing, handled
  by `reqwest` without special treatment. One consequence to know: because
  length alone cannot distinguish a complete body from a truncated one, a
  mid-response drop surfaces as a body-decode error rather than a timeout.
  Treated as transient and retried.
- **Method dispatch is by path suffix.** `XXThemeGet.json` executes `ThemeGet`.
- **The delete method is `GroupListDelete`** — the firmware's diagnostic page
  calls a misspelled variant that does not exist.
- **Fixture commands must be ≥1 s apart** or they are silently dropped with a
  `Status:0` success. The executor delays rather than lets that happen.
- **Switching commands are not idempotent-safe**; a timed-out `IlluminateGroup`
  may have taken effect. Reads retry, switching commands never do.
- **Colour is a shared 250-slot palette addressed by index.** Rewriting a slot
  recolours every group pointing at it.
- **`IlluminateAll` means 75 %**, not 100 %.
- **No method reports a firmware version**, so capability detection is by
  `Status:1` probing, never version comparison.
- **The clock is readable and not settable.** Drift has to be fixed at the
  facepack.
- Theme capacity (40 on Luxor 2) and program capacity (26) are **measured at
  runtime**, not assumed from the generation.

## 4. Architecture

Single binary, tokio runtime. All controller traffic funnels through one
executor task, because the controller services exactly one request at a time.

```
        ┌──────────────────────────────────────────────────┐
        │                    daemon (main)                  │
        │   config, wiring, signal handling, shutdown       │
        └───────┬───────────────┬──────────────────┬────────┘
                │               │                  │
       ┌────────▼──────┐ ┌──────▼─────────┐ ┌──────▼────────────┐
       │ Poller        │ │ Bridge (mqtt)  │ │ metrics (axum)    │
       │ fast / slow   │ │ discovery,     │ │ GET /metrics      │
       │ + refresh     │ │ state, commands│ │                   │
       └────────┬──────┘ └──────┬─────────┘ └──────┬────────────┘
                │               │ Dispatcher       │ renders from
                │               │                  │ the snapshot
       ┌────────▼───────────────▼──────┐    ┌──────▼────────────┐
       │ Client (handle, cloneable)     │    │ watch::<Snapshot> │
       │   ↓ mpsc + oneshot             │───▶│ poller is the     │
       │ Executor (owns the transport)  │    │ only writer       │
       │   pacing, retries, stats       │    └───────────────────┘
       └────────┬───────────────────────┘
       ┌────────▼───────────────────────┐
       │ LuxorTransport (trait)          │
       │  ├ TcpTransport  → http         │
       │  ├ SimTransport  → sim          │
       │  └ MockTransport → tests        │
       └────────┬───────────────────────┘
       ┌────────▼───────────────────────┐
       │ wire: method names, bodies      │
       │ types / schedule: domain, pure  │
       └────────────────────────────────┘
```

Key seams:

- **`LuxorTransport` is a trait.** The real implementation is TCP; the simulator
  implements it in-process; the mock replays scripted bodies and records calls.
  Nothing above it knows which it has.
- **The executor is the only thing that touches the transport**, so pacing and
  the one-request-at-a-time rule are enforced structurally rather than by
  convention. Callers hold cheap `Client` clones.
- **Encode/decode is pure.** `wire` owns the field spellings, `types` and
  `schedule` own the domain. Conversion happens at that boundary and nowhere
  else, so every golden test is a string-in/value-out assertion.
- **`Snapshot` is the single shared state**, published by the poller through a
  `watch` channel. The MQTT bridge and the exporter are both readers.
- **The MQTT payload builders and command parser are pure functions** over a
  `Snapshot`. The whole entity model and command surface is tested without a
  broker; `Bridge` is the only part that needs one.

## 5. Polling model

Nothing is pushed, so everything is polled, and a change made from the official
app or by the facepack's own schedule is invisible until the next cycle.

| Cadence | Default | Reads |
|---|---|---|
| fast | 30 s | `GroupListGet` — one call, and the only thing that changes on its own |
| slow | 600 s | capabilities, theme list, every populated theme definition, palette, every configured schedule program, the clock |
| on demand | — | a full cycle, triggered by the Home Assistant *Refresh* button or after any structural write |

- Commands apply **optimistically** to the snapshot so the Home Assistant UI
  responds immediately; the next poll is the authority.
- `failures_before_offline` (default 3) exists because a single dropped request
  from a sleeping Wi-Fi controller is not an outage. Stale data is kept and
  served while offline — a dashboard going blank is worse than one showing the
  last known good values.
- Theme "active" state is **inferred** by matching live group levels against
  each theme definition, because the controller's own `OnOff` flag is
  unreliable. A theme counts as active only if every group it names matches
  *and* every group it does not name is off.

## 6. Metrics (`luxor_` prefix, port 9128)

`luxor_up` is the one to alert on. Beyond the usual request/error/latency
counters and per-group `luxor_group_intensity_percent` /
`luxor_group_on` gauges:

- `luxor_clock_skew_seconds` — controller clock minus ours. This is the metric
  that justifies the clock work: the protocol cannot set the controller's clock,
  the schedule is relative to it, so drift needs to be visible.
- `luxor_schedule_programs`, `luxor_schedule_entries`,
  `luxor_schedule_program_entries{program}`.
- `luxor_sunrise_minutes` / `luxor_sunset_minutes` — the controller's own
  astronomic calculation, minutes past local midnight.
- `luxor_controller_info{controller,generation,color}` — identity. Carries no
  firmware version, because the API has none to give.

## 7. MQTT and Home Assistant

Discovery under `homeassistant/`, state and commands under
`luxor/<node_id>/`. Availability is a retained topic with an MQTT Last Will, so
an ungraceful exit still marks the entities unavailable. Discovery is
republished on Home Assistant's `homeassistant/status` birth message.

Entities: a `light` per group (JSON schema, `hs` colour for declared
colour-capable groups, colour wheels as effects); a `select` for themes plus a
`scene` per theme; buttons for all-on (labelled 75 %), all-off, refresh and
save-to-theme; a `number` for the save target; a `switch` for fixture-assignment
mode; diagnostic sensors for identity, RSSI, poll failures, the clock,
sunrise/sunset, clock drift, and the schedule programs as JSON attributes.

**Colour capability is configuration, not discovery** — `mqtt.color_groups`.
The protocol cannot report which fixtures have colour boards, and offering a
colour picker for a monochrome fixture produces silent no-ops.

Structural operations go to one documented JSON command topic,
`luxor/<node>/admin`, with results on `luxor/<node>/admin/result`. Twenty
rarely-used admin actions as Home Assistant entities would be clutter; a
documented topic an automation publishes to is not.

## 8. Configuration

TOML at `/etc/luxord/config.toml` (`LUXORD_CONFIG` overrides). See
`config.example.toml`.

- `controller.address` has **no default**. It is site data.
- An absent `[mqtt]` table disables the bridge entirely; the daemon is then an
  exporter and nothing else.
- `controller.allow_destructive` gates the two list wipes **and** the schedule
  writes, whose request shape is inferred rather than confirmed.
- `#[serde(deny_unknown_fields)]` everywhere: a typo fails loudly rather than
  silently disabling a feature the operator thought they had configured.

## 9. Rust design conventions (hard requirements — same regime as wattsupdog)

- Edition 2024, `rust-toolchain.toml`. `cargo fmt --check`,
  `cargo clippy --all-targets --all-features -- -D warnings`,
  `cargo deny check licenses` all green; `justfile` targets
  `build/test/clippy/fmt/deny/ci`.
- **No stringly- or primitively-typed domain values.** `GroupNumber`,
  `ThemeIndex`, `ProgramIndex`, `ColorSlot`, `Hue`, `Saturation`, `Intensity`,
  `Name` are newtypes with validation; `Status`, `ColorRef`, `Generation`,
  `Trigger`, `TriggerAt`, `ScheduleTarget`, `Method` are enums with explicit
  decode impls. Parsing happens once, at the boundary.
- Traits at the seams: `LuxorTransport` real + simulated + mock. All decode
  logic testable without hardware.
- `thiserror` enums in library modules; `anyhow` only in `main`. No
  `unwrap`/`expect` on runtime-fallible paths.
- tokio, structured concurrency, graceful shutdown on SIGTERM with a bounded
  drain.
- Methods over freestanding functions; comments state constraints the code
  cannot show.
- **Standard crates for standard problems.** `tokio`, `axum`, `reqwest`,
  `serde`/`serde_json`, `toml`, `thiserror`, `anyhow`, `tracing`, `rumqttc`,
  `chrono`. 117 crates in the graph, none of them a TLS or crypto
  implementation: both `reqwest` and `rumqttc` are built with
  `default-features = false`, since neither the controller nor the broker
  speaks TLS.

  `reqwest` replaced a hand-written HTTP client early on. The original argument
  for hand-writing it was partly wrong (the controller's missing
  `Content-Length` is ordinary HTTP, not a client problem) and partly a real
  but minor dependency saving (+33 crates, mostly the ICU/Unicode stack via
  `url` -> `idna`). A standard client is easier for the next person to read and
  reason about, which outweighs it.

  The Prometheus renderer is still hand-written: a handful of gauges and
  counters is less code than the glue for a metrics framework, and the output
  is snapshot-testable.
- Repo free of environment specifics: no addresses, hostnames, tokens or key
  paths in code or docs.

## 10. Testing strategy

- **Golden request/response tests** — every fixture is a verbatim body from the
  live controller, reproduced in `docs/luxor-protocol.md` §7. Both generations'
  field spellings, every status code, the empty-slot sentinel.
- **The simulator reproduces the firmware's misbehaviour**, not an idealised
  version: suffix dispatch, the 1 s silent-drop window, `IlluminateAll` = 75 %,
  `FlashLights` invisibility, the `GroupListtDelete` typo, per-method status
  codes for the same mistake, and the response encoder's exact whitespace.
  It ships two ways — in-process behind the transport trait, and as the
  `simluxor` binary serving real HTTP with the controller's exact header block
  (no `Content-Length`).
- **Differential testing against hardware.** The same requests are sent to the
  live controller and to `simluxor` and the bytes diffed. The last run was 30
  requests, 29 byte-identical, the difference being the Wi-Fi RSSI changing
  between reads. This is what caught the program-capacity error (26, not 31).
- **Sequencing tests with the mock transport** — the four-call colour sequence
  in order, reads retried and switching commands not, the palette allocator
  never writing an unowned slot.
- **Pacing tests under a paused clock.** Both the executor and the simulator use
  tokio's clock; a `std::time::Instant` in either makes these tests prove
  nothing.
- **End-to-end over real sockets** (`tests/end_to_end.rs`) — framing, the
  no-`Content-Length` response, a connection per request, and the whole stack
  against an unreachable controller and a lossy one.
- **Read-only probing** — `luxor-probe` refuses mutating candidate names by
  CamelCase token, so a discovery run cannot change a lighting installation.

## 11. Deployment

Container image built by CI to `ghcr.io/ajf/luxord`, deployed as a podman
quadlet. Needs a `[mqtt]` broker to bridge; works without one as an exporter.
See the constellation repo for the quadlet and the broker.

## 12. Open questions

- `SetSchedule` / `ClearSchedule` request shapes are inferred (protocol §4.7).
  Confirming them with a capture of the official app is the highest-value
  remaining work, and is why both are gated behind `allow_destructive`.
- Which weekday `Days[0]` is.
- Whether the official app does anything over the LAN that this does not — the
  `capture/` rig exists to answer that.

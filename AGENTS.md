# AGENTS.md

Guidance for coding agents working on luxord — a bridge between FX Luminaire
Luxor lighting controllers and Home Assistant/MQTT. Read `docs/design.md` first;
it is the terse as-built description. Then `docs/luxor-protocol.md`, because
most of the design is a response to something specific and strange in that
protocol.

## Build, test, lint

```
just build    # debug build, all targets
just test     # the whole suite, hardware-free
just clippy   # -D warnings
just fmt      # rustfmt
just deny     # license check
just ci       # everything CI runs
```

There is no rustup default toolchain on some of the hosts this is developed on.
If `cargo` cannot find one:

```
nix shell nixpkgs#cargo nixpkgs#rustc nixpkgs#gcc nixpkgs#clippy nixpkgs#rustfmt -c cargo test
```

(`gcc` is needed for the linker, not for any C dependency — there are none.)

## Code conventions

- No freestanding functions where a method fits; no stringly-typed values.
  Closed sets are enums (`Status`, `Method`, `ColorRef`, `Generation`,
  `Trigger`, `ScheduleTarget`); domain values are newtypes (`GroupNumber`,
  `ThemeIndex`, `ProgramIndex`, `ColorSlot`, `Hue`, `Saturation`, `Intensity`,
  `Name`). Parsing from the wire happens once, in `wire.rs`.
- `thiserror` in library modules, `anyhow` only in `main.rs`. No `unwrap` or
  `expect` on anything that can fail at runtime.
- All controller access goes through the `LuxorTransport` trait; daemon logic
  must stay testable against `MockTransport` (which records the exact call
  sequence) and `SimTransport`.
- Comments state constraints the code can't show. Module docs reference
  `docs/design.md` by section (`design §8`) and the protocol doc likewise.
- Edit files with your editor/tools directly; don't shell out to sed/python for
  file edits.
- Keep the repo free of environment specifics. No controller addresses,
  hostnames, broker credentials or key paths in code *or* docs — the protocol
  doc uses `<controller>`, and real values live in `config.toml` on the
  deployment host.

## Testing expectations

- Unit tests stay hardware-free and pass via `just test`.
- **Every protocol fixture must be a verbatim body from a real controller**,
  reproduced in `docs/luxor-protocol.md` §7. Do not invent plausible-looking
  JSON; this protocol's actual output has inconsistent whitespace and the tests
  depend on it.
- Changes to `sim.rs` need a differential check against hardware before they
  count: send the same requests to the controller and to `simluxor`, diff the
  bytes. That is what caught the program-capacity error.
- Pacing and timing tests use `#[tokio::test(start_paused = true)]`. Both the
  executor and the simulator deliberately use `tokio::time::Instant`; if either
  reverts to `std::time::Instant`, those tests silently stop testing anything.
- `luxor-probe`'s wordlist must stay read-only. `is_safe_candidate` enforces it
  by CamelCase token, and a test asserts the whole built-in list passes.

## Protocol gotchas (each cost real debugging time — details in docs/luxor-protocol.md)

- **Dispatch is by path suffix.** `XXThemeGet.json` executes `ThemeGet`. Any
  endpoint-discovery logic needs the proper-suffix guard, and appending junk to
  a candidate does *not* discriminate.
- **`Status:1` means absent; anything else means present.** A method needing
  arguments answers `101`/`243`/`251` to an empty body. Treating non-zero as
  absence is how the entire scheduling subsystem was missed by every published
  account of this protocol.
- **Verb-first method names exist** (`GetValidThemes`, `GetSchedule`,
  `GetTimeDate`) alongside the `<noun>Get` majority. Guessing only one
  convention finds only half the API.
- **The delete method is `GroupListDelete`**, the ordinary spelling. The
  controller's own `/luxor.js` calls a misspelled `GroupListtDelete` which does
  not exist and answers `Status:1`; that page's delete button is broken. This
  repo claimed the opposite for a while, on the strength of the firmware's own
  code. `/luxor.js` is reliable for request field names, not method names.
- **Names truncate at 18 characters, not 19.** Every published source says 19.
  Hardware says 18, silently.
- **Responses have no `Content-Length`.** The body ends at connection close.
  This is ordinary HTTP/1.1 (RFC 9112 §6.3) and `reqwest` handles it; there is
  an end-to-end test asserting exactly that, because it is the premise behind
  using a client crate at all — keep it. The consequence worth remembering is
  that a truncated body is indistinguishable from a complete one by framing, so
  a mid-response Wi-Fi drop appears as a body-decode error, not a timeout.
  `TransportError::is_transient` covers it; if you add error variants, keep that
  classification honest or reads will stop retrying.
- **Fixture commands inside 1 s are silently dropped** with a `Status:0`
  success. The executor delays them; never "optimise" that away.
- **`GroupListEdit` is a full-record upsert.** Read the group before writing or
  you rename it. `set_group_color` exists so nobody has to remember.
- **The colour palette is shared.** Writing a slot recolours every group
  pointing at it. Only ever write a group's own reserved slot
  (`palette::PaletteLedger`).
- **`IlluminateAll` is 75 %**, not full brightness.
- **The clock cannot be set over the network.** Don't add a "sync time" feature;
  add drift reporting, which is what `luxor_clock_skew_seconds` is.
- **`SetSchedule`/`ClearSchedule` request shapes are inferred**, not confirmed.
  They are gated behind `allow_destructive`. Do not ungate them until a capture
  of the official app confirms the shape.

## Housekeeping

- Keep `docs/design.md` current when behaviour changes; it describes the
  implemented system, not aspirations. Keep `docs/luxor-protocol.md` current
  when a probe or capture learns something new, and mark every claim
  `[live]`, `[firmware JS]`, `[community]` or `[inferred]`.
- Commit messages: one concise summary line, a short body if needed.

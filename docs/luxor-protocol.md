# FX Luminaire Luxor — Local HTTP/JSON Protocol Specification

Clean-room specification of the LAN control protocol spoken by FX Luminaire
Luxor lighting controllers, written against a live **Luxor 2 (`lxtwo-`)**
controller and cross-checked against the independent reverse-engineering
efforts listed under "Provenance".

Throughout, `<controller>` is the controller's address. Hostnames, addresses and
site specifics are deliberately absent from this document; they belong in
`/etc/luxord/config.toml`.

Everything marked **[live]** was observed directly against hardware; the exact
observations are reproduced in "Validation values". Everything marked
**[community]** is inherited from prior work and has *not* been confirmed here —
mostly write paths that would have mutated a real lighting installation.

---

## 1. Transport

| Property | Value |
|---|---|
| Scheme | `http://` — **plaintext only**, no TLS on any port **[live]** |
| Port | 80 **[live]** (reportedly configurable on some firmware **[community]**) |
| Method | **`POST` for every method, including pure reads** **[live]** |
| Path | `/<MethodName>.json` **[live]** |
| Request body | a JSON object; parameterless methods take `{}` **[live]** |
| Request `Content-Type` | **irrelevant** — the controller ignores it **[live]** |
| Response | HTTP 200 with a JSON body, for success *and* for application errors **[live]** |
| Authentication | **none of any kind** **[live]** |

`GET /<MethodName>.json` returns `404: File not found` **[live]**. Only the
embedded web assets (`/`, `/index.htm`, `/luxor.js`, `/FX_Logo.png`) answer GET.

### 1.1 Responses have no `Content-Length` — read to EOF

A complete response, verbatim **[live]**:

```http
HTTP/1.1 200 OK\r\n
Connection: close\r\n
Content-Type: application/json\r\n
Cache-Control: no-cache\r\n
\r\n
{ "Status":0, "Controller":"...", "ConnType":"WiFi", "RSSI":53 }
```

There is **no `Content-Length`, no `Server`, no `Date`, and no chunked
encoding.** The body is delimited only by the server closing the connection.
A client must therefore read until EOF, and must not reuse the socket: the
header says `Connection: close` and the controller means it.

A client must therefore not require a length. This is a legal HTTP/1.1
message, not a quirk — `curl`, hyper and reqwest all read it correctly.

It does have one practical consequence. With no length, a complete body and a
truncated one are indistinguishable at the framing layer, so a controller that
drops out mid-response (routine for a Wi-Fi unit in power-save) produces a
body-decode error rather than a timeout. Observed in practice at roughly one
request in 200. Classify it as transient and retry reads.

### 1.2 Method dispatch is by SUFFIX — not documented anywhere else

The firmware resolves a request path by checking whether it **ends with** a
known method name. Any prefix is accepted and silently ignored **[live]**:

```
POST /XXThemeGet.json          -> { "Status":0, "Groups": [ ... ] }   # served as ThemeGet
POST /ZZZThemeGet.json         -> { "Status":0, "Groups": [ ... ] }   # served as ThemeGet
POST /FooControllerName.json   -> { "Status":0, "Controller":"...", ... }
POST /ThemeGetZZ.json          -> { "Status":1 }                      # suffix doesn't match
POST /ColorListGetXX.json      -> { "Status":1 }
```

Two consequences, both important:

1. **Endpoint-discovery results published elsewhere are partly invalid.** The
   standard technique — guess a method name and treat `Status != 1` as "exists" —
   produces a false positive for *any* guess that happens to end in a real method
   name. `ScheduleThemeGet` "exists" only because it ends in `ThemeGet`.

   The right guard is a **proper-suffix test**: a candidate is a genuine method
   only if it answers *and* no proper suffix of it answers. Appending junk
   (`<candidate>ZZ`) does **not** discriminate — it fails to match in both
   cases. `src/bin/luxor-probe.rs` implements the suffix walk.
2. Clients must not rely on path-prefix routing for anything, and must not assume
   a 404-style rejection for a misspelled method: a trailing-correct typo silently
   executes a *different* method.

A third point, which is how the scheduling surface in §4.7 was eventually found:
**a non-zero, non-`1` status is a discovery, not a failure.** A probe sends `{}`;
a method that requires arguments answers `101`, `243` or `251` rather than `1`.
Treating anything but `0` as "absent" is what caused an entire documented
subsystem to be reported as non-existent.

### 1.3 Concurrency, pacing and retries

- The controller services **one request at a time**. Normal latency is
  **~80–250 ms** **[community]**, consistent with what was measured here.
- Methods that push data to fixtures — `IlluminateGroup`, `IlluminateTheme`,
  `IlluminateAll`, `ExtinguishAll` — must be **≥ 1 s apart** or they are
  **silently dropped**: the response is still `Status:0` **[community]**. Read
  methods are not rate-limited **[live]**: 45 consecutive `ThemeGet` calls at
  full speed all answered correctly.
- **Retries are not idempotent-safe.** A switching command that times out may
  still have been executed. Reads may be retried freely.
- Suggested client settings: 3 s timeout, 3 attempts for reads, **no blind retry
  for switching commands**, fresh connection per request.
- A Wi-Fi-attached controller enters power-save and will intermittently ignore
  ICMP and drop a request entirely; it answers again a moment later. Treat
  isolated timeouts as normal, not as "offline".

### 1.4 Discovery

mDNS/DNS-SD: the controller advertises `<controller-name>._http._tcp.local.` on
port 80 with a TXT record `path=/index.htm` **[community]**. There is no
SSDP/UPnP and no UDP broadcast protocol. DHCP hostnames follow
`luxor-*` / `lxzdc-*` / `lxtwo-*` **[live]** — useful for identifying a
controller from DHCP lease data.

mDNS does not cross subnets or a VPN tunnel; for those cases the official app
supports manual IP entry, and `luxord` requires a configured address.

### 1.5 Surfaces that are not this API

Most of what this section describes lives on the **facepack**: the removable
control module on the front of the Luxor transformer, with a colour LCD, a
clickable scroll wheel, and Home and Help buttons. It is the system's only
local UI and effectively its brain — it holds the astronomic clock and the A–G
programs, exposes the fixture assignment ports, and carries its own firmware,
versioned separately from the chassis and the fixture boards and updated by SD
card. It is fully removable and connects to the transformer by an RJ-11 cable
extendable to 1000 ft, so it can be unclipped and carried out to the fixtures.

The short version of this whole section: **everything the network cannot reach
is on the facepack.**

- **Fixture-to-group assignment is stored in the fixture, not the controller**
  **[vendor docs]**. This is the single most important fact about this system
  and it explains several otherwise baffling observations: the controller has
  no fixture inventory and no method to enumerate one (§6.3), a group can exist
  and address nothing (§3.1), and assignments survive a controller power loss
  or swap.

  Two ways to assign, neither over HTTP:

  1. **At the facepack, with no accessory.** Insert two leads from a single
     fixture into the **ASSIGNMENT PORTS** on the front of the facepack; the
     assignment screen appears automatically, or force it via `SETUP` →
     `ASSIGN`. Choose the group, then `PROGRAM` to write it; the screen reports
     "Assignment Successful" or "Assignment Failed". One fixture at a time —
     more than one at once fails. Practical at install time, awkward once runs
     are buried.
  2. **Wirelessly, with a hand-held tool.** The **LAM** (Light Assignment
     Module, `FX-LAM-A`) plugs into a phone's headphone jack — modern phones
     need a model-specific adapter — and uses "ActivAssign" to assign a
     pointed-at fixture to groups 1–250 from the Luxor app. **The LAM is
     legacy**; FX's stated replacement is the **LumaKey Utility**.

  `AssignLight` exists in the API and takes a serial number, but nothing in the
  API can *discover* serials, and the assignment tools' own protocol is
  undocumented and un-reverse-engineered **[community]**.
- **Firmware updates** are out of band: `.efi` files on an SD card into the
  facepack **[community]**.
- **Schedules, programs and the clock** are facepack-local. See §6.

---

## 2. Status codes

Every response body carries a `Status` integer. **HTTP is always 200**, so the
body is the only signal. Some firmware also returns a human-readable
`StatusStr` **[community]**.

| Code | Meaning | Notes |
|---|---|---|
| `0` | Ok | **[live]** |
| `1` | Unknown method | **[live]** — also the "feature not supported on this firmware" signal |
| `101` | Unparseable request | malformed JSON **[community]**; also returned by `GetSchedule` for a **missing or out-of-range `Program` key**, with a syntactically valid body **[live]** |
| `102` | Invalid request | parsed but semantically wrong; also returned for a theme write while restricted **[community]** |
| `151` | Color value out of range | from `ColorListSet` **[community]** |
| `201` | Precondition failed | e.g. reorder list incomplete, item absent **[community]** |
| `202` | Group name in use | **[community]** |
| `205` | Group number in use | **[community]** |
| `241` | Item does not exist | **[community]** |
| `242` | Bad group number | **[community]** |
| `243` | Theme index out of range | **[community]**; also `SetSchedule`'s complaint about a missing `Program` **[live]** |
| `244` | *(undocumented)* | **[live]** — `ClearSchedule` with a missing or out-of-range `Program`. Appears in no published status list |
| `251` | Bad theme index | **[live]** — returned by `ThemeGet` for an index ≥ capacity *and* for a missing `ThemeIndex` key |
| `252` | Theme changes restricted | **[community]** |

Implementation notes:

- **`Status` must be held in a `u16`, not a `u8`.** Codes reach 252. The widely
  referenced OpenAPI description types it `uint8`, which cannot represent most of
  the error range.
- The hundreds digit is a loose family: `1xx` request-level, `2xx`
  state/precondition-level.
- Feature-detect with `Status:1`. There is **no** method that reports a firmware
  version (§6.2), so runtime version-gating is impossible.
- **The same mistake produces different codes in different methods.** A missing
  `Program` key answers `101` from `GetSchedule`, `243` from `SetSchedule` and
  `244` from `ClearSchedule`. Do not infer meaning from the code alone; pair it
  with the method.

---

## 3. Data model

### 3.1 Groups

A group is the addressable unit: fixtures are assigned to a group number by the
LAM, and illumination commands target group numbers.

| Field | ZD spelling | ZDC / Luxor 2 spelling | Type | Range |
|---|---|---|---|---|
| Group number | `GroupNumber` | `Grp` | u8 | 1–250 |
| Intensity | `Intensity` | `Inten` | u8 | 0–100 (percent) |
| Color | `Color` | `Colr` | u16 | see §3.3 |
| Name | `Name` | `Name` | string | **≤ 18 chars**, silently truncated |

**Read responses use the short spellings on ZDC/Luxor 2 and the long spellings on
ZD. Request bodies use the long spellings on every generation** — `IlluminateGroup`
takes `Intensity` even where `GroupListGet` returns `Inten` **[live]**. A robust
client accepts both on read and always sends the long form.

Three distinct identities, routinely confused:

- **Group number** — the stable, addressable identity. Key on this.

  **`GroupList` is a naming table, not an inventory, and it can disagree with
  reality.** This is the single most practically important gotcha in the
  protocol, and it is documented nowhere else.

  Two independent pieces of state are involved:

  - each **fixture** stores its own group number, written at assignment time
    (§1.5);
  - the **controller** keeps a list of `(name, number)` pairs, written when
    somebody names a group.

  Nothing reconciles them. `IlluminateGroup` takes a raw number and does not
  consult the list at all, so a group can be fully functional while absent from
  `GroupListGet` — and conversely a group can be listed, enumerable, and
  address nothing.

  Observed on live hardware: `GroupListGet` returned exactly one entry,
  `{"Name":"Group 1","Grp":1,...}`, while every fixture in the installation was
  assigned to **group 26**, which the list did not mention. Commands to group 1
  returned `Status:0` and moved nothing; `IlluminateGroup` on 26 worked
  perfectly. The installer had assigned the fixtures and never named the group.

  The consequence for any client that enumerates groups — this one, the
  official app, every integration — is that it shows controls for groups that
  do nothing, and offers no control for the group that actually works. There is
  no API-side way to detect the mismatch: both halves report success.

  The fix is one call, `GroupListAdd` with the real group number, after which
  the group enumerates normally.

  To *find* an unlisted group, binary-search `IlluminateGroup` over 1..=250
  with a human watching: extinguish, light a candidate range, ask. Eight rounds
  settles it, and `src/bin/luxor-probe.rs` is not the tool for this — the
  search needs eyes, not status codes.

  A fixture must have been **assigned** to a group before any group-addressed
  command reaches it, and assignment happens at the facepack or with a
  hand-held tool (§1.5), never over HTTP — the group number lives in the
  fixture. An unassigned fixture is invisible to `IlluminateGroup` while
  still responding to the broadcasts (`IlluminateAll`, `ExtinguishAll`) and to
  schedule entries aimed at `Number: 255` — all verified on hardware. The
  group list can therefore describe groups that address nothing, and the API
  gives no way to tell: `GroupListGet` reports the group and every command
  against it answers `Status:0`.
- **List position** — the index of the entry in `GroupList`. Purely presentational,
  mutated by `GroupListReorder`. **Never** use it as an identity.
- **Group name** — a de-facto unique key: `GroupListDelete` and `GroupListRename`
  address groups *by name*, and the controller enforces uniqueness (`202`).

**Name length is 18 characters, not 19** **[live]**. Published sources say 19;
a 19-character name sent to this controller came back stored as 18. The
truncation is silent, so a client that assumes 19 diverges from the controller
on exactly one character.

Maximum 250 groups.

### 3.2 Themes

A theme is a named slot holding a list of `{GroupNumber, Intensity, Color}`
records — so a theme stores per-group intensity **and** per-group color.

- **Capacity on Luxor 2 is exactly 40 slots: `ThemeIndex` 0–39** **[live]**.
  `ThemeGet` answers `Status:0` for 0–39 and `Status:251` for 40 and above.
  ZD/ZDC-era firmware has 26 **[community]**. Do not hardcode: probe, or call
  `GetValidThemes`.
- `ThemeListGet` reports `Restricted`; when non-zero, theme writes are refused by
  the controller. Check it before attempting any theme mutation.
- `OnOff` in the theme list is the theme's nominal active state, but theme
  activeness is **not reliably reported**. Infer "which theme is live" by matching
  current group levels against the theme definition, and clear that inference on
  any manual group change.
- An empty slot still answers `Status:0` with `Groups: []` **[live]**, so
  "exists" and "populated" are different questions — `GetValidThemes` answers the
  latter.

### 3.3 Color — a shared palette, addressed by index

**The controller stores no color per group.** It holds a palette of 250 slots,
and a group holds an *index* into that palette.

Palette slot: `{ "C": 1–250, "Hue": 0–359, "Sat": 0–100 }` **[live]**.

`Colr` / `Color` on a group or theme record is interpreted as:

| Value | Meaning |
|---|---|
| `0` | no color assigned / monochrome fixture **[live]** |
| `1`–`250` | palette slot index **[live]** |
| `251`–`260` | color wheel CW1–CW10 (animated presets) **[community]** |
| `65535` | group is DMX-controlled **[community]** |

`65535` is why this field needs a `u16`.

- A hue/saturation pair of **(360, 100)** marks an unused slot and must be
  filtered out **[community]**. `ColorListGet` returns only populated slots
  **[live]** — on a fresh controller it returned 10 factory entries with
  `ListSize: 250`.
- `ColorWheelListGet` reports `ListSize: 10` with `CWList: []` on an unprogrammed
  controller **[live]**; the per-entry structure is **still undocumented** and
  remains an open question (§6.4).
- The fixtures' LED boards are physically RGBW, but **the protocol is
  hue/saturation/intensity only** — there is no way to address R/G/B/W channels.
  The controller performs the HSI→RGBW mix internally.
- **The API cannot report which fixtures have color-capable boards**
  **[community]**. Color capability must be declared in client configuration.

#### The aliasing hazard, and the slot-reservation convention

Because the palette is shared, **rewriting a slot recolors every group pointing
at it.** Setting one group's color by overwriting whatever slot it currently
references will visibly change other groups.

The convention adopted independently by multiple implementations, and by
`luxord`: **reserve one private slot per group, allocated downward from 250**
(first group → 250, second → 249, …), write only into slots you own, and leave
the low-numbered factory presets alone.

Setting a group's color is therefore a four-call sequence, not one call:

1. `ColorListGet` — find a slot already holding the wanted (Hue, Sat), or take
   this group's reserved slot.
2. `ColorListSet` `{C, Hue, Sat}` — write the color into that slot.
3. `GroupListEdit` `{Name, GroupNumber, Color}` — point the group at the slot.
4. `IlluminateGroup` `{GroupNumber, Intensity}` — set brightness.

`GroupListEdit` is a **full-record upsert**: name, number and color are all
written. **Read the group first** or its name is clobbered.

### 3.4 Generation matrix

Generation is derived from the `Controller` string prefix in `ControllerName`;
there is no capability or version endpoint.

| | ZD (`luxor-`) | ZDC (`lxzdc-`) | Luxor 2 (`lxtwo-`) |
|---|---|---|---|
| Group read field names | long | short | short **[live]** |
| `ColorListGet` / `ColorListSet` | absent | present | present **[live]** |
| `ColorWheelListGet` | absent | present | present **[live]** |
| `Color` in a theme record | absent | present | present **[live]** |
| Theme slots | 26 | 26 | **40** **[live]** |
| DMX groups (`Colr` 65535) | no | — | yes, and not switchable via this API |
| `ControllerName` extras | `Controller` only | `+ConnType`, `+RSSI` | `+ConnType`, `+RSSI` **[live]** |

---

## 4. Method reference

Ordered by function. Request and response field names are exact.

### 4.1 Identity

#### `POST /ControllerName.json` **[live]**

Request `{}`. Response:

| Field | Type | Notes |
|---|---|---|
| `Status` | u16 | |
| `Controller` | string | device name; also the generation discriminator (§3.4) |
| `ConnType` | string | `"WiFi"` observed; absent on ZD |
| `RSSI` | int | meaningless on a wired link |

Cheap and side-effect-free — the firmware's own diagnostic page uses it as a
ping. Good liveness probe.

### 4.2 Groups

#### `POST /GroupListGet.json` **[live]**
Request `{}` → `Status`, `GroupList`: array of group records (§3.1).

#### `POST /GroupListAdd.json` **[firmware JS]**
`{ "Name": string, "GroupNumber": u8, "Color": u16 }` → `Status`.
Name truncated to 19. `205` if the number is taken, `202` if the name is taken.

> The firmware's own `/luxor.js` sends **`Name` + `GroupNumber` + `Color`**.
> Published descriptions elsewhere list only `GroupNumber` + `Name`; this
> generation's own client sends the color too, so it is treated as authoritative
> here.

#### `POST /GroupListEdit.json` **[firmware JS]**
`{ "Name": string, "GroupNumber": u8, "Color": u16 }` → `Status`, `StatusStr`.
**The only way to set a group's colour.** Full-record upsert — see §3.3.

#### `POST /GroupListDelete.json` **[live]**
`{ "Name": string }` → `Status`. Deletes **by name**. `201` if absent.

> **Correction, and a caution about trusting the firmware's own code.** The
> controller's diagnostic page (`/luxor.js`, §5) calls
> `GroupListtDelete.json` — with two Ts — and this document previously recorded
> that misspelling as the real method name on the strength of it.
>
> It is not. Against hardware, `GroupListtDelete.json` answers **`Status:1`**
> and the correctly spelled `GroupListDelete.json` answers `Status:0` and
> deletes the group **[live]**. The typo is a bug in the diagnostic page, whose
> delete button consequently does nothing.
>
> The lesson generalises: `/luxor.js` is an excellent source for *field
> spellings* inside request bodies, which it demonstrably gets right, but it is
> not authoritative for method names. Verify those against the device.

#### `POST /GroupListRename.json` **[community]**
`{ "OldName": string, "NewName": string }` → `Status`. `202` if taken.

#### `POST /GroupListReorder.json` **[community]**
`{ "GroupNumbers": [u8] }` → `Status`. Must list every existing group exactly
once, else `201`. Presentational only (§3.1).

#### `POST /GroupListClear.json` **[community]**
`{}` → `Status`, `GroupList`. **Destructive — wipes every group.** Returns the
now-empty list.

### 4.3 Themes

#### `POST /ThemeListGet.json` **[live]**
`{}` → `Status`, `Restricted` (int), `ThemeList`: array of
`{ Name, ThemeIndex, OnOff }`.

#### `POST /GetValidThemes.json` **[live]**
`{}` → `Status`, `ThemeIndexes`: array of populated indexes. Use this instead of
probing all 40 slots.

#### `POST /ThemeGet.json` **[live]**
`{ "ThemeIndex": u8 }` → `Status`, `Groups`: array of
`{ GroupNumber, Intensity, Color }` — **long field spellings even on Luxor 2**.
`251` for an index ≥ capacity or a missing `ThemeIndex`.

#### `POST /ThemeSet.json` **[community]**
`{ "ThemeIndex": u8, "Groups": [{GroupNumber, Intensity, Color}] }` → `Status`.
Redefines a theme wholesale. **This is the only durable write in the protocol**
— see §6.1.

#### `POST /ThemeClear.json` **[community]**
`{ "ThemeIndex": u8 }` → `Status`. Empties the group list, keeps the slot.

#### `POST /ThemeListAdd.json` **[community]**
`{ "ThemeIndex": u8, "Name": string }` → `Status`.

#### `POST /ThemeListDelete.json` **[community]**
`{ "Name": string }` → `Status`. `102` when restricted, `201` if absent.

#### `POST /ThemeListRename.json` **[community]**
`{ "OldName": string, "NewName": string }` → `Status`.

#### `POST /ThemeListReorder.json` **[community]**
`{ "ThemeIndexes": [u8] }` → `Status`. All indexes exactly once.

#### `POST /ThemeListClear.json` **[community]**
`{}` → `Status`. **Destructive.**

### 4.4 Illumination

#### `POST /IlluminateGroup.json` **[firmware JS]**
`{ "GroupNumber": u8, "Intensity": u8 }` → `Status`. Intensity 0–100; `0` is off.

#### `POST /IlluminateTheme.json` **[firmware JS]**
`{ "ThemeIndex": u8, "OnOff": u8 }` → `Status`. `OnOff = 0` drives intensities to
zero; non-zero applies the intensities stored in the theme.

> The firmware's JS sends `ThemeIndex` as a **string** (straight from a DOM value)
> and `OnOff` as an int. The controller accepts a numeric `ThemeIndex` too
> **[live]**.

#### `POST /IlluminateAll.json` **[live]**
`{}` → `Status`. **Illuminates everything to 75 %, not 100 %.** Do not present
this as "all on, full brightness".

It also **clears the colour assignment**: every group's `Colr` is reset to `0`
**[live]**. Observed directly — a group sitting at `Colr:5` read back as
`Colr:0` immediately after an `IlluminateAll`, with no other command in
between. Contrast `ExtinguishAll`, which zeroes intensity but *preserves*
`Colr`. So this is not a general side effect of the broadcast commands, and a
client that uses `IlluminateAll` as "all on" will silently discard the
installation's colour state.

Note also that this is a true **broadcast**: it reaches fixtures that are not
assigned to any group, which group-addressed commands do not (§3.1). On an
unprogrammed system `IlluminateAll` and `ExtinguishAll` may be the *only*
commands that do anything at all.

#### `POST /ExtinguishAll.json` **[community]**
`{}` → `Status`. Sets all groups to 0, toggles all themes off, and exits
`FlashLights` mode. The clean reset.

### 4.5 Color

#### `POST /ColorListGet.json` **[live]**
`{}` → `Status`, `ListSize` (250), `ColorList`: array of `{ C, Hue, Sat }`,
populated slots only.

#### `POST /ColorListSet.json` **[firmware JS]**
`{ "C": u8 (1–250), "Hue": u16 (0–359), "Sat": u8 (0–100) }` → `Status`,
`StatusStr`. `151` if out of range.

#### `POST /ColorWheelListGet.json` **[live]**
`{}` → `Status`, `ListSize` (10), `CWList`. Entry structure **unknown** — empty
on an unprogrammed controller.

### 4.6 Commissioning

#### `POST /FlashLights.json` **[firmware JS]**
`{ "OnOff": u8 }` → `Status`. Enters/leaves the fixture-assignment mode.

> While this mode is active, **fixtures are lit but `GroupListGet` does not
> reflect it** **[community]** — a poller reads stale values for the duration.
> `ExtinguishAll` exits the mode.

#### `POST /AssignLight.json` **[community]**
`{ "SerialNumber": int, "GroupNumber": u8 }` → `Status`. Assigns a fixture to a
group. Serial numbers come from the assignment tool (§1.5), not from this API;
may only work inside `FlashLights` mode.

### 4.7 Schedules and the clock

**This subsystem is documented nowhere else.** Every published account of this
protocol — and this project's own first probe — reported that scheduling was
unreachable over the network. See §6.1 for how that conclusion was reached and
why it was wrong.

The methods are **verb-first**, the same convention as `GetValidThemes`:

#### `POST /GetSchedule.json` **[live]**

Request `{ "Program": u8 }` → the program's full definition.

The key is `Program`, not `Schedule`, `Index` or `ScheduleIndex`; all of those
answer `101`. Finding the right key took sixteen guesses, which is worth knowing
if another argument-taking method ever turns up.

| Field | Type | Notes |
|---|---|---|
| `Status` | u16 | `101` for a missing or out-of-range `Program` |
| `Program` | u8 | echoed back |
| `StartDate` | string | `"none"` when unset; a seasonal start bound |
| `EndDate` | string | `"none"` when unset |
| `Exclusive` | int | flag; semantics unconfirmed |
| `Days` | array of 7 ints | per-weekday enable mask, `0`/`1` |
| `Entries` | int | count of `Schedule` |
| `Schedule` | array | the entries, below |

Each `Schedule` entry:

| Field | Type | Notes |
|---|---|---|
| `Type` | u8 | **`1`** fixed time, **`2`** sunrise-relative, **`3`** sunset-relative |
| `TimeOrOffset` | string | `"HH:MM"` for `Type 1`; `"+HH:MM"` / `"-HH:MM"` for `Type 2`/`3`. One field, two forms, disambiguated by `Type` |
| `GroupOrTheme` | u8 | `0` = the group namespace, `1` = the theme namespace |
| `Number` | u8 | member of that namespace; **`255` with groups means every group** |
| `Color` | u16 | as §3.3 |
| `Intensity` | u8 | 0–100 |

**Capacity is 26 programs, `Program` 0..=25** **[live]**, measured by bisection;
26 and above answer `101`. That is the same count as the ZD/ZDC theme table,
which is probably not a coincidence. Note that FX Luminaire's own documentation
describes only **seven** programs, "A" through "G" — the wire protocol exposes
considerably more slots than the facepack UI labels. Programs 0–6 are presumably
A–G.

Reading a program that exists but is unconfigured returns `Status:0` with
`Entries: 0` and an empty `Schedule`, exactly as an empty theme slot does.

#### `POST /GetScheduleList.json` **[live]**

`{}` → `Status`, `ListSize`, `ScheduleList`: one header per **configured**
program — `ProgramIndex`, `StartDate`, `EndDate`, `Exclusive`, `Days`, but *not*
its entries. Use it to avoid walking all 26 slots, the same way
`GetValidThemes` avoids walking 40 theme slots.

#### `POST /GetTimeDate.json` **[live]**

`{}` → the controller's clock and its computed astronomic times:

| Field | Type | Notes |
|---|---|---|
| `Date` | string | `MM/DD/YYYY`, controller-local |
| `Time` | string | `HH:MM:SS`, controller-local |
| `DST` | int | 1 when daylight saving is in effect |
| `Auto` | int | 1 when the controller manages DST itself |
| `UTCOffset` | float | hours east of UTC, three decimal places on the wire, so half-hour zones work |
| `Sunrise` | string | `HH:MM`, computed from the controller's configured location |
| `Sunset` | string | `HH:MM` |

`Sunrise` and `Sunset` are the controller's own astronomic calculation — the
same numbers its `Type 2`/`Type 3` schedule entries are relative to. There is no
method that exposes the latitude/longitude they derive from.

#### `POST /SetSchedule.json` **[partially live]**

Exists: an empty body answers `243`, not `1` **[live]**. The **request shape has
not been confirmed** — it is inferred to mirror `GetSchedule`'s response field
for field, which is how every other Get/Set pair in this protocol behaves:

```json
{ "Program": 3, "StartDate": "none", "EndDate": "none", "Exclusive": 0,
  "Days": [1,1,1,1,1,1,1], "Entries": 1,
  "Schedule": [ {"Type":3, "TimeOrOffset":"-00:30", "GroupOrTheme":0,
                 "Number":255, "Color":0, "Intensity":100} ] }
```

It was deliberately **not** fired at hardware: a wrong guess rewrites the
schedule that actually runs a real lighting installation. `luxord` gates it
behind `controller.allow_destructive` for that reason. Confirm it with a capture
of the official app before trusting it.

#### `POST /ClearSchedule.json` **[partially live]**

Exists: an empty body answers **`244`**, an undocumented status code
**[live]**. Takes `{ "Program": u8 }` by inference. Same gating as
`SetSchedule`.

#### There is no method that sets the clock

Probed and absent **[live]**: `SetTimeDate`, `SetTime`, `SetDate`, `SetClock`,
`SetDateTime`, `SyncTime`, `SetTimeZone`, `SetAuto`, `SetDst`, `SetUTCOffset`,
`SetLocation`, `TimeSet`, `DateSet`, `TimeDateSet`, `SetControllerTime`,
`SetTimeAndDate` — every one answers `Status:1`.

So the clock is readable and not writable. The schedule is relative to that
clock, which makes drift a real operational concern with no network remedy: it
has to be corrected at the facepack. A client's best move is to *measure* the
drift and say so — `luxord` exports
`luxor_clock_skew_seconds` for exactly this.

---

## 5. The embedded web assets

`GET /` serves a gzip-encoded factory diagnostic page; `GET /luxor.js` serves its
5,382-byte script **[live]**. The script is a primary source: it contains the
exact request-field spellings for 11 methods, and it is where
`GroupListAdd`'s `Color` field was discovered. It is also where this document
picked up a method name that does not exist, so read it for field spellings and
verify method names against the device. It is worth re-reading after any firmware update — it is the only
machine-readable description of the API the controller itself ships.

Methods referenced by `/luxor.js`: `ControllerName`, `GroupListGet`,
`GroupListAdd`, `GroupListEdit`, `GroupListtDelete`, `ColorListGet`,
`ColorListSet`, `GetValidThemes`, `IlluminateGroup`, `IlluminateTheme`,
`FlashLights`.

Ten of those eleven are real. **`GroupListtDelete` is not** — it answers
`Status:1`, and the real method is `GroupListDelete` (§4.2). Treat this page as
authoritative for request *field names* and merely suggestive for method
names.

The page issues its requests with `XMLHttpRequest.send(jsonString)` and sets **no
`Content-Type`** — which is how we know the controller ignores the header.

---

## 6. Findings about absence

Documented as deliberately as the positive ones: each cost real probing effort,
and each would otherwise be re-litigated by the next implementer. §6.1 is here
because it *was* a negative finding, in this document, until it was disproved —
and the way it was wrong is more instructive than the result.

### 6.1 The scheduling subsystem that every source says does not exist

It exists. It is documented in §4.7. This section records how it came to be
believed otherwise, because the same mistake is easy to repeat and the
methodology lesson generalises.

The controller has a full astronomic time clock: programs with sunrise/sunset
offsets, a per-weekday mask and seasonal date bounds. FX Luminaire's own
documentation describes seven of them, "A" through "G". The question was always
whether the network exposed any of it.

**What the published work concluded.** Three independent community projects
report no scheduling surface, and their reasoning is sound as far as it goes:
dictionary-probe a list of plausible names, treat `Status:1` ("unknown method")
as absent. Everything they tried came back `1`.

**This project's first pass agreed with them.** 48 candidate names, every one
`Status:1`:

```
FirmwareVersion            ControllerFirmwareVersion  VersionGet
SoftwareVersionGet         GroupListGetSize           ColorListGetSize
ThemeListGetSize           AssignmentListGet          AssignmentGet
LightSourceGet             LightListGet               ZoneListGet
RoomListGet                SceneListGet               ScheduleListGet
SchedulerGet               ScheduleGet                TimerListGet
TimerGet                   EventListGet               EventGet
AstronomicGet              SunriseSunsetGet           DaylightGet
TimeGet                    DateTimeGet                ControllerTimeGet
SystemTimeGet              ClockGet                   TimeZoneGet
SettingsGet                ControllerSettingsGet      SystemSettingsGet
ConfigGet                  StatusGet                  ControllerStatusGet
SystemStatusGet            DiagnosticsGet             WiFiSettingsGet
NetworkSettingsGet         PasswordGet                RestrictedGet
GroupGet                   ColorGet                   SystemGet
SystemListGet              ControllerInfo             ControllerConfig
```

Every one of those negatives is *correct*. They are also all the same guess.

**Three errors, compounding.**

1. **A naming assumption.** Every known method at the time ended in its verb —
   `GroupListGet`, `ColorListSet`, `ThemeListGet` — so the candidates were all
   `<noun>Get`. But the API is not consistent: `GetValidThemes` is verb-first,
   and that was sitting in plain sight in the controller's own
   `/luxor.js` (§5). The scheduling methods follow the verb-first form:
   **`GetSchedule`**, **`GetScheduleList`**, **`GetTimeDate`**. `ScheduleGet`
   really is unknown; `GetSchedule` is not.

2. **Treating a non-zero status as absence.** `GetSchedule` requires a
   `Program` key. A probe sends `{}`, so it answers `101` — "unparseable
   request" — which a probe scanning for `Status == 0` discards as readily as a
   `1`. The signal was there on the very first run; the filter threw it away.
   **`1` means absent. Anything else means present.**

3. **A safety guard that was too crude.** The first version of
   `luxor-probe` refused candidates *containing* a mutating verb as a substring,
   which silently dropped `GetSettings`, `SetupGet`, `AssignmentGet` and five
   others, because "Settings" contains "Set". It now matches CamelCase tokens.
   (Those eight turned out to be genuinely absent, but they were excluded by
   accident rather than by evidence, which is the part that matters.)

**What it changes.** Schedules can be read in full, and written subject to the
caveat in §4.7. The clock, DST state, UTC offset and the controller's own
sunrise/sunset calculation can all be read. What remains true is the part that
actually constrains a client:

- **The clock cannot be set over the network.** Sixteen candidate names probed,
  all absent (§4.7). Drift is fixed at the facepack.
- **The facepack's programs still overwrite live API changes.** When a program
  fires it reapplies theme-stored intensities, reverting anything set with
  `IlluminateGroup`. Durability still means writing the theme a program
  invokes — `ThemeSet` — and that is still the only reliably confirmed
  persistence path.

So the original operational advice survives; only the claim of
non-existence was wrong.

### 6.2 There is no way to read the firmware version

No version method exists (see the probe list). Firmware version is visible only
on the facepack LCD and in the official app's Controller Details screen. Clients
must **feature-detect** via `Status:1` and derive generation from the
`Controller` name prefix.

This matters because API behaviour is *not* guaranteed stable across firmware:
breakage after facepack updates has been reported, with no published resolution.

### 6.3 There is no fixture inventory

38 candidate method names were probed across both of this API's naming
conventions — `AssignmentListGet`, `AssignmentGet`, `LightListGet`,
`GetLights`, `FixtureListGet`, `GetFixtures`, `LightSourceListGet`,
`SerialNumberListGet`, `GetInventory`, `LightCountGet`, plus load and wattage
variants. **Every one answers `Status:1`** **[live]**.

This is not an oversight in the API. Fixture-to-group assignment is stored *in
each fixture* (§1.5), so the controller genuinely does not know what is
connected to it, how many there are, or what they are capable of. It knows
only the group *names* someone typed into it.

The practical consequences for a client:

- You cannot discover fixtures, count them, or read their serial numbers.
- You cannot determine which groups actually address anything. A group with no
  assigned fixtures reads back normally and accepts every command with
  `Status:0`.
- You cannot determine which fixtures have colour boards (§3.3), so colour
  capability has to be declared in configuration.
- An installation that has never been assigned looks, over the API, exactly
  like a working one.

### 6.4 Open questions

- **`SetSchedule`'s and `ClearSchedule`'s request shapes.** Both exist; both are
  inferred from the read shape (§4.7). This is the highest-value thing a capture
  of the official app would settle.
- **Which weekday `Days[0]` is.** The only system observed had all seven set, so
  there was nothing to correlate against. Until a capture settles it, the mask
  must be carried through positionally and never relabelled.
- **What `Exclusive` does.** The flag round-trips; its behaviour is unverified.
- **`StartDate`/`EndDate` format.** Only `"none"` has been observed. The field
  is a seasonal bound, but no set value has been seen, so no format is assumed.
- The entry structure of `ColorWheelListGet`'s `CWList`.
- Whether the latitude/longitude behind `Sunrise`/`Sunset` is readable at all.
  No method found; the computed times are the only window onto it.
- Whether `AssignLight` requires `FlashLights` mode.
- Whether the sunrise/sunset offset granularity is ±1 min or ±15 min (sources
  disagree; likely a firmware difference). The wire format carries minutes, so
  any restriction is in the facepack UI rather than the protocol.
- **One unexplained dropped command.** An `ExtinguishAll` answered `Status:0`
  and did not take effect, 26 seconds after the previous fixture command — far
  outside the 1 s window, so the documented silent-drop rule does not explain
  it. A direct call moments later worked, and a timestamped reproduction with
  the same command pair 3 s apart worked. Observed once, not reproduced, cause
  unknown. If the drop window turns out to be longer or differently measured
  than §1.3 claims, this is the evidence that will point at it.
- Whether a controller password (`Restricted`) changes the authentication story
  at all, or only gates theme edits.
- Whether other verb-first methods remain unfound. `GetSchedule` was found by
  guessing one; the convention is now known, and a systematic verb-first sweep
  of ~40 nouns turned up nothing further, but absence of evidence here has
  already been wrong once.

---

## 7. Validation values

Captured from a live Luxor 2 controller, firmware unknown (§6.2), an essentially
unprogrammed system: one group, one empty theme. Reproduced verbatim — these are
the fixtures the golden tests are built from.

```
POST /ControllerName.json      {}
  { "Status":0, "Controller":"lxtwo-<serial>", "ConnType":"WiFi", "RSSI":53 }

POST /GroupListGet.json        {}
  { "Status":0, "GroupList": [ {"Name":"Group 1", "Grp":1, "Inten":100, "Colr":0 }] }

POST /ThemeListGet.json        {}
  { "Status":0, "Restricted":0, "ThemeList": [ {"Name":"New", "ThemeIndex":0, "OnOff":0 }] }

POST /GetValidThemes.json      {}
  { "Status":0, "ThemeIndexes": [ 0 ] }

POST /ThemeGet.json            {"ThemeIndex":0}
  { "Status":0, "Groups": [ {"GroupNumber":1, "Intensity":100, "Color":4 }] }

POST /ThemeGet.json            {"ThemeIndex":1}
  { "Status":0, "Groups": [] }

POST /ThemeGet.json            {"ThemeIndex":40}
  { "Status":251, "Groups": [] }

POST /ThemeGet.json            {}
  { "Status":251, "Groups": [] }

POST /ColorListGet.json        {}
  { "Status":0, "ListSize":250, "ColorList": [ {"C":1, "Hue":43, "Sat":38 },
    { "C":2, "Hue":35, "Sat":21 }, { "C":3, "Hue":180, "Sat":0 },
    { "C":4, "Hue":0, "Sat":100 }, { "C":5, "Hue":120, "Sat":100 },
    { "C":6, "Hue":235, "Sat":100 }, { "C":7, "Hue":0, "Sat":25 },
    { "C":8, "Hue":120, "Sat":25 }, { "C":9, "Hue":200, "Sat":25 },
    { "C":10, "Hue":275, "Sat":25 }] }

POST /ColorWheelListGet.json   {}
  { "Status":0, "ListSize":10, "CWList": [] }

POST /AnyUnknownMethod.json    {}
  { "Status":1 }

POST /GetSchedule.json         {"Program":0}
  { "Status":0, "Program":0, "StartDate":"none", "EndDate":"none",
    "Exclusive":0, "Days": [ 1, 1, 1, 1, 1, 1, 1 ], "Entries":4, "Schedule": [
    {"Type":3, "TimeOrOffset":"-00:30", "GroupOrTheme":0, "Number":255, "Color":0, "Intensity":100 },
    { "Type":1, "TimeOrOffset":"00:00", "GroupOrTheme":0, "Number":255, "Color":0, "Intensity":0 },
    { "Type":1, "TimeOrOffset":"05:00", "GroupOrTheme":0, "Number":255, "Color":0, "Intensity":75 },
    { "Type":2, "TimeOrOffset":"+00:30", "GroupOrTheme":0, "Number":255, "Color":0, "Intensity":0 }] }

POST /GetSchedule.json         {"Program":1}
  { "Status":0, "Program":1, "StartDate":"none", "EndDate":"none",
    "Exclusive":0, "Days": [ 1, 1, 1, 1, 1, 1, 1 ], "Entries":0, "Schedule": [] }

POST /GetSchedule.json         {}
  { "Status":101 }

POST /GetSchedule.json         {"Program":26}
  { "Status":101 }

POST /GetScheduleList.json     {}
  { "Status":0, "ListSize":1, "ScheduleList": [ {"ProgramIndex":0,
    "StartDate":"none", "EndDate":"none", "Exclusive":0,
    "Days": [ 1, 1, 1, 1, 1, 1, 1 ] }] }

POST /GetTimeDate.json         {}
  { "Status":0, "Date":"11/28/2026", "Time":"17:28:34", "DST":1, "Auto":1,
    "UTCOffset":-8.000, "Sunrise":"06:29", "Sunset":"16:43" }

POST /SetSchedule.json         {}
  { "Status":243 }

POST /ClearSchedule.json       {}
  { "Status":244 }
```

The factory program 0 above is worth reading as prose, because it is what the
installation actually does: **on at 100% half an hour before sunset; off at
midnight; on again at 05:00 at 75%; off half an hour after sunrise** — every
day, all groups.

Notable formatting quirks of the real encoder, which a tolerant parser must
accept and a simulator should reproduce: a space after the opening brace, no
space after the `:` in `"Status":0`, and an inconsistent space before nested
objects in arrays.

Theme-capacity sweep: `ThemeGet` for `ThemeIndex` 0–39 → `Status:0`; 40–44 →
`Status:251`. **Capacity is 40.**

Program-capacity sweep: `GetSchedule` for `Program` 0–25 → `Status:0`; 26–32 →
`Status:101`. **Capacity is 26.** Measured by bisection — an initial sweep that
sampled 0–20 and then jumped to 31 concluded 31 slots, and a differential test
against the simulator caught it. Sample the boundary, don't stride over it.

Clock reading taken when the host's clock read `2026-11-29 01:28:35 UTC`
(`17:28:35` at UTC-8): the controller reported `17:28:34`, a **one-second**
skew. The controller's clock was accurate.

---

## Appendix A — constants quick reference

| Constant | Value |
|---|---|
| Port | 80 |
| Path form | `/<MethodName>.json`, POST, suffix-matched |
| Max groups | 250 |
| Group number range | 1–250 |
| Intensity range | 0–100 |
| Max name length | **18** (silently truncated) |
| Theme slots — Luxor 2 | 40 (`ThemeIndex` 0–39) |
| Theme slots — ZD / ZDC | 26 |
| Palette slots | 250 (`C` 1–250) |
| Hue range | 0–359 |
| Saturation range | 0–100 |
| Empty palette slot sentinel | Hue 360, Sat 100 |
| Color wheels | 10 (`Colr` 251–260) |
| DMX group marker | `Colr` 65535 |
| `IlluminateAll` intensity | **75 %** |
| Schedule programs | **26** (`Program` 0..=25); facepack labels only A–G |
| Schedule entry triggers | `1` fixed time, `2` sunrise-relative, `3` sunset-relative |
| Schedule target "every group" | `GroupOrTheme` 0 with `Number` **255** |
| Schedule day mask | 7 flags, weekday ordering **unconfirmed** |
| Clock | readable (`GetTimeDate`); **not settable over the network** |
| Min spacing, fixture-pushing commands | 1 s |
| Typical latency | 80–250 ms |
| Suggested timeout | 3 s |

## Provenance

Live observation against a Luxor 2 controller, plus the controller's own
`/luxor.js`, are the primary sources for everything marked **[live]** and
**[firmware JS]**. Items marked **[community]** are inherited from independent
reverse-engineering work — principally scottlamb/luxor (Go, the original ZD
effort), wmbest2/hass-luxor-fx (the fullest written protocol description and the
probe-tool technique), dcramer/luxor-openapi (machine-readable schemas),
tagyoureit/homebridge-luxor and Insastephan/hass-luxor (slot-reservation and
pacing behaviour observed in production) — and from FX Luminaire's own product
documentation for feature semantics and limits. None of those sources documents
the suffix dispatch, the missing `Content-Length`, the 40-slot theme capacity,
the `GroupListAdd` colour field, the 18-character name limit, status
code `244`, or — most substantially — **the entire scheduling and clock
subsystem in §4.7**, which all of them report as non-existent.

Everything marked **[live]** in this document can be re-derived with
`just probe <controller>` and the recipe in §7. The simulator in
`src/sim.rs` reproduces every response in §7 byte for byte, and was verified
against the live controller by differential test: 30 requests, 29 identical,
the one difference being the Wi-Fi RSSI changing between the two reads.

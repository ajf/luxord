# Capturing the official Luxor app

The controller's API is reachable directly, so most of it can be mapped with
`curl` (and was — see `docs/luxor-protocol.md` "Validation values"). Capture
exists for the part `curl` cannot reach: **what the official app does that we
don't know to ask about.** In particular whether it touches programs,
schedules, the clock, or fixture assignment over the LAN at all — the open
questions in protocol §6.

No container, nothing installed: `mitmproxy` is run straight out of nixpkgs.

## Why WireGuard mode

Phone and controller are usually on the same subnet, so their traffic is a
single L2 hop and never passes a router you can tap. WireGuard mode sidesteps
that: mitmproxy stands up a userspace WireGuard endpoint, the phone joins it,
and every packet the phone sends arrives at mitmproxy regardless of destination.

Compared with the alternatives:

- **No CA certificate to install** — the protocol is plaintext HTTP.
- **No router or switch configuration**, no ARP spoofing, nothing to undo but
  switching the VPN off.
- **No root** — the WireGuard listener is a high UDP port in userspace.

The cost: broadcast and multicast do not cross the tunnel, so **mDNS discovery
will not work while it is active**. Add the controller by IP in the app first.

## Session

1. Start the capture (see `just capture`). mitmweb prints a WireGuard
   configuration and a QR code, and serves its UI on `127.0.0.1:8081`.

2. On the phone: WireGuard app → **+** → *Create from QR code* → scan →
   activate.

3. In the Luxor app, make sure the controller is reachable. Discovery-by-browse
   fails inside the tunnel; use the app's manual-IP entry
   ("Luxor App — Manual Configuration") with the controller's address.

4. Drive the app. Cover the ordinary paths, then deliberately the ones no public
   implementation documents:

   - [ ] groups: create, rename, reorder, delete, set intensity
   - [ ] colors: create a palette entry, assign it to a group, use a color wheel
   - [ ] themes: create, add groups to one, rename, activate, delete
   - [ ] **Programs / schedule screens — change a program, add an event**
   - [ ] **set the controller clock / timezone / location, if the app offers it**
   - [ ] assign a fixture (needs the LAM dongle)
   - [ ] Controller Details / setup / diagnostics screens
   - [ ] set and clear a controller password (flips `Restricted`)

   Items 4 and 5 are the whole reason for the session. If the app cannot do them
   over the LAN, the capture proves it and protocol §6.1 stands.

5. Deactivate the tunnel on the phone. Stop mitmproxy with `q`.

6. `just capture-report` — regenerates `docs/observed-endpoints.json` from the
   saved flows.

## Reading the result

`docs/observed-endpoints.json` lists every `*.json` endpoint the app called, with
the union of request/response field names and inferred types, the distinct
`Status` values seen, and a sample exchange.

Then diff it against the spec:

- an endpoint present here and absent from `docs/luxor-protocol.md` → **new
  finding**, add it;
- a field here that the spec types differently → the spec is wrong;
- anything the spec marks `[community]` that appears here → promote it to
  `[live]`;
- `non_protocol_paths` catches anything that is *not* `/<Method>.json` — a cloud
  call, a firmware fetch, telemetry.

## If the app bypasses the tunnel

Some apps ignore VPN routes for link-local destinations. If the capture comes up
empty:

- **UniFi port mirror** on the uplink of the AP the phone is associated with,
  into `tcpdump -i <iface> -s0 -w session.pcap 'host <controller>'`. Clean, but
  needs controller access and catches only that AP.
- **On-link ARP spoof** from a host on the same subnet, redirecting the phone's
  traffic for the controller. Effective and needs nothing from the switch, but it
  is invasive and disrupts the phone's connectivity if it goes wrong. Last
  resort.

Either fallback also captures the mDNS discovery exchange, which WireGuard mode
cannot.

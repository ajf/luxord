# luxord

A bridge for FX Luminaire **Luxor** landscape lighting controllers (ZD, ZDC,
Luxor 2): Home Assistant over MQTT, a Prometheus exporter, and the protocol
tooling used to reverse-engineer the thing in the first place.

Groups appear in Home Assistant as lights with brightness and colour, themes as
a selector and as scenes, and the controller's schedule programs and clock as
diagnostic sensors. Group, theme and palette configuration is reachable too,
over a documented MQTT command topic.

Docs:

- `docs/luxor-protocol.md` — the wire protocol, clean-room and validated against
  live hardware. Includes the scheduling and clock subsystem that no other
  implementation documents, and the story of how everyone (including this
  project) first concluded it did not exist.
- `docs/design.md` — the implementation contract.
- `capture/README.md` — capturing the official app with mitmproxy, for the
  questions hardware probing cannot answer.

Test without hardware: `just sim` serves a simulated controller that reproduces
the real firmware's responses byte for byte, including its quirks; point
`controller.address` at it and run the real daemon.

Map a controller's methods: `just probe <host>` — read-only, and it refuses
mutating method names.

License: GPL-3.0-or-later.

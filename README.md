<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <img src="assets/logo.svg" alt="luxord" width="250" height="90">
  </picture>
</p>

<p align="center">Connect your Luxor FX Luminaire lighting controller to Home Assistant</p>

<p align="center">
  <a href="https://github.com/ajf/luxord/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/ajf/luxord/ci.yml?branch=main&style=flat-square&label=ci" alt="CI status"></a>
  <a href="https://github.com/ajf/luxord/releases"><img src="https://img.shields.io/github/v/release/ajf/luxord?style=flat-square&label=release&cacheSeconds=3600" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue?style=flat-square" alt="License: GPL-3.0-or-later"></a>
</p>

## Features

- Every lighting group becomes a Home Assistant light
- Full colour and animated colour wheels on ZDC fixtures
- Use FX Luminaire themes as scenes
- Integrates with Home Assistant's native MQTT integration
- Clean-room protocol spec, validated against real hardware

## Installation

### Container

    podman pull ghcr.io/ajf/luxord:latest      # or docker
    podman run --rm \
      -v /etc/luxord/config.toml:/etc/luxord/config.toml:ro \
      -p 9128:9128 \
      ghcr.io/ajf/luxord:latest

Or build it yourself:

    podman build -t luxord -f packaging/Containerfile .

### systemd

`packaging/luxord.container` is a Podman Quadlet; drop it in
`/etc/containers/systemd/`.

### From source

    cargo build --release      # target/release/luxord

## Tested hardware

- **Controller** — FX Luminaire Luxor 2 (ZDTWO) over Wi-Fi
- **Fixtures** — 38 ZDC colour fixtures across 37 groups

ZD and ZDC controllers spell the same JSON fields differently. luxord reads
both, but only Luxor 2 has been tested against real hardware.

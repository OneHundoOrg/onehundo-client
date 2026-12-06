# OneHundo Client

The public, MIT OR Apache-2.0 local daemon (`onehundod`), native desktop app (`onehundo-desktop`), game integrations, Plane A/B evaluators, Plane C importers and shipped `.onehundo` packs.

The current packaged client is **Linux x86_64 AppImage only**. Windows and macOS builds are not available. The source has a Windows named-pipe availability stub, not a working Windows daemon transport. Public bug reports belong in [GitHub Issues](https://github.com/OneHundoOrg/onehundo-client/issues); protocol and ecosystem discussion belongs in [onehundo-protocol Discussions](https://github.com/OneHundoOrg/onehundo-protocol/discussions).

## Build and verify

The client consumes the adjacent `../onehundo-protocol` repository; its C examples use that repository's public header.

```bash
cargo check --offline --all-targets
cargo build --offline --bins
cargo test --offline
bash scripts/package-linux.sh
```

The AppImage needs the glibc it was built against, or newer, so release builds are made in a Debian 12 container (`package-linux.sh` refuses a binary that needs more than `MAX_GLIBC`, 2.39 by default; the container build needs 2.35):

```bash
podman run --rm --security-opt label=disable -v "$PWD":/src -w /src -v onehundo-cargo:/usr/local/cargo/registry \
  -v onehundo-target:/target -e CARGO_TARGET_DIR=/target -e APPIMAGE_EXTRACT_AND_RUN=1 \
  docker.io/library/rust:1.99-bookworm bash -c 'cargo fetch --locked && bash scripts/package-linux.sh'
```

To pin the AppImage tool and runtime as CI does (`.github/workflows/release.yml`), mount them and set `APPIMAGETOOL` and `APPIMAGE_RUNTIME_FILE`.

The 28 shipped packs are in [`packs/`](packs/). Integration source and examples are in [`integrations/`](integrations/); the implementation and test map is in the workspace [`PLAN.md`](../PLAN.md).

## Running it

On Linux the AppImage runs the daemon itself, so there is no service to install: start it, and turn on **Launch at login** in its tray menu. Starting a newer AppImage replaces an older daemon that still runs. If you installed `onehundod.service` from an earlier checkout, remove it:

```bash
systemctl --user disable --now onehundod.service
rm ~/.config/systemd/user/onehundod.service && systemctl --user daemon-reload
```

## Local only, no account

`onehundod` evaluates packs and records unlocks on your machine with no login. It sends nothing until you sign in to sync. `onehundod --offline` turns off cloud sync and every other outbound request, even when a platform URL or credentials are saved.

## Launchers

Launchers talk to the daemon over loopback (`127.0.0.1:19850`):

- `POST /v1/launchers/report`: a game started or stopped (`recomp_game_id`, `canonical_game_id`, `app_id`, `executable`, `save_dir`).
- `GET /v1/launchers/status`: what launchers have reported.
- `GET /v1/launchers/achievements`: read-only achievement list for one game, with local unlock state, for an in-launcher overlay.

A build tool can instead place `onehundo.sidecar.json` beside the game binary. On Linux the daemon finds it while scanning running processes and watches its `save_dir`, so the game is recognised however it is started. The format is `schemas/pack/sidecar.schema.json` in `onehundo-protocol`; the guide is [`docs/integrations/launchers.md`](../onehundo-protocol/docs/integrations/launchers.md).

## Rules

Follow workspace [`AGENTS.md`](../AGENTS.md) for shared engineering and security invariants and [`DESIGN.md`](../DESIGN.md) for product-facing copy and visual rules. Never commit ROMs, BIOSes, dumps, keys or game assets.

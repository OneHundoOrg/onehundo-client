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

The 28 shipped packs are in [`packs/`](packs/). Integration source and examples are in [`integrations/`](integrations/); the implementation and test map is in the workspace [`PLAN.md`](../PLAN.md).

## Rules

Follow workspace [`AGENTS.md`](../AGENTS.md) for shared engineering and security invariants and [`DESIGN.md`](../DESIGN.md) for product-facing copy and visual rules. Never commit ROMs, BIOSes, dumps, keys or game assets.

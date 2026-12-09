# Agent instructions: `onehundo-client`

The OneHundo guidance lives in the workspace root, one level above this repository:

- [`../AGENTS.md`](../AGENTS.md): engineering, security and data rules for all three repos
- [`../DESIGN.md`](../DESIGN.md): design system, including the native desktop app, tray, notifications (§15) and `/desktop-auth` (§16)
- [`../PLAN.md`](../PLAN.md): verified current state, known gaps and roadmap

If you only have this repository, these rules are the minimum:

- Consume `onehundo-protocol` contracts (header via `-I../onehundo-protocol/include`); never fork or redefine them here.
- Game-side calls never block or crash when `onehundod` is offline. Commit to SQLite (WAL, `synchronous = FULL`) before `EVENT_ACK`; dedupe on `(producer_id, session_id, sequence_number)`.
- `SPECTATOR` never mutates progression; fair-play violations downgrade to `LOCAL`/`UNVERIFIED`, never delete progress.
- Plane C importers (`daemon/observation/external-importers/`) never call `daemon/evaluation/` (`tests/plane_c_isolation.rs`); missing timestamps stay `NULL`.
- The `127.0.0.1:19850` API rejects non-loopback `Host` and foreign `Origin`; socket and `credentials.json` are `0600`; never log keys or tokens.
- One daemon per user (`flock` on `$XDG_RUNTIME_DIR/onehundod.lock`). Tests must not touch the real user's saves or leave a `onehundod` running.
- Pack and notification titles are clean canonical game titles; runtimes go in `pack_id`, matchers and provenance. No ROMs, BIOSes or game assets.
- No new crate without the owner's yes.
- Keep `[profile.dev] debug = "line-tables-only"`; delete `target/debug` after toolchain or `Cargo.lock` changes and releases (each `tests/*.rs` is a full-crate executable; old ones are never removed). See `../AGENTS.md` §8, build-output hygiene.

## Verify

```bash
cargo check --offline --all-targets
cargo build --offline --bins && cargo test --offline
bash scripts/package-linux.sh   # in the Debian 12 container (README.md): dist/ (ignored by git). Releases: the v* tag builds it, the owner signs that file
gcc -std=c99 -pedantic -Wall -Wextra -Werror -I../onehundo-protocol/include -fsyntax-only \
  integrations/emulators/plane_a_emulator_harness.c \
  integrations/static-recompilations/plane_a_recomp_harness.c \
  integrations/native-ports/bbport/bbport_live_demo.c \
  integrations/native-ports/quick/plane_b_smoke.c
gcc -std=c99 -pedantic -Wall -Wextra -Werror -I../onehundo-protocol/include -x c -fsyntax-only \
  integrations/native-ports/quick/onehundo_quick.h
```

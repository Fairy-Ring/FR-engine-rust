# Attribution and Provenance Notice

**Fairy Ring (`FR-engine-rust`)** is a revision-377 RuneScape 2 server, game engine, and cache packer written in Rust.

## Upstream Attribution

1. **RustCityRS / `rs-majula`** (MIT License):
   - This repository is forked and simplified from [`RustCityRS/rs-majula`](https://github.com/RustCityRS/rs-majula) at commit `93550c9706` (2026-12-03).
   - Original copyright and MIT license terms are preserved in `LICENSE.md`.
   - Modifications for Fairy Ring remove multi-revision (`225`–`289`, `530`–`742`), Elixir (`rs-ether`), PostgreSQL (`rs-db`), lobby, website, and console components in favor of a lean, single-binary revision-377 engine with in-process login/social handling and SQLite WAL persistence, reading sibling `../content` (`Fairy-Ring/FR-content`).

2. **Lost City (`LostCityRS`)**:
   - Revision-377 protocol, RuneScript semantics, and content conventions build upon the open preservation work of the Lost City / LostCityRS community.
   - Fairy Ring is an independent fork and is not affiliated with or endorsed by Lost City or RustCityRS.

3. **RustCityRS / `rs-runec` (MIT License; Neptune-derived components under `LICENSE.neptune`):**
   - Vendored from `RustCityRS/rs-compiler` at commit `e6cd8f97`, with `LICENSE.md` and `LICENSE.neptune` preserved in `rs-runec/`.
   - The vendored compiler includes Fairy Ring's revision-377 changes.

# FR-engine-rust

A lean, revision-377-only Rust game engine for Fairy Ring. The workspace keeps
the deterministic simulation, cache/script tooling, wire codecs and server host;
the old lobby, web, console and sidecar services are gone.

## Layout

- `rs-engine` — game simulation, entities, RuneScript VM, persistence and the
  in-process social/session broker.
- `rs-pack` — cache and content packer/unpacker.
- `rs-protocol` — revision-377 login, framing and game codecs.
- `rs-server` — TCP/WebSocket host, cache HTTP routes and loopback management
  endpoint.
- `rs-ver` — build-time revision gates. `REV=377` is the only supported target.

## Build and test

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --lib
```

## Run

```sh
cargo run -p rs-server -- --content-dir ../content
```

The server defaults to `--content-dir ../content`, `--public-dir public`,
`--db-path db.sqlite`, `--save-dir data/players` and
`--private-key .keys/classic/private.pem`. Development mode auto-creates
accounts; `--production true` requires an existing account row and verifies its
bcrypt password hash.

Milestone 1 replaces the temporary classic protocol/CRC arms with the 377 wire
tables. Milestone 2 connects `rs-pack` to the sibling content repository.
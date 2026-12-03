# rs-engine

The Fairy Ring simulation core: a single-threaded, 600 ms tick loop with
entities, zones, inventories, RuneScript and revision-377 dynamic regions.

The host talks to this crate through request/response channels. Accounts and
social lists live in SQLite WAL; player saves are binary files under
`data/players`. The in-process broker handles online sessions, friends,
ignores and private messages without an external sidecar.

Run the workspace tests from the repository root:

```sh
cargo test --workspace --lib
```

See the root `README.md` for server defaults and milestone notes.
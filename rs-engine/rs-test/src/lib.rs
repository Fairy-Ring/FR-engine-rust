//! Headless content tests (tier T2).
//!
//! Runs every `[label,...]` below a `#testscript` line in the revision's
//! content against a real [`Engine`](rs_engine::Engine): the packed configs,
//! the loaded map, the full opcode set and the engine's own tick. Only the
//! socket is missing -- players log in through the harness instead -- so a
//! passing test exercises the same script, VM and engine code a client would.
//!
//! The runner supports the 377 login path as well as 530 and later.

#[cfg(since_530)]
pub mod life;
#[cfg(since_530)]
pub mod names;
#[cfg(any(rev = "377", since_530))]
pub mod runner;
#[cfg(since_530)]
pub mod server;
#[cfg(since_530)]
pub mod talk;
#[cfg(since_530)]
pub mod world;

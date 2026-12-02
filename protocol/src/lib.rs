//! CortexManage's protocol crate: the mesh standard's protocol (`cortex-protocol`: the wire, the
//! plugin runtime and the shared contracts), re-exported whole, and this app's own contracts and
//! helpers beside it. Category contracts live in [`contracts`]; the shared hashline anchor
//! definition lives in [`hashline`].

pub use cortex_protocol::*;

pub mod contracts;

// Shared helpers, features like the plugin contracts (see `contracts`).
#[cfg(feature = "checks")]
pub mod checks;
#[cfg(feature = "hashline")]
pub mod hashline;
#[cfg(feature = "release")]
pub mod release;

//! Post-quantum signatures are implemented once in `custody-core`; this module
//! preserves the existing `playbox_core::pq` API for downstream users.

pub use custody_core::pq::*;

//! Content storage: the pure format (M1b-1), per-host placement with
//! durable capacity reservations (M1b-3), and the content write/read path
//! (M1b-4).

pub mod format;
pub mod placement;
pub mod pool;

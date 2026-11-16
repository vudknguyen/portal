//! De-risking spikes (D: boot/vsock/snapshot timing, C: disk boot, B: display).
//! Kept runnable as `portal spike ...`; not part of the product path.

pub mod boot;
pub mod disk;
pub mod gui;

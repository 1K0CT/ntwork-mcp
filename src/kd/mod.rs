//! Kernel debugging (KDNET-only) parent-side manager.

pub mod protocol;

mod manager;
mod preflight;

pub use manager::KernelDebugManager;

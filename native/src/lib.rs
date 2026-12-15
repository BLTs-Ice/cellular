//! Shared device selection and read-only diagnostics.
pub mod board;
pub const RUN: &str = "/run/cellular";
pub const STATE: &str = "/var/lib/cellular";
pub const LIMIT: usize = 65536;

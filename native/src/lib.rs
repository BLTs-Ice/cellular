//! Shared device selection and read-only diagnostics.
pub mod board;
pub mod pin;
pub const RUN: &str = "/run/cellular";
pub const STATE: &str = "/var/lib/cellular";
/// Where the service is installed, with the profiles in devices/.
pub const PACKAGE: &str = "/usr/lib/cellular";
pub const LIMIT: usize = 65536;

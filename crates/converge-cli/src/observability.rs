//! Tracing setup (§6.4, §12.4): JSON structured logging filtered by `RUST_LOG`.

use tracing_subscriber::EnvFilter;

/// Call once per process; returns silently when a subscriber is already installed.
pub fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .json()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .try_init();
}

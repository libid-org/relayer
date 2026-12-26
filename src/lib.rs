//! The libID relayer: sends signed AUTHORIZED batches of web wallets and is
//! repaid inside them.

pub mod check;
pub mod config;
mod gas;
pub mod http;
mod ledger;
pub mod logs;
mod node_error;
pub mod quote;
pub mod relay;
pub mod settings;
pub mod startup;
pub mod stats;

/// Why the relayer did not start or tick.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

//! Authenticated single-proposer Arkiv execution with separate retained bodies.
//! Proposer authentication is not consensus or finality.

pub use crate::error::{Detail, Error, ErrorCode, Result};
pub mod appendlog;
pub mod crypto;
pub mod ethereum;
pub mod history;
pub mod host;
pub mod legacy;
pub mod light;
pub mod pool;
pub mod protocol;
pub mod read_trace;
pub mod reads;
pub mod runtime;
pub mod snapshot;

pub mod rpc;
pub mod rpc_reads;
pub mod rpc_ws;

pub mod metrics;

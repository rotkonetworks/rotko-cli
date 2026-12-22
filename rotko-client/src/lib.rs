//! Proto-typed client for the Rotko Cloud API.
//!
//! Regenerate `src/gen/` with `cargo run --bin rotko-proto-gen`.
//! The descriptor set is `proto/rotko.v1.pb`.

pub mod auth;
pub mod client;
pub mod error;
pub mod gen;
pub mod pay;
pub mod presets;

pub use auth::{sign_challenge, verify_challenge, SSH_NAMESPACE};
pub use client::{ssh_command, vm_order_body, Client, DEFAULT_API};
pub use error::RotkoError;
pub use gen::v1::*;
pub use pay::{RecordingPayment, ShieldedPayment, ZcliPayment};
pub use presets::{juno_pruned, penumbra_node, preset_by_id, vm_config_from_preset};

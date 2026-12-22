//! Shielded Zcash payment hook.
//!
//! [`ZcliPayment`] is the `--pay-with-zcli` runner. Other crates implement
//! [`ShieldedPayment`] to send with `zcli`, Zafu, or a test double.
//! Nothing in this module broadcasts unless `pay` is called.

use crate::error::RotkoError;
use async_trait::async_trait;
use std::process::Stdio;
use tokio::process::Command;
use tokio::sync::Mutex;

#[async_trait]
pub trait ShieldedPayment: Send + Sync {
    /// Send exactly `zatoshi` (1 ZEC = 100_000_000) to the order's unified address.
    /// Returns a receipt string (tx id or a tool's stdout). Must not be called
    /// for a dry run.
    async fn pay_zatoshi(&self, destination: &str, zatoshi: u64) -> Result<String, RotkoError>;
}

/// `zcli --json tx send <zec> <address>`.
pub struct ZcliPayment {
    pub bin: String,
}

impl Default for ZcliPayment {
    fn default() -> Self {
        Self { bin: "zcli".into() }
    }
}

impl ZcliPayment {
    pub fn zec_amount(zatoshi: u64) -> String {
        let whole = zatoshi / 100_000_000;
        let frac = zatoshi % 100_000_000;
        format!("{whole}.{frac:08}")
    }
}

#[async_trait]
impl ShieldedPayment for ZcliPayment {
    async fn pay_zatoshi(&self, destination: &str, zatoshi: u64) -> Result<String, RotkoError> {
        if !destination.starts_with("u1") && !destination.starts_with("utest1") {
            return Err(RotkoError::Pay(format!(
                "refusing a destination that is not a unified address: {destination}"
            )));
        }
        let amount = Self::zec_amount(zatoshi);
        let out = Command::new(&self.bin)
            .args(["--json", "tx", "send", &amount, destination])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| RotkoError::Pay(format!("{}: {e}", self.bin)))?;
        if !out.status.success() {
            return Err(RotkoError::Pay(format!(
                "{}: {}",
                self.bin,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

/// Records payment requests. Tests use this so no ZEC moves.
pub struct RecordingPayment {
    pub calls: Mutex<Vec<(String, u64)>>,
}

impl RecordingPayment {
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl Default for RecordingPayment {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ShieldedPayment for RecordingPayment {
    async fn pay_zatoshi(&self, destination: &str, zatoshi: u64) -> Result<String, RotkoError> {
        self.calls
            .lock()
            .await
            .push((destination.to_string(), zatoshi));
        Ok(format!("recorded:{zatoshi}"))
    }
}

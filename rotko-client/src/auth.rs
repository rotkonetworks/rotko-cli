//! SSH challenge signing for `POST /v1/auth/ssh/verify`.
//!
//! Rotko's namespace is `rotko.net`. The signature is an OpenSSH SSHSIG
//! (`ssh-keygen -Y sign -n rotko.net`). This module signs with the `ssh-key`
//! crate so a test can run without a shell, and can also shell out to
//! `ssh-keygen` when that is the operator's tool.

use crate::error::RotkoError;
use ssh_key::{HashAlg, LineEnding, PrivateKey, PublicKey};
use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

pub const SSH_NAMESPACE: &str = "rotko.net";

/// OpenSSH public key line for `private_key_path`.
pub fn public_key_line(private_key_path: &Path) -> Result<String, RotkoError> {
    let key = PrivateKey::read_openssh_file(private_key_path)
        .map_err(|e| RotkoError::Auth(format!("read {}: {e}", private_key_path.display())))?;
    key.public_key()
        .to_openssh()
        .map_err(|e| RotkoError::Auth(e.to_string()))
}

/// SSHSIG armor over `message`, namespace [`SSH_NAMESPACE`], hash SHA-512.
pub fn sign_challenge(private_key_path: &Path, message: &str) -> Result<String, RotkoError> {
    let key = PrivateKey::read_openssh_file(private_key_path)
        .map_err(|e| RotkoError::Auth(format!("read {}: {e}", private_key_path.display())))?;
    sign_with_key(&key, message)
}

pub fn sign_with_key(key: &PrivateKey, message: &str) -> Result<String, RotkoError> {
    let sig = key
        .sign(SSH_NAMESPACE, HashAlg::Sha512, message.as_bytes())
        .map_err(|e| RotkoError::Auth(e.to_string()))?;
    sig.to_pem(LineEnding::LF)
        .map_err(|e| RotkoError::Auth(e.to_string()))
}

/// Verify an armored SSHSIG. Used by tests and by a caller that wants to
/// check a signature before it leaves the process.
pub fn verify_challenge(
    public_key_openssh: &str,
    message: &str,
    armored: &str,
) -> Result<(), RotkoError> {
    let pk = PublicKey::from_openssh(public_key_openssh)
        .map_err(|e| RotkoError::Auth(format!("public key: {e}")))?;
    let sig =
        ssh_key::SshSig::from_pem(armored).map_err(|e| RotkoError::Auth(format!("sshsig: {e}")))?;
    pk.verify(SSH_NAMESPACE, message.as_bytes(), &sig)
        .map_err(|e| RotkoError::Auth(format!("verify: {e}")))
}

/// `ssh-keygen -Y sign -n rotko.net`. The message is the exact challenge bytes.
pub async fn sign_challenge_ssh_keygen(
    private_key_path: &Path,
    message: &str,
) -> Result<String, RotkoError> {
    let mut child = Command::new("ssh-keygen")
        .args(["-Y", "sign", "-n", SSH_NAMESPACE, "-f"])
        .arg(private_key_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| RotkoError::Auth(format!("ssh-keygen: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        stdin
            .write_all(message.as_bytes())
            .await
            .map_err(|e| RotkoError::Auth(e.to_string()))?;
    }
    let out = child
        .wait_with_output()
        .await
        .map_err(|e| RotkoError::Auth(e.to_string()))?;
    if !out.status.success() {
        return Err(RotkoError::Auth(format!(
            "ssh-keygen: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8(out.stdout).map_err(|e| RotkoError::Auth(e.to_string()))?)
}

//! Rust client library for the [Rotko Cloud](https://rotko.net) HTTP API.
//!
//! Authenticate with an existing ed25519 SSH key (challenge-response via
//! `ssh-keygen -Y sign -n rotko.net`), quote and order KVM servers payable in
//! shielded Zcash (or account balance/credit), poll provisioning, and manage
//! or delete VMs from your own Rust CLI or automation.
//!
//! ```no_run
//! use rotko::{Client, PayMethod, Preset, VmConfig, DEFAULT_API_URL};
//!
//! # fn main() -> anyhow::Result<()> {
//! let (client, _session) = Client::sign_in_or_cached(DEFAULT_API_URL, &None)?;
//! let cfg = VmConfig::from_preset(Preset::Micro, Some("ssh-ed25519 AAAA..."));
//! let order = client.create_order(&cfg, PayMethod::Zcash)?;
//! println!("order {} ({}/mo)", order["id"], order["price_usd_month"]);
//! let vms = client.list_vms()?;
//! println!("{vms}");
//! # Ok(())
//! # }
//! ```

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Protobuf-backed async client crate (rotko-client), canonical source of truth for Rotko API schemas.
pub use rotko_client;

/// Generated rotko.v1 protobuf types compiled from rotko-client/proto/rotko/v1/cloud.proto.
pub mod proto {
    pub use rotko_client::gen::v1::*;
}

/// Default Rotko Cloud API base URL.
pub const DEFAULT_API_URL: &str = "https://api.rotko.net";

/// OpenSSH signature namespace used by `/v1/auth/ssh/*`.
pub const SSH_NAMESPACE: &str = "rotko.net";

/// Cached Bearer session issued by `/v1/auth/ssh/verify`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub token: String,
    pub identity: String,
    pub expires_at: i64,
    pub api: String,
}

/// Starter VM presets matching the Rotko Cloud catalog and MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// 2 vCPU, 4 GB RAM, 150 GB NVMe, NixOS 25.11 + XFCE + Firefox + noVNC.
    AgenticDesktop,
    /// 2 vCPU, 4 GB RAM, 50 GB NVMe, Arch Linux chaOS Agentic Desktop.
    ChaosDesktop,
    /// 1 vCPU, 2 GB RAM, 25 GB NVMe, NixOS 25.11 + Hermes AI agent dashboard.
    Hermes,
    /// 1 vCPU, 2 GB RAM, 25 GB NVMe, minimal NixOS 25.11 server.
    Micro,
}

impl Preset {
    pub fn id(self) -> &'static str {
        match self {
            Preset::AgenticDesktop => "agentic-desktop",
            Preset::ChaosDesktop => "chaos-desktop",
            Preset::Hermes => "hermes",
            Preset::Micro => "micro",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s {
            "agentic-desktop" | "desktop" => Some(Preset::AgenticDesktop),
            "chaos-desktop" | "chaos" => Some(Preset::ChaosDesktop),
            "hermes" => Some(Preset::Hermes),
            "micro" => Some(Preset::Micro),
            _ => None,
        }
    }
}

/// CPU generation class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeClass {
    Zen2,
    Zen3,
    Zen4,
}

impl NodeClass {
    pub fn id(self) -> &'static str {
        match self {
            NodeClass::Zen2 => "zen2",
            NodeClass::Zen3 => "zen3",
            NodeClass::Zen4 => "zen4",
        }
    }
}

/// Payment rail for `/v1/orders`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayMethod {
    /// Shielded Zcash (default).
    Zcash,
    UsdcPolkadot,
    UsdtPolkadot,
    Dot,
}

impl PayMethod {
    pub fn method(self) -> &'static str {
        match self {
            PayMethod::Zcash => "zcash",
            PayMethod::UsdcPolkadot => "usdc_polkadot",
            PayMethod::UsdtPolkadot => "usdt_polkadot",
            PayMethod::Dot => "dot",
        }
    }
}

/// VM configuration payload accepted by `/v1/orders`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmConfig {
    pub node_class: String,
    pub cpu_mode: String,
    pub vcpu: f64,
    pub ram_gb: f64,
    pub extra_nvme_gb: u64,
    pub traffic_tb: u64,
    pub ipv4: bool,
    pub os: String,
    pub access_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_key: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
}

impl VmConfig {
    /// Build a `VmConfig` from a starter preset and optional SSH public key.
    pub fn from_preset(preset: Preset, ssh_key: Option<&str>) -> Self {
        let (vcpu, ram_gb, disk_gb, os, app): (f64, f64, u64, &str, Option<&str>) = match preset {
            Preset::AgenticDesktop => (2.0, 4.0, 150, "nixos", Some("desktop")),
            Preset::ChaosDesktop => (2.0, 4.0, 50, "chaos", None),
            Preset::Hermes => (1.0, 2.0, 25, "nixos", Some("hermes")),
            Preset::Micro => (1.0, 2.0, 25, "nixos", None),
        };
        Self {
            node_class: "zen2".into(),
            cpu_mode: "shared".into(),
            vcpu,
            ram_gb,
            extra_nvme_gb: disk_gb.saturating_sub(25),
            traffic_tb: 1,
            ipv4: false,
            os: os.into(),
            access_mode: "managed".into(),
            provider_key: None,
            app: app.map(str::to_string),
            ssh_key: ssh_key
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            hostname: None,
        }
    }

    pub fn node_class(mut self, class: NodeClass) -> Self {
        self.node_class = class.id().into();
        self
    }

    pub fn dedicated(mut self, dedicated: bool) -> Self {
        self.cpu_mode = if dedicated { "dedicated" } else { "shared" }.into();
        self
    }

    pub fn ipv4(mut self, enabled: bool) -> Self {
        self.ipv4 = enabled;
        self
    }

    pub fn disk_gb(mut self, total_gb: u64) -> Self {
        self.extra_nvme_gb = total_gb.saturating_sub(25);
        self
    }

    pub fn hostname(mut self, hostname: impl Into<String>) -> Self {
        let h = hostname.into();
        let trimmed = h.trim();
        self.hostname = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self
    }

    pub fn sovereign(mut self) -> Self {
        self.access_mode = "sovereign".into();
        self.provider_key = Some(false);
        self.app = None;
        self
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

impl From<&VmConfig> for rotko_client::VmConfig {
    fn from(c: &VmConfig) -> Self {
        Self {
            node_class: c.node_class.clone(),
            cpu_mode: c.cpu_mode.clone(),
            vcpu: c.vcpu,
            ram_gb: c.ram_gb,
            extra_nvme_gb: c.extra_nvme_gb,
            traffic_tb: c.traffic_tb,
            ipv4: c.ipv4,
            os: c.os.clone(),
            access_mode: c.access_mode.clone(),
            provider_key: c.provider_key,
            app: c.app.clone(),
            ssh_key: c.ssh_key.clone(),
            hostname: c.hostname.clone(),
        }
    }
}

impl From<&rotko_client::VmConfig> for VmConfig {
    fn from(c: &rotko_client::VmConfig) -> Self {
        Self {
            node_class: c.node_class.clone(),
            cpu_mode: c.cpu_mode.clone(),
            vcpu: c.vcpu,
            ram_gb: c.ram_gb,
            extra_nvme_gb: c.extra_nvme_gb,
            traffic_tb: c.traffic_tb,
            ipv4: c.ipv4,
            os: c.os.clone(),
            access_mode: c.access_mode.clone(),
            provider_key: c.provider_key,
            app: c.app.clone(),
            ssh_key: c.ssh_key.clone(),
            hostname: c.hostname.clone(),
        }
    }
}

/// Request body for `POST /v1/orders`.
#[derive(Debug, Clone, Serialize)]
pub struct OrderRequest {
    pub product: String,
    pub config: Value,
    pub email: String,
    pub method: String,
}

impl OrderRequest {
    pub fn vm(config: &VmConfig, method: PayMethod) -> Self {
        Self {
            product: "vm".into(),
            config: config.to_json(),
            email: String::new(),
            method: method.method().into(),
        }
    }
}

/// Blocking HTTP client for the Rotko Cloud API.
#[derive(Clone)]
pub struct Client {
    api: String,
    http: reqwest::blocking::Client,
    token: Option<String>,
}

impl Client {
    /// Create a new unauthenticated client targeting `api` (e.g. [`DEFAULT_API_URL`]).
    pub fn new(api: &str) -> Result<Self> {
        Ok(Self {
            api: api.trim_end_matches('/').to_string(),
            http: reqwest::blocking::Client::builder()
                .user_agent(concat!("rotko-cli/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(60))
                .build()?,
            token: None,
        })
    }

    /// Create a client pre-configured with a Bearer session token.
    pub fn with_token(api: &str, token: impl Into<String>) -> Result<Self> {
        let mut c = Self::new(api)?;
        c.token = Some(token.into());
        Ok(c)
    }

    /// Base API URL with trailing slash stripped.
    pub fn api_url(&self) -> &str {
        &self.api
    }

    /// Current Bearer token, if authenticated.
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// Replace or clear the Bearer token.
    pub fn set_token(&mut self, token: Option<String>) {
        self.token = token;
    }

    /// Send an HTTP request and decode the JSON response, surfacing API error messages.
    pub fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
        let mut req = self.http.request(method, format!("{}{path}", self.api));
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req
            .send()
            .with_context(|| format!("can't reach {}", self.api))?;
        let status = res.status();
        let v: Value = res.json().unwrap_or(Value::Null);
        if !status.is_success() {
            let msg = v["message"]
                .as_str()
                .or(v["error"].as_str())
                .unwrap_or("request failed");
            let msg = msg.strip_prefix("bad request: ").unwrap_or(msg);
            if status.as_u16() == 401 {
                bail!("{msg} (run `rotko auth`)");
            }
            bail!("{msg}");
        }
        Ok(v)
    }

    pub fn get(&self, path: &str) -> Result<Value> {
        self.call(reqwest::Method::GET, path, None)
    }

    pub fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.call(reqwest::Method::POST, path, Some(body))
    }

    pub fn delete(&self, path: &str) -> Result<Value> {
        self.call(reqwest::Method::DELETE, path, None)
    }

    pub fn put(&self, path: &str, body: Value) -> Result<Value> {
        self.call(reqwest::Method::PUT, path, Some(body))
    }

    /// Perform SSH-key challenge-response sign-in, save the session to disk, and store the token.
    pub fn authenticate_ssh(&mut self, key: &Option<PathBuf>) -> Result<Session> {
        let path = default_pubkey_path(key)?;
        let public_key = std::fs::read_to_string(&path)
            .with_context(|| format!("can't read {}", path.display()))?
            .trim()
            .to_string();
        let ch = self.post(
            "/v1/auth/ssh/challenge",
            json!({ "public_key": public_key }),
        )?;
        let message = ch["message"]
            .as_str()
            .ok_or_else(|| anyhow!("bad challenge"))?;
        let signature = ssh_sign(&path, message)?;
        let s = self.post(
            "/v1/auth/ssh/verify",
            json!({ "public_key": public_key, "signature": signature }),
        )?;
        let session = Session {
            token: s["token"].as_str().unwrap_or_default().to_string(),
            identity: s["identity"].as_str().unwrap_or_default().to_string(),
            expires_at: s["expires_at"].as_i64().unwrap_or(0),
            api: self.api.clone(),
        };
        save_session(&session)?;
        self.token = Some(session.token.clone());
        Ok(session)
    }

    /// Return a signed-in client using the cached session if unexpired, else authenticate via SSH.
    pub fn sign_in_or_cached(api: &str, key: &Option<PathBuf>) -> Result<(Self, Option<Session>)> {
        let mut c = Self::new(api)?;
        if let Some(s) = load_session(c.api_url()) {
            c.token = Some(s.token.clone());
            return Ok((c, Some(s)));
        }
        let s = c.authenticate_ssh(key)?;
        Ok((c, Some(s)))
    }

    /// Fetch the live rate card, OS images, and capacity (no authentication required).
    pub fn catalog(&self) -> Result<Value> {
        self.get("/v1/catalog")
    }

    /// Compute a monthly USD quote for `config` using the live `/v1/catalog` rates.
    pub fn quote(&self, config: &Value) -> Result<Value> {
        let cat = self.catalog()?;
        let r = &cat["rates"];
        let cls = config["node_class"].as_str().unwrap_or("zen2");
        let mode = config["cpu_mode"].as_str().unwrap_or("shared");
        let vcpu = config["vcpu"].as_f64().unwrap_or(1.0);
        let ram_gb = config["ram_gb"].as_f64().unwrap_or(2.0);
        let extra_nvme = config["extra_nvme_gb"].as_f64().unwrap_or(0.0);
        let ipv4 = config["ipv4"].as_bool().unwrap_or(false);
        let base = r["server_base"].as_f64().unwrap_or(0.5);
        let vcpu_rate = r["classes"][cls][mode].as_f64().unwrap_or(1.95);
        let ram_rate = r["ram_gb"].as_f64().unwrap_or(2.5);
        let disk_rate = r["disk_gb"].as_f64().unwrap_or(0.04);
        let ipv4_rate = r["ipv4"].as_f64().unwrap_or(3.0);
        let list = ((base
            + vcpu * vcpu_rate
            + ram_gb * ram_rate
            + extra_nvme * disk_rate
            + if ipv4 { ipv4_rate } else { 0.0 })
            * 100.0)
            .round()
            / 100.0;
        let launch_rem = cat["launch_remaining"].as_u64().unwrap_or(0);
        let disc = r["launch"]["discount"].as_f64().unwrap_or(0.2);
        let final_usd = if launch_rem > 0 {
            ((list * (1.0 - disc)) * 100.0).round() / 100.0
        } else {
            list
        };
        Ok(json!({
            "config": config,
            "list_usd_month": list,
            "price_usd_month": final_usd,
            "launch_remaining": launch_rem
        }))
    }

    /// Create a new VM order returning the order JSON (including payment invoice details).
    pub fn create_order(&self, config: &VmConfig, method: PayMethod) -> Result<Value> {
        let req = OrderRequest::vm(config, method);
        self.post("/v1/orders", serde_json::to_value(req)?)
    }

    /// Fetch an order's payment and provisioning status.
    pub fn get_order(&self, order_id: &str) -> Result<Value> {
        self.get(&format!("/v1/orders/{order_id}"))
    }

    /// Poll an order every `poll_interval` (default 4s) until `active`, `failed`, or `expired`.
    pub fn wait_for_order(
        &self,
        order_id: &str,
        max_attempts: usize,
        poll_interval: Duration,
        mut on_status: impl FnMut(&str),
    ) -> Result<Value> {
        let mut last = String::new();
        for _ in 0..max_attempts {
            let o = self.get_order(order_id)?;
            let status = o["status"].as_str().unwrap_or("").to_string();
            if status != last {
                on_status(&status);
                last = status.clone();
            }
            match status.as_str() {
                "active" => return Ok(o),
                "failed" => {
                    bail!("provisioning failed for order {order_id}; contact support@rotko.net")
                }
                "expired" => bail!("order {order_id} expired"),
                _ => std::thread::sleep(poll_interval),
            }
        }
        bail!("still waiting; check later with `rotko status {order_id}`")
    }

    /// Fetch the signed-in account balance and credit line summary.
    pub fn account(&self) -> Result<Value> {
        self.get("/v1/me/account")
    }

    /// Settle an existing order from account balance / credit line.
    pub fn settle_order_with_credit(&self, order_id: &str) -> Result<Value> {
        self.post(
            &format!("/v1/me/orders/{order_id}/settle-credit"),
            json!({}),
        )
    }

    /// Launch a free 30-minute trial VM authorized for `ssh_pubkey`.
    pub fn create_trial(&self, ssh_pubkey: &str) -> Result<Value> {
        self.post("/v1/trial", json!({ "ssh_key": ssh_pubkey.trim() }))
    }

    /// List all VMs owned by the authenticated account.
    pub fn list_vms(&self) -> Result<Value> {
        self.get("/v1/me/vms")
    }

    /// Find a single VM by Proxmox `vmid` on the authenticated account.
    pub fn get_vm(&self, vmid: u32) -> Result<Value> {
        let vms = self.list_vms()?;
        vms.as_array()
            .and_then(|a| {
                a.iter()
                    .find(|v| v["vmid"].as_u64() == Some(vmid as u64))
                    .cloned()
            })
            .ok_or_else(|| anyhow!("no server {vmid} on your account"))
    }

    /// Execute a lifecycle action (`start`, `stop`, `reboot`) on `vmid`.
    pub fn vm_action(&self, vmid: u32, action: &str) -> Result<Value> {
        self.post(&format!("/v1/me/vms/{vmid}/{action}"), json!({}))
    }

    /// Destroy a VM and stop billing immediately.
    pub fn delete_vm(&self, vmid: u32) -> Result<Value> {
        self.delete(&format!("/v1/me/vms/{vmid}"))
    }

    /// Mint a 60-second authenticated browser URL for an Agentic Desktop or Hermes app.
    pub fn mint_app_url(&self, vmid: u32) -> Result<Value> {
        self.post(&format!("/v1/me/vms/{vmid}/app-ticket"), json!({}))
    }

    // ---- Proto-typed (rotko.v1) API methods ----

    /// Fetch /v1/catalog decoded into the rotko.v1.Catalog protobuf message.
    pub fn catalog_proto(&self) -> Result<proto::Catalog> {
        Ok(serde_json::from_value(self.catalog()?)?)
    }

    /// Fetch /v1/me/account decoded into rotko.v1.Account.
    pub fn account_proto(&self) -> Result<proto::Account> {
        Ok(serde_json::from_value(self.account()?)?)
    }

    /// Fetch /v1/me/statement decoded into rotko.v1.Statement.
    pub fn statement(&self) -> Result<proto::Statement> {
        let v = self.get("/v1/me/statement")?;
        if v.get("entries").is_some() {
            return Ok(serde_json::from_value(v)?);
        }
        if let Some(arr) = v.as_array() {
            return Ok(proto::Statement {
                entries: serde_json::from_value(Value::Array(arr.clone()))?,
            });
        }
        Ok(proto::Statement::default())
    }

    /// List Oxide instances (GET /v1/instances).
    pub fn instances(&self) -> Result<proto::InstancePage> {
        Ok(serde_json::from_value(self.get("/v1/instances")?)?)
    }

    /// Fetch a single Oxide instance (GET /v1/instances/{id}).
    pub fn instance(&self, id: &str) -> Result<proto::Instance> {
        Ok(serde_json::from_value(
            self.get(&format!("/v1/instances/{id}"))?,
        )?)
    }

    /// Execute a power action (start, stop, reboot, rebuild) on an Oxide instance.
    pub fn instance_power(&self, id: &str, action: &str) -> Result<proto::Instance> {
        Ok(serde_json::from_value(self.post(
            &format!("/v1/instances/{id}/{action}"),
            json!({}),
        )?)?)
    }

    /// Delete an Oxide instance (DELETE /v1/instances/{id}).
    pub fn delete_instance(&self, id: &str) -> Result<proto::DeleteResult> {
        Ok(serde_json::from_value(
            self.delete(&format!("/v1/instances/{id}"))?,
        )?)
    }

    /// List snapshots for an Oxide instance (GET /v1/instances/{id}/snapshots).
    pub fn snapshots(&self, id: &str) -> Result<proto::SnapshotPage> {
        Ok(serde_json::from_value(
            self.get(&format!("/v1/instances/{id}/snapshots"))?,
        )?)
    }

    /// Create a snapshot (POST /v1/instances/{id}/snapshots).
    pub fn create_snapshot(
        &self,
        id: &str,
        body: &proto::SnapshotCreate,
    ) -> Result<proto::Snapshot> {
        Ok(serde_json::from_value(self.post(
            &format!("/v1/instances/{id}/snapshots"),
            serde_json::to_value(body)?,
        )?)?)
    }

    /// Restore a snapshot (POST /v1/instances/{id}/snapshots/{snapshot}/restore).
    pub fn restore_snapshot(&self, id: &str, snapshot: &str) -> Result<proto::Instance> {
        Ok(serde_json::from_value(self.post(
            &format!("/v1/instances/{id}/snapshots/{snapshot}/restore"),
            json!({}),
        )?)?)
    }

    /// List disks attached to an Oxide instance (GET /v1/instances/{id}/disks).
    pub fn disks(&self, id: &str) -> Result<proto::DiskPage> {
        Ok(serde_json::from_value(
            self.get(&format!("/v1/instances/{id}/disks"))?,
        )?)
    }

    /// Create and attach a disk (POST /v1/instances/{id}/disks).
    pub fn create_disk(&self, id: &str, body: &proto::DiskCreate) -> Result<proto::DiskChange> {
        Ok(serde_json::from_value(self.post(
            &format!("/v1/instances/{id}/disks"),
            serde_json::to_value(body)?,
        )?)?)
    }

    /// Get firewall rules for an Oxide instance (GET /v1/instances/{id}/firewall-rules).
    pub fn firewall(&self, id: &str) -> Result<proto::FirewallRules> {
        Ok(serde_json::from_value(
            self.get(&format!("/v1/instances/{id}/firewall-rules"))?,
        )?)
    }

    /// Replace firewall rules for an Oxide instance (PUT /v1/instances/{id}/firewall-rules).
    pub fn put_firewall(
        &self,
        id: &str,
        rules: &proto::FirewallRules,
    ) -> Result<proto::FirewallRules> {
        Ok(serde_json::from_value(self.put(
            &format!("/v1/instances/{id}/firewall-rules"),
            serde_json::to_value(rules)?,
        )?)?)
    }

    /// List SSH keys on the account (GET /v1/me/ssh-keys).
    pub fn ssh_keys(&self) -> Result<proto::SshKeyPage> {
        Ok(serde_json::from_value(self.get("/v1/me/ssh-keys")?)?)
    }

    /// Register an SSH key (POST /v1/me/ssh-keys).
    pub fn create_ssh_key(&self, body: &proto::SshKeyCreate) -> Result<proto::SshKey> {
        Ok(serde_json::from_value(
            self.post("/v1/me/ssh-keys", serde_json::to_value(body)?)?,
        )?)
    }

    /// List available OS images (GET /v1/images).
    pub fn images(&self) -> Result<proto::ImagePage> {
        Ok(serde_json::from_value(self.get("/v1/images")?)?)
    }

    /// List VPCs (GET /v1/vpcs).
    pub fn vpcs(&self) -> Result<proto::VpcPage> {
        Ok(serde_json::from_value(self.get("/v1/vpcs")?)?)
    }

    /// Create a VPC (POST /v1/vpcs).
    pub fn create_vpc(&self, body: &proto::VpcCreate) -> Result<proto::Vpc> {
        Ok(serde_json::from_value(
            self.post("/v1/vpcs", serde_json::to_value(body)?)?,
        )?)
    }
}

/// Path to the cached session file (`~/.config/rotko/session.json`).
pub fn session_path() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .ok_or_else(|| anyhow!("no config directory"))?
        .join("rotko")
        .join("session.json"))
}

/// Load a cached unexpired session for `api`, if present.
pub fn load_session(api: &str) -> Option<Session> {
    let s: Session =
        serde_json::from_str(&std::fs::read_to_string(session_path().ok()?).ok()?).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    (s.api == api.trim_end_matches('/') && s.expires_at > now).then_some(s)
}

/// Save a session to `~/.config/rotko/session.json` with mode `0600` on Unix.
pub fn save_session(s: &Session) -> Result<()> {
    let p = session_path()?;
    std::fs::create_dir_all(p.parent().unwrap())?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&p)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(serde_json::to_string_pretty(s)?.as_bytes())?;
    Ok(())
}

/// The public key file to use: explicit path or first common key in `~/.ssh`.
pub fn default_pubkey_path(explicit: &Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.clone());
    }
    let ssh = dirs::home_dir()
        .ok_or_else(|| anyhow!("no home directory"))?
        .join(".ssh");
    for name in ["id_ed25519.pub", "id_ecdsa.pub", "id_rsa.pub"] {
        let p = ssh.join(name);
        if p.exists() {
            return Ok(p);
        }
    }
    bail!("no SSH key found in ~/.ssh. Create a separate one with `ssh-keygen -t ed25519 -f ~/.ssh/rotko` (your other keys stay untouched) and pass --key ~/.ssh/rotko.pub")
}

/// Sign `message` with `ssh-keygen -Y sign -n rotko.net`.
pub fn ssh_sign(pubkey: &Path, message: &str) -> Result<String> {
    let private = pubkey.with_extension("");
    let key_arg = if pubkey.extension().is_some_and(|e| e == "pub") && private.exists() {
        private
    } else {
        pubkey.to_path_buf()
    };
    let mut child = Command::new("ssh-keygen")
        .args(["-Y", "sign", "-n", SSH_NAMESPACE, "-f"])
        .arg(&key_arg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("ssh-keygen not found (install OpenSSH)")?;
    child.stdin.take().unwrap().write_all(message.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "ssh-keygen could not sign with {}: {}",
            key_arg.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8(out.stdout)?)
}

/// How to reach a server: its IPv6 address, else the IPv4 SSH gateway command.
pub fn ssh_command(vm: &Value) -> Option<String> {
    match vm["ipv6"].as_str().filter(|a| !a.is_empty()) {
        Some(ip) => Some(format!("ssh root@{ip}")),
        None => vm["ssh_gateway"]["command"].as_str().map(str::to_string),
    }
}

/// Starter presets metadata JSON shared between CLI and MCP.
pub fn presets_json() -> Value {
    json!([
        {
            "id": "agentic-desktop",
            "title": "Agentic Desktop (NixOS 25.11 + XFCE + Firefox + noVNC)",
            "vcpu": 2.0,
            "ram_gb": 4.0,
            "disk_gb": 150,
            "os": "nixos",
            "app": "desktop",
            "list_usd_month": 20.40
        },
        {
            "id": "chaos-desktop",
            "title": "Arch Linux chaOS Agentic Desktop (bspwm-wl + wlq + desk + Chromium CDP + Node/Rust/Go/Docker)",
            "vcpu": 2.0,
            "ram_gb": 4.0,
            "disk_gb": 50,
            "os": "chaos",
            "app": null,
            "list_usd_month": 16.40
        },
        {
            "id": "hermes",
            "title": "Hermes AI Agent (NixOS 25.11 + Hermes Dashboard)",
            "vcpu": 1.0,
            "ram_gb": 2.0,
            "disk_gb": 25,
            "os": "nixos",
            "app": "hermes",
            "list_usd_month": 7.45
        },
        {
            "id": "micro",
            "title": "Minimal NixOS Server",
            "vcpu": 1.0,
            "ram_gb": 2.0,
            "disk_gb": 25,
            "os": "nixos",
            "app": null,
            "list_usd_month": 7.45
        }
    ])
}

/// Build an API `VmConfig` JSON object from a preset + explicit overrides (shared by CLI and MCP).
pub fn build_vm_config_from_json(args: &Value, default_ssh_key: Option<&str>) -> Value {
    let preset = args.get("preset").and_then(Value::as_str).unwrap_or("");
    if let Some(wp) = rotko_client::presets::preset_by_id(preset) {
        let mut proto_cfg = rotko_client::presets::vm_config_from_preset(
            &wp,
            args.get("ssh_key")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or(default_ssh_key),
        );
        if let Some(nc) = args.get("node_class").and_then(Value::as_str) {
            proto_cfg.node_class = nc.to_string();
        }
        if let Some(cm) = args.get("cpu_mode").and_then(Value::as_str) {
            proto_cfg.cpu_mode = cm.to_string();
        }
        if let Some(v) = args.get("vcpu").and_then(Value::as_f64) {
            proto_cfg.vcpu = v;
        }
        if let Some(r) = args.get("ram_gb").and_then(Value::as_f64) {
            proto_cfg.ram_gb = r;
        }
        if let Some(d) = args.get("disk_gb").and_then(Value::as_u64) {
            proto_cfg.extra_nvme_gb = d.saturating_sub(25);
        }
        if let Some(ipv4) = args.get("ipv4").and_then(Value::as_bool) {
            proto_cfg.ipv4 = ipv4;
        }
        if let Some(os) = args.get("os").and_then(Value::as_str) {
            proto_cfg.os = os.to_string();
        }
        if let Some(h) = args
            .get("hostname")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            proto_cfg.hostname = Some(h.trim().to_string());
        }
        return VmConfig::from(&proto_cfg).to_json();
    }
    let (def_vcpu, def_ram, def_disk, def_os, def_app): (f64, f64, u64, &str, Option<&str>) =
        match Preset::from_id(preset) {
            Some(Preset::AgenticDesktop) => (2.0, 4.0, 150, "nixos", Some("desktop")),
            Some(Preset::ChaosDesktop) => (2.0, 4.0, 50, "chaos", None),
            Some(Preset::Hermes) => (1.0, 2.0, 25, "nixos", Some("hermes")),
            Some(Preset::Micro) | None => (1.0, 2.0, 25, "nixos", None),
        };
    let node_class = args
        .get("node_class")
        .and_then(Value::as_str)
        .unwrap_or("zen2");
    let cpu_mode = args
        .get("cpu_mode")
        .and_then(Value::as_str)
        .unwrap_or("shared");
    let vcpu = args.get("vcpu").and_then(Value::as_f64).unwrap_or(def_vcpu);
    let ram_gb = args
        .get("ram_gb")
        .and_then(Value::as_f64)
        .unwrap_or(def_ram);
    let disk_gb = args
        .get("disk_gb")
        .and_then(Value::as_u64)
        .unwrap_or(def_disk);
    let os = args.get("os").and_then(Value::as_str).unwrap_or(def_os);
    let access_mode = args
        .get("access_mode")
        .and_then(Value::as_str)
        .unwrap_or("managed");
    let explicit_app = match args.get("app") {
        Some(Value::String(s)) if !s.trim().is_empty() && s != "none" => Some(s.as_str()),
        Some(Value::Null) | Some(Value::String(_)) => None,
        _ => def_app,
    };
    let app = if access_mode == "managed" {
        explicit_app
    } else {
        None
    };

    let mut cfg = json!({
        "node_class": node_class,
        "cpu_mode": cpu_mode,
        "vcpu": vcpu,
        "ram_gb": ram_gb,
        "extra_nvme_gb": disk_gb.saturating_sub(25),
        "traffic_tb": 1,
        "ipv4": args.get("ipv4").and_then(Value::as_bool).unwrap_or(false),
        "os": os,
        "access_mode": access_mode,
    });
    if access_mode != "managed" {
        cfg["provider_key"] = json!(false);
    }
    if let Some(a) = app {
        cfg["app"] = json!(a);
    }
    if let Some(k) = args
        .get("ssh_key")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or(default_ssh_key)
    {
        cfg["ssh_key"] = json!(k.trim());
    }
    if let Some(h) = args
        .get("hostname")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        cfg["hostname"] = json!(h.trim());
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_config_preset_defaults_and_builders() {
        let desktop = VmConfig::from_preset(Preset::AgenticDesktop, Some("ssh-ed25519 AAAA test"));
        assert_eq!(desktop.vcpu, 2.0);
        assert_eq!(desktop.ram_gb, 4.0);
        assert_eq!(desktop.extra_nvme_gb, 125);
        assert_eq!(desktop.os, "nixos");
        assert_eq!(desktop.app.as_deref(), Some("desktop"));
        assert_eq!(desktop.ssh_key.as_deref(), Some("ssh-ed25519 AAAA test"));

        let sovereign = VmConfig::from_preset(Preset::Hermes, None)
            .node_class(NodeClass::Zen3)
            .dedicated(true)
            .disk_gb(100)
            .ipv4(true)
            .hostname("penumbra-node")
            .sovereign();
        let j = sovereign.to_json();
        assert_eq!(j["node_class"], "zen3");
        assert_eq!(j["cpu_mode"], "dedicated");
        assert_eq!(j["extra_nvme_gb"], 75);
        assert_eq!(j["ipv4"], true);
        assert_eq!(j["access_mode"], "sovereign");
        assert_eq!(j["provider_key"], false);
        assert!(j.get("app").is_none());
        assert_eq!(j["hostname"], "penumbra-node");
    }

    #[test]
    fn build_vm_config_from_json_overrides_preset() {
        let cfg = build_vm_config_from_json(
            &json!({
                "preset": "chaos-desktop",
                "vcpu": 4.0,
                "disk_gb": 120,
                "ipv4": true,
            }),
            Some("ssh-ed25519 AAAABBBB me"),
        );
        assert_eq!(cfg["os"], "chaos");
        assert_eq!(cfg["vcpu"], 4.0);
        assert_eq!(cfg["ram_gb"], 4.0);
        assert_eq!(cfg["extra_nvme_gb"], 95);
        assert_eq!(cfg["ipv4"], true);
        assert_eq!(cfg["ssh_key"], "ssh-ed25519 AAAABBBB me");
    }

    #[test]
    fn ssh_command_prefers_ipv6_then_gateway() {
        assert_eq!(
            ssh_command(&json!({ "ipv6": "2401:a860:2006:100::1" })),
            Some("ssh root@2401:a860:2006:100::1".into())
        );
        assert_eq!(
            ssh_command(&json!({
                "ipv6": "",
                "ssh_gateway": { "command": "ssh -p 2201 root@160.22.181.10" }
            })),
            Some("ssh -p 2201 root@160.22.181.10".into())
        );
        assert_eq!(ssh_command(&json!({})), None);
    }

    #[test]
    fn order_request_serialization() {
        let cfg = VmConfig::from_preset(Preset::Micro, None);
        let req = serde_json::to_value(OrderRequest::vm(&cfg, PayMethod::Zcash)).unwrap();
        assert_eq!(req["product"], "vm");
        assert_eq!(req["method"], "zcash");
        assert_eq!(req["config"]["os"], "nixos");
    }
}

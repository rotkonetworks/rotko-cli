//! Async JSON client. Paths follow the Rotko OpenAPI and rotko-cli.

use crate::auth::{public_key_line, sign_challenge, SSH_NAMESPACE};
use crate::error::RotkoError;
use crate::gen::v1::*;
use crate::pay::ShieldedPayment;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

pub const DEFAULT_API: &str = "https://api.rotko.net";

#[derive(Clone)]
pub struct Client {
    api: String,
    http: reqwest::Client,
    token: Option<String>,
}

impl Client {
    pub fn new(api: &str) -> Result<Self, RotkoError> {
        Ok(Self {
            api: api.trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .user_agent(concat!("rotko-client/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(60))
                .build()?,
            token: None,
        })
    }

    pub fn with_token(api: &str, token: impl Into<String>) -> Result<Self, RotkoError> {
        let mut c = Self::new(api)?;
        c.token = Some(token.into());
        Ok(c)
    }

    pub fn api_url(&self) -> &str {
        &self.api
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn set_token(&mut self, token: Option<String>) {
        self.token = token;
    }

    pub async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, RotkoError> {
        let url = format!("{}{path}", self.api);
        let mut req = self.http.request(method, &url);
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await?;
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            let msg = value["message"]
                .as_str()
                .or(value["error"].as_str())
                .unwrap_or(status.as_str());
            return Err(RotkoError::Api(format!("{status}: {msg}")));
        }
        Ok(value)
    }

    pub async fn get(&self, path: &str) -> Result<Value, RotkoError> {
        self.call(reqwest::Method::GET, path, None).await
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value, RotkoError> {
        self.call(reqwest::Method::POST, path, Some(body)).await
    }

    pub async fn put(&self, path: &str, body: Value) -> Result<Value, RotkoError> {
        self.call(reqwest::Method::PUT, path, Some(body)).await
    }

    pub async fn delete(&self, path: &str) -> Result<Value, RotkoError> {
        self.call(reqwest::Method::DELETE, path, None).await
    }

    pub async fn catalog_value(&self) -> Result<Value, RotkoError> {
        self.get("/v1/catalog").await
    }

    pub async fn catalog(&self) -> Result<Catalog, RotkoError> {
        Ok(serde_json::from_value(self.catalog_value().await?)?)
    }

    /// Sign the SSH challenge and store the Bearer token on this client.
    pub async fn authenticate_ssh(
        &mut self,
        private_key_path: &Path,
    ) -> Result<Session, RotkoError> {
        let public_key = public_key_line(private_key_path)?;
        let ch = self
            .post(
                "/v1/auth/ssh/challenge",
                json!({ "public_key": public_key }),
            )
            .await?;
        let message = ch["message"]
            .as_str()
            .ok_or_else(|| RotkoError::Auth("challenge has no message".into()))?
            .to_string();
        let signature = sign_challenge(private_key_path, &message)?;
        let verified = self
            .post(
                "/v1/auth/ssh/verify",
                json!({ "public_key": public_key, "signature": signature }),
            )
            .await?;
        let session = Session {
            token: verified["token"].as_str().unwrap_or_default().to_string(),
            identity: verified["identity"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            expires_at: verified["expires_at"].as_i64().unwrap_or(0),
            api: self.api.clone(),
        };
        if session.token.is_empty() {
            return Err(RotkoError::Auth("verify returned an empty token".into()));
        }
        self.token = Some(session.token.clone());
        let _ = SSH_NAMESPACE;
        Ok(session)
    }

    pub async fn create_vm_order(&self, cfg: &VmConfig) -> Result<Order, RotkoError> {
        let body = vm_order_body(cfg);
        let v = self.post("/v1/orders", body).await?;
        order_from_json(&v)
    }

    pub async fn create_topup(&self, amount_usd: f64) -> Result<Order, RotkoError> {
        let body = json!({
            "product": "topup",
            "email": "",
            "method": "zcash",
            "config": { "amount_usd": amount_usd }
        });
        order_from_json(&self.post("/v1/orders", body).await?)
    }

    pub async fn get_order(&self, order: &str) -> Result<Order, RotkoError> {
        order_from_json(&self.get(&format!("/v1/orders/{order}")).await?)
    }

    pub async fn settle_credit(&self, order: &str) -> Result<SettleCredit, RotkoError> {
        let v = self
            .post(&format!("/v1/me/orders/{order}/settle-credit"), json!({}))
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    pub async fn order_server(&self, order: &str) -> Result<ServerAccess, RotkoError> {
        let v = self.get(&format!("/v1/orders/{order}/server")).await?;
        Ok(server_from_json(&v))
    }

    pub async fn account(&self) -> Result<Account, RotkoError> {
        Ok(serde_json::from_value(self.get("/v1/me/account").await?)?)
    }

    pub async fn statement(&self) -> Result<Statement, RotkoError> {
        let v = self.get("/v1/me/statement").await?;
        if v.get("entries").is_some() {
            return Ok(serde_json::from_value(v)?);
        }
        // A bare list is also accepted.
        if let Some(arr) = v.as_array() {
            return Ok(Statement {
                entries: serde_json::from_value(Value::Array(arr.clone()))?,
            });
        }
        Ok(Statement::default())
    }

    pub async fn wait_until_active(
        &self,
        order: &str,
        interval: Duration,
        timeout: Duration,
    ) -> Result<Order, RotkoError> {
        let start = std::time::Instant::now();
        loop {
            let got = self.get_order(order).await?;
            match got.status.as_str() {
                "active" => return Ok(got),
                "failed" | "expired" => {
                    return Err(RotkoError::OrderTerminal(order.to_string(), got.status))
                }
                _ => {}
            }
            if start.elapsed() >= timeout {
                return Err(RotkoError::Timeout(order.to_string()));
            }
            tokio::time::sleep(interval).await;
        }
    }

    /// Settle from credit when the account can cover a month. Otherwise call
    /// `pay` with the order's zatoshi amount and unified address, then poll.
    pub async fn fulfill<P: ShieldedPayment + ?Sized>(
        &self,
        order: &Order,
        pay: Option<&P>,
        interval: Duration,
        timeout: Duration,
    ) -> Result<Order, RotkoError> {
        match self.settle_credit(&order.id).await {
            Ok(s) if s.ok => {}
            _ => {
                let payment = order
                    .payment
                    .as_ref()
                    .ok_or_else(|| RotkoError::Pay("order has no payment".into()))?;
                let hook = pay.ok_or_else(|| {
                    RotkoError::Pay("credit settlement failed and no Zcash payer is set".into())
                })?;
                hook.pay_zatoshi(&payment.destination, payment.amount)
                    .await?;
            }
        }
        self.wait_until_active(&order.id, interval, timeout).await
    }

    pub async fn instances(&self) -> Result<InstancePage, RotkoError> {
        Ok(serde_json::from_value(self.get("/v1/instances").await?)?)
    }

    pub async fn instance(&self, id: &str) -> Result<Instance, RotkoError> {
        Ok(serde_json::from_value(
            self.get(&format!("/v1/instances/{id}")).await?,
        )?)
    }

    pub async fn delete_instance(&self, id: &str) -> Result<DeleteResult, RotkoError> {
        Ok(serde_json::from_value(
            self.delete(&format!("/v1/instances/{id}")).await?,
        )?)
    }

    /// rotko-cli VM list. Distinct from the Oxide `/v1/instances` page.
    pub async fn list_vms(&self) -> Result<Value, RotkoError> {
        self.get("/v1/me/vms").await
    }

    /// `start`, `stop`, `reboot`, or `rebuild` on a rented VM id.
    pub async fn vm_action(&self, vmid: &str, action: &str) -> Result<Value, RotkoError> {
        self.post(&format!("/v1/me/vms/{vmid}/{action}"), json!({}))
            .await
    }

    pub async fn resize_vm(
        &self,
        vmid: &str,
        vcpu: f64,
        ram_gb: f64,
        disk_gb: u64,
    ) -> Result<Value, RotkoError> {
        self.post(
            &format!("/v1/me/vms/{vmid}/resize"),
            json!({ "vcpu": vcpu, "ram_gb": ram_gb, "disk_gb": disk_gb }),
        )
        .await
    }

    pub async fn delete_vm(&self, vmid: &str) -> Result<Value, RotkoError> {
        self.delete(&format!("/v1/me/vms/{vmid}")).await
    }

    pub async fn instance_power(&self, id: &str, action: &str) -> Result<Instance, RotkoError> {
        let v = self
            .post(&format!("/v1/instances/{id}/{action}"), json!({}))
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    pub async fn resize(&self, id: &str, body: &ResizeRequest) -> Result<Instance, RotkoError> {
        let v = self
            .post(
                &format!("/v1/instances/{id}/resize"),
                serde_json::to_value(body)?,
            )
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    pub async fn rebuild(&self, id: &str) -> Result<Instance, RotkoError> {
        Ok(serde_json::from_value(
            self.post(&format!("/v1/instances/{id}/rebuild"), json!({}))
                .await?,
        )?)
    }

    pub async fn snapshots(&self, id: &str) -> Result<SnapshotPage, RotkoError> {
        Ok(serde_json::from_value(
            self.get(&format!("/v1/instances/{id}/snapshots")).await?,
        )?)
    }

    pub async fn create_snapshot(
        &self,
        id: &str,
        body: &SnapshotCreate,
    ) -> Result<Snapshot, RotkoError> {
        Ok(serde_json::from_value(
            self.post(
                &format!("/v1/instances/{id}/snapshots"),
                serde_json::to_value(body)?,
            )
            .await?,
        )?)
    }

    pub async fn restore_snapshot(&self, id: &str, snapshot: &str) -> Result<Instance, RotkoError> {
        Ok(serde_json::from_value(
            self.post(
                &format!("/v1/instances/{id}/snapshots/{snapshot}/restore"),
                json!({}),
            )
            .await?,
        )?)
    }

    pub async fn disks(&self, id: &str) -> Result<DiskPage, RotkoError> {
        Ok(serde_json::from_value(
            self.get(&format!("/v1/instances/{id}/disks")).await?,
        )?)
    }

    pub async fn create_disk(&self, id: &str, body: &DiskCreate) -> Result<DiskChange, RotkoError> {
        Ok(serde_json::from_value(
            self.post(
                &format!("/v1/instances/{id}/disks"),
                serde_json::to_value(body)?,
            )
            .await?,
        )?)
    }

    pub async fn firewall(&self, id: &str) -> Result<FirewallRules, RotkoError> {
        Ok(serde_json::from_value(
            self.get(&format!("/v1/instances/{id}/firewall-rules"))
                .await?,
        )?)
    }

    pub async fn put_firewall(
        &self,
        id: &str,
        rules: &FirewallRules,
    ) -> Result<FirewallRules, RotkoError> {
        Ok(serde_json::from_value(
            self.put(
                &format!("/v1/instances/{id}/firewall-rules"),
                serde_json::to_value(rules)?,
            )
            .await?,
        )?)
    }

    pub async fn ssh_keys(&self) -> Result<SshKeyPage, RotkoError> {
        Ok(serde_json::from_value(self.get("/v1/me/ssh-keys").await?)?)
    }

    pub async fn create_ssh_key(&self, body: &SshKeyCreate) -> Result<SshKey, RotkoError> {
        Ok(serde_json::from_value(
            self.post("/v1/me/ssh-keys", serde_json::to_value(body)?)
                .await?,
        )?)
    }

    pub async fn images(&self) -> Result<ImagePage, RotkoError> {
        Ok(serde_json::from_value(self.get("/v1/images").await?)?)
    }

    pub async fn vpcs(&self) -> Result<VpcPage, RotkoError> {
        Ok(serde_json::from_value(self.get("/v1/vpcs").await?)?)
    }

    pub async fn create_vpc(&self, body: &VpcCreate) -> Result<Vpc, RotkoError> {
        let v = self.post("/v1/vpcs", serde_json::to_value(body)?).await?;
        Ok(serde_json::from_value(v)?)
    }
}

/// Order JSON. Optional config fields that are unset are omitted, matching rotko-cli.
pub fn vm_order_body(cfg: &VmConfig) -> Value {
    let mut config = serde_json::to_value(cfg).unwrap_or(Value::Null);
    if let Some(obj) = config.as_object_mut() {
        obj.retain(|_, v| !v.is_null());
    }
    json!({
        "product": "vm",
        "email": "",
        "method": "zcash",
        "config": config
    })
}

pub fn order_from_json(v: &Value) -> Result<Order, RotkoError> {
    let mut v = v.clone();
    if let Some(pay) = v.get_mut("payment") {
        if let Some(amount) = pay.get("amount") {
            let z = zatoshi(amount);
            pay["amount"] = json!(z);
        }
    }
    Ok(serde_json::from_value(v)?)
}

pub fn zatoshi(v: &Value) -> u64 {
    if let Some(n) = v.as_u64() {
        return n;
    }
    if let Some(s) = v.as_str() {
        if let Ok(n) = s.parse::<u64>() {
            return n;
        }
    }
    v.as_f64().unwrap_or(0.0) as u64
}

pub fn server_from_json(v: &Value) -> ServerAccess {
    let gateway = v["ssh_gateway"]["command"]
        .as_str()
        .or(v["ssh_gateway_command"].as_str())
        .unwrap_or("")
        .to_string();
    ServerAccess {
        vmid: v["vmid"].as_str().unwrap_or("").to_string(),
        user: v["user"].as_str().unwrap_or("").to_string(),
        ipv4: v["ipv4"]
            .as_str()
            .or(v["ipv4_address"].as_str())
            .unwrap_or("")
            .to_string(),
        ipv6: v["ipv6"]
            .as_str()
            .or(v["ipv6_address"].as_str())
            .unwrap_or("")
            .to_string(),
        ssh: v["ssh"].as_str().unwrap_or("").to_string(),
        ssh_gateway_command: gateway,
        hostname: v["hostname"].as_str().unwrap_or("").to_string(),
    }
}

pub fn ssh_command(server: &ServerAccess) -> Option<String> {
    if !server.ssh.is_empty() {
        return Some(server.ssh.clone());
    }
    if !server.ssh_gateway_command.is_empty() {
        return Some(server.ssh_gateway_command.clone());
    }
    let user = if server.user.is_empty() {
        "debian"
    } else {
        &server.user
    };
    if !server.ipv4.is_empty() {
        return Some(format!("ssh {user}@{}", server.ipv4));
    }
    if !server.ipv6.is_empty() {
        return Some(format!("ssh {user}@{}", server.ipv6));
    }
    None
}

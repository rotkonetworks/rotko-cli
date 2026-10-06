//! `rotko`: deploy and manage Rotko Cloud servers from the terminal.
//!
//! Sign-in is your SSH key: the API hands out a challenge, `ssh-keygen -Y sign`
//! signs it (so ssh-agent, passphrases and hardware keys all just work), and the
//! session token is cached in ~/.config/rotko/session.json.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const SSH_NAMESPACE: &str = "rotko.net";

#[derive(Parser)]
#[command(name = "rotko", version, about = "Rotko Cloud from the terminal")]
struct Cli {
    /// API base URL.
    #[arg(long, env = "ROTKO_API", default_value = "https://api.rotko.net", global = true)]
    api: String,
    /// SSH public key to sign in with (default: first of ~/.ssh/id_ed25519.pub,
    /// id_ecdsa.pub, id_rsa.pub).
    #[arg(long, env = "ROTKO_KEY", global = true)]
    key: Option<PathBuf>,
    /// Print machine-readable JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Sign in with your SSH key.
    Auth,
    /// Show the rate card.
    Price,
    /// Launch a free 30-minute trial VM.
    Trial,
    /// Configure, pay for and start a server.
    Deploy(DeployArgs),
    /// Check an order (payment and provisioning status).
    Status { order: String },
    /// Pay an existing Zcash order from your zcli wallet and wait for the server.
    Pay {
        order: String,
        #[command(flatten)]
        zcli: ZcliPay,
        /// Don't wait for the server after paying.
        #[arg(long)]
        no_wait: bool,
    },
    /// List your servers.
    Ls,
    /// Open an SSH session to one of your servers.
    Ssh { vmid: u32 },
}

#[derive(clap::Args)]
struct DeployArgs {
    /// CPU generation.
    #[arg(long, value_enum, default_value_t = Class::Zen2)]
    cpu: Class,
    /// vCPUs: 0.25, 0.5, 1, 2, 4, 8, 16 or 32.
    #[arg(long, default_value_t = 1.0)]
    vcpu: f64,
    /// Memory in GB: 0.5, 1, 2, 4 … 128.
    #[arg(long, default_value_t = 2.0)]
    ram: f64,
    /// Total NVMe in GB (25 included, up to 2048).
    #[arg(long, default_value_t = 25)]
    disk: u32,
    /// Pinned cores instead of shared (1 vCPU or more).
    #[arg(long)]
    dedicated: bool,
    /// Add a public IPv4 address.
    #[arg(long)]
    ipv4: bool,
    /// Hostname.
    #[arg(long)]
    name: Option<String>,
    /// How to pay.
    #[arg(long, value_enum, default_value_t = Pay::Zec)]
    pay: Pay,
    /// Don't ask for confirmation.
    #[arg(short, long)]
    yes: bool,
    /// Don't wait for payment and provisioning.
    #[arg(long)]
    no_wait: bool,
    #[command(flatten)]
    zcli: ZcliPay,
}

/// Pay a Zcash invoice from your own zcli wallet, without leaving the terminal.
#[derive(clap::Args, Clone)]
struct ZcliPay {
    /// Pay the shielded invoice with `zcli tx send` (your zcli wallet must hold
    /// the amount plus the network fee).
    #[arg(long)]
    pay_with_zcli: bool,
    /// Build and prove the zcli payment but don't broadcast it.
    #[arg(long, requires = "pay_with_zcli")]
    dry_run_payment: bool,
    /// zcli binary.
    #[arg(long, env = "ROTKO_ZCLI", default_value = "zcli")]
    zcli_bin: String,
}

#[derive(Clone, Copy, ValueEnum)]
enum Class {
    Zen2,
    Zen3,
    Zen4,
}

impl Class {
    fn id(self) -> &'static str {
        match self {
            Class::Zen2 => "zen2",
            Class::Zen3 => "zen3",
            Class::Zen4 => "zen4",
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Pay {
    /// Shielded Zcash (default).
    Zec,
    Usdc,
    Usdt,
    Dot,
}

impl Pay {
    fn method(self) -> &'static str {
        match self {
            Pay::Zec => "zcash",
            Pay::Usdc => "usdc_polkadot",
            Pay::Usdt => "usdt_polkadot",
            Pay::Dot => "dot",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Session {
    token: String,
    identity: String,
    expires_at: i64,
    api: String,
}

struct Client {
    api: String,
    http: reqwest::blocking::Client,
    token: Option<String>,
}

impl Client {
    fn new(api: &str) -> Result<Self> {
        Ok(Self {
            api: api.trim_end_matches('/').to_string(),
            http: reqwest::blocking::Client::builder()
                .user_agent(concat!("rotko-cli/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(60))
                .build()?,
            token: None,
        })
    }

    fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
        let mut req = self.http.request(method, format!("{}{path}", self.api));
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().with_context(|| format!("can't reach {}", self.api))?;
        let status = res.status();
        let v: Value = res.json().unwrap_or(Value::Null);
        if !status.is_success() {
            let msg = v["message"].as_str().or(v["error"].as_str()).unwrap_or("request failed");
            let msg = msg.strip_prefix("bad request: ").unwrap_or(msg);
            if status.as_u16() == 401 {
                bail!("{msg} (run `rotko auth`)");
            }
            bail!("{msg}");
        }
        Ok(v)
    }

    fn get(&self, path: &str) -> Result<Value> {
        self.call(reqwest::Method::GET, path, None)
    }

    fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.call(reqwest::Method::POST, path, Some(body))
    }
}

fn session_path() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .ok_or_else(|| anyhow!("no config directory"))?
        .join("rotko")
        .join("session.json"))
}

fn load_session(api: &str) -> Option<Session> {
    let s: Session = serde_json::from_str(&std::fs::read_to_string(session_path().ok()?).ok()?).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    (s.api == api && s.expires_at > now).then_some(s)
}

fn save_session(s: &Session) -> Result<()> {
    let p = session_path()?;
    std::fs::create_dir_all(p.parent().unwrap())?;
    let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(&p)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(serde_json::to_string_pretty(s)?.as_bytes())?;
    Ok(())
}

/// The public key file to use, explicit or the first common default.
fn pubkey_path(explicit: &Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.clone());
    }
    let ssh = dirs::home_dir().ok_or_else(|| anyhow!("no home directory"))?.join(".ssh");
    for name in ["id_ed25519.pub", "id_ecdsa.pub", "id_rsa.pub"] {
        let p = ssh.join(name);
        if p.exists() {
            return Ok(p);
        }
    }
    bail!("no SSH key found in ~/.ssh. Create a separate one with `ssh-keygen -t ed25519 -f ~/.ssh/rotko` (your other keys stay untouched) and pass --key ~/.ssh/rotko.pub")
}

/// Sign `message` with ssh-keygen. Uses the private key next to the .pub when
/// present; otherwise ssh-keygen finds the key in ssh-agent from the .pub.
fn ssh_sign(pubkey: &Path, message: &str) -> Result<String> {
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

fn auth(c: &Client, key: &Option<PathBuf>) -> Result<Session> {
    let path = pubkey_path(key)?;
    let public_key = std::fs::read_to_string(&path)
        .with_context(|| format!("can't read {}", path.display()))?
        .trim()
        .to_string();
    let ch = c.post("/v1/auth/ssh/challenge", json!({ "public_key": public_key }))?;
    let message = ch["message"].as_str().ok_or_else(|| anyhow!("bad challenge"))?;
    let signature = ssh_sign(&path, message)?;
    let s = c.post(
        "/v1/auth/ssh/verify",
        json!({ "public_key": public_key, "signature": signature }),
    )?;
    let session = Session {
        token: s["token"].as_str().unwrap_or_default().to_string(),
        identity: s["identity"].as_str().unwrap_or_default().to_string(),
        expires_at: s["expires_at"].as_i64().unwrap_or(0),
        api: c.api.clone(),
    };
    save_session(&session)?;
    Ok(session)
}

/// A signed-in client: reuses the cached session, else signs in now.
fn signed_in(cli: &Cli) -> Result<Client> {
    let mut c = Client::new(&cli.api)?;
    let s = match load_session(&c.api) {
        Some(s) => s,
        None => auth(&c, &cli.key)?,
    };
    c.token = Some(s.token);
    Ok(c)
}

fn usd(n: f64) -> String {
    format!("${n:.2}")
}

/// Chain-native amount → human units for the methods we offer.
fn amount_label(method: &str, amount: &str) -> String {
    let n: f64 = amount.parse().unwrap_or(0.0);
    match method {
        "usdc_polkadot" => format!("{:.2} USDC", n / 1e6),
        "usdt_polkadot" => format!("{:.2} USDT", n / 1e6),
        "dot" => format!("{:.4} DOT", n / 1e10),
        "zcash" => format!("{:.8} ZEC", n / 1e8),
        _ => format!("{amount} ({method})"),
    }
}

fn print(json_out: bool, v: &Value, text: impl FnOnce()) {
    if json_out {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
    } else {
        text();
    }
}

fn wait_for_order(c: &Client, id: &str, quiet: bool) -> Result<Value> {
    let mut last = String::new();
    for _ in 0..450 {
        let o = c.get(&format!("/v1/orders/{id}"))?;
        let status = o["status"].as_str().unwrap_or("").to_string();
        if status != last && !quiet {
            eprintln!("  {}", match status.as_str() {
                "pending_payment" => "waiting for payment…",
                "paid" => "payment confirmed",
                "provisioning" => "starting your server…",
                "active" => "ready",
                "failed" => "failed",
                other => other,
            });
            last = status.clone();
        }
        match status.as_str() {
            "active" => return Ok(o),
            "failed" => bail!("provisioning failed for order {id}; contact support@rotko.net"),
            "expired" => bail!("order {id} expired"),
            _ => std::thread::sleep(Duration::from_secs(4)),
        }
    }
    bail!("still waiting; check later with `rotko status {id}`")
}

fn find_vm(c: &Client, vmid: u32) -> Result<Value> {
    let vms = c.get("/v1/me/vms")?;
    vms.as_array()
        .and_then(|a| a.iter().find(|v| v["vmid"].as_u64() == Some(vmid as u64)).cloned())
        .ok_or_else(|| anyhow!("no server {vmid} on your account"))
}

/// How to reach a server: its IPv6 address, else the IPv4 SSH gateway.
fn ssh_command(vm: &Value) -> Option<String> {
    match vm["ipv6"].as_str().filter(|a| !a.is_empty()) {
        Some(ip) => Some(format!("ssh root@{ip}")),
        None => vm["ssh_gateway"]["command"].as_str().map(str::to_string),
    }
}

fn run(cli: Cli) -> Result<()> {
    match &cli.cmd {
        Cmd::Auth => {
            let c = Client::new(&cli.api)?;
            let s = auth(&c, &cli.key)?;
            print(cli.json, &json!({ "identity": s.identity }), || {
                println!("Signed in as {}", s.identity)
            });
        }
        Cmd::Price => {
            let cat = Client::new(&cli.api)?.get("/v1/catalog")?;
            let r = &cat["rates"];
            print(cli.json, r, || {
                println!("per month         shared   dedicated");
                for (id, label) in [("zen2", "Zen 2"), ("zen3", "Zen 3"), ("zen4", "Zen 4")] {
                    let cls = &r["classes"][id];
                    println!(
                        "vCPU {label:<11}  {:>7}  {:>9}",
                        usd(cls["shared"].as_f64().unwrap_or(0.0)),
                        usd(cls["dedicated"].as_f64().unwrap_or(0.0))
                    );
                }
                println!("memory per GB     {:>7}", usd(r["ram_gb"].as_f64().unwrap_or(0.0)));
                println!("NVMe per GB       {:>7}  (over {} GB)", usd(r["disk_gb"].as_f64().unwrap_or(0.0)), r["included_disk_gb"].as_f64().unwrap_or(0.0));
                println!("IPv4              {:>7}", usd(r["ipv4"].as_f64().unwrap_or(0.0)));
                println!("traffic per TB    {:>7}  (over {} TB)", usd(r["traffic_tb"].as_f64().unwrap_or(0.0)), r["included_traffic_tb"].as_f64().unwrap_or(0.0));
                let l = &r["launch"];
                println!(
                    "\nLaunch offer: {}% off for the first {} servers, {} months.",
                    (l["discount"].as_f64().unwrap_or(0.0) * 100.0).round(),
                    l["servers"],
                    l["months"]
                );
            });
        }
        Cmd::Trial => {
            let c = signed_in(&cli)?;
            let key = std::fs::read_to_string(pubkey_path(&cli.key)?)?;
            let t = c.post("/v1/trial", json!({ "ssh_key": key.trim() }))?;
            print(cli.json, &t, || {
                println!("Trial server {} is starting.", t["vmid"]);
                println!("  {}", t["ssh"].as_str().unwrap_or(""));
                if let Some(gw) = t["ssh_gateway"]["command"].as_str() {
                    println!("  {gw}   (from an IPv4-only network)");
                }
                println!("Free for 30 minutes. Keep it with `rotko status {}` after paying.", t["keep"]["order_id"].as_str().unwrap_or(""));
            });
        }
        Cmd::Deploy(a) => deploy(&cli, a)?,
        Cmd::Pay { order, zcli, no_wait } => {
            let c = signed_in(&cli)?;
            let o = c.get(&format!("/v1/orders/{order}"))?;
            if o["status"].as_str() != Some("pending_payment") {
                bail!("order {order} is {}, nothing to pay", o["status"].as_str().unwrap_or("?"));
            }
            if !zcli.pay_with_zcli {
                bail!("add --pay-with-zcli to pay from your zcli wallet");
            }
            let paid = zcli_pay(zcli, &o, cli.json)?;
            if zcli.dry_run_payment || *no_wait {
                print(cli.json, &json!({ "order": o, "payment": paid, "dry_run": zcli.dry_run_payment }), || {
                    println!("{}", if zcli.dry_run_payment { "Dry run OK. Nothing was sent." } else { "Payment sent." });
                });
                return Ok(());
            }
            finish(&c, &cli, order, paid)?;
        }
        Cmd::Status { order } => {
            let c = signed_in(&cli)?;
            let o = c.get(&format!("/v1/orders/{order}"))?;
            print(cli.json, &o, || {
                println!("{}  {}  {}/mo", o["id"].as_str().unwrap_or(""), o["status"].as_str().unwrap_or(""), usd(o["price_usd_month"].as_f64().unwrap_or(0.0)));
            });
        }
        Cmd::Ls => {
            let c = signed_in(&cli)?;
            let vms = c.get("/v1/me/vms")?;
            print(cli.json, &vms, || {
                let list = vms.as_array().cloned().unwrap_or_default();
                if list.is_empty() {
                    println!("No servers yet. Start one with `rotko deploy` or `rotko trial`.");
                }
                for v in list {
                    println!(
                        "{:<6} {:<20} {:<8} {} vCPU  {} GB  {} GB  {}",
                        v["vmid"], v["name"].as_str().unwrap_or(""), v["status"].as_str().unwrap_or("?"),
                        v["vcpu"], v["ram_gb"], v["disk_gb"], v["ipv6"].as_str().unwrap_or("")
                    );
                }
            });
        }
        Cmd::Ssh { vmid } => {
            let c = signed_in(&cli)?;
            let cmd = ssh_command(&find_vm(&c, *vmid)?)
                .ok_or_else(|| anyhow!("server {vmid} has no address yet"))?;
            let mut parts = cmd.split_whitespace();
            let prog = parts.next().unwrap_or("ssh");
            let status = Command::new(prog).args(parts).status()?;
            std::process::exit(status.code().unwrap_or(1));
        }
    }
    Ok(())
}

/// Send the exact invoice amount to the order's shielded address with zcli.
/// Returns the txid (or the dry-run report).
fn zcli_pay(z: &ZcliPay, order: &Value, quiet: bool) -> Result<Value> {
    let p = &order["payment"];
    if p["method"].as_str() != Some("zcash") {
        bail!("order {} isn't a Zcash order; --pay-with-zcli only pays Zcash invoices", order["id"]);
    }
    let zat: u64 = p["amount"].as_str().unwrap_or("0").parse().unwrap_or(0);
    let dest = p["destination"].as_str().unwrap_or_default();
    if zat == 0 || dest.is_empty() {
        bail!("order has no payable Zcash invoice");
    }
    let zec = format!("{}.{:08}", zat / 100_000_000, zat % 100_000_000);
    let memo = format!("rotko order {}", order["id"].as_str().unwrap_or(""));
    // Catch the wallet up first: a wallet that hasn't seen its own last spend
    // builds a transaction from a spent note and the network rejects it.
    if !quiet {
        eprintln!("  syncing zcli wallet…");
    }
    let sync = Command::new(&z.zcli_bin)
        .args(["--json", "init", "sync"])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("can't run {} (install zcli or set ROTKO_ZCLI)", z.zcli_bin))?;
    if !sync.status.success() {
        bail!(
            "zcli wallet sync failed: {}",
            String::from_utf8_lossy(&sync.stderr).trim()
        );
    }
    let mut cmd = Command::new(&z.zcli_bin);
    cmd.args(["--json", "transaction", "send", &zec, dest, "--memo", &memo]);
    if z.dry_run_payment {
        cmd.arg("--dry-run");
    }
    if !quiet {
        eprintln!("  paying {zec} ZEC with zcli{}…", if z.dry_run_payment { " (dry run)" } else { "" });
    }
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("can't run {} (install zcli or set ROTKO_ZCLI)", z.zcli_bin))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut parsed: Value =
        serde_json::from_str(stdout.trim()).unwrap_or(json!({ "raw": stdout.trim() }));
    // The raw transaction is kilobytes of hex nobody needs in a deploy report.
    if let Some(o) = parsed.as_object_mut() {
        o.remove("tx_hex");
    }
    if !out.status.success() || parsed.get("error").is_some() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stderr_json: Value = serde_json::from_str(stderr.trim()).unwrap_or(Value::Null);
        let why = parsed["error"]
            .as_str()
            .or(stderr_json["error"].as_str())
            .map(str::to_string)
            .unwrap_or_else(|| stderr.trim().to_string());
        bail!("zcli payment failed: {why}");
    }
    Ok(parsed)
}

/// Wait for an order to finish provisioning and report how to reach it.
fn finish(c: &Client, cli: &Cli, id: &str, extra: Value) -> Result<()> {
    let done = wait_for_order(c, id, cli.json)?;
    let vmid = done["vmid"].as_u64().unwrap_or(0) as u32;
    let vm = find_vm(c, vmid).unwrap_or(json!({ "vmid": vmid }));
    let ssh = ssh_command(&vm);
    print(cli.json, &json!({ "order": done, "vm": vm, "ssh": ssh, "payment": extra }), || {
        println!("\nServer {vmid} is running.");
        match &ssh {
            Some(cmd) => println!("  {cmd}"),
            None => println!("  Its address will show in `rotko ls` in a moment."),
        }
    });
    Ok(())
}

fn deploy(cli: &Cli, a: &DeployArgs) -> Result<()> {
    let c = signed_in(cli)?;
    let key = std::fs::read_to_string(pubkey_path(&cli.key)?)?;
    let mode = if a.dedicated { "dedicated" } else { "shared" };
    let mut config = json!({
        "node_class": a.cpu.id(),
        "cpu_mode": mode,
        "vcpu": a.vcpu,
        "ram_gb": a.ram,
        "extra_nvme_gb": a.disk.saturating_sub(25),
        "traffic_tb": 1,
        "ipv4": a.ipv4,
        "os": "debian",
        "ssh_key": key.trim(),
    });
    if let Some(n) = &a.name {
        config["hostname"] = json!(n);
    }

    if !a.yes && !cli.json {
        eprintln!(
            "{} vCPU {mode} {}, {} GB memory, {} GB NVMe{}. Order and show payment? [Y/n] ",
            a.vcpu,
            a.cpu.id(),
            a.ram,
            a.disk.max(25),
            if a.ipv4 { ", IPv4" } else { "" }
        );
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if line.trim().eq_ignore_ascii_case("n") {
            bail!("cancelled");
        }
    }

    let order = c.post(
        "/v1/orders",
        json!({ "product": "vm", "config": config, "email": "", "method": a.pay.method() }),
    )?;
    let id = order["id"].as_str().unwrap_or_default().to_string();
    let price = order["price_usd_month"].as_f64().unwrap_or(0.0);

    // Funded accounts skip the deposit: draw the balance or credit line.
    let account = c.get("/v1/me/account").unwrap_or(Value::Null);
    let on_credit = account["available_usd"].as_f64().unwrap_or(0.0) >= price
        && c.post(&format!("/v1/me/orders/{id}/settle-credit"), json!({})).is_ok();

    // Pay from the local zcli wallet when asked (Zcash orders only).
    let mut paid = Value::Null;
    if a.zcli.pay_with_zcli && !on_credit {
        if !cli.json {
            println!("Order {id}: {}/mo", usd(price));
        }
        paid = zcli_pay(&a.zcli, &order, cli.json)?;
        if a.zcli.dry_run_payment {
            print(cli.json, &json!({ "order": order, "payment": paid, "dry_run": true }), || {
                println!("Dry run OK: the payment builds and proves. Nothing was sent.");
                println!("Pay for real with `rotko pay {id} --pay-with-zcli`.");
            });
            return Ok(());
        }
    } else if !cli.json {
        println!("Order {id}: {}/mo", usd(price));
        if on_credit {
            println!("Paid from your account balance.");
        } else {
            let p = &order["payment"];
            let method = p["method"].as_str().unwrap_or("");
            let amount = p["amount"].as_str().unwrap_or("0");
            let dest = p["destination"].as_str().unwrap_or("?");
            println!("\nSend exactly {} to", amount_label(method, amount));
            println!("  {dest}");
            if method == "zcash" {
                let zec = amount.parse::<f64>().unwrap_or(0.0) / 1e8;
                println!("(shielded, made for this order). Or open in your wallet:");
                println!("  zcash:{dest}?amount={zec:.8}");
                println!("Or let rotko pay it: `rotko pay {id} --pay-with-zcli`.");
                println!("This pays the first month.\n");
            } else {
                println!("on Polkadot Asset Hub. This pays the first month.\n");
            }
        }
    }
    if a.no_wait {
        print(cli.json, &json!({ "order": order, "payment": paid }), || {
            println!("Check progress with `rotko status {id}`.");
        });
        return Ok(());
    }
    finish(&c, cli, &id, paid)
}

fn main() {
    let cli = Cli::parse();
    let json_out = cli.json;
    if let Err(e) = run(cli) {
        if json_out {
            println!("{}", json!({ "error": format!("{e:#}") }));
        } else {
            eprintln!("rotko: {e:#}");
        }
        std::process::exit(1);
    }
}

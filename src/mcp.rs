//! Local stdio MCP server (`rotko mcp`) for AI agents with shell/SSH/zcli access.
//!
//! Speaks line-delimited JSON-RPC 2.0 (MCP `2025-03-26`) on stdin/stdout with zero
//! extra crate dependencies. Automatically authenticates with the user's SSH key
//! (cached in `~/.config/rotko/session.json`) and can settle invoices from account
//! credit OR autonomously pay shielded Zcash via local `zcli`.

use std::io::{self, BufRead, Write};

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

use crate::{
    build_vm_config_from_json, find_vm, pubkey_path, signed_in, ssh_command, zcli_pay, Cli, Client,
    ZcliPay,
};

const PROTOCOL_VERSION: &str = "2025-03-26";

const INSTRUCTIONS: &str = "\
Local Rotko Cloud MCP server (auto-authenticated via your SSH key, with optional local zcli Zcash payment). \
Call rotko_catalog or rotko_quote first (presets: agentic-desktop, hermes, micro), \
then rotko_trial (free 30-min server) or rotko_deploy (default NixOS 25.11; set pay_with_zcli=true to pay shielded ZEC directly, or dry_run_payment=true to verify funds first).";

pub fn run_stdio(cli: &Cli) -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                writeln!(out, "{err}")?;
                out.flush()?;
                continue;
            }
        };

        // Notifications have no `id` and expect no reply.
        let Some(id) = req.get("id").cloned() else {
            continue;
        };
        let method = req["method"].as_str().unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let resp = handle_rpc(cli, id, method, params);
        writeln!(out, "{resp}")?;
        out.flush()?;
    }
    Ok(())
}

pub fn handle_rpc(cli: &Cli, id: Value, method: &str, params: Value) -> Value {
    let res = match method {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": {
                "name": "rotko-cli",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": INSTRUCTIONS
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(cli, name, args) {
                Ok(val) => {
                    let text =
                        serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
                    Ok(json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": val,
                        "isError": false
                    }))
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    Ok(json!({
                        "content": [{ "type": "text", "text": msg }],
                        "structuredContent": { "error": msg },
                        "isError": true
                    }))
                }
            }
        }
        other => Err((-32601, format!("method not found: {other}"))),
    };

    match res {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    }
}

fn read_default_pubkey(cli: &Cli, args: &Value) -> Result<String> {
    if let Some(k) = args.get("ssh_key").and_then(Value::as_str) {
        if !k.trim().is_empty() {
            return Ok(k.trim().to_string());
        }
    }
    let path = pubkey_path(&cli.key)?;
    Ok(std::fs::read_to_string(&path)?.trim().to_string())
}

fn call_tool(cli: &Cli, name: &str, args: Value) -> Result<Value> {
    match name {
        "rotko_catalog" => {
            let c = Client::new(&cli.api)?;
            let mut cat = c.get("/v1/catalog")?;
            if let Some(obj) = cat.as_object_mut() {
                obj.insert("presets".into(), crate::presets_json());
            }
            Ok(cat)
        }

        "rotko_quote" => {
            let c = Client::new(&cli.api)?;
            // Ask the server's /mcp quote if available, else compute from /v1/catalog.
            let cfg = build_vm_config_from_json(&args, None);
            let cat = c.get("/v1/catalog")?;
            let r = &cat["rates"];
            let cls = cfg["node_class"].as_str().unwrap_or("zen2");
            let mode = cfg["cpu_mode"].as_str().unwrap_or("shared");
            let vcpu = cfg["vcpu"].as_f64().unwrap_or(1.0);
            let ram_gb = cfg["ram_gb"].as_f64().unwrap_or(2.0);
            let extra_nvme = cfg["extra_nvme_gb"].as_f64().unwrap_or(0.0);
            let ipv4 = cfg["ipv4"].as_bool().unwrap_or(false);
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
                "config": cfg,
                "list_usd_month": list,
                "price_usd_month": final_usd,
                "launch_remaining": launch_rem
            }))
        }

        "rotko_trial" => {
            let c = signed_in(cli)?;
            let key = read_default_pubkey(cli, &args)?;
            c.post("/v1/trial", json!({ "ssh_key": key }))
        }

        "rotko_deploy" => {
            let c = signed_in(cli)?;
            let key = read_default_pubkey(cli, &args)?;
            let cfg = build_vm_config_from_json(&args, Some(&key));
            let method = match args
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("zcash")
            {
                "zcash" | "zec" => "zcash",
                "usdc" | "usdc_polkadot" => "usdc_polkadot",
                "usdt" | "usdt_polkadot" => "usdt_polkadot",
                "dot" => "dot",
                other => bail!("unsupported method {other:?}"),
            };

            let order = c.post(
                "/v1/orders",
                json!({ "product": "vm", "config": cfg, "email": "", "method": method }),
            )?;
            let id = order["id"].as_str().unwrap_or_default().to_string();
            let price = order["price_usd_month"].as_f64().unwrap_or(0.0);

            // Auto-settle from balance/credit if available and requested (default true).
            let allow_credit = args
                .get("pay_with_credit")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let account = c.get("/v1/me/account").unwrap_or(Value::Null);
            let on_credit = allow_credit
                && account["available_usd"].as_f64().unwrap_or(0.0) >= price
                && c.post(&format!("/v1/me/orders/{id}/settle-credit"), json!({}))
                    .is_ok();

            let pay_with_zcli = args
                .get("pay_with_zcli")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let dry_run_payment = args
                .get("dry_run_payment")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let mut payment = Value::Null;
            if pay_with_zcli && !on_credit {
                let z = ZcliPay {
                    pay_with_zcli: true,
                    dry_run_payment,
                    zcli_bin: std::env::var("ROTKO_ZCLI").unwrap_or_else(|_| "zcli".into()),
                };
                payment = zcli_pay(&z, &order, true)?;
            }

            Ok(json!({
                "order": order,
                "settled_with_credit": on_credit,
                "payment": payment,
                "dry_run": dry_run_payment,
                "next_step": if on_credit || (pay_with_zcli && !dry_run_payment) {
                    format!("Poll rotko_order_status with order_id={id} until status='active'.")
                } else {
                    format!("Pay the shielded invoice (or call rotko_pay with order_id={id}, pay_with_zcli=true), then poll rotko_order_status.")
                }
            }))
        }

        "rotko_pay" => {
            let c = signed_in(cli)?;
            let order_id = args["order_id"]
                .as_str()
                .ok_or_else(|| anyhow!("order_id is required"))?;
            let dry_run = args
                .get("dry_run_payment")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let order = c.get(&format!("/v1/orders/{order_id}"))?;
            if order["status"].as_str() != Some("pending_payment") {
                bail!(
                    "order {order_id} is {}, nothing to pay",
                    order["status"].as_str().unwrap_or("?")
                );
            }
            let z = ZcliPay {
                pay_with_zcli: true,
                dry_run_payment: dry_run,
                zcli_bin: std::env::var("ROTKO_ZCLI").unwrap_or_else(|_| "zcli".into()),
            };
            let paid = zcli_pay(&z, &order, true)?;
            Ok(json!({ "order": order, "payment": paid, "dry_run": dry_run }))
        }

        "rotko_order_status" => {
            let c = signed_in(cli)?;
            let order_id = args["order_id"]
                .as_str()
                .ok_or_else(|| anyhow!("order_id is required"))?;
            let order = c.get(&format!("/v1/orders/{order_id}"))?;
            let vm = order["vmid"]
                .as_u64()
                .and_then(|v| find_vm(&c, v as u32).ok());
            let ssh = vm.as_ref().and_then(ssh_command);
            Ok(json!({ "order": order, "vm": vm, "ssh": ssh }))
        }

        "rotko_vms" => {
            let c = signed_in(cli)?;
            let vms = c.get("/v1/me/vms")?;
            Ok(json!({ "vms": vms }))
        }

        "rotko_vm_manage" => {
            let c = signed_in(cli)?;
            let vmid = args["vmid"]
                .as_u64()
                .ok_or_else(|| anyhow!("vmid (integer) is required"))? as u32;
            let action = args["action"]
                .as_str()
                .ok_or_else(|| anyhow!("action is required"))?;
            match action {
                "start" => c.post(&format!("/v1/me/vms/{vmid}/start"), json!({})),
                "stop" => c.post(&format!("/v1/me/vms/{vmid}/stop"), json!({})),
                "reboot" => c.post(&format!("/v1/me/vms/{vmid}/reboot"), json!({})),
                "rename" => {
                    let name = args["name"]
                        .as_str()
                        .ok_or_else(|| anyhow!("name is required for rename"))?;
                    c.post(&format!("/v1/me/vms/{vmid}/rename"), json!({ "name": name }))
                }
                "destroy" => c.call(reqwest::Method::DELETE, &format!("/v1/me/vms/{vmid}"), None),
                "desktop_url" | "app_url" => {
                    c.post(&format!("/v1/me/vms/{vmid}/app-ticket"), json!({}))
                }
                "nixos_get" => c.get(&format!("/v1/me/vms/{vmid}/nixos")),
                "nixos_apply" => {
                    let cfg = args
                        .get("nixos_config")
                        .cloned()
                        .ok_or_else(|| anyhow!("nixos_config is required"))?;
                    c.post(&format!("/v1/me/vms/{vmid}/nixos"), cfg)
                }
                "nixos_upgrade" => c.post(&format!("/v1/me/vms/{vmid}/nixos/upgrade"), json!({})),
                "nixos_rollback" => c.post(&format!("/v1/me/vms/{vmid}/nixos/rollback"), json!({})),
                other => bail!("unknown action {other:?}"),
            }
        }

        other => bail!("unknown tool: {other}"),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "rotko_catalog",
            "description": "Fetch live Rotko Cloud pricing, presets (agentic-desktop, hermes, micro), OS images (nixos, debian), and capacity.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "rotko_quote",
            "description": "Quote exact monthly USD price for a preset or custom VM before ordering.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "preset": { "type": "string", "enum": ["agentic-desktop", "hermes", "micro"] },
                    "node_class": { "type": "string", "enum": ["zen2", "zen3", "zen4"], "default": "zen2" },
                    "vcpu": { "type": "number" },
                    "ram_gb": { "type": "number" },
                    "disk_gb": { "type": "integer" },
                    "os": { "type": "string", "enum": ["nixos", "debian"] },
                    "app": { "type": "string", "enum": ["desktop", "hermes", "none"] },
                    "access_mode": { "type": "string", "enum": ["managed", "sovereign"], "default": "managed" }
                }
            }
        },
        {
            "name": "rotko_trial",
            "description": "Launch a free 30-minute trial VM using your local SSH key.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ssh_key": { "type": "string", "description": "Optional override; defaults to local ~/.ssh key" }
                }
            }
        },
        {
            "name": "rotko_deploy",
            "description": "Order a new KVM server (default NixOS 25.11). Set preset='agentic-desktop' for the browser-accessible XFCE/noVNC desktop (~$20/mo). Automatically uses account credit if available; set pay_with_zcli=true to pay shielded ZEC from your local zcli wallet (or dry_run_payment=true to verify without sending).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "preset": { "type": "string", "enum": ["agentic-desktop", "hermes", "micro"] },
                    "node_class": { "type": "string", "enum": ["zen2", "zen3", "zen4"], "default": "zen2" },
                    "vcpu": { "type": "number" },
                    "ram_gb": { "type": "number" },
                    "disk_gb": { "type": "integer" },
                    "os": { "type": "string", "enum": ["nixos", "debian"] },
                    "app": { "type": "string", "enum": ["desktop", "hermes", "none"] },
                    "access_mode": { "type": "string", "enum": ["managed", "sovereign"], "default": "managed" },
                    "hostname": { "type": "string" },
                    "ssh_key": { "type": "string" },
                    "method": { "type": "string", "enum": ["zcash", "usdc", "usdt", "dot"], "default": "zcash" },
                    "pay_with_credit": { "type": "boolean", "default": true },
                    "pay_with_zcli": { "type": "boolean", "default": false },
                    "dry_run_payment": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "rotko_pay",
            "description": "Pay an existing pending_payment Zcash order from the local zcli wallet.",
            "inputSchema": {
                "type": "object",
                "required": ["order_id"],
                "properties": {
                    "order_id": { "type": "string" },
                    "dry_run_payment": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "rotko_order_status",
            "description": "Check an order's status and get the VM's IPv6 and SSH command once active.",
            "inputSchema": {
                "type": "object",
                "required": ["order_id"],
                "properties": { "order_id": { "type": "string" } }
            }
        },
        {
            "name": "rotko_vms",
            "description": "List all your Rotko Cloud servers.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "rotko_vm_manage",
            "description": "Control a VM: start, stop, reboot, rename, destroy, desktop_url (mints a 60s authenticated noVNC / Hermes dashboard URL), or NixOS management (nixos_get, nixos_apply, nixos_upgrade, nixos_rollback).",
            "inputSchema": {
                "type": "object",
                "required": ["vmid", "action"],
                "properties": {
                    "vmid": { "type": "integer" },
                    "action": {
                        "type": "string",
                        "enum": ["start", "stop", "reboot", "rename", "destroy", "desktop_url", "nixos_get", "nixos_apply", "nixos_upgrade", "nixos_rollback"]
                    },
                    "name": { "type": "string" },
                    "nixos_config": { "type": "object" }
                }
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdio_mcp_initialize_and_tools_list() {
        let cli = Cli::test_default();
        let init = handle_rpc(&cli, json!(1), "initialize", json!({}));
        assert_eq!(init["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(init["result"]["serverInfo"]["name"], "rotko-cli");

        let list = handle_rpc(&cli, json!(2), "tools/list", json!({}));
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 8);
    }
}

//! Local stdio MCP server (rotko mcp) for AI agents with shell/SSH/zcli access.
//!
//! Speaks line-delimited JSON-RPC 2.0 (MCP 2025-03-26) on stdin/stdout with zero
//! extra crate dependencies. Uses the rotko.v1 protobuf-backed client types from
//! rotko-client, automatically authenticates with the user's SSH key (cached in
//! ~/.config/rotko/session.json), and enforces strict safety defaults so paid or
//! destructive mutations require explicit confirm: true (or default to dry-run).

use std::io::{self, BufRead, Write};

use anyhow::{anyhow, bail, Result};
use rotko::proto;
use rotko::rotko_client::presets as node_presets;
use serde_json::{json, Value};

use crate::{
    build_vm_config_from_json, find_vm, pubkey_path, signed_in, ssh_command, zcli_pay, Cli, Client,
    ZcliPay,
};

const PROTOCOL_VERSION: &str = "2025-03-26";

const INSTRUCTIONS: &str = "\
Local Rotko Cloud MCP server backed by canonical rotko.v1 protobuf types (auto-authenticated via your SSH key, with optional local zcli Zcash payment). \
Call rotko_plan (offline), rotko_catalog, or rotko_quote first (presets: agentic-desktop, chaos-desktop, hermes, micro, penumbra-node, juno-pruned). \
Paid and destructive operations default to dry-run or require confirm=true so funds and servers are never modified accidentally.";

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

        // Notifications have no id and expect no reply.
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

fn require_confirm(args: &Value, action_desc: &str) -> Result<()> {
    if args
        .get("confirm")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        Ok(())
    } else {
        bail!("refusing to {action_desc} without confirm=true")
    }
}

fn all_presets_json() -> Value {
    let mut presets = crate::presets_json()
        .as_array()
        .cloned()
        .unwrap_or_default();
    for wp in node_presets::presets() {
        presets.push(json!({
            "id": wp.id,
            "title": wp.title,
            "vcpu": wp.vcpu,
            "ram_gb": wp.ram_gb,
            "disk_gb": 25 + wp.extra_nvme_gb,
            "extra_nvme_gb": wp.extra_nvme_gb,
            "ipv4": wp.ipv4,
            "os": wp.os,
            "hostname": wp.hostname,
            "access_mode": "sovereign"
        }));
    }
    Value::Array(presets)
}

fn call_tool(cli: &Cli, name: &str, args: Value) -> Result<Value> {
    match name {
        "rotko_plan" => {
            let ssh_key = args.get("ssh_key").and_then(Value::as_str);
            let cfg_val = build_vm_config_from_json(&args, ssh_key);
            let cfg_proto: proto::VmConfig = serde_json::from_value(cfg_val.clone())?;
            let preset_id = args.get("preset").and_then(Value::as_str).unwrap_or("");
            let workload_preset = node_presets::preset_by_id(preset_id);
            Ok(json!({
                "dry_run": true,
                "config": cfg_proto,
                "total_disk_gb": 25 + cfg_proto.extra_nvme_gb,
                "order_body": {
                    "product": "vm",
                    "email": "",
                    "method": args.get("method").and_then(Value::as_str).unwrap_or("zcash"),
                    "config": cfg_val,
                },
                "preset": workload_preset,
                "available_presets": all_presets_json(),
            }))
        }

        "rotko_catalog" => {
            let c = Client::new(&cli.api)?;
            let mut cat = c.catalog()?;
            let _typed: proto::Catalog = serde_json::from_value(cat.clone()).unwrap_or_default();
            if let Some(obj) = cat.as_object_mut() {
                obj.insert("presets".into(), all_presets_json());
            }
            Ok(cat)
        }

        "rotko_quote" => {
            let c = Client::new(&cli.api)?;
            let cfg = build_vm_config_from_json(&args, None);
            c.quote(&cfg)
        }

        "rotko_account" => {
            let c = signed_in(cli)?;
            let account = c.account_proto()?;
            let include_statement = args
                .get("include_statement")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let statement = if include_statement {
                Some(c.statement()?)
            } else {
                None
            };
            Ok(json!({ "account": account, "statement": statement }))
        }

        "rotko_trial" => {
            let c = signed_in(cli)?;
            let key = read_default_pubkey(cli, &args)?;
            c.create_trial(&key)
        }

        "rotko_deploy" => {
            let key = read_default_pubkey(cli, &args).ok();
            let cfg = build_vm_config_from_json(&args, key.as_deref());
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

            let dry_run = args
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let confirmed = args
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if dry_run || !confirmed {
                let proto_cfg: proto::VmConfig = serde_json::from_value(cfg.clone())?;
                return Ok(json!({
                    "dry_run": true,
                    "confirmed": false,
                    "message": "Dry-run plan only (no order created). Pass confirm=true and dry_run=false to place a paid order.",
                    "order_request": {
                        "product": "vm",
                        "config": proto_cfg,
                        "email": "",
                        "method": method
                    }
                }));
            }

            let c = signed_in(cli)?;
            let key = read_default_pubkey(cli, &args)?;
            let cfg = build_vm_config_from_json(&args, Some(&key));

            let order = c.post(
                "/v1/orders",
                json!({ "product": "vm", "config": cfg, "email": "", "method": method }),
            )?;
            let id = order["id"].as_str().unwrap_or_default().to_string();
            let price = order["price_usd_month"].as_f64().unwrap_or(0.0);

            let allow_credit = args
                .get("pay_with_credit")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let account = c.account_proto().ok();
            let on_credit = allow_credit
                && account.as_ref().is_some_and(|a| a.available_usd >= price)
                && c.settle_order_with_credit(&id).is_ok();

            let pay_with_zcli = args
                .get("pay_with_zcli")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let dry_run_payment = args
                .get("dry_run_payment")
                .and_then(Value::as_bool)
                .unwrap_or(!confirmed);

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
                    format!("Pay the shielded invoice (or call rotko_pay with order_id={id}, confirm=true), then poll rotko_order_status.")
                }
            }))
        }

        "rotko_pay" => {
            let order_id = args["order_id"]
                .as_str()
                .ok_or_else(|| anyhow!("order_id is required"))?;
            let confirmed = args
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let dry_run = args
                .get("dry_run_payment")
                .and_then(Value::as_bool)
                .unwrap_or(!confirmed);
            if !dry_run && !confirmed {
                bail!("refusing to send real Zcash payment without confirm=true");
            }
            let c = signed_in(cli)?;
            let order = c.get_order(order_id)?;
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
            let order = c.get_order(order_id)?;
            let vm = order["vmid"]
                .as_u64()
                .and_then(|v| find_vm(&c, v as u32).ok());
            let ssh = vm.as_ref().and_then(ssh_command);
            Ok(json!({ "order": order, "vm": vm, "ssh": ssh }))
        }

        "rotko_vms" => {
            let c = signed_in(cli)?;
            let vms = c.list_vms()?;
            Ok(json!({ "vms": vms }))
        }

        "rotko_vm_manage" => {
            let vmid = args["vmid"]
                .as_u64()
                .ok_or_else(|| anyhow!("vmid (integer) is required"))?
                as u32;
            let action = args["action"]
                .as_str()
                .ok_or_else(|| anyhow!("action is required"))?;
            if action == "destroy" {
                require_confirm(&args, &format!("destroy VM {vmid}"))?;
            }
            let c = signed_in(cli)?;
            match action {
                "start" => c.vm_action(vmid, "start"),
                "stop" => c.vm_action(vmid, "stop"),
                "reboot" => c.vm_action(vmid, "reboot"),
                "rename" => {
                    let name = args["name"]
                        .as_str()
                        .ok_or_else(|| anyhow!("name is required for rename"))?;
                    c.post(
                        &format!("/v1/me/vms/{vmid}/rename"),
                        json!({ "name": name }),
                    )
                }
                "destroy" => c.delete_vm(vmid),
                "desktop_url" | "app_url" => c.mint_app_url(vmid),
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

        "rotko_instances" => {
            let c = signed_in(cli)?;
            if let Some(id) = args.get("instance_id").and_then(Value::as_str) {
                Ok(serde_json::to_value(c.instance(id)?)?)
            } else {
                Ok(serde_json::to_value(c.instances()?)?)
            }
        }

        "rotko_instance_manage" => {
            let id = args["instance_id"]
                .as_str()
                .ok_or_else(|| anyhow!("instance_id is required"))?;
            let action = args["action"]
                .as_str()
                .ok_or_else(|| anyhow!("action is required"))?;
            if matches!(action, "delete" | "rebuild") {
                require_confirm(&args, &format!("{action} instance {id}"))?;
            }
            let c = signed_in(cli)?;
            match action {
                "start" | "stop" | "reboot" | "rebuild" => {
                    Ok(serde_json::to_value(c.instance_power(id, action)?)?)
                }
                "delete" => Ok(serde_json::to_value(c.delete_instance(id)?)?),
                other => bail!("unknown instance action {other:?}"),
            }
        }

        "rotko_disks" => {
            let id = args["instance_id"]
                .as_str()
                .ok_or_else(|| anyhow!("instance_id is required"))?;
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            let c = signed_in(cli)?;
            match action {
                "list" => Ok(serde_json::to_value(c.disks(id)?)?),
                "create" => {
                    let confirmed = args
                        .get("confirm")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let dry_run = args
                        .get("dry_run")
                        .and_then(Value::as_bool)
                        .unwrap_or(!confirmed);
                    let size = args
                        .get("size")
                        .or_else(|| args.get("size_gb"))
                        .and_then(Value::as_i64)
                        .ok_or_else(|| anyhow!("size (GB) is required for disk create"))?;
                    let name = args
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("name is required for disk create"))?
                        .to_string();
                    let body = proto::DiskCreate {
                        name,
                        size,
                        description: args
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        dry_run,
                    };
                    Ok(serde_json::to_value(c.create_disk(id, &body)?)?)
                }
                other => bail!("unknown disks action {other:?}"),
            }
        }

        "rotko_snapshots" => {
            let id = args["instance_id"]
                .as_str()
                .ok_or_else(|| anyhow!("instance_id is required"))?;
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            if action == "restore" {
                require_confirm(&args, &format!("restore snapshot on instance {id}"))?;
            }
            let c = signed_in(cli)?;
            match action {
                "list" => Ok(serde_json::to_value(c.snapshots(id)?)?),
                "create" => {
                    let name = args["name"]
                        .as_str()
                        .ok_or_else(|| anyhow!("name is required for snapshot create"))?
                        .to_string();
                    let body = proto::SnapshotCreate {
                        name,
                        description: args
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    };
                    Ok(serde_json::to_value(c.create_snapshot(id, &body)?)?)
                }
                "restore" => {
                    let snap = args["snapshot"]
                        .as_str()
                        .ok_or_else(|| anyhow!("snapshot is required for restore"))?;
                    Ok(serde_json::to_value(c.restore_snapshot(id, snap)?)?)
                }
                other => bail!("unknown snapshots action {other:?}"),
            }
        }

        "rotko_firewall" => {
            let id = args["instance_id"]
                .as_str()
                .ok_or_else(|| anyhow!("instance_id is required"))?;
            let action = args.get("action").and_then(Value::as_str).unwrap_or("get");
            let c = signed_in(cli)?;
            match action {
                "get" => Ok(serde_json::to_value(c.firewall(id)?)?),
                "put" => {
                    require_confirm(&args, &format!("replace firewall rules on instance {id}"))?;
                    let rules_val = args
                        .get("rules")
                        .cloned()
                        .ok_or_else(|| anyhow!("rules is required for firewall put"))?;
                    let rules: proto::FirewallRules = if rules_val.is_array() {
                        proto::FirewallRules {
                            rules: serde_json::from_value(rules_val)?,
                        }
                    } else {
                        serde_json::from_value(rules_val)?
                    };
                    Ok(serde_json::to_value(c.put_firewall(id, &rules)?)?)
                }
                other => bail!("unknown firewall action {other:?}"),
            }
        }

        "rotko_ssh_keys" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            let c = signed_in(cli)?;
            match action {
                "list" => Ok(serde_json::to_value(c.ssh_keys()?)?),
                "create" => {
                    let body = proto::SshKeyCreate {
                        name: args["name"]
                            .as_str()
                            .ok_or_else(|| anyhow!("name is required"))?
                            .to_string(),
                        public_key: args["public_key"]
                            .as_str()
                            .ok_or_else(|| anyhow!("public_key is required"))?
                            .to_string(),
                        description: args
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    };
                    Ok(serde_json::to_value(c.create_ssh_key(&body)?)?)
                }
                other => bail!("unknown ssh_keys action {other:?}"),
            }
        }

        "rotko_images" => {
            let c = Client::new(&cli.api)?;
            Ok(serde_json::to_value(c.images()?)?)
        }

        "rotko_vpcs" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            let c = signed_in(cli)?;
            match action {
                "list" => Ok(serde_json::to_value(c.vpcs()?)?),
                "create" => {
                    let body = proto::VpcCreate {
                        name: args["name"]
                            .as_str()
                            .ok_or_else(|| anyhow!("name is required"))?
                            .to_string(),
                        description: args
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    };
                    Ok(serde_json::to_value(c.create_vpc(&body)?)?)
                }
                other => bail!("unknown vpcs action {other:?}"),
            }
        }

        other => bail!("unknown tool {other:?}"),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "rotko_plan",
            "description": "Offline dry-run VM planner backed by rotko.v1.VmConfig and starter/node presets (agentic-desktop, chaos-desktop, hermes, micro, penumbra-node, juno-pruned). Never makes paid calls or POSTs to the API.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "preset": { "type": "string", "enum": ["agentic-desktop", "chaos-desktop", "hermes", "micro", "penumbra-node", "juno-pruned"] },
                    "node_class": { "type": "string", "enum": ["zen2", "zen3", "zen4"] },
                    "cpu_mode": { "type": "string", "enum": ["shared", "dedicated"] },
                    "vcpu": { "type": "number" },
                    "ram_gb": { "type": "number" },
                    "disk_gb": { "type": "integer" },
                    "ipv4": { "type": "boolean" },
                    "os": { "type": "string" },
                    "hostname": { "type": "string" },
                    "ssh_key": { "type": "string" },
                    "method": { "type": "string", "enum": ["zcash", "usdc_polkadot", "usdt_polkadot", "dot"] }
                }
            }
        },
        {
            "name": "rotko_catalog",
            "description": "Fetch Rotko Cloud pricing, CPU classes, OS images, capacity, and starter/node presets (no auth required).",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "rotko_quote",
            "description": "Calculate monthly USD price for a VM config or starter/node preset.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "preset": { "type": "string", "enum": ["agentic-desktop", "chaos-desktop", "hermes", "micro", "penumbra-node", "juno-pruned"] },
                    "node_class": { "type": "string", "enum": ["zen2", "zen3", "zen4"] },
                    "cpu_mode": { "type": "string", "enum": ["shared", "dedicated"] },
                    "vcpu": { "type": "number" },
                    "ram_gb": { "type": "number" },
                    "disk_gb": { "type": "integer" },
                    "ipv4": { "type": "boolean" }
                }
            }
        },
        {
            "name": "rotko_account",
            "description": "Read the signed-in account balance, credit line (rotko.v1.Account), and optionally ledger entries (rotko.v1.Statement).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_statement": { "type": "boolean" }
                }
            }
        },
        {
            "name": "rotko_trial",
            "description": "Launch a free 30-minute trial VM authorized for your SSH public key.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ssh_key": { "type": "string", "description": "Optional SSH public key override (defaults to local ~/.ssh pubkey)." }
                }
            }
        },
        {
            "name": "rotko_deploy",
            "description": "Plan or place a VM order. Defaults to dry-run unless confirm=true (and dry_run=false). Optional pay_with_zcli=true pays shielded ZEC via local zcli.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "preset": { "type": "string", "enum": ["agentic-desktop", "chaos-desktop", "hermes", "micro", "penumbra-node", "juno-pruned"] },
                    "node_class": { "type": "string", "enum": ["zen2", "zen3", "zen4"] },
                    "cpu_mode": { "type": "string", "enum": ["shared", "dedicated"] },
                    "vcpu": { "type": "number" },
                    "ram_gb": { "type": "number" },
                    "disk_gb": { "type": "integer" },
                    "ipv4": { "type": "boolean" },
                    "os": { "type": "string" },
                    "app": { "type": "string" },
                    "access_mode": { "type": "string", "enum": ["managed", "sovereign"] },
                    "hostname": { "type": "string" },
                    "ssh_key": { "type": "string" },
                    "method": { "type": "string", "enum": ["zcash", "usdc_polkadot", "usdt_polkadot", "dot"] },
                    "dry_run": { "type": "boolean" },
                    "confirm": { "type": "boolean", "description": "Must be true to actually POST /v1/orders and spend funds." },
                    "pay_with_credit": { "type": "boolean" },
                    "pay_with_zcli": { "type": "boolean" },
                    "dry_run_payment": { "type": "boolean" }
                }
            }
        },
        {
            "name": "rotko_pay",
            "description": "Pay a pending_payment Zcash order via local zcli. Defaults to dry_run_payment=true unless confirm=true.",
            "inputSchema": {
                "type": "object",
                "required": ["order_id"],
                "properties": {
                    "order_id": { "type": "string" },
                    "confirm": { "type": "boolean" },
                    "dry_run_payment": { "type": "boolean" }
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
            "description": "List all your Rotko Cloud servers (/v1/me/vms).",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "rotko_vm_manage",
            "description": "Control a VM: start, stop, reboot, rename, destroy (requires confirm=true), desktop_url, or NixOS management (nixos_get, nixos_apply, nixos_upgrade, nixos_rollback).",
            "inputSchema": {
                "type": "object",
                "required": ["vmid", "action"],
                "properties": {
                    "vmid": { "type": "integer" },
                    "action": {
                        "type": "string",
                        "enum": ["start", "stop", "reboot", "rename", "destroy", "desktop_url", "nixos_get", "nixos_apply", "nixos_upgrade", "nixos_rollback"]
                    },
                    "confirm": { "type": "boolean", "description": "Required for destructive action destroy." },
                    "name": { "type": "string" },
                    "nixos_config": { "type": "object" }
                }
            }
        },
        {
            "name": "rotko_instances",
            "description": "List Oxide instances (rotko.v1.InstancePage) or fetch one instance by instance_id (rotko.v1.Instance).",
            "inputSchema": {
                "type": "object",
                "properties": { "instance_id": { "type": "string" } }
            }
        },
        {
            "name": "rotko_instance_manage",
            "description": "Run start, stop, reboot, rebuild (requires confirm=true), or delete (requires confirm=true) on an Oxide instance.",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id", "action"],
                "properties": {
                    "instance_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["start", "stop", "reboot", "rebuild", "delete"] },
                    "confirm": { "type": "boolean" }
                }
            }
        },
        {
            "name": "rotko_disks",
            "description": "List disks or create a disk on an Oxide instance (rotko.v1.DiskPage / DiskCreate -> DiskChange). Create defaults to dry_run=true unless confirm=true.",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id"],
                "properties": {
                    "instance_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["list", "create"] },
                    "name": { "type": "string" },
                    "size": { "type": "integer" }, "description": { "type": "string" },
                    "dry_run": { "type": "boolean" },
                    "confirm": { "type": "boolean" }
                }
            }
        },
        {
            "name": "rotko_snapshots",
            "description": "List, create, or restore (requires confirm=true) snapshots on an Oxide instance (rotko.v1.SnapshotPage / Snapshot).",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id"],
                "properties": {
                    "instance_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["list", "create", "restore"] },
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "snapshot": { "type": "string" },
                    "confirm": { "type": "boolean" }
                }
            }
        },
        {
            "name": "rotko_firewall",
            "description": "Get or replace (requires confirm=true) firewall rules on an Oxide instance (rotko.v1.FirewallRules).",
            "inputSchema": {
                "type": "object",
                "required": ["instance_id"],
                "properties": {
                    "instance_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["get", "put"] },
                    "rules": {},
                    "confirm": { "type": "boolean" }
                }
            }
        },
        {
            "name": "rotko_ssh_keys",
            "description": "List or register account SSH keys (rotko.v1.SshKeyPage / SshKeyCreate).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "create"] },
                    "name": { "type": "string" },
                    "public_key": { "type": "string" },
                    "description": { "type": "string" }
                }
            }
        },
        {
            "name": "rotko_images",
            "description": "List available OS images (rotko.v1.ImagePage, no auth required).",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "rotko_vpcs",
            "description": "List or create VPCs (rotko.v1.VpcPage / VpcCreate).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "create"] },
                    "name": { "type": "string" },
                    "description": { "type": "string" }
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
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 18);
    }

    #[test]
    fn stdio_mcp_plan_is_offline_and_proto_typed() {
        let cli = Cli::test_default();
        let resp = handle_rpc(
            &cli,
            json!(3),
            "tools/call",
            json!({
                "name": "rotko_plan",
                "arguments": { "preset": "penumbra-node" }
            }),
        );
        assert_eq!(resp["result"]["isError"], false);
        let sc = &resp["result"]["structuredContent"];
        assert_eq!(sc["dry_run"], true);
        assert_eq!(sc["total_disk_gb"], 500);
        assert_eq!(sc["config"]["vcpu"], 2.0);
        assert_eq!(sc["config"]["ram_gb"], 16.0);
        assert_eq!(sc["config"]["extra_nvme_gb"], 475);
        assert_eq!(sc["config"]["hostname"], "penumbra-node");
    }

    #[test]
    fn stdio_mcp_mutations_require_confirm() {
        let cli = Cli::test_default();

        let deploy = handle_rpc(
            &cli,
            json!(4),
            "tools/call",
            json!({
                "name": "rotko_deploy",
                "arguments": { "preset": "micro" }
            }),
        );
        assert_eq!(deploy["result"]["isError"], false);
        assert_eq!(deploy["result"]["structuredContent"]["dry_run"], true);
        assert_eq!(deploy["result"]["structuredContent"]["confirmed"], false);

        let destroy = handle_rpc(
            &cli,
            json!(5),
            "tools/call",
            json!({
                "name": "rotko_vm_manage",
                "arguments": { "vmid": 1001, "action": "destroy" }
            }),
        );
        assert_eq!(destroy["result"]["isError"], true);
        assert!(destroy["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("confirm=true"));

        let del = handle_rpc(
            &cli,
            json!(6),
            "tools/call",
            json!({
                "name": "rotko_instance_manage",
                "arguments": { "instance_id": "inst-1", "action": "delete" }
            }),
        );
        assert_eq!(del["result"]["isError"], true);
        assert!(del["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("confirm=true"));
    }
}

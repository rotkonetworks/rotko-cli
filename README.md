# rotko

Deploy and manage [Rotko Cloud](https://rotko.net) servers from your terminal.
You sign in with the SSH key you already have: no password, no browser.

```sh
rotko auth                       # sign in with ~/.ssh/id_ed25519.pub
rotko price                      # current rate card
rotko trial                      # free 30-minute VM
rotko deploy --vcpu 2 --ram 4 --disk 100
rotko ls
rotko ssh 1074
```

## Install

**Linux / macOS:**

```sh
curl -fsSL https://raw.githubusercontent.com/rotkonetworks/rotko-cli/master/install.sh | sh
```

**Windows (PowerShell):**

```powershell
irm https://raw.githubusercontent.com/rotkonetworks/rotko-cli/master/install.ps1 | iex
```

**Cargo (from source):**

```sh
cargo install --git https://github.com/rotkonetworks/rotko-cli
```

Prebuilt binaries and `sha256sums.txt` are published on [GitHub Releases](https://github.com/rotkonetworks/rotko-cli/releases). Set `ROTKO_VERSION` (e.g. `v0.1.0`) or `ROTKO_INSTALL_DIR` to customize the install.

## How sign-in works

`rotko auth` asks the API for a one-time challenge, signs it with
`ssh-keygen -Y sign -n rotko.net` and sends the signature back. Your private
key never leaves your machine; ssh-agent, passphrases and hardware keys work
because `ssh-keygen` does the signing. The account is your key's SHA256
fingerprint. The session is cached in `~/.config/rotko/session.json` (mode 600).

Use another key with `--key ~/.ssh/other.pub` or `ROTKO_KEY`.

## Deploy

```sh
rotko deploy --cpu zen4 --vcpu 2 --ram 8 --disk 200 --ipv4
```

| flag | values |
| --- | --- |
| `--cpu` | `zen2` (default), `zen3`, `zen4` |
| `--vcpu` | 0.25, 0.5, 1, 2, 4, 8, 16, 32 |
| `--ram` | GB: 0.5, 1, 2, 4 … 128 |
| `--disk` | total NVMe GB, 25 included, up to 2048 |
| `--dedicated` | pinned cores (1 vCPU or more) |
| `--ipv4` | add a public IPv4 address |
| `--pay` | `zec` (default, shielded), `usdc`, `usdt`, `dot` |

The server gets the same SSH key you signed in with. If your account balance
covers the first month it is used; otherwise `rotko` prints the exact amount,
a shielded Zcash address made for this order and a `zcash:` link for your wallet, waits for the payment, and prints the `ssh` command
once the server is up. `--no-wait` returns right after ordering.

Every command takes `--json` for scripting.

## Pay from zcli (scripts and AI agents)

With [zcli](https://github.com/rotkonetworks/zcli) holding the price plus about
0.0001 ZEC for the fee, one command orders, pays and waits:

```sh
# rehearse: builds and proves the payment, sends nothing
rotko deploy --vcpu 1 --ram 2 --disk 50 -y --json --pay-with-zcli --dry-run-payment

# for real
rotko deploy --vcpu 1 --ram 2 --disk 50 -y --json --pay-with-zcli
# {"order":{"status":"active",...},"vm":{...},"ssh":"ssh root@...","payment":{"txid":"..."}}
```

`rotko` runs `zcli --json transaction send <amount> <address> --memo "rotko order <id>"`
with the exact invoice amount. An order left unpaid can be paid later with
`rotko pay <order-id> --pay-with-zcli`. Use `ROTKO_ZCLI` to point at another
zcli binary. With `--json`, failures exit 1 and print `{"error": "..."}`.

## Rust library

Add `rotko` directly from git to embed Rotko Cloud rentals in your own Rust CLI:

```toml
[dependencies]
rotko = { git = "https://github.com/rotkonetworks/rotko-cli" }
```

```rust
use std::time::Duration;
use rotko::{Client, PayMethod, Preset, VmConfig, DEFAULT_API_URL, ssh_command};

fn main() -> anyhow::Result<()> {
    // Reuses ~/.config/rotko/session.json or signs a challenge via `ssh-keygen -Y sign`.
    let (client, _session) = Client::sign_in_or_cached(DEFAULT_API_URL, &None)?;

    let cfg = VmConfig::from_preset(Preset::Micro, Some("ssh-ed25519 AAAA..."))
        .disk_gb(50)
        .ipv4(true);
    let quote = client.quote(&cfg.to_json())?;
    println!("quote: ${}/mo", quote["price_usd_month"]);

    let order = client.create_order(&cfg, PayMethod::Zcash)?;
    let order_id = order["id"].as_str().unwrap();
    println!("pay {} zatoshi to {}", order["payment"]["amount"], order["payment"]["destination"]);

    let active = client.wait_for_order(order_id, 450, Duration::from_secs(4), |s| eprintln!("  {s}"))?;
    let vmid = active["vmid"].as_u64().unwrap() as u32;
    let vm = client.get_vm(vmid)?;
    println!("ready: {:?}", ssh_command(&vm));

    // Later:
    let _vms = client.list_vms()?;
    let _ = client.delete_vm(vmid)?;
    Ok(())
}
```

## Build

```sh
cargo build --release   # target/release/rotko
```

## Protobuf API Definitions & `rotko-client` Crate

`rotko-client/proto/rotko/v1/cloud.proto` is the canonical protobuf source of truth for the Rotko Cloud API, compiled via `rotko-proto-gen` into `rotko-client/src/gen/rotko.v1.rs` and `rotko-client/proto/rotko.v1.pb`.

Downstream Rust repositories can depend directly on the async proto-typed `rotko-client` crate (or use the blocking `rotko` crate, which re-exports `rotko::proto` and `rotko::rotko_client`):

```toml
[dependencies]
rotko-client = { git = "https://github.com/rotkonetworks/rotko-cli", package = "rotko-client" }
```

### OpenAPI <-> Proto Sync Lint

Run the CI lint locally to verify `cloud.proto` and its generated Rust types/descriptor stay in sync with `https://api.rotko.net/v1/openapi.json`:

```sh
just rotko-proto-lint
# or offline against a saved fixture:
python3 scripts/ci/rotko-openapi-proto-lint.py --fixture openapi.json
```

Regenerate generated files after editing `cloud.proto`:

```sh
just rotko-proto-gen
```

## Local Stdio MCP Server

`rotko mcp` runs a line-delimited JSON-RPC 2.0 MCP server (`2025-03-26`) backed by `rotko.v1` proto types, exposing 18 tools (`rotko_plan`, `rotko_catalog`, `rotko_quote`, `rotko_account`, `rotko_trial`, `rotko_deploy`, `rotko_pay`, `rotko_order_status`, `rotko_vms`, `rotko_vm_manage`, `rotko_instances`, `rotko_instance_manage`, `rotko_disks`, `rotko_snapshots`, `rotko_firewall`, `rotko_ssh_keys`, `rotko_images`, `rotko_vpcs`). Paid and destructive actions default to dry-run or require `confirm: true`.

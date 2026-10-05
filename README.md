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

## Build

```sh
cargo build --release   # target/release/rotko
```

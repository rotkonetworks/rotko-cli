//! Mock-HTTP coverage of auth, orders, instance lifecycle, and the node presets.

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use rotko_client::auth::{sign_with_key, verify_challenge};
use rotko_client::client::{order_from_json, ssh_command, vm_order_body};
use rotko_client::pay::{RecordingPayment, ShieldedPayment, ZcliPayment};
use rotko_client::presets::{
    juno_pruned, penumbra_node, preset_matches_node_shape, quote_usd_month, quote_with_launch,
    vm_config_from_preset, NODE_DISK_GB, NODE_EXTRA_NVME_GB, NODE_RAM_GB, NODE_VCPU,
};
use rotko_client::{
    Client, DiskCreate, FirewallRule, FirewallRules, Order, Payment, SnapshotCreate, SshKeyCreate,
    VmConfig, VpcCreate,
};
use serde_json::{json, Value};
use ssh_key::{Algorithm, HashAlg, LineEnding, PrivateKey};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

struct Mock {
    paid: AtomicBool,
    power: AtomicU32,
}

fn key() -> PrivateKey {
    PrivateKey::random(&mut rand::rngs::OsRng, Algorithm::Ed25519).unwrap()
}

async fn serve(state: Arc<Mock>) -> String {
    let app = Router::new()
        .route("/v1/catalog", get(catalog))
        .route("/v1/auth/ssh/challenge", post(challenge))
        .route("/v1/auth/ssh/verify", post(verify))
        .route("/v1/orders", post(create_order))
        .route("/v1/orders/:id", get(get_order))
        .route("/v1/orders/:id/server", get(server))
        .route("/v1/me/orders/:id/settle-credit", post(settle))
        .route("/v1/me/account", get(account))
        .route("/v1/me/statement", get(statement))
        .route("/v1/me/vms", get(vms))
        .route("/v1/me/vms/:id/resize", post(vm_resize))
        .route("/v1/me/vms/:id/:action", post(vm_action))
        .route("/v1/me/vms/:id", axum::routing::delete(vm_delete))
        .route("/v1/instances", get(instances))
        .route("/v1/instances/:id", get(instance).delete(delete_instance))
        .route("/v1/instances/:id/start", post(start))
        .route("/v1/instances/:id/stop", post(stop))
        .route("/v1/instances/:id/reboot", post(reboot))
        .route(
            "/v1/instances/:id/snapshots",
            get(snapshots).post(create_snapshot),
        )
        .route("/v1/instances/:id/snapshots/:snap/restore", post(restore))
        .route("/v1/instances/:id/disks", get(disks).post(create_disk))
        .route("/v1/instances/:id/firewall-rules", get(fw_get).put(fw_put))
        .route("/v1/me/ssh-keys", get(ssh_keys).post(ssh_key_create))
        .route("/v1/images", get(images))
        .route("/v1/vpcs", get(vpcs).post(vpc_create))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn catalog() -> Json<Value> {
    Json(serde_json::from_str(include_str!("fixtures/catalog.json")).unwrap())
}

async fn challenge(Json(body): Json<Value>) -> Json<Value> {
    assert!(body["public_key"]
        .as_str()
        .unwrap()
        .starts_with("ssh-ed25519 "));
    Json(json!({ "message": "rotko-challenge-1" }))
}

async fn verify(Json(body): Json<Value>) -> Json<Value> {
    let pk = body["public_key"].as_str().unwrap();
    let sig = body["signature"].as_str().unwrap();
    verify_challenge(pk, "rotko-challenge-1", sig).unwrap();
    Json(json!({
        "token": "bearer-test",
        "identity": "ed25519-test",
        "expires_at": 1_900_000_000_i64
    }))
}

async fn create_order(Json(body): Json<Value>) -> Json<Value> {
    assert_eq!(body["method"], "zcash");
    assert!(body["product"] == "vm" || body["product"] == "topup");
    if body["product"] == "vm" {
        assert_eq!(body["config"]["vcpu"], 2.0);
        assert_eq!(body["config"]["ram_gb"], 16.0);
        assert_eq!(body["config"]["extra_nvme_gb"], 475);
        assert_eq!(body["config"]["ipv4"], true);
        assert_eq!(body["config"]["os"], "debian");
        assert!(body["config"].get("app").is_none());
    }
    Json(json!({
        "id": "ord-1",
        "product": body["product"],
        "status": "awaiting_payment",
        "method": "zcash",
        "price_usd_month": 52.4,
        "payment": {
            "amount": "15000000",
            "destination": "u1testaddressnotlive",
            "asset": "zec"
        }
    }))
}

async fn get_order(State(st): State<Arc<Mock>>) -> Json<Value> {
    let status = if st.paid.load(Ordering::SeqCst) {
        "active"
    } else {
        "awaiting_payment"
    };
    Json(json!({
        "id": "ord-1",
        "product": "vm",
        "status": status,
        "method": "zcash",
        "price_usd_month": 52.4,
        "payment": { "amount": 15000000, "destination": "u1testaddressnotlive", "asset": "zec" }
    }))
}

async fn settle(State(st): State<Arc<Mock>>) -> (axum::http::StatusCode, Json<Value>) {
    st.paid.store(true, Ordering::SeqCst);
    (
        axum::http::StatusCode::CONFLICT,
        Json(json!({
            "ok": false,
            "error_code": "Conflict",
            "message": "balance does not cover one month",
            "request_id": "req-1"
        })),
    )
}

async fn server() -> Json<Value> {
    Json(json!({
        "vmid": "42",
        "user": "debian",
        "ipv4": "203.0.113.10",
        "ipv6": "2001:db8::10",
        "ssh": "ssh debian@203.0.113.10",
        "hostname": "penumbra-node"
    }))
}

async fn account() -> Json<Value> {
    Json(json!({ "balance_usd": 0.0, "available_usd": 0.0, "identity": "ed25519-test" }))
}

async fn statement() -> Json<Value> {
    Json(json!({
        "entries": [{
            "id": "s1",
            "kind": "payment",
            "amount_usd": 52.4,
            "memo": "order ord-1",
            "time": "2026-12-21T00:00:00Z"
        }]
    }))
}

fn inst(state: &str) -> Value {
    json!({
        "id": "inst-1",
        "name": "penumbra-node",
        "hostname": "penumbra-node",
        "ncpus": 2.0,
        "memory": 17179869184_i64,
        "boot_disk_size": 536870912000_i64,
        "run_state": state,
        "ipv6_address": "2001:db8::10",
        "ipv4_address": "203.0.113.10",
        "time_created": "2026-12-21T00:00:00Z",
        "time_modified": "2026-12-21T00:00:00Z"
    })
}

async fn instances() -> Json<Value> {
    Json(json!({ "items": [inst("running")], "next_page": null }))
}

async fn instance(State(st): State<Arc<Mock>>) -> Json<Value> {
    let state = match st.power.load(Ordering::SeqCst) {
        1 => "stopped",
        2 => "running",
        _ => "running",
    };
    Json(inst(state))
}

async fn start(State(st): State<Arc<Mock>>) -> Json<Value> {
    st.power.store(2, Ordering::SeqCst);
    Json(inst("running"))
}
async fn stop(State(st): State<Arc<Mock>>) -> Json<Value> {
    st.power.store(1, Ordering::SeqCst);
    Json(inst("stopped"))
}
async fn reboot(State(st): State<Arc<Mock>>) -> Json<Value> {
    st.power.store(2, Ordering::SeqCst);
    Json(inst("running"))
}
async fn delete_instance() -> Json<Value> {
    Json(json!({ "ok": true, "refunded_usd": 1.5 }))
}
async fn snapshots() -> Json<Value> {
    Json(json!({ "items": [], "next_page": null }))
}
async fn create_snapshot(Json(body): Json<Value>) -> Json<Value> {
    Json(json!({
        "id": "snap-1",
        "name": body["name"],
        "instance_id": "inst-1",
        "state": "ready"
    }))
}
async fn restore() -> Json<Value> {
    Json(inst("running"))
}
async fn disks() -> Json<Value> {
    Json(
        json!({ "items": [{ "id": "boot", "name": "boot", "boot": true, "size": 536870912000_i64, "state": "attached" }], "next_page": null }),
    )
}
async fn create_disk() -> Json<Value> {
    Json(
        json!({ "ok": true, "price_usd_month": 52.4, "disk": { "id": "data", "name": "data", "size": 100, "state": "attached", "boot": false } }),
    )
}
async fn fw_get() -> Json<Value> {
    Json(json!({ "rules": [] }))
}
async fn fw_put(Json(body): Json<Value>) -> Json<Value> {
    Json(body)
}
async fn ssh_keys() -> Json<Value> {
    Json(json!({ "items": [], "next_page": null }))
}
async fn ssh_key_create(Json(body): Json<Value>) -> Json<Value> {
    Json(
        json!({ "id": "k1", "name": body["name"], "public_key": body["public_key"], "fingerprint": "SHA256:test" }),
    )
}
async fn vms() -> Json<Value> {
    Json(json!([{ "vmid": "42", "status": "running" }]))
}
async fn vm_action(Path((id, action)): Path<(String, String)>) -> Json<Value> {
    Json(json!({ "vmid": id, "action": action, "ok": true }))
}
async fn vm_resize(Json(body): Json<Value>) -> Json<Value> {
    Json(body)
}
async fn vm_delete() -> Json<Value> {
    Json(json!({ "ok": true }))
}
async fn images() -> Json<Value> {
    Json(
        json!({ "items": [{ "id": "debian", "name": "Debian 13", "os": "debian" }], "next_page": null }),
    )
}
async fn vpcs() -> Json<Value> {
    Json(json!({ "items": [], "next_page": null }))
}
async fn vpc_create(Json(body): Json<Value>) -> Json<Value> {
    Json(json!({ "id": "vpc-1", "name": body["name"], "description": body["description"] }))
}

#[tokio::test]
async fn catalog_json_round_trip_and_quote() {
    let raw: Value = serde_json::from_str(include_str!("fixtures/catalog.json")).unwrap();
    let cat: rotko_client::Catalog = serde_json::from_value(raw.clone()).unwrap();
    assert!(cat
        .systems
        .iter()
        .any(|s| s.id == "debian" && s.login_user == "debian"));
    assert!(cat.apps.iter().any(|a| a.kind == "zcash-node"));
    assert!(cat.os_images.iter().any(|o| o == "debian"));
    let again = serde_json::to_value(&cat).unwrap();
    assert_eq!(again["systems"][1]["id"], "debian");
    let cfg = vm_config_from_preset(&penumbra_node(), None);
    let price = quote_usd_month(&raw["rates"], &cfg);
    // 0.5 + 2*2.45 + 16*2.5 + 475*0.02 + 2 ipv4 = 56.9
    assert!((price - 56.9).abs() < 0.001, "{price}");
    let (list, charged, remaining) = quote_with_launch(&raw, &cfg);
    assert!((list - 56.9).abs() < 0.001);
    assert_eq!(remaining, 0);
    assert!((charged - list).abs() < 0.001);
}

#[test]
fn proto_order_round_trip_and_string_zatoshi() {
    let order = Order {
        id: "ord-1".into(),
        product: "vm".into(),
        status: "awaiting_payment".into(),
        method: "zcash".into(),
        price_usd_month: 57.4,
        payment: Some(Payment {
            amount: 15_000_000,
            destination: "u1abc".into(),
            asset: "zec".into(),
        }),
        config: Some(VmConfig {
            os: "debian".into(),
            vcpu: 2.0,
            ram_gb: 16.0,
            extra_nvme_gb: 475,
            ipv4: true,
            ..VmConfig::default()
        }),
    };
    let js = serde_json::to_value(&order).unwrap();
    let back: Order = serde_json::from_value(js).unwrap();
    assert_eq!(back.payment.unwrap().amount, 15_000_000);
    let parsed = order_from_json(&json!({
        "id": "ord-2",
        "status": "active",
        "payment": { "amount": "42", "destination": "u1zz" }
    }))
    .unwrap();
    assert_eq!(parsed.payment.unwrap().amount, 42);
}

#[test]
fn presets_are_the_16gb_shape_and_order_omits_nulls() {
    for preset in [penumbra_node(), juno_pruned()] {
        assert!(preset_matches_node_shape(&preset));
        assert_eq!(preset.vcpu, NODE_VCPU);
        assert_eq!(preset.ram_gb, NODE_RAM_GB);
        assert_eq!(preset.extra_nvme_gb, NODE_EXTRA_NVME_GB);
        assert_eq!(25 + preset.extra_nvme_gb, NODE_DISK_GB);
        assert!(preset.bootstrap.contains(&format!("preset={}", preset.id)));
    }
    assert!(penumbra_node().bootstrap.contains("/data/penumbra"));
    assert!(juno_pruned().bootstrap.contains("pruning = \"everything\""));
    let cfg = vm_config_from_preset(&penumbra_node(), Some("ssh-ed25519 AAAA me"));
    let body = vm_order_body(&cfg);
    assert_eq!(body["product"], "vm");
    assert_eq!(body["method"], "zcash");
    assert!(body["config"].get("app").is_none());
    assert_eq!(body["config"]["hostname"], "penumbra-node");
    assert_eq!(body["config"]["ssh_key"], "ssh-ed25519 AAAA me");
    assert_eq!(body["config"]["access_mode"], "sovereign");
    let juno = vm_order_body(&vm_config_from_preset(&juno_pruned(), None));
    assert_eq!(juno["config"]["hostname"], "juno-pruned");
}

#[test]
fn sshsig_verifies_and_zcli_amount_is_exact() {
    let key = key();
    let armor = sign_with_key(&key, "rotko-challenge-1").unwrap();
    let pk = key.public_key().to_openssh().unwrap();
    verify_challenge(&pk, "rotko-challenge-1", &armor).unwrap();
    assert!(verify_challenge(&pk, "other", &armor).is_err());
    assert_eq!(ZcliPayment::zec_amount(15_000_000), "0.15000000");
    assert_eq!(ZcliPayment::zec_amount(100_000_000), "1.00000000");
    let _ = HashAlg::Sha512;
}

#[tokio::test]
async fn auth_order_payment_and_instance_lifecycle() {
    let state = Arc::new(Mock {
        paid: AtomicBool::new(false),
        power: AtomicU32::new(0),
    });
    let base = serve(state).await;
    let key = key();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("id_ed25519");
    key.write_openssh_file(&path, LineEnding::LF).unwrap();

    let mut client = Client::new(&base).unwrap();
    let session = client.authenticate_ssh(&path).await.unwrap();
    assert_eq!(session.token, "bearer-test");
    assert_eq!(client.token(), Some("bearer-test"));

    let cfg = vm_config_from_preset(
        &penumbra_node(),
        Some(&key.public_key().to_openssh().unwrap()),
    );
    let order = client.create_vm_order(&cfg).await.unwrap();
    assert_eq!(order.id, "ord-1");
    assert_eq!(order.payment.as_ref().unwrap().amount, 15_000_000);
    assert!(order
        .payment
        .as_ref()
        .unwrap()
        .destination
        .starts_with("u1"));

    let payer = RecordingPayment::new();
    let done = client
        .fulfill(
            &order,
            Some(&payer),
            Duration::from_millis(5),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(done.status, "active");
    let calls = payer.calls.lock().await.clone();
    assert_eq!(calls, vec![("u1testaddressnotlive".into(), 15_000_000)]);

    let server = client.order_server("ord-1").await.unwrap();
    assert_eq!(
        ssh_command(&server).as_deref(),
        Some("ssh debian@203.0.113.10")
    );
    let acct = client.account().await.unwrap();
    assert_eq!(acct.identity, "ed25519-test");
    let statement = client.statement().await.unwrap();
    assert_eq!(statement.entries.len(), 1);

    let page = client.instances().await.unwrap();
    assert_eq!(page.items[0].ncpus, 2.0);
    let stopped = client.instance_power("inst-1", "stop").await.unwrap();
    assert_eq!(stopped.run_state, "stopped");
    let started = client.instance_power("inst-1", "start").await.unwrap();
    assert_eq!(started.run_state, "running");
    let _ = client.instance_power("inst-1", "reboot").await.unwrap();
    let vms = client.list_vms().await.unwrap();
    assert_eq!(vms[0]["vmid"], "42");
    let act = client.vm_action("42", "reboot").await.unwrap();
    assert_eq!(act["action"], "reboot");
    let resized = client.resize_vm("42", 2.0, 16.0, 500).await.unwrap();
    assert_eq!(resized["disk_gb"], 500);
    assert_eq!(client.delete_vm("42").await.unwrap()["ok"], true);
    let snap = client
        .create_snapshot(
            "inst-1",
            &SnapshotCreate {
                name: "daily".into(),
                description: String::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(snap.name, "daily");
    let _ = client.restore_snapshot("inst-1", "snap-1").await.unwrap();
    let _ = client.disks("inst-1").await.unwrap();
    let _ = client
        .create_disk(
            "inst-1",
            &DiskCreate {
                name: "data".into(),
                size: 100,
                description: String::new(),
                dry_run: false,
            },
        )
        .await
        .unwrap();
    let rules = client
        .put_firewall(
            "inst-1",
            &FirewallRules {
                rules: vec![FirewallRule {
                    name: "ssh".into(),
                    action: "allow".into(),
                    direction: "inbound".into(),
                    protocol: "tcp".into(),
                    cidr: "0.0.0.0/0".into(),
                    port: 22,
                }],
            },
        )
        .await
        .unwrap();
    assert_eq!(rules.rules[0].port, 22);
    let _ = client
        .create_ssh_key(&SshKeyCreate {
            name: "laptop".into(),
            public_key: key.public_key().to_openssh().unwrap(),
            description: String::new(),
        })
        .await
        .unwrap();
    let images = client.images().await.unwrap();
    assert_eq!(images.items[0].os, "debian");
    let vpc = client
        .create_vpc(&VpcCreate {
            name: "nodes".into(),
            description: "chain".into(),
        })
        .await
        .unwrap();
    assert_eq!(vpc.name, "nodes");
    let deleted = client.delete_instance("inst-1").await.unwrap();
    assert!(deleted.ok);
    assert!((deleted.refunded_usd - 1.5).abs() < 0.001);

    let top = client.create_topup(20.0).await.unwrap();
    assert_eq!(top.product, "topup");
}

#[tokio::test]
async fn juno_preset_order_is_the_same_shape() {
    let state = Arc::new(Mock {
        paid: AtomicBool::new(false),
        power: AtomicU32::new(0),
    });
    let base = serve(state).await;
    let client = Client::with_token(&base, "bearer-test").unwrap();
    let cfg = vm_config_from_preset(&juno_pruned(), Some("ssh-ed25519 AAAA juno"));
    let order = client.create_vm_order(&cfg).await.unwrap();
    assert_eq!(order.status, "awaiting_payment");
    let payer = RecordingPayment::new();
    let done = client
        .fulfill(
            &order,
            Some(&payer as &dyn ShieldedPayment),
            Duration::from_millis(5),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(done.status, "active");
}

//! Workload presets for a 16 GB / 2 vCPU / 500 GB Rotko VM.

use crate::gen::v1::{VmConfig, WorkloadPreset};

pub const NODE_VCPU: f64 = 2.0;
pub const NODE_RAM_GB: f64 = 16.0;
/// Disk above the 25 GB base. 25 + 475 = 500 GB.
pub const NODE_EXTRA_NVME_GB: u64 = 475;
pub const NODE_DISK_GB: u64 = 25 + NODE_EXTRA_NVME_GB;

const PENUMBRA_BOOTSTRAP: &str = include_str!("../templates/penumbra-node.sh");
const JUNO_BOOTSTRAP: &str = include_str!("../templates/juno-pruned.sh");

pub fn penumbra_node() -> WorkloadPreset {
    WorkloadPreset {
        id: "penumbra-node".into(),
        title: "Penumbra node (Debian, 2 vCPU, 16 GB RAM, 500 GB)".into(),
        vcpu: NODE_VCPU,
        ram_gb: NODE_RAM_GB,
        extra_nvme_gb: NODE_EXTRA_NVME_GB,
        ipv4: true,
        os: "debian".into(),
        hostname: "penumbra-node".into(),
        bootstrap: PENUMBRA_BOOTSTRAP.into(),
    }
}

pub fn juno_pruned() -> WorkloadPreset {
    WorkloadPreset {
        id: "juno-pruned".into(),
        title: "Juno node, pruned (Debian, 2 vCPU, 16 GB RAM, 500 GB)".into(),
        vcpu: NODE_VCPU,
        ram_gb: NODE_RAM_GB,
        extra_nvme_gb: NODE_EXTRA_NVME_GB,
        ipv4: true,
        os: "debian".into(),
        hostname: "juno-pruned".into(),
        bootstrap: JUNO_BOOTSTRAP.into(),
    }
}

pub fn preset_by_id(id: &str) -> Option<WorkloadPreset> {
    match id {
        "penumbra" | "penumbra-node" => Some(penumbra_node()),
        "juno" | "juno-pruned" => Some(juno_pruned()),
        _ => None,
    }
}

pub fn presets() -> Vec<WorkloadPreset> {
    vec![penumbra_node(), juno_pruned()]
}

pub fn vm_config_from_preset(preset: &WorkloadPreset, ssh_key: Option<&str>) -> VmConfig {
    let key = ssh_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    VmConfig {
        node_class: "zen2".into(),
        cpu_mode: "shared".into(),
        vcpu: preset.vcpu,
        ram_gb: preset.ram_gb,
        extra_nvme_gb: preset.extra_nvme_gb,
        traffic_tb: 1,
        ipv4: preset.ipv4,
        os: preset.os.clone(),
        access_mode: "sovereign".into(),
        provider_key: Some(false),
        app: None,
        ssh_key: key,
        hostname: Some(preset.hostname.clone()),
    }
}

/// List-price USD per month from a catalog `rates` object.
///
/// rotko-cli also multiplies by `1 - rates.launch.discount` while
/// `launch_remaining` is non-zero. [`quote_with_launch`] does that step.
pub fn quote_usd_month(rates: &serde_json::Value, cfg: &VmConfig) -> f64 {
    let base = rates["server_base"].as_f64().unwrap_or(0.5);
    let vcpu_rate = rates["classes"][&cfg.node_class][&cfg.cpu_mode]
        .as_f64()
        .unwrap_or(2.45);
    let ram_rate = rates["ram_gb"].as_f64().unwrap_or(2.5);
    let disk_rate = rates["disk_gb"].as_f64().unwrap_or(0.02);
    let ipv4_rate = rates["ipv4"].as_f64().unwrap_or(2.0);
    let list = base
        + cfg.vcpu * vcpu_rate
        + cfg.ram_gb * ram_rate
        + cfg.extra_nvme_gb as f64 * disk_rate
        + if cfg.ipv4 { ipv4_rate } else { 0.0 };
    (list * 100.0).round() / 100.0
}

/// `(list_usd_month, price_usd_month, launch_remaining)`.
/// Price equals the list price once the launch pool is exhausted.
pub fn quote_with_launch(catalog: &serde_json::Value, cfg: &VmConfig) -> (f64, f64, u64) {
    let list = quote_usd_month(&catalog["rates"], cfg);
    let remaining = catalog["launch_remaining"].as_u64().unwrap_or(0);
    let discount = catalog["rates"]["launch"]["discount"]
        .as_f64()
        .unwrap_or(0.0);
    let price = if remaining > 0 {
        ((list * (1.0 - discount)) * 100.0).round() / 100.0
    } else {
        list
    };
    (list, price, remaining)
}

pub fn preset_matches_node_shape(preset: &WorkloadPreset) -> bool {
    preset.vcpu == NODE_VCPU
        && preset.ram_gb == NODE_RAM_GB
        && preset.extra_nvme_gb == NODE_EXTRA_NVME_GB
        && preset.ipv4
        && preset.os == "debian"
        && preset.bootstrap.contains("preset=")
}

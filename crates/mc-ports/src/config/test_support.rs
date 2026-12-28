use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{dreamer_settings::Settings as DreamerSettings, pass_settings::Settings, UserTier};
use crate::vault::Vault;

pub const TASK_KINDS: [&str; 13] = super::nightly_tasks::TASK_KINDS;
pub const SECRET_SETTINGS: [&str; 2] = super::SECRET_SETTINGS;

pub fn dreamer_settings(user: Option<&Value>) -> Option<DreamerSettings> {
    super::dreamer_settings(user)
}

pub fn model_key_lookup_order(model_key: &str) -> Vec<String> {
    super::model_key_lookup_order(model_key)
}

pub fn register_vault_keys(user: Option<&UserTier>, vault: &Vault) {
    super::register_vault_keys(user, vault)
}

pub fn resolve_layers(
    user: Option<&Value>,
    overlays: &[&Value],
    model_key: &str,
    usable: u64,
    vault: &Vault,
) -> Settings {
    super::resolve_layers(user, overlays, model_key, usable, vault)
}

pub fn resolve_tiers(
    user: Option<&Value>,
    project: Option<&Value>,
    model_key: &str,
    usable: u64,
    vault: &Vault,
) -> Settings {
    super::resolve_tiers(user, project, model_key, usable, vault)
}

pub fn temp_config(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "ck-mc-config-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).unwrap();
    root
}

pub fn rewrite_config(path: &Path, text: &str, tick: u64) {
    fs::write(path, text).unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + tick))
        .unwrap();
}

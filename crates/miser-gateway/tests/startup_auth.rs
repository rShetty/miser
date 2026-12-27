use std::{fs, time::Duration};

use serde_json::json;
use tokio::process::Command;

#[tokio::test]
async fn shipped_config_requires_gateway_credentials_before_binding() {
    let dir = std::env::temp_dir().join(format!("miser-startup-auth-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let config_path = dir.join("miser.toml");
    let mut config: toml::Table = include_str!("../../../config/miser.toml").parse().unwrap();
    config.insert("port".into(), toml::Value::Integer(0));
    fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();

    let keys_path = dir.join("keys.json");
    let unavailable_keys = json!({"keys":[
        {"id":"inactive","key_hash":"fixture","owner":"test","client":"test","created_at":0,"active":false},
        {"id":"expired","key_hash":"fixture","owner":"test","client":"test","created_at":0,"active":true,"expires_at":0}
    ]});
    let mut outputs = Vec::new();
    for keys in [None, Some(json!({"keys":[]})), Some(unavailable_keys)] {
        let has_store = keys.is_some();
        if let Some(keys) = keys {
            fs::write(&keys_path, keys.to_string()).unwrap();
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_miser-gateway"));
        cmd.env_clear()
            .env("OPENROUTER_API_KEY", "startup-fixture")
            .env("MISER_KEYS_FILE", &keys_path)
            .env("RUST_LOG", "info")
            .current_dir(&dir)
            .arg("--config")
            .arg(&config_path)
            .kill_on_drop(true);
        if has_store {
            cmd.env("MISER_ADMIN_KEY", "  ");
        }
        outputs.push(tokio::time::timeout(Duration::from_secs(5), cmd.output()).await);
    }
    fs::remove_dir_all(&dir).unwrap();

    for output in outputs {
        let output = output
            .expect("gateway stayed running without a usable credential")
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("gateway authentication is required"),
            "{stderr}"
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains("miser gateway listening"));
    }
}

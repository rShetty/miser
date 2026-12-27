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
    for (keys, admin, metrics, expected) in [
        (None, None, None, "gateway authentication is required"),
        (
            Some(json!({"keys":[]})),
            Some("  "),
            None,
            "gateway authentication is required",
        ),
        (
            Some(unavailable_keys),
            None,
            None,
            "gateway authentication is required",
        ),
        (
            None,
            Some("too-short"),
            None,
            "configured gateway admin key must be at least 32 bytes",
        ),
        (
            None,
            Some("fixture-admin-key-not-a-real-secret"),
            Some("too-short"),
            "MISER_METRICS_KEY must be at least 32 bytes",
        ),
    ] {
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
        if let Some(admin) = admin {
            cmd.env("MISER_ADMIN_KEY", admin);
        }
        if let Some(metrics) = metrics {
            cmd.env("MISER_METRICS_KEY", metrics);
        }
        outputs.push((
            tokio::time::timeout(Duration::from_secs(5), cmd.output()).await,
            expected,
        ));
    }
    fs::remove_dir_all(&dir).unwrap();

    for (output, expected) in outputs {
        let output = output
            .expect("gateway stayed running without a usable credential")
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{stderr}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("miser gateway listening"));
    }
}

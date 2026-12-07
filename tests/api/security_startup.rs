//! Fail-closed security checks against the actual compiled server executable.
//! Isolated runtime configuration prevents loading or clearing developer storage.

use std::{process::Stdio, time::Duration};

use tokio::{process::Command, time::timeout};

use crate::security::SECRET;

async fn startup_refuses(secret: &str, application: serde_json::Value, expected: &str) {
    let runtime = tempfile::tempdir().unwrap();
    std::fs::create_dir(runtime.path().join("config")).unwrap();
    // Stop dotenv from looking up a developer's .env in an ancestor directory.
    std::fs::write(runtime.path().join(".env"), "").unwrap();
    let config = serde_json::json!({
        "port": 0,
        "application": application,
        "storage": {"base_dir": crate::helpers::fixture_path().parent().unwrap()},
        "result_storage": {"base_dir": runtime.path().join("results")},
        "cache": {"Filesystem": {"base_dir": runtime.path().join("cache")}},
    });
    std::fs::write(runtime.path().join("config/base.yml"), config.to_string()).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_streaming-engine"));
    command
        .current_dir(runtime.path())
        .env_clear()
        .env("APP_ENVIRONMENT", "production")
        .env("APP_APPLICATION__HMAC_SECRET", secret)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // CI's downloaded shared FFmpeg libraries are outside the system search path.
    // Preserve loader configuration without inheriting application settings.
    for variable in [
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
    ] {
        if let Some(value) = std::env::var_os(variable) {
            command.env(variable, value);
        }
    }
    let output = timeout(Duration::from_secs(10), command.output())
        .await
        .expect("insecure startup must exit, not open a listener")
        .expect("compiled server must execute");
    assert!(
        !output.status.success(),
        "insecure startup unexpectedly succeeded"
    );
    let diagnostics = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        diagnostics.contains(expected),
        "startup failed for an unrelated reason: {diagnostics}"
    );
}

/// The shipped/placeholder/missing signing secrets must terminate the real process before serving.
#[tokio::test]
async fn startup_rejects_missing_and_short_signing_secrets() {
    for secret in ["", "this-is-a-secret", "change-me-to-a-real-secret"] {
        startup_refuses(
            secret,
            serde_json::json!({"host": "127.0.0.1"}),
            "at least 32 bytes",
        )
        .await;
    }
}

/// Development auth and SSRF bypasses must not start a publicly bound server.
#[tokio::test]
async fn development_bypasses_require_loopback_binding() {
    for setting in ["allow_unsafe_urls", "allow_private_remote_urls"] {
        let mut application = serde_json::json!({"host": "0.0.0.0"});
        application[setting] = true.into();
        startup_refuses(SECRET, application, "require a loopback listener").await;
    }
}

//! HTTP regressions for signing, cache authentication, traversal, SSRF and FFmpeg policy.
//! Uses the existing fixtures and the same real loopback server as the other API tests.

use std::{collections::HashMap, time::Duration};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use streaming_engine::{
    blob::AudioBuffer,
    storage::{AudioStorage, file::FileStorage},
    streamingpath::{
        hasher::suffix_result_storage_hasher, normalize::SafeCharsType, params::Params,
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{sleep, timeout},
};

use crate::helpers::{TestApp, spawn_app_with_config, spawn_app_with_unsafe};

pub(super) const SECRET: &str = "test-only-secret-with-at-least-32-bytes";

// Sign independently of the server's compute_hash helper to test the wire contract.
fn signature(path: &str, secret: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(path.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn signed_url(app: &TestApp, route: &str, path: &str) -> String {
    format!("{}{route}/{}/{path}", app.address, signature(path, SECRET))
}

async fn cached_body(app: &TestApp, route: &str, path: &str) -> Vec<u8> {
    let (key, query) = path.split_once('?').unwrap_or((path, ""));
    let query = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    let params = Params::from_path(format!("unsafe/{key}"), query).unwrap();
    let prefix = if route == "/meta" {
        "meta_cache:"
    } else {
        "req_cache:"
    };
    let cache_path = app.cache_dir().join(format!(
        "{prefix}:GET:{}",
        suffix_result_storage_hasher(&params)
    ));
    timeout(Duration::from_secs(5), async {
        loop {
            match tokio::fs::read(&cache_path).await {
                Ok(bytes) => break bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("Cannot inspect response cache: {error}"),
            }
        }
    })
    .await
    .expect("handler must populate the response cache")
}

// URL clients normalize raw/encoded dot segments. Send their exact spelling on the wire.
async fn raw_status(app: &TestApp, route: &str, path: &str) -> u16 {
    timeout(Duration::from_secs(10), async {
        let mut socket = TcpStream::connect(("127.0.0.1", app.port)).await.unwrap();
        let request = format!(
            "GET {route}/{}/{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            signature(path, SECRET)
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        socket.read_to_end(&mut response).await.unwrap();
        std::str::from_utf8(&response)
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap()
    })
    .await
    .expect("raw HTTP request must finish")
}

/// Authentication must run before cache lookup, even for already-processed audio.
#[tokio::test]
async fn cached_audio_still_requires_a_valid_signature() {
    let app = spawn_app_with_unsafe(false).await;
    let path = "sample1.mp3?volume=0.5&format=wav&duration=0.25";
    let url = signed_url(&app, "", path);
    let response = app.api_client.get(&url).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert!(
        response
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );
    let body = response.bytes().await.unwrap();
    assert!(
        body.starts_with(b"RIFF"),
        "valid signed transcode must produce WAV"
    );
    assert_eq!(cached_body(&app, "", path).await, body);

    let response = app.api_client.get(&url).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.bytes().await.unwrap(), body);
    for hash in ["unsafe", "invalid", &"0".repeat(64)] {
        let response = app
            .api_client
            .get(format!("{}/{hash}/{path}", app.address))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401, "cache must not authorize {hash}");
    }
    let old_signature = signature(path, "this-is-a-secret");
    let response = app
        .api_client
        .get(format!("{}/{old_signature}/{path}", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        401,
        "the old shipped secret must not authorize a cache hit"
    );

    let response = app
        .api_client
        .get(url)
        .header("Origin", "https://attacker.invalid")
        .header("Range", "bytes=0-15")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 206);
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert!(
        response
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );
    assert_eq!(response.bytes().await.unwrap(), &body[..16]);
}

/// Every processing route must refuse development signatures and cross-origin access.
#[tokio::test]
async fn all_processing_routes_reject_unsafe_by_default() {
    let app = spawn_app_with_unsafe(false).await;
    for route in ["", "/meta", "/params", "/stream", "/thumbnail"] {
        let response = app
            .api_client
            .get(format!("{}{route}/unsafe/sample1.mp3", app.address))
            .header("Origin", "https://attacker.invalid")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401, "unprotected route: {route}");
        assert!(
            response
                .headers()
                .get("access-control-allow-origin")
                .is_none()
        );
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    }
    let response = app
        .api_client
        .get(format!("{}/params/sample1.mp3?format=wav", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        401,
        "params must require a signature too"
    );
    for route in ["/", "/list"] {
        let response = app
            .api_client
            .get(format!("{}{route}", app.address))
            .send()
            .await
            .unwrap();
        assert!(
            !response.status().is_success(),
            "development UI leaked at {route}"
        );
    }
}

/// Independently signed query bytes succeed, but changing or reordering them invalidates the URL.
#[tokio::test]
async fn signed_queries_cannot_be_modified() {
    let app = spawn_app_with_unsafe(false).await;
    let path = "sample1.mp3?volume=0.5&format=wav";
    let url = signed_url(&app, "/params", path);
    let response = app.api_client.get(&url).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let response = app
        .api_client
        .get(format!("{url}&reverse=true"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let changed = format!(
        "{}/params/{}/sample1.mp3?format=wav&volume=0.5",
        app.address,
        signature(path, SECRET)
    );
    assert_eq!(
        app.api_client.get(changed).send().await.unwrap().status(),
        401
    );
}

/// Strict authentication must preserve streaming, introspection and JSON metadata on cache hits.
#[tokio::test]
async fn signed_processing_routes_preserve_their_response_types() {
    let app = spawn_app_with_unsafe(false).await;
    for route in ["/stream", "/params"] {
        let response = app
            .api_client
            .get(signed_url(&app, route, "sample1.mp3"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "signed {route} must remain usable");
        assert!(!response.bytes().await.unwrap().is_empty());
    }
    let response = app
        .api_client
        .get(signed_url(&app, "/meta", "sample1.mp3"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    let body = response.bytes().await.unwrap();
    assert!(
        serde_json::from_slice::<serde_json::Value>(&body)
            .unwrap()
            .is_object()
    );
    assert_eq!(cached_body(&app, "/meta", "sample1.mp3").await, body);
    let response = app
        .api_client
        .get(signed_url(&app, "/meta", "sample1.mp3"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    assert_eq!(response.bytes().await.unwrap(), body);
}

/// Storage must enforce confinement independently of routing, auth and normalization mode.
#[tokio::test]
async fn storage_rejects_escape_keys_for_every_operation() {
    for mode in [SafeCharsType::Default, SafeCharsType::Noop] {
        let storage = FileStorage::new("uploads".into(), String::new(), mode);
        for key in [
            "../Cargo.toml",
            "nested/../../Cargo.toml",
            "/etc/passwd",
            "..\\Cargo.toml",
        ] {
            assert!(storage.get(key).await.is_err(), "read escaped with {key}");
            assert!(
                storage.get_stream(key).await.is_err(),
                "stream escaped with {key}"
            );
            assert!(
                storage
                    .put(key, &AudioBuffer::from_bytes(Vec::new()))
                    .await
                    .is_err(),
                "write escaped with {key}"
            );
            assert!(
                storage.delete(key).await.is_err(),
                "delete escaped with {key}"
            );
        }
    }
}

/// Valid signatures must not let alternate traversal spellings reach storage on any route.
#[tokio::test]
async fn encoded_traversal_is_rejected_before_storage_access() {
    for mode in [SafeCharsType::Default, SafeCharsType::Noop] {
        let app = spawn_app_with_config(false, |c| c.storage.safe_chars = mode.clone()).await;
        for raw in [
            "../Cargo.toml",
            "/etc/passwd",
            "..\\Cargo.toml",
            "../uploads/sample1.mp3",
            "../../../../../tmp/se.log",
        ] {
            let path = urlencoding::encode(raw);
            for route in ["", "/stream", "/meta", "/params", "/thumbnail"] {
                assert_eq!(
                    raw_status(&app, route, &path).await,
                    400,
                    "{route} accepted {raw} with {mode:?}"
                );
            }
        }
        for path in [
            "%2e%2e%2fCargo.toml",
            "%2E%2E%2FCargo.toml",
            "../Cargo.toml",
        ] {
            assert_eq!(
                raw_status(&app, "", path).await,
                400,
                "wire spelling {path} must be rejected"
            );
        }
        match tokio::fs::read_dir(app.result_dir()).await {
            Ok(mut entries) => assert!(
                entries.next_entry().await.unwrap().is_none(),
                "traversal must not write results"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("Cannot inspect result storage: {error}"),
        }
    }
}

/// A source symlink must not expose existing audio outside the configured storage root.
#[cfg(unix)]
#[tokio::test]
async fn source_symlinks_cannot_escape_on_buffered_or_streaming_routes() {
    // Only a fixture-reference symlink is created, never a generated audio file.
    let source = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(
        crate::helpers::fixture_path(),
        source.path().join("escape.mp3"),
    )
    .unwrap();
    let app = spawn_app_with_config(false, |c| {
        c.storage.base_dir = source.path().to_str().unwrap().into()
    })
    .await;
    for route in ["", "/stream"] {
        let response = app
            .api_client
            .get(signed_url(&app, route, "escape.mp3"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            404,
            "{route} must refuse the external symlink"
        );
    }
}

/// Raw and base64-encoded filters must pass the same graph/numeric validation before FFmpeg.
#[tokio::test]
async fn unsafe_filters_are_rejected_on_both_processing_paths() {
    let app = spawn_app_with_unsafe(false).await;
    for (field, value) in [
        ("bandpass", "f=1000,anull"),
        ("echo", "1;amovie=/etc/passwd"),
        ("filter_1", "amovie=/etc/passwd"),
        ("filter_1", "sine=d=999999"),
        ("filter_1", "volume=1,anull"),
        ("speed", "NaN"),
        ("channels", "9999"),
        ("filter_1", "atempo=0.0001"),
        ("option_1", "-map_metadata"),
    ] {
        let path = format!("sample1.mp3?{field}={}", urlencoding::encode(value));
        for route in ["", "/stream"] {
            let response = app
                .api_client
                .get(signed_url(&app, route, &path))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 400, "{route} accepted {field}={value}");
        }
    }
    let encoded = URL_SAFE_NO_PAD.encode(br#"{"custom_filters":["amovie=/etc/passwd"]}"#);
    for route in ["", "/stream"] {
        let path = format!("sample1.mp3?encoded={encoded}");
        assert_eq!(
            app.api_client
                .get(signed_url(&app, route, &path))
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
    }
    let path = "sample1.mp3?filter_1=volume%3D0.5&duration=0.25&format=wav";
    let response = app
        .api_client
        .get(signed_url(&app, "", path))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        200,
        "allowlisted custom filters must remain usable"
    );
    assert!(response.bytes().await.unwrap().starts_with(b"RIFF"));
}

/// Configured filter policy must apply to both buffered and streaming work, not just parsing.
#[tokio::test]
async fn configured_filter_limits_are_enforced_over_http() {
    for disable_volume in [true, false] {
        let app = spawn_app_with_config(false, |c| {
            c.processor.disabled_filters = if disable_volume {
                vec!["volume".into()]
            } else {
                vec![]
            };
            c.processor.max_filter_ops = if disable_volume { 32 } else { 1 };
        })
        .await;
        for route in ["", "/stream"] {
            let path = if disable_volume {
                "sample1.mp3?volume=0.5"
            } else {
                "sample1.mp3?volume=0.5&speed=1.1"
            };
            let response = app
                .api_client
                .get(signed_url(&app, route, path))
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                500,
                "configured policy must refuse {path} on {route}"
            );
        }
    }
}

/// Private addresses and the cloud metadata endpoint must be refused even with valid signatures.
#[tokio::test]
async fn signed_remote_sources_cannot_target_private_addresses() {
    let app = spawn_app_with_unsafe(false).await;
    for remote in [
        format!("http://127.0.0.1:{}/health", app.port),
        "http://[::1]/".into(),
        "http://169.254.169.254/".into(),
        "http://10.0.0.1/".into(),
    ] {
        let response = app
            .api_client
            .get(signed_url(&app, "", &urlencoding::encode(&remote)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403, "SSRF guard accepted {remote}");
    }
}

/// Native processing failures must not return internal diagnostic details to clients.
#[tokio::test]
async fn processing_errors_do_not_disclose_internal_details() {
    let app = spawn_app_with_unsafe(false).await;
    let response = app
        .api_client
        .get(signed_url(
            &app,
            "",
            "sample1.mp3?codec=nonexistent_security_probe_codec",
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.bytes().await.unwrap()).unwrap(),
        serde_json::json!({"error": "Internal server error"})
    );
}

/// Direct processor callers must receive the same filter and finite-number protection as HTTP callers.
#[test]
fn unsafe_filter_graphs_and_non_finite_values_are_rejected() {
    for filter in [
        "volume=1;amovie=/etc/passwd",
        "amovie=secret",
        "volume=1,anull",
        "volume='1'",
        "sine=d=999999",
    ] {
        let params = Params {
            custom_filters: Some(vec![filter.into()]),
            ..Default::default()
        };
        assert!(params.validate_security().is_err(), "accepted {filter}");
    }
    for value in [f64::NAN, f64::INFINITY, -1.0, 0.0] {
        let params = Params {
            speed: Some(value),
            ..Default::default()
        };
        assert!(params.validate_security().is_err());
    }
    let params = Params {
        volume: Some(0.5),
        ..Default::default()
    };
    assert!(
        params
            .validate_filter_policy(1, &["volume".into()])
            .is_err()
    );
    assert!(params.validate_filter_policy(0, &[]).is_err());
    assert!(
        Params::from_path("unsafe/sample1.mp3".into(), HashMap::new())
            .unwrap()
            .validate_security()
            .is_ok()
    );
}

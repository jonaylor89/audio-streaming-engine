//! Shared loopback application setup, isolated runtime storage and existing audio fixtures.

use once_cell::sync::Lazy;
use std::path::PathBuf;
use streaming_engine::{
    config::{
        CacheSettings, FilesystemCacheSettings, Settings, StorageSettings, get_configuration,
    },
    startup::Application,
    telemetry::{get_subscriber, init_subscriber},
};
use tokio::task::JoinHandle;

static TRACING: Lazy<()> = Lazy::new(|| {
    let default_filter_level = "info".to_string();
    let subscriber_name = "test".to_string();

    if std::env::var("TEST_LOG").is_ok() {
        let subscriber = get_subscriber(subscriber_name, default_filter_level, std::io::stdout);
        init_subscriber(subscriber);
    } else {
        let subscriber = get_subscriber(subscriber_name, default_filter_level, std::io::sink);
        init_subscriber(subscriber);
    }
});

// ---------------------------------------------------------------------------
// Test app
// ---------------------------------------------------------------------------

pub struct TestApp {
    pub address: String,
    pub port: u16,
    pub api_client: reqwest::Client,
    server_handle: JoinHandle<()>,
    /// Per-server temp directory for cache and result storage.
    /// Automatically cleaned up when the test finishes.
    _tmp_dir: tempfile::TempDir,
}

impl TestApp {
    pub fn cache_dir(&self) -> PathBuf {
        self._tmp_dir.path().join("cache")
    }

    pub fn result_dir(&self) -> PathBuf {
        self._tmp_dir.path().join("results")
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        self.server_handle.abort();
    }
}

pub async fn spawn_app() -> TestApp {
    spawn_app_with_unsafe(true).await
}

pub async fn spawn_app_with_unsafe(allow_unsafe_urls: bool) -> TestApp {
    spawn_app_with_config(allow_unsafe_urls, |_| {}).await
}

pub async fn spawn_app_with_config(
    allow_unsafe_urls: bool,
    configure: impl FnOnce(&mut Settings),
) -> TestApp {
    Lazy::force(&TRACING);

    // Each test server gets its own temp directory so parallel tests
    // never race on shared cache/results dirs.
    let tmp_dir = tempfile::tempdir().expect("failed to create temp dir");

    let configuration = {
        let mut c = get_configuration().expect("Failed to read configuration");
        c.port = 0;
        c.application.host = "127.0.0.1".into();
        c.application.hmac_secret = "test-only-secret-with-at-least-32-bytes".to_string().into();
        c.application.allow_unsafe_urls = allow_unsafe_urls;
        c.application.clear_on_startup = false;
        c.cache = CacheSettings::Filesystem(FilesystemCacheSettings {
            base_dir: tmp_dir.path().join("cache").to_str().unwrap().into(),
            // Derived Default sets this to zero, immediately evicting every response.
            max_size_mb: 64,
        });
        c.result_storage = Some(StorageSettings {
            base_dir: tmp_dir.path().join("results").to_str().unwrap().into(),
            ..Default::default()
        });
        configure(&mut c);
        c
    };

    let application = Application::build(configuration.clone())
        .await
        .expect("Failed to build application");

    let application_port = application.port;
    let address = format!("http://localhost:{}", application_port);

    let server_handle = tokio::spawn(async move {
        application
            .run_until_stopped()
            .await
            .expect("test server exited unexpectedly");
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    TestApp {
        address,
        port: application_port,
        api_client: client,
        server_handle,
        _tmp_dir: tmp_dir,
    }
}

// ---------------------------------------------------------------------------
// Audio fixtures
// ---------------------------------------------------------------------------

/// Path to the MP3 test fixture (uploads/sample1.mp3).
pub fn fixture_path() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("uploads/sample1.mp3");
    assert!(
        path.exists(),
        "Test fixture not found at {:?}. Ensure uploads/sample1.mp3 exists.",
        path,
    );
    path
}

/// Load the MP3 test fixture as raw bytes.
pub fn load_fixture_bytes() -> bytes::Bytes {
    bytes::Bytes::from(std::fs::read(fixture_path()).unwrap())
}

/// Decode the MP3 test fixture to mono f32 PCM.
pub fn load_fixture_pcm() -> ffmpeg::PcmData {
    ffmpeg::decode_to_pcm(load_fixture_bytes()).expect("fixture should decode to PCM")
}

/// Generate a minimal valid WAV file (1 sample, 8 kHz, 16-bit mono).
pub fn minimal_wav_file() -> Vec<u8> {
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&38u32.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&8000u32.to_le_bytes()); // sample rate
    wav.extend_from_slice(&16000u32.to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&2u32.to_le_bytes());
    wav.extend_from_slice(&0i16.to_le_bytes());
    wav
}

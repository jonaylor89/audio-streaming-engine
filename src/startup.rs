use crate::cache::{AudioCache, Cache};
use crate::config::{Settings, StorageClient, StorageSettings};
use crate::inflight::InflightTracker;
use crate::metrics::{setup_metrics_recorder, track_metrics};
use crate::middleware::auth_middleware;
use crate::middleware::cache_middleware;
use crate::processor::Processor;
use crate::remote::RemoteFetcher;
use crate::routes::health::health_check;
use crate::routes::list::list_handler;
use crate::routes::meta::meta_handler;
use crate::routes::params::params;
use crate::routes::root::root_handler;
use crate::routes::stream::stream_handler;
use crate::routes::streamingpath::streamingpath_handler;
use crate::routes::thumbnail::thumbnail_handler;
use crate::state::{AppStateDyn, WebConfig};
use crate::storage::AudioStorage;
#[cfg(any(feature = "s3", feature = "gcs"))]
use crate::storage::CachedStorage;
#[cfg(feature = "filesystem")]
use crate::storage::file::FileStorage;
#[cfg(feature = "gcs")]
use crate::storage::gcs::GCloudStorage;
#[cfg(feature = "s3")]
use crate::storage::s3::S3Storage;
use axum::extract::{MatchedPath, Request};
use axum::middleware;
use axum::routing::get;
use axum::{Router, serve::Serve};
use color_eyre::Result;
use color_eyre::eyre::{WrapErr, eyre};
use secrecy::ExposeSecret;
use std::future::ready;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;
use tracing::{debug, info, info_span};

pub struct Application {
    pub port: u16,
    server: Serve<TcpListener, Router, Router>,
}

impl Application {
    pub async fn build(config: Settings) -> Result<Self> {
        let secret = config.application.hmac_secret.expose_secret();
        color_eyre::eyre::ensure!(
            secret.len() >= 32 && secret != "change-me-to-a-real-secret",
            "Set APP_APPLICATION__HMAC_SECRET to a random secret of at least 32 bytes"
        );
        if config.application.allow_unsafe_urls || config.application.allow_private_remote_urls {
            let host: std::net::IpAddr = config.application.host.parse()?;
            color_eyre::eyre::ensure!(
                host.is_loopback(),
                "Unsafe URLs and private remote sources require a loopback listener"
            );
        }
        let address = format!("{}:{}", config.application.host, config.port);
        println!("Server started at {}\n", &address);
        let listener = TcpListener::bind(address).await.wrap_err(
            "Failed to bind to the port. Make sure you have the correct permissions to bind to the port",
        )?;
        let port = listener.local_addr()?.port();

        // The development UI cannot safely hold a server signing secret.
        let web_ui = config.application.web_ui && config.application.allow_unsafe_urls;

        let environment = std::env::var("APP_ENVIRONMENT").unwrap_or_else(|_| "local".into());

        if environment == "localhost" {
            tracing::info!(
                r#"\n
  ____  _                             _             _____             _
 / ___|| |_ _ __ ___  __ _ _ __ ___ (_)_ __   __ _| ____|_ __   __ _(_)_ __   ___
 \___ \| __| '__/ _ \/ _` | '_ ` _ \| | '_ \ / _` |  _| | '_ \ / _` | | '_ \ / _ \
  ___) | |_| | |  __/ (_| | | | | | | | | | | (_| | |___| | | | (_| | | | | |  __/
 |____/ \__|_|  \___|\__,_|_| |_| |_|_|_| |_|\__, |_____|_| |_|\__, |_|_| |_|\___|
                                             |___/              |___/
        "#
            );
        }

        let storage_backend = match &config.storage.client {
            Some(crate::config::StorageClient::S3(_)) => "s3",
            Some(crate::config::StorageClient::GCS(_)) => "gcs",
            None => "filesystem",
        };
        let cache_backend = match &config.cache {
            crate::config::CacheSettings::Redis { .. } => "redis",
            crate::config::CacheSettings::Filesystem(_) => "filesystem",
        };
        let web_config = if web_ui {
            Some(WebConfig {
                port,
                host: config.application.host.clone(),
                storage_backend: storage_backend.to_string(),
                storage_base_dir: config.storage.base_dir.clone(),
                storage_path_prefix: config.storage.path_prefix.clone(),
                cache_backend: cache_backend.to_string(),
                max_filter_ops: config.processor.max_filter_ops,
                concurrency: config.processor.concurrency,
                environment,
            })
        } else {
            None
        };

        let max_source_size = config.processor.max_source_size;
        let remote_cache_ttl = Some(Duration::from_secs(config.processor.remote_cache_ttl_secs))
            .filter(|ttl| !ttl.is_zero());
        let processor = Processor::new(config.processor);

        if config.application.clear_on_startup {
            clear_directory(&config.cache).await;
            if let Some(ref rs) = config.result_storage {
                clear_directory_path(&rs.base_dir).await;
            }
        }

        let cache: Arc<dyn AudioCache> = Arc::new(Cache::new(config.cache).await?);

        info!("initializing source storage");
        let storage = build_storage(config.storage).await?;

        let result_storage = if let Some(result_settings) = config.result_storage {
            info!("initializing separate result storage");
            build_storage(result_settings).await?
        } else {
            info!("result storage not configured, using source storage for results");
            storage.clone()
        };

        let remote = Arc::new(RemoteFetcher::new(
            cache.clone(),
            remote_cache_ttl,
            config.application.allow_private_remote_urls,
        )?);

        let state = AppStateDyn {
            storage,
            result_storage,
            processor: Arc::new(processor),
            cache,
            remote,
            web_config,
            hmac_secret: config.application.hmac_secret.clone(),
            allow_unsafe_urls: config.application.allow_unsafe_urls,
            inflight: Arc::new(InflightTracker::new()),
            max_source_size,
        };

        let server = run(listener, state).await?;

        Ok(Self { port, server })
    }

    pub async fn run_until_stopped(self) -> Result<(), std::io::Error> {
        self.server.await
    }
}

async fn build_storage(settings: StorageSettings) -> Result<Arc<dyn AudioStorage>> {
    match settings.client {
        #[cfg(feature = "s3")]
        Some(StorageClient::S3(s3_settings)) => {
            info!("using S3 storage");
            let local_cache = s3_settings.local_cache.clone();
            let storage = S3Storage::new(
                settings.base_dir,
                settings.path_prefix,
                settings.safe_chars,
                s3_settings.endpoint,
                s3_settings.region,
                s3_settings.bucket,
                s3_settings.access_key.expose_secret(),
                s3_settings.secret_key.expose_secret(),
            )
            .await?;

            storage.ensure_bucket_exists().await?;

            if let Some(ref cache_settings) = local_cache {
                info!(
                    base_dir = cache_settings.base_dir,
                    max_size_mb = cache_settings.max_size_mb,
                    "local source cache enabled for S3"
                );
                Ok(Arc::new(CachedStorage::new(storage, cache_settings)))
            } else {
                Ok(Arc::new(storage))
            }
        }
        #[cfg(feature = "gcs")]
        Some(StorageClient::GCS(gcs_settings)) => {
            info!("using GCS storage");
            let local_cache = gcs_settings.local_cache.clone();
            let storage = GCloudStorage::new(
                settings.base_dir,
                settings.path_prefix,
                settings.safe_chars,
                gcs_settings.bucket,
            )
            .await;

            if let Some(ref cache_settings) = local_cache {
                info!(
                    base_dir = cache_settings.base_dir,
                    max_size_mb = cache_settings.max_size_mb,
                    "local source cache enabled for GCS"
                );
                Ok(Arc::new(CachedStorage::new(storage, cache_settings)))
            } else {
                Ok(Arc::new(storage))
            }
        }
        #[cfg(feature = "filesystem")]
        None => {
            info!("using filesystem storage");
            let storage = FileStorage::new(
                PathBuf::from(settings.base_dir),
                settings.path_prefix,
                settings.safe_chars,
            );
            Ok(Arc::new(storage))
        }
        #[cfg(not(any(feature = "s3", feature = "gcs", feature = "filesystem")))]
        _ => Err(eyre!(
            "No storage backend feature enabled. Enable one of: filesystem, gcs, s3"
        )),
        #[cfg(not(feature = "s3"))]
        Some(StorageClient::S3(_)) => Err(eyre!("S3 storage requested but s3 feature not enabled")),
        #[cfg(not(feature = "gcs"))]
        Some(StorageClient::GCS(_)) => {
            Err(eyre!("GCS storage requested but gcs feature not enabled"))
        }
        #[cfg(not(feature = "filesystem"))]
        None => Err(eyre!(
            "Filesystem storage requested but filesystem feature not enabled"
        )),
    }
}

async fn run(
    listener: TcpListener,
    state: AppStateDyn,
) -> Result<Serve<TcpListener, Router, Router>> {
    let recorder_handle = setup_metrics_recorder();
    let web_ui = state.web_config.is_some();

    let mut app = Router::new()
        .route("/health", get(health_check))
        .route("/metrics", get(move || ready(recorder_handle.render())))
        .route("/openapi.json", get(crate::routes::openapi::openapi_json))
        .route(
            "/api-schema",
            get(crate::routes::openapi::get_openapi_schema),
        );

    if web_ui {
        info!("web UI enabled at /");
        app = app
            .route("/", get(root_handler))
            .route("/list", get(list_handler));
    }

    let app = app
        .route_layer(middleware::from_fn(track_metrics))
        .merge(
            Router::new()
                .route("/meta/{*streamingpath}", get(meta_handler))
                .route("/thumbnail/{*streamingpath}", get(thumbnail_handler))
                .route("/{*streamingpath}", get(streamingpath_handler))
                .route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    cache_middleware,
                ))
                // Last-added route layer runs first: authenticate cache hits too.
                .route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    auth_middleware,
                )),
        )
        .merge(
            Router::new()
                .route("/stream/{*streamingpath}", get(stream_handler))
                .route("/params/{*streamingpath}", get(params))
                .route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    auth_middleware,
                )),
        )
        .layer(middleware::from_fn(
            |req: Request, next: middleware::Next| async move {
                let mut response = next.run(req).await;
                response.headers_mut().insert(
                    axum::http::header::X_CONTENT_TYPE_OPTIONS,
                    axum::http::HeaderValue::from_static("nosniff"),
                );
                response
            },
        ))
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &Request<_>| {
                // Log the matched route's path (with placeholders not filled in).
                // Use request.uri() or OriginalUri if you want the real path.
                let matched_path = request
                    .extensions()
                    .get::<MatchedPath>()
                    .map(MatchedPath::as_str);

                info_span!(
                    "http_request",
                    method = ?request.method(),
                    matched_path,
                    some_other_field = tracing::field::Empty,
                )
            }),
        )
        .with_state(state);

    debug!("listening on {}", listener.local_addr().unwrap());
    let server = axum::serve(listener, app);

    Ok(server)
}

/// Clear the contents of a cache directory based on cache config.
async fn clear_directory(cache: &crate::config::CacheSettings) {
    match cache {
        crate::config::CacheSettings::Filesystem(fs) => {
            clear_directory_path(&fs.base_dir).await;
        }
        crate::config::CacheSettings::Redis { .. } => {
            info!("clear_on_startup: skipping Redis cache (use FLUSHDB manually)");
        }
    }
}

/// Remove all files in a directory, recreating it if needed.
async fn clear_directory_path(path: &str) {
    let p = std::path::Path::new(path);
    if p.exists() {
        match tokio::fs::remove_dir_all(p).await {
            Ok(()) => info!("clear_on_startup: cleared {}", path),
            Err(e) => tracing::warn!("clear_on_startup: failed to clear {}: {}", path, e),
        }
    }
    if let Err(e) = tokio::fs::create_dir_all(p).await {
        tracing::warn!("clear_on_startup: failed to recreate {}: {}", path, e);
    }
}

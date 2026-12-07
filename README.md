# Audio Streaming Engine

On-the-fly audio processing server. Think [Thumbor](https://github.com/thumbor/thumbor) / [Imagor](https://github.com/cshum/imagor), but for audio.

Process audio files through URL parameters — apply effects, convert formats, slice, reverse, and stream the result back in real time.

## Security and deployment

Set `APP_APPLICATION__HMAC_SECRET` to a random secret of at least 32 bytes
(`openssl rand -hex 32`). Startup fails without it. Never expose a signing
service or the secret to untrusted clients.

Production URLs are `/{signature}/{source}?{query}`. The signature is hex
HMAC-SHA256 over the **exact percent-encoded source path plus query string**,
excluding the signature and route prefix; omit `?` when there is no query.
Query order is significant. The same convention applies to `/meta`, `/params`,
`/stream`, and `/thumbnail`. This replaces signing reserialized Params.
Existing signed URLs may need regeneration.

`/unsafe` is disabled by default. To use the development examples below, enable
`APP_APPLICATION__ALLOW_UNSAFE_URLS=true` on a loopback listener only.
The UI and `/list` are available only in that development mode.
**Do not expose development mode through a proxy or tunnel.**
Private-remote-source overrides also require loopback binding.
Cross-origin browser access is no longer implicitly enabled.

The MCP server requires `STREAMING_ENGINE_HMAC_SECRET` with the same value as the
engine's secret. Docker runs as UID/GID 10001; ensure mounted cache/results
directories are writable by that UID. Source uploads are mounted read-only.
Configure result storage separately from sources; Compose and the image do so.

Before upgrading, purge existing response caches and generated results, rotate
any previously deployed signing secret, and investigate possible file disclosure.
See [SECURITY_AUDIT.md](SECURITY_AUDIT.md) for remaining risks and
[the live verification report](docs/security-verification.md) for cleared findings.
Run the security integration tests with `cargo test --test api security`.
The optional MCP end-to-end test requires Node.js and `npm ci --prefix mcp-server`;
run it with `cargo test --test api security_mcp -- --ignored`.

## Quick Start

```sh
# Local development only (binds to 127.0.0.1)
export APP_APPLICATION__HMAC_SECRET=$(openssl rand -hex 32)
export APP_APPLICATION__ALLOW_UNSAFE_URLS=true
cargo run

# Process audio via URL
curl "http://localhost:8080/unsafe/sample.mp3?reverse=true&fade_in=1&speed=0.8"

# Get audio metadata
curl "http://localhost:8080/meta/unsafe/sample.mp3"
```

### MCP Integration (Connect to LLMs)

See [MCP README](./mcp-server/README.md)

## How It Works

```
GET /unsafe/AUDIO_URL?effect1=value&effect2=value
```

The server fetches the audio, builds an FFmpeg filter chain from the query parameters, processes it, caches the result, and streams it back.

```
/HASH|unsafe/AUDIO?param1=value1&param2=value2&...
```

- `HASH` — URL signature hash, or `unsafe` for development
- `AUDIO` — audio URI (local file or remote URL)

### Remote Sources

Remote URLs should be percent-encoded so their own query strings survive (e.g. `/unsafe/https%3A%2F%2Fexample.com%2Fsong.mp3%3Ftoken%3Dabc`). Besides direct file URLs, these page links are resolved to the underlying audio:

- **Audius** track pages (`audius.co/<artist>/<track>`)
- **Internet Archive** items (`archive.org/details/<item>` picks an audio file; `archive.org/details/<item>/<file>` fetches that file)
- **Dropbox** share links (`dropbox.com/s/...`, `dropbox.com/scl/fi/...?rlkey=...`)
- **Google Drive** file links (`drive.google.com/file/d/<id>/view`, `/open?id=`, `/uc?id=`)
- **OneDrive** share links (`1drv.ms/...`, `onedrive.live.com/...`, `<tenant>.sharepoint.com/:u:/...`)
- **GitHub** file pages (`github.com/<owner>/<repo>/blob/<ref>/<path>`)

Downloaded sources are cached for `processor.remote_cache_ttl_secs` (default 3600; `0` disables). For safety, remote fetches to loopback, private and link-local addresses are refused, including via redirects; set `application.allow_private_remote_urls: true` only for local development.

## Supported Parameters

### Format & Encoding
- `format` — Output format (mp3, wav, etc.)
- `codec` — Audio codec
- `sample_rate` — Sample rate in Hz
- `channels` — Number of audio channels
- `bit_rate` — Bit rate in kbps
- `bit_depth` — Bit depth
- `quality` — Encoding quality (0.0–1.0)
- `compression_level` — Compression level

### Time Operations
- `start_time` — Start time in seconds
- `duration` — Duration in seconds
- `speed` — Playback speed multiplier
- `reverse` — Reverse audio (true/false)

### Volume Operations
- `volume` — Volume adjustment multiplier
- `normalize` — Normalize audio levels (true/false)
- `normalize_level` — Target normalization level in dB

### Audio Effects
- `lowpass` / `highpass` / `bandpass` — Filter cutoff frequencies
- `bass` / `treble` — Boost/cut levels
- `echo` / `chorus` / `flanger` / `phaser` / `tremolo` — Effect parameters
- `compressor` — Compressor parameters
- `noise_reduction` — Noise reduction parameters

### Fades
- `fade_in` / `fade_out` — Duration in seconds
- `cross_fade` — Cross-fade duration in seconds

### Advanced
- `custom_filters` — Custom FFmpeg filter parameters
- `custom_options` — Custom FFmpeg options
- `tags` — Metadata tags (as `tag_NAME=VALUE`)

### Tags-only Edits

```sh
curl "http://localhost:8080/unsafe/sample1.mp3?tag_title=Preview"
```

When tags are the only active change, the server copies compressed audio packets instead of decoding and re-encoding. This preserves the source codec and container, retains existing tags unless overridden, and avoids another lossy encoding pass. Explicit encoding settings, format conversions, trims, or filters still use the processing pipeline.

On `/stream`, Ogg remuxes are emitted incrementally. Other tags-only formats are finalized in memory before delivery so seek-back headers (including MP3 duration/gapless information) remain correct. Like the processing pipeline, remuxing keeps the selected audio stream, not other streams such as cover art.

## Endpoints

### Preview Parameters — `/params`

```sh
curl "http://localhost:8080/params/unsafe/sample.mp3?reverse=true&fade_in=1"
```

### Audio Metadata — `/meta`

```sh
curl "http://localhost:8080/meta/unsafe/sample.mp3"
```

## Storage Backends

- **Local File System** (`filesystem` feature — default)
- **AWS S3 / MinIO** (`s3` feature)
- **Google Cloud Storage** (`gcs` feature)

```sh
cargo build --features filesystem   # default
cargo build --features gcs
cargo build --features s3
cargo build --features "filesystem,gcs"
```

## Configuration

Uses YAML config files + environment variable overrides.

- `config/base.yml` — Base configuration
- `config/local.yml` — Development
- `config/production.yml` — Production

Environment variables: `APP_SECTION__KEY=value` (e.g., `APP_APPLICATION__PORT=8080`)

See [architecture docs](./docs/ARCHITECTURE.md) for details.

## Development

```sh
just dev          # Run with auto-reload
just test         # Run tests
just bench        # Run benchmarks
just lint         # Clippy
just fmt          # Format
just check        # Full check: fmt, lint, build, test
```

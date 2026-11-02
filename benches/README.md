# Benchmarks

Three focused suites using [Divan](https://docs.rs/divan/latest/divan/).

## Suites

| File | What it measures | FFmpeg? |
|------|-----------------|---------|
| `processing.rs` | Passthrough, transcode, filter chains, streaming-vs-buffered, thumbnail pipeline | Yes — uses real fixtures from `uploads/` |
| `hashing.rs` | Storage hashing, params hashing, HMAC, params parsing & serialization, path normalization | No — pure CPU |
| `io.rs` | `FileStorage` and `FileSystemCache` put/get at 10KB–1MB | No — filesystem I/O |

## Running

```bash
# All benchmarks
cargo bench

# Single suite
cargo bench --bench processing
cargo bench --bench hashing
cargo bench --bench io

# Single function
cargo bench --bench processing -- passthrough
```

## Tags-only Remuxing

```bash
cargo bench --bench processing -- tags_only
```

`tags_only::packet_copy` measures the metadata fast path; `tags_only::reencode_baseline` explicitly requests the default MP3 encoder to reproduce the previous decode/encode behavior. Both use `uploads/sample1.mp3`, identical title metadata, the processor semaphore, and blocking-task dispatch. These measure processing, not HTTP, storage, or response-cache latency.

A local Apple Silicon / FFmpeg 9.0.2 release run with 30 samples measured median **0.587 ms** for packet copy versus **230.6 ms** for the re-encode baseline (about **390×** for this 32.8-second MP3). This is a fixture-specific processing result, not an end-to-end server speedup.

Packet-integrity integration tests also use `ffprobe` from `FFMPEG_DIR/bin` or `PATH`, with audio passed over pipes rather than temporary files.

## Fixtures

Benchmarks that hit FFmpeg use real audio files from `uploads/`:
- `sample1.mp3` — 32s stereo MP3 @ 48kHz (~776KB)
- `test_tone.wav` — 5s mono PCM @ 44.1kHz (~432KB)

## Notes

- Processing benchmarks are annotated with `ignore = cfg!(codspeed)` so they run
  locally but are skipped in CI CodSpeed mode (they're too slow for wall-clock instrumentation).
- FFmpeg log level is set to `AV_LOG_ERROR` at init to suppress noisy warnings
  (e.g. `mp3float` timestamp messages).

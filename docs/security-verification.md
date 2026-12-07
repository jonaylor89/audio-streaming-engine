# Live hardening verification

## Reproduce

```sh
cargo test
# Security checks only:
cargo test --test api security
# Optional end-to-end MCP test:
npm ci --prefix mcp-server
cargo test --test api security_mcp -- --ignored
```

Security checks are part of the existing Rust API integration suite, registered in
`tests/api/main.rs`:

- `security.rs` uses the shared test application to send real loopback HTTP requests
  through the production router. Raw traversal spellings use a TCP connection so
  the HTTP client cannot normalize away the attack before transmission.
- `security_startup.rs` executes Cargo's freshly built server binary and verifies
  fail-closed startup and the reason for rejection.
- `security_mcp.rs` launches the actual Node MCP stdio server against the shared
  strict engine. It is explicitly ignored by default, so ordinary Rust tests do
  not require Node/npm. The opt-in command above runs it; it is not silently skipped
  when dependencies are missing.

**Result:** `cargo test` passed 180 tests (102 unit, 75 API integration and 3
documentation tests), with the optional MCP test ignored. The separate opt-in MCP
run also passed. This replaces the former standalone Python smoke script; the
original 94 smoke assertions are covered by behavior-focused integration tests,
not counted as 94 separate test cases.

Tests use the existing audio fixtures under `uploads/`, never generated audio
files. Runtime cache/results, startup config and fixture-reference symlinks use
RAII-managed temporary directories following the existing integration helper.
Server tasks and child processes are stopped on completion or failure. Tests use
a fixed test-only signing secret, never a deployment credential. Cache regressions
wait for the exact populated cache entry instead of relying on sleeps or log text;
the helper now gives the cache a nonzero capacity to prevent immediate eviction.

## Findings removed from the audit after live retesting

| Former finding | Observed result |
|---|---|
| Traversal-based file disclosure/result writes | Validly signed requests containing traversal returned **400**, not file contents. Tested raw `..`, encoded slashes, fully encoded/mixed-case dot segments, absolute paths, backslashes, the original `/tmp/se.log` traversal and an existing readable audio target outside the logical root. Replayed across audio, stream, metadata, params and thumbnail routes. Existing-audio traversal produced no MP3 result under either default or noop storage normalization. |
| Static symlink escape | An alias pointing to the existing MP3 fixture outside the configured source root returned **404** on buffered and streaming routes. This verifies a static escape, not concurrent replacement or hard-link protection. |
| Shipped-secret/default authentication bypass | The actual process refused startup with empty, original shipped and placeholder secrets. With an explicitly configured test secret, all five processing routes refused `/unsafe` with **401**. An old-secret forgery also returned **401**. |
| Unauthenticated params inspection | Both unsigned `/params/sample1.mp3` and `/params/unsafe/sample1.mp3` returned **401**; signed introspection returned **200**. |
| Authentication skipped by cache hits | A signed WAV transcode returned **200**; the test waited for the exact persisted response-cache entry and subsequent cached bytes matched the original. Subsequent unsafe, malformed and all-zero signatures for the same parameters returned **401**. |
| Signature reserialization ambiguity | An independently computed HMAC over the exact transmitted source/query succeeded; appending another query parameter without resigning returned **401**. |
| Filter-graph injection | Graph delimiters, `amovie`, synthetic-source filters, injected raw filter arguments, encoded custom filters and custom options returned **400**. NaN, oversized channels and extreme tempo were also refused on buffered/streaming routes. An allowlisted custom volume filter still returned processed audio with **200**. |
| Unenforced filter-policy configuration | Separate live server instances configured with disabled `volume` or a one-operation cap refused the corresponding requests. Disabled volume was tested on both buffered and streaming paths. Policy failures currently surface as non-200 server errors; moving these to structured 400 responses is an API-quality follow-up. |
| Default browser access/content confusion | Fresh/cached audio responses had `nosniff` and no wildcard CORS. Repeated signed metadata requests remained parseable JSON with an application/json MIME type. The original identical-output example was not, by itself, proof of arbitrary cache poisoning. |
| Publicly bindable SSRF/auth development bypasses | Enabling either override with `0.0.0.0` made the actual process exit with the expected loopback-requirement error. Default signed fetches targeting IPv4/IPv6 loopback, private IPv4 and cloud metadata returned **403**. Proxy exposure remains a separate deployment risk. |
| Default UI/list exposure and detailed 5xx disclosure | The strict instance did not expose UI/list; a forced codec-processing error returned only `{"error":"Internal server error"}`. This does not prove that logs contain no sensitive data. |
| MCP reliance on unsafe URLs/traversal amplification | Real `process_audio`, `preview_audio_params` and `get_audio_metadata` tool calls succeeded against the strict live engine. A traversal tool input was refused. |

Positive controls verified that signed transcoding, streaming, parameter preview,
metadata and allowlisted filtering still work. Attack checks used valid fresh
signatures where appropriate so a traversal/filter rejection was not merely an
authentication failure.

## Deployment checks and limits

Offline checks using the installed Docker Compose CLI passed:

- Rendering without `APP_APPLICATION__HMAC_SECRET` failed as required.
- Rendering with a fresh secret produced read-only upload mounts, separate result
  storage and no published Redis port.

**The Docker daemon was unavailable** (`docker info` could not connect to its
socket). No claim is made that the image was built or that non-root container I/O,
volume ownership or deployed networking was verified live.

Other boundaries not cleared by these probes include native demuxer secondary-file
denial, resource budgets, concurrent filesystem races, hard links, expiry/tenant
isolation, arbitrary allowed-filter cost, dependency advisories, cloud backends and
actual ingress/egress configuration. They remain in `SECURITY_AUDIT.md`.

## Breaking security contract retained

- Startup requires an explicitly supplied signing secret of at least 32 bytes.
- Signatures cover the exact encoded source path and query, excluding the signature
  and route prefix. Query ordering matters; omit `?` when no query is present.
- Existing URLs using the old parameter-reserialization contract must be regenerated.
- Unsafe URLs are disabled by default; opting in requires loopback-only development.
- MCP requires `STREAMING_ENGINE_HMAC_SECRET` matching the engine secret.
- Wildcard CORS and production UI/list access are not restored for compatibility.

See `README.md` for deployment and migration instructions. These results support
removing the specific retested findings, not declaring the application invulnerable.

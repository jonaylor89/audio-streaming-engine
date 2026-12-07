# Security audit — open findings

This file tracks **remaining risks and unverified release gates only**. Findings
that passed live retesting have been removed. Reproduction commands, results and
scope limits are recorded in [docs/security-verification.md](docs/security-verification.md).
Passing those checks does not establish that the server is free of vulnerabilities.

## P1 — Processing has no hard resource budget

**Surfaces:** filesystem reads, native decoding/filters, thumbnail analysis,
response/result storage and task admission.

- Local sources are fully buffered before the source-size check.
- Small compressed inputs can expand into large PCM/output buffers; reverse,
  normalization and thumbnail analysis can retain substantial memory.
- Allowed filter arguments are not comprehensively cost-bounded.
- A concurrency semaphore limits simultaneous processing, not per-job memory,
  output size, CPU time, queued requests or total disk consumption.
- Thumbnail-specific duration/min/max query values need finite-number, range and
  consistency validation independently of the ordinary processing parameters.

**Required:** bounded reads/output, admission and rate limits, disk quotas, and
killable unprivileged processing workers with OS memory/CPU limits. A timeout
around `spawn_blocking` alone cannot stop native processing.

**Verification pending:** resource-limit tests using adversarial inputs in an
isolated environment. Do not deliberately exhaust a shared development machine.

## P2 — Signed URLs are replayable bearer capabilities

There is no expiry, individual revocation or tenant authorization boundary.
Anyone holding a URL can replay it. Signatures and remote-source credentials may
appear in URLs, logs, browser history or MCP tool output.

**Required where access is private:** TLS, URL/log redaction, an expiry/revocation
protocol and explicit authorization/tenant rules. Restrict public metrics at the
ingress; health, metrics and API schema endpoints remain unauthenticated.

**Verification pending:** complete logging/telemetry review and deployment access
control tests. Live generic-5xx tests do not establish that logs are sanitized.

## P2 — Development bypasses remain dangerous behind proxies

Explicit unsafe/private-remote overrides now require a loopback listener, but a
reverse proxy or tunnel can still expose a loopback service publicly. Loopback
binding is not end-user authorization.

**Required:** never proxy an instance with development bypasses enabled to
untrusted clients; retain production egress restrictions as defense in depth.

**Verification pending:** actual ingress/tunnel configuration review. Public-bind
startup rejection and default SSRF refusal were verified live and are not open
findings here.

## P2 — Native-input and supply-chain assurance is incomplete

The FFmpeg secondary-input `io_open` denial builds and handles ordinary fixtures,
but a malicious-container test has not yet demonstrated that denial through each
relevant demuxer. The live filter-injection checks do not exercise this separate
boundary.

**Required:** malicious-container/secondary-resource tests, malformed-input
fuzzing, FFI ownership review, Rust/npm advisory scanning, verified FFmpeg download
checksums, pinned image digests and a codec security-update process.

**Status:** unverified assurance work, not evidence of a demonstrated RCE exploit.

## P2 — Deployment and cloud-backend verification remains incomplete

The Docker daemon was unavailable during retesting. Compose configuration checks
passed, but UID/GID 10001 execution, mounted-volume permissions, actual read-only
source mounts and container networking have not been exercised in a running image.
S3/GCS feature builds and actual Cloud Run deployment were not tested.

**Required:** build/run the image, verify writable cache/results and read-only
sources, inject the required signing secret in every deployment manifest, and
exercise supported cloud backends before release.

## P3 — Filesystem trust assumptions need adversarial testing

A static symlink to an existing file outside the source root was refused live on
both buffered and streaming routes. Concurrent symlink replacement was not tested.
Directory capabilities do not prevent disclosure through an already-created hard
link to a sensitive file.

**Required:** keep storage roots, configured ancestors and cache directories
unwritable by untrusted OS users; test replacement races and hard-link scenarios
in isolated CI. Do not treat the successful static-symlink test as a race proof.

## P3 — Thumbnail selection settings are omitted from cache identity

**Source-reviewed; successful conflicting responses not yet reproduced live.**
`ThumbnailQuery` selection fields (`thumbnail_duration`, minimum and maximum) are
separate from `Params`, but response-cache and thumbnail-result keys are derived
from `Params`. Different selections can therefore address the same entry.

**Required:** include validated thumbnail configuration in both cache/result keys
and test requests with different selections in fresh and warmed instances. This is
a result-selection correctness risk, not proof of arbitrary content poisoning.

## P3 — Result keys retain a truncated SHA-1 suffix

`src/streamingpath/hasher.rs` uses the first **10 bytes = 20 hex digits = 80 bits**
of SHA-1 in suffix-based result filenames. The original report's 40-bit claim was
incorrect. No practical collision exploit was demonstrated, and this implementation
has not been changed.

**Deferred defense in depth:** migrate to full SHA-256/content-addressed result
keys and invalidate old results. Keep deterministic cache-key serialization under
review as new request parameters are added.

## Upgrade prerequisites

- Inject a fresh signing secret (`openssl rand -hex 32`) and regenerate existing
  URLs using the exact-byte signing contract in `README.md`. Startup without a
  secret of at least 32 bytes fails; the old signing behavior is not retained.
- Give MCP the same secret through `STREAMING_ENGINE_HMAC_SECRET`.
- Purge pre-upgrade caches/results. If an old instance was exposed, review
  filesystem changes and rotate potentially disclosed credentials; a code fix
  cannot undo past disclosure.
- Keep unsafe mode disabled outside deliberate loopback-only development.

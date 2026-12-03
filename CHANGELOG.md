# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Security

- JWT signature keys follow NSA advisory PP-26-4956 (December 2026), with a stricter floor. RSA keys must be at least 4096 bits: static keys under that size are refused at startup and JWKS keys under it are ignored. `ES256`, `ES384` and EdDSA are no longer supported (`jsonwebtoken` has no `ES512`), and JWKS endpoints can no longer supply symmetric (`oct`) keys. `PS256`, `PS384` and `PS512` are supported. **Breaking:** deployments signing with RSA-2048, ECDSA or EdDSA must rotate to RSA-4096.
- The default `JWT_ALGORITHM` is `HS512` (was `HS256`), and `JWT_SECRET` must be at least 64 characters (was 32). `scripts/generate_static_jwt.py` follows the same defaults.
- `JWT_AUDIENCE` is required when tokens are verified with a public key (`JWT_MODE=jwks`, or `static` with RSA/ECDSA); the server refuses to start without it. Without an audience check, any token the identity provider issued for another service, with a `read` scope, was accepted.
- Schema validation no longer allows memory exhaustion. The validator compiled and cached a full copy of the FHIR schema for every resource type (about 37 MB each), so any token with `write` scope could push the server past 5 GB by posting one resource of each type. A single validator, compiled once and shared by all types, now uses about 58 MB in total.
- Authorization is fail-closed when a JWT has no `scope` claim. Previously a valid token lacking `scope` was implicitly granted `read write`, giving full data access by default. Missing, empty, or unrecognized scopes now grant no read or write permission.
- Bundle entries are authorized individually by their interaction; previously Bundles did not check per-entry permissions.
- HTTP request logs no longer record URIs, query strings, headers or bodies, which could contain personal health information.
- Updated `rustls` to 0.23.46 and `zip` (a build-time dependency of the Swagger UI) to 9.x to address published advisories.

### Added

- Audit trail: every authenticated `/fhir` interaction, including each Bundle entry, records a privacy-minimised audit event, written in the same transaction as the change it describes. Tenants read their own trail through `GET /fhir/AuditEvent` with the `auditlog` scope.
- `Patient/{id}/$everything` and `Group/{id}/$everything` (GET and POST) with `start`, `end`, `_since`, `_type`, `_count` and signed, authorization-bound paging cursors. See `ARCHITECTURE.md`.
- A reference index (`fhir_resource_references`) with one row per search parameter, element and target, maintained transactionally on every write.
- Failed authentication is now visible: `nissefhir_auth_failures_total` by bounded reason and route, and a rate-limited structured log with correlation ID, reason, route and client IP (never the token or claimed identity). `TRUSTED_PROXY_HOPS` declares how many reverse proxies may be trusted in `X-Forwarded-For`; by default the header is ignored.
- Bulk Data `$export` at system, Patient and Group level (`_type`, `_since`, NDJSON). Stateless: the status URL carries a signed export description, the manifest is immediate, and files stream the version history as of `transactionTime`.
- Error-severity invariants of the common complex datatypes are enforced: the Quantity family (`qty-3`, `age-1`, `cnt-3`, `dis-1`, `drt-1`), `rng-2`, `rat-1`, `ratrng-1`/`-2`, `sdd-1`, `ref-2`, Timing `tim-1`–`tim-12`, `dos-1`, `dosdet-1`, `av-1`, `exp-1`, `rlt-1`/`-2`, `trd-1` and `drq-1`/`-2`, alongside the existing `att-1`, `cpt-2` and `per-1`. Violations report issue code `invariant` (previously `invalid` for the existing ones) and name the invariant key. None of the official ballot5 examples violates them.
- `_total=none` skips counting all matches and omits `Bundle.total`; `estimate` and `accurate` return the exact count.
- Helm chart: `config.trustedProxyHops` sets `TRUSTED_PROXY_HOPS` (render-validated, 0–16).
- `vread` (`GET [type]/[id]/_history/[vid]`), advertised in the CapabilityStatement.
- `meta.versionId` and `meta.lastUpdated` are stamped by the server on every write.
- `_lastUpdated` search on every resource type, and the `_format` (JSON only) and `_pretty` parameters.
- Token search with a system and no code (`code=http://loinc.org|`, `identifier=urn:example|`).
- Helm chart: `config.jwtAudience` and `config.jwtIssuer`; `jwtAudience` is required with `jwtMode=jwks`.
- `_include` and `_revinclude`, with `:iterate`, on every reference search parameter, bounded per page and authorized against the token's resource types.
- `_sort` on `_id`, `_lastUpdated` and a curated list of scalar search parameters, with opaque cursors bound to the sort and filters.
- `_id` search, `:contains` and `:exact` string modifiers, and broader identifier and token search.
- `If-Match` on `DELETE`, and atomic conditional create (`If-None-Exist`).
- Precision-aware FHIR date search and paginated instance history.
- Prometheus metrics on a separate, optional listener; `/readyz` database readiness probe; graceful shutdown with a bounded drain period; configurable PostgreSQL pool sizes and timeouts.
- `earthdistance` is optional: `near` search falls back to a pure-SQL implementation when the extension cannot be installed.
- Request media types are validated (`415`/`406` with an `OperationOutcome`).
- Optional `CURSOR_SECRET` for signing `$everything` cursors and `$export` URLs. When unset, a random key is generated once and stored in the database, so every replica shares it.
- Dependabot configuration for Cargo, GitHub Actions and the Docker base image.
- Helm chart: `values.schema.json` rejects unsupported enum values (`config.jwtMode`, `config.jwtSecret.delivery`) and out-of-range metrics ports before installation, and requires an absolute `mountPath` when `delivery=file`. Render-time guards now also reject `delivery=file` with a relative `mountPath` and `cnpg.enabled=false` without any database source (`externalDatabase`, or `DATABASE_URL`/`DATABASE_URL_FILE` via `extraEnv`). An explicit `config.jwtSecret.existingSecret.name` now takes precedence over `create=true` so the documented commands never silently use a generated Secret. CI runs `helm lint` and the chart render tests.
- Helm chart: optional `podDisruptionBudget` (minAvailable or maxUnavailable) to protect against voluntary disruptions taking down all replicas at once.

### Changed

- Dependencies updated: `jsonschema` 0.64, `jsonwebtoken` 12 (empty HMAC keys are now rejected when the key is built), `hmac` 0.13 / `sha2` 0.11, `json-patch` 5, `base64` 0.23, `http` 1.6, and a lockfile refresh. `metrics` stays at 0.24 until `metrics-process` supports 0.25. Dependabot now opens security updates only.
- FHIR `url` values may be relative references (`Binary/123`, as `Attachment.url` allows), and `uri`/`url` values may carry characters clients routinely leave unencoded, such as the `|` of a token search or non-ASCII text. Malformed references (an unclosed IPv6 host, a bad `%` escape) are still rejected.
- Reading a deleted resource answers `410 Gone` instead of `404`.
- `Last-Modified` is an HTTP-date (`Wed, 02 Dec 2026 12:31:48 GMT`) instead of an RFC 3339 timestamp.
- `scripts/generate_static_jwt.py` always sets `sub` (default `dev-user`); `--tenant` is optional and can be combined with it.
- Server errors (`500`) are logged with the database SQLSTATE or internal message, never with stored or submitted values.
- FHIR definitions are upgraded to `6.0.0-ballot5` (2nd Full Ballot, July 2026): the bundled JSON schema, the search parameter registry and the resource partitions. The CapabilityStatement advertises `6.0.0-ballot5` (it previously claimed `6.0.0-ballot3`).
- Contract, EnrollmentRequest, EnrollmentResponse, InsurancePlan, InsuranceProduct, Invoice and StructureMap are no longer supported: ballot5 drops them from the core resource list and the JSON schema (they are moving out of core, towards Additional Resources); DeviceAlert `occurrence` is a plain element instead of a choice type. The stale `Media` partition is dropped.
- `POST` ignores client-supplied ids and always assigns a server id.
- The E2E harness uses the immutable FHIR 6.0.0-ballot5 examples archive instead of the continuously changing `build.fhir.org` snapshot, whose checksum changes without notice.
- The reference-only `references/fhir-reference-repository` and `references/rusty-valkey-forward-auth` submodules are no longer checked out by recursive clones (`update = none`); fetch them with `git submodule update --init --checkout <path>`.
- The Rust toolchain is pinned in `rust-toolchain.toml`.
- `docker-compose.yml` is renamed `compose.yaml`.
- Licence changed to WTFPL+ (dual-licensed with CeCILL-B).

### Fixed

- String searches on scalar elements of complex types (`family`, `address-city`, `address-country`, `address-postalcode`, …) failed with a `500` as soon as the tenant held a resource that did not match.
- Concurrent `PATCH` requests without `If-Match` could silently lose updates: each read, patched and wrote back unconditionally, so all returned `200` but only some changes were kept.
- Reference search by bare id (`subject=123`) and the `patient` parameter returned nothing; references stored as absolute URLs to this server were not found by `[type]/[id]`.
- The `Location` returned by `PUT` (`[type]/[id]/_history/[vid]`) answered `404`, since `vread` was not implemented.
- The README quick start produced a token without `sub`, which the server rejects.
- Decimals keep their written precision. Numbers were parsed as 64-bit floats, so `1.50` was stored and returned as `1.5`, values with more than about 16 significant digits were rounded, and `1.0E+2` became `100.0`; FHIR treats decimal precision as significant.
- Decimals beyond FHIR's limits (more than 18 integer or 17 fraction digits) or with an exponent beyond ±1000 are rejected with a 400. JSON Schema ignores the `decimal` pattern on numbers, so such values were accepted, and ones PostgreSQL cannot store (`1e999999`) failed with a server error.
- Read-only JWTs can now submit batch and transaction Bundles containing `GET` entries. Each Bundle entry is authorized by its interaction instead of requiring write access for the Bundle envelope.
- AuditEvent `date` search now honours the strict/inclusive boundary of `gt`, `ge`, `lt`, and `le` prefixes. Previously `gt` was treated as `ge` and `le` as `lt`, so an event recorded exactly at the supplied timestamp was wrongly included for `gt` and excluded for `le`. Date parsing now shares the generic FHIR date-search implementation (precision-aware intervals, timezone offsets, fractional seconds); repeated lower/upper bounds are intersected rather than overwritten, and contradictory or unsupported ranges fail closed with a `400` response.
- Sort cursors now keep full timestamp precision, so paging by `_lastUpdated` no longer skips or repeats rows.
- The Helm chart's default `jwtMode` and the compose file's advertised base URL were wrong.

## [0.1.4] - 2026-03-10

### Changed

- Increase request body size limit for large FHIR resources.

## [0.1.3] - 2026-03-10

### Changed

- Rename project from fhir-autopilot to NisseFHIR across all files, Helm chart, Docker images, and documentation.
- Helm chart moved from `charts/fhir-autopilot/` to `charts/nissefhir/`.
- Docker image renamed to `ghcr.io/sintef/nissefhir`.
- Improved README.

## [0.1.2] - 2026-03-10

### Fixed

- Fix Rust formatting issue in `fhir.rs` that failed CI checks.

### Changed

- Release script now runs pre-flight checks (cargo fmt, clippy, tests, pre-commit) before bumping versions.

## [0.1.1] - 2026-03-10

### Added

- Release script (`scripts/release.sh`) for automated version bumping.
- Conditional create support with `If-None-Exist` header returning 412 on multiple matches.

### Fixed

- Reject unsupported resource types in URL paths with proper OperationOutcome.

## [0.1.0] - 2026-03-10

### Added

- Full FHIR R6 (6.0.0-ballot3) REST server written in Rust.
- JSON-only API with `application/fhir+json` support (no XML/RDF).
- PostgreSQL JSONB storage with partitioned tables by resource type.
- Complete CRUD: create, read, update, patch (JSON Patch), delete.
- Conditional create (`If-None-Exist` header).
- Resource history (`_history`) with version tracking.
- Search with cursor-based pagination (`_count`, `_after_id`).
- Search parameters for 40+ resource types (string, token, reference, date, quantity, number, uri, composite, special).
- JWT-based multi-tenant authentication (static HS256/RS256 or JWKS).
- SMART-on-FHIR compatible security with scope-based access control.
- FHIR JSON Schema validation with OperationOutcome error responses.
- CapabilityStatement at `/metadata` with software version info.
- Swagger UI documentation (optional, via `SERVE_DOCS`).
- Multi-stage Docker build with distroless runtime image.
- Helm chart for Kubernetes deployment with CloudNativePG support.
- Comprehensive test suite: 182 unit tests, 164 integration tests, 2410 E2E example resources.
- Security headers via tower-helmet middleware.
- CORS support with configurable allowed origins.
- Configurable database timeouts and search limits.

[0.1.4]: https://github.com/SINTEF/NisseFHIR/releases/tag/nissefhir-0.1.4
[0.1.3]: https://github.com/SINTEF/NisseFHIR/releases/tag/nissefhir-0.1.3
[0.1.2]: https://github.com/SINTEF/NisseFHIR/releases/tag/nissefhir-0.1.2
[0.1.1]: https://github.com/SINTEF/NisseFHIR/releases/tag/nissefhir-0.1.1
[0.1.0]: https://github.com/SINTEF/NisseFHIR/releases/tag/nissefhir-0.1.0

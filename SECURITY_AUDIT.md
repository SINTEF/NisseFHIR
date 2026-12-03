# FHIR Server Security Review Status

**Original audit date:** 2026-03-09 (AI-assisted, not a third-party audit)
**Last status review:** 2026-12-01
**Target:** `fhir_server` (NisseFHIR), Rust/Axum FHIR R6 server

This file tracks the original audit's findings against the current code. It
keeps what is still open, records what was fixed and when, and separates
server vulnerabilities from deployment responsibilities and accepted product
choices. No independent human audit has been performed.

---

## Still Open

No open finding from this review, which is not a substitute for an
independent audit. Deployment responsibilities are listed below; in
particular, set `TRUSTED_PROXY_HOPS` to match the reverse proxies in front
of the server so authentication-failure logs record real client addresses.

---

## Fixed Since The Original Audit

| Finding | Fix |
| --- | --- |
| Hardcoded default JWT secret | `JWT_SECRET` is required for HMAC and must be at least 64 characters; development-looking secrets log a warning. |
| CORS allowed any origin | Only origins listed in `CORS_ALLOWED_ORIGINS` are allowed; unset means no cross-origin access. |
| `ALLOW_UNAUTHENTICATED` kill-switch | Removed. |
| API docs exposed by default | Disabled unless `SERVE_DOCS=true`. |
| 50 MB request body limit | 10 MB (`MAX_BODY_SIZE` in `src/lib.rs`). |
| Missing FHIR content type | Responses use `application/fhir+json`; request media types are validated. |
| No optimistic concurrency | `If-Match` is enforced atomically for `PUT`, `PATCH` and `DELETE`. |
| No version history | Stored and served through `_history`. |
| **No audit trail** | Every authenticated `/fhir` interaction, including each Bundle entry, writes a privacy-minimised `audit_events` row. Mutations write it in the same transaction as the change and fail with `503` rather than commit unaudited. Tenants read their own trail through `GET /fhir/AuditEvent` with the `auditlog` scope. |
| Tokens without `scope` had full access | Authorization is fail-closed: a missing, empty or unknown `scope` grants nothing. |
| Bundles skipped per-entry authorization | Each batch/transaction entry is authorized by its own interaction. |
| PHI in HTTP logs | Request logs record only method, route template, correlation ID, status and latency, never URIs, query strings, headers or bodies. |
| **Schema validator memory exhaustion** (found 2026-12-01) | The validator compiled and cached a full copy of the FHIR schema per resource type (~37 MB each), so any `write` token could push the process past 5 GB by posting one resource of each type. One shared validator is now compiled once (~58 MB in total). |
| **Weak JWT signature algorithms** (2026-12-03) | NSA advisory PP-26-4956 treats RSA under 3072 bits and elliptic curves under P-384 as at risk. RSA keys under 4096 bits are refused (static) or ignored (JWKS); `ES256`, `ES384` and `EdDSA` are no longer supported, and JWKS endpoints can no longer supply symmetric keys. The default algorithm is `HS512`. |
| **Failed authentication attempts were invisible** (2026-12-01) | Every `401` increments `nissefhir_auth_failures_total` (bounded `reason` and route labels) and emits a rate-limited structured log with correlation ID, reason, route template and client IP; never the token, claims or raw path. `X-Forwarded-For` is ignored unless `TRUSTED_PROXY_HOPS` declares the trusted proxies. |
| Vulnerable dependencies (2026-11) | `rustls` 0.23.46 and `zip` 9.x (build-time, through `utoipa-swagger-ui` 10). Dependabot runs again: its recursive clone used to fail on a reference-only submodule. |

---

## Behaviour Notes, Not Vulnerabilities

- **Stored HTML or script in FHIR strings:** the server stores and returns
  JSON data. Escaping is the job of any client that renders it as HTML.
- **`PUT` creates missing resources** (`updateCreate`), both standalone and
  inside Bundles. Without `If-Match`, `PUT`, `PATCH` and `DELETE` are
  unconditional; clients that must not overwrite concurrent changes should
  send the ETag they read.

---

## Deployment Responsibilities

- **TLS:** the server listens on plain HTTP; terminate TLS at the ingress or
  reverse proxy, and do not expose the service over untrusted networks
  without it.
- **Rate limiting:** not implemented in the application; expected at the
  gateway or ingress.
- **Encryption at rest:** data is not encrypted at the application level.
  Use disk or database encryption you control.
- **`compose.e2e.yaml` credentials:** local test values only; never reuse them
  in shared deployments.

---

## Accepted Public Surface

- `GET /fhir/metadata` (and its legacy `/metadata` alias), `/healthz` and
  `/readyz` are unauthenticated, as is usual for FHIR servers and probes.
- Prometheus `/metrics` is served on a separate, optional listener and never
  on the public port.
- Swagger UI is only served when explicitly enabled.

# Architecture

Lightweight FHIR 6.0 server implementation in Rust.

## Overview

- JSON-only API
- PostgreSQL-backed storage (`JSONB`), partitioned by resource type, with version history
- Multi-tenant context from JWT (`tenant`/`sub` claim)
- Mandatory bearer-token authentication with configurable JWT verification
- FHIR JSON Schema validation backed by the bundled `fhir.schema.json` (6.0.0-ballot5)
- Secondary validation the schema cannot express: calendar-valid dates and integer ranges, URI forms, and the error-severity invariants of common complex datatypes (issue code `invariant`)
- Decimals are kept exactly as written (`1.50` stays `1.50`)
- FHIR `OperationOutcome` error responses
- Endpoints:
  - `GET /healthz` (liveness) and `GET /readyz` (database readiness)
  - `GET /fhir/metadata` (standard `[base]/metadata` endpoint) and `GET /metadata` (temporary legacy alias)
  - `POST /fhir` (batch and transaction Bundles)
  - `POST /fhir/{type}` (create, with optional `If-None-Exist`)
  - `GET /fhir/{type}` (search, with `_count`, `_sort` and cursor paging)
  - `GET`, `PUT`, `PATCH` (JSON Patch) and `DELETE /fhir/{type}/{id}` (with optional `If-Match`)
  - `GET /fhir/{type}/{id}/_history` and `GET /fhir/{type}/{id}/_history/{vid}` (vread)
  - `GET`/`POST /fhir/Patient/{id}/$everything` and `/fhir/Group/{id}/$everything`
  - `GET /fhir/AuditEvent` and `GET /fhir/AuditEvent/{id}` (server-generated audit trail, `auditlog` scope, read-only)
  - `GET /metrics` on the separate telemetry listener when metrics are enabled

## Environment

### Core

- `DATABASE_URL` (required)
- `DB_CONNECT_TIMEOUT_SECS` (default: `5`)
- `DB_ACQUIRE_TIMEOUT_SECS` (default: `5`)
- `DB_STATEMENT_TIMEOUT_MS` (default: `10000`)
- `BIND_ADDR` (default: `0.0.0.0:8080`)
- `FHIR_BASE_URL` (default: `http://localhost:8080/fhir`)
- `SEARCH_DEFAULT_COUNT` (default: `128`)
- `SEARCH_MAX_COUNT` (default: `2048`)
- `CORS_ALLOWED_ORIGINS` (optional comma-separated origin allowlist; unset means no cross-origin access)
- `SERVE_DOCS` (default: `false`; set to `true` to expose `/docs` with vendored Swagger UI assets)
- `TRUSTED_PROXY_HOPS` (default: `0`, at most `16`): number of reverse proxies in front of the server that append the client address to `X-Forwarded-For`. With `0` the header is ignored and the TCP peer address is used, because any client can set it. With `N`, the `N`-th entry from the right is the client (for example `1` behind the Helm chart's ingress). Only used for authentication-failure logs.
- `CURSOR_SECRET` (optional, at least 32 characters; also readable from `CURSOR_SECRET_FILE`): HMAC key for `$everything` paging cursors and `$export` status and file URLs. When unset, the server generates a random key once and stores it in the database (`server_state` table), so every replica accepts the others' cursors without configuration. It is never derived from `JWT_SECRET`.

### JWT Authentication

The server supports two JWT modes selected via `JWT_MODE`:

#### `JWT_MODE=static` (default)

Verify tokens against a single static key — either HMAC or an asymmetric PEM.

| Variable | Description |
| --- | --- |
| `JWT_ALGORITHM` | `HS512` (default), `HS384`, `HS256`, `RS256`, `RS384`, `RS512`, `PS256`, `PS384`, `PS512` |
| `JWT_SECRET` | Required for HMAC algorithms; minimum 64 characters (`openssl rand -hex 64`) |
| `JWT_PUBLIC_KEY_PEM` or `JWT_PUBLIC_KEY_PATH` | Required for RSA algorithms: an SPKI or PKCS#1 PEM public key of at least 4096 bits |
| `JWT_ISSUER` | Optional — validate the `iss` claim |
| `JWT_AUDIENCE` | Validate the `aud` claim. Optional for HMAC; required for RSA |

Key strength follows NSA advisory PP-26-4956 (December 2026), which treats RSA under 3072 bits and elliptic curves under P-384 as at risk, with a stricter floor:

- RSA keys must be at least 4096 bits, in static and JWKS mode alike. Shorter keys are refused at startup (static) or ignored (JWKS).
- Elliptic-curve and EdDSA signatures (`ES256`, `ES384`, `ES512`, `EdDSA`) are not supported. P-521 would qualify, but `jsonwebtoken` does not implement `ES512`.
- HMAC is symmetric and unaffected; `HS512` is the default.
- No post-quantum signature (ML-DSA, RFC 9964) is available in `jsonwebtoken` yet.

#### `JWT_MODE=jwks`

Fetch signing keys from an OpenID Connect / OAuth2 JWKS endpoint. Keys are loaded at startup (server fails fast if unreachable or if the set contains no usable key — fails closed) and refreshed in the background. Only RSA keys of at least 4096 bits (`RS*` or `PS*`; `RS256` when the key has no `alg`) are usable: elliptic-curve, EdDSA and symmetric (`oct`) keys, and shorter RSA keys, are ignored, and a token whose `kid` names one is rejected. With Keycloak, add an `rsa-generated` key provider with key size 4096 to the realm. A failed refresh or a set with no usable key (empty, malformed, or only unsupported or weak keys) never replaces the current working set, so a transient bad response cannot wipe out verification keys.

| Variable | Description |
| --- | --- |
| `JWT_JWKS_URI` | Required — URL to the provider's `/.well-known/jwks.json` |
| `JWT_JWKS_REFRESH_SECS` | Background refresh interval (default: `300`); must be at least `60` |
| `JWT_ISSUER` | Optional — validate the `iss` claim |
| `JWT_AUDIENCE` | Required — validate the `aud` claim |

The server decodes each token's `kid` header to find the matching key in the JWKS set. Tokens without a `kid` are rejected.

## Run

```bash

export JWT_SECRET="$(openssl rand -hex 64)"
JWT_MODE=static \
JWT_ALGORITHM=HS512 \
SERVE_DOCS=true \
DATABASE_URL=postgres://postgres:postgres@localhost/postgres \
cargo run
```

## Authentication And Docs

Most FHIR endpoints require an `Authorization: Bearer <token>` header. Only `GET /healthz`, `GET /fhir/metadata`, and its temporary legacy alias `GET /metadata` are intentionally public.

The CapabilityStatement uses
`https://sintef.github.io/NisseFHIR/CapabilityStatement/nissefhir` as its stable
canonical identifier. This identifier is deployment-independent; the
statement's `implementation.url` contains the configured `FHIR_BASE_URL`, and
the statement is retrieved from `[FHIR_BASE_URL]/metadata`.

Tenant handling is explicit:

- the server always requires a `sub` claim (the authenticated subject, recorded in the audit trail)
- an optional `tenant` claim selects the tenant; without it, `sub` is the tenant
- there is no default tenant on the server side

Issuer and audience validation:

- `JWT_AUDIENCE` requires a matching `aud` claim. It is mandatory when tokens
  are verified with a public key (`JWT_MODE=jwks`, or `static` with an RSA or
  ECDSA key), and the server refuses to start without it. Such keys belong to
  an identity provider that signs tokens for many services; without the
  audience check, a token issued for any of them, with a `read` scope, would
  open this server too. An HMAC secret is private to this server, so the
  check is optional there.
- `JWT_ISSUER` requires a matching `iss` claim. It is optional: with JWKS, the
  key set already pins tokens to one provider.

### Getting a token for local development

For local testing with static HMAC mode, start the server as shown above and then generate a compatible JWT:

```bash
python3 scripts/generate_static_jwt.py \
  --tenant my-tenant \
  --scope 'read write'
```

The script reads `JWT_SECRET` from the environment by default. Use `--secret` only if you intentionally want to override it.

The script prints a JWT. Use it in requests like this:

```bash
TOKEN="paste-token-here"

curl -s http://localhost:8080/fhir/Patient \
  -H "Authorization: Bearer $TOKEN"
```

### Using Swagger UI with a token

When `SERVE_DOCS=true`, the docs are available at `http://localhost:8080/docs/`.

- The OpenAPI document now advertises HTTP bearer auth for the protected `/fhir/...` routes.
- Swagger UI shows an `Authorize` button where you can paste the JWT token.
- The UI is configured to persist the authorization between page reloads in the same browser profile.

Paste only the raw JWT value into the Swagger UI auth dialog unless the dialog explicitly asks for the full header value.

### Production and non-local tokens

Swagger UI cannot mint a token for you. You must obtain a valid JWT from the configured auth source:

- `JWT_MODE=static`: issue a token signed by your configured HMAC secret or matching private key.
- `JWT_MODE=jwks`: obtain a token from the external OpenID Connect or OAuth2 provider behind the configured JWKS endpoint.

Whichever mode you use, the token must satisfy this server's authorization checks:

- include `sub`, and optionally `tenant`
- include `scope` with `read`, `write`, or both depending on the operation
- optionally include `resource_types` to restrict access to specific FHIR resource types

### Scope claim (authorization)

Authorization is fail-closed on the `scope` claim:

- Missing, empty, or whitespace-only `scope` grants no read or write permission.
- A scope containing only unrecognized values grants no read or write permission.
- Matching is case-insensitive and whitespace-delimited; recognized names are `read` and `write`.
- `read` authorizes read interactions (search, read, history); `write` authorizes write interactions (create, update, patch, delete).
- Bundle (batch/transaction) entries are authorized individually by their HTTP interaction. A read-only token can submit a Bundle containing only authorized `GET` entries; write entries require `write`. In a transaction, one forbidden entry rejects the whole transaction. In a batch, it produces an inline `403 Forbidden` entry while other entries continue.
- `resource_types` additionally restricts which FHIR resource types may be accessed; it never relaxes scope requirements.

## Reference Submodules

`references/` holds reading material for development: the HL7 FHIR source
repository, the `fhir-test-cases` fixtures and a reference Rust service. Only
`fhir-test-cases` is used by tooling (the full E2E run). The other two are
marked `update = none`, so recursive clones (including Dependabot's) skip
them; fetch them explicitly when needed:

```bash
git submodule update --init --depth 1 references/fhir-test-cases
git submodule update --init --checkout references/fhir-reference-repository
```

## End-To-End Checks

From the repository root, run the Python E2E harness against the native server, the Docker image, or both:

```bash
python3 scripts/e2e_examples.py --mode both
```

Useful variants:

```bash
python3 scripts/e2e_examples.py --mode native --native-db auto --dataset all-plus-smoke --workers 12
python3 scripts/e2e_examples.py --mode docker --dataset all-plus-smoke --workers 12
```

What it does:

- Ensures the HL7 `examples-json.zip` dataset is present, downloading and extracting it automatically when needed.
- In native mode, prefers a local PostgreSQL instance when available and falls back to disposable PostgreSQL via `docker compose -f compose.e2e.yaml`.
- Runs the server natively with `cargo run --release` or as the built container.
- Scans the whole `examples/` directory, infers each example type from its top-level `resourceType`, and uses parallel HTTP requests to keep the run time reasonable.
- Treats schema-valid examples as accepted resources, schema-invalid official examples as expected `OperationOutcome` rejections, and oversized payload transport failures as an explicit current limitation.
- Uses a small CRUD smoke flow on a known-good subset when `--dataset smoke` or `--dataset all-plus-smoke` is selected.

## Notes

- The CapabilityStatement advertises the create, read, vread, history-instance, update, patch, delete and search-type interactions, plus the `$everything` operations.
- `meta.versionId` and `meta.lastUpdated` are server-owned: every write stamps them from the stored version and timestamp, replacing any values the client sent (other `meta` elements such as `tag` and `profile` are kept). `Last-Modified` carries the same instant as an HTTP-date.
- Reading a deleted resource, or a version that is a deletion, answers `410 Gone`; an unknown resource or version answers `404`.
- Every search accepts `_lastUpdated` (date prefixes on `meta.lastUpdated`), `_format` (JSON media types only; anything else is `406`) and `_pretty` (ignored).
- Reference search accepts `[id]`, `[type]/[id]` and `[type]/[id]/_history/[vid]`, matched against the reference index, so absolute references to this server match too. Other absolute URLs are matched literally. Token search accepts `[code]`, `[system]|[code]` and `[system]|`.
- `PATCH` writes back only the version it patched. Without `If-Match`, a patch that loses a race with a concurrent write re-reads and re-applies itself (up to 8 times, then `409 Conflict`); with `If-Match`, a stale version is `412`.
- Collection search uses cursor pagination ordered by resource id by default. Clients request the first page with `_count` and follow the returned `next` link using `_after_id`. Clients can request a different order with `_sort`; see [Sorted search (`_sort`)](#sorted-search-_sort) below.
- `Bundle.total` costs a second query that counts every match. Clients that do not use it should send the standard `_total=none`: the count is skipped and `total` is omitted. `_total=estimate` and `_total=accurate`, like omitting the parameter, return the exact count. `_total` is kept in paging links.
- HTTP response compression is enabled through `tower-http` content negotiation. Clients can request compressed FHIR responses with standard `Accept-Encoding` values such as `gzip`, `br`, or `deflate`.
- Create and update requests validate both the FHIR envelope (`resourceType`, `id`) and the resource-specific JSON Schema definition.
- Invalid JSON, schema failures, auth failures, and missing resources return FHIR-shaped `OperationOutcome` bodies.
- TLS is expected to be terminated by a reverse proxy or ingress layer; the server itself only listens on HTTP.

## Conditional create (`If-None-Exist`) atomicity

`POST /fhir/{type}` with an `If-None-Exist` header implements the FHIR
conditional create interaction. The match-and-create decision is serialized
inside one PostgreSQL transaction per (tenant, resource type, canonical
condition) so that two concurrent identical conditional creates cannot both
observe zero matches and create duplicate logical resources.

### Locking mechanism

- The `If-None-Exist` query is parsed with the same search parameter parser
  used by `GET /fhir/{type}`. The decoded filters are canonicalized by sorting
  on the parameter code, so equivalent conditions with reordered parameters
  produce the same canonical key (see `conditional_create_lock_key`).
- The canonical key is hashed to an `i64` and acquired with
  `pg_advisory_xact_lock(bigint)` inside a PostgreSQL transaction. The lock
  is transaction-scoped: it is released automatically on commit or rollback.
- The transaction then runs the parametrized search (`LIMIT 2`) under the
  lock and either returns the existing match, returns `412 Precondition
  Failed` for multiple matches, or inserts the new resource via the same
  `create_in_tx` insert-only path used by unconditional POST.

### Collision behavior

- Identical `(tenant, type, condition)` triples always hash to the same
  lock key, so concurrent duplicates serialize: one request creates the
  resource and the other observes it and returns `200 OK` with the
  existing resource.
- Unrelated tenants, resource types, or conditions hash to different
  lock keys and are **not** serialized against each other.
- A hash collision between two unrelated keys only causes extra
  serialization — it cannot produce incorrect results, because the search
  and insert still run inside the transaction and rely on the database's own
  consistency guarantees. True semantic collisions are impossible because
  identical inputs hash identically.

## Version-aware writes (`If-Match`)

`PUT`, `PATCH`, and `DELETE` support the FHIR optimistic-concurrency
interaction via the `If-Match` header, carrying a concrete version ETag such
as `W/"3"`. A wildcard (`*`) is rejected.

- `PUT` with a matching version updates the resource and records the next
  history version; a stale version returns `412 Precondition Failed` and does
  not modify anything.
- `PATCH` behaves like `PUT`: the patch is applied and committed only when the
  version predicate matches, otherwise `412`.
- `DELETE` with a matching version removes the resource and records the next
  history version as a tombstone; a stale version returns `412` without
  deleting anything.

### Behavior without `If-Match`

When no `If-Match` header is supplied, the interaction is **unconditional**:

- `PUT` performs an upsert (creates the resource if it is missing, otherwise
  updates the current version).
- `PATCH` and `DELETE` operate on the current version regardless of how many
  times it has been rewritten since the client last read it. This means a
  stale client can overwrite or remove a resource updated by another writer.
  Clients that need to avoid clobbering concurrent writes should always send
  the `If-Match` ETag they observed on their most recent read.

### Atomicity

The version predicate and the write are executed inside a single PostgreSQL
transaction, so the check-and-write decision is atomic. For `DELETE`, the
predicate is expressed directly in the `DELETE` statement's `WHERE` clause
(`version_id = expected`), and a subsequent existence probe distinguishes a
version mismatch from a missing resource. The same semantics apply to
standalone endpoints and to Bundle `transaction`/`batch` entries, so both
paths behave consistently.

## Patient and Group `$everything`

`GET`/`POST /fhir/Patient/{id}/$everything` and
`GET`/`POST /fhir/Group/{id}/$everything` return a `searchset` Bundle with the
Patient (or each member Patient of the Group), every resource in their
Patient compartment (`search.mode = match`), and the supporting resources
those members reference (`search.mode = include`).

- **Compartment:** resources whose Patient-compartment `patient` reference
  points at the Patient. See `src/everything/COMPARTMENT_COVERAGE.md`.
- **Supporting resources:** referenced `Binary`, `Device`, `Location`,
  `Medication`, `Observation`, `Organization`, `Practitioner`,
  `PractitionerRole`, `RelatedPerson` and `Specimen`, one hop away, plus a
  second hop through `PractitionerRole` (its Practitioner and Organization).
  Version-specific references resolve to that historical version.
- **Parameters:** `start`, `end`, `_since`, `_type`, `_count` and the
  server-issued `_cursor`, in the URL or (for `POST`) a `Parameters` body,
  never both for one name. `start`/`end` filter on each type's documented care
  date and require `_type` narrowed to types that have one (Encounter,
  Observation, Procedure, Condition, MedicationRequest, DocumentReference,
  Immunization) or to supporting types.
- **Authorization:** `read` scope, plus the token's `resource_types`
  allow-list on the Patient/Group and on every returned type. Requesting a
  forbidden type in `_type` fails with `403` instead of returning a
  silently filtered Bundle.
- **Paging:** cursors are HMAC-signed, expire after 15 minutes and are bound to
  the operation, the Patient/Group, the token's tenant, subject and
  allow-list, and the filters. A cursor replayed in any other context is
  rejected with `400`.
- **Limits:** a Group may have at most 100 active members; a date-filtered
  request may discover at most 10,000 resources before filtering; a page may
  not exceed 16 MB. Requests beyond these limits fail with `422` and a
  diagnostic instead of returning partial data. Type-level
  `Patient/$everything` fails closed with `422`.

### Reference index

Compartment membership and supporting resources are read from
`fhir_resource_references`, a normalized index of every local reference of
each current resource, maintained in the same transaction as the write. It
holds one row per search parameter, element and target, so an element that
serves several parameters (Observation.subject is both `subject` and
`patient`) has one row for each; `where(...)` filters and
`where(resolve() is X)` target restrictions of the search parameter
expressions are applied when rows are extracted.

## Authentication failures

Requests rejected with `401` have no trustworthy tenant or subject, so they
are not written to the tenant-facing audit trail. Instead each one:

- increments `nissefhir_auth_failures_total`, labelled only by `reason`
  (`missing`, `malformed`, `expired`, `bad-signature`, `unknown-kid`,
  `invalid-claims`) and the route template, so label cardinality stays bounded
  whatever a client sends;
- emits a `warn` event `authentication failed` with the correlation ID,
  reason, route template and client IP (see `TRUSTED_PROXY_HOPS`). Events are
  rate-limited (10 per second, bursts of 50) and the next logged event reports
  how many were suppressed.

The token, its claims, any claimed identity and the raw path (which can hold
resource ids) are never recorded, and the client IP is never a metric label.
Public endpoints such as `/fhir/metadata` succeed without a token and are not
counted.

## Bulk Data `$export`

`GET /fhir/$export` (system), `GET /fhir/Patient/$export` (every Patient
compartment) and `GET /fhir/Group/{id}/$export` (the compartments of the
Group's members, same Group rules as `$everything`) follow the FHIR Bulk Data
flow, with `_type`, `_since` and `_outputFormat=application/fhir+ndjson`.

The export is stateless: there are no jobs, workers or stored files.

1. **Kick-off** validates the request and answers `202 Accepted` with a
   `Content-Location` status URL. The URL carries an HMAC-signed description
   of the export (tenant, token fingerprint, `transactionTime`, types,
   `_since`, patient set), signed with the cursor key (see
   `CURSOR_SECRET`).
2. **Status** (`GET $export-status/{token}`) answers `200` with the manifest
   at once, listing a file for each requested type that has resources.
   `DELETE` answers `202`: there is nothing to cancel.
3. **Files** (`GET $export-file/{token}/{type}`) stream
   `application/fhir+ndjson` from the version history: for each resource, the
   version current at `transactionTime`, skipping resources deleted at that
   time and, with `_since`, versions not changed after it. Rows are read in
   keyset-ordered batches, so no single statement runs long and any replica
   can serve any file.

`transactionTime` is read from the database clock, the clock that stamps
`last_updated`. Because files are read when downloaded rather than
materialized at kick-off, a write transaction that started before
`transactionTime` but commits after a file was downloaded is in neither that
file nor a later `_since=transactionTime` export; very long write
transactions should be avoided around exports that feed incremental syncs.

Status and file URLs expire after 24 hours and require a bearer token of the
same tenant, subject and resource-type allow-list as the kick-off;
otherwise they answer `404`. Without `_type`, the export covers the types the
token may read; naming a forbidden type fails with `403`. Compartment exports
cover Patient and the Patient-compartment types, with membership taken from
the current reference index. Server AuditEvents are not exported, and
`_typeFilter` and other parameters are rejected with `400`.

## Included resources (`_include`, `_revinclude`)

`GET /fhir/{type}` accepts `_include` and `_revinclude`, each as
`SourceType:searchParameter[:TargetType]` on any reference search parameter,
and their `:iterate` forms.

- `_include=Observation:subject` adds the resources the page's Observations
  reference through `subject`; `:Patient` restricts the target type.
  Without `:iterate`, the source type must be the searched type.
- `_revinclude=Observation:subject` adds the Observations whose `subject`
  references a resource of the page.
- `:iterate` specifications also apply to the resources added by inclusion,
  for example `_include=Observation:performer&_include:iterate=PractitionerRole:practitioner`.
- Included entries have `search.mode = include`, are never duplicated or
  repeated as matches, and do not count towards `Bundle.total`. Each page
  includes the resources for its own matches; paging links keep the include
  parameters. Version-specific references include that historical version;
  references to missing resources are skipped.
- **Authorization:** types reached without being named are limited to the
  token's `resource_types`; naming a forbidden type (an `_include` target or a
  `_revinclude` source) fails with `403`.
- **Limits:** at most 16 include parameters per search, at most 1000
  included resources per page, and `:iterate` follows at most three hops. When
  a limit cuts the result, the Bundle ends with an `OperationOutcome` entry
  (`search.mode = outcome`, severity `warning`). Wildcards (`*`) are rejected.

Inclusions are resolved from the reference index (see
[Reference index](#reference-index)), so they never parse resource bodies.

## Sorted search (`_sort`)

`GET /fhir/{type}` accepts an optional `_sort` result parameter: a
comma-separated list of sort keys, each optionally prefixed with `-` for
descending order, applied in the order given (e.g.
`_sort=status,-_lastUpdated`). Omitting `_sort` keeps today's default order —
ascending by `id` — unchanged.

### Sortable keys

Every resource accepts `_id` and `_lastUpdated`. A deliberately small,
resource-specific allow-list adds singular scalar search parameters where they
are useful for a catalogue, workflow, or clinical timeline. The current list
is the executable `sortable_search_param_codes_for` registry: Patient
(`birthdate`, `death-date`, `gender`, `active`), Organization (`active`,
`name`), Observation (`status`, `value-string`), Questionnaire (`date`,
`name`, `status`, `title`), QuestionnaireResponse (`authored`, `status`),
Task (`authored-on`, `modified`, `status`), Composition (`date`, `status`,
`title`), CommunicationRequest (`authored`, `status`), MedicationRequest
(`authoredon`, `status`), Condition (`recorded-date`), Immunization (`date`,
`status`), DocumentReference (`date`, `status`), and ServiceRequest
(`authored`, `status`).

Complex, repeated, reference, quantity, and questionnaire-answer parameters
are intentionally not sortable: they have no single obvious value to order
by. A key outside the allow-list — unknown, unindexed, or unsupported for the
resource type — returns a privacy-safe `400` rather than being silently
ignored or substituted. A repeated `_sort` parameter, or more sort keys than
the server allows in one request, is also rejected with `400`. The
CapabilityStatement advertises the accepted keys for each resource type as a
repeating `sortParameter` extension (there is no standard
CapabilityStatement field for this) on `rest.resource`, verified by a test
that cross-checks advertised and accepted keys.

### Ordering and pagination

Every sort order is total and deterministic: the `id` column is appended as a
final tiebreak whenever it is not already one of the requested keys, so
resources with equal sort values still have a stable relative order across
pages.

Sorting and paging are one design because the pagination cursor's meaning
depends on the sort order the page was generated under. `_after_id` always
carries an opaque, versioned cursor encoding the sort column values of the
last row on the page (not just its id), together with a fingerprint of the
effective sort and filters it was minted under. When `_sort` is absent, the
effective sort is `_id` ascending. Replaying a cursor against a different
sort or filter set is rejected with `400` — a cursor is never silently
reinterpreted.

`_sort` is preserved unchanged in the generated `self` and `next` Bundle
links, so following `next` repeatedly never requires the client to re-supply
it. A composite B-tree index on `(tenant_id, last_updated, id)` supports
`_sort=_lastUpdated` keyset pagination the same way the existing
`(tenant_id, id)` index already supports the default and `_sort=_id` orders,
so a sorted page is always served by an index scan.

### Out of scope

`_sort` is only implemented for `GET /fhir/{type}`. AuditEvent search
(`GET /fhir/AuditEvent`) and instance history
(`GET /fhir/{type}/{id}/_history`) do not accept it — both already fail
closed on any parameter they do not recognize, so passing `_sort` to either
returns a clear `400` rather than being accepted and silently ignored.

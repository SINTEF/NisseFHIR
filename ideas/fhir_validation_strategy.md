# Idea - FHIR JSON Validation Strategy

Done: decimals keep their written precision and follow FHIR's digit limits (18 integer and 17 fraction digits, exponent capped at ±1000 so PostgreSQL can store them), and the error-severity invariants of the common complex datatypes are enforced (see `collect_invariant_issues` in `src/validation.rs`).

- Remaining datatype invariants need a FHIRPath engine or HTML parsing (`ref-1` contained references, `txt-1` narrative XHTML) or apply to `ElementDefinition` internals; add them only if a real use case needs them.
- Resource-level invariants (for example `obs-6`, `obs-7` on Observation) are not enforced yet.
- String length limits (1 MB) are not enforced beyond the request size limit.
- Translate common schema error paths into more human-readable FHIR element diagnostics.

# Idea - FHIR JSON Validation Strategy

Done: decimals keep their written precision, and the error-severity invariants of the common complex datatypes are enforced (see `collect_invariant_issues` in `src/validation.rs`).

- Remaining datatype invariants need a FHIRPath engine or HTML parsing (`ref-1` contained references, `txt-1` narrative XHTML) or apply to `ElementDefinition` internals; add them only if a real use case needs them.
- Resource-level invariants (for example `obs-6`, `obs-7` on Observation) are not enforced yet.
- `decimal` range and digit limits, and string length limits, are not enforced beyond the JSON Schema.
- Translate common schema error paths into more human-readable FHIR element diagnostics.

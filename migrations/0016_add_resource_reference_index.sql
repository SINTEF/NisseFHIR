-- Normalized local-reference index used by heterogeneous FHIR operations.
-- Rows describe references in the current version only and are replaced in
-- the same transaction as their source resource.
CREATE TABLE fhir_resource_references (
    tenant_id           TEXT   NOT NULL,
    source_type         TEXT   NOT NULL,
    source_id           TEXT   NOT NULL,
    source_version_id   BIGINT NOT NULL,
    search_param_code   TEXT,
    json_path           TEXT   NOT NULL,
    target_type         TEXT   NOT NULL,
    target_id           TEXT   NOT NULL,
    target_version_id   BIGINT
);

-- One row per (search parameter, element, target): an element can serve
-- several search parameters (Observation.subject is both `subject` and
-- `patient`), and `_include` / `_revinclude` look rows up by parameter.
-- NULL target_version_id means "current version"; NULL search_param_code
-- marks a reference found only by the schema walker. PostgreSQL 15's
-- NULLS NOT DISTINCT keeps duplicates out without sentinel values.
CREATE UNIQUE INDEX fhir_resource_references_identity
    ON fhir_resource_references
    (tenant_id, source_type, source_id, json_path,
     target_type, target_id, target_version_id, search_param_code) NULLS NOT DISTINCT;

CREATE INDEX fhir_resource_references_target
    ON fhir_resource_references
    (tenant_id, target_type, target_id, source_type, source_id);

CREATE INDEX fhir_resource_references_source
    ON fhir_resource_references
    (tenant_id, source_type, source_id, target_type, target_id);

-- `_include` selects the rows of one parameter for a page of sources.
CREATE INDEX fhir_resource_references_source_param
    ON fhir_resource_references
    (tenant_id, source_type, search_param_code, source_id);

-- `_revinclude` selects the rows of one parameter pointing at a page of
-- targets.
CREATE INDEX fhir_resource_references_target_param
    ON fhir_resource_references
    (tenant_id, target_type, source_type, search_param_code, target_id);

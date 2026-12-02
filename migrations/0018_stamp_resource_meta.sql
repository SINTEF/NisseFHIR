-- `meta.versionId` and `meta.lastUpdated` are server-owned. Every write
-- stamps them into the stored resource from the same values as the
-- `version_id` and `last_updated` columns, replacing whatever a client sent,
-- so a resource body always describes its own version.
CREATE FUNCTION fhir_with_meta(resource JSONB, version_id BIGINT, last_updated TIMESTAMPTZ)
RETURNS JSONB
LANGUAGE sql
STABLE
PARALLEL SAFE
AS $$
    SELECT jsonb_set(
        resource,
        '{meta}',
        CASE WHEN jsonb_typeof(resource->'meta') = 'object'
             THEN resource->'meta'
             ELSE '{}'::jsonb END
        || jsonb_build_object(
            'versionId', version_id::text,
            'lastUpdated',
            to_char(last_updated AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')
        )
    )
$$;

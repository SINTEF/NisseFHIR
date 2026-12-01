//! `_include` and `_revinclude` (with `:iterate`) for type searches.
//!
//! Included resources are resolved from the `fhir_resource_references`
//! index, which holds one row per reference search parameter, element and
//! target. Resolution runs in rounds: the first round applies every
//! specification to the page's matches, later rounds apply the `:iterate`
//! specifications to the resources the previous round added. Both the number
//! of rounds and of included resources are bounded; when a bound is hit the
//! Bundle carries an `outcome` entry saying so instead of silently looking
//! complete.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    auth::AccessContext,
    error::AppError,
    search_params::{SearchParamType, is_valid_resource_type, search_params_for},
    store::{PgStore, ReferencedResource},
};

/// Maximum `_include` / `_revinclude` occurrences in one search.
pub const MAX_INCLUDE_SPECS: usize = 16;
/// Maximum included resources per page, across all specifications.
pub const MAX_INCLUDED_RESOURCES: usize = 1_000;
/// Maximum resolution rounds: the matches plus three `:iterate` hops.
pub const MAX_INCLUDE_ROUNDS: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncludeSpec {
    /// `_revinclude` rather than `_include`.
    pub reverse: bool,
    /// `:iterate`: also applies to resources added by inclusion.
    pub iterate: bool,
    /// The resource type holding the reference.
    pub source_type: String,
    /// The reference search parameter of `source_type`.
    pub param_code: &'static str,
    /// Optional restriction of the referenced resource type.
    pub target_type: Option<String>,
}

/// Parse one `_include[:iterate]` / `_revinclude[:iterate]` occurrence.
/// Returns `Ok(None)` when `name` is not an include parameter.
pub fn parse_include(
    name: &str,
    value: &str,
    searched_type: &str,
) -> Result<Option<IncludeSpec>, AppError> {
    let (reverse, iterate) = match name {
        "_include" => (false, false),
        "_include:iterate" => (false, true),
        "_revinclude" => (true, false),
        "_revinclude:iterate" => (true, true),
        _ => return Ok(None),
    };
    let invalid =
        |reason: &str| AppError::BadRequest(format!("invalid {name} '{value}': {reason}"));
    let parts: Vec<&str> = value.split(':').collect();
    let (source_type, param_code, target_type) = match parts.as_slice() {
        [source, param] => (*source, *param, None),
        [source, param, target] => (*source, *param, Some(*target)),
        _ => return Err(invalid("expected SourceType:searchParameter[:TargetType]")),
    };
    if param_code == "*" {
        return Err(invalid("wildcard inclusion is not supported"));
    }
    if !is_valid_resource_type(source_type) {
        return Err(invalid("unknown source resource type"));
    }
    if target_type.is_some_and(|target| !is_valid_resource_type(target)) {
        return Err(invalid("unknown target resource type"));
    }
    let param = search_params_for(source_type)
        .iter()
        .find(|param| param.code == param_code && param.param_type == SearchParamType::Reference)
        .ok_or_else(|| invalid("not a reference search parameter of the source type"))?;
    if !iterate && !reverse && source_type != searched_type {
        return Err(invalid(
            "the source type must be the searched type; use _include:iterate to follow included resources",
        ));
    }
    if !iterate && reverse && target_type.is_some_and(|target| target != searched_type) {
        return Err(invalid("the target type must be the searched type"));
    }
    Ok(Some(IncludeSpec {
        reverse,
        iterate,
        source_type: source_type.to_owned(),
        param_code: param.code,
        target_type: target_type.map(str::to_owned),
    }))
}

/// Reject specifications that name a type the token may not read, instead of
/// returning a Bundle that silently looks complete. Types reached without
/// being named (an `_include` without a target type) are filtered by
/// [`resolve`].
pub fn authorize(access: &AccessContext, specs: &[IncludeSpec]) -> Result<(), AppError> {
    for spec in specs {
        let named = if spec.reverse {
            Some(spec.source_type.as_str())
        } else {
            spec.target_type.as_deref()
        };
        if named.is_some_and(|resource_type| !access.can_access_resource_type(resource_type)) {
            return Err(AppError::Forbidden);
        }
    }
    Ok(())
}

/// Resources added to a page by inclusion.
#[derive(Debug, Default)]
pub struct Included {
    pub resources: Vec<ReferencedResource>,
    /// [`MAX_INCLUDED_RESOURCES`] was reached; more resources qualified.
    pub truncated: bool,
    /// [`MAX_INCLUDE_ROUNDS`] was reached with `:iterate` work left.
    pub rounds_exhausted: bool,
}

type Key = (String, String, Option<i64>);

/// Resolve the included resources for a page of `matches` of `searched_type`.
pub async fn resolve(
    store: &PgStore,
    access: &AccessContext,
    searched_type: &str,
    match_ids: &[String],
    specs: &[IncludeSpec],
) -> Result<Included, AppError> {
    let mut included = Included::default();
    if specs.is_empty() || match_ids.is_empty() {
        return Ok(included);
    }
    // Everything already in the Bundle, so nothing is returned twice.
    let mut seen: BTreeSet<Key> = match_ids
        .iter()
        .map(|id| (searched_type.to_owned(), id.clone(), None))
        .collect();
    // Current resources whose references the next round follows, by type.
    let mut frontier: BTreeMap<String, Vec<String>> =
        BTreeMap::from([(searched_type.to_owned(), match_ids.to_vec())]);

    for round in 0..MAX_INCLUDE_ROUNDS {
        let round_specs: Vec<&IncludeSpec> = specs
            .iter()
            .filter(|spec| round == 0 || spec.iterate)
            .collect();
        if round_specs.is_empty() || frontier.is_empty() {
            break;
        }
        let mut found: Vec<Key> = Vec::new();
        for spec in round_specs {
            let remaining =
                MAX_INCLUDED_RESOURCES.saturating_sub(included.resources.len() + found.len());
            if spec.reverse {
                for (target_type, ids) in &frontier {
                    if spec
                        .target_type
                        .as_ref()
                        .is_some_and(|target| target != target_type)
                    {
                        continue;
                    }
                    let sources = store
                        .revinclude_sources(
                            &access.tenant_id,
                            &spec.source_type,
                            spec.param_code,
                            target_type,
                            ids,
                            remaining as i64 + 1,
                        )
                        .await?;
                    found.extend(
                        sources
                            .into_iter()
                            .map(|id| (spec.source_type.clone(), id, None)),
                    );
                }
            } else if let Some(ids) = frontier.get(&spec.source_type) {
                let targets = store
                    .include_targets(
                        &access.tenant_id,
                        &spec.source_type,
                        spec.param_code,
                        spec.target_type.as_deref(),
                        ids,
                        remaining as i64 + 1,
                    )
                    .await?;
                found.extend(
                    targets
                        .into_iter()
                        .filter(|(target_type, _, _)| access.can_access_resource_type(target_type)),
                );
            }
            found.retain(|key| !seen.contains(key));
            found.sort();
            found.dedup();
            if included.resources.len() + found.len() > MAX_INCLUDED_RESOURCES {
                found.truncate(MAX_INCLUDED_RESOURCES - included.resources.len());
                included.truncated = true;
                break;
            }
        }
        seen.extend(found.iter().cloned());
        // Dangling references (the target does not exist) are dropped here.
        let resources = store.read_referenced(&access.tenant_id, &found).await?;
        frontier = BTreeMap::new();
        for resource in &resources {
            if !resource.is_historical {
                frontier
                    .entry(resource.resource_type.clone())
                    .or_default()
                    .push(resource.id.clone());
            }
        }
        included.resources.extend(resources);
        if included.truncated {
            break;
        }
        // Stopping with resources that an `:iterate` specification would
        // still follow: report that the result may be incomplete.
        if round + 1 == MAX_INCLUDE_ROUNDS
            && specs.iter().any(|spec| {
                spec.iterate && (spec.reverse || frontier.contains_key(&spec.source_type))
            })
        {
            included.rounds_exhausted = true;
        }
    }
    Ok(included)
}

#[cfg(test)]
mod tests {
    use super::parse_include;

    #[test]
    fn parses_forward_reverse_and_iterate_specifications() {
        let spec = parse_include("_include", "Observation:subject", "Observation")
            .unwrap()
            .unwrap();
        assert!(!spec.reverse && !spec.iterate && spec.target_type.is_none());
        assert_eq!(spec.param_code, "subject");

        let spec = parse_include("_include", "Observation:subject:Patient", "Observation")
            .unwrap()
            .unwrap();
        assert_eq!(spec.target_type.as_deref(), Some("Patient"));

        let spec = parse_include("_revinclude", "Observation:subject", "Patient")
            .unwrap()
            .unwrap();
        assert!(spec.reverse);

        let spec = parse_include(
            "_include:iterate",
            "PractitionerRole:practitioner",
            "Observation",
        )
        .unwrap()
        .unwrap();
        assert!(spec.iterate);

        assert!(
            parse_include("_count", "10", "Observation")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rejects_invalid_specifications() {
        for (name, value) in [
            ("_include", "Observation"),
            ("_include", "Observation:status"),
            ("_include", "Observation:nope"),
            ("_include", "Nope:subject"),
            ("_include", "Observation:subject:Nope"),
            ("_include", "Observation:*"),
            ("_include", "Encounter:subject"),
            ("_revinclude", "Observation:subject:Group"),
            ("_include", "a:b:c:d"),
        ] {
            assert!(
                parse_include(name, value, "Observation").is_err(),
                "{name}={value} should be rejected"
            );
        }
    }
}

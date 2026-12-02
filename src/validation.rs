use std::sync::OnceLock;

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveTime, TimeZone, Utc};
use fluent_uri::UriRef;
use jsonschema::{Draft, Validator};
use serde_json::Value;

use crate::error::{AppError, OperationIssue};

const FHIR_SCHEMA_JSON: &str = include_str!("../fhir.schema.json");

#[derive(Clone, Copy)]
enum PrimitiveConstraint {
    Date,
    DateTime,
    Instant,
    Decimal,
    Integer,
    Integer64,
    PositiveInt,
    Uri,
    Url,
    Canonical,
    UnsignedInt,
}

/// Regex patterns of the primitive datatypes, read from the bundled schema.
/// The schema often inlines a primitive (an extension `valueDateTime`, say)
/// as a bare `{type, pattern}` instead of a `$ref`, so the pattern is the
/// only way to recognise it. Reading them from the schema keeps the checks
/// in step with the FHIR release instead of a hand-copied ballot.
struct PrimitivePatterns {
    date: String,
    date_time: String,
    instant: String,
    integer: String,
    positive_int: String,
    unsigned_int: String,
}

impl PrimitivePatterns {
    fn from_schema(root_schema: &Value) -> Result<Self, AppError> {
        let pattern = |name: &str| {
            root_schema
                .pointer(&format!("/definitions/{name}/pattern"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    AppError::Internal(format!("bundled FHIR schema has no pattern for '{name}'"))
                })
        };
        Ok(Self {
            date: pattern("date")?,
            date_time: pattern("dateTime")?,
            instant: pattern("instant")?,
            integer: pattern("integer")?,
            positive_int: pattern("positiveInt")?,
            unsigned_int: pattern("unsignedInt")?,
        })
    }
}

pub struct FhirSchemaValidator {
    root_schema: Value,
    patterns: PrimitivePatterns,
    /// One validator compiled from the whole bundled schema and shared by
    /// every resource type. Every FHIR resource can reach every other one
    /// through `contained`, so compiling a validator per resource type
    /// duplicates the entire schema graph each time (~37 MB per type, several
    /// GB once a client has posted every type). Compiled lazily on first use.
    validator: OnceLock<Result<Validator, String>>,
}

impl FhirSchemaValidator {
    pub fn new() -> Result<Self, AppError> {
        let root_schema = serde_json::from_str(FHIR_SCHEMA_JSON).map_err(|error| {
            AppError::Internal(format!("failed to parse bundled FHIR schema: {error}"))
        })?;

        let patterns = PrimitivePatterns::from_schema(&root_schema)?;
        Ok(Self {
            root_schema,
            patterns,
            validator: OnceLock::new(),
        })
    }

    pub fn validate_resource(&self, resource_type: &str, resource: &Value) -> Result<(), AppError> {
        let Some(schema) = self.resolve_ref(&format!("#/definitions/{resource_type}")) else {
            return Err(AppError::BadRequest(format!(
                "unsupported FHIR resource type '{resource_type}'"
            )));
        };

        // The shared validator dispatches on the body's `resourceType`, so the
        // body must name the type it is being validated as. Without this a
        // body with a missing or different `resourceType` would match no (or
        // the wrong) dispatch branch.
        if resource.get("resourceType").and_then(Value::as_str) != Some(resource_type) {
            return Err(AppError::Validation(vec![OperationIssue::error(
                "invalid",
                format!("resourceType must be '{resource_type}'"),
            )]));
        }

        let validator = self.validator()?;
        let mut issues: Vec<_> = validator
            .iter_errors(resource)
            .map(|error| {
                let path = error.instance_path().to_string();
                let diagnostics = if path.is_empty() {
                    error.to_string()
                } else {
                    format!("{error} at instance path '{path}'")
                };

                OperationIssue::error("invalid", diagnostics)
            })
            .collect();

        self.collect_datatype_issues(schema, resource, "", None, &mut issues);

        if issues.is_empty() {
            Ok(())
        } else {
            Err(AppError::Validation(issues))
        }
    }

    fn validator(&self) -> Result<&Validator, AppError> {
        self.validator
            .get_or_init(|| self.compile_validator())
            .as_ref()
            .map_err(|error| AppError::Internal(error.clone()))
    }

    /// Build one validator whose root dispatches on `resourceType`: an
    /// `allOf` of `if resourceType == T then $ref T` branches. Each `if` is a
    /// cheap constant comparison and only the matching branch validates, while
    /// all branches share the single compiled definitions graph.
    fn compile_validator(&self) -> Result<Validator, String> {
        let definitions = self
            .root_schema
            .get("definitions")
            .cloned()
            .ok_or("bundled FHIR schema has no definitions")?;
        let resource_types = self
            .root_schema
            .pointer("/discriminator/mapping")
            .and_then(Value::as_object)
            .ok_or("bundled FHIR schema has no resourceType discriminator mapping")?;

        let branches: Vec<Value> = resource_types
            .iter()
            .map(|(resource_type, reference)| {
                serde_json::json!({
                    "if": {
                        "properties": {"resourceType": {"const": resource_type}},
                        "required": ["resourceType"]
                    },
                    "then": {"$ref": reference}
                })
            })
            .collect();
        let schema = serde_json::json!({
            "definitions": definitions,
            "allOf": branches,
        });

        // `if`/`then` needs Draft 7; the bundled schema declares Draft 6, whose
        // other keywords Draft 7 interprets identically.
        jsonschema::options()
            .with_draft(Draft::Draft7)
            .build(&schema)
            .map_err(|error| format!("failed to compile FHIR schema validator: {error}"))
    }

    fn resolve_ref<'a>(&'a self, ref_path: &str) -> Option<&'a Value> {
        ref_path
            .strip_prefix('#')
            .and_then(|pointer| self.root_schema.pointer(pointer))
    }

    fn collect_datatype_issues(
        &self,
        schema: &Value,
        instance: &Value,
        path: &str,
        property_name: Option<&str>,
        issues: &mut Vec<OperationIssue>,
    ) {
        let schema_ref = schema.get("$ref").and_then(Value::as_str);
        let resolved = schema
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|ref_path| self.resolve_ref(ref_path))
            .unwrap_or(schema);

        if let Some(issue) =
            primitive_constraint(&self.patterns, schema_ref, resolved, property_name)
                .and_then(|constraint| validate_primitive_constraint(constraint, instance, path))
        {
            issues.push(issue);
        }

        collect_invariant_issues(schema_ref, instance, path, issues);

        if let Some(all_of) = resolved.get("allOf").and_then(Value::as_array) {
            for child_schema in all_of {
                self.collect_datatype_issues(child_schema, instance, path, property_name, issues);
            }
        }

        if let Some(properties) = resolved.get("properties").and_then(Value::as_object)
            && let Some(object) = instance.as_object()
        {
            for (key, child_value) in object {
                if let Some(child_schema) = properties.get(key) {
                    let child_path = join_instance_path(path, key);
                    self.collect_datatype_issues(
                        child_schema,
                        child_value,
                        &child_path,
                        Some(key.as_str()),
                        issues,
                    );
                }
            }
        }

        if let Some(items_schema) = resolved.get("items")
            && let Some(items) = instance.as_array()
        {
            for (index, item) in items.iter().enumerate() {
                let child_path = join_instance_path(path, &index.to_string());
                self.collect_datatype_issues(items_schema, item, &child_path, None, issues);
            }
        }
    }
}

fn primitive_constraint(
    patterns: &PrimitivePatterns,
    schema_ref: Option<&str>,
    schema: &Value,
    property_name: Option<&str>,
) -> Option<PrimitiveConstraint> {
    if let Some(ref_path) = schema_ref {
        return match ref_path {
            "#/definitions/date" => Some(PrimitiveConstraint::Date),
            "#/definitions/dateTime" => Some(PrimitiveConstraint::DateTime),
            "#/definitions/instant" => Some(PrimitiveConstraint::Instant),
            "#/definitions/decimal" => Some(PrimitiveConstraint::Decimal),
            "#/definitions/integer" => Some(PrimitiveConstraint::Integer),
            "#/definitions/integer64" => Some(PrimitiveConstraint::Integer64),
            "#/definitions/positiveInt" => Some(PrimitiveConstraint::PositiveInt),
            "#/definitions/uri" => Some(PrimitiveConstraint::Uri),
            "#/definitions/url" => Some(PrimitiveConstraint::Url),
            "#/definitions/canonical" => Some(PrimitiveConstraint::Canonical),
            "#/definitions/unsignedInt" => Some(PrimitiveConstraint::UnsignedInt),
            _ => None,
        };
    }

    match (
        schema.get("type").and_then(Value::as_str),
        schema.get("pattern").and_then(Value::as_str),
        property_name,
    ) {
        (Some("string"), Some(pattern), _) if pattern == patterns.date => {
            Some(PrimitiveConstraint::Date)
        }
        (Some("string"), Some(pattern), _) if pattern == patterns.date_time => {
            Some(PrimitiveConstraint::DateTime)
        }
        (Some("string"), Some(pattern), _) if pattern == patterns.instant => {
            Some(PrimitiveConstraint::Instant)
        }
        (Some("number"), Some(pattern), _) if pattern == patterns.integer => {
            Some(PrimitiveConstraint::Integer)
        }
        // integer64 is a string carrying the integer pattern.
        (Some("string"), Some(pattern), _) if pattern == patterns.integer => {
            Some(PrimitiveConstraint::Integer64)
        }
        (Some("number"), Some(pattern), _) if pattern == patterns.positive_int => {
            Some(PrimitiveConstraint::PositiveInt)
        }
        (Some("number"), Some(pattern), _) if pattern == patterns.unsigned_int => {
            Some(PrimitiveConstraint::UnsignedInt)
        }
        (Some("string"), Some("^\\S*$"), Some("valueCanonical")) => {
            Some(PrimitiveConstraint::Canonical)
        }
        _ => None,
    }
}

fn validate_primitive_constraint(
    constraint: PrimitiveConstraint,
    instance: &Value,
    path: &str,
) -> Option<OperationIssue> {
    match constraint {
        PrimitiveConstraint::Date => validate_date_value(instance, path),
        PrimitiveConstraint::DateTime => validate_datetime_value(instance, path),
        PrimitiveConstraint::Instant => validate_instant_value(instance, path),
        PrimitiveConstraint::Decimal => validate_decimal_value(instance, path),
        PrimitiveConstraint::Integer => validate_integer_value(instance, path),
        PrimitiveConstraint::Integer64 => validate_integer64_value(instance, path),
        PrimitiveConstraint::PositiveInt => validate_positive_int_value(instance, path),
        PrimitiveConstraint::Uri => validate_uri_value(instance, path),
        PrimitiveConstraint::Url => validate_url_value(instance, path),
        PrimitiveConstraint::Canonical => validate_canonical_value(instance, path),
        PrimitiveConstraint::UnsignedInt => validate_unsigned_int_value(instance, path),
    }
}

fn validate_date_value(instance: &Value, path: &str) -> Option<OperationIssue> {
    let value = instance.as_str()?;
    if is_valid_fhir_date(value) {
        None
    } else {
        Some(OperationIssue::error(
            "invalid",
            format!(
                "FHIR date at instance path '{}' must be a valid calendar date",
                display_path(path)
            ),
        ))
    }
}

fn validate_datetime_value(instance: &Value, path: &str) -> Option<OperationIssue> {
    let value = instance.as_str()?;
    if is_valid_fhir_datetime(value) {
        None
    } else {
        Some(OperationIssue::error(
            "invalid",
            format!(
                "FHIR dateTime at instance path '{}' must contain a valid calendar date",
                display_path(path)
            ),
        ))
    }
}

fn validate_instant_value(instance: &Value, path: &str) -> Option<OperationIssue> {
    let value = instance.as_str()?;
    if is_valid_fhir_instant(value) {
        None
    } else {
        Some(OperationIssue::error(
            "invalid",
            format!(
                "FHIR instant at instance path '{}' must contain a valid calendar date",
                display_path(path)
            ),
        ))
    }
}

/// Largest decimal exponent accepted. FHIR's own pattern allows nine exponent
/// digits, but PostgreSQL cannot store such values (`1e999999` overflows its
/// numeric type) and no clinical value comes near this bound.
const MAX_DECIMAL_EXPONENT: i64 = 1_000;

/// The bundled schema declares `decimal` as a JSON number with a pattern, and
/// JSON Schema applies patterns to strings only, so the digit limits are
/// checked here against the number as written.
fn validate_decimal_value(instance: &Value, path: &str) -> Option<OperationIssue> {
    let text = instance.as_number()?.to_string();
    if is_valid_fhir_decimal(&text) {
        None
    } else {
        Some(OperationIssue::error(
            "invalid",
            format!(
                "FHIR decimal at instance path '{}' must have at most 18 integer digits, 17 fraction digits and an exponent between -{MAX_DECIMAL_EXPONENT} and {MAX_DECIMAL_EXPONENT}",
                display_path(path)
            ),
        ))
    }
}

fn is_valid_fhir_decimal(text: &str) -> bool {
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (text, None),
    };
    let mantissa = mantissa.strip_prefix('-').unwrap_or(mantissa);
    let (integer, fraction) = match mantissa.split_once('.') {
        Some((integer, fraction)) => (integer, Some(fraction)),
        None => (mantissa, None),
    };
    let digits = |part: &str, max: usize| {
        (1..=max).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    let integer_ok = digits(integer, 18) && (integer == "0" || !integer.starts_with('0'));
    let fraction_ok = fraction.is_none_or(|fraction| digits(fraction, 17));
    let exponent_ok = exponent.is_none_or(|exponent| {
        let unsigned = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        digits(unsigned, 9)
            && exponent
                .parse::<i64>()
                .is_ok_and(|value| value.abs() <= MAX_DECIMAL_EXPONENT)
    });
    integer_ok && fraction_ok && exponent_ok
}

fn validate_integer_value(instance: &Value, path: &str) -> Option<OperationIssue> {
    let number = instance.as_number()?;
    let valid = number
        .as_i64()
        .map(|value| i32::try_from(value).is_ok())
        .or_else(|| number.as_u64().map(|value| i32::try_from(value).is_ok()))
        .unwrap_or(false);

    if valid {
        None
    } else {
        Some(OperationIssue::error(
            "invalid",
            format!(
                "FHIR integer at instance path '{}' must be a whole number in the 32-bit signed range",
                display_path(path)
            ),
        ))
    }
}

fn validate_integer64_value(instance: &Value, path: &str) -> Option<OperationIssue> {
    let value = instance.as_str()?;
    if value.parse::<i64>().is_ok() {
        None
    } else {
        Some(OperationIssue::error(
            "invalid",
            format!(
                "FHIR integer64 at instance path '{}' must be a whole number in the 64-bit signed range",
                display_path(path)
            ),
        ))
    }
}

fn validate_positive_int_value(instance: &Value, path: &str) -> Option<OperationIssue> {
    let number = instance.as_number()?;
    let valid = number
        .as_u64()
        .map(|value| value >= 1 && i32::try_from(value).is_ok())
        .unwrap_or(false);

    if valid {
        None
    } else {
        Some(OperationIssue::error(
            "invalid",
            format!(
                "FHIR positiveInt at instance path '{}' must be a whole number between 1 and 2147483647",
                display_path(path)
            ),
        ))
    }
}

fn validate_uri_value(instance: &Value, path: &str) -> Option<OperationIssue> {
    validate_uri_reference(instance, path, "uri")
}

/// FHIR `url` values may be relative: a relative `Attachment.url` such as
/// `Binary/123` resolves like a resource reference, and the official
/// examples rely on it. Only malformed references are rejected.
fn validate_url_value(instance: &Value, path: &str) -> Option<OperationIssue> {
    validate_uri_reference(instance, path, "url")
}

fn validate_uri_reference(instance: &Value, path: &str, type_name: &str) -> Option<OperationIssue> {
    let value = instance.as_str()?;
    if is_lenient_uri_reference(value) {
        None
    } else {
        Some(OperationIssue::error(
            "invalid",
            format!(
                "FHIR {type_name} at instance path '{}' must be a valid URI reference",
                display_path(path)
            ),
        ))
    }
}

/// Parses a URI reference the way browsers and FHIR servers read one:
/// characters RFC 3986 wants percent-encoded but clients routinely send raw
/// (the `|` of a token search, braces, non-ASCII text) are encoded first.
/// Structural errors such as an unclosed IPv6 host or a bad `%` escape are
/// still rejected; whitespace is already excluded by the schema pattern.
fn is_lenient_uri_reference(value: &str) -> bool {
    const ALLOWED: &str = "-._~:/?#[]@!$&'()*+,;=%";
    let mut encoded = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_ascii_alphanumeric() || ALLOWED.contains(character) {
            encoded.push(character);
        } else {
            let mut buffer = [0; 4];
            for byte in character.encode_utf8(&mut buffer).bytes() {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    UriRef::parse(encoded.as_str()).is_ok()
}

fn validate_canonical_value(instance: &Value, path: &str) -> Option<OperationIssue> {
    let value = instance.as_str()?;
    let (base, _) = value.split_once('|').unwrap_or((value, ""));
    let valid = if base.starts_with('#') {
        UriRef::parse(base).is_ok()
    } else {
        UriRef::parse(base)
            .map(|uri| uri.has_scheme())
            .unwrap_or(false)
    };

    if valid {
        None
    } else {
        Some(OperationIssue::error(
            "invalid",
            format!(
                "FHIR canonical at instance path '{}' must be an absolute URI or fragment reference",
                display_path(path)
            ),
        ))
    }
}

fn validate_unsigned_int_value(instance: &Value, path: &str) -> Option<OperationIssue> {
    let number = instance.as_number()?;
    let valid = number
        .as_u64()
        .map(|value| i32::try_from(value).is_ok())
        .unwrap_or(false);

    if valid {
        None
    } else {
        Some(OperationIssue::error(
            "invalid",
            format!(
                "FHIR unsignedInt at instance path '{}' must be a whole number between 0 and 2147483647",
                display_path(path)
            ),
        ))
    }
}

const UCUM: &str = "http://unitsofmeasure.org";

/// Error-severity invariants of FHIR complex datatypes that the JSON Schema
/// cannot express, keyed by schema definition (`Timing.repeat` is
/// `Timing_Repeat`). Only rules decidable from the element itself are
/// enforced; keys and wording follow the FHIR 6.0.0-ballot5 definitions.
fn collect_invariant_issues(
    schema_ref: Option<&str>,
    instance: &Value,
    path: &str,
    issues: &mut Vec<OperationIssue>,
) {
    let Some(definition) = schema_ref.and_then(|value| value.strip_prefix("#/definitions/")) else {
        return;
    };
    let Some(object) = instance.as_object() else {
        return;
    };
    // FHIRPath `exists()` is also true for a primitive that only has an
    // extension (`_field`).
    let exists = |key: &str| object.contains_key(key) || object.contains_key(&format!("_{key}"));
    let string = |key: &str| object.get(key).and_then(Value::as_str);
    let ucum_or_absent = string("system").is_none_or(|system| system == UCUM);
    let quantity_code_rule = (
        !exists("code") || exists("system"),
        "qty-3",
        "If a code for the unit is present, the system SHALL also be present",
    );

    let rules: Vec<(bool, &str, &str)> = match definition {
        "Attachment" => vec![(
            !exists("data") || exists("contentType"),
            "att-1",
            "If the Attachment has data, it SHALL have a contentType",
        )],
        "ContactPoint" => vec![(
            !exists("value") || exists("system"),
            "cpt-2",
            "A system is required if a value is provided",
        )],
        "Quantity" => vec![quantity_code_rule],
        "Age" => vec![
            quantity_code_rule,
            (
                (exists("code") || !exists("value"))
                    && ucum_or_absent
                    && decimal(object.get("value")).is_none_or(|value| value.value > 0.0),
                "age-1",
                "There SHALL be a code if there is a value and it SHALL be an expression of time. If system is present, it SHALL be UCUM. If value is present, it SHALL be positive",
            ),
        ],
        "Count" => vec![
            quantity_code_rule,
            (
                (exists("code") || !exists("value"))
                    && ucum_or_absent
                    && string("code").is_none_or(|code| code == "1")
                    && decimal(object.get("value"))
                        .is_none_or(|value| !value.text.contains('.') && value.value >= 0.0),
                "cnt-3",
                "There SHALL be a code with a value of \"1\" if there is a value. If system is present, it SHALL be UCUM. If present, the value SHALL be a whole number",
            ),
        ],
        "Distance" => vec![
            quantity_code_rule,
            (
                (exists("code") || !exists("value")) && ucum_or_absent,
                "dis-1",
                "There SHALL be a code if there is a value and it SHALL be an expression of length. If system is present, it SHALL be UCUM",
            ),
        ],
        "Duration" => vec![
            quantity_code_rule,
            (
                !exists("code") || (string("system") == Some(UCUM) && exists("value")),
                "drt-1",
                "There SHALL be a code if there is a value and it SHALL be an expression of time. If system is present, it SHALL be UCUM",
            ),
        ],
        "Period" => vec![(
            period_is_ordered(object),
            "per-1",
            "If present, start SHALL have a lower or equal value than end",
        )],
        "Range" => vec![(
            quantities_ordered(object.get("low"), object.get("high")),
            "rng-2",
            "If present, low SHALL have a lower value than high",
        )],
        "Ratio" => vec![(
            (exists("numerator") && exists("denominator"))
                || (!exists("numerator") && !exists("denominator") && exists("extension")),
            "rat-1",
            "Numerator and denominator SHALL both be present, or both are absent. If both are absent, there SHALL be some extension present",
        )],
        "RatioRange" => vec![
            (
                ((exists("lowNumerator") || exists("highNumerator")) && exists("denominator"))
                    || (!exists("lowNumerator")
                        && !exists("highNumerator")
                        && !exists("denominator")
                        && exists("extension")),
                "ratrng-1",
                "One of lowNumerator or highNumerator and denominator SHALL be present, or all are absent. If all are absent, there SHALL be some extension present",
            ),
            (
                quantities_ordered(object.get("lowNumerator"), object.get("highNumerator")),
                "ratrng-2",
                "If present, lowNumerator SHALL have a lower value than highNumerator",
            ),
        ],
        "SampledData" => vec![(
            exists("interval") != exists("offsets"),
            "sdd-1",
            "A SampledData SHALL have either an interval and offsets but not both",
        )],
        "Reference" => vec![(
            exists("reference") || exists("identifier") || exists("display") || exists("extension"),
            "ref-2",
            "At least one of reference, identifier and display SHALL be present (unless an extension is provided)",
        )],
        "Timing_Repeat" => {
            let when: Vec<&str> = object
                .get("when")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let frequency_above_one = object
                .get("frequency")
                .and_then(Value::as_f64)
                .is_some_and(|frequency| frequency > 1.0);
            let non_negative =
                |key: &str| decimal(object.get(key)).is_none_or(|value| value.value >= 0.0);
            vec![
                (
                    !exists("duration") || exists("durationUnit"),
                    "tim-1",
                    "if there's a duration, there needs to be duration units",
                ),
                (
                    !exists("period") || exists("periodUnit"),
                    "tim-2",
                    "if there's a period, there needs to be period units",
                ),
                (
                    non_negative("duration"),
                    "tim-4",
                    "duration SHALL be a non-negative value",
                ),
                (
                    non_negative("period"),
                    "tim-5",
                    "period SHALL be a non-negative value",
                ),
                (
                    !exists("periodMax") || exists("period"),
                    "tim-6",
                    "If there's a periodMax, there must be a period",
                ),
                (
                    !exists("durationMax") || exists("duration"),
                    "tim-7",
                    "If there's a durationMax, there must be a duration",
                ),
                (
                    !exists("countMax") || exists("count"),
                    "tim-8",
                    "If there's a countMax, there must be a count",
                ),
                (
                    !exists("offset")
                        || (exists("when")
                            && when
                                .iter()
                                .all(|code| !matches!(*code, "C" | "CM" | "CD" | "CV"))),
                    "tim-9",
                    "If there's an offset, there must be a when (and not C, CM, CD, CV)",
                ),
                (
                    !exists("timeOfDay") || !exists("when"),
                    "tim-10",
                    "If there's a timeOfDay, there cannot be a when, or vice versa",
                ),
                (
                    !exists("startOffset") || frequency_above_one,
                    "tim-11",
                    "Only use startOffset when frequency is present and > 1",
                ),
                (
                    !exists("endOffset") || frequency_above_one,
                    "tim-12",
                    "Only use endOffset when frequency is present and > 1",
                ),
            ]
        }
        "Dosage" => vec![(
            !exists("asNeededFor")
                || !exists("asNeeded")
                || object.get("asNeeded").and_then(Value::as_bool) == Some(true),
            "dos-1",
            "AsNeededFor can only be set if AsNeeded is empty or true",
        )],
        "DosageDetails" => vec![(
            !exists("simple") || !exists("step"),
            "dosdet-1",
            "Can only have a simple dose, or one or more steps in a sequence",
        )],
        "Availability_AvailableTime" => vec![(
            object.get("allDay").and_then(Value::as_bool) != Some(true)
                || (!exists("availableStartTime") && !exists("availableEndTime")),
            "av-1",
            "Cannot include start/end times when selecting all day availability",
        )],
        "Expression" => vec![(
            exists("expression") || exists("reference"),
            "exp-1",
            "An expression or a reference must be provided",
        )],
        "RelativeTime" => vec![
            (
                !exists("contextReference") || !exists("contextDefinition"),
                "rlt-1",
                "A RelativeTime can have either a contextReference or contextDefinition but not both",
            ),
            (
                !exists("contextPath") || exists("contextReference") || exists("contextDefinition"),
                "rlt-2",
                "If RelativeTime has a contextPath, it SHALL have either a contextReference or a contextDefinition",
            ),
        ],
        "TriggerDefinition" => vec![(
            !exists("data") || !exists("timing"),
            "trd-1",
            "Either timing, or a data requirement, but not both",
        )],
        "DataRequirement_CodeFilter" => vec![(
            exists("path") != exists("searchParam"),
            "drq-1",
            "Either a path or a searchParam must be provided, but not both",
        )],
        "DataRequirement_DateFilter" => vec![(
            exists("path") != exists("searchParam"),
            "drq-2",
            "Either a path or a searchParam must be provided, but not both",
        )],
        _ => Vec::new(),
    };
    for (holds, key, rule) in rules {
        if !holds {
            issues.push(OperationIssue::error(
                "invariant",
                format!(
                    "{} at instance path '{}' violates {key}: {rule}",
                    definition.replace('_', "."),
                    display_path(path)
                ),
            ));
        }
    }
}

/// A FHIR decimal with its literal text (precision matters for boundaries).
struct Decimal {
    value: f64,
    text: String,
}

fn decimal(value: Option<&Value>) -> Option<Decimal> {
    let number = value?.as_number()?;
    Some(Decimal {
        value: number.as_f64()?,
        text: number.to_string(),
    })
}

impl Decimal {
    /// Half a unit in the last written digit: `5.0` stands for [4.95, 5.05].
    /// Exponent notation is treated as exact.
    fn half_precision(&self) -> f64 {
        if self.text.contains(['e', 'E']) {
            return 0.0;
        }
        let digits = self
            .text
            .split_once('.')
            .map_or(0, |(_, fraction)| fraction.len());
        0.5 * 10f64.powi(-(digits as i32))
    }
}

/// `low.lowBoundary() <= high.highBoundary()` for two Quantities, true when
/// either value is missing or the units are not comparable.
fn quantities_ordered(low: Option<&Value>, high: Option<&Value>) -> bool {
    let (Some(low), Some(high)) = (
        low.and_then(Value::as_object),
        high.and_then(Value::as_object),
    ) else {
        return true;
    };
    if quantity_unit(low) != quantity_unit(high) {
        return true;
    }
    let (Some(low), Some(high)) = (decimal(low.get("value")), decimal(high.get("value"))) else {
        return true;
    };
    low.value - low.half_precision() <= high.value + high.half_precision()
}

/// What makes two Quantities comparable: the coded unit, or the free-text
/// unit when there is no code.
fn quantity_unit(
    quantity: &serde_json::Map<String, Value>,
) -> (Option<&str>, Option<&str>, Option<&str>) {
    let field = |key: &str| quantity.get(key).and_then(Value::as_str);
    match field("code") {
        Some(code) => (field("system"), Some(code), None),
        None => (None, None, field("unit")),
    }
}

fn period_is_ordered(object: &serde_json::Map<String, Value>) -> bool {
    let (Some(start), Some(end)) = (
        object.get("start").and_then(Value::as_str),
        object.get("end").and_then(Value::as_str),
    ) else {
        return true;
    };
    match (period_low_boundary(start), period_high_boundary(end)) {
        (Some(start_low), Some(end_high)) => start_low <= end_high,
        _ => true,
    }
}

fn is_valid_fhir_date(value: &str) -> bool {
    match value.split('-').collect::<Vec<_>>().as_slice() {
        [year] => parse_year(year).is_some(),
        [year, month] => parse_year(year).is_some() && parse_month(month).is_some(),
        [year, month, day] => {
            let year = parse_year(year);
            let month = parse_month(month);
            let day = parse_day(day);

            match (year, month, day) {
                (Some(year), Some(month), Some(day)) => {
                    NaiveDate::from_ymd_opt(year, month, day).is_some()
                }
                _ => false,
            }
        }
        _ => false,
    }
}

fn is_valid_fhir_datetime(value: &str) -> bool {
    value
        .split_once('T')
        .map(|(date, _)| is_valid_fhir_date(date))
        .unwrap_or_else(|| is_valid_fhir_date(value))
}

fn is_valid_fhir_instant(value: &str) -> bool {
    value
        .split_once('T')
        .map(|(date, _)| is_valid_fhir_date(date) && date.split('-').count() == 3)
        .unwrap_or(false)
}

fn parse_year(value: &str) -> Option<i32> {
    value.parse::<i32>().ok().filter(|year| *year > 0)
}

fn parse_month(value: &str) -> Option<u32> {
    value
        .parse::<u32>()
        .ok()
        .filter(|month| (1..=12).contains(month))
}

fn parse_day(value: &str) -> Option<u32> {
    value
        .parse::<u32>()
        .ok()
        .filter(|day| (1..=31).contains(day))
}

fn period_low_boundary(value: &str) -> Option<DateTime<Utc>> {
    parse_period_boundary(value, true)
}

fn period_high_boundary(value: &str) -> Option<DateTime<Utc>> {
    parse_period_boundary(value, false)
}

fn parse_period_boundary(value: &str, low: bool) -> Option<DateTime<Utc>> {
    if value.contains('T') {
        let parsed = DateTime::parse_from_rfc3339(value).ok()?;
        return Some(parsed.with_timezone(&Utc));
    }

    let parts: Vec<_> = value.split('-').collect();
    let date = match parts.as_slice() {
        [year] => {
            let year = parse_year(year)?;
            if low {
                NaiveDate::from_ymd_opt(year, 1, 1)?
            } else {
                NaiveDate::from_ymd_opt(year, 12, 31)?
            }
        }
        [year, month] => {
            let year = parse_year(year)?;
            let month = parse_month(month)?;
            if low {
                NaiveDate::from_ymd_opt(year, month, 1)?
            } else {
                let day = last_day_of_month(year, month)?;
                NaiveDate::from_ymd_opt(year, month, day)?
            }
        }
        [year, month, day] => {
            let year = parse_year(year)?;
            let month = parse_month(month)?;
            let day = parse_day(day)?;
            NaiveDate::from_ymd_opt(year, month, day)?
        }
        _ => return None,
    };

    let time = if low {
        NaiveTime::from_hms_opt(0, 0, 0)?
    } else {
        NaiveTime::from_hms_nano_opt(23, 59, 59, 999_999_999)?
    };

    Some(
        FixedOffset::east_opt(0)?
            .from_utc_datetime(&date.and_time(time))
            .with_timezone(&Utc),
    )
}

fn last_day_of_month(year: i32, month: u32) -> Option<u32> {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };

    let first_of_next = NaiveDate::from_ymd_opt(next_year, next_month, 1)?;
    Some(first_of_next.pred_opt()?.day())
}

fn join_instance_path(base: &str, segment: &str) -> String {
    if base.is_empty() {
        format!("/{segment}")
    } else {
        format!("{base}/{segment}")
    }
}

fn display_path(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::FhirSchemaValidator;

    /// Diagnostics of a validation failure, or an empty string when valid.
    fn diagnostics(resource: serde_json::Value) -> String {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let resource_type = resource["resourceType"].as_str().unwrap().to_owned();
        match validator.validate_resource(&resource_type, &resource) {
            Ok(()) => String::new(),
            Err(crate::error::AppError::Validation(issues)) => issues
                .iter()
                .map(|issue| serde_json::to_value(issue).unwrap()["diagnostics"].to_string())
                .collect::<Vec<_>>()
                .join(" | "),
            Err(other) => panic!("unexpected error {other:?}"),
        }
    }

    fn observation(value: serde_json::Value) -> serde_json::Value {
        let mut resource =
            json!({"resourceType":"Observation","status":"final","code":{"text":"x"}});
        resource
            .as_object_mut()
            .unwrap()
            .extend(value.as_object().unwrap().clone());
        resource
    }

    #[test]
    fn decimal_digit_limits_follow_the_fhir_pattern() {
        for valid in [
            "0",
            "-0",
            "1.50",
            "0.001",
            "123456789012345678",
            "1.12345678901234567",
            "1.0E+2",
            "1e-5",
            "2E1000",
            "-3e-1000",
        ] {
            assert!(
                super::is_valid_fhir_decimal(valid),
                "{valid} should be accepted"
            );
        }
        for invalid in [
            "1234567890123456789",
            "1.123456789012345678",
            "01",
            "1e1001",
            "1e999999",
            "1e-999999",
            "1e1234567890",
        ] {
            assert!(
                !super::is_valid_fhir_decimal(invalid),
                "{invalid} should be rejected"
            );
        }

        let resource: serde_json::Value = serde_json::from_str(
            r#"{"resourceType":"Observation","status":"final","code":{"text":"x"},"valueQuantity":{"value":1e999999}}"#,
        )
        .unwrap();
        assert!(diagnostics(resource).contains("FHIR decimal"));
    }

    #[test]
    fn datatype_invariants_are_enforced() {
        let cases = [
            (
                "rng-2",
                observation(json!({"valueRange":{"low":{"value":10},"high":{"value":5}}})),
            ),
            (
                "rat-1",
                observation(json!({"valueRatio":{"numerator":{"value":1}}})),
            ),
            ("ref-2", observation(json!({"subject":{}}))),
            (
                "sdd-1",
                observation(json!({"valueSampledData":{
                "origin":{"value":0},"dimensions":1,"intervalUnit":"ms",
                "interval":10,"offsets":"0 10","data":"1 2"}})),
            ),
            (
                "qty-3",
                observation(json!({"valueQuantity":{"value":1,"code":"mg"}})),
            ),
            (
                "age-1",
                json!({"resourceType":"Condition","subject":{"reference":"Patient/p"},
                "onsetAge":{"value":-1,"system":"http://unitsofmeasure.org","code":"a"}}),
            ),
            (
                "tim-1",
                json!({"resourceType":"ServiceRequest","status":"active","intent":"order",
                    "subject":{"reference":"Patient/p"},
                    "occurrenceTiming":{"repeat":{"duration":5}}}),
            ),
            (
                "tim-10",
                json!({"resourceType":"ServiceRequest","status":"active","intent":"order",
                    "subject":{"reference":"Patient/p"},
                    "occurrenceTiming":{"repeat":{"when":["MORN"],"timeOfDay":["08:00:00"]}}}),
            ),
        ];
        for (key, resource) in cases {
            let found = diagnostics(resource);
            assert!(
                found.contains(&format!("violates {key}:")),
                "{key} not reported: {found}"
            );
        }
    }

    #[test]
    fn datatype_invariants_accept_valid_and_imprecise_values() {
        for resource in [
            // Equal to the precision written: 5.0 covers [4.95, 5.05].
            observation(json!({"valueRange":{"low":{"value":5.0},"high":{"value":4.96}}})),
            // Different units are not comparable, so not ordered.
            observation(json!({"valueRange":{
                "low":{"value":10,"system":"http://unitsofmeasure.org","code":"g"},
                "high":{"value":5,"system":"http://unitsofmeasure.org","code":"kg"}}})),
            observation(json!({"valueRatio":{"numerator":{"value":1},"denominator":{"value":2}}})),
            observation(json!({"subject":{"display":"someone"}})),
        ] {
            assert_eq!(diagnostics(resource), "");
        }
    }

    #[test]
    fn rejects_unknown_resource_type() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource("MadeUpResource", &json!({"resourceType": "MadeUpResource"}))
            .expect_err("unknown type must fail");

        assert!(err.to_string().contains("unsupported FHIR resource type"));
    }

    #[test]
    fn rejects_additional_properties() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({"resourceType": "Patient", "bogus": true}),
            )
            .expect_err("schema validation must fail");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn accepts_minimal_patient() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        validator
            .validate_resource("Patient", &json!({"resourceType": "Patient"}))
            .expect("minimal Patient should be valid");
    }

    #[test]
    fn accepts_patient_with_name() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "name": [{"family": "Smith", "given": ["John"]}]
                }),
            )
            .expect("Patient with name should be valid");
    }

    #[test]
    fn accepts_minimal_observation() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        validator
            .validate_resource(
                "Observation",
                &json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "1234-5"}]}
                }),
            )
            .expect("minimal Observation should be valid");
    }

    #[test]
    fn accepts_observation_with_any_code_string_for_status() {
        // The FHIR JSON Schema defines status as a `code` type (string with pattern),
        // not as an enum. Value-set validation is a separate concern beyond JSON Schema.
        let validator = FhirSchemaValidator::new().expect("validator should load");
        validator
            .validate_resource(
                "Observation",
                &json!({
                    "resourceType": "Observation",
                    "status": "some-code-value",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "1234-5"}]}
                }),
            )
            .expect("any valid code string should pass JSON Schema validation");
    }

    #[test]
    fn rejects_patient_with_wrong_type_for_active() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({"resourceType": "Patient", "active": "yes"}),
            )
            .expect_err("wrong type for active should fail");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn rejects_patient_with_invalid_calendar_birth_date() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "birthDate": "2024-02-30"
                }),
            )
            .expect_err("invalid calendar dates must fail");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn rejects_fractional_integer_fields() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "multipleBirthInteger": 1.5
                }),
            )
            .expect_err("FHIR integer fields must reject fractions");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn rejects_out_of_range_integer_fields() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "multipleBirthInteger": 3_000_000_000_i64
                }),
            )
            .expect_err("FHIR integer fields must stay within 32-bit range");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn rejects_non_positive_positive_int_fields() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "extension": [{
                        "url": "http://example.org/fhir/StructureDefinition/test-positive-int",
                        "valuePositiveInt": 0
                    }]
                }),
            )
            .expect_err("positiveInt fields must be greater than zero");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn rejects_negative_unsigned_int_fields() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "extension": [{
                        "url": "http://example.org/fhir/StructureDefinition/test-unsigned-int",
                        "valueUnsignedInt": -1
                    }]
                }),
            )
            .expect_err("unsignedInt fields must be non-negative");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn rejects_out_of_range_integer64_fields() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "photo": [{
                        "contentType": "image/png",
                        "size": "9223372036854775808"
                    }]
                }),
            )
            .expect_err("integer64 fields must stay within 64-bit range");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn rejects_invalid_calendar_datetime_in_extensions() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "extension": [{
                        "url": "http://example.org/fhir/StructureDefinition/test-datetime",
                        "valueDateTime": "2024-02-30T10:15:30Z"
                    }]
                }),
            )
            .expect_err("invalid calendar dateTimes must fail");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn accepts_boundary_integer_values() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "multipleBirthInteger": 2_147_483_647,
                    "extension": [
                        {
                            "url": "http://example.org/fhir/StructureDefinition/test-positive-bound",
                            "valuePositiveInt": 1
                        },
                        {
                            "url": "http://example.org/fhir/StructureDefinition/test-unsigned-bound",
                            "valueUnsignedInt": 0
                        }
                    ],
                    "photo": [{
                        "contentType": "image/png",
                        "size": "9223372036854775807"
                    }]
                }),
            )
            .expect("FHIR boundary integer values should be valid");
    }

    #[test]
    fn rejects_invalid_uri_fields() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "identifier": [{
                        "system": "http://[::1",
                        "value": "12345"
                    }]
                }),
            )
            .expect_err("FHIR uri fields must contain valid URI references");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn accepts_relative_urls_and_unencoded_pipes() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "photo": [
                        {"contentType": "image/png", "url": "Binary/f006"},
                        {"contentType": "text/cql", "url": "library-content.cql"},
                        {"contentType": "image/png", "url": "https://example.org/foto/blåbær.png"}
                    ],
                    "identifier": [{
                        "system": "https://example.org/fhir/Observation?code=http://loinc.org|8867-4",
                        "value": "12345"
                    }]
                }),
            )
            .expect("relative urls and raw pipes are valid references");
    }

    #[test]
    fn rejects_malformed_urls() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        for url in ["http://[::1/photo.png", "https://example.org/%zz"] {
            let err = validator
                .validate_resource(
                    "Patient",
                    &json!({
                        "resourceType": "Patient",
                        "photo": [{"contentType": "image/png", "url": url}]
                    }),
                )
                .expect_err("malformed urls must fail");
            assert!(err.to_string().contains("validation failed"), "{url}");
        }
    }

    #[test]
    fn rejects_relative_canonical_values() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "extension": [{
                        "url": "http://example.org/fhir/StructureDefinition/test-canonical",
                        "valueCanonical": "Patient/example"
                    }]
                }),
            )
            .expect_err("FHIR canonical values must be absolute URIs or fragment references");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn accepts_fragment_canonical_values() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "extension": [{
                        "url": "http://example.org/fhir/StructureDefinition/test-canonical",
                        "valueCanonical": "#contained"
                    }]
                }),
            )
            .expect("fragment canonical values should be valid");
    }

    #[test]
    fn rejects_contact_point_value_without_system() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "telecom": [{
                        "value": "555-0100"
                    }]
                }),
            )
            .expect_err("ContactPoint.value requires ContactPoint.system");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn rejects_attachment_data_without_content_type() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Patient",
                &json!({
                    "resourceType": "Patient",
                    "photo": [{
                        "data": "SGVsbG8="
                    }]
                }),
            )
            .expect_err("Attachment.data requires Attachment.contentType");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn rejects_quantity_code_without_system() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Observation",
                &json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "code": {
                        "coding": [{
                            "system": "http://loinc.org",
                            "code": "15074-8"
                        }]
                    },
                    "valueQuantity": {
                        "value": 6.3,
                        "code": "mmol/L"
                    }
                }),
            )
            .expect_err("Quantity.code requires Quantity.system");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn rejects_periods_with_start_after_end() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let err = validator
            .validate_resource(
                "Observation",
                &json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "code": {
                        "coding": [{
                            "system": "http://loinc.org",
                            "code": "15074-8"
                        }]
                    },
                    "effectivePeriod": {
                        "start": "2024-03-02T10:00:00Z",
                        "end": "2024-03-01T10:00:00Z"
                    }
                }),
            )
            .expect_err("Period.start must not be after Period.end");

        assert!(err.to_string().contains("validation failed"));
    }

    #[test]
    fn validator_is_compiled_once_and_shared_by_all_types() {
        let validator = FhirSchemaValidator::new().expect("validator should load");

        // First call compiles, second call uses cache
        validator
            .validate_resource("Patient", &json!({"resourceType": "Patient"}))
            .expect("first call should work");
        validator
            .validate_resource("Patient", &json!({"resourceType": "Patient"}))
            .expect("cached call should work too");

        // Different type also works
        validator
            .validate_resource(
                "Observation",
                &json!({
                    "resourceType": "Observation",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "1"}]}
                }),
            )
            .expect("Observation should work");
    }

    #[test]
    fn multiple_resource_types_are_supported() {
        let validator = FhirSchemaValidator::new().expect("validator should load");
        let types = [
            "Patient",
            "Observation",
            "Organization",
            "Practitioner",
            "Encounter",
            "Condition",
            "Procedure",
            "DiagnosticReport",
            "AllergyIntolerance",
            "MedicationRequest",
            "Bundle",
        ];

        for rt in types {
            let result = validator.validate_resource(rt, &json!({"resourceType": rt}));
            // Some types may require mandatory fields and fail,
            // but they should NOT fail with "unsupported FHIR resource type"
            if let Err(e) = result {
                assert!(
                    !e.to_string().contains("unsupported"),
                    "{rt} should be recognized as a valid resource type"
                );
            }
        }
    }
}

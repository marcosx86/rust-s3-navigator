use std::collections::{BTreeMap, HashMap};

use serde::Deserialize;

use crate::permissions::types::CapabilityKey;

/// Outcome of evaluating a bucket policy for one S3 action in context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyVerdict {
    ExplicitDeny { sid: Option<String> },
    ExplicitAllow { sid: Option<String> },
    NoMatch,
}

/// Evaluation target context against an IAM bucket policy JSON document.
#[derive(Debug, Clone)]
pub struct PolicyEvalContext {
    pub bucket: String,
    pub effective_prefix: String,
    pub key: Option<String>,
    pub anonymous: bool,
}

/// Result of evaluating all capability actions against a parsed IAM policy document.
#[derive(Debug, Clone, Default)]
pub struct PolicyEvalResult {
    pub verdicts: BTreeMap<CapabilityKey, PolicyVerdict>,
}

#[derive(Debug, Deserialize)]
struct RawPolicyDoc {
    #[serde(rename = "Statement", alias = "statement")]
    statement: StatementOrVec,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StatementOrVec {
    One(Box<RawStatement>),
    Many(Vec<RawStatement>),
}

impl StatementOrVec {
    fn as_slice(&self) -> Vec<&RawStatement> {
        match self {
            Self::One(s) => vec![s.as_ref()],
            Self::Many(list) => list.iter().collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn as_slice(&self) -> Vec<&str> {
        match self {
            Self::One(s) => vec![s.as_str()],
            Self::Many(list) => list.iter().map(String::as_str).collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PrincipalSpec {
    Wildcard(String),
    Map(HashMap<String, StringOrVec>),
}

impl PrincipalSpec {
    /// Returns true if the principal applies globally (`"*"` or `{"AWS": "*"}`).
    fn matches_wildcard(&self) -> bool {
        match self {
            Self::Wildcard(s) => s.trim() == "*",
            Self::Map(map) => map.iter().any(|(k, v)| {
                (k.eq_ignore_ascii_case("AWS") || k == "*")
                    && v.as_slice().iter().any(|entry| entry.trim() == "*")
            }),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawStatement {
    #[serde(rename = "Sid", alias = "sid", default)]
    sid: Option<String>,
    #[serde(rename = "Effect", alias = "effect")]
    effect: String,
    #[serde(rename = "Principal", alias = "principal", default)]
    principal: Option<PrincipalSpec>,
    #[serde(rename = "NotPrincipal", alias = "notPrincipal", default)]
    not_principal: Option<PrincipalSpec>,
    #[serde(rename = "Action", alias = "action", default)]
    action: Option<StringOrVec>,
    #[serde(rename = "NotAction", alias = "notAction", default)]
    not_action: Option<StringOrVec>,
    #[serde(rename = "Resource", alias = "resource", default)]
    resource: Option<StringOrVec>,
    #[serde(rename = "NotResource", alias = "notResource", default)]
    not_resource: Option<StringOrVec>,
    #[serde(rename = "Condition", alias = "condition", default)]
    condition: Option<HashMap<String, HashMap<String, StringOrVec>>>,
}

/// Evaluates an IAM bucket policy JSON string for all relevant capabilities.
pub fn evaluate_bucket_policy(
    policy_json: &str,
    ctx: &PolicyEvalContext,
) -> Result<PolicyEvalResult, String> {
    let doc: RawPolicyDoc = serde_json::from_str(policy_json)
        .map_err(|err| format!("Invalid IAM policy JSON: {err}"))?;
    let statements = doc.statement.as_slice();

    let mut verdicts = BTreeMap::new();
    for &cap in CapabilityKey::BUCKET_AND_OBJECT {
        if matches!(
            cap,
            CapabilityKey::PresignGet
                | CapabilityKey::PresignPut
                | CapabilityKey::CopyObject
                | CapabilityKey::RenameOrMove
        ) {
            continue;
        }
        let verdict = evaluate_capability_statements(&statements, cap, ctx);
        verdicts.insert(cap, verdict);
    }

    Ok(PolicyEvalResult { verdicts })
}

fn evaluate_capability_statements(
    statements: &[&RawStatement],
    cap: CapabilityKey,
    ctx: &PolicyEvalContext,
) -> PolicyVerdict {
    let actions = cap.s3_actions();
    let Some(action) = actions.first() else {
        return PolicyVerdict::NoMatch;
    };
    let target_arn = target_arn_for_capability(cap, ctx);

    let mut explicit_allow: Option<Option<String>> = None;

    for stmt in statements {
        if !statement_matches(stmt, action, &target_arn, ctx) {
            continue;
        }
        if stmt.effect.eq_ignore_ascii_case("Deny") {
            return PolicyVerdict::ExplicitDeny {
                sid: stmt.sid.clone(),
            };
        }
        if stmt.effect.eq_ignore_ascii_case("Allow") && explicit_allow.is_none() {
            explicit_allow = Some(stmt.sid.clone());
        }
    }

    match explicit_allow {
        Some(sid) => PolicyVerdict::ExplicitAllow { sid },
        None => PolicyVerdict::NoMatch,
    }
}

fn statement_matches(
    stmt: &RawStatement,
    action: &str,
    target_arn: &str,
    ctx: &PolicyEvalContext,
) -> bool {
    if !principal_matches(stmt, ctx.anonymous) {
        return false;
    }
    if !action_matches(stmt, action) {
        return false;
    }
    if !resource_matches(stmt, target_arn) {
        return false;
    }
    if !condition_matches(stmt.condition.as_ref(), ctx) {
        return false;
    }
    true
}

fn principal_matches(stmt: &RawStatement, anonymous: bool) -> bool {
    if let Some(ref not_p) = stmt.not_principal
        && not_p.matches_wildcard()
    {
        return false;
    }
    match &stmt.principal {
        None => true,
        Some(spec) => {
            if spec.matches_wildcard() {
                true
            } else if anonymous {
                false
            } else {
                // Specific non-wildcard AWS principal ARN: we cannot confirm caller ARN from GetBucketPolicy
                // alone without IAM GetUser, so leave statement unproven and let Layer 2 live probes verify.
                false
            }
        }
    }
}

fn action_matches(stmt: &RawStatement, action: &str) -> bool {
    if let Some(ref allowed) = stmt.action {
        return allowed
            .as_slice()
            .iter()
            .any(|pat| wildcard_match(pat, action, true));
    }
    if let Some(ref excluded) = stmt.not_action {
        return !excluded
            .as_slice()
            .iter()
            .any(|pat| wildcard_match(pat, action, true));
    }
    false
}

fn resource_matches(stmt: &RawStatement, target_arn: &str) -> bool {
    if let Some(ref resources) = stmt.resource {
        return resources
            .as_slice()
            .iter()
            .any(|pat| wildcard_match(pat, target_arn, false));
    }
    if let Some(ref not_resources) = stmt.not_resource {
        return !not_resources
            .as_slice()
            .iter()
            .any(|pat| wildcard_match(pat, target_arn, false));
    }
    false
}

fn target_arn_for_capability(cap: CapabilityKey, ctx: &PolicyEvalContext) -> String {
    match cap {
        CapabilityKey::HeadBucket
        | CapabilityKey::ListObjects
        | CapabilityKey::GetBucketLocation
        | CapabilityKey::GetBucketVersioning
        | CapabilityKey::GetBucketPolicy
        | CapabilityKey::GetBucketAcl
        | CapabilityKey::GetBucketCors
        | CapabilityKey::ListMultipartUploads => {
            format!("arn:aws:s3:::{}", ctx.bucket)
        }
        _ => {
            if let Some(ref key) = ctx.key {
                format!(
                    "arn:aws:s3:::{}/{}",
                    ctx.bucket,
                    key.trim_start_matches('/')
                )
            } else {
                format!(
                    "arn:aws:s3:::{}/{}__s3nav_probe__",
                    ctx.bucket, ctx.effective_prefix
                )
            }
        }
    }
}

fn condition_matches(
    condition: Option<&HashMap<String, HashMap<String, StringOrVec>>>,
    ctx: &PolicyEvalContext,
) -> bool {
    let Some(cond_map) = condition else {
        return true;
    };

    for (operator, key_map) in cond_map {
        for (cond_key, expected_values) in key_map {
            let candidates = expected_values.as_slice();
            let Some(actual) = resolve_condition_key(cond_key, ctx) else {
                // Unknown condition keys (e.g. aws:SourceIp) cannot be reliably evaluated client-side.
                return false;
            };

            let matched = match operator.as_str() {
                "StringEquals" => candidates.contains(&actual),
                "StringNotEquals" => candidates.iter().all(|exp| *exp != actual),
                "StringEqualsIgnoreCase" => candidates
                    .iter()
                    .any(|exp| exp.eq_ignore_ascii_case(actual)),
                "StringNotEqualsIgnoreCase" => candidates
                    .iter()
                    .all(|exp| !exp.eq_ignore_ascii_case(actual)),
                "StringLike" => candidates
                    .iter()
                    .any(|pat| wildcard_match(pat, actual, false)),
                "StringNotLike" => candidates
                    .iter()
                    .all(|pat| !wildcard_match(pat, actual, false)),
                _ => return false,
            };

            if !matched {
                return false;
            }
        }
    }

    true
}

fn resolve_condition_key<'a>(key: &str, ctx: &'a PolicyEvalContext) -> Option<&'a str> {
    match key.to_ascii_lowercase().as_str() {
        "s3:prefix" => Some(ctx.effective_prefix.as_str()),
        "s3:delimiter" => Some("/"),
        _ => None,
    }
}

/// Linear two-pointer wildcard matcher supporting `*` (0+ chars) and `?` (1 char).
pub fn wildcard_match(pattern: &str, text: &str, case_insensitive: bool) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut match_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || chars_eq(p[pi], t[ti], case_insensitive)) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

fn chars_eq(a: char, b: char, case_insensitive: bool) -> bool {
    if case_insensitive {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

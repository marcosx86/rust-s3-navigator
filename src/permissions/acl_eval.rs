use std::collections::BTreeMap;

use aws_sdk_s3::operation::{
    get_bucket_acl::GetBucketAclOutput, get_object_acl::GetObjectAclOutput,
};
use aws_sdk_s3::types::{Grant, Owner, Permission};

use crate::permissions::types::{
    AclGrantInfo, AclResponse, CapabilityDecision, CapabilityKey, CapabilitySource,
    CapabilityStatus,
};

pub const ALL_USERS_URI: &str = "http://acs.amazonaws.com/groups/global/AllUsers";
pub const AUTHENTICATED_USERS_URI: &str =
    "http://acs.amazonaws.com/groups/global/AuthenticatedUsers";

pub fn parse_bucket_acl_output(bucket: &str, out: &GetBucketAclOutput) -> AclResponse {
    build_acl_response(bucket, None, out.owner(), out.grants())
}

pub fn parse_object_acl_output(bucket: &str, key: &str, out: &GetObjectAclOutput) -> AclResponse {
    build_acl_response(bucket, Some(key.to_string()), out.owner(), out.grants())
}

fn build_acl_response(
    bucket: &str,
    key: Option<String>,
    owner: Option<&Owner>,
    grants: &[Grant],
) -> AclResponse {
    let parsed_grants = grants.iter().map(map_grant).collect();
    AclResponse {
        bucket: bucket.to_string(),
        key,
        supported: true,
        owner_id: owner.and_then(|o| o.id().map(str::to_string)),
        owner_display_name: owner.and_then(|o| o.display_name().map(str::to_string)),
        grants: parsed_grants,
        note: None,
    }
}

fn map_grant(grant: &Grant) -> AclGrantInfo {
    let (grantee_type, grantee) = match grant.grantee() {
        Some(g) => {
            let gt = format!("{:?}", g.r#type());
            let ident = g
                .uri()
                .or_else(|| g.display_name())
                .or_else(|| g.id())
                .or_else(|| g.email_address())
                .unwrap_or("unknown")
                .to_string();
            (gt, ident)
        }
        None => ("Unknown".to_string(), "unknown".to_string()),
    };

    let permission = match grant.permission() {
        Some(Permission::FullControl) => "FULL_CONTROL",
        Some(Permission::Read) => "READ",
        Some(Permission::Write) => "WRITE",
        Some(Permission::ReadAcp) => "READ_ACP",
        Some(Permission::WriteAcp) => "WRITE_ACP",
        Some(other) => other.as_str(),
        None => "UNKNOWN",
    }
    .to_string();

    AclGrantInfo {
        grantee_type,
        grantee,
        permission,
    }
}

/// Evaluates parsed bucket/object ACL grants into capability hints.
///
/// For `anonymous == true`, only `AllUsers` grants apply.
/// For authenticated callers, `AllUsers` and `AuthenticatedUsers` grants provide explicit `Allowed` hints.
pub fn evaluate_acl_grants(
    grants: &[AclGrantInfo],
    is_object_acl: bool,
    anonymous: bool,
) -> BTreeMap<CapabilityKey, CapabilityDecision> {
    let mut decisions = BTreeMap::new();

    for grant in grants {
        let applies = if anonymous {
            grant.grantee == ALL_USERS_URI
        } else {
            grant.grantee == ALL_USERS_URI || grant.grantee == AUTHENTICATED_USERS_URI
        };
        if !applies {
            continue;
        }

        let grant_desc = format!("ACL grant {} ({})", grant.permission, grant.grantee);

        match grant.permission.as_str() {
            "READ" => {
                if is_object_acl {
                    insert_allowed(&mut decisions, CapabilityKey::ReadObject, &grant_desc);
                } else {
                    insert_allowed(&mut decisions, CapabilityKey::ListObjects, &grant_desc);
                    insert_allowed(&mut decisions, CapabilityKey::ReadObject, &grant_desc);
                }
            }
            "WRITE" if !is_object_acl => {
                insert_allowed(&mut decisions, CapabilityKey::WriteObject, &grant_desc);
                insert_allowed(&mut decisions, CapabilityKey::DeleteObject, &grant_desc);
            }
            "READ_ACP" => {
                let cap = if is_object_acl {
                    CapabilityKey::ReadObjectAcl
                } else {
                    CapabilityKey::GetBucketAcl
                };
                insert_allowed(&mut decisions, cap, &grant_desc);
            }
            "FULL_CONTROL" => {
                if is_object_acl {
                    insert_allowed(&mut decisions, CapabilityKey::ReadObject, &grant_desc);
                    insert_allowed(&mut decisions, CapabilityKey::ReadObjectAcl, &grant_desc);
                } else {
                    insert_allowed(&mut decisions, CapabilityKey::ListObjects, &grant_desc);
                    insert_allowed(&mut decisions, CapabilityKey::ReadObject, &grant_desc);
                    insert_allowed(&mut decisions, CapabilityKey::WriteObject, &grant_desc);
                    insert_allowed(&mut decisions, CapabilityKey::DeleteObject, &grant_desc);
                    insert_allowed(&mut decisions, CapabilityKey::GetBucketAcl, &grant_desc);
                }
            }
            _ => {}
        }
    }

    decisions
}

fn insert_allowed(
    map: &mut BTreeMap<CapabilityKey, CapabilityDecision>,
    cap: CapabilityKey,
    reason: &str,
) {
    map.entry(cap).or_insert_with(|| {
        CapabilityDecision::new(
            cap,
            CapabilityStatus::Allowed,
            CapabilitySource::Acl,
            reason,
        )
    });
}

pub mod acl_eval;
pub mod engine;
pub mod policy_eval;
pub mod probes;
pub mod routes;
pub mod types;

pub use engine::PermissionEngine;
pub use policy_eval::{PolicyEvalContext, PolicyEvalResult, PolicyVerdict, evaluate_bucket_policy};
pub use types::{
    AclGrantInfo, AclResponse, BucketPermissionReport, BucketPolicyResponse, CapabilityDecision,
    CapabilityKey, CapabilitySource, CapabilityStatus, PermissionProbeRequest,
    PermissionSummaryBadge, PublicAccessBlockInfo, ServicePermissionReport,
    enforce_root_prefix_scope, normalize_root_prefix,
};

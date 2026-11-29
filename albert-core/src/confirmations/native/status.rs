//! Interpret the exact operation status returned by the approval executor.

use octo_approval::ScopeBinding;
use serde::Deserialize;
use serde_json::{from_value, Value};

#[derive(Clone, Copy, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Pending,
    Claimed,
    Unknown,
    Committed,
    Rejected,
    RolledBack,
    Expired,
    Cancelled,
}

#[derive(Debug, Deserialize)]
struct Snapshot {
    operation_id: String,
    operation_hash: String,
    origin_scope: Option<ScopeBinding>,
    status: Status,
}

#[derive(Debug, Deserialize)]
pub(super) struct Pending {
    pub(super) operation_id: String,
    pub(super) operation_hash: String,
    pub(super) expires_at: i64,
}

pub(super) fn verified_status(
    body: &Value,
    pending: &Pending,
    scope: &ScopeBinding,
) -> Option<Status> {
    let snapshot = from_value::<Snapshot>(body.clone()).ok()?;
    (snapshot.operation_id == pending.operation_id
        && snapshot.operation_hash == pending.operation_hash
        && snapshot.origin_scope.as_ref() == Some(scope))
    .then_some(snapshot.status)
}

//! Observe the executor's persisted result without dispatching a decision or SQL again.

use chrono::Utc;
use octo_approval::{Authority, Ingress, ScopeBinding};
use octo_core::{
    control::CancellationToken, CogitatorContext, ConnectorId, Envelope, EventBus, EventKind,
    InProcessBus,
};
use serde_json::{from_value, json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc, sync::Mutex, time::Duration, time::Instant};
use tokio::{select, spawn, time::sleep};

mod status;

use self::status::{verified_status, Pending, Status};
use super::ConfirmationGuard;
use crate::sessions::SessionContext;

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const STATUS_TIMEOUT: Duration = Duration::from_secs(8);
const STATUS_GRACE_SECONDS: i64 = 120;

#[derive(Clone)]
pub(crate) struct NativeApprovalContinuation {
    pub id: String,
}

enum Phase {
    Watching,
    Ready(String),
    Scheduled,
}

struct Entry {
    context: SessionContext,
    ingress: Ingress,
    phase: Phase,
    until: Instant,
}

pub(crate) type Delivery = (String, String, SessionContext, Ingress);

#[derive(Default)]
pub(crate) struct NativeApprovals(Mutex<HashMap<String, Entry>>);

impl NativeApprovals {
    pub(crate) fn deliveries(&self) -> Vec<Delivery> {
        let mut entries = self.0.lock().unwrap();
        Self::clean(&mut entries);
        entries
            .iter()
            .filter_map(|(id, entry)| {
                let Phase::Ready(summary) = &entry.phase else {
                    return None;
                };
                Some((
                    id.clone(),
                    summary.clone(),
                    entry.context.clone(),
                    entry.ingress.clone(),
                ))
            })
            .collect()
    }

    pub(crate) fn pending(&self, id: &str) -> bool {
        self.0.lock().unwrap().get(id).is_some_and(|entry| {
            matches!(entry.phase, Phase::Ready(_)) && entry.until > Instant::now()
        })
    }

    pub(crate) fn schedule(&self, id: &str, start: impl FnOnce()) -> bool {
        let mut entries = self.0.lock().unwrap();
        let Some(entry) = entries
            .get_mut(id)
            .filter(|entry| matches!(entry.phase, Phase::Ready(_)) && entry.until > Instant::now())
        else {
            return false;
        };
        start();
        entry.phase = Phase::Scheduled;
        true
    }

    pub(crate) fn discard(&self, id: &str) {
        if let Some(entry) = self.0.lock().unwrap().get_mut(id) {
            entry.phase = Phase::Scheduled;
        }
    }

    fn clean(entries: &mut HashMap<String, Entry>) {
        let now = Instant::now();
        entries.retain(|_, entry| entry.until > now && entry.context.is_live());
    }
}

#[derive(Clone)]
pub(crate) struct NativeApprovalWatch {
    guard: Arc<ConfirmationGuard>,
    ingress: Ingress,
    authority: Authority,
    bus: Arc<InProcessBus>,
    source: ConnectorId,
    shutdown: CancellationToken,
    targets: Vec<String>,
}

impl NativeApprovalWatch {
    pub(crate) fn for_turn(
        guard: Arc<ConfirmationGuard>,
        ingress: Ingress,
        authority: Authority,
        source: ConnectorId,
        context: &CogitatorContext,
    ) -> Self {
        Self {
            guard,
            ingress,
            authority,
            bus: context.bus(),
            source,
            shutdown: context.shutdown.clone(),
            targets: context
                .connectors()
                .iter()
                .filter(|entry| {
                    entry
                        .capabilities
                        .event_kinds_accept
                        .iter()
                        .any(|kind| kind.as_str() == "sql.approval.list")
                })
                .map(|entry| entry.id.to_string())
                .collect(),
        }
    }

    pub(crate) fn observe(
        &self,
        context: &SessionContext,
        executor: String,
        result: &Value,
    ) -> bool {
        if !ConfirmationGuard::agent_allowed(context)
            || !self.targets.contains(&executor)
            || !matches!(
                result["kind"].as_str(),
                Some("sql.execute.result" | "sql.store.drop.result")
            )
            || result["result"]["status"] != "approval_required"
        {
            return false;
        }
        let (Some(scope), Ok(pending)) = (
            self.ingress.scope(),
            from_value::<Pending>(result["result"].clone()),
        ) else {
            return false;
        };
        if pending.operation_id.is_empty()
            || pending.operation_id.len() > 64
            || pending.operation_hash.len() != 64
            || !pending
                .operation_hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
        {
            return false;
        }
        let seconds = pending.expires_at.saturating_sub(Utc::now().timestamp());
        if !(-STATUS_GRACE_SECONDS..=3600).contains(&seconds) {
            return false;
        }
        let until = Instant::now() + Duration::from_secs((seconds + STATUS_GRACE_SECONDS) as u64);
        let id = format!(
            "sql-approval-{:x}",
            Sha256::digest(format!(
                "{executor}\0{}\0{}",
                pending.operation_id, pending.operation_hash
            ))
        );
        let mut entries = self.guard.native.0.lock().unwrap();
        NativeApprovals::clean(&mut entries);
        if entries.contains_key(&id) {
            return true;
        }
        if entries.len() >= self.guard.settings().max_entries {
            return false;
        }
        entries.insert(
            id.clone(),
            Entry {
                context: context.clone(),
                ingress: self.ingress.clone(),
                phase: Phase::Watching,
                until,
            },
        );
        drop(entries);
        let watcher = self.clone();
        let scope = scope.clone();
        let context = context.clone();
        spawn(async move {
            let outcome = watcher
                .poll(&context, &executor, &pending, &scope, until)
                .await;
            let mut entries = watcher.guard.native.0.lock().unwrap();
            let Some(entry) = entries.get_mut(&id) else {
                return;
            };
            if let Some(summary) = outcome {
                entry.phase = Phase::Ready(summary);
                entry.until = Instant::now()
                    + Duration::from_secs(watcher.guard.settings().notification_ttl_seconds);
            } else {
                entry.phase = Phase::Scheduled;
            }
        });
        true
    }

    async fn poll(
        &self,
        context: &SessionContext,
        executor: &str,
        pending: &Pending,
        scope: &ScopeBinding,
        until: Instant,
    ) -> Option<String> {
        while Instant::now() < until && context.authorized().await {
            select! {
                _ = self.shutdown.cancelled() => return None,
                _ = sleep(POLL_INTERVAL) => {}
            }
            let request = Envelope::new(
                self.source.clone(),
                EventKind::new("sql.operation.status"),
                json!({"operation_id":pending.operation_id,"include_approval":true}),
            )
            .with_target(ConnectorId::new(executor));
            let proof = self.authority.bind(&self.ingress, &request).ok()?;
            let result = select! {
                _ = self.shutdown.cancelled() => return None,
                result = self.bus.publish_and_await_response(
                    request.with_context(proof), STATUS_TIMEOUT,
                ) => result,
            };
            let Ok(reply) = result else {
                continue;
            };
            if reply.source.as_str() != executor
                || reply.kind.as_str() != "sql.operation.status.result"
            {
                continue;
            }
            let Some(status) = reply
                .payload_as::<Value>()
                .and_then(|body| verified_status(body, pending, scope))
            else {
                continue;
            };
            let conclusion = match status {
                Status::Pending | Status::Claimed | Status::Unknown => continue,
                Status::Expired | Status::Cancelled => return None,
                Status::Committed => "The owner approved it and the executor committed it.",
                Status::Rejected => "The owner declined it. The executor did not perform it.",
                Status::RolledBack => "The owner approved it, but the executor rolled it back.",
            };
            return Some(format!(
                "SQL operation {} on connector {executor}. {conclusion} Continue the remaining work in this conversation. Do not dispatch this operation again. Use sql.operation.status if you need the recorded outcome.",
                pending.operation_id
            ));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use chrono::Utc;
    use octo_approval::{Access, Authority, Origin, ScopeBinding};
    use octo_core::{
        control::CancellationToken, ConnectorId, Envelope, EventBus, EventKind, Filter,
        InProcessBus, SubscribeOptions,
    };
    use serde_json::{json, Value};
    use tokio::{spawn, time::sleep, time::timeout};

    use super::{verified_status, NativeApprovalWatch, Pending, Status};
    use crate::confirmations::tests::fixture;

    #[test]
    fn only_the_exact_executor_receipt_scope_and_operation_match() {
        let pending = Pending {
            operation_id: "test-operation".into(),
            operation_hash: "a".repeat(64),
            expires_at: 0,
        };
        let scope = ScopeBinding::new("account/example", "session-one").unwrap();
        let envelope = json!({
                "status": "committed",
                "operation_id": pending.operation_id,
                "operation_hash": pending.operation_hash,
                "origin_scope": scope,
        });
        assert_eq!(
            verified_status(&envelope, &pending, &scope),
            Some(Status::Committed)
        );
        let other = ScopeBinding::new("account/example", "session-two").unwrap();
        assert_eq!(verified_status(&envelope, &pending, &other), None);
        let mut spoof = envelope;
        spoof["operation_hash"] = json!("wrong");
        assert_eq!(verified_status(&spoof, &pending, &scope), None);
    }
    #[tokio::test]
    async fn delayed_approval_queries_only_status_and_schedules_the_original_session_once() {
        let (_directory, service, session) = fixture().await;
        let authority = Authority::new(Duration::from_secs(30), 32)
            .with_scope_validator(service.scope_registry());
        let original = authority.issue(
            Origin {
                principal: "web:user:person".into(),
                connector: "web".into(),
                conversation: "user:person".into(),
                private_destination: "user:person".into(),
                may_approve: true,
            },
            Access::owner(),
        );
        let scope = service.scope_registry().binding(&session).unwrap().unwrap();
        let ingress = authority.bind_scope(&original, scope.clone()).unwrap();
        let bus = Arc::new(InProcessBus::new(32));
        let mut target = bus
            .subscribe(
                Filter::by_target(ConnectorId::new("sql")),
                SubscribeOptions::default(),
            )
            .await
            .unwrap();
        let shutdown = CancellationToken::new();
        let watch = NativeApprovalWatch {
            guard: service.confirmations().clone(),
            ingress,
            authority: authority.clone(),
            bus: bus.clone(),
            source: ConnectorId::new("agent"),
            shutdown: shutdown.clone(),
            targets: vec!["sql".into()],
        };
        let operation_hash = "a".repeat(64);
        let result = json!({
            "kind": "sql.execute.result",
            "result": {
                "status": "approval_required",
                "operation_id": "operation-one",
                "operation_hash": operation_hash,
                "expires_at": Utc::now().timestamp() + 30
            }
        });
        assert!(watch.observe(&session, "sql".into(), &result));
        assert!(watch.observe(&session, "sql".into(), &result));
        assert!(watch.guard.native.deliveries().is_empty());

        let native = spawn(async move {
            for state in ["unknown", "committed"] {
                let request = target.next().await.unwrap();
                assert_eq!(request.kind.as_str(), "sql.operation.status");
                assert_eq!(
                    request.payload_as::<Value>().unwrap(),
                    &json!({
                        "operation_id": "operation-one", "include_approval": true
                    })
                );
                assert_eq!(
                    authority.consume(&request).unwrap().scope_binding.as_ref(),
                    Some(&scope)
                );
                bus.publish(
                    Envelope::new(
                        ConnectorId::new("sql"),
                        EventKind::new("sql.operation.status.result"),
                        json!({
                            "status": state,
                            "operation_id": "operation-one",
                            "operation_hash": operation_hash,
                            "origin_scope": scope,
                        }),
                    )
                    .with_correlation(request.id),
                )
                .await
                .unwrap();
            }
        });

        let (id, text, context, _) = timeout(Duration::from_secs(8), async {
            loop {
                if let Some(item) = watch.guard.native.deliveries().pop() {
                    break item;
                }
                sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(context.session_id(), session.session_id());
        assert!(text.contains("executor committed it"));
        assert!(watch.guard.native.schedule(&id, || {}));
        assert!(!watch
            .guard
            .native
            .schedule(&id, || panic!("duplicate continuation")));
        assert!(watch.guard.native.deliveries().is_empty());
        native.await.unwrap();
        shutdown.cancel();
    }
}

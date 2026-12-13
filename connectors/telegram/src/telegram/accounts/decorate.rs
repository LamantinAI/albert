use albert_core::sessions::SessionContext;
use octo_connector_telegram::{IngressDecision, Role};
use octo_core::Envelope;

use super::{role, AccountInput};

pub(in crate::telegram) fn decorate(mut envelope: Envelope, input: &AccountInput) -> Envelope {
    if let Some(context) = envelope.context.get::<SessionContext>().cloned() {
        let context = if input.full_access_group {
            match &input.grant {
                Some(grant) => context.with_account(grant.clone()).with_full_access_group(),
                None => context.with_full_access_group(),
            }
        } else {
            match &input.grant {
                Some(grant) => context.with_account(grant.clone()),
                None => context.without_tools(),
            }
        };
        envelope = envelope.with_context(context);
    }
    envelope.tags.remove("acl_admin");
    let effective_role = if input.full_access_group {
        Role::Owner
    } else {
        input.grant.as_ref().map(role).unwrap_or(Role::Guest)
    };
    if let Some(metadata) = envelope.channel_metadata.as_mut() {
        metadata.tags.remove("acl_admin");
        if input.addressed {
            metadata.tags.insert("addressed".into(), "true".into());
        }
        metadata
            .tags
            .insert("role".into(), effective_role.as_str().into());
    }
    if input.addressed {
        envelope.tags.insert("addressed".into(), "true".into());
    }
    envelope
}

pub(in crate::telegram) fn decorate_decision(
    decision: IngressDecision,
    input: &AccountInput,
) -> IngressDecision {
    match decision {
        IngressDecision::Accept { envelope, scope } => IngressDecision::Accept {
            envelope: decorate(envelope, input),
            scope,
        },
        IngressDecision::Control {
            notice,
            scope,
            post_events,
            cleanup,
        } => IngressDecision::Control {
            notice,
            scope,
            post_events: post_events
                .into_iter()
                .map(|event| decorate(event, input))
                .collect(),
            cleanup,
        },
        other => other,
    }
}

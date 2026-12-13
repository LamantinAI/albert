use crate::cogitator::outcome::AgentOutcome;
use std::sync::Arc;

use octo_approval::Ingress;
use octo_core::{CogitatorContext, Envelope};
use rig::completion::Message;
use tokio::sync::Mutex;
use tracing::{info, warn};

use super::{
    super::action_context, super::channel_of, super::incoming_context, super::now_rfc3339,
    super::retention::temporary, super::scratchpad_scope, super::with_action_log,
    super::AlbertCogitator, ChannelState,
};
use crate::{
    cogitator::messaging::LogicalWork, cogitator::session_runtime::FrozenActions,
    composer::PreparedSkills, history::assistant_turn, history::journal_messages,
    history::tool_trace, messaging::store::ReportAdmission, sessions::SessionContext,
    status::StatusFeed,
};

impl AlbertCogitator {
    pub(super) async fn run_turn(
        self: &Arc<Self>,
        incoming: Arc<Envelope>,
        voice: Option<String>,
        mut prompt: Message,
        mut history: Vec<Message>,
        owner: bool,
        ctx: &CogitatorContext,
        scope: &str,
        feed: StatusFeed,
        state: Arc<Mutex<ChannelState>>,
    ) {
        let channel = channel_of(&incoming);
        self.emit_typing_for(&incoming, ctx).await;
        // Operation status is independent of optional reasoning/tool streaming.
        let progress = self
            .scope_feed(
                &incoming,
                StatusFeed::new(
                    ctx.bus(),
                    self.self_source.clone(),
                    incoming.source.clone(),
                    incoming.channel.clone(),
                ),
            )
            .await
            .share_presentation(&feed);
        if self.session_history.is_none() {
            match self.compact_history(&channel, false, true, &progress).await {
                Ok(true) => match self.visible_snapshot(&channel).await {
                    Ok((mut messages, revision)) => {
                        messages.pop();
                        history = messages;
                        let mut locked = state.lock().await;
                        if let Some(active) = locked.active.as_mut().filter(|a| a.scope == scope) {
                            active.compact_id = revision;
                            active.messages = history.clone();
                            active.messages.push(prompt.clone());
                        }
                    }
                    Err(error) => {
                        self.finish_context_reply(&incoming, error, ctx, scope, &state)
                            .await;
                        return;
                    }
                },
                Ok(false) => {}
                Err(error) => {
                    self.finish_context_reply(&incoming, error, ctx, scope, &state)
                        .await;
                    return;
                }
            }
        }
        if let Err(error) = self
            .compact_frozen_input(&incoming, &mut history, &prompt, scope, &state, &progress)
            .await
        {
            self.finish_context_reply(&incoming, error, ctx, scope, &state)
                .await;
            return;
        }
        let session = incoming.context.get::<SessionContext>().cloned();
        let restricted = session.as_ref().is_some_and(SessionContext::chat_only);
        let group = session
            .as_ref()
            .is_some_and(|session| !session.is_private());
        let trusted_group = session
            .as_ref()
            .is_some_and(SessionContext::is_full_access_group);
        let public_group = group && !trusted_group;
        let public = restricted || public_group;
        let active = if public {
            String::new()
        } else {
            self.active_reminders(ctx, session.as_ref()).await
        };
        let pad = if public_group {
            String::new()
        } else {
            self.scratchpad.render_scoped(&scratchpad_scope(
                &Self::logical_conversation(&channel, Some(incoming.source.as_str())),
                owner,
            ))
        };
        let stored = if public_group {
            Vec::new()
        } else if let Some(actions) = incoming.context.get::<FrozenActions>() {
            actions.0.clone()
        } else {
            self.visible_turns(&channel).await.unwrap_or_default()
        };
        let soul = if public_group && !restricted {
            "You are Albert, a helpful assistant in a shared group. Reply in the user's language. Tools reflect this actor's verified permissions. Keep private account history, credentials and unrelated work confidential. Discover connector contracts before use.".into()
        } else if public {
            "You are Albert, a helpful assistant. Reply in the user's language. Use only this conversation and its scoped scratchpad; you have no global memory, filesystem or connector access.".into()
        } else {
            self.prompt.base()
        };
        let skills = if public {
            String::new()
        } else {
            self.skills.catalog()
        };
        let preamble = format!(
            "{}\n\n{}\n\nCurrent time: {}\n\n{}\n\n{}\n\n{}{}",
            soul,
            incoming_context(&incoming, &channel),
            now_rfc3339(&self.config.timezone),
            active,
            pad,
            skills,
            action_context(&stored)
        );
        let hearing_error = if let Some(path) = voice {
            match self.hear(&incoming, &path, ctx, scope, &feed).await {
                Ok(text) => {
                    history.push(prompt.clone());
                    history.extend(journal_messages(&feed.snapshot()));
                    prompt = Message::user(
                        incoming
                            .context
                            .get::<PreparedSkills>()
                            .filter(|skills| !skills.is_empty())
                            .map(|skills| skills.seed(&text))
                            .unwrap_or(text),
                    );
                    None
                }
                Err(error) => Some(error),
            }
        } else {
            None
        };
        let (outcome, restart) = if let Some(error) = hearing_error {
            (AgentOutcome::Failed(error), None)
        } else {
            self.run_agent_scoped(
                ctx,
                &channel,
                &preamble,
                prompt,
                history,
                Some(incoming.source.clone()),
                owner,
                feed.clone(),
                Some(scope),
                incoming.context.get::<Ingress>().cloned(),
                session,
                incoming
                    .context
                    .get::<LogicalWork>()
                    .map(|work| work.0.clone()),
            )
            .await
        };

        let waiting = matches!(&outcome, AgentOutcome::AwaitingConfirmation(_));
        let failed = matches!(&outcome, AgentOutcome::Failed(_));
        let answer = outcome.into_text();

        // Reply commit and accepting a newer input cannot interleave. If the new
        // input won, this task has been aborted while waiting for the gate.
        let mut locked = state.lock().await;
        if !locked
            .active
            .as_ref()
            .is_some_and(|active| active.scope == scope)
        {
            return;
        }
        // A failed End keeps the existing volatile evidence fenced in RAM.
        // Only the trusted successful-close event purges this slot and feed.
        if let Some(session) = incoming.context.get::<SessionContext>() {
            if !session.authorized().await {
                let records = tool_trace(&feed.checkpoint()).into_iter().collect();
                if let Err(error) = self
                    .append_host(&channel, scope, "revoked-checkpoint", records)
                    .await
                {
                    warn!(%error, "could not retain revoked attempt tool evidence");
                }
                self.end_feedback(&incoming, ctx).await;
                locked.active = None;
                return;
            }
        }
        if incoming
            .context
            .get::<SessionContext>()
            .is_some_and(|session| !session.is_live())
        {
            self.end_feedback(&incoming, ctx).await;
            return;
        }
        let checkpoint = feed.checkpoint();
        let mut records: Vec<_> = tool_trace(&checkpoint).into_iter().collect();
        records.push(assistant_turn(with_action_log(
            &answer,
            &feed.drain_actions(),
        )));
        if waiting {
            match self
                .append_host_records(&channel, scope, "confirmation-wait", records)
                .await
            {
                Ok(ids) => {
                    locked.last_outcome = Some("waiting".into());
                    feed.text_commit(&ids).await;
                    feed.progress_phase("Awaiting confirmation").await;
                    self.emit_reply(&incoming, answer, ctx).await;
                    if let Some(service) = &self.session_service {
                        service.credentials().finish_origin(scope);
                        service.confirmations().finish_origin(scope);
                    }
                }
                Err(error) => {
                    locked.last_outcome = Some("failed".into());
                    warn!(%error,"could not record confirmation wait");
                    if let Some(service) = &self.session_service {
                        service.confirmations().cancel_origin(scope);
                    }
                    self.emit_reply(&incoming,"I could not record the confirmation request. It was cancelled; no continuation will run.".into(),ctx).await;
                }
            }
            locked.active = None;
            return;
        }
        let report = self
            .commit_native_report(&incoming, scope, records, &answer, ctx)
            .await;
        if let Err(error) = &report {
            locked.last_outcome = Some("failed".into());
            warn!(%error, "failed to save completed turn");
            self.emit_reply(&incoming, "I couldn't record the completed turn. Check the recorded tool outcomes before retrying actions.".into(), ctx).await;
            locked.active = None;
            return;
        }
        if temporary(incoming.context.get::<SessionContext>()) {
            info!(%channel, "temporary response completed");
        } else {
            info!("→ {answer}");
        }
        let (admission, records) = report.expect("successful commit checked above");
        feed.text_commit(&records).await;
        let answer = match admission {
            Some(ReportAdmission::Queued(message)) => format!("Final result recorded and queued for the selected destination. Message {}. Physical delivery is not yet confirmed.", message.as_str()),
            Some(ReportAdmission::Failed { code, .. }) => format!("{answer}\n\nReport delivery could not be queued ({code}); the result remains recorded in this session."),
            _ => answer,
        };
        self.emit_reply(&incoming, answer, ctx).await;
        if let Some(service) = &self.session_service {
            service.credentials().finish_origin(scope);
            service.confirmations().finish_origin(scope);
        }
        locked.last_outcome = Some(if failed { "failed" } else { "completed" }.into());
        locked.active = None;
        drop(locked);
        self.schedule_title(&incoming, ctx);
        if let Some(target) = restart {
            self.apply_restart(target, ctx).await;
        }
    }
}

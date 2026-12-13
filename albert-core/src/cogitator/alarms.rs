use std::{sync::Arc, time::Duration};

use octo_core::{ChannelId, CogitatorContext, ConnectorId, Envelope};
use octo_rig::carry_out_restart;
use rig::completion::Message;
use serde_json::Value;
use tokio::time::sleep;
use tracing::{info, warn};

use super::{
    action_context, now_rfc3339, with_action_log, AlbertCogitator, ROUTINE_MEMORY_REFLECTION,
    SCHEDULER_ID,
};
use crate::status::StatusFeed;

impl AlbertCogitator {
    /// Perform a restart the model requested this turn. The `restart` tool only records
    /// the target; firing it mid-turn would wind connectors down before the reply is
    /// sent (the reply would be lost). We wait until the reply has been emitted, give it
    /// a short grace to flush to the channel, then publish the control signal.
    pub(super) async fn apply_restart(&self, target: String, ctx: &CogitatorContext) {
        info!(target = %target, "restart requested — flushing reply, then carrying it out");
        sleep(Duration::from_millis(1500)).await;
        if let Err(e) = carry_out_restart(&ctx.bus(), &self.self_source, &target).await {
            warn!(error = %e, target = %target, "failed to publish restart control signal");
        }
    }

    /// An alarm fired → a system routine (silent) or a user reminder (message).
    pub(super) async fn on_alarm(
        self: &Arc<Self>,
        incoming: Arc<Envelope>,
        ctx: &CogitatorContext,
    ) {
        if self.session_service.is_some() && incoming.source.as_str() != SCHEDULER_ID {
            warn!("untrusted alarm source rejected");
            return;
        }
        let payload = incoming
            .payload_as::<Value>()
            .cloned()
            .unwrap_or(Value::Null);
        // System routine (self-care, e.g. memory reflection) — internal, no user message.
        if let Some(routine) = payload.get("routine").and_then(Value::as_str) {
            self.run_routine(routine, ctx).await;
            return;
        }
        if self.session_service.is_some() {
            self.on_session_alarm(incoming, ctx).await;
            return;
        }
        let task = payload
            .get("task")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let channel = payload
            .get("channel")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let reply_via = payload
            .get("reply_via")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let alarm_id = incoming.tags.get("alarm_id").cloned().unwrap_or_default();

        let (Some(channel), Some(reply_via)) = (channel, reply_via) else {
            warn!(
                alarm_id,
                "alarm.fired without channel/reply_via; cannot remind"
            );
            return;
        };
        info!(alarm_id, %task, channel, "reminder due");

        let Ok(turns) = self.visible_turns(&channel).await else {
            return;
        };
        let Ok(history) = self.visible_history(&channel).await else {
            return;
        };
        let base = self.prompt.base();
        let preamble = format!(
            "{base}\n\nAn internal reminder alarm just fired (alarm_id={alarm_id}) for the \
             memory task \"{task}\". Recall its details from memory if useful, then write a short, \
             friendly reminder to the user and ask them to tell you when it's done (so it can stop \
             repeating). Do NOT schedule anything now.\n\nCurrent time: {}{}",
            now_rfc3339(&self.config.timezone),
            action_context(&turns),
        );
        let prompt = Message::user(format!(
            "Reminder due for \"{task}\". Write the reminder message to the user."
        ));
        let target = ConnectorId::new(reply_via);
        self.emit_typing(target.clone(), Some(ChannelId::new(channel.clone())), ctx)
            .await;
        let feed = self.feed(ctx, target.clone(), Some(ChannelId::new(channel.clone())));
        let (answer, _) = self
            .run_agent(
                ctx,
                &channel,
                &preamble,
                prompt,
                history,
                Some(target.clone()),
                false,
                feed.clone(),
                None,
            )
            .await;

        self.emit_text(
            target,
            Some(ChannelId::new(channel.clone())),
            answer.clone(),
            None,
            None,
            ctx,
        )
        .await;
        self.record(
            &channel,
            format!("(reminder fired: {task})"),
            with_action_log(&answer, &feed.drain_actions()),
        )
        .await;
    }

    /// A system routine fired — internal self-care, no user message.
    pub(super) async fn run_routine(self: &Arc<Self>, routine: &str, ctx: &CogitatorContext) {
        match routine {
            ROUTINE_MEMORY_REFLECTION => {
                info!("running memory-reflection routine");
                let base = self.prompt.base();
                let preamble =
                    memory_reflection_preamble(&base, &now_rfc3339(&self.config.timezone));
                let prompt = Message::user("Run your memory reflection pass now.");
                let (out, _) = self
                    .run_agent(
                        ctx,
                        "system/reflection",
                        &preamble,
                        prompt,
                        Vec::new(),
                        None,
                        false,
                        StatusFeed::silent(),
                        None,
                    )
                    .await;
                info!(summary = %out, "memory-reflection routine done");
            }
            other => warn!(routine = other, "unknown routine; ignored"),
        }
    }
}

fn memory_reflection_preamble(base: &str, now: &str) -> String {
    format!(
        "{base}\n\nPERIODIC MEMORY REFLECTION — internal background maintenance (no message will \
         be sent to the user). Follow these rules:\n\
         1. Call kaeru_reflect WITHOUT a cursor on the first call to inspect the maintenance \
         work-list. Only pass cursor when copying continuation.next_arguments verbatim from the \
         immediately preceding read; never pass an empty, null, or guessed cursor, and never reuse \
         a cursor after any write (writes invalidate open cursors — finish reading first or start \
         a fresh call without cursor).\n\
         2. If a tool result is offloaded (offloaded: true), inspect it with the artifact tool \
         (action=\"read\" or action=\"search\" using the returned artifact_id) instead of \
         re-calling kaeru_reflect.\n\
         3. Apply safe maintenance updates with kaeru_relate, kaeru_review, and kaeru_synthesise. \
         Preserve source evidence and request explicit destructive approval before pruning data.\n\
         4. Always finish with a short 1-2 line plain-text summary for the internal log (what was \
         checked/updated, or \"No maintenance changes needed.\") — never return an empty \
         response.\n\nCurrent time: {now}",
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rig::completion::Message;
    use tokio::time::timeout;

    use super::memory_reflection_preamble;
    use crate::{cogitator::provider_fixture::setup, status::StatusFeed};

    #[test]
    fn memory_reflection_preamble_covers_cursor_artifacts_and_non_empty_summary() {
        let preamble = memory_reflection_preamble("Base prompt.", "2026-01-01T00:00:00Z");
        assert!(preamble.contains("WITHOUT a cursor on the first call"));
        assert!(preamble.contains("artifact tool"));
        assert!(preamble.contains("1-2 line plain-text summary"));
        assert!(preamble.contains("never return an empty response"));
        assert!(!preamble.contains("work silently"));
    }

    #[tokio::test]
    async fn silent_reflection_succeeds_when_model_runs_tools_and_omits_final_text() {
        let (agent, ctx, server) = setup("reflection-empty-after-tools").await;
        let feed = StatusFeed::silent();
        let (answer, _) = timeout(
            Duration::from_secs(5),
            agent.run_agent(
                &ctx,
                "system/reflection",
                &memory_reflection_preamble("test", "2026-01-01T00:00:00Z"),
                Message::user("Run your memory reflection pass now."),
                Vec::new(),
                None,
                false,
                feed.clone(),
                None,
            ),
        )
        .await
        .unwrap();
        assert_eq!(feed.tool_call_count(), 1);
        assert!(
            answer.contains("Completed silently after 1 tool call(s)."),
            "unexpected answer: {answer}"
        );
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        // The first tool call passed `cursor: ""`, which must have been sanitized
        // so kaeru_reflect returned state=ok rather than a validation/cursor error.
        let tool_reply = requests[1]["messages"].to_string();
        assert!(
            tool_reply.contains("\\\"state\\\":\\\"ok\\\"")
                || tool_reply.contains("\"state\":\"ok\""),
            "{tool_reply}"
        );
    }

    #[tokio::test]
    async fn silent_reflection_still_falls_back_on_empty_answer_before_any_tool_call() {
        let (agent, ctx, server) = setup("empty").await;
        let (answer, _) = timeout(
            Duration::from_secs(5),
            agent.run_agent(
                &ctx,
                "system/reflection",
                &memory_reflection_preamble("test", "2026-01-01T00:00:00Z"),
                Message::user("Run your memory reflection pass now."),
                Vec::new(),
                None,
                false,
                StatusFeed::silent(),
                None,
            ),
        )
        .await
        .unwrap();
        assert_eq!(answer, "answer from healthy");
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }
}

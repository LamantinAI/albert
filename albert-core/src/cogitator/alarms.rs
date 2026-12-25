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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AlarmMode {
    Reminder,
    Task,
}

pub(super) fn parse_alarm_mode(payload: &Value) -> AlarmMode {
    match payload.get("mode") {
        None | Some(Value::Null) => AlarmMode::Reminder,
        Some(Value::String(mode)) => match mode.as_str() {
            "reminder" => AlarmMode::Reminder,
            "task" => AlarmMode::Task,
            _ => {
                warn!("unknown alarm mode; defaulting to reminder");
                AlarmMode::Reminder
            }
        },
        Some(_) => {
            warn!("invalid alarm mode; defaulting to reminder");
            AlarmMode::Reminder
        }
    }
}

pub(super) fn session_alarm_prompt(mode: AlarmMode, task: &str) -> String {
    match mode {
        AlarmMode::Reminder => format!(
            "Reminder due for {task:?}. Write a short reminder. Do not schedule another reminder."
        ),
        AlarmMode::Task => format!(
            "Scheduled task due: {task}. Execute this task now using your available tools and \
             send the finished result directly to the user. Do not just write a reminder asking \
             the user to do it, and do not schedule another alarm unless the task explicitly \
             asks for one. If a required source or tool fails, report the failure honestly."
        ),
    }
}

fn non_session_alarm_preamble(
    mode: AlarmMode,
    base: &str,
    alarm_id: &str,
    task: &str,
    now: &str,
    actions: &str,
) -> String {
    match mode {
        AlarmMode::Reminder => format!(
            "{base}\n\nAn internal reminder alarm just fired (alarm_id={alarm_id}) for the \
             memory task \"{task}\". Recall its details from memory if useful, then write a short, \
             friendly reminder to the user and ask them to tell you when it's done (so it can stop \
             repeating). Do NOT schedule anything now.\n\nCurrent time: {now}{actions}",
        ),
        AlarmMode::Task => format!(
            "{base}\n\nA scheduled autonomous task alarm just fired (alarm_id={alarm_id}) for \
             \"{task}\". Recall any relevant details from memory if useful, execute the task now \
             using your available tools, and send the finished result directly to the user. Do \
             not just write a reminder asking the user to do it, and do not schedule another \
             alarm unless the task explicitly asks for one. If a required source or tool fails, \
             report the failure honestly.\n\nCurrent time: {now}{actions}",
        ),
    }
}

fn non_session_alarm_prompt(mode: AlarmMode, task: &str) -> String {
    match mode {
        AlarmMode::Reminder => {
            format!("Reminder due for \"{task}\". Write the reminder message to the user.")
        }
        AlarmMode::Task => format!(
            "Scheduled task due: {task}. Execute this task now using your available tools and \
             send the finished result directly to the user."
        ),
    }
}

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

    /// An alarm fired -> a system routine (silent), a user reminder, or a scheduled task.
    pub(super) async fn on_alarm(
        self: &Arc<Self>,
        incoming: Arc<Envelope>,
        ctx: &CogitatorContext,
    ) {
        if incoming.source.as_str() != SCHEDULER_ID {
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
        let mode = parse_alarm_mode(&payload);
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
        info!(?mode, "scheduled alarm due");

        let Ok(turns) = self.visible_turns(&channel).await else {
            return;
        };
        let Ok(history) = self.visible_history(&channel).await else {
            return;
        };
        let base = self.prompt.base();
        let now = now_rfc3339(&self.config.timezone);
        let actions = action_context(&turns);
        let preamble = non_session_alarm_preamble(mode, &base, &alarm_id, &task, &now, &actions);
        let prompt = Message::user(non_session_alarm_prompt(mode, &task));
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
        let label = match mode {
            AlarmMode::Reminder => format!("(reminder fired: {task})"),
            AlarmMode::Task => format!("(scheduled task fired: {task})"),
        };
        self.record(
            &channel,
            label,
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
                let (_summary, _) = self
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
                info!("memory-reflection routine returned");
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
    use serde_json::json;
    use tokio::time::timeout;

    use super::{
        memory_reflection_preamble, non_session_alarm_preamble, non_session_alarm_prompt,
        parse_alarm_mode, session_alarm_prompt, AlarmMode,
    };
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

    #[test]
    fn alarm_mode_defaults_to_reminder_and_accepts_task() {
        assert_eq!(
            parse_alarm_mode(&json!({"task": "standup"})),
            AlarmMode::Reminder
        );
        assert_eq!(
            parse_alarm_mode(&json!({"task": "standup", "mode": null})),
            AlarmMode::Reminder
        );
        assert_eq!(
            parse_alarm_mode(&json!({"task": "standup", "mode": "reminder"})),
            AlarmMode::Reminder
        );
        assert_eq!(
            parse_alarm_mode(&json!({"task": "check status page", "mode": "task"})),
            AlarmMode::Task
        );
        assert_eq!(
            parse_alarm_mode(&json!({"task": "standup", "mode": "unknown"})),
            AlarmMode::Reminder
        );
        assert_eq!(
            parse_alarm_mode(&json!({"task": "standup", "mode": 42})),
            AlarmMode::Reminder
        );
    }

    #[test]
    fn session_alarm_prompts_distinguish_reminder_from_autonomous_task() {
        let reminder = session_alarm_prompt(AlarmMode::Reminder, "take medicine");
        assert_eq!(
            reminder,
            "Reminder due for \"take medicine\". Write a short reminder. Do not schedule another reminder."
        );

        let task = session_alarm_prompt(AlarmMode::Task, "fetch daily weather summary");
        assert!(task.starts_with("Scheduled task due: fetch daily weather summary."));
        assert!(task.contains("available tools"));
        assert!(task.contains("send the finished result directly to the user"));
        assert!(task.contains("Do not just write a reminder"));
        assert!(task.contains("report the failure honestly"));
    }

    #[test]
    fn non_session_alarm_prompts_keep_reminder_compat_and_support_task_mode() {
        let reminder_preamble = non_session_alarm_preamble(
            AlarmMode::Reminder,
            "BASE",
            "a-1",
            "water plants",
            "2026-10-10T09:00:00Z",
            "",
        );
        assert!(reminder_preamble.contains("internal reminder alarm just fired"));
        assert!(reminder_preamble.contains("write a short, friendly reminder"));
        assert_eq!(
            non_session_alarm_prompt(AlarmMode::Reminder, "water plants"),
            "Reminder due for \"water plants\". Write the reminder message to the user."
        );

        let task_preamble = non_session_alarm_preamble(
            AlarmMode::Task,
            "BASE",
            "a-2",
            "check RSS feed and summarize updates",
            "2026-10-10T09:00:00Z",
            "",
        );
        assert!(task_preamble.contains("scheduled autonomous task alarm just fired"));
        assert!(task_preamble.contains("execute the task now using your available tools"));
        assert!(task_preamble.contains("report the failure honestly"));

        let task_prompt =
            non_session_alarm_prompt(AlarmMode::Task, "check RSS feed and summarize updates");
        assert!(
            task_prompt.starts_with("Scheduled task due: check RSS feed and summarize updates.")
        );
        assert!(task_prompt.contains("available tools"));
    }
}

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
            other => {
                warn!(mode = other, "unknown alarm mode; defaulting to reminder");
                AlarmMode::Reminder
            }
        },
        Some(other) => {
            warn!(mode = %other, "invalid alarm mode; defaulting to reminder");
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
        info!(alarm_id, %task, channel, ?mode, "scheduled alarm due");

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
                let preamble = format!(
                    "{base}\n\nPERIODIC MEMORY REFLECTION — internal maintenance, NO user \
                     message. Call kaeru_reflect for the maintenance work-list, then use kaeru_relate, \
                     kaeru_review and kaeru_synthesise for the proposed changes. Preserve source \
                     evidence and request explicit destructive approval before pruning data. Keep it \
                     brief and work silently.\n\nCurrent time: {}",
                    now_rfc3339(&self.config.timezone),
                );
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        non_session_alarm_preamble, non_session_alarm_prompt, parse_alarm_mode,
        session_alarm_prompt, AlarmMode,
    };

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

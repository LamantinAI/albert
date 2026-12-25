use std::{
    fs::{create_dir_all, write},
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use octo_core::{
    ChannelMetadata, CogitatorContext, ConnectorCapabilities, ConnectorId, ConnectorInfo, EventKind,
};
use rig::completion::Message;
use serde_json::{from_value, json, Value};
use sqlx::query;
use tokio::time::{sleep, timeout};

use crate::{
    accounts::AccountGrant,
    cogitator::testing::sessions::{message, reply, Fixture},
    history::{tool_trace, HistoryStore},
    prompt::PromptFiles,
    service::session::web::WebActor,
    sessions::{
        actor::ActorToolPolicy, settings::SessionSettings, Admission, ExternalIdentity, ReplyRoute,
        SessionContext, UserId,
    },
    skills::SkillStore,
    subagents::{Args, SubagentTool},
};

async fn account(fixture: &Fixture) -> (SessionContext, AccountGrant) {
    let private = fixture.context("telegram", "7", "7").await;
    query("INSERT INTO albert_login_accounts(id,username,password_hash,role,canonical_user_id,must_change_password) VALUES ('account','fixture','unused','owner','test-owner',0)")
        .execute(fixture.service.database().pool()).await.unwrap();
    let accounts = fixture.service.accounts();
    accounts
        .register_bot("telegram", 99, "fixture_bot")
        .await
        .unwrap();
    let token = accounts.issue("account", "telegram").await.unwrap();
    let grant = accounts
        .login("telegram", 99, 7, 7, &token.token)
        .await
        .unwrap();
    (private.with_account(grant.clone()), grant)
}

#[tokio::test]
async fn native_logout_stops_its_root_and_child_but_preserves_independent_web_work() {
    let mut fixture = Fixture::with_model("account-hold").await;
    let mut connectors = fixture.ctx.connectors().to_vec();
    connectors.push(ConnectorInfo {
        id: ConnectorId::new("web"),
        capabilities: ConnectorCapabilities {
            event_kinds_emit: vec![EventKind::new("chat.message")],
            ..Default::default()
        },
    });
    fixture.ctx =
        CogitatorContext::new(fixture.ctx.shutdown.clone(), fixture.ctx.bus(), connectors);
    let (native, _) = account(&fixture).await;
    let incoming = Arc::new(
        (*message("telegram", "7", "7", "Native task", false, true))
            .clone()
            .with_context(native.clone()),
    );
    fixture.host.clone().handle(incoming, &fixture.ctx).await;
    fixture.request_count(1).await;
    let conversation = ("session".into(), native.root_history_key());
    let child_tool = SubagentTool::new(
        Arc::downgrade(&fixture.host),
        fixture.ctx.clone(),
        conversation.clone(),
        "native-parent".into(),
        true,
    )
    .with_session(Some(native.clone()));
    let task = from_value(
        json!({"task":"Wait for a fact","models":["account-hold"],"connectors":[],"tools":[]}),
    )
    .unwrap();
    let spawned = fixture
        .host
        .subagent_command(&child_tool, Args::Spawn { task })
        .await
        .unwrap();
    let run = fixture
        .host
        .children
        .get(spawned["run_id"].as_str().unwrap(), &conversation, true)
        .unwrap();
    fixture.request_count(2).await;

    query("INSERT INTO albert_identity_bindings VALUES ('web','account','test-owner')")
        .execute(fixture.service.database().pool())
        .await
        .unwrap();
    let actor = WebActor {
        account_id: "account".into(),
        user_id: UserId::parse("test-owner").unwrap(),
        tools: ActorToolPolicy::ExistingHost,
    };
    let web_session = fixture
        .service
        .web_create(&actor, "Independent web task", false)
        .await
        .unwrap();
    let web_grant = fixture.service.accounts().account("account").await.unwrap();
    let web = fixture
        .service
        .web_context(&actor, &web_session.id)
        .await
        .unwrap()
        .with_account(web_grant.clone());
    let incoming = Arc::new(
        (*message(
            "web",
            "account",
            web.reply_route().channel(),
            "Web task",
            false,
            true,
        ))
        .clone()
        .with_context(web.clone()),
    );
    fixture.host.clone().handle(incoming, &fixture.ctx).await;
    fixture.request_count(3).await;

    fixture
        .service
        .accounts()
        .logout("telegram", 99, 7)
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            if fixture
                .host
                .panel_active(native.session_id())
                .await
                .is_none()
                && !run.result.borrow().is_null()
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(!native.is_live());
    assert!(web_grant.valid().await);
    assert!(fixture.host.panel_active(web.session_id()).await.is_some());
    assert!(matches!(
        run.result.borrow()["outcome"]["status"].as_str(),
        Some("cancelled" | "closed")
    ));

    query("UPDATE albert_login_accounts SET disabled=1 WHERE id='account'")
        .execute(fixture.service.database().pool())
        .await
        .unwrap();
    fixture.service.accounts().invalidate_account("account");
    timeout(Duration::from_secs(3), async {
        while fixture.host.panel_active(web.session_id()).await.is_some() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(!web.is_live());
    fixture.host.stop_turns(&fixture.ctx).await;
}

#[tokio::test]
async fn guest_cannot_interrupt_account_work_and_only_receives_public_group_context() {
    let fixture = Fixture::new().await;
    let (_, grant) = account(&fixture).await;
    let route = ReplyRoute::new("telegram", "-42", None).unwrap();
    let owner = fixture
        .service
        .admit(
            Admission::group(
                Some(ExternalIdentity::new("telegram", "7").unwrap()),
                route.clone(),
                "host",
            )
            .unwrap()
            .with_account(grant)
            .unwrap(),
        )
        .await
        .unwrap();
    let hidden = tool_trace(&[Message::user("PRIVATE-TOOL-CHECKPOINT-SENTINEL")]).unwrap();
    fixture
        .router
        .append(&owner.root_history_key(), &[hidden])
        .await
        .unwrap();
    let mut replies = fixture.replies().await;
    let incoming = Arc::new(
        (*message("telegram", "7", "-42", "Owner group task", true, true))
            .clone()
            .with_context(owner.clone()),
    );
    fixture
        .host
        .clone()
        .handle(incoming.clone(), &fixture.ctx)
        .await;
    fixture.request_count(1).await;
    let sequence = fixture.host.turn_seq.load(Ordering::Relaxed);
    let guest = fixture
        .service
        .admit(Admission::group(None, route, "host").unwrap())
        .await
        .unwrap()
        .without_tools();
    let question = Arc::new(
        (*message("telegram", "8", "-42", "Public group question", true, false))
            .clone()
            .with_context(guest),
    );
    fixture
        .host
        .clone()
        .handle(question.clone(), &fixture.ctx)
        .await;
    let busy = reply(&mut replies).await;
    assert_eq!(busy.correlation_id, Some(question.id));
    assert!(busy
        .payload_as::<String>()
        .unwrap()
        .contains("another request"));
    assert_eq!(fixture.host.turn_seq.load(Ordering::Relaxed), sequence);
    let completed = reply(&mut replies).await;
    assert_eq!(completed.correlation_id, Some(incoming.id));
    fixture
        .host
        .clone()
        .handle(question.clone(), &fixture.ctx)
        .await;
    fixture.request_count(2).await;
    let answer = reply(&mut replies).await;
    assert_eq!(answer.correlation_id, Some(question.id));
    let requests = fixture.server.requests.lock().unwrap();
    let guest_request = &requests[1];
    assert!(guest_request
        .get("tools")
        .and_then(|v| v.as_array())
        .is_none_or(|tools| tools.is_empty()));
    assert!(!guest_request["messages"]
        .to_string()
        .contains("PRIVATE-TOOL-CHECKPOINT-SENTINEL"));
    drop(requests);
    fixture.host.stop_turns(&fixture.ctx).await;
}

#[tokio::test]
async fn full_access_group_loads_full_prompt_skills_and_host_tools_while_unlisted_groups_stay_public(
) {
    let mut fixture = Fixture::with_model_and_settings(
        "healthy",
        SessionSettings {
            full_access_groups: vec!["-100".into()],
            ..SessionSettings::default()
        },
    )
    .await;
    let soul_path = fixture._directory.path().join("soul.md");
    let system_path = fixture._directory.path().join("system.md");
    write(&soul_path, "CUSTOM-TRUSTED-SOUL-SENTINEL").unwrap();
    write(&system_path, "CUSTOM-TRUSTED-SYSTEM-SENTINEL").unwrap();
    let skills_dir = fixture._directory.path().join("skills");
    create_dir_all(skills_dir.join("family-helper")).unwrap();
    write(
        skills_dir.join("family-helper").join("SKILL.md"),
        "---\nname: family-helper\ndescription: trusted-skill-sentinel for shared group tasks\n---\nHelp the family.\n",
    )
    .unwrap();
    let host = Arc::get_mut(&mut fixture.host).unwrap();
    host.prompt = PromptFiles::new(soul_path, system_path);
    host.skills = SkillStore::load(skills_dir, 4, 10, &[]);

    let mut replies = fixture.replies().await;

    // Unregistered participant in full-access group -100 gets full prompt, skills, reminders, and host tools.
    let trusted_route = ReplyRoute::new("telegram", "-100", None).unwrap();
    let trusted_guest = fixture
        .service
        .admit(
            Admission::group(
                Some(ExternalIdentity::new("telegram", "8").unwrap()),
                trusted_route.clone(),
                "host",
            )
            .unwrap()
            .with_full_access_group(),
        )
        .await
        .unwrap();
    assert_eq!(trusted_guest.tool_policy(), ActorToolPolicy::ExistingHost);
    assert!(trusted_guest.is_full_access_group());
    let mut trusted_env = (*message("telegram", "8", "-100", "Hello Albert", true, false)).clone();
    trusted_env.channel_metadata = Some(
        ChannelMetadata::default()
            .with_tag("chat_type", "supergroup")
            .with_tag("chat_id", "-100")
            .with_tag("sender_id", "8")
            .with_tag("sender_name", "Alice")
            .with_tag("addressed", "true")
            .with_tag("role", "guest"),
    );
    let trusted_env = Arc::new(trusted_env.with_context(trusted_guest));
    fixture
        .host
        .clone()
        .handle(trusted_env.clone(), &fixture.ctx)
        .await;
    fixture.request_count(1).await;
    let first = reply(&mut replies).await;
    assert_eq!(first.correlation_id, Some(trusted_env.id));

    // Registered AccountRole::User in full-access group -100 also gets ExistingHost, full prompt, and skills.
    let (_, owner_grant) = account(&fixture).await;
    query("UPDATE albert_login_accounts SET role='user' WHERE id='account'")
        .execute(fixture.service.database().pool())
        .await
        .unwrap();
    let user_grant = fixture
        .service
        .accounts()
        .actor("telegram", 99, 7)
        .await
        .unwrap()
        .unwrap();
    let trusted_user = fixture
        .service
        .admit(
            Admission::group(
                Some(ExternalIdentity::new("telegram", "7").unwrap()),
                trusted_route,
                "host",
            )
            .unwrap()
            .with_account(user_grant)
            .unwrap()
            .with_full_access_group(),
        )
        .await
        .unwrap();
    assert_eq!(trusted_user.tool_policy(), ActorToolPolicy::ExistingHost);
    assert!(trusted_user.is_full_access_group());
    let user_env = Arc::new(
        (*message("telegram", "7", "-100", "Check calendar", true, false))
            .clone()
            .with_context(trusted_user),
    );
    fixture
        .host
        .clone()
        .handle(user_env.clone(), &fixture.ctx)
        .await;
    fixture.request_count(2).await;
    let second = reply(&mut replies).await;
    assert_eq!(second.correlation_id, Some(user_env.id));

    // Unlisted group -42 still gets the public prompt (no custom soul/skills) and NoTools for guests.
    let unlisted_route = ReplyRoute::new("telegram", "-42", None).unwrap();
    let unlisted_guest = fixture
        .service
        .admit(Admission::group(None, unlisted_route.clone(), "host").unwrap())
        .await
        .unwrap()
        .without_tools();
    assert!(!unlisted_guest.is_full_access_group());
    let unlisted_env = Arc::new(
        (*message("telegram", "9", "-42", "Hi from public group", true, false))
            .clone()
            .with_context(unlisted_guest),
    );
    fixture
        .host
        .clone()
        .handle(unlisted_env.clone(), &fixture.ctx)
        .await;
    fixture.request_count(3).await;
    let third = reply(&mut replies).await;
    assert_eq!(third.correlation_id, Some(unlisted_env.id));

    // Restore owner role and check unlisted group -42 for owner stays on the shared-group prompt.
    drop(owner_grant);
    query("UPDATE albert_login_accounts SET role='owner' WHERE id='account'")
        .execute(fixture.service.database().pool())
        .await
        .unwrap();
    let owner_grant = fixture
        .service
        .accounts()
        .actor("telegram", 99, 7)
        .await
        .unwrap()
        .unwrap();
    let unlisted_owner = fixture
        .service
        .admit(
            Admission::group(
                Some(ExternalIdentity::new("telegram", "7").unwrap()),
                unlisted_route,
                "host",
            )
            .unwrap()
            .with_account(owner_grant)
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(!unlisted_owner.is_full_access_group());
    let owner_unlisted_env = Arc::new(
        (*message("telegram", "7", "-42", "Owner in regular group", true, true))
            .clone()
            .with_context(unlisted_owner),
    );
    fixture
        .host
        .clone()
        .handle(owner_unlisted_env.clone(), &fixture.ctx)
        .await;
    fixture.request_count(4).await;
    let fourth = reply(&mut replies).await;
    assert_eq!(fourth.correlation_id, Some(owner_unlisted_env.id));

    let requests = fixture.server.requests.lock().unwrap();
    let tool_names = |request: &Value| -> Vec<String> {
        request
            .get("tools")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
            .collect()
    };

    for index in [0usize, 1usize] {
        let req = &requests[index];
        let payload = req["messages"].to_string();
        assert!(
            payload.contains("CUSTOM-TRUSTED-SOUL-SENTINEL"),
            "trusted group request {index} missing full soul.md"
        );
        assert!(
            payload.contains("CUSTOM-TRUSTED-SYSTEM-SENTINEL"),
            "trusted group request {index} missing full system.md"
        );
        assert!(
            payload.contains("trusted-skill-sentinel"),
            "trusted group request {index} missing skills catalog"
        );
        assert!(
            payload.contains("Active reminders"),
            "trusted group request {index} missing active reminders"
        );
        let tools = tool_names(req);
        assert!(
            tools.iter().any(|name| name == "dispatch_to_connector"),
            "trusted group request {index} missing dispatch_to_connector"
        );
        assert!(
            tools.iter().any(|name| name == "skill_apply"),
            "trusted group request {index} missing skill_apply"
        );
        assert!(
            tools.iter().any(|name| name == "get_attachment"),
            "trusted group request {index} missing get_attachment"
        );
    }
    let message_text = |request: &Value| -> String {
        request["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|msg| match &msg["content"] {
                Value::String(text) => vec![text.as_str()],
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect(),
                _ => Vec::new(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let first_text = message_text(&requests[0]);
    assert!(first_text.contains("Alice"));
    assert!(first_text.contains("\"sender_id\":\"8\""));

    let unlisted_guest_req = &requests[2];
    assert!(tool_names(unlisted_guest_req).is_empty());
    let unlisted_guest_messages = unlisted_guest_req["messages"].to_string();
    assert!(!unlisted_guest_messages.contains("CUSTOM-TRUSTED-SOUL-SENTINEL"));
    assert!(!unlisted_guest_messages.contains("trusted-skill-sentinel"));

    let unlisted_owner_req = &requests[3];
    let unlisted_owner_messages = unlisted_owner_req["messages"].to_string();
    assert!(!unlisted_owner_messages.contains("CUSTOM-TRUSTED-SOUL-SENTINEL"));
    assert!(!unlisted_owner_messages.contains("trusted-skill-sentinel"));
    assert!(tool_names(unlisted_owner_req)
        .iter()
        .any(|name| name == "dispatch_to_connector"));

    drop(requests);
    fixture.host.stop_turns(&fixture.ctx).await;
}

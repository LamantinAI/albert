use albert_core::sessions::{actor::ActorToolPolicy, settings::SessionSettings, SessionContext};
use octo_connector_telegram::{
    CommandMenuScope, PreflightDecision, Role, TelegramHostPolicy, VerifiedActor,
};
use octo_core::{ChannelId, ConnectorId, Envelope, EventKind};
use sqlx::{query, query_scalar};
#[path = "common/account_login.rs"]
mod fixture;
use self::fixture::{accepted, admitted, bot, fixture, fixture_with_settings, frame};

#[tokio::test]
async fn login_is_native_secretless_and_selected_conversation_survives_reauthentication() {
    let (_dir, service, policy) = fixture().await;
    assert!(matches!(
        policy.preflight(frame(1, 7, 7, "hello")).await.unwrap(),
        PreflightDecision::Consume { .. }
    ));
    let token = service
        .accounts()
        .issue("account", "telegram")
        .await
        .unwrap();
    let login = frame(2, 7, 7, &format!("/login {}", token.token));
    assert!(matches!(
        policy.preflight(login).await.unwrap(),
        PreflightDecision::Consume {
            delete_message: true,
            ..
        }
    ));
    let original = accepted(admitted(&policy, frame(3, 7, 7, "hello")).await);
    let context = original.context.get::<SessionContext>().unwrap();
    assert_eq!(context.user_id().unwrap().as_str(), "profile");
    assert_eq!(context.tool_policy(), ActorToolPolicy::ExistingHost);
    let selected = service.create_private(context, "Research").await.unwrap();
    assert!(matches!(
        policy.preflight(frame(4, 7, 7, "/logout")).await.unwrap(),
        PreflightDecision::Consume { .. }
    ));
    assert!(!context.is_live());
    assert!(matches!(
        policy.preflight(frame(5, 7, 7, "hello")).await.unwrap(),
        PreflightDecision::Consume { .. }
    ));
    let token = service
        .accounts()
        .issue("account", "telegram")
        .await
        .unwrap();
    policy
        .preflight(frame(6, 7, 7, &format!("/login {}", token.token)))
        .await
        .unwrap();
    let reopened = accepted(admitted(&policy, frame(7, 7, 7, "continue")).await);
    assert_eq!(
        reopened
            .context
            .get::<SessionContext>()
            .unwrap()
            .session_id(),
        selected.session_id()
    );
    let tokens: i64 = query_scalar("SELECT COUNT(*) FROM turns WHERE content LIKE '%albert-tg-%'")
        .fetch_one(service.database().pool())
        .await
        .unwrap();
    assert_eq!(tokens, 0);
}
#[tokio::test]
async fn group_guest_and_registered_actor_policies_follow_current_account() {
    let (_dir, service, policy) = fixture().await;
    let guest = accepted(admitted(&policy, frame(1, 8, -42, "@fixture_bot hello")).await);
    let group = guest.context.get::<SessionContext>().unwrap();
    assert_eq!(group.tool_policy(), ActorToolPolicy::NoTools);
    assert!(!group.is_private());
    assert!(matches!(
        policy
            .preflight(frame(2, 8, -42, "unaddressed"))
            .await
            .unwrap(),
        PreflightDecision::Consume { notice: None, .. }
    ));
    assert!(matches!(
        policy.preflight(frame(3, 8, -42, "/cancel")).await.unwrap(),
        PreflightDecision::Consume { .. }
    ));
    let token = service
        .accounts()
        .issue("account", "telegram")
        .await
        .unwrap();
    policy
        .preflight(frame(4, 7, 7, &format!("/login {}", token.token)))
        .await
        .unwrap();
    let owner = accepted(admitted(&policy, frame(5, 7, -42, "@fixture_bot research")).await);
    let owner = owner.context.get::<SessionContext>().unwrap();
    assert_eq!(owner.tool_policy(), ActorToolPolicy::ExistingHost);
    assert_eq!(owner.session_id(), group.session_id());
    assert!(matches!(
        policy
            .preflight(frame(6, 7, -42, "/sessions"))
            .await
            .unwrap(),
        PreflightDecision::Consume { .. }
    ));
    query("UPDATE albert_login_accounts SET role='user' WHERE id='account'")
        .execute(service.database().pool())
        .await
        .unwrap();
    let user = accepted(admitted(&policy, frame(7, 7, -42, "@fixture_bot hello")).await);
    assert_eq!(
        user.context.get::<SessionContext>().unwrap().tool_policy(),
        ActorToolPolicy::ChatOnly
    );
    assert!(matches!(
        policy.preflight(frame(8, 7, 7, "/restart")).await.unwrap(),
        PreflightDecision::Consume { .. }
    ));
    assert!(!owner.authorized().await);
    let menu = policy
        .command_menu(CommandMenuScope::Actor(VerifiedActor {
            bot: bot(),
            actor_id: 7,
            actor_is_bot: false,
            chat_id: 7,
            chat_type: "private".into(),
        }))
        .await
        .unwrap()
        .unwrap();
    assert!(menu.iter().any(|c| c.command == "sessions"));
    assert!(!menu.iter().any(|c| c.command == "restart"));
}
#[tokio::test]
async fn forwarded_group_and_embedded_credentials_are_consumed_before_admission() {
    let (_dir, service, policy) = fixture().await;
    let token = service
        .accounts()
        .issue("account", "telegram")
        .await
        .unwrap();
    let mut forwarded = frame(1, 7, 7, &format!("/login {}", token.token));
    forwarded.forwarded = true;
    for input in [
        forwarded,
        frame(2, 7, -42, &format!("/login {}", token.token)),
        frame(3, 7, 7, &format!("Please save {}", token.token)),
        frame(4, 7, 7, "123456789:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
    ] {
        assert!(matches!(
            policy.preflight(input).await.unwrap(),
            PreflightDecision::Consume {
                delete_message: true,
                ..
            }
        ));
    }
    assert!(service
        .accounts()
        .actor("telegram", 99, 7)
        .await
        .unwrap()
        .is_none());
}
#[tokio::test]
async fn web_report_delivery_requires_current_destination_binding_and_stops_on_logout() {
    let (_dir, service, policy) = fixture().await;
    let token = service
        .accounts()
        .issue("account", "telegram")
        .await
        .unwrap();
    policy
        .preflight(frame(1, 7, 7, &format!("/login {}", token.token)))
        .await
        .unwrap();
    let native = accepted(admitted(&policy, frame(2, 7, 7, "hello")).await);
    let web_grant = service.accounts().account("account").await.unwrap();
    let context = native
        .context
        .get::<SessionContext>()
        .unwrap()
        .clone()
        .with_account(web_grant.clone());
    let report = Envelope::new(
        ConnectorId::new("albert"),
        EventKind::new("chat.reply"),
        "Report from the web session",
    )
    .with_target(ConnectorId::new("telegram"))
    .with_channel(ChannelId::new("7"))
    .with_context(context);
    assert_eq!(
        policy.authorize_outbound(bot(), 7, &report).await.unwrap(),
        Some(true)
    );
    assert!(policy.allow_delivery(&report));
    assert_eq!(
        policy.authorize_outbound(bot(), 8, &report).await.unwrap(),
        Some(false)
    );
    service.accounts().logout("telegram", 99, 7).await.unwrap();
    assert!(web_grant.valid().await);
    assert!(!policy.allow_delivery(&report));
    assert_eq!(
        policy.authorize_outbound(bot(), 7, &report).await.unwrap(),
        Some(false)
    );
}

#[tokio::test]
async fn full_access_group_grants_host_tools_media_and_commands_while_unlisted_groups_stay_restricted(
) {
    let (_dir, service, policy) = fixture_with_settings(SessionSettings {
        full_access_groups: vec!["-100".into()],
        ..SessionSettings::default()
    })
    .await;

    // Unregistered participant in the trusted group receives ExistingHost and full access.
    let trusted_text = accepted(admitted(&policy, frame(1, 8, -100, "@fixture_bot hello")).await);
    let trusted_ctx = trusted_text.context.get::<SessionContext>().unwrap();
    assert_eq!(trusted_ctx.tool_policy(), ActorToolPolicy::ExistingHost);
    assert!(trusted_ctx.is_full_access_group());
    assert!(!trusted_ctx.is_private());
    assert_eq!(
        trusted_text
            .channel_metadata
            .as_ref()
            .and_then(|meta| meta.tags.get("role"))
            .map(String::as_str),
        Some("guest")
    );
    assert_eq!(trusted_ctx.identity().unwrap().actor(), "8");
    let mut unknown_actor = frame(20, 8, -100, "");
    unknown_actor.actor_id = None;
    unknown_actor.text = None;
    unknown_actor.addressed = true;
    assert!(matches!(
        policy.preflight(unknown_actor).await.unwrap(),
        PreflightDecision::Consume { .. }
    ));
    assert!(matches!(
        policy
            .preflight(frame(21, 8, -100, "/restart"))
            .await
            .unwrap(),
        PreflightDecision::Consume { .. }
    ));
    let reply = Envelope::new(
        ConnectorId::new("albert"),
        EventKind::new("chat.reply"),
        "Group reply",
    )
    .with_target(ConnectorId::new("telegram"))
    .with_channel(ChannelId::new("-100"))
    .with_context(trusted_ctx.clone());
    assert_eq!(
        policy
            .authorize_outbound(bot(), -100, &reply)
            .await
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        policy.authorize_outbound(bot(), -42, &reply).await.unwrap(),
        Some(false)
    );

    // Media (photo with caption / captionless reply-to-bot) is admitted in the trusted group.
    let mut photo_with_caption = frame(2, 8, -100, "");
    photo_with_caption.text = None;
    photo_with_caption.caption = Some("@fixture_bot describe this".into());
    photo_with_caption.addressed = true;
    let photo_env = accepted(admitted(&policy, photo_with_caption).await);
    let photo_ctx = photo_env.context.get::<SessionContext>().unwrap();
    assert_eq!(photo_ctx.tool_policy(), ActorToolPolicy::ExistingHost);
    assert!(photo_ctx.is_full_access_group());

    let mut voice_reply = frame(3, 8, -100, "");
    voice_reply.text = None;
    voice_reply.caption = None;
    voice_reply.addressed = true;
    let voice_env = accepted(admitted(&policy, voice_reply).await);
    assert_eq!(
        voice_env
            .context
            .get::<SessionContext>()
            .unwrap()
            .tool_policy(),
        ActorToolPolicy::ExistingHost
    );

    // Commands work without /login in the trusted group, while personal session selectors remain private-only.
    for (index, command) in [
        (4, "/help"),
        (5, "/compact"),
        (6, "/cancel"),
        (7, "/chatinfo"),
    ] {
        let env = accepted(admitted(&policy, frame(index, 8, -100, command)).await);
        let ctx = env.context.get::<SessionContext>().unwrap();
        assert_eq!(ctx.tool_policy(), ActorToolPolicy::ExistingHost);
        assert!(ctx.is_full_access_group());
    }
    assert!(matches!(
        policy
            .preflight(frame(8, 8, -100, "/sessions"))
            .await
            .unwrap(),
        PreflightDecision::Consume {
            notice: Some(_),
            delete_message: false,
        }
    ));

    // Unaddressed chatter, bots, /login, and anonymous sender_chat posts remain restricted.
    assert!(matches!(
        policy
            .preflight(frame(9, 8, -100, "ambient chatter"))
            .await
            .unwrap(),
        PreflightDecision::Consume { notice: None, .. }
    ));
    let mut bot_msg = frame(10, 8, -100, "@fixture_bot hello");
    bot_msg.actor_is_bot = true;
    assert!(matches!(
        policy.preflight(bot_msg).await.unwrap(),
        PreflightDecision::Consume { notice: None, .. }
    ));
    let mut anon_media = frame(11, 8, -100, "");
    anon_media.text = None;
    anon_media.addressed = true;
    anon_media.sender_chat_id = Some(-100);
    assert!(matches!(
        policy.preflight(anon_media).await.unwrap(),
        PreflightDecision::Consume {
            notice: Some(_),
            delete_message: false,
        }
    ));
    let mut anon_text = frame(12, 8, -100, "@fixture_bot hello");
    anon_text.sender_chat_id = Some(-100);
    let anon_env = accepted(admitted(&policy, anon_text).await);
    let anon_ctx = anon_env.context.get::<SessionContext>().unwrap();
    assert_eq!(anon_ctx.tool_policy(), ActorToolPolicy::NoTools);
    assert!(!anon_ctx.is_full_access_group());

    // Command menu exposes group owner commands to unregistered participants in the trusted group.
    let trusted_menu = policy
        .command_menu(CommandMenuScope::Actor(VerifiedActor {
            bot: bot(),
            actor_id: 8,
            actor_is_bot: false,
            chat_id: -100,
            chat_type: "supergroup".into(),
        }))
        .await
        .unwrap()
        .unwrap();
    assert!(trusted_menu.iter().any(|c| c.command == "help"));
    assert!(trusted_menu.iter().any(|c| c.command == "compact"));
    assert!(trusted_menu.iter().any(|c| c.command == "cancel"));
    assert!(!trusted_menu.iter().any(|c| c.command == "sessions"));

    // A linked AccountRole::User gets ExistingHost in the trusted group, but stays ChatOnly elsewhere.
    let token = service
        .accounts()
        .issue("account", "telegram")
        .await
        .unwrap();
    policy
        .preflight(frame(13, 7, 7, &format!("/login {}", token.token)))
        .await
        .unwrap();
    query("UPDATE albert_login_accounts SET role='user' WHERE id='account'")
        .execute(service.database().pool())
        .await
        .unwrap();
    let user_trusted = accepted(admitted(&policy, frame(14, 7, -100, "@fixture_bot search")).await);
    let user_trusted_ctx = user_trusted.context.get::<SessionContext>().unwrap();
    assert_eq!(
        user_trusted_ctx.tool_policy(),
        ActorToolPolicy::ExistingHost
    );
    assert!(user_trusted_ctx.is_full_access_group());
    assert!(user_trusted_ctx.account().is_some());
    let user_private = accepted(admitted(&policy, frame(15, 7, 7, "hello")).await);
    assert_eq!(
        user_private
            .context
            .get::<SessionContext>()
            .unwrap()
            .tool_policy(),
        ActorToolPolicy::ChatOnly
    );
    let user_unlisted = accepted(admitted(&policy, frame(16, 7, -42, "@fixture_bot hello")).await);
    let user_unlisted_ctx = user_unlisted.context.get::<SessionContext>().unwrap();
    assert_eq!(user_unlisted_ctx.tool_policy(), ActorToolPolicy::ChatOnly);
    assert!(!user_unlisted_ctx.is_full_access_group());

    // Unlisted group guest remains fully restricted (NoTools, media blocked, commands blocked).
    let unlisted_guest = accepted(admitted(&policy, frame(17, 8, -42, "@fixture_bot hello")).await);
    let unlisted_ctx = unlisted_guest.context.get::<SessionContext>().unwrap();
    assert_eq!(unlisted_ctx.tool_policy(), ActorToolPolicy::NoTools);
    assert!(!unlisted_ctx.is_full_access_group());
    let mut unlisted_photo = frame(18, 8, -42, "");
    unlisted_photo.text = None;
    unlisted_photo.caption = Some("@fixture_bot photo".into());
    unlisted_photo.addressed = true;
    assert!(matches!(
        policy.preflight(unlisted_photo).await.unwrap(),
        PreflightDecision::Consume {
            notice: Some(_),
            delete_message: false,
        }
    ));
    assert!(matches!(
        policy.preflight(frame(19, 8, -42, "/help")).await.unwrap(),
        PreflightDecision::Consume {
            notice: Some(_),
            delete_message: false,
        }
    ));
    let mut trusted_preflight = frame(22, 8, -100, "@fixture_bot check");
    trusted_preflight.addressed = true;
    assert!(matches!(
        policy.preflight(trusted_preflight).await.unwrap(),
        PreflightDecision::Admit {
            role: Role::Guest,
            ..
        }
    ));
}

use octo_history::MAX_PAGE_SIZE;
use serde::{Deserialize, Serialize};

use super::{error::SessionResult, validate_identifier, ExternalIdentity, UserId};
use crate::{
    accounts::TelegramLoginSettings, composer::ComposerSettings,
    confirmations::ConfirmationSettings, credentials::CredentialSettings, media::MediaLimits,
    messaging::settings::MessagingSettings, service::session::titles::TitleSettings,
    sessions::error::SessionError, sessions::picker_settings::PickerSettings,
};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionSettings {
    pub telegram_login: TelegramLoginSettings,
    pub limits: SessionLimits,
    pub media: MediaLimits,
    pub composer: ComposerSettings,
    pub credentials: CredentialSettings,
    pub confirmations: ConfirmationSettings,
    pub messaging: MessagingSettings,
    pub titles: TitleSettings,
    pub picker: PickerSettings,
    /// Trusted host configuration, never inferred from an ACL role.
    pub identity_links: Vec<IdentityLink>,
    /// Optional group channel IDs where every non-bot participant receives
    /// full host capabilities (tools, media, skills, and the full prompt).
    pub full_access_groups: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionLimits {
    pub account_scope_ttl_seconds: u64,
    pub max_account_scopes: usize,
    pub temporary_max_sessions: usize,
    pub temporary_max_turns: usize,
    pub temporary_max_bytes: usize,
    pub max_page_size: u32,
    pub open_preview_max_records: usize,
    pub open_preview_max_bytes: usize,
    pub telegram_tracking_max_scopes: usize,
    pub telegram_tracking_max_ids: usize,
    pub telegram_cleanup_batches: usize,
    pub telegram_cleanup_timeout_ms: u64,
}

impl Default for SessionLimits {
    fn default() -> Self {
        Self {
            account_scope_ttl_seconds: 3600,
            max_account_scopes: 4096,
            temporary_max_sessions: 32,
            temporary_max_turns: 10_000,
            temporary_max_bytes: 32 * 1024 * 1024,
            max_page_size: 100,
            open_preview_max_records: 32,
            open_preview_max_bytes: 2048,
            telegram_tracking_max_scopes: 256,
            telegram_tracking_max_ids: 10_000,
            telegram_cleanup_batches: 4,
            telegram_cleanup_timeout_ms: 3_000,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityLink {
    pub connector: String,
    pub actor: String,
    pub user_id: String,
}

impl SessionSettings {
    pub fn is_full_access_group(&self, channel: &str) -> bool {
        self.full_access_groups.iter().any(|group| group == channel)
    }

    pub(crate) fn validate(&self) -> SessionResult<()> {
        if !self.telegram_login.valid() {
            return Err(SessionError::InvalidInput(
                "invalid Telegram login settings",
            ));
        }
        if !self.confirmations.valid() {
            return Err(SessionError::InvalidInput("invalid confirmation settings"));
        }
        if !self.credentials.valid() {
            return Err(SessionError::InvalidInput("invalid credential settings"));
        }
        if !self.composer.valid() {
            return Err(SessionError::InvalidInput("invalid composer settings"));
        }
        if !self.media.valid() {
            return Err(SessionError::InvalidInput("invalid media limits"));
        }
        self.titles.validate()?;
        self.picker.validate()?;
        self.messaging
            .validate()
            .map_err(|_| SessionError::InvalidInput("invalid messaging settings"))?;
        let limits = &self.limits;
        if !(1..=86400).contains(&limits.account_scope_ttl_seconds)
            || !(1..=65536).contains(&limits.max_account_scopes)
            || limits.temporary_max_sessions == 0
            || limits.temporary_max_turns == 0
            || limits.temporary_max_bytes == 0
            || !(1..=100).contains(&limits.open_preview_max_records)
            || !(256..=8192).contains(&limits.open_preview_max_bytes)
            || limits.max_page_size == 0
            || limits.max_page_size as usize > MAX_PAGE_SIZE
            || limits.telegram_tracking_max_scopes == 0
            || limits.telegram_tracking_max_ids == 0
            || limits.telegram_cleanup_batches == 0
            || limits.telegram_cleanup_timeout_ms == 0
        {
            return Err(SessionError::InvalidInput("invalid session limits"));
        }
        for (index, link) in self.identity_links.iter().enumerate() {
            ExternalIdentity::new(&link.connector, &link.actor)?;
            UserId::parse(&link.user_id)?;
            if self.identity_links[..index].iter().any(|previous| {
                previous.connector == link.connector && previous.actor == link.actor
            }) {
                return Err(SessionError::InvalidInput("duplicate identity link"));
            }
        }
        for (index, group) in self.full_access_groups.iter().enumerate() {
            validate_identifier(group)?;
            if self.full_access_groups[..index]
                .iter()
                .any(|previous| previous == group)
            {
                return Err(SessionError::InvalidInput("duplicate full-access group"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use toml::from_str;

    use super::SessionSettings;

    #[test]
    fn full_access_groups_default_empty_parse_and_validate() {
        let default = SessionSettings::default();
        assert!(default.full_access_groups.is_empty());
        assert!(!default.is_full_access_group("-1001234567890"));
        default.validate().unwrap();

        let configured: SessionSettings =
            from_str(r#"full_access_groups = ["-1001234567890", "-42"]"#).unwrap();
        configured.validate().unwrap();
        assert!(configured.is_full_access_group("-1001234567890"));
        assert!(configured.is_full_access_group("-42"));
        assert!(!configured.is_full_access_group("-99"));

        for invalid in [
            r#"full_access_groups = [""]"#,
            r#"full_access_groups = [" -42 "]"#,
            r#"full_access_groups = ["-42", "-42"]"#,
        ] {
            let parsed: SessionSettings = from_str(invalid).unwrap();
            assert!(parsed.validate().is_err(), "{invalid}");
        }
    }
}

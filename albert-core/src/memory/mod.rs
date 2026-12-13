//! Memory has one selected backend. Both expose kaeru verbs to cognition.

pub mod config;
mod delegation;
mod initialization;
mod mcp;
mod migration;

mod tool;

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use kaeru_core::{KaeruConfig, Store};
use kaeru_rig::{CloudClient, CloudRegistry, KaeruMemory};
use rig::tool::ToolDyn;
use thiserror::Error;
use tokio::{task::spawn_blocking, task::JoinError};
use tracing::{info, warn};

use self::initialization::Initialization;

use self::{config::MemoryConfig, delegation::embedded_tools, mcp::McpMemory, migration::embedded};
use crate::config::Config;

pub const INITIATIVE: &str = "albert";

#[derive(Debug, Error)]
pub enum MemoryError {
    #[error("memory config: {0}")]
    Config(String),
    #[error("embedded memory: {0}")]
    Embedded(String),
    #[error("memory MCP connection: {0}")]
    Connection(String),
    #[error("memory MCP protocol: {0}")]
    Protocol(String),
    #[error("memory MCP operation timed out")]
    Timeout,
    #[error("memory MCP session expired")]
    SessionExpired,
    #[error("memory MCP tool failed: {0}")]
    Tool(String),
    #[error("memory task: {0}")]
    Task(#[from] JoinError),
}

#[derive(Clone)]
pub enum Memory {
    Embedded { memory: KaeruMemory, clouds: bool },
    Mcp(Arc<McpMemory>),
}

impl Memory {
    pub async fn open(config: &Config) -> Result<Self, MemoryError> {
        Self::open_at(config, None).await
    }

    pub(crate) async fn open_at(
        config: &Config,
        vault: Option<PathBuf>,
    ) -> Result<Self, MemoryError> {
        Self::initialize(config, vault)
            .await
            .map(|(memory, _)| memory)
    }
    pub(crate) fn settings_fingerprint(config: &Config) -> String {
        Initialization::capture(config, None).fingerprint
    }
    pub(crate) async fn initialize(
        config: &Config,
        vault: Option<PathBuf>,
    ) -> Result<(Self, String), MemoryError> {
        let input = Initialization::capture(config, vault);
        if let MemoryConfig::Mcp {
            timeout_secs,
            transport,
        } = &input.memory
        {
            let memory =
                McpMemory::open_resolved(transport.clone(), *timeout_secs, Some(input.credentials))
                    .await?;
            info!(
                initiative = INITIATIVE,
                "memory: MCP connected and migrated"
            );
            return Ok((Self::Mcp(memory), input.fingerprint));
        }
        let vault = input.vault;
        let store = spawn_blocking(move || {
            let mut config =
                KaeruConfig::from_env().map_err(|e| MemoryError::Embedded(e.to_string()))?;
            config.vault_path = vault;
            let store = Store::open_with_config(config)
                .map_err(|e| MemoryError::Embedded(e.to_string()))?;
            Ok::<_, MemoryError>(Arc::new(store))
        })
        .await??;
        let clouds = !config.clouds.is_empty();
        let memory = if clouds {
            let clients: HashMap<String, CloudClient> = config
                .clouds
                .iter()
                .map(|(name, endpoint)| {
                    let token = input
                        .credentials
                        .get(&endpoint.token_env)
                        .cloned()
                        .unwrap_or_default();
                    if token.is_empty() {
                        warn!(cloud = %name, env = %endpoint.token_env, "cloud token env is unset");
                    }
                    (
                        name.clone(),
                        CloudClient::new(name.clone(), endpoint.url.clone(), token),
                    )
                })
                .collect();
            KaeruMemory::with_clouds(
                store,
                INITIATIVE,
                CloudRegistry::new(clients, config.clouds_default.clone()),
            )
        } else {
            KaeruMemory::with_initiative(store, INITIATIVE)
        };
        embedded(&memory).await?;
        info!(initiative = INITIATIVE, clouds, "memory: embedded kaeru");
        Ok((Self::Embedded { memory, clouds }, input.fingerprint))
    }

    /// Individually grantable native verbs. No bulk installation in children.
    pub fn delegation_tools(&self) -> Vec<Box<dyn ToolDyn>> {
        match self {
            Self::Mcp(memory) => memory.tools(),
            Self::Embedded { memory, clouds } => embedded_tools(memory, *clouds),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use kaeru_core::{cite, list_initiatives, read_node_full, recall_id_by_name, Store};
    use kaeru_rig::KaeruMemory;
    use rmcp::{model::CallToolResult, model::Content};
    use serde_json::{from_str as json_from_str, json, Value};
    use toml::from_str;

    use super::{
        config::McpTransport, config::MemoryConfig, migration::embedded, migration::has_initiative,
        migration::NAME, Memory, INITIATIVE,
    };

    #[test]
    fn config_defaults_and_transport_validation() {
        let mut http: MemoryConfig =
            from_str("backend = 'mcp'\ntransport = 'http'\nurl = 'http://localhost:9876/mcp'")
                .unwrap();
        http.validate(Path::new("/deploy"), false).unwrap();
        assert!(http.validate(Path::new("/deploy"), true).is_err());
        let mut stdio: MemoryConfig = from_str(
            "backend = 'mcp'\ntransport = 'stdio'\ncommand = './bin/kaeru-mcp'\nargs = ['--stdio']",
        )
        .unwrap();
        stdio.validate(Path::new("/deploy"), false).unwrap();
        assert!(
            matches!(stdio, MemoryConfig::Mcp { transport: McpTransport::Stdio { command, .. }, .. } if Path::new(&command) == Path::new("/deploy/bin/kaeru-mcp"))
        );
        assert!(matches!(MemoryConfig::default(), MemoryConfig::Embedded));
        for text in [
            "backend = 'other'",
            "backend = 'mcp'\ntransport = 'http'",
            "backend = 'embedded'\nurl = 'http://ignored'",
        ] {
            assert!(from_str::<MemoryConfig>(text).is_err(), "{text}");
        }
        for (url, seconds) in [
            ("file:///tmp/memory", 30),
            ("http://u:secret@host/mcp", 30),
            ("http://localhost/mcp", 0),
        ] {
            let mut cfg = MemoryConfig::Mcp {
                timeout_secs: seconds,
                transport: McpTransport::Http {
                    url: url.into(),
                    token_env: None,
                },
            };
            assert!(cfg.validate(Path::new("."), false).is_err());
        }
    }

    #[tokio::test]
    async fn native_migration_is_idempotent_and_does_not_change_existing_memory() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let memory = KaeruMemory::with_initiative(store.clone(), INITIATIVE);
        embedded(&memory).await.unwrap();
        let id = store.scoped(Some(INITIATIVE), |s| {
            recall_id_by_name(s, NAME).unwrap().unwrap()
        });
        let before = read_node_full(&store, &id).unwrap().unwrap();
        embedded(&memory).await.unwrap();
        let after = read_node_full(&store, &id).unwrap().unwrap();
        assert_eq!(before.body, after.body);
        assert_eq!(list_initiatives(&store).unwrap(), [INITIATIVE]);

        let existing = Arc::new(Store::open_in_memory().unwrap());
        existing.scoped(Some(INITIATIVE), |s| {
            cite(s, "user-fact", None, "keep me").unwrap()
        });
        embedded(&KaeruMemory::with_initiative(existing.clone(), INITIATIVE))
            .await
            .unwrap();
        assert!(existing
            .scoped(Some(INITIATIVE), |s| recall_id_by_name(s, NAME).unwrap())
            .is_none());
    }

    #[test]
    fn migration_fails_closed_on_unexpected_or_incomplete_responses() {
        let result = |names: Vec<&str>| {
            CallToolResult::structured(json!({
                "api_version":1,"operation":"initiatives","state":"ok","request_id":null,"replayed":false,
                "data":{"initiatives":names},"issues":[],"coverage":{"initiatives":[],"complete":true,"rules_complete":true,"omitted":[]}
            }))
        };
        assert!(!has_initiative(&result(vec!["albert-archive", "other"])).unwrap());
        assert!(has_initiative(&result(vec!["albert", "other"])).unwrap());
        for text in ["database offline", "initiatives (1):\n  - albert", "{}"] {
            assert!(has_initiative(&CallToolResult::success(vec![Content::text(text)])).is_err());
        }
        for state in ["rejected", "partial"] {
            let mut value = result(vec![]).structured_content.unwrap();
            value["state"] = json!(state);
            assert!(has_initiative(&CallToolResult::structured(value)).is_err());
        }
        let mut incomplete = result(vec![]).structured_content.unwrap();
        incomplete["coverage"]["complete"] = json!(false);
        assert!(has_initiative(&CallToolResult::structured(incomplete)).is_err());
        assert!(has_initiative(&CallToolResult::error(vec![Content::text("offline")])).is_err());
    }
    #[tokio::test]
    async fn delegation_candidates_match_installed_memory_surface() {
        for clouds in [false, true] {
            let memory =
                KaeruMemory::with_initiative(Arc::new(Store::open_in_memory().unwrap()), "albert");
            let mut expected: Vec<_> = memory
                .local_tool_definitions()
                .await
                .into_iter()
                .map(|t| t.name)
                .collect();
            if clouds {
                expected.extend(
                    memory
                        .cloud_tool_definitions()
                        .await
                        .into_iter()
                        .map(|t| t.name),
                );
            }
            let backend = Memory::Embedded { memory, clouds };
            let mut names: Vec<_> = backend
                .delegation_tools()
                .iter()
                .map(|t| t.name())
                .collect();
            expected.sort();
            names.sort();
            assert_eq!(names, expected);
        }
    }

    #[tokio::test]
    async fn embedded_reflect_accepts_null_or_blank_cursor_and_annotates_schema() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let memory = KaeruMemory::with_initiative(store, INITIATIVE);
        embedded(&memory).await.unwrap();
        let backend = Memory::Embedded {
            memory,
            clouds: false,
        };
        let reflect = backend
            .delegation_tools()
            .into_iter()
            .find(|tool| tool.name() == "kaeru_reflect")
            .unwrap();
        let def = reflect.definition(String::new()).await;
        assert!(def.parameters["properties"]["cursor"]["description"]
            .as_str()
            .is_some_and(|d| d.contains("Omit on the first call")));
        for payload in [
            r#"{"cursor":""}"#,
            r#"{"cursor":null,"include":null,"budget_chars":null,"initiative":null}"#,
            r#"{"initiative":"albert","cursor":"   "}"#,
        ] {
            let raw = reflect.call(payload.into()).await.unwrap();
            let parsed: Value = json_from_str(&raw).unwrap();
            assert_eq!(parsed["state"], "ok", "payload {payload} failed: {parsed}");
        }
    }
}

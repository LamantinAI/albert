//! Scope and namespace external memory verbs without duplicating their schemas.

use std::sync::Arc;

use rig::{
    completion::ToolDefinition, tool::ToolDyn, tool::ToolError, wasm_compat::WasmBoxedFuture,
};
use rmcp::{model::JsonObject, model::Tool};
use serde_json::{from_str, to_string, Value};

use super::{mcp::McpMemory, MemoryError, INITIATIVE};

pub struct MemoryTool {
    definition: Tool,
    memory: Arc<McpMemory>,
}

impl MemoryTool {
    pub fn new(definition: Tool, memory: Arc<McpMemory>) -> Self {
        Self { definition, memory }
    }
}

impl ToolDyn for MemoryTool {
    fn name(&self) -> String {
        format!("kaeru_{}", self.definition.name)
    }

    fn definition(&self, _prompt: String) -> WasmBoxedFuture<'_, ToolDefinition> {
        Box::pin(async move {
            let mut parameters = self.definition.schema_as_json_value();
            annotate_cursor_schema(&mut parameters);
            ToolDefinition {
                name: self.name(),
                description: format!("{}\nDefault initiative: albert. Pass initiative explicitly to work in another project.",
                    self.definition.description.as_deref().unwrap_or("")),
                parameters,
            }
        })
    }

    fn call(&self, args: String) -> WasmBoxedFuture<'_, Result<String, ToolError>> {
        Box::pin(async move {
            let mut args: JsonObject = from_str(&args).map_err(ToolError::JsonError)?;
            sanitize_arguments(&self.definition.name, &mut args);
            default_scope(&self.definition, &mut args);
            let result = self
                .memory
                .call(&self.definition.name, args)
                .await
                .map_err(|e: MemoryError| ToolError::ToolCallError(Box::new(e)))?;
            // Preserve structured results, text, resources and error semantics.
            // Never drop structuredContent in favour of a possibly empty text list.
            to_string(&result).map_err(ToolError::JsonError)
        })
    }
}

const CURSOR_DESCRIPTION: &str = "Opaque continuation cursor from continuation.next_arguments. Omit on the first call and after any memory write.";

/// Clarify the opaque cursor contract in advertised schemas so models do not
/// invent cursors on initial calls or pass empty placeholders.
pub(super) fn annotate_cursor_schema(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    if let Some(cursor) = object
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .and_then(|props| props.get_mut("cursor"))
        .and_then(Value::as_object_mut)
    {
        cursor
            .entry("description".to_string())
            .or_insert_with(|| Value::String(CURSOR_DESCRIPTION.into()));
    }
    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(branches) = object.get_mut(key).and_then(Value::as_array_mut) {
            for branch in branches {
                annotate_cursor_schema(branch);
            }
        }
    }
}

/// Strip placeholder `cursor` values (`null`, `""`, whitespace) and null
/// optional arguments on paginated read verbs before kaeru schema validation.
/// Mutation verbs keep intentional nulls such as `task_update(due=null)`.
pub(super) fn sanitize_arguments(name: &str, args: &mut JsonObject) {
    let paginated_read = matches!(
        name,
        "reflect" | "context" | "search" | "read" | "history" | "initiatives"
    );
    if paginated_read {
        args.retain(|_, value| !value.is_null());
    }
    if let Some(cursor) = args.get("cursor") {
        let trimmed = cursor.as_str().map(str::trim);
        if cursor.is_null() || trimmed.is_some_and(str::is_empty) {
            args.remove("cursor");
        } else if let Some(clean) = trimmed {
            if cursor.as_str() != Some(clean) {
                args.insert("cursor".into(), Value::String(clean.to_owned()));
            }
        }
    }
    if args
        .get("initiative")
        .is_some_and(|value| value.is_null() || value.as_str().is_some_and(|s| s.trim().is_empty()))
    {
        args.remove("initiative");
    }
    if args.get("initiatives").is_some_and(Value::is_null) {
        args.remove("initiatives");
    }
}

fn default_scope(definition: &Tool, args: &mut JsonObject) {
    let name = definition.name.as_ref();
    if name == "search" {
        if args.get("initiatives").is_none_or(Value::is_null) {
            args.insert(
                "initiatives".into(),
                Value::Array(vec![Value::String(INITIATIVE.into())]),
            );
        }
        return;
    }
    if (name == "context" && args.get("view").and_then(Value::as_str) == Some("graph"))
        || (name == "export" && (args.contains_key("initiatives") || args.contains_key("all")))
    {
        return;
    }
    let schema = &definition.input_schema;
    let accepts = schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|props| props.contains_key("initiative"))
        || schema
            .get("oneOf")
            .and_then(Value::as_array)
            .is_some_and(|variants| {
                variants.iter().any(|variant| {
                    variant.pointer("/properties/initiative").is_some()
                        && variant
                            .pointer("/properties/action/const")
                            .is_none_or(|action| {
                                args.get("action").is_none_or(|provided| provided == action)
                            })
                })
            });
    if accepts && args.get("initiative").is_none_or(Value::is_null) {
        args.insert("initiative".into(), Value::String(INITIATIVE.into()));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::{annotate_cursor_schema, sanitize_arguments};

    #[test]
    fn blank_or_null_cursors_and_null_read_optionals_are_removed() {
        for raw in [
            json!({"initiative": "albert", "cursor": null}),
            json!({"initiative": "albert", "cursor": ""}),
            json!({"initiative": "albert", "cursor": "   "}),
            json!({"initiative": "albert", "cursor": null, "include": null, "budget_chars": null}),
        ] {
            let mut args = raw.as_object().unwrap().clone();
            sanitize_arguments("reflect", &mut args);
            assert!(args.get("cursor").is_none(), "cursor survived: {args:?}");
            assert!(args.get("include").is_none(), "include survived: {args:?}");
            assert!(
                args.get("budget_chars").is_none(),
                "budget_chars survived: {args:?}"
            );
            assert_eq!(args.get("initiative"), Some(&json!("albert")));
        }

        let mut valid = json!({"initiative": "albert", "cursor": " tok123:10 "})
            .as_object()
            .unwrap()
            .clone();
        sanitize_arguments("reflect", &mut valid);
        assert_eq!(valid.get("cursor"), Some(&json!("tok123:10")));

        // Clearing a task deadline uses explicit `due: null` and must survive.
        let mut mutation = json!({"initiative": "albert", "node": "id-1", "due": null})
            .as_object()
            .unwrap()
            .clone();
        sanitize_arguments("task_update", &mut mutation);
        assert_eq!(mutation.get("due"), Some(&Value::Null));
    }

    #[test]
    fn cursor_schema_gets_usage_description_in_top_level_and_composed_branches() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "cursor": {"type": "string", "minLength": 1},
                "initiative": {"type": "string"}
            },
            "anyOf": [{
                "type": "object",
                "properties": {
                    "cursor": {"type": "string", "minLength": 1}
                }
            }]
        });
        annotate_cursor_schema(&mut schema);
        assert!(schema["properties"]["cursor"]["description"]
            .as_str()
            .is_some_and(|d| d.contains("Omit on the first call")));
        assert!(schema["anyOf"][0]["properties"]["cursor"]["description"]
            .as_str()
            .is_some_and(|d| d.contains("Omit on the first call")));
    }
}

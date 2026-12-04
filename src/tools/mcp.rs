use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::ToolRegistry;
use crate::domain::message::Access;
use crate::domain::ports::ToolSpec;

const MAP_BYTES: usize = 6000;
const SUMMARY_CHARS: usize = 140;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Help {
        server: Option<String>,
        tool: Option<String>,
    },
    Call {
        server: String,
        tool: String,
        #[serde(default)]
        arguments: Map<String, Value>,
    },
}

struct Entry {
    server: String,
    tool: String,
    spec: ToolSpec,
}

impl ToolRegistry {
    fn mcp_entries(&self, access: Access, allow: Option<&[String]>) -> Vec<Entry> {
        let mut entries: Vec<_> = self
            .available(access, allow)
            .iter()
            .filter_map(|t| {
                let (server, tool) = t.mcp_address()?;
                Some(Entry {
                    server: server.into(),
                    tool: tool.into(),
                    spec: t.spec(),
                })
            })
            .collect();
        entries.sort_by(|a, b| (&a.server, &a.tool).cmp(&(&b.server, &b.tool)));
        entries
    }

    pub(super) fn mcp_spec(&self, access: Access, allow: Option<&[String]>) -> Option<ToolSpec> {
        let entries = self.mcp_entries(access, allow);
        if entries.is_empty() {
            return None;
        }
        Some(ToolSpec {
            name: "mcp".into(),
            description: format!(
                "Access MCP tools. help with server/tool returns the full description and input schema; \
                 without tool it lists tools, optionally filtered by server. Help is local and needs \
                 no approval. Read help before using an unfamiliar tool, then call with its JSON \
                 arguments. Calls follow the selected tool's access and approval policy.\n\n{}",
                render_map(&entries, Some(MAP_BYTES))
            ),
            parameters: json!({
                "type":"object",
                "properties":{
                    "action":{"type":"string","enum":["help","call"]},
                    "server":{"type":"string"},
                    "tool":{"type":"string"},
                    "arguments":{"type":"object","description":"Tool input for call; defaults to {}"}
                },
                "required":["action"],
                "additionalProperties":false
            }),
        })
    }

    /// Resolve calls before approval so prompts and "always" permissions retain the actual
    /// MCP tool's identity. Help stays local; run() rechecks the target's allowlist.
    pub(crate) fn resolve_call(
        &self,
        access: Access,
        allow: Option<&[String]>,
        name: &str,
        arguments: &str,
    ) -> Result<(String, String)> {
        if name != "mcp" {
            return Ok((name.into(), arguments.into()));
        }
        match parse(arguments)? {
            Request::Help { .. } => Ok((name.into(), arguments.into())),
            Request::Call {
                server,
                tool,
                arguments,
            } => {
                let entries = self.mcp_entries(access, allow);
                let Some(entry) = entries
                    .iter()
                    .find(|e| e.server == server && e.tool == tool)
                else {
                    bail!("MCP tool {server}/{tool} is unknown or not allowed for this agent");
                };
                // Adapted function names may collide after sanitization. Never route a call
                // to another server/tool than the address the model selected.
                let all = self.mcp_entries(access, None);
                ensure!(
                    all.iter()
                        .filter(|e| e.spec.name == entry.spec.name)
                        .count()
                        == 1,
                    "ambiguous MCP function name {}; use distinct MCP server/tool names",
                    entry.spec.name
                );
                Ok((entry.spec.name.clone(), serde_json::to_string(&arguments)?))
            }
        }
    }

    pub(crate) fn call_is_mutating(&self, name: &str, arguments: &str) -> bool {
        match self.resolve_call(Access::Full, None, name, arguments) {
            Ok((name, _)) if name == "mcp" => false,
            Ok((name, _)) => self.is_mutating(&name),
            Err(_) => true,
        }
    }

    pub(super) fn mcp_help(
        &self,
        access: Access,
        allow: Option<&[String]>,
        arguments: &str,
    ) -> Result<String> {
        let Request::Help { server, tool } = parse(arguments)? else {
            bail!("expected MCP help");
        };
        ensure!(tool.is_none() || server.is_some(), "pass server with tool");
        let entries: Vec<_> = self
            .mcp_entries(access, allow)
            .into_iter()
            .filter(|e| server.as_ref().is_none_or(|s| *s == e.server))
            .collect();
        if let Some(tool) = tool {
            let Some(entry) = entries.iter().find(|e| e.tool == tool) else {
                bail!("MCP tool is unknown or not allowed for this agent");
            };
            return Ok(serde_json::to_string_pretty(&json!({
                "server":entry.server,
                "tool":entry.tool,
                "description":entry.spec.description,
                "parameters":entry.spec.parameters
            }))?);
        }
        if entries.is_empty() {
            ensure!(
                server.is_none(),
                "MCP server is unknown or has no tools allowed for this agent"
            );
            return Ok("No MCP tools available.".into());
        }
        Ok(render_map(&entries, None))
    }
}

fn parse(arguments: &str) -> Result<Request> {
    super::parse(serde_json::from_str(arguments)?)
}

fn summary(description: &str) -> String {
    let line = description
        .lines()
        .find(|s| !s.trim().is_empty())
        .unwrap_or("")
        .trim();
    let end = line
        .char_indices()
        .find_map(|(i, c)| {
            let end = i + c.len_utf8();
            (matches!(c, '.' | '!' | '?')
                && line[end..].chars().next().is_none_or(char::is_whitespace))
            .then_some(end)
        })
        .unwrap_or(line.len());
    let text = line[..end].split_whitespace().collect::<Vec<_>>().join(" ");
    super::clip(&text, SUMMARY_CHARS).into_owned()
}

fn render_map(entries: &[Entry], budget: Option<usize>) -> String {
    let mut out = String::new();
    let mut last_server = "";
    for (i, entry) in entries.iter().enumerate() {
        let heading = if last_server != entry.server {
            format!("{}:\n", entry.server)
        } else {
            String::new()
        };
        let description = summary(&entry.spec.description);
        let suffix = if description.is_empty() {
            String::new()
        } else {
            format!(" — {description}")
        };
        let line = format!("{heading}  {}{suffix}\n", entry.tool);
        if budget.is_some_and(|b| out.len() + line.len() > b) {
            out.push_str(&format!(
                "[partial MCP map: {i}/{} tools; use mcp help to list tools]\n",
                entries.len()
            ));
            break;
        }
        out.push_str(&line);
        last_server = &entry.server;
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use futures::{FutureExt, future::BoxFuture};

    use super::*;
    use crate::domain::ports::Tool;
    use crate::skills::Skills;

    struct Remote {
        server: String,
        tool: String,
        name: String,
        mutating: bool,
        approval: bool,
        calls: Arc<Mutex<Vec<Value>>>,
    }

    impl Tool for Remote {
        fn mcp_address(&self) -> Option<(&str, &str)> {
            Some((&self.server, &self.tool))
        }

        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.clone(),
                description: "Find documentation.\nFull instructions must remain in help.".into(),
                parameters: json!({"type":"object", "properties":{"topic":{"type":"string"}}, "required":["topic"]}),
            }
        }

        fn mutating(&self) -> bool {
            self.mutating
        }

        fn needs_approval(&self, _: &Value) -> bool {
            self.approval
        }

        fn run(&self, args: Value, _: &Path) -> BoxFuture<'static, Result<String>> {
            self.calls.lock().unwrap().push(args.clone());
            futures::future::ready(Ok(args.to_string())).boxed()
        }
    }

    fn registry() -> (ToolRegistry, Arc<Mutex<Vec<Value>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let registry = ToolRegistry::new(std::env::temp_dir(), Arc::new(Skills::default()));
        registry.add_mcp(vec![
            Arc::new(Remote {
                server: "docs".into(),
                tool: "read".into(),
                name: "docs__read".into(),
                mutating: false,
                approval: true,
                calls: calls.clone(),
            }),
            Arc::new(Remote {
                server: "pages".into(),
                tool: "write".into(),
                name: "pages__write".into(),
                mutating: true,
                approval: false,
                calls: calls.clone(),
            }),
        ]);
        (registry, calls)
    }

    fn snapshot(registry: &ToolRegistry) -> Value {
        Value::Array(registry.specs(Access::Full, None).into_iter().map(|t| json!({"name":t.name,"description":t.description,"parameters":t.parameters})).collect())
    }

    #[tokio::test]
    async fn compact_map_replaces_remote_schemas_and_help_preserves_the_full_contract() {
        let (registry, calls) = registry();
        let before = snapshot(&registry);
        let specs = registry.specs(Access::Full, None);
        assert!(!specs.iter().any(|t| t.name.contains("__")));
        let gateway = specs.iter().find(|t| t.name == "mcp").unwrap();
        assert!(
            gateway
                .description
                .contains("docs:\n  read — Find documentation.")
        );
        assert!(!gateway.description.contains("Full instructions"));
        assert!(!gateway.parameters.to_string().contains("topic"));
        let args = json!({"action":"help","server":"docs","tool":"read"}).to_string();
        for access in [Access::Full, Access::Plan, Access::ReadOnly] {
            assert!(!registry.needs_approval(access, "mcp", &args));
            assert!(!registry.call_is_mutating("mcp", &args));
            let help: Value =
                serde_json::from_str(&registry.run(access, None, "mcp", &args).await.unwrap())
                    .unwrap();
            assert_eq!(
                help["description"],
                "Find documentation.\nFull instructions must remain in help."
            );
            assert_eq!(help["parameters"]["required"], json!(["topic"]));
            assert_eq!(help["parameters"]["properties"]["topic"]["type"], "string");
        }
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(snapshot(&registry), before);
    }

    #[tokio::test]
    async fn calls_keep_per_tool_approvals_and_forward_only_inner_arguments() {
        let (registry, calls) = registry();
        let read =
            json!({"action":"call","server":"docs","tool":"read","arguments":{"topic":"Rust"}})
                .to_string();
        let write =
            json!({"action":"call","server":"pages","tool":"write","arguments":{"topic":"edited"}})
                .to_string();
        let before = snapshot(&registry);
        assert!(registry.needs_approval(Access::Full, "mcp", &read));
        assert!(!registry.needs_approval(Access::Full, "mcp", &write));
        for access in [Access::Plan, Access::ReadOnly] {
            assert!(registry.needs_approval(access, "mcp", &write));
        }
        assert!(!registry.call_is_mutating("mcp", &read));
        assert!(registry.call_is_mutating("mcp", &write));
        assert_eq!(
            registry
                .resolve_call(Access::Full, None, "mcp", &read)
                .unwrap(),
            ("docs__read".into(), r#"{"topic":"Rust"}"#.into())
        );
        let result = registry
            .run(Access::Full, None, "mcp", &read)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap(),
            json!({"topic":"Rust"})
        );
        assert_eq!(*calls.lock().unwrap(), vec![json!({"topic":"Rust"})]);
        assert_eq!(snapshot(&registry), before);
    }

    #[tokio::test]
    async fn subagent_allowlists_apply_to_the_remote_tool_for_help_and_calls() {
        let (registry, calls) = registry();
        let allow = vec!["docs__read".into()];
        let specs = registry.specs(Access::ReadOnly, Some(&allow));
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "mcp");
        assert!(specs[0].description.contains("docs:"));
        assert!(!specs[0].description.contains("pages:"));
        let help = registry
            .run(
                Access::ReadOnly,
                Some(&allow),
                "mcp",
                r#"{"action":"help"}"#,
            )
            .await
            .unwrap();
        assert!(help.contains("docs:"));
        assert!(!help.contains("pages:"));
        for args in [
            json!({"action":"help","server":"pages","tool":"write"}),
            json!({"action":"call","server":"pages","tool":"write","arguments":{}}),
            json!({"action":"help","tool":"read"}),
            json!({"action":"help","server":"docs","tool":"read","arguments":{}}),
            json!({"action":"call","server":"unknown","tool":"read"}),
            json!({"action":"call","server":"docs","tool":"read","arguments":[]}),
        ] {
            assert!(
                registry
                    .run(Access::Full, Some(&allow), "mcp", &args.to_string())
                    .await
                    .is_err(),
                "{args}"
            );
        }
        assert!(
            registry
                .run(Access::Full, Some(&allow), "pages__write", "{}")
                .await
                .is_err()
        );
        assert!(calls.lock().unwrap().is_empty());
        // Merely allowing the dispatcher cannot grant access to all remote tools.
        let wrapper_only = vec!["mcp".into()];
        assert!(registry.specs(Access::Full, Some(&wrapper_only)).is_empty());
        assert!(
            registry
                .run(
                    Access::Full,
                    Some(&wrapper_only),
                    "mcp",
                    r#"{"action":"call","server":"pages","tool":"write"}"#
                )
                .await
                .is_err()
        );
        registry
            .run(
                Access::Full,
                Some(&allow),
                "docs__read",
                r#"{"topic":"legacy"}"#,
            )
            .await
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![json!({"topic":"legacy"})]);
    }

    #[tokio::test]
    async fn adapted_name_collisions_cannot_route_a_call_to_another_tool() {
        let (registry, calls) = registry();
        registry.add_mcp(vec![Arc::new(Remote {
            server: "other".into(),
            tool: "read".into(),
            name: "docs__read".into(),
            mutating: true,
            approval: false,
            calls: calls.clone(),
        })]);
        let args = json!({"action":"call","server":"other","tool":"read"}).to_string();
        assert!(
            registry
                .run(Access::Full, None, "mcp", &args)
                .await
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn summaries_and_large_maps_are_bounded_without_cutting_utf8() {
        assert_eq!(
            summary("\n  Find Next.js docs. More rules.\nOther paragraph"),
            "Find Next.js docs."
        );
        assert_eq!(summary(" \n "), "");
        assert_eq!(
            summary(&"я🦀".repeat(200)).chars().count(),
            SUMMARY_CHARS + 1
        );
        let entries: Vec<_> = (0..100)
            .map(|i| Entry {
                server: "docs".into(),
                tool: format!("tool_{i}"),
                spec: ToolSpec {
                    name: format!("docs__tool_{i}"),
                    description: "я🦀".repeat(200),
                    parameters: json!({}),
                },
            })
            .collect();
        let map = render_map(&entries, Some(MAP_BYTES));
        assert!(map.contains("partial MCP map"));
        assert!(map.len() < MAP_BYTES + 100);
        assert_eq!(render_map(&entries, None).matches("  tool_").count(), 100);
        let registry = ToolRegistry::new(std::env::temp_dir(), Arc::new(Skills::default()));
        assert!(
            !registry
                .specs(Access::Full, None)
                .iter()
                .any(|t| t.name == "mcp")
        );
    }
}

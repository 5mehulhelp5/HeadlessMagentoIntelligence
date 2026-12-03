use std::io::{BufRead, Write};

use anyhow::Result;
use serde_json::{Value, json};

use crate::{inspect, project::Project, skills};

const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_LINE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy)]
enum Tool {
    Configure,
    Root,
    Inspect,
    Intelligence,
    Skills,
}

const TOOLS: [Tool; 5] = [
    Tool::Configure,
    Tool::Root,
    Tool::Inspect,
    Tool::Intelligence,
    Tool::Skills,
];

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Self::Configure => "configure_magento_project",
            Self::Root => "get_magento_root_path",
            Self::Inspect => "magento_inspect",
            Self::Intelligence => "magento_intelligence",
            Self::Skills => "magento_skills",
        }
    }

    fn details(self) -> (&'static str, Value, &'static [&'static str]) {
        match self {
            Self::Configure => (
                "Read or persist HCE Magento project settings. action=status (default) is read-only; configure explicitly updates enabled, magentoPath and/or cliToolCandidates. Paths belong to the opened project. Indexing exclusions are unavailable. Settings survive tool calls and engine restarts.",
                json!({"action":{"type":"string"}, "magentoPath":{"type":"string"},
                    "enabled":{"type":"boolean"}, "cliToolCandidates":{"type":"array","items":{"type":"string"}},
                    "excludeGeneratedFiles":{"type":"boolean"}}),
                &[],
            ),
            Self::Root => (
                "Read this HCE project's configured Magento root without changing settings or requiring indexing.",
                json!({}),
                &[],
            ),
            Self::Inspect => (
                "Read Magento module declarations. Modes: help, detailed_schema, query. The module query supports text or JSON with source records, path filtering and pagination.",
                json!({"mode":{"type":"string"}, "queryType":{"type":"string"},
                    "parametersJson":{"type":"string"}}),
                &["mode"],
            ),
            Self::Intelligence => (
                "Discover the available Magento tools and their parameters.",
                json!({"tool":{"type":"string","description":"Exact tool name to show its full description and argument schema. Omit for the catalog."}}),
                &[],
            ),
            Self::Skills => (
                "Bundled Magento skill help, status (default, read-only), or explicit install. Select skills and project/agents/codex/claude target; customized copies are preserved unless overwrite=true. Installation never edits AGENTS.md or enables missing PHP features. Scaffold skill delivery does not provide scaffolding in HCE.",
                json!({"mode":{"type":"string"}, "skills":{"type":"array","items":{"type":"string"}},
                    "agentTarget":{"type":"string"}, "overwrite":{"type":"boolean"}}),
                &[],
            ),
        }
    }

    fn schema(self) -> Value {
        let (description, properties, required) = self.details();
        json!({"name":self.name(), "description":description,
               "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
    }

    fn call(self, project: &mut Project, args: &Value) -> String {
        match self {
            Self::Configure => project.configure(args).to_string(),
            Self::Root => project.root().to_string(),
            Self::Inspect => inspect::inspect(project, args),
            Self::Skills => skills::execute(&project.path, args),
            Self::Intelligence => {
                let name = args["tool"].as_str().unwrap_or_default();
                if let Some(tool) = TOOLS.into_iter().find(|tool| tool.name() == name) {
                    let description = tool.details().0;
                    let schema = serde_json::to_string_pretty(&tool.schema()["inputSchema"])
                        .expect("tool schema is serializable");
                    return format!("{name}\n{description}\nCall directly as {name}.\n{schema}");
                }
                let mut lines = Vec::new();
                if !name.trim().is_empty() {
                    lines.push(format!(
                        "Magento tool '{name}' is unavailable in this session."
                    ));
                }
                lines.extend([
                    "Magento and Adobe Commerce MCP tools".into(),
                    "For a full description and argument schema, call magento_intelligence with the exact tool name.".into(),
                ]);
                let mut tools = TOOLS;
                tools.sort_by_key(|tool| tool.name());
                lines.extend(tools.map(|tool| {
                    let description = tool.details().0;
                    let summary = description.split(". ").next().unwrap_or(description);
                    format!("- {} (direct): {summary}", tool.name())
                }));
                lines.join("\n")
            }
        }
    }
}

struct Server {
    project: Project,
    initialized: bool,
}

impl Server {
    fn handle(&mut self, line: &[u8]) -> Option<Value> {
        let Ok(request) = serde_json::from_slice::<Value>(line) else {
            return Some(error(Value::Null, -32700, "Invalid JSON"));
        };
        let Some(method) = request["method"]
            .as_str()
            .filter(|_| request["jsonrpc"] == "2.0")
        else {
            return Some(error(Value::Null, -32600, "Invalid JSON-RPC request"));
        };
        let id = request.get("id")?.clone();
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        if !params.is_object() {
            return Some(error(id, -32602, "Expected named parameters"));
        }
        let response = match self.dispatch(method, &params) {
            Ok(result) => json!({"jsonrpc":"2.0", "id":id, "result":result}),
            Err((code, message)) => error(id, code, &message),
        };
        Some(response)
    }

    fn dispatch(
        &mut self,
        method: &str,
        params: &Value,
    ) -> std::result::Result<Value, (i32, String)> {
        match method {
            "initialize" if self.initialized => Err((-32600, "Already initialized".into())),
            "initialize" => {
                self.initialized = true;
                let version = params["protocolVersion"]
                    .as_str()
                    .filter(|value| VERSIONS.contains(value))
                    .unwrap_or(VERSIONS[0]);
                Ok(
                    json!({"protocolVersion":version,"capabilities":{"tools":{}},
                          "serverInfo":{"name":"magento-hce","version":"1"}}),
                )
            }
            "ping" => Ok(json!({})),
            _ if !self.initialized => Err((-32600, "Initialize the server first".into())),
            "tools/list" => Ok(json!({"tools":TOOLS.map(Tool::schema)})),
            "tools/call" => self.call(params),
            _ => Err((-32601, format!("Unknown method: {method}"))),
        }
    }

    fn call(&mut self, params: &Value) -> std::result::Result<Value, (i32, String)> {
        let name = params["name"].as_str().unwrap_or_default();
        let empty = json!({});
        let args = params.get("arguments").unwrap_or(&empty);
        let tool = TOOLS
            .into_iter()
            .find(|tool| tool.name() == name && args.is_object())
            .ok_or((-32602, "Unknown tool or invalid arguments".into()))?;
        let (_, properties, required) = tool.details();
        let args_object = args.as_object().expect("tool arguments are an object");
        if required
            .iter()
            .any(|field| !args_object.contains_key(*field))
            || args_object
                .keys()
                .any(|field| properties.get(field).is_none())
        {
            return Err((
                -32602,
                "Arguments do not match the advertised tool schema".into(),
            ));
        }
        let wrong_type = args_object.iter().find(|(field, value)| {
            if value.is_null()
                && matches!(
                    field.as_str(),
                    "enabled" | "cliToolCandidates" | "excludeGeneratedFiles"
                )
            {
                return false;
            }
            match properties[*field]["type"].as_str() {
                Some("boolean") => !value.is_boolean(),
                Some("array") => value.as_array().is_none_or(|items| {
                    matches!(tool, Tool::Skills) && items.iter().any(|item| !item.is_string())
                }),
                _ => !value.is_string(),
            }
        });
        if let Some((field, _)) = wrong_type {
            return Ok(tool_result(&format!("Invalid value for `{field}`."), true));
        }
        Ok(tool_result(&tool.call(&mut self.project, args), false))
    }
}

fn tool_result(text: &str, is_error: bool) -> Value {
    json!({"content":[{"type":"text","text":text}],"isError":is_error})
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

/// Serve newline-delimited JSON-RPC. Output is reserved for protocol messages.
pub fn serve(project: Project, mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let mut server = Server {
        project,
        initialized: false,
    };
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut overflow = false;
        loop {
            let buffer = input.fill_buf()?;
            if buffer.is_empty() {
                if line.is_empty() && !overflow {
                    return Ok(());
                }
                break;
            }
            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let length = newline.map_or(buffer.len(), |position| position + 1);
            overflow |= line.len() + length > MAX_LINE_BYTES;
            if !overflow {
                line.extend_from_slice(&buffer[..length]);
            }
            input.consume(length);
            if newline.is_some() {
                break;
            }
        }
        let reply = if overflow {
            Some(error(Value::Null, -32700, "Request exceeds size limit"))
        } else {
            server.handle(&line)
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

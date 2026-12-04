use std::{
    io::{BufRead, Write},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
};

use anyhow::Result;
use serde_json::{Value, json};

use crate::{cli_environment, diagnostics, inspect, magerun, project::Project, skills};

const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_LINE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy)]
enum Tool {
    Configure,
    DescribeCliEnvironment,
    Root,
    Diagnostics,
    Inspect,
    Intelligence,
    Magerun,
    Skills,
}

const TOOLS: [Tool; 8] = [
    Tool::Configure,
    Tool::DescribeCliEnvironment,
    Tool::Root,
    Tool::Diagnostics,
    Tool::Inspect,
    Tool::Intelligence,
    Tool::Magerun,
    Tool::Skills,
];

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Self::Configure => "configure_magento_project",
            Self::DescribeCliEnvironment => "describe_magento_cli_environment",
            Self::Root => "get_magento_root_path",
            Self::Diagnostics => "magento_diagnostics",
            Self::Inspect => "magento_inspect",
            Self::Intelligence => "magento_intelligence",
            Self::Magerun => "magento_magerun",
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
            Self::DescribeCliEnvironment => (
                "Describe project-local Magento, PHP, Composer and Magerun wrappers, Docker Compose priority, working directories, and DDEV configuration and commands. Reads project files and launcher metadata without running commands.",
                json!({}),
                &[],
            ),
            Self::Root => (
                "Read this HCE project's configured Magento root without changing settings or requiring indexing.",
                json!({}),
                &[],
            ),
            Self::Diagnostics => (
                "Check one project-relative XML file for Magento module declarations and default layout cacheability. Use mode=help for supported rules and limits. Results include severity and source ranges.",
                json!({"mode":{"type":"string"}, "filePath":{"type":"string"},
                    "ruleIds":{"type":"array","items":{"type":"string"}}, "limit":{"type":"integer"}}),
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
            Self::Magerun => (
                "Inspect the selected Magerun runtime. Use help or status for file detection and cached metadata, commands for a searchable catalogue, command_help for one installed command, and mcp_config for native MCP settings. Metadata requests may run bounded version, list, and help probes.",
                json!({"mode":{"type":"string"}, "command":{"type":"string"}, "search":{"type":"string"},
                    "offset":{"type":"integer"}, "limit":{"type":"integer"}, "refresh":{"type":"boolean"},
                    "include":{"type":"string"}, "exclude":{"type":"string"}}),
                &[],
            ),
            Self::Skills => (
                "Manage bundled Magento skills with help, read-only status, or explicit install. Select skills and a project, agents, Codex, or Claude target. Customized copies are preserved by default.",
                json!({"mode":{"type":"string"}, "skills":{"type":"array","items":{"type":"string"}},
                    "agentTarget":{"type":"string"}, "overwrite":{"type":"boolean"}}),
                &[],
            ),
        }
    }

    fn schema(self) -> Value {
        let (description, properties, required) = self.details();
        let mut schema = json!({"name":self.name(), "description":description,
            "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}});
        if matches!(
            self,
            Self::Diagnostics | Self::DescribeCliEnvironment | Self::Magerun
        ) {
            schema["annotations"] = json!({"readOnlyHint":true});
        }
        schema
    }

    fn call(self, server: &mut Server, args: &Value, cancelled: &AtomicBool) -> String {
        let project = &mut server.project;
        match self {
            Self::Configure => project.configure(args).to_string(),
            Self::DescribeCliEnvironment => cli_environment::describe(project).to_string(),
            Self::Root => project.root().to_string(),
            Self::Diagnostics => diagnostics::execute(project, args).to_string(),
            Self::Inspect => inspect::inspect(project, args),
            Self::Skills => skills::execute(&project.path, args),
            Self::Magerun => server.magerun.execute(project, args, cancelled).to_string(),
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
    magerun: magerun::Service,
}

impl Server {
    fn handle(&mut self, request: Value, cancelled: &AtomicBool) -> Option<Value> {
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
        let response = match self.dispatch(method, &params, cancelled) {
            Ok(result) => json!({"jsonrpc":"2.0", "id":id, "result":result}),
            Err((code, message)) => error(id, code, &message),
        };
        Some(response)
    }

    fn dispatch(
        &mut self,
        method: &str,
        params: &Value,
        cancelled: &AtomicBool,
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
            "tools/call" => self.call(params, cancelled),
            _ => Err((-32601, format!("Unknown method: {method}"))),
        }
    }

    fn call(
        &mut self,
        params: &Value,
        cancelled: &AtomicBool,
    ) -> std::result::Result<Value, (i32, String)> {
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
                    matches!(tool, Tool::Skills | Tool::Diagnostics)
                        && items.iter().any(|item| !item.is_string())
                }),
                Some("integer") => !value.is_i64() && !value.is_u64(),
                _ => !value.is_string(),
            }
        });
        if let Some((field, _)) = wrong_type {
            return Ok(tool_result(&format!("Invalid value for `{field}`."), true));
        }
        Ok(tool_result(&tool.call(self, args, cancelled), false))
    }
}

fn tool_result(text: &str, is_error: bool) -> Value {
    json!({"content":[{"type":"text","text":text}],"isError":is_error})
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

enum Input {
    Request(Value, Arc<AtomicBool>),
    Error(&'static str),
}

/// Serve newline-delimited JSON-RPC. Output is reserved for protocol messages.
/// Read notifications independently so cancellation can reach an active tool.
pub fn serve(
    project: Project,
    input: impl BufRead + Send + 'static,
    mut output: impl Write,
) -> Result<()> {
    let mut server = Server {
        project,
        initialized: false,
        magerun: magerun::Service::default(),
    };
    let (sender, receiver) = mpsc::sync_channel(16);
    thread::spawn(move || {
        if let Err(failure) = read_inputs(input, &sender) {
            let _ = sender.send(Err(failure));
        }
    });
    for input in receiver {
        let reply = match input? {
            Input::Request(request, cancelled) => server.handle(request, &cancelled),
            Input::Error(message) => Some(error(Value::Null, -32700, message)),
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
    Ok(())
}

fn read_inputs(mut input: impl BufRead, sender: &SyncSender<Result<Input>>) -> Result<()> {
    // Registration belongs to the reader. Weak tokens expire when the dispatcher
    // completes a request, so even reused request IDs have no stale active token.
    let mut pending = Vec::<(Value, Weak<AtomicBool>)>::new();
    let mut line = Vec::new();
    while let Some(overflow) = read_line(&mut input, &mut line)? {
        let message = if overflow {
            Input::Error("Request exceeds size limit")
        } else if let Ok(request) = serde_json::from_slice::<Value>(&line) {
            if request["jsonrpc"] == "2.0"
                && request["method"] == "notifications/cancelled"
                && request.get("id").is_none()
            {
                if let Some(id) = request["params"].get("requestId") {
                    for (request_id, token) in &pending {
                        if request_id == id
                            && let Some(token) = token.upgrade()
                        {
                            token.store(true, Ordering::Relaxed);
                        }
                    }
                }
                continue;
            }
            let cancelled = Arc::new(AtomicBool::new(false));
            pending.retain(|(_, token)| token.strong_count() > 0);
            if let Some(id) = request.get("id") {
                pending.push((id.clone(), Arc::downgrade(&cancelled)));
            }
            Input::Request(request, cancelled)
        } else {
            Input::Error("Invalid JSON")
        };
        if sender.send(Ok(message)).is_err() {
            break;
        }
    }
    Ok(())
}

fn read_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> std::io::Result<Option<bool>> {
    line.clear();
    let mut overflow = false;
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            return Ok((!line.is_empty() || overflow).then_some(overflow));
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let length = newline.map_or(buffer.len(), |position| position + 1);
        overflow |= line.len() + length > MAX_LINE_BYTES;
        if !overflow {
            line.extend_from_slice(&buffer[..length]);
        }
        input.consume(length);
        if newline.is_some() {
            return Ok(Some(overflow));
        }
    }
}

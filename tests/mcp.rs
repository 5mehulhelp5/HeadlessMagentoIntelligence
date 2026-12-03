use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Mcp {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    id: u64,
}

impl Mcp {
    fn start(project: &Path, state: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_magento-intelligence"))
            .arg("serve")
            .arg("--project")
            .arg(project)
            .arg("--state-dir")
            .arg(state)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input,
            output,
            id: 100,
        }
    }

    fn send(&mut self, data: &str) {
        writeln!(self.input, "{data}").unwrap();
        self.input.flush().unwrap();
    }

    fn receive(&mut self) -> Value {
        let mut line = String::new();
        assert!(
            self.output.read_line(&mut line).unwrap() > 0,
            "server closed stdout"
        );
        serde_json::from_str(&line).unwrap()
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(
            &json!({"jsonrpc":"2.0", "id":self.id,"method":method,"params":params}).to_string(),
        );
        let value = self.receive();
        assert_eq!(value["id"], self.id);
        value
    }

    fn initialize(&mut self) {
        let reply = self.request("initialize", json!({"protocolVersion":"unknown"}));
        assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
        self.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    }

    fn call(&mut self, name: &str, args: Value) -> String {
        text(&self.request("tools/call", json!({"name":name,"arguments":args}))).to_owned()
    }

    fn json(&mut self, name: &str, args: Value) -> Value {
        serde_json::from_str(&self.call(name, args)).unwrap()
    }

    fn module(&mut self, name: &str) -> Value {
        self.inspect(json!({"moduleName":name,"format":"json"}))
    }

    fn inspect(&mut self, parameters: Value) -> Value {
        self.json(
            "magento_inspect",
            json!({"mode":"query","queryType":"module","parametersJson":parameters.to_string()}),
        )
    }

    fn configure(&mut self) -> Value {
        self.json(
            "configure_magento_project",
            json!({"action":"configure","magentoPath":"src","enabled":true}),
        )
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn text(reply: &Value) -> &str {
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(reply["result"]["content"][0]["type"], "text");
    reply["result"]["content"][0]["text"].as_str().unwrap()
}

fn write_module(project: &Path, path: &str, name: &str) -> PathBuf {
    let path = project.join(path).join("etc/module.xml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, format!("<config><module name='{name}'/></config>")).unwrap();
    path
}

fn await_reply(mut query: impl FnMut() -> Value, mut matches: impl FnMut(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let reply = query();
        if matches(&reply) {
            return reply;
        };
        assert!(Instant::now() < deadline, "last reply: {reply}");
        thread::sleep(Duration::from_millis(40));
    }
}

#[test]
fn stdio_replays_pinned_hce_module_contract() {
    let samples: Value =
        serde_json::from_str(include_str!("fixtures/hce-release-contract.json")).unwrap();
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    for (package, name) in [
        ("module-catalog", "Magento_Catalog"),
        ("module-catalog-graph-ql", "Magento_CatalogGraphQl"),
        (
            "module-catalog-rule-configurable",
            "Magento_CatalogRuleConfigurable",
        ),
    ] {
        write_module(
            project.path(),
            &format!("src/vendor/magento/{package}"),
            name,
        );
    }
    fs::create_dir_all(
        project
            .path()
            .join("src/vendor/magento/module-catalog/view"),
    )
    .unwrap();

    let mut server = Mcp::start(project.path(), state.path());
    for name in ["initialize", "invalid_tool_arguments"] {
        server.send(&samples[name]["request"].to_string());
        assert_eq!(server.receive(), samples[name]["reply"]);
    }
    let advertised = server.request("tools/list", json!({}));
    let advertised = advertised["result"]["tools"].as_array().unwrap();
    let legacy_tools = samples["tools_list"]["reply"]["result"]["tools"]
        .as_array()
        .unwrap();
    assert_eq!(advertised.len(), 4);
    for tool in advertised {
        let legacy = legacy_tools
            .iter()
            .find(|legacy| legacy["name"] == tool["name"])
            .unwrap();
        assert_eq!(tool["inputSchema"], legacy["inputSchema"]);
    }
    let catalog = server.call("magento_intelligence", json!({}));
    for line in text(&samples["intelligence_catalog"]["reply"])
        .lines()
        .take(2)
    {
        assert!(catalog.contains(line), "{catalog}");
    }
    assert!(catalog.contains("- magento_inspect (direct):"));
    assert!(!catalog.contains("magento_diagnostics"));
    let schema = server.call("magento_intelligence", json!({"tool":"magento_inspect"}));
    assert!(schema.contains("Call directly as magento_inspect."));
    let help = server.call("magento_inspect", json!({"mode":"help"}));
    assert!(help.contains("- `module`:"));
    assert!(!help.contains("module_dependencies"));
    assert!(!state.path().join("index-v1").exists());
    assert_eq!(server.configure()["status"], "ok");
    assert!(!state.path().join("index-v1").exists());

    for name in [
        "vendor_module_text",
        "module_path_filter",
        "module_no_matches",
        "module_invalid_filter",
        "module_prefix_page",
    ] {
        server.send(&samples[name]["request"].to_string());
        let reply = server.receive();
        let expected = &samples[name]["reply"];
        assert_eq!(reply["id"], expected["id"]);
        if name == "vendor_module_text" {
            assert_eq!(text(&reply), text(expected));
            continue;
        }
        let mut actual: Value = serde_json::from_str(text(&reply)).unwrap();
        let mut baseline: Value = serde_json::from_str(text(expected)).unwrap();
        if name == "module_prefix_page" {
            let legacy_cursor = baseline["nextCursor"].take();
            let cursor = actual["nextCursor"].take();
            assert!(cursor.is_string());
            let next = server.inspect(
                json!({"moduleName":"Magento_Catalog","format":"json","limit":1,"cursor":cursor}),
            );
            assert_eq!(next["offset"], 1);
            assert_eq!(next["records"][0]["name"], "Magento_CatalogGraphQl");
            let stale = server.inspect(
                json!({"moduleName":"Magento_Catalog","format":"json","cursor":legacy_cursor}),
            );
            assert_eq!(stale["status"], "stale_cursor");
        }
        assert_eq!(actual, baseline, "{name}");
    }
}

#[test]
fn stdio_configures_nested_checkout_and_observes_saved_changes() {
    let project = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let alpha = write_module(project.path(), "src/app/code/Case/Alpha", "Case_Alpha");
    write_module(project.path(), "src/app/code/Case/Beta", "Case_Beta");
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();

    assert_eq!(server.module("Case_")["status"], "unavailable");
    assert_eq!(
        server.json("get_magento_root_path", json!({}))["status"],
        "unconfigured"
    );
    let configured = server.json(
        "configure_magento_project",
        json!({
            "action":"configure","magentoPath":"src","enabled":true,
            "cliToolCandidates":["./bin/magento","bin/magento",r"tools\wrapper"]
        }),
    );
    assert_eq!(configured["settings"]["revision"], 1);
    assert_eq!(
        configured["settings"]["cliToolCandidates"],
        json!(["bin/magento", "tools/wrapper"])
    );
    let settings = PathBuf::from(configured["settingsFile"].as_str().unwrap());
    let before = fs::read(&settings).unwrap();
    let bad_root = server.json(
        "configure_magento_project",
        json!({"action":"configure",
        "magentoPath":outside.path(), "enabled":true}),
    );
    assert_eq!(bad_root["status"], "invalid_request");
    assert_eq!(fs::read(&settings).unwrap(), before);

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), project.path().join("escape")).unwrap();
        let bad_root = server.json(
            "configure_magento_project",
            json!({"action":"configure","magentoPath":"escape","enabled":true}),
        );
        assert_eq!(bad_root["status"], "invalid_request");
        assert_eq!(fs::read(&settings).unwrap(), before);
    }

    let unsupported = server.json(
        "configure_magento_project",
        json!({
            "action":"configure","excludeGeneratedFiles":false
        }),
    );
    assert_eq!(unsupported["status"], "unsupported_capability");
    assert_eq!(fs::read(&settings).unwrap(), before);
    let active_root = server.json("get_magento_root_path", json!({}));
    assert_eq!(
        active_root["magentoPath"],
        configured["settings"]["magentoPath"]
    );
    let unported = server.json("magento_inspect", json!({
        "mode":"query","queryType":"module_dependencies","parametersJson":"{\"format\":\"json\"}"
    }));
    assert_eq!(unported["status"], "unavailable");

    let first = server.inspect(json!({"moduleName":"Case_", "format":"json","limit":1}));
    assert_eq!(first["total"], 2);
    let cursor = first["nextCursor"].clone();
    assert!(cursor.is_string());

    fs::write(&alpha, "<config><module name='Case_Renamed'/></config>").unwrap();
    let changed = await_reply(
        || server.module("Case_Renamed"),
        |reply| reply["total"] == 1,
    );
    assert_eq!(changed["records"][0]["path"], "src/app/code/Case/Alpha");
    assert_eq!(server.module("Case_Alpha")["status"], "no_matches");
    let stale = server.inspect(json!({"moduleName":"Case_","format":"json","cursor":cursor}));
    assert_eq!(stale["status"], "stale_cursor");

    fs::write(&alpha, "<config><module name='Case_Renamed'></config>").unwrap();
    let partial = await_reply(
        || server.module("Case_Renamed"),
        |reply| reply["status"] == "partial",
    );
    assert_eq!(partial["total"], 0);
    assert_eq!(partial["complete"], false);
    assert_eq!(
        partial["incompleteSources"],
        json!(["src/app/code/Case/Alpha/etc/module.xml"])
    );
    assert_eq!(
        server.inspect(
            json!({"moduleName":"Case_Beta","format":"json","path":"src/app/code/Case/Beta"})
        )["status"],
        "ok"
    );

    drop(server);
    write_module(project.path(), "src/app/code/Case/Alpha", "Case_Recovered");
    let mut restarted = Mcp::start(project.path(), state.path());
    restarted.initialize();
    assert_eq!(
        restarted.json("configure_magento_project", json!({}))["settings"],
        configured["settings"]
    );
    assert_eq!(restarted.module("Case_Recovered")["total"], 1);
    assert_eq!(restarted.module("Case_Renamed")["status"], "no_matches");

    let mut isolated = Mcp::start(outside.path(), state.path());
    isolated.initialize();
    assert_eq!(isolated.module("Case_Recovered")["status"], "unavailable");
}

#[test]
fn stdio_handles_notifications_and_invalid_frames() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.send("{");
    assert_eq!(server.receive()["error"]["code"], -32700);
    assert_eq!(
        server.request("tools/list", json!({}))["error"]["code"],
        -32600
    );
    server.initialize();
    assert_eq!(server.request("ping", json!({}))["result"], json!({}));
    assert_eq!(
        server.request("initialize", json!({}))["error"]["code"],
        -32600
    );
    assert_eq!(
        server.request("unknown", json!({}))["error"]["code"],
        -32601
    );
    server.send(&"a".repeat(1024 * 1024));
    assert_eq!(server.receive()["error"]["code"], -32700);
    assert_eq!(server.request("ping", json!({}))["result"], json!({}));
}

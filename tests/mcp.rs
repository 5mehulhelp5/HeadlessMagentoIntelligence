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

const SKILL_BUNDLES: [(&str, &[u8]); 3] = [
    (
        "magento-inspect",
        include_bytes!("../skills/magento-inspect/SKILL.md"),
    ),
    (
        "magento-scaffold",
        include_bytes!("../skills/magento-scaffold/SKILL.md"),
    ),
    (
        "magento-magerun",
        include_bytes!("../skills/magento-magerun/SKILL.md"),
    ),
];

const CACHE_RULE: &str = "CacheableFalseInDefaultLayoutInspection";
const MODULE_RULE: &str = "ModuleDeclarationInModuleXmlInspection";
const LAYOUT_PATH: &str = "src/app/code/Acme/Catalog/view/frontend/layout/default.xml";
const MODULE_PATH: &str = "src/app/code/Acme/Catalog/etc/module.xml";

struct Mcp {
    child: Child,
    input: Option<ChildStdin>,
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
            input: Some(input),
            output,
            id: 100,
        }
    }

    fn send(&mut self, data: &str) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{data}").unwrap();
        input.flush().unwrap();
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

    fn diagnostics(&mut self, path: &str) -> Value {
        self.json(
            "magento_diagnostics",
            json!({"mode":"check","filePath":path}),
        )
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.input.take());
        // Let the server exit on EOF so instrumented binaries can flush coverage.
        let deadline = Instant::now() + Duration::from_secs(1);
        while let Ok(None) = self.child.try_wait() {
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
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

fn write_file(project: &Path, path: &str, contents: impl AsRef<[u8]>) -> PathBuf {
    let path = project.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, contents).unwrap();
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
    assert_eq!(advertised.len(), 6);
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
    assert!(catalog.contains("- magento_diagnostics (direct):"));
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
fn stdio_advertises_read_only_diagnostics_help_without_project_setup() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let tools = server.request("tools/list", json!({}));
    let tool = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "magento_diagnostics")
        .unwrap();
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    let help = server.json("magento_diagnostics", json!({}));
    assert_eq!(help["tool"], "magento_diagnostics");
    assert_eq!(help["modes"], json!(["help", "check"]));
    assert_eq!(help["rules"][0]["ruleId"], MODULE_RULE);
    assert_eq!(help["rules"][1]["ruleId"], CACHE_RULE);
    assert_eq!(help["limits"]["fileBytes"], 1_048_576);
    assert_eq!(help["limits"]["xmlNodes"], 50_000);
    assert_eq!(help["limits"]["collectedFindings"], 1_000);
    assert_eq!(server.diagnostics(LAYOUT_PATH)["status"], "disabled");
    assert!(!state.path().join("settings").exists());
    assert!(!state.path().join("index-v1").exists());
}

#[test]
fn stdio_replays_vendor_diagnostic_replies_without_opening_an_index() {
    let samples: Value =
        serde_json::from_str(include_str!("fixtures/hce-release-contract.json")).unwrap();
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    for (sample, xml) in [
        (
            "vendor_diagnostics",
            "<page><body><block name=\"example\" cacheable=\"false\"/></body></page>",
        ),
        (
            "vendor_module_diagnostics",
            "<config><module name=\"Wrong_Module\"/></config>",
        ),
    ] {
        let captured = &samples[sample];
        let args = &captured["request"]["params"]["arguments"];
        let file = write_file(project.path(), args["filePath"].as_str().unwrap(), xml);
        assert_eq!(server.configure()["status"], "ok");
        server.send(&captured["request"].to_string());
        let mut actual: Value = serde_json::from_str(text(&server.receive())).unwrap();
        let mut expected: Value = serde_json::from_str(text(&captured["reply"])).unwrap();
        assert!(actual["processedElements"].as_u64().unwrap() > 0);
        actual.as_object_mut().unwrap().remove("processedElements");
        expected
            .as_object_mut()
            .unwrap()
            .remove("processedElements");
        assert_eq!(actual, expected, "{sample}");
        assert_eq!(fs::read_to_string(file).unwrap(), xml);
    }
    assert!(!state.path().join("index-v1").exists());
}

#[test]
fn stdio_reports_only_editable_module_declarations_at_the_quoted_value() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let xml = "<config>\n  <module name='Wrong_Name' setup_version='2.0'><sequence><module name='Other_Dependency'/></sequence></module>\n</config>";
    let file = write_file(project.path(), MODULE_PATH, xml);
    let root_file = write_file(project.path(), "src/etc/module.xml", xml);
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");

    let reply = server.diagnostics(MODULE_PATH);
    assert_eq!(server.diagnostics(&format!("./{MODULE_PATH}")), reply);
    let records = reply["diagnostics"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record["ruleId"], MODULE_RULE);
    assert_eq!(record["severity"], "error");
    assert_eq!(record["path"], MODULE_PATH);
    assert_eq!(
        record["message"],
        "Provided module name \"Wrong_Name\" does not match expected \"Acme_Catalog\""
    );
    let start = xml.find("'Wrong_Name'").unwrap();
    assert_eq!(
        record["range"]["start"],
        json!({"offset":start,"line":2,"column":16})
    );
    assert_eq!(
        record["range"]["end"]["offset"],
        start + "'Wrong_Name'".len()
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), xml);
    assert_eq!(
        server.diagnostics("src/etc/module.xml")["diagnostics"],
        json!([])
    );
    assert_eq!(fs::read_to_string(root_file).unwrap(), xml);

    for name in ["Acme_Catalog", "  "] {
        fs::write(&file, xml.replace("Wrong_Name", name)).unwrap();
        assert_eq!(server.diagnostics(MODULE_PATH)["diagnostics"], json!([]));
    }
}

#[test]
fn stdio_reports_layout_ranges_in_utf16_and_reads_saved_edits() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let xml = "<page>\n  <body>\n    <referenceBlock name='🛒' cacheable = 'false'/>\n    <container cacheable='false'/>\n    <block cacheable='true'/>\n  </body>\n</page>";
    let file = write_file(project.path(), LAYOUT_PATH, xml.replace('\n', "\r\n"));
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");

    let reply = server.diagnostics(LAYOUT_PATH);
    let records = reply["diagnostics"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    let attr = "cacheable = 'false'";
    let prefix = &xml[..xml.find(attr).unwrap()];
    let start = prefix.encode_utf16().count();
    let column = prefix.rsplit('\n').next().unwrap().encode_utf16().count() + 1;
    assert_eq!(
        records[0]["range"],
        json!({
            "start":{"offset":start,"line":3,"column":column},
            "end":{"offset":start+attr.len(),"line":3,"column":column+attr.len()},
        })
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        xml.replace('\n', "\r\n")
    );
    fs::write(&file, xml.replace(attr, "cacheable='true'")).unwrap();
    assert_eq!(server.diagnostics(LAYOUT_PATH)["diagnostics"], json!([]));
    fs::write(&file, "<page><body></page>").unwrap();
    let malformed = server.diagnostics(LAYOUT_PATH);
    assert_eq!(malformed["status"], "invalid_xml");
    assert_eq!(malformed["complete"], false);
    assert_eq!(malformed["diagnostics"], json!([]));
}

#[test]
fn stdio_applies_xml_suppressions_and_keeps_rule_selection_distinct() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let xml = format!(
        "<page><body><!--suppress Unrelated,{CACHE_RULE} --><referenceBlock cacheable='false'/>\n\
         <!-- suppress ALL --><referenceContainer><block cacheable='false'/></referenceContainer>\n\
         <!--suppress Unrelated --><block name='reported' cacheable='false'/></body></page>"
    );
    write_file(project.path(), LAYOUT_PATH, &xml);
    write_file(
        project.path(),
        "src/other.xml",
        "<page><block cacheable='false'/></page>",
    );
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");

    let reply = server.diagnostics(LAYOUT_PATH);
    assert_eq!(reply["collectedFindings"], 1);
    assert_eq!(
        reply["diagnostics"][0]["range"]["start"]["offset"],
        xml.rfind("cacheable='false'").unwrap()
    );
    assert_eq!(reply["ruleIds"], json!([CACHE_RULE]));
    assert_eq!(
        reply["skippedRules"],
        json!([{"ruleId":MODULE_RULE,"reason":"not_applicable"}])
    );
    let selected = server.json(
        "magento_diagnostics",
        json!({"mode":"check","filePath":LAYOUT_PATH,"ruleIds":[MODULE_RULE,MODULE_RULE]}),
    );
    assert_eq!(selected["status"], "ok");
    assert_eq!(selected["diagnostics"], json!([]));
    assert_eq!(selected["ruleIds"], json!([]));
    assert_eq!(selected["skippedRules"], reply["skippedRules"]);
    assert_eq!(
        server.diagnostics("src/other.xml")["skippedRules"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn stdio_diagnostic_limits_report_incomplete_results() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let file = write_file(project.path(), LAYOUT_PATH, "<page/>");
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    assert_eq!(server.configure()["status"], "ok");

    fs::write(
        &file,
        format!("<page>{}</page>", "<block cacheable='false'/>".repeat(26)),
    )
    .unwrap();
    let default_limit = server.diagnostics(LAYOUT_PATH);
    assert_eq!(default_limit["status"], "partial");
    assert_eq!(default_limit["complete"], false);
    assert_eq!(default_limit["successful"], false);
    assert_eq!(default_limit["truncated"], true);
    assert_eq!(default_limit["collectedFindings"], 26);
    assert_eq!(default_limit["diagnostics"].as_array().unwrap().len(), 25);

    fs::write(
        &file,
        format!(
            "<page>{}</page>",
            "<block cacheable='false'/>".repeat(1_002)
        ),
    )
    .unwrap();
    let findings = server.json(
        "magento_diagnostics",
        json!({"mode":"check","filePath":LAYOUT_PATH,"limit":100}),
    );
    assert_eq!(findings["status"], "partial");
    assert_eq!(findings["collectedFindings"], 1_000);
    assert_eq!(findings["diagnostics"].as_array().unwrap().len(), 100);

    fs::write(&file, format!("<page>{}</page>", "<item/>".repeat(50_001))).unwrap();
    let nodes = server.diagnostics(LAYOUT_PATH);
    assert_eq!(nodes["status"], "partial");
    assert_eq!(nodes["truncated"], true);
    assert_eq!(nodes["complete"], false);

    fs::write(&file, format!("<page>{}</page>", " ".repeat(1_048_576))).unwrap();
    assert_eq!(server.diagnostics(LAYOUT_PATH)["status"], "file_too_large");
}

#[test]
fn stdio_rejects_invalid_diagnostic_inputs_and_unavailable_files() {
    let project = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let layout = write_file(project.path(), LAYOUT_PATH, "<page/>");
    write_file(project.path(), "src/README.txt", "<page/>");
    write_file(project.path(), "src/invalid.xml", [0xff]);
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let configured = server.configure();
    assert_eq!(configured["status"], "ok");
    for args in [
        json!({"mode":"replace","filePath":LAYOUT_PATH}),
        json!({"mode":"check"}),
        json!({"mode":"check","filePath":"src/../file.xml"}),
        json!({"mode":"check","filePath":layout}),
        json!({"mode":"check","filePath":"src/absent.xml"}),
        json!({"mode":"check","filePath":"src"}),
        json!({"mode":"check","filePath":LAYOUT_PATH,"limit":0}),
        json!({"mode":"check","filePath":LAYOUT_PATH,"limit":101}),
        json!({"mode":"check","filePath":LAYOUT_PATH,"limit":u64::MAX}),
        json!({"mode":"check","filePath":LAYOUT_PATH,"ruleIds":["UnknownRule"]}),
    ] {
        let reply = server.json("magento_diagnostics", args.clone());
        assert_eq!(reply["status"], "invalid_request", "{args}");
        assert_eq!(reply["complete"], false);
    }
    for args in [
        json!({"mode":"check","filePath":LAYOUT_PATH,"limit":1.5}),
        json!({"mode":"check","filePath":LAYOUT_PATH,"ruleIds":[17]}),
    ] {
        let reply = server.request(
            "tools/call",
            json!({"name":"magento_diagnostics","arguments":args}),
        );
        assert_eq!(reply["result"]["isError"], true, "{reply}");
    }
    assert_eq!(
        server.diagnostics("src/README.txt")["status"],
        "unsupported_file"
    );
    assert_eq!(
        server.diagnostics("src/invalid.xml")["status"],
        "invalid_xml"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let other = write_file(outside.path(), "outside.xml", "<page/>");
        std::os::unix::fs::symlink(other, project.path().join("src/escape.xml")).unwrap();
        assert_eq!(
            server.diagnostics("src/escape.xml")["status"],
            "invalid_request"
        );
        if unsafe { libc::geteuid() } != 0 {
            let original = fs::metadata(&layout).unwrap().permissions();
            fs::set_permissions(&layout, fs::Permissions::from_mode(0o000)).unwrap();
            let unavailable = server.diagnostics(LAYOUT_PATH);
            fs::set_permissions(&layout, original).unwrap();
            assert_eq!(unavailable["status"], "file_unavailable");
            assert_eq!(unavailable["complete"], false);
        }
    }
    fs::rename(project.path().join("src"), project.path().join("relocated")).unwrap();
    assert_eq!(
        server.diagnostics(LAYOUT_PATH)["status"],
        "invalid_configuration"
    );
    fs::write(configured["settingsFile"].as_str().unwrap(), b"{").unwrap();
    let invalid_settings = server.diagnostics(LAYOUT_PATH);
    assert_eq!(invalid_settings["status"], "invalid_configuration");
    assert!(
        invalid_settings["message"]
            .as_str()
            .unwrap()
            .contains("Invalid stored settings")
    );
}

#[test]
fn stdio_discovers_skills_and_keeps_help_and_status_read_only() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();

    let samples: Value =
        serde_json::from_str(include_str!("fixtures/hce-release-contract.json")).unwrap();
    let legacy = &samples["tools_list"]["reply"]["result"]["tools"];
    let definition = |tools: &Value| {
        tools
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "magento_skills")
            .cloned()
    };
    let tools = server.request("tools/list", json!({}));
    assert_eq!(
        definition(&tools["result"]["tools"]).expect("Rust skills definition")["inputSchema"],
        definition(legacy).expect("captured skills definition")["inputSchema"],
    );
    let catalog = server.call("magento_intelligence", json!({}));
    assert!(catalog.contains("- magento_skills (direct):"), "{catalog}");
    let help = server.call(
        "magento_skills",
        json!({"mode":"help","agentTarget":"unused"}),
    );
    assert!(help.contains("mode=install"), "{help}");
    assert!(help.contains("AGENTS.md"), "{help}");
    let status = server.call("magento_skills", json!({}));
    assert!(status.starts_with("Magento agent skills status (read-only)\n"));
    for (name, _) in SKILL_BUNDLES {
        assert!(status.contains(&format!("{name}: missing")), "{status}");
    }
    assert_eq!(
        server.call(
            "magento_skills",
            json!({"mode":"status","skills":["magento-inspect"],"overwrite":true}),
        ),
        status,
    );
    assert_eq!(fs::read_dir(project.path()).unwrap().count(), 0);
    assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);
}

#[test]
fn stdio_skill_guidance_uses_rust_capability_discovery() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();

    let tools = server.request("tools/list", json!({}));
    let description = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "magento_skills")
        .unwrap()["description"]
        .as_str()
        .unwrap();
    let help = server.call("magento_skills", json!({"mode":"help"}));
    let installed = server.call(
        "magento_skills",
        json!({"mode":"install","skills":["magento-inspect","magento-magerun","magento-scaffold"]}),
    );
    assert!(installed.contains("Skill installation result: success"));
    let inspect =
        fs::read_to_string(project.path().join("skills/magento-inspect/SKILL.md")).unwrap();
    assert!(inspect.contains("When the server advertises `magento_maintenance`"));
    let mut guidance = vec![description.to_owned(), help, installed];
    for (name, _) in SKILL_BUNDLES {
        let guide = project.path().join("skills").join(name).join("SKILL.md");
        guidance.push(fs::read_to_string(guide).unwrap());
    }

    for text in guidance {
        let lower = text.to_ascii_lowercase();
        for legacy in [
            "hce",
            "intellij",
            "webstorm",
            "phpstorm",
            "jetbrains",
            "execute_tool",
            "wait-for-highwatermark",
        ] {
            assert!(!lower.contains(legacy), "Unexpected {legacy} in {text}");
        }
    }
}

#[test]
fn stdio_installs_exact_skill_bundles_into_each_target() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let canonical_project = project.path().canonicalize().unwrap();
    let rules = b"# Local project instructions\r\nKeep this file.\r\n";
    fs::write(project.path().join("AGENTS.md"), rules).unwrap();
    fs::create_dir(project.path().join("src")).unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let configured = server.configure();
    assert_eq!(configured["status"], "ok");
    let settings = PathBuf::from(configured["settingsFile"].as_str().unwrap());
    let original_settings = fs::read(&settings).unwrap();

    for (target, folder) in [
        ("project", "skills"),
        ("agents", ".agents/skills"),
        ("codex", ".codex/skills"),
        ("claude", ".claude/skills"),
    ] {
        let args = json!({
            "mode":"install",
            "skills":["magento-inspect","magento-magerun","magento-scaffold","magento-inspect"],
            "agentTarget":target,
        });
        let installed = server.call("magento_skills", args.clone());
        assert!(
            installed.contains("Skill installation result: success"),
            "{installed}"
        );
        let timestamp = std::time::UNIX_EPOCH + Duration::from_secs(60);
        for (name, contents) in SKILL_BUNDLES {
            let relative = format!("{folder}/{name}/SKILL.md");
            let path = canonical_project.join(&relative);
            assert_eq!(fs::read(&path).unwrap(), contents);
            let row = format!("{name}: installed — {}", path.display());
            assert_eq!(installed.lines().filter(|line| *line == row).count(), 1);
            assert!(
                installed.contains(&format!("[{name}]({relative})")),
                "{installed}"
            );
            fs::File::open(&path)
                .unwrap()
                .set_modified(timestamp)
                .unwrap();
        }
        let unchanged = server.call("magento_skills", args);
        let status = server.call("magento_skills", json!({"agentTarget":target}));
        for (name, _) in SKILL_BUNDLES {
            let path = canonical_project.join(folder).join(name).join("SKILL.md");
            assert!(
                unchanged.contains(&format!("{name}: unchanged")),
                "{unchanged}"
            );
            assert!(status.contains(&format!("{name}: identical")), "{status}");
            assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), timestamp);
        }
    }
    assert_eq!(fs::read(project.path().join("AGENTS.md")).unwrap(), rules);
    assert_eq!(fs::read(settings).unwrap(), original_settings);
    assert_eq!(fs::read_dir(project.path().join("src")).unwrap().count(), 0);
    assert!(!state.path().join("index-v1").exists());
}

#[test]
fn stdio_preserves_custom_skills_until_explicit_overwrite() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let custom = project.path().join("skills/magento-magerun/SKILL.md");
    fs::create_dir_all(custom.parent().unwrap()).unwrap();
    fs::write(&custom, b"Team-specific instructions").unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();

    let status = server.call("magento_skills", json!({}));
    assert!(status.contains("magento-magerun: different"), "{status}");
    let mut customized = SKILL_BUNDLES[2].1.to_vec();
    customized[0] = b'#';
    fs::write(&custom, &customized).unwrap();
    let mut args = json!({"mode":"install","skills":["magento-inspect","magento-magerun"]});
    let blocked = server.call("magento_skills", args.clone());
    assert!(blocked.contains("Customized skill preserved"), "{blocked}");
    assert_eq!(fs::read(&custom).unwrap(), customized);
    assert!(!project.path().join("skills/magento-inspect").exists());

    args["overwrite"] = json!(true);
    let replaced = server.call("magento_skills", args);
    assert!(replaced.contains("magento-magerun: updated"), "{replaced}");
    assert!(
        replaced.contains("magento-inspect: installed"),
        "{replaced}"
    );
    assert_eq!(fs::read(custom).unwrap(), SKILL_BUNDLES[2].1);
    assert!(!project.path().join("AGENTS.md").exists());
    assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);
}

#[test]
fn stdio_concurrent_skill_installs_leave_one_intact_bundle() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut first = Mcp::start(project.path(), state.path());
    let mut second = Mcp::start(project.path(), state.path());
    first.initialize();
    second.initialize();
    let start = std::sync::Barrier::new(2);
    let install = |mut server: Mcp| {
        start.wait();
        server.call(
            "magento_skills",
            json!({"mode":"install","skills":["magento-inspect"]}),
        )
    };
    let (a, b) = thread::scope(|scope| {
        let a = scope.spawn(|| install(first));
        let b = scope.spawn(|| install(second));
        (a.join().unwrap(), b.join().unwrap())
    });
    for reply in [&a, &b] {
        assert!(
            reply.contains("Skill installation result: success"),
            "{reply}"
        );
    }
    let installed = [&a, &b]
        .into_iter()
        .filter(|reply| reply.contains("magento-inspect: installed"))
        .count();
    let unchanged = [&a, &b]
        .into_iter()
        .filter(|reply| reply.contains("magento-inspect: unchanged"))
        .count();
    assert_eq!((installed, unchanged), (1, 1), "{a}\n{b}");
    let folder = project.path().join("skills/magento-inspect");
    let contents = fs::read(folder.join("SKILL.md")).unwrap();
    assert_eq!(contents, SKILL_BUNDLES[0].1);
    assert_eq!(fs::read_dir(folder).unwrap().count(), 1);
}

#[test]
fn stdio_rejects_invalid_skill_requests_before_installation() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    for (args, expected) in [
        (json!({"mode":"preview"}), "Unknown mode 'preview'"),
        (json!({"mode":"install"}), "non-empty skills array"),
        (
            json!({"mode":"install","skills":[]}),
            "non-empty skills array",
        ),
        (
            json!({"mode":"install","skills":["magento-inspect","../../outside"]}),
            "Unknown skill '../../outside'",
        ),
        (
            json!({"mode":"install","skills":["magento-inspect"],"agentTarget":"../outside"}),
            "Unknown agentTarget '../outside'",
        ),
    ] {
        let response = server.call("magento_skills", args);
        assert!(response.starts_with("Result: error\n"), "{response}");
        assert!(response.contains(expected), "{response}");
    }
    for args in [
        json!({"mode":"install","skills":"magento-inspect"}),
        json!({"mode":"install","skills":["magento-inspect",1]}),
        json!({"mode":"install","skills":["magento-inspect"],"overwrite":null}),
    ] {
        let response = server.request(
            "tools/call",
            json!({"name":"magento_skills","arguments":args}),
        );
        assert_eq!(response["result"]["isError"], true, "{response}");
    }
    let unexpected = server.request(
        "tools/call",
        json!({"name":"magento_skills","arguments":{"projectPath":"another-project"}}),
    );
    assert_eq!(unexpected["error"]["code"], -32602);
    assert_eq!(fs::read_dir(project.path()).unwrap().count(), 0);
    assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);
}

#[test]
fn stdio_checks_every_skill_destination_before_writing() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let blocked = project.path().join("skills/magento-magerun");
    fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    fs::write(&blocked, b"an existing file").unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let args = json!({"mode":"install","skills":["magento-inspect","magento-magerun"]});
    let response = server.call("magento_skills", args.clone());
    assert!(response.contains("parent is not a directory"), "{response}");
    assert!(!project.path().join("skills/magento-inspect").exists());

    fs::remove_file(&blocked).unwrap();
    fs::create_dir_all(blocked.join("SKILL.md")).unwrap();
    let response = server.call("magento_skills", args);
    assert!(
        response.contains("destination is not a regular file"),
        "{response}"
    );
    assert!(!project.path().join("skills/magento-inspect").exists());
}

#[cfg(unix)]
#[test]
fn stdio_rejects_symlinked_skill_destinations_even_with_overwrite() {
    use std::os::unix::fs::symlink;

    let project = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let mut args = json!({"mode":"install","skills":["magento-inspect"],"agentTarget":"agents","overwrite":true});
    symlink(outside.path(), project.path().join(".agents")).unwrap();
    let response = server.call("magento_skills", args.clone());
    assert!(response.contains("symbolic links"), "{response}");

    let outside_file = outside.path().join("outside.md");
    fs::write(&outside_file, b"outside instructions").unwrap();
    let path = project
        .path()
        .join(".codex/skills/magento-inspect/SKILL.md");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(&outside_file, &path).unwrap();
    args["agentTarget"] = json!("codex");
    let response = server.call("magento_skills", args);
    assert!(response.contains("symbolic links"), "{response}");
    assert_eq!(fs::read(outside_file).unwrap(), b"outside instructions");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn stdio_reports_partial_skill_install_and_retains_successful_writes() {
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let unwritable = project.path().join("skills/magento-magerun");
    fs::create_dir_all(&unwritable).unwrap();
    let mut server = Mcp::start(project.path(), state.path());
    server.initialize();
    let args = json!({"mode":"install","skills":["magento-inspect","magento-magerun"]});

    fs::set_permissions(&unwritable, fs::Permissions::from_mode(0o500)).unwrap();
    let response = server.call("magento_skills", args.clone());
    fs::set_permissions(&unwritable, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        response.contains("magento-inspect: installed"),
        "{response}"
    );
    assert!(response.contains("magento-magerun: error"), "{response}");
    assert!(
        response.contains("incomplete; successful writes above were retained"),
        "{response}"
    );
    assert!(
        project
            .path()
            .join("skills/magento-inspect/SKILL.md")
            .is_file()
    );
    assert_eq!(fs::read_dir(&unwritable).unwrap().count(), 0);

    let retried = server.call("magento_skills", args);
    assert!(retried.contains("magento-inspect: unchanged"), "{retried}");
    assert!(retried.contains("magento-magerun: installed"), "{retried}");
    assert!(
        retried.contains("Skill installation result: success"),
        "{retried}"
    );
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

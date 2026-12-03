#!/usr/bin/env python3
"""Capture JSON-RPC requests and replies through a configured legacy Magento HCE stdio entry."""

import argparse
import json
from pathlib import Path
import subprocess
import time


def capture(command):
    samples = {}
    timings = {}
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as server:
        def call(label, method, params):
            request = {
                "jsonrpc": "2.0", "id": len(samples) + 1, "method": method, "params": params,
            }
            start = time.monotonic()
            server.stdin.write(json.dumps(request) + "\n")
            server.stdin.flush()
            line = server.stdout.readline()
            if not line:
                raise RuntimeError(f"HCE closed stdout while handling {label}")
            reply = json.loads(line)
            if reply.get("id") != request["id"]:
                raise RuntimeError(f"Unexpected reply for {label}: {reply}")
            timings[label] = round((time.monotonic() - start) * 1000, 2)
            samples[label] = {"request": request, "reply": reply}
            return reply

        def tool(label, name, args):
            reply = call(label, "tools/call", {"name": name, "arguments": args})
            if "error" in reply or reply["result"]["isError"]:
                raise RuntimeError(f"{label} failed: {reply}")
            return reply["result"]

        def inspect(label, query, **parameters):
            return tool(label, "magento_inspect", {
                "mode": "query", "queryType": query, "parametersJson": json.dumps(parameters),
            })

        call("initialize", "initialize", {"protocolVersion": "2025-03-26"})
        call("tools_list", "tools/list", {})
        call("invalid_tool_arguments", "tools/call", {"name": "magento_inspect", "arguments": {}})
        tool("inspect_help", "magento_inspect", {"mode": "help"})
        tool("intelligence_catalog", "magento_intelligence", {})
        tool("intelligence_schema", "magento_intelligence", {"tool": "magento_inspect"})
        tool("module_schema", "magento_inspect", {"mode": "detailed_schema", "queryType": "module"})
        inspect("vendor_module_text", "module", moduleName="Magento_Catalog")
        inspect("module_path_filter", "modules", moduleName="Catalog", format="json",
                path="./src//vendor/magento/module-catalog")
        inspect("module_no_matches", "module", moduleName="__absent__", format="json")
        inspect("module_invalid_filter", "module", moduleName="Catalog", format="json", area="frontend")
        inspect("module_prefix_page", "module", moduleName="Magento_Catalog", format="json", limit=1)
        inspect("module_dependencies", "module_dependencies", moduleName="Foo_Bar", direction="both", limit=2)
        inspect("effective_observers", "observers_for_event", eventName="test_event_in_test_class",
                effectiveArea="adminhtml", area="global", format="json")
        tool("vendor_diagnostics", "magento_diagnostics", {
            "mode": "check", "filePath": "src/vendor/magento/module-catalog/view/frontend/layout/default.xml",
            "ruleIds": ["CacheableFalseInDefaultLayoutInspection"],
        })
        tool("vendor_module_diagnostics", "magento_diagnostics", {
            "mode": "check", "filePath": "src/vendor/contract/module-mismatched/etc/module.xml",
            "ruleIds": ["ModuleDeclarationInModuleXmlInspection"],
        })
        server.stdin.close()
        if server.wait(timeout=30):
            raise RuntimeError(f"HCE exited with status {server.returncode}")
    return samples, timings


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--setup-json", required=True, type=Path, help="Output of legacy setup --client stdio")
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    entry = json.loads(args.setup_json.read_text())["mcpServers"]["magento-hce"]
    samples, timings = capture([entry["command"], *entry["args"]])
    args.output.write_text(json.dumps(samples, indent=2, ensure_ascii=False) + "\n")
    print(json.dumps({"milliseconds": timings}, sort_keys=True))


if __name__ == "__main__":
    main()

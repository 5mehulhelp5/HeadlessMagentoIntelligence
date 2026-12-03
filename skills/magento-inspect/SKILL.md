---
name: magento-inspect
description: Inspect Magento 2 and Adobe Commerce projects through Magento Intelligence MCP. Use for project setup, source lookups, XML diagnostics, maintenance checks, and upgrade compatibility analysis when advertised.
---

# Magento Inspect

<!-- Adapted from the Magento Inspect guide in Magento's 2026.3.7-alpha-2 release for the Rust MCP server. Copyright © 2015-present Magento, Inc. Licensed under OSL-3.0. -->

Call `magento_intelligence` in the intended project to see the available tools. Request a tool's schema with `tool` set to its exact name. Call advertised tools directly with the arguments their schemas define.

## Maintenance after edits

When the server advertises `magento_maintenance`, use it to check changes to dependencies, patches, database setup, or cached configuration. Use `mode: "check"` for file evidence and pass changed paths relative to the **Magento root**, including deleted paths and both paths of a rename. With Magento in `src/`, pass `src/app/code/Foo/Bar/etc/db_schema.xml` like this.

```json
{"mode":"check","changedFiles":["app/code/Foo/Bar/etc/db_schema.xml"]}
```

Use `newlyEnabledModules` for names enabled in the `app/etc/config.php` diff, especially on the first observation. The service can also compare successive observations of the module list. Include a `checkIds` array to limit the scope to the question. Omit it to evaluate all four checks in dependency order. Select `devMode: "no-dev"` for a Composer installation intended to exclude development packages. The default is `"dev"`.

For an explicit request to verify a data patch in the selected runtime, keep the relevant changed paths and narrow the probe.

```json
{"mode":"verify","checkIds":["setup_upgrade"],"changedFiles":["app/code/Foo/Bar/Setup/Patch/Data/AddColor.php"]}
```

| Check ID | How to interpret the evidence |
| --- | --- |
| `composer_install` | Compare a current lock with installed package names, versions, and references in the selected runtime's effective vendor directory. A metapackage can have no install path and a container can own the entire vendor tree. A missing or stale lock calls for resolving the intended dependencies first. |
| `ece_patches` | Read `patchStatus` for each expected required Cloud patch, selected quality patch or dependency, and project hotfix. Identify a custom patch by its project-relative path when ECE gives it an `N/A` ID. A missing match, conflicting rows, or an `N/A` status leaves the patch unknown. Unselected optional patches need no action. Report the checked environment. |
| `setup_upgrade` | A schema, setup patch, legacy setup version, or enabled-module change warrants checking. Report a pending patch or schema difference only when the validator identifies it. Exit 2 can also mean a validator threw. A DB connection failure leaves the result unknown. A DB ahead of code calls for deployment alignment. Report newly enabled modules separately from the modules the validators inspected. |
| `cache_clean` | Runtime evidence identifies enabled invalidated cache type IDs, including custom types. A layout XML, `etc/config.xml`, or translation CSV edit can still produce a source advisory for `layout`, `config`, or `translate` when runtime invalidations are empty. Storefront layout changes also advise cleaning `full_page` when the affected response is cached. For Admin-only layout changes, the source advisory is scoped to `layout`. `cache:status` reports enablement. Omit the clean command when there are no identified IDs. |

Read top-level `status` for request errors. For successful requests, report each finding's `checkId`, `reasonId`, affected `item` or `module`, `evidence`, `environment`, and `nextAction`. Read `status` and `complete` on each finding. `required` identifies confirmed work, `advisory` supplies a reason to investigate or a conditional action, `clear` applies to what was checked, and `unknown` marks inconclusive or blocked work. A file check returning `not_applicable` / `no_file_signal` only describes the supplied changes. An ordinary PHP edit alone gives no reason to recommend `setup:upgrade`.

Present a `suggestedCommand` using its exact `argv` and `cwd`. Run a remediation only when the user requests that action. If several checks fire, resolve Composer first, recheck patches against the installed code, then verify setup. After setup, reassess caches before suggesting a clean. For a runtime-only check, omit already handled paths so their old file advisories do not recur.

## Source inspection and XML diagnostics

1. Call `magento_inspect` with `mode: "help"` for the current query list, then `mode: "detailed_schema"` and one `queryType`. Submit `mode: "query"`, that `queryType`, and `parametersJson` as a JSON **string**.
2. Choose from the queries the server lists. `module`, `di_config`, `observers_for_event`, `layout_entities`, `ui_component`, and `acl_or_menu` locate declarations. Use the component base name, such as `product_form`, and cite the returned source locations. A source match does not establish effective merged configuration.
3. For `module_dependencies`, use an exact `moduleName`, optional `direction` (`dependencies`, `dependents`, or `both`) and a `limit` of 1–100. Distinguish XML sequence ordering from Composer requirements and development requirements. Read completeness, problems, truncation, and edge source ranges. Module-root package manifests can be missing or ambiguous. Enabled state and version satisfaction require separate evidence.
4. For `ui_template`, pass a literal `templatePath` such as `Foo_Bar/widget`. Report candidate HTML files and coverage. Theme fallback and RequireJS mapping can affect runtime selection.
5. When `plugins_for_method` is advertised, pass the class FQN with escaped backslashes and a bare method name such as `save`.

```json
{"mode":"query","queryType":"module_dependencies","parametersJson":"{\"moduleName\":\"Foo_Bar\",\"direction\":\"both\",\"limit\":20}"}
```

Text is the default. Set `"format":"json"` in `parametersJson` for queries that advertise structured output. The shared response includes `status`, `total`, `returned`, `complete`, `nextCursor`, and `records` with project-relative paths and source lines. Use the filters listed by `detailed_schema`. Follow each `nextCursor` with the same query and filters. Restart after `stale_cursor`. Read the response status to distinguish `no_matches` from `indexing`, `unavailable`, and `invalid_request`. If text reports truncation, use JSON pagination.

For method-plugin JSON, the record's `path` and `line` locate the `di.xml` declaration. Read `pluginMethodLocations` for each resolved PHP hook's name, kind, path, and line.

For both observer and method-plugin queries, omit `effectiveArea` to inspect declarations. Set `effectiveArea` to resolve the merged configuration for a Magento runtime area. Set `area` to filter by a source configuration area, such as `global` or `adminhtml`. You can combine both arguments in text or JSON. Resolution uses the applicable configuration before applying record filters. This example returns global declarations with their decisions in the Admin runtime area.

```json
{"mode":"query","queryType":"observers_for_event","parametersJson":"{\"eventName\":\"catalog_product_save_after\",\"effectiveArea\":\"adminhtml\",\"area\":\"global\",\"format\":\"json\"}"}
```

Read each record's `status`, `decidedBy`, `instance`, `instanceFile`, `declaredDisabled`, and applicable `sortOrder` alongside its own `path`, `line`, `module`, and `area`. The response's `mode` and `message` describe resolution coverage. Report `candidates` as uncertain when module order cannot be read from `app/etc/config.php`. `complete` means the response reached the end of the matching records.

When advertised, call `magento_diagnostics` with `mode: "help"` to discover rule IDs, then with `mode: "check"` and one **project-relative** `filePath`. With Magento under `src/`, retain that prefix here. The module-declaration and default-layout cacheability rules report source ranges. Read applicability, readiness, completeness and truncation before interpreting an empty list.

```json
{"mode":"check","filePath":"src/app/code/Foo/Bar/view/frontend/layout/default.xml"}
```

## Project setup, skills and runtime

- Read existing project instructions. Use `configure_magento_project` with `action: "status"` to check integration and the configured root. For requested setup, configure `enabled: true` and `magentoPath` (e.g. `.` or `src`). Use `get_magento_root_path` for a root-only lookup. Read the server's readiness response before indexed queries.
- If the server advertises indexing exclusion tools, use `get_magento_indexing_exclusions` to check settings and `configure_magento_indexing_exclusions` with `action: "preview"` to preview changes. Use apply, update or reset for requested changes.
- Use `magento_skills` with `mode: "status"` and the intended `agentTarget` to compare local copies with the bundle. For a requested installation use `mode: "install"` with an explicit `skills` array. Targets are relative to the project root. `project` writes to `skills/`, `agents` to `.agents/skills/`, `codex` to `.codex/skills/`, and `claude` to `.claude/skills/`. Review differences before explicitly choosing `overwrite: true`. Read each installation result. If updating project instructions is part of the request, merge the returned links into the existing `AGENTS.md`.
- Use `describe_magento_cli_environment` when advertised. Run the reported invocation from its preferred working directory. For installed n98-magerun2 command discovery, use `magento_magerun` status, commands and command_help when advertised. See [magento-magerun](../magento-magerun/SKILL.md) for pagination, wrapper failures and native MCP setup.

- For DDEV, check `configuration.status`, then use the reported `execPrefix` and `cwd` for container commands. `projectCommands` lists project-defined commands from `.ddev/commands`, with the service, description, usage, examples, and invocation. Use a listed project command's `invocation` after the user authorizes running it.

## Upgrade compatibility

When the server advertises `magento_compatibility`, use it for source compatibility with a Magento release. Follow its current schema. For a question about whether the current database needs an upgrade, use the `setup_upgrade` maintenance check when available.

### Choose a target and scope

For a known scope, start with `mode: "upgrade"` and exactly one `moduleName` or `path`. Supply the exact release the user requested. Omit `targetVersion` to select the next published feature release. A response with `outcome: "no_newer_release"` means no scan started. The preset freezes the baseline and target, suppresses existing baseline issues and explains the suppression by default.

```json
{"mode":"upgrade","moduleName":"Foo_Bar","targetVersion":"<requested-version>"}
```

Resolve relative paths from the returned `pathBase`. With Magento under `src/`, a scope can be `src/app/code/Foo/Bar`. For an invalid path, inspect `error.pathBase` and `error.suggestedPath`. Directory scans discover custom modules and themes and include their tests. Use a PHP, PHTML, XML, or HTML file for a focused scan. Scans inherit the project's **UCT Exclude Paths**. To override them for this scan, pass `excludedPaths` with absolute or `pathBase`-relative paths. An empty array includes paths skipped by that setting.

### Follow the returned workflow

- Check the reported project scope, the detected baseline from `composer.lock`, and release-data readiness. Read `readiness.ready` before analysis. Use `releases` to find the next feature release. Set `includeReleases: true` when the full catalog is needed.
- Follow each non-null `nextCall` verbatim. It carries project, scope, target, baseline, exclusions and severity filters through preparation, analysis and pagination. For `nextStep: "poll"`, wait `retryAfterMs`. For `"call"`, continue immediately, including after a completed job that still has a next page. `successful`, `complete` and `terminal` describe the response or job. An unscoped ready status needs a scope. For `select_target`, `resolve_error` or `enable_support`, address the returned reason.
- `prepare` fetches data for the exact Magento Open Source release. Check its phase, progress or failure. A cached preparation can return `runId: null` and a continuation. Retain the original `analysisTargetVersion` even if a baseline release needs preparation. Check `cacheWarnings` for rejected entries. If the requested tag is unavailable, report it.
- `analyze` checks the saved PHP, XML and template files in scope. Check the final outcome and processed-file counts. Use `results` with the returned `runId` for pages and `cancel` for a requested cancellation.

### Report what the scan covered

Report the baseline, target, scope, severity totals and findings with project-relative locations and 1-based lines and columns. Use `scope.fileTypeCounts` and `scope.testFiles`. Read `findingsScope` for upgrade-only or target-including-baseline results. For an analysis outside the preset, `ignoreCurrentVersion: true` requests baseline suppression and `explainSuppressed: true` returns its counts. `minimumSeverity` accepts warning, error or critical. Suppression counts raw diagnostics before per-element severity filtering, so they can differ from displayed-finding counts.

Keep `analysisIdentity` with the report when comparing results. `releaseSnapshotSha256` identifies release state, `comparisonSnapshotSha256` includes baseline symbols, `archiveSha256` identifies source bytes, and `indexRevision` includes suppression options. Terminal reports include all findings. Check `report.saved` and `report.error` before relying on later retrieval by run ID.

Prepared coverage is Magento Open Source core. A clean scan applies to the inspected files, selected rules and available release data. Proprietary extensions, third-party dependencies, generated code and runtime behavior require separate evidence.

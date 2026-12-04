use std::cmp::Ordering;

use serde_json::Value;

use crate::probe::Failure;

use super::{
    Finding,
    runtime::{Runtime, exit_code},
    verify::invalid_output,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Current,
    Outdated,
    Failed,
}

pub(super) fn verify(runtime: &mut Runtime<'_>) -> Result<Vec<Finding>, Failure> {
    let output = runtime.probe(&[
        "bin/magento",
        "setup:db:status",
        "--no-ansi",
        "--no-interaction",
    ])?;
    let code = exit_code(&output);
    let response = std::str::from_utf8(&output.stdout).map_err(|_| invalid_output())?;
    let lines = response.lines().collect::<Vec<_>>();
    let headers = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| header(line).map(|(name, state)| (index, name, state)))
        .collect::<Vec<_>>();
    if code == 0
        && lines
            .iter()
            .any(|line| line.trim() == "All modules are up to date.")
        && headers.iter().all(|(_, _, state)| *state == State::Current)
    {
        return Ok(vec![Finding::new(
            "validators_current",
            "clear",
            "inspected modules",
            "Magento reports all inspected modules up to date.",
            "No setup action.",
        )]);
    }

    let mut findings = headers
        .iter()
        .filter(|(_, _, state)| *state == State::Failed)
        .map(|(_, name, _)| {
            Finding::new(
                "validator_failed",
                "unknown",
                *name,
                format!("setup:db:status exited {code}. This validator reported an error."),
                "Check database connectivity and the validator error, then retry.",
            )
        })
        .collect::<Vec<_>>();
    if code == 2 {
        for (index, &(start, name, state)) in headers.iter().enumerate() {
            if state != State::Outdated {
                continue;
            }
            let end = headers
                .get(index + 1)
                .map_or(lines.len(), |(position, _, _)| *position);
            let section = &lines[start + 1..end];
            let details = section
                .iter()
                .position(|line| line.starts_with("Details:"))
                .map(|position| {
                    let text = section[position..].join("\n");
                    let json = text["Details:".len()..].trim();
                    serde_json::Deserializer::from_str(json)
                        .into_iter::<Value>()
                        .next()
                        .transpose()
                        .map_err(|_| invalid_output())
                })
                .transpose()?
                .flatten();
            let short = name
                .strip_suffix("\\Interceptor")
                .or_else(|| name.strip_suffix("\\Proxy"))
                .unwrap_or(name)
                .rsplit('\\')
                .next()
                .unwrap_or(name);
            match short {
                "UpToDateData" | "UpToDateSchema" => {
                    let reason = if short == "UpToDateData" {
                        "pending_data_patch"
                    } else {
                        "pending_schema_patch"
                    };
                    if let Some(patches) = details
                        .as_ref()
                        .and_then(|details| details["unapplied_patches"].as_array())
                        .filter(|patches| !patches.is_empty())
                    {
                        for patch in patches {
                            let item = field(patch, "patch")?;
                            let module = field(patch, "module")?;
                            findings.push(
                                pending(
                                    runtime,
                                    reason,
                                    item,
                                    format!("{name} listed this patch as unapplied."),
                                )
                                .with_module(Some(module.into())),
                            );
                        }
                    } else {
                        findings.push(pending(
                            runtime,
                            reason,
                            name,
                            format!("{name} reported isUpToDate: false."),
                        ));
                    }
                }
                "UpToDateDeclarativeSchema" => {
                    let tables = details
                        .as_ref()
                        .and_then(|details| details["affected_tables"].as_object());
                    let tables = tables
                        .into_iter()
                        .flat_map(|tables| tables.keys().map(String::as_str))
                        .collect::<Vec<_>>();
                    for &table in if tables.is_empty() {
                        &["declarative schema"][..]
                    } else {
                        &tables
                    } {
                        findings.push(pending(
                            runtime,
                            "schema_difference",
                            table,
                            format!("{name} reported a declarative schema difference."),
                        ));
                    }
                }
                "OldDbValidator" => {
                    if let Some(rows) = details
                        .as_ref()
                        .and_then(|details| details["version_errors"].as_array())
                        .filter(|rows| !rows.is_empty())
                    {
                        for row in rows {
                            findings.push(version(
                                runtime,
                                field(row, "module")?,
                                field(row, "current")?,
                                field(row, "required")?,
                            ));
                        }
                    } else {
                        findings.push(unknown(code, name));
                    }
                }
                _ => findings.push(unknown(code, name)),
            }
        }
        if headers.is_empty() {
            for line in lines.into_iter().map(str::trim) {
                let reason = match line {
                    "Data patches are not up to date" => Some("pending_data_patch"),
                    "Schema patches are not up to date" => Some("pending_schema_patch"),
                    "Declarative Schema is not up to date" => Some("schema_difference"),
                    _ => None,
                };
                if let Some(reason) = reason {
                    findings.push(pending(runtime, reason, "inspected modules", line));
                }
                let mut words = line.split_whitespace();
                if let (
                    Some(module),
                    Some("schema:" | "data:"),
                    Some(current),
                    Some("->"),
                    Some(required),
                ) = (
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                ) && super::sources::valid_module(module)
                {
                    findings.push(version(runtime, module, current, required));
                }
            }
        }
    }
    if findings.is_empty() {
        findings.push(unknown(code, "database"));
    }
    if findings
        .iter()
        .any(|finding| finding.reason == "database_ahead" || finding.status == "unknown")
    {
        for finding in findings
            .iter_mut()
            .filter(|finding| finding.status == "required")
        {
            finding.status = "advisory";
            finding.complete = false;
            finding.command = None;
            finding.action = "Resolve deployment alignment and recheck before upgrading.";
        }
    }
    Ok(findings)
}

fn header(line: &str) -> Option<(&str, State)> {
    let (name, value) = line.strip_prefix("Validator ")?.split_once(' ')?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_\\".contains(&byte))
    {
        return None;
    }
    let state = if value.starts_with("isUpToDate: true") {
        State::Current
    } else if value.starts_with("isUpToDate: false") {
        State::Outdated
    } else if value.starts_with("failed with error:") {
        State::Failed
    } else {
        return None;
    };
    Some((name, state))
}

fn field<'a>(row: &'a Value, name: &str) -> Result<&'a str, Failure> {
    row[name]
        .as_str()
        .filter(|field| {
            !field.is_empty() && field.len() <= 4096 && !field.chars().any(char::is_control)
        })
        .ok_or_else(invalid_output)
}

fn unknown(code: i32, item: &str) -> Finding {
    Finding::new(
        "db_status_unknown",
        "unknown",
        item,
        format!("setup:db:status exited {code} without a recognized conclusive result."),
        "Check the deployment and database connection.",
    )
}

fn pending(
    runtime: &Runtime<'_>,
    reason: &'static str,
    item: &str,
    evidence: impl Into<String>,
) -> Finding {
    Finding::new(
        reason,
        "required",
        item,
        evidence,
        "Run setup:upgrade in this environment and verify again.",
    )
    .with_command(runtime.suggest(&["bin/magento", "setup:upgrade"]))
}

fn version(runtime: &Runtime<'_>, module: &str, current: &str, required: &str) -> Finding {
    let evidence = format!(
        "Magento reports database version {current} and code version {required} for {module}."
    );
    let direction = if current == "none" {
        Some(Ordering::Less)
    } else {
        compare_versions(current, required)
    };
    match direction {
        Some(Ordering::Less) => pending(runtime, "database_behind", module, evidence),
        Some(Ordering::Greater) => Finding::new(
            "database_ahead",
            "advisory",
            module,
            evidence,
            "Check deployment alignment and select the matching checkout and database.",
        )
        .complete(),
        _ => Finding::new(
            "version_direction_unknown",
            "unknown",
            module,
            evidence,
            "Check the module versions before upgrading.",
        ),
    }
    .with_module(Some(module.to_owned()))
}

fn compare_versions(current: &str, required: &str) -> Option<Ordering> {
    let numeric = |version: &str| {
        version
            .split('.')
            .all(|segment| !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()))
    };
    if !numeric(current) || !numeric(required) {
        return None;
    }
    let mut current = current.split('.');
    let mut required = required.split('.');
    loop {
        let (left, right) = match (current.next(), required.next()) {
            (None, None) => return Some(Ordering::Equal),
            (left, right) => (
                left.unwrap_or("0").trim_start_matches('0'),
                right.unwrap_or("0").trim_start_matches('0'),
            ),
        };
        let direction = left.len().cmp(&right.len()).then_with(|| left.cmp(right));
        if direction != Ordering::Equal {
            return Some(direction);
        }
    }
}

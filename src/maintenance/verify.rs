use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::probe::Failure;

use super::{
    Finding,
    runtime::{Runtime, exit_code},
};

const INVENTORY: &str = include_str!("inventory.php");
const PATCHES: &str = include_str!("patches.php");
const CACHE: &str = include_str!("cache.php");

pub(super) fn invalid_output() -> Failure {
    Failure::new(
        "invalid_probe_output",
        "Incomplete or malformed probe response.",
    )
}

fn json(bytes: &[u8]) -> Result<Value, Failure> {
    serde_json::from_slice(bytes).map_err(|_| invalid_output())
}

pub(super) fn missing_lock() -> Finding {
    Finding::new(
        "lock_missing",
        "advisory",
        "composer.lock",
        "No composer.lock in the configured checkout.",
        "Restore or establish the intended lock before installing.",
    )
    .complete()
}

pub(super) fn composer(runtime: &mut Runtime<'_>, dev: bool) -> Result<Vec<Finding>, Failure> {
    if !runtime
        .root
        .join("composer.lock")
        .try_exists()
        .map_err(|_| Failure::new("file_unreadable", "Could not read composer.lock metadata."))?
    {
        return Ok(vec![missing_lock()]);
    }
    let validation = runtime.validate_lock()?;
    if [&validation.stdout, &validation.stderr]
        .into_iter()
        .any(|part| {
            String::from_utf8_lossy(part)
                .to_ascii_lowercase()
                .contains("lock file is not up to date")
        })
    {
        return Ok(vec![
            Finding::new(
                "lock_stale",
                "advisory",
                "composer.lock",
                "Composer reports the lock is stale relative to composer.json.",
                "Reconcile the manifest and lock with the intended dependency set.",
            )
            .complete(),
        ]);
    }
    if !validation.status.success() {
        return Ok(vec![Finding::new(
            "lock_validation_failed",
            "unknown",
            "composer.lock",
            format!(
                "composer validate --check-lock exited {}.",
                exit_code(&validation)
            ),
            "Resolve the validation errors before comparing packages.",
        )]);
    }
    let vendor = runtime.composer_path("vendor-dir")?;
    let inventory = json(&runtime.php(INVENTORY, &[&vendor])?)?;
    let command = if dev {
        &["composer", "install"][..]
    } else {
        &["composer", "install", "--no-dev"][..]
    };
    let action = "Install the locked dependencies in the selected runtime and verify again.";
    if inventory["missing"] == true {
        let file = inventory["missingFile"]
            .as_str()
            .unwrap_or("composer/installed.json");
        return Ok(vec![
            Finding::new(
                "vendor_missing",
                "required",
                &vendor,
                format!("Missing {file} under the selected vendor directory {vendor}."),
                action,
            )
            .with_command(runtime.suggest(command)),
        ]);
    }
    let mut locked = packages(&inventory["locked"])?;
    if dev {
        locked.extend(packages(&inventory["lockedDev"])?);
    }
    let installed = packages(&inventory["installed"])?;
    let names = locked
        .keys()
        .chain(installed.keys())
        .collect::<BTreeSet<_>>();
    let mode = if dev { "dev" } else { "no-dev" };
    let mut rows = Vec::new();
    for name in names {
        let want = locked.get(name);
        let have = installed.get(name);
        let reason = match (want, have) {
            (_, None) => "package_missing",
            (None, _) => "package_extra",
            (Some(want), Some(have)) if want != have => "package_mismatch",
            _ => continue,
        };
        rows.push(
            Finding::new(
                reason,
                "required",
                *name,
                format!(
                    "Lock ({mode}): {}. Installed ({vendor}): {}.",
                    identity_text(want),
                    identity_text(have)
                ),
                action,
            )
            .with_command(runtime.suggest(command)),
        );
    }
    if rows.is_empty() {
        rows.push(Finding::new(
            "packages_match",
            "clear",
            &vendor,
            format!(
                "{} installed package records match the current lock ({mode}).",
                installed.len()
            ),
            "No Composer action.",
        ));
    }
    Ok(rows)
}

#[derive(PartialEq, Eq)]
struct Identity<'a> {
    version: &'a str,
    source: Option<&'a str>,
    dist: Option<&'a str>,
}

fn identity_text(identity: Option<&Identity<'_>>) -> String {
    identity.map_or_else(
        || "absent".into(),
        |identity| {
            let mut text = identity.version.to_owned();
            if let Some(source) = identity.source {
                text.push_str(&format!(", source {source}"));
            }
            if let Some(dist) = identity.dist {
                text.push_str(&format!(", dist {dist}"));
            }
            text
        },
    )
}

fn packages(rows: &Value) -> Result<BTreeMap<&str, Identity<'_>>, Failure> {
    let mut packages = BTreeMap::new();
    for row in rows.as_array().ok_or_else(invalid_output)? {
        let name = safe_field(&row["name"], 256)?;
        let version = safe_field(&row["version"], 256)?;
        // Composer preserves empty references when serializing package metadata.
        fn reference(value: &Value) -> Result<Option<&str>, Failure> {
            if value.is_null() {
                Ok(None)
            } else {
                bounded_text(value, 256)
                    .map(Some)
                    .ok_or_else(invalid_output)
            }
        }
        let identity = Identity {
            version,
            source: reference(&row["source"]["reference"])?,
            dist: reference(&row["dist"]["reference"])?,
        };
        if packages.insert(name, identity).is_some() {
            return Err(Failure::new(
                "inventory_ambiguous",
                "Composer returned duplicate package names.",
            ));
        }
    }
    Ok(packages)
}

fn safe_field(value: &Value, limit: usize) -> Result<&str, Failure> {
    bounded_text(value, limit)
        .filter(|text| !text.is_empty())
        .ok_or_else(invalid_output)
}

fn bounded_text(value: &Value, limit: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|text| text.len() <= limit && !text.chars().any(char::is_control))
}

pub(super) fn patches(runtime: &mut Runtime<'_>) -> Result<Vec<Finding>, Failure> {
    let vendor = runtime.composer_path("vendor-dir")?;
    let expected = json(&runtime.php(PATCHES, &[&vendor])?)?;
    let cloud = expected["environment"].as_str().filter(|name| {
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    });
    let mut items = expected["items"]
        .as_array()
        .ok_or_else(invalid_output)?
        .iter()
        .map(|value| safe_field(value, 4096))
        .collect::<Result<BTreeSet<_>, _>>()?;
    let available = expected["available"].as_bool().ok_or_else(invalid_output)?;
    if items.len() > 4096 {
        return Err(Failure::new(
            "probe_incomplete",
            "The installed patch inventory exceeds the supported size.",
        ));
    }
    if !available {
        if !expected["cloud"].as_bool().ok_or_else(invalid_output)? {
            return Ok(vec![Finding::new(
                "no_cloud_patches",
                "not_applicable",
                "ece-patches",
                "No installed Cloud patch tool or Cloud project marker in this environment.",
                "No patch action.",
            )]);
        }
        items.insert("ece-patches");
        return Ok(items
            .into_iter()
            .map(|item| {
                unknown_patch(
                    item,
                    "Cloud patch tool is missing from this environment.",
                    cloud,
                )
            })
            .collect());
    }
    if items.is_empty() {
        return Ok(vec![Finding::new(
            "no_expected_patches",
            "clear",
            "ece-patches",
            "The installed patch pools and project hotfix directory contain no expected patches.",
            "No patch action.",
        )]);
    }
    let bin = format!(
        "{}/ece-patches",
        runtime
            .composer_path("bin-dir")?
            .trim_end_matches(['/', '\\'])
    );
    let output = runtime
        .output(&[&bin, "status", "--format=json", "--no-interaction"])
        .and_then(|bytes| json(&bytes));
    let observed = match output {
        Ok(value)
            if value.is_array()
                && value
                    .as_array()
                    .is_some_and(|rows| rows.iter().all(Value::is_object)) =>
        {
            value
        }
        Err(failure) if failure.status == "cancelled" => return Err(failure),
        other => {
            let evidence = match other {
                Err(failure) => failure.message,
                _ => {
                    "The installed ECE tool did not return recognized JSON status rows.".to_owned()
                }
            };
            return Ok(items
                .into_iter()
                .map(|item| unknown_patch(item, &evidence, cloud))
                .collect());
        }
    };
    let mut rows = BTreeMap::<String, Vec<&Value>>::new();
    for row in observed.as_array().expect("checked array") {
        if let Some(id) = row["Id"].as_str() {
            let id = id.trim();
            let key = if id == "N/A" {
                let title = row["Title"]
                    .as_str()
                    .unwrap_or_default()
                    .replace(['\n', '\r'], "");
                title.trim().trim_start_matches("../").to_owned()
            } else {
                id.to_owned()
            };
            rows.entry(key).or_default().push(row);
        }
    }
    Ok(items.into_iter().map(|item| {
        let statuses = rows.get(item).map_or(&[][..], Vec::as_slice);
        let mut finding = if let [status] = statuses {
            match status["Status"].as_str().map(str::trim) {
                Some("Applied") => {
                    let mut row = Finding::new("patch_applied","clear",item,"ece-patches status: Applied.","No patch action.");
                    row.patch = Some("applied");
                    row
                }
                Some("Not applied") => {
                    let mut row = Finding::new("patch_pending","required",item,"ece-patches status: Not applied.",
                        "Resolve any unknown patch statuses, apply the expected Cloud patches, and recheck the installed code.")
                        .with_command(runtime.suggest(&[&bin,"apply"]));
                    row.patch = Some("pending");
                    row
                }
                _ => unknown_patch(item,"ECE reported an unrecognized status.",cloud),
            }
        } else if statuses.is_empty() {
            unknown_patch(item,"ECE did not return this expected patch.",cloud)
        } else {
            unknown_patch(item,&format!("ECE returned {} rows for this identity.",statuses.len()),cloud)
        };
        finding.cloud = cloud.map(str::to_owned);
        finding
    }).collect())
}

fn unknown_patch(item: &str, evidence: &str, cloud: Option<&str>) -> Finding {
    let mut finding = Finding::new(
        "patch_unknown",
        "unknown",
        item,
        evidence,
        "Inspect patch applicability and conflicts in the selected environment before applying.",
    );
    finding.patch = Some("unknown");
    finding.cloud = cloud.map(str::to_owned);
    finding
}

pub(super) fn cache(runtime: &mut Runtime<'_>) -> Result<Vec<Finding>, Failure> {
    let raw = json(&runtime.php(CACHE, &[])?)?;
    let types = raw
        .as_array()
        .ok_or_else(invalid_output)?
        .iter()
        .map(|value| safe_field(value, 128))
        .collect::<Result<BTreeSet<_>, _>>()?;
    if types.len() > 500 {
        return Err(Failure::new(
            "probe_incomplete",
            "The cache invalidation inventory exceeds the supported size.",
        ));
    }
    if types.iter().any(|name| {
        !name
            .as_bytes()
            .first()
            .is_some_and(|first| first.is_ascii_alphanumeric() || *first == b'_')
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    }) {
        return Err(Failure::new(
            "cache_ids_unknown",
            "Magento returned an unexpected cache type ID.",
        ));
    }
    if types.is_empty() {
        return Ok(vec![Finding::new(
            "no_invalidations",
            "clear",
            "enabled cache types",
            "Magento returned no invalidated types.",
            "No cache command.",
        )]);
    }
    let mut command = vec!["bin/magento", "cache:clean"];
    command.extend(types.iter().copied());
    Ok(types
        .into_iter()
        .map(|cache| {
            Finding::new(
                "cache_invalidated",
                "required",
                cache,
                format!("TypeListInterface::getInvalidated() returned {cache}."),
                "Clean the reported cache types, then verify.",
            )
            .with_command(runtime.suggest(&command))
        })
        .collect())
}

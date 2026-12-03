use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use tempfile::NamedTempFile;

const GUIDANCE_URL: &str =
    "https://github.com/magento/magento2-phpstorm-plugin/wiki/MCP#suggested-agentsmd-instructions";

struct Skill {
    name: &'static str,
    content: &'static [u8],
    purpose: &'static str,
}

const SKILLS: &[Skill] = &[
    Skill {
        name: "magento-scaffold",
        content: include_bytes!("../skills/magento-scaffold/SKILL.md"),
        purpose: "Use for explicitly requested Magento code creation when magento_scaffold is available (requires the JetBrains PHP plugin).",
    },
    Skill {
        name: "magento-inspect",
        content: include_bytes!("../skills/magento-inspect/SKILL.md"),
        purpose: "Inspect Magento declarations and XML diagnostics. Use magento_maintenance for file evidence and explicitly requested runtime verification.",
    },
    Skill {
        name: "magento-magerun",
        content: include_bytes!("../skills/magento-magerun/SKILL.md"),
        purpose: "Discover commands, inspect application state, and configure native MCP with the project's n98-magerun2 runtime.",
    },
];

const TARGETS: &[(&str, &str)] = &[
    ("project", "skills"),
    ("agents", ".agents/skills"),
    ("codex", ".codex/skills"),
    ("claude", ".claude/skills"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Existing {
    Missing,
    Identical,
    Different,
}

impl Existing {
    fn status(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Identical => "identical",
            Self::Different => "different",
        }
    }

    fn check_overwrite(self, path: &Path, overwrite: bool) -> Result<()> {
        ensure!(
            self != Self::Different || overwrite,
            "Customized skill preserved: {}. Review it before explicitly setting overwrite=true.",
            path.display()
        );
        Ok(())
    }
}

struct Destination<'a> {
    skill: &'a Skill,
    relative: String,
    path: PathBuf,
}

pub(crate) fn execute(project: &Path, args: &Value) -> String {
    run(project, args).unwrap_or_else(|error| {
        format!("Result: error\nMessage: {error:#}\nNo skills were installed.")
    })
}

fn run(project: &Path, args: &Value) -> Result<String> {
    let mode = args["mode"].as_str().unwrap_or("status");
    if mode == "help" {
        return Ok(format!(
            "Magento and Adobe Commerce bundled agent skills\n\
             Use magento_intelligence for the full Magento MCP tool catalog.\n\
             mode=help: Show this documentation without reading or writing project files.\n\
             mode=status (default): Read-only catalog and installation status for the selected agentTarget.\n\
             mode=install: Install the explicitly selected skills; requires a non-empty skills array.\n\
             skills: [\"magento-inspect\", \"magento-scaffold\", \"magento-magerun\"] or a subset.\n\
             agentTarget: project (default, skills/), agents (.agents/skills/), codex (.codex/skills/), claude (.claude/skills/).\n\
             overwrite: false by default. Review customized files before explicitly replacing them.\n\
             Folders are relative to the project root. Installation works before Magento is configured.\n\
             magento-inspect covers project setup, source inspection, XML diagnostics, and maintenance checks.\n\
             magento-scaffold documents explicit code creation on a PHP-enabled desktop.\n\
             magento-magerun covers command discovery, runtime investigation, and native MCP settings.\n\
             The tool returns per-skill results and suggested Markdown links for the existing AGENTS.md.\n\
             Suggested project guidance: {GUIDANCE_URL}\n\
             Example: {{\"mode\":\"install\",\"skills\":[\"magento-inspect\"],\"agentTarget\":\"agents\"}}"
        ));
    }
    ensure!(
        matches!(mode, "status" | "install"),
        "Unknown mode '{mode}'. Use help, status, or install."
    );
    let status = mode == "status";
    let selected = if status {
        SKILLS.iter().collect()
    } else {
        select_skills(args)?
    };
    let target = args["agentTarget"].as_str().unwrap_or("project");
    let folder = TARGETS
        .iter()
        .find_map(|&(name, folder)| (name == target).then_some(folder))
        .with_context(|| {
            format!("Unknown agentTarget '{target}'. Use project, agents, codex, claude.")
        })?;
    let overwrite = args["overwrite"].as_bool().unwrap_or(false);
    let mut plan = Vec::new();
    for skill in selected {
        let relative = format!("{folder}/{}/SKILL.md", skill.name);
        let path = project.join(&relative);
        let destination = Destination {
            skill,
            relative,
            path,
        };
        let existing = destination.existing(project, false)?;
        existing.check_overwrite(&destination.path, status || overwrite)?;
        plan.push((destination, existing));
    }

    let mut lines = Vec::new();
    let mut links = Vec::new();
    if status {
        lines.push("Magento agent skills status (read-only)".to_owned());
        for (destination, existing) in &plan {
            lines.push(destination.row(existing.status()));
            if *existing != Existing::Missing {
                links.push(destination);
            }
        }
    } else {
        lines.push("Agent skill installation".to_owned());
        let mut complete = true;
        for (destination, _) in &plan {
            match destination.install(project, overwrite) {
                Ok(outcome) => {
                    lines.push(destination.row(outcome));
                    links.push(destination);
                }
                Err(error) => {
                    complete = false;
                    lines.push(format!("{}: error — {error:#}", destination.skill.name));
                }
            }
        }
        lines.push(if complete {
            "Skill installation result: success".to_owned()
        } else {
            "Skill installation result: incomplete; successful writes above were retained"
                .to_owned()
        });
    }
    add_guidance(&mut lines, project, &links);
    Ok(lines.join("\n"))
}

fn select_skills(args: &Value) -> Result<Vec<&'static Skill>> {
    let Some(names) = args["skills"].as_array().filter(|names| !names.is_empty()) else {
        bail!("Provide a non-empty skills array. Use mode=status for the catalog.");
    };
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    for name in names {
        let name = name.as_str().expect("skills arguments validated by MCP");
        if seen.insert(name) {
            let skill = SKILLS.iter().find(|skill| skill.name == name).with_context(|| {
                format!("Unknown skill '{name}'. Use magento-scaffold, magento-inspect, magento-magerun.")
            })?;
            selected.push(skill);
        }
    }
    Ok(selected)
}

impl Destination<'_> {
    fn row(&self, status: &str) -> String {
        format!("{}: {status} — {}", self.skill.name, self.path.display())
    }

    fn existing(&self, project: &Path, create_parents: bool) -> Result<Existing> {
        let relative = Path::new(&self.relative);
        let mut path = project.to_path_buf();
        for component in relative
            .parent()
            .expect("skill path has a parent")
            .components()
        {
            path.push(component);
            let parent = match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound && create_parents => {
                    match fs::create_dir(&path) {
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        result => result.with_context(|| format!("Create {}", path.display()))?,
                    }
                    fs::symlink_metadata(&path)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Existing::Missing);
                }
                result => result,
            }
            .with_context(|| format!("Inspect {}", path.display()))?;
            ensure!(
                !parent.is_symlink(),
                "Skill destination must not contain symbolic links: {}",
                path.display()
            );
            ensure!(
                parent.is_dir(),
                "Skill destination parent is not a directory: {}",
                path.display()
            );
        }
        let leaf = match fs::symlink_metadata(&self.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Existing::Missing),
            result => result.with_context(|| format!("Inspect {}", self.path.display()))?,
        };
        ensure!(
            !leaf.is_symlink(),
            "Skill destination must not contain symbolic links: {}",
            self.path.display()
        );
        ensure!(
            leaf.is_file(),
            "Skill destination is not a regular file: {}",
            self.path.display()
        );
        if leaf.len() != self.skill.content.len() as u64 {
            return Ok(Existing::Different);
        }

        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options
            .open(&self.path)
            .with_context(|| format!("Read {}", self.path.display()))?;
        ensure!(
            file.metadata()?.is_file(),
            "Skill destination is not a regular file: {}",
            self.path.display()
        );
        let mut content = Vec::new();
        file.take(self.skill.content.len() as u64 + 1)
            .read_to_end(&mut content)?;
        Ok(if content == self.skill.content {
            Existing::Identical
        } else {
            Existing::Different
        })
    }

    fn install(&self, project: &Path, overwrite: bool) -> Result<&'static str> {
        let existing = self.existing(project, true)?;
        if existing == Existing::Identical {
            return Ok("unchanged");
        }
        existing.check_overwrite(&self.path, overwrite)?;
        let parent = self.path.parent().expect("skill path has a parent");
        let mut temporary = NamedTempFile::new_in(parent)
            .with_context(|| format!("Prepare {}", self.path.display()))?;
        temporary.write_all(self.skill.content)?;
        temporary.as_file().sync_all()?;

        // Recheck the destination after staging in case another caller installed a copy.
        let existing = self.existing(project, false)?;
        if existing == Existing::Identical {
            return Ok("unchanged");
        }
        existing.check_overwrite(&self.path, overwrite)?;
        if overwrite {
            temporary.persist(&self.path)?;
        } else {
            match temporary.persist_noclobber(&self.path) {
                Ok(_) => {}
                Err(error)
                    if error.error.kind() == io::ErrorKind::AlreadyExists
                        && self.existing(project, false)? == Existing::Identical =>
                {
                    return Ok("unchanged");
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(if existing == Existing::Missing {
            "installed"
        } else {
            "updated"
        })
    }
}

fn add_guidance(lines: &mut Vec<String>, project: &Path, links: &[&Destination<'_>]) {
    lines.extend([
        "Optional agent skills: magento-inspect for source and maintenance checks, magento-scaffold for requested code generation on a PHP-enabled desktop, and magento-magerun for n98-magerun2 runtime investigation.".to_owned(),
        "Use magento_skills with mode=status to inspect installed skills, or mode=install, skills=[\"magento-inspect\"], agentTarget=project|agents|codex|claude to install selected skills.".to_owned(),
        "Skill folders are relative to the project root, even when Magento is under src/: project=skills, agents=.agents/skills, codex=.codex/skills, claude=.claude/skills.".to_owned(),
        format!("Suggested AGENTS.md guidance: {GUIDANCE_URL}"),
        "AGENTS.md was not created or modified. Read the existing project instructions and merge only relevant guidance, preserving project rules and avoiding duplicate links. Adjust relative links if using a nested instructions file.".to_owned(),
    ]);
    let instructions = project.join("AGENTS.md");
    let state = if fs::symlink_metadata(&instructions).is_ok() {
        "exists; read before editing"
    } else {
        "absent; create only as part of the requested setup"
    };
    lines.push(format!(
        "Project instructions path: {} ({state}).",
        instructions.display()
    ));
    if !links.is_empty() {
        lines.push(
            "Suggested Markdown for the agent to adapt into the existing AGENTS.md:".to_owned(),
        );
        lines.push("## Magento MCP skills".to_owned());
        for entry in links {
            lines.push(format!(
                "- [{}]({}): {}",
                entry.skill.name, entry.relative, entry.skill.purpose
            ));
        }
        lines.push(format!("- [Magento MCP project guidance]({GUIDANCE_URL})"));
    }
}

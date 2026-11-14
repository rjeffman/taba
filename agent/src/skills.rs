//! Agent Skills (agentskills.io-style): a skill is a folder with a
//! `SKILL.md` (YAML frontmatter `name`/`description` + markdown
//! instructions) that replaces a built-in agent's system prompt, plus
//! optional executable `scripts/` the agent may ask to run during a
//! review via model tool calls.
//!
//! Frontmatter is parsed with a small hand-rolled reader (flat
//! `key: value` lines for `name`/`description`) to avoid a YAML
//! dependency; other frontmatter fields are ignored.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Maximum script runtime.
const SCRIPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Maximum script output kept (stdout + stderr combined); the rest is
/// truncated with a marker.
const SCRIPT_OUTPUT_CAP: usize = 16 * 1024;

/// One loaded skill: replacement instructions plus script tools.
#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Markdown body after the frontmatter; replaces the agent's
    /// built-in system prompt when bound.
    pub instructions: String,
    pub scripts: Vec<ScriptDef>,
    /// The skill's own directory; preflight scripts are resolved
    /// against `dir/scripts/` (any regular file, not only the
    /// executable ones exposed as tools).
    pub dir: PathBuf,
}

/// One `[agents.<id>] preflight` entry, resolved against a skill:
/// a script run to completion before the agent's first LLM round,
/// with its output injected into the agent's context. Unlike
/// [`ScriptDef`] the file need not be executable (the runner uses
/// `sh`), so preflight-only orchestrators never appear as tools.
#[derive(Debug, Clone)]
pub struct PreflightDef {
    /// Full entry as configured, e.g. `ipa-gate all`.
    pub label: String,
    /// Script file under `<skill>/scripts/`.
    pub path: PathBuf,
    /// Arguments passed to the script on stdin.
    pub args: String,
    /// Time budget for this entry (`limits.preflight_timeout_secs`).
    pub timeout: std::time::Duration,
}

impl PreflightDef {
    /// Run via `sh <path>` with `cwd = repository`, stdin `args`,
    /// `env` added to the environment, and the configured time budget;
    /// stdout (+ stderr, exit status) is capped like a tool result.
    /// Returns the text and whether the script exited successfully
    /// within its budget.
    pub fn run(
        &self,
        args: &str,
        repository: &Path,
        env: &std::collections::BTreeMap<String, String>,
    ) -> (String, bool) {
        let mut command = std::process::Command::new("sh");
        command
            .arg(&self.path)
            .current_dir(repository)
            .envs(env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let outcome = run_process(command, args, self.timeout);
        match outcome {
            ProcessOutcome::SpawnFailed(err) => (
                format!("error: could not run preflight script: {err}"),
                false,
            ),
            ProcessOutcome::WaitFailed(err) => (
                format!("error: could not wait for preflight script: {err}"),
                false,
            ),
            ProcessOutcome::TimedOut => (
                format!(
                    "error: preflight script exceeded the {}s time limit",
                    self.timeout.as_secs()
                ),
                false,
            ),
            ProcessOutcome::Finished(output) => {
                let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                if !stderr.trim().is_empty() {
                    text.push_str("\n[stderr]\n");
                    text.push_str(&stderr);
                }
                let ok = output.status.success();
                if !ok {
                    text.push_str(&format!(
                        "\n[exit status: {}]",
                        output.status.code().unwrap_or(-1)
                    ));
                }
                truncate_utf8(&mut text, SCRIPT_OUTPUT_CAP);
                (text, ok)
            }
        }
    }
}

/// One executable script under `<skill>/scripts/`, exposed to the
/// model as a tool.
#[derive(Debug, Clone)]
pub struct ScriptDef {
    /// Wire tool name: `run_<skill>_<file_stem>`, `[a-zA-Z0-9_-]{1,64}`.
    pub tool_name: String,
    pub description: String,
    pub path: PathBuf,
}

impl ScriptDef {
    /// The tool definition offered to the model.
    pub fn tool_def(&self) -> crate::llm::openai::ToolDef {
        crate::llm::openai::ToolDef {
            kind: "function".to_owned(),
            function: crate::llm::openai::FunctionDef {
                name: self.tool_name.clone(),
                description: self.description.clone(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "args": {"type": "string", "description": "Arbitrary text passed to the script on stdin."}
                    },
                    "required": ["args"]
                }),
            },
        }
    }

    /// Run the script: cwd `repository`, stdin `args`, `env` added to
    /// the environment, 30s timeout, stdout with stderr appended after
    /// a `\n[stderr]\n` separator, capped at 16 KiB. Returns the text
    /// fed back to the model.
    pub fn run(
        &self,
        args: &str,
        repository: &Path,
        env: &std::collections::BTreeMap<String, String>,
    ) -> String {
        let mut command = std::process::Command::new(&self.path);
        command
            .current_dir(repository)
            .envs(env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        match run_process(command, args, SCRIPT_TIMEOUT) {
            ProcessOutcome::SpawnFailed(err) => {
                format!("error: could not run script: {err}")
            }
            ProcessOutcome::WaitFailed(err) => {
                format!("error: could not wait for script: {err}")
            }
            ProcessOutcome::TimedOut => format!(
                "error: script exceeded the {}s time limit",
                SCRIPT_TIMEOUT.as_secs()
            ),
            ProcessOutcome::Finished(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                let mut text = stdout;
                if !stderr.trim().is_empty() {
                    text.push_str("\n[stderr]\n");
                    text.push_str(&stderr);
                }
                if !output.status.success() {
                    text.push_str(&format!(
                        "\n[exit status: {}]",
                        output.status.code().unwrap_or(-1)
                    ));
                }
                truncate_utf8(&mut text, SCRIPT_OUTPUT_CAP);
                text
            }
        }
    }
}

/// Result of spawning and waiting for a script process.
enum ProcessOutcome {
    SpawnFailed(std::io::Error),
    WaitFailed(std::io::Error),
    TimedOut,
    Finished(std::process::Output),
}

/// Spawn `command` with `args` written to its stdin and wait up to
/// `timeout` (killing the child at the deadline). Captures stdout and
/// stderr.
fn run_process(
    mut command: std::process::Command,
    args: &str,
    timeout: std::time::Duration,
) -> ProcessOutcome {
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return ProcessOutcome::SpawnFailed(err),
    };
    if let Some(mut stdin) = child.stdin.take() {
        // A closed stdin on script exit must not fail the write.
        let _ = stdin.write_all(args.as_bytes());
    }
    match wait_with_timeout(&mut child, timeout) {
        Ok(output) => match output {
            Some(output) => ProcessOutcome::Finished(output),
            None => ProcessOutcome::TimedOut,
        },
        Err(err) => ProcessOutcome::WaitFailed(err),
    }
}

/// [`std::process::Child::wait`] with a deadline: on timeout the child
/// is killed and `None` is returned. Captures stdout/stderr.
fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
) -> std::io::Result<Option<std::process::Output>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait()? {
            Some(_) => break,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(None);
            }
            None => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }
    // Reap the captured pipes; the child has exited so this cannot hang.
    let stdout = read_all(child.stdout.take());
    let stderr = read_all(child.stderr.take());
    let status = child.wait()?;
    Ok(Some(std::process::Output {
        status,
        stdout,
        stderr,
    }))
}

fn read_all(pipe: Option<impl std::io::Read>) -> Vec<u8> {
    let mut buffer = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut buffer);
    }
    buffer
}

/// Cap `text` at `max_bytes` on a char boundary, marking the cut.
fn truncate_utf8(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut boundary = max_bytes;
    while !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text.truncate(boundary);
    text.push_str("…[truncated]");
}

impl Skill {
    /// Resolve one `[agents.<id>] preflight` entry (`name [args]`)
    /// against this skill's `scripts/` directory. Any regular file
    /// matches — executable or not — by file name or file stem, so
    /// preflight-only orchestrators need no executable bit (and thus
    /// are never exposed as model tools). Fails loudly on unknown or
    /// path-shaped names.
    pub fn resolve_preflight(
        &self,
        entry: &str,
        timeout: std::time::Duration,
    ) -> anyhow::Result<PreflightDef> {
        let entry = entry.trim();
        let (name, args) = match entry.split_once(char::is_whitespace) {
            Some((name, args)) => (name, args.trim()),
            None => (entry, ""),
        };
        if name.is_empty() {
            anyhow::bail!("skill '{}': empty preflight entry", self.name);
        }
        if name.contains('/') || name.contains('\\') || name.contains("..") {
            anyhow::bail!(
                "skill '{}': preflight entry {:?} must be a plain script name, not a path",
                self.name,
                entry
            );
        }
        let scripts_dir = self.dir.join("scripts");
        // A skill without a scripts/ directory simply has no preflight
        // scripts; report the entry as not found.
        let candidates = match std::fs::read_dir(&scripts_dir) {
            Ok(candidates) => candidates,
            Err(_) => {
                anyhow::bail!(
                    "skill '{}': preflight script '{}' not found under {}",
                    self.name,
                    name,
                    scripts_dir.display()
                );
            }
        };
        for candidate in candidates {
            let path = candidate?.path();
            if !path.is_file() {
                continue;
            }
            let matches = path.file_name().and_then(|n| n.to_str()) == Some(name)
                || path.file_stem().and_then(|s| s.to_str()) == Some(name);
            if matches {
                return Ok(PreflightDef {
                    label: entry.to_owned(),
                    path,
                    args: args.to_owned(),
                    timeout,
                });
            }
        }
        anyhow::bail!(
            "skill '{}': preflight script '{}' not found under {}",
            self.name,
            name,
            scripts_dir.display()
        );
    }
}

/// Load skills from the given directories. Each subdirectory with a
/// `SKILL.md` becomes a skill; subdirectories without one are skipped
/// silently. Malformed skills fail loudly with the file path.
pub fn load_skills(dirs: &[PathBuf]) -> anyhow::Result<Vec<Skill>> {
    let mut skills = Vec::new();
    for dir in dirs {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) => anyhow::bail!("could not read skill directory {}: {err}", dir.display()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let skill_md = path.join("SKILL.md");
            if !skill_md.is_file() {
                // Not a skill folder (e.g. references/); skip silently.
                continue;
            }
            // Canonicalize so script paths stay valid regardless of the
            // process working directory: scripts execute with the
            // repository under review as cwd, which is usually not the
            // directory the skill was discovered from.
            let path = path.canonicalize().unwrap_or(path);
            skills.push(parse_skill(&path, &skill_md)?);
        }
    }
    Ok(skills)
}

/// Parse one `<skill>/SKILL.md`.
fn parse_skill(dir: &Path, skill_md: &Path) -> anyhow::Result<Skill> {
    let text = std::fs::read_to_string(skill_md)
        .map_err(|e| anyhow::anyhow!("could not read {}: {e}", skill_md.display()))?;
    let (frontmatter, instructions) = split_frontmatter(&text)
        .ok_or_else(|| anyhow::anyhow!("{}: missing YAML frontmatter", skill_md.display()))?;

    let name = frontmatter_value(frontmatter, "name").ok_or_else(|| {
        anyhow::anyhow!("{}: frontmatter is missing 'name'", skill_md.display())
    })?;
    let description = frontmatter_value(frontmatter, "description").ok_or_else(|| {
        anyhow::anyhow!("{}: frontmatter is missing 'description'", skill_md.display())
    })?;

    if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        anyhow::bail!(
            "{}: skill name must match [a-z0-9-]+ and be 1-64 characters, got {:?}",
            skill_md.display(),
            name
        );
    }
    let dir_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if name != dir_name {
        anyhow::bail!(
            "{}: skill name {name:?} must equal the directory name {dir_name:?}",
            skill_md.display()
        );
    }
    if description.is_empty() || description.len() > 1024 {
        anyhow::bail!(
            "{}: 'description' must be 1-1024 characters",
            skill_md.display()
        );
    }

    let scripts = load_scripts(dir, name)?;
    Ok(Skill {
        name: name.to_owned(),
        description: description.to_owned(),
        instructions: instructions.trim_start_matches('\n').to_owned(),
        scripts,
        dir: dir.to_owned(),
    })
}

/// Split `---`-delimited YAML frontmatter from the markdown body.
/// Returns `(frontmatter block, body)` when the file starts with a
/// frontmatter block.
fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("---\n")?;
    let end = rest.find("\n---")?;
    let body_start = rest[end + 1..]
        .strip_prefix("---")
        .map(|after| after.strip_prefix('\n').unwrap_or(after))?;
    Some((&rest[..end], body_start))
}

/// Read one flat `key: value` line from the frontmatter. Values may be
/// single- or double-quoted; other lines are ignored.
fn frontmatter_value<'a>(frontmatter: &'a str, key: &str) -> Option<&'a str> {
    for line in frontmatter.lines() {
        let line = line.trim();
        let Some((k, value)) = line.split_once(':') else {
            continue;
        };
        if k.trim() != key {
            continue;
        }
        let value = value.trim();
        let unquoted = if let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            inner
        } else if let Some(inner) = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
            inner
        } else {
            value
        };
        return Some(unquoted);
    }
    None
}

/// Every executable regular file directly under `<skill>/scripts/`
/// becomes a `ScriptDef`. Non-executable files are skipped.
fn load_scripts(dir: &Path, skill_name: &str) -> anyhow::Result<Vec<ScriptDef>> {
    let scripts_dir = dir.join("scripts");
    if !scripts_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut scripts = Vec::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&scripts_dir)
        .map_err(|e| anyhow::anyhow!("could not read {}: {e}", scripts_dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for path in entries {
        let meta = std::fs::metadata(&path)
            .map_err(|e| anyhow::anyhow!("could not stat {}: {e}", path.display()))?;
        if !meta.is_file() {
            continue;
        }
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        if !executable {
            continue;
        }
        let file_stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow::anyhow!("{}: non-UTF-8 script name", path.display()))?;
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let tool_name = format!("run_{skill_name}_{file_stem}");
        if tool_name.is_empty()
            || tool_name.len() > 64
            || !tool_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            anyhow::bail!(
                "{}: derived tool name {tool_name:?} must match [a-zA-Z0-9_-]{{1,64}}",
                path.display()
            );
        }
        scripts.push(ScriptDef {
            tool_name,
            description: format!(
                "Execute the skill script '{file_name}'. Input: JSON object with string \
                 field \"args\" (arbitrary text). Output: the script's stdout (truncated)."
            ),
            path,
        });
    }
    Ok(scripts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(dir: &Path, name: &str, body: &str) -> PathBuf {
        let skill_dir = dir.join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        let skill_md = format!(
            "---\nname: {name}\ndescription: \"Test skill.\"\n---\n\n{body}"
        );
        std::fs::write(skill_dir.join("SKILL.md"), skill_md).unwrap();
        skill_dir
    }

    #[cfg(unix)]
    fn make_executable(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn loads_name_description_and_instructions() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "my-skill", "Line one.\nLine two.\n");
        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "my-skill");
        assert_eq!(skills[0].description, "Test skill.");
        assert_eq!(skills[0].instructions, "Line one.\nLine two.\n");
        assert!(skills[0].scripts.is_empty());
    }

    #[test]
    fn skips_directories_without_skill_md() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("references")).unwrap();
        write_skill(dir.path(), "real-skill", "body");
        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "real-skill");
    }

    #[test]
    fn name_mismatch_with_directory_fails() {
        let dir = tempfile::tempdir().unwrap();
        // Directory "folder" but frontmatter name "other".
        let skill_dir = dir.path().join("folder");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: other\ndescription: \"Test skill.\"\n---\n\nbody",
        )
        .unwrap();
        let err = load_skills(&[dir.path().to_path_buf()]).unwrap_err();
        assert!(err.to_string().contains("must equal the directory name"), "{err}");
    }

    #[test]
    fn invalid_name_characters_fail() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "bad_name", "body");
        let err = load_skills(&[dir.path().to_path_buf()]).unwrap_err();
        assert!(err.to_string().contains("[a-z0-9-]"), "{err}");
    }

    #[test]
    fn missing_frontmatter_fails() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("no-frontmatter");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "just markdown").unwrap();
        let err = load_skills(&[dir.path().to_path_buf()]).unwrap_err();
        assert!(err.to_string().contains("frontmatter"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn executable_scripts_become_tool_defs() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = write_skill(dir.path(), "demo", "body");
        let scripts_dir = skill_dir.join("scripts");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        make_executable(&scripts_dir.join("echo.sh"), "#!/bin/sh\ncat\n");
        std::fs::write(scripts_dir.join("notes.txt"), "not executable").unwrap();

        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        assert_eq!(skills[0].scripts.len(), 1);
        let script = &skills[0].scripts[0];
        assert_eq!(script.tool_name, "run_demo_echo");
        assert!(script.description.contains("echo.sh"));

        let tool = script.tool_def();
        assert_eq!(tool.kind, "function");
        assert_eq!(tool.function.name, "run_demo_echo");
        assert_eq!(
            tool.function.parameters["properties"]["args"]["type"],
            "string"
        );

        // Round trip: the script echoes stdin back.
        let output = script.run("hello", dir.path(), &std::collections::BTreeMap::new());
        assert_eq!(output.trim(), "hello");
    }

    #[cfg(unix)]
    #[test]
    fn failing_script_reports_stderr_and_status() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = write_skill(dir.path(), "boom", "body");
        let scripts_dir = skill_dir.join("scripts");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        make_executable(
            &scripts_dir.join("fail.sh"),
            "#!/bin/sh\necho before >&2\nexit 3\n",
        );
        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        let output = skills[0].scripts[0].run("x", dir.path(), &std::collections::BTreeMap::new());
        assert!(output.contains("[stderr]"));
        assert!(output.contains("before"));
        assert!(output.contains("[exit status: 3]"), "{output}");
    }

    #[cfg(unix)]
    #[test]
    fn preflight_resolves_any_script_file_and_runs_via_sh() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = write_skill(dir.path(), "gated", "body");
        let scripts_dir = skill_dir.join("scripts");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        // A non-executable orchestrator: resolvable as a preflight but
        // never exposed as a model tool.
        std::fs::write(
            scripts_dir.join("gate"),
            "#!/bin/sh\necho \"gate:$(cat)\"\n",
        )
        .unwrap();
        make_executable(&scripts_dir.join("probe.sh"), "#!/bin/sh\ncat\n");

        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        let skill = &skills[0];
        // Only the executable file became a tool.
        assert_eq!(skill.scripts.len(), 1);
        assert_eq!(skill.scripts[0].tool_name, "run_gated_probe");

        // Plain name resolves the non-executable file; args ride stdin.
        let preflight = skill
            .resolve_preflight("gate phase1", std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(preflight.label, "gate phase1");
        assert_eq!(preflight.args, "phase1");
        assert!(preflight.path.ends_with("gate"));
        let (text, ok) =
            preflight.run(&preflight.args, dir.path(), &std::collections::BTreeMap::new());
        assert!(ok, "{text}");
        assert!(text.contains("gate:phase1"), "{text}");

        // Stem matching resolves executable files too.
        let preflight = skill
            .resolve_preflight("probe", std::time::Duration::from_secs(60))
            .unwrap();
        assert!(preflight.path.ends_with("probe.sh"));
    }

    #[test]
    fn preflight_resolution_rejects_unknown_and_path_entries() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "gated", "body");
        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        let skill = &skills[0];
        let timeout = std::time::Duration::from_secs(60);

        let err = skill.resolve_preflight("no-such-script", timeout).unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");

        let err = skill.resolve_preflight("../etc/passwd", timeout).unwrap_err();
        assert!(err.to_string().contains("plain script name"), "{err}");

        let err = skill.resolve_preflight("", timeout).unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn preflight_timeout_and_failure_report_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = write_skill(dir.path(), "gated", "body");
        let scripts_dir = skill_dir.join("scripts");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        std::fs::write(scripts_dir.join("slow"), "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::write(scripts_dir.join("bad"), "#!/bin/sh\necho boom >&2\nexit 3\n").unwrap();
        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        let skill = &skills[0];

        let preflight = skill
            .resolve_preflight("slow", std::time::Duration::from_secs(1))
            .unwrap();
        let (text, ok) = preflight.run("", dir.path(), &std::collections::BTreeMap::new());
        assert!(!ok);
        assert!(text.contains("exceeded the 1s time limit"), "{text}");

        let preflight = skill
            .resolve_preflight("bad", std::time::Duration::from_secs(10))
            .unwrap();
        let (text, ok) = preflight.run("", dir.path(), &std::collections::BTreeMap::new());
        assert!(!ok);
        assert!(text.contains("[stderr]"));
        assert!(text.contains("[exit status: 3]"), "{text}");
    }

    #[test]
    fn truncation_caps_output() {
        let mut text = "x".repeat(20 * 1024);
        truncate_utf8(&mut text, SCRIPT_OUTPUT_CAP);
        assert!(text.len() <= SCRIPT_OUTPUT_CAP + "…[truncated]".len());
        assert!(text.ends_with("…[truncated]"));
    }
}

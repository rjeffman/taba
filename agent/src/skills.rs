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

    /// Run the script: cwd `repository`, stdin `args`, 30s timeout,
    /// stdout with stderr appended after a `\n[stderr]\n` separator,
    /// capped at 16 KiB. Returns the text fed back to the model.
    pub fn run(&self, args: &str, repository: &Path) -> String {
        let mut command = std::process::Command::new(&self.path);
        command
            .current_dir(repository)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => return format!("error: could not run script: {err}"),
        };
        if let Some(mut stdin) = child.stdin.take() {
            // A closed stdin on script exit must not fail the write.
            let _ = stdin.write_all(args.as_bytes());
        }
        let outcome = match wait_with_timeout(&mut child, SCRIPT_TIMEOUT) {
            Ok(output) => output,
            Err(err) => return format!("error: could not wait for script: {err}"),
        };
        let Some(output) = outcome else {
            // Timed out and killed: report the limit.
            return format!(
                "error: script exceeded the {}s time limit",
                SCRIPT_TIMEOUT.as_secs()
            );
        };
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
        let output = script.run("hello", dir.path());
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
        let output = skills[0].scripts[0].run("x", dir.path());
        assert!(output.contains("[stderr]"));
        assert!(output.contains("before"));
        assert!(output.contains("[exit status: 3]"), "{output}");
    }

    #[test]
    fn truncation_caps_output() {
        let mut text = "x".repeat(20 * 1024);
        truncate_utf8(&mut text, SCRIPT_OUTPUT_CAP);
        assert!(text.len() <= SCRIPT_OUTPUT_CAP + "…[truncated]".len());
        assert!(text.ends_with("…[truncated]"));
    }
}

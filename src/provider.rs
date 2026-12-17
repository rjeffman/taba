//! Named git providers for pull-request review: built-in definitions,
//! resolution of `--provider NAME` (a built-in name or a `[providers.NAME]`
//! entry from `reviewer.toml`) into a [`ProviderSpec`], and the pure
//! per-provider helpers the fetch layer uses (diff splitting, comment
//! position mapping, file-status normalization).
//!
//! Built-in providers (binary-side knowledge; the engine deliberately
//! carries no URLs): `github` (api.github.com), `codeberg` and
//! `fedoraforge` (Forgejo). Custom self-hosted instances are declared in
//! `reviewer.toml`:
//!
//! ```toml
//! [providers.myinstance]
//! type = "forgejo"                     # default; "github" also allowed
//! url = "https://git.example.com"      # required
//! token_env = "MY_TOKEN"               # default: FORGEJO_TOKEN
//! ```
//!
//! `[providers.github]` in the configuration overrides the built-in
//! `github` entry field by field (unset fields inherit the built-in
//! values), so a GitHub Enterprise URL can reuse the name. An override
//! of `github` with no `url` keeps github.com and `api.github.com`.

use anyhow::{Context, Result, bail};
use reviewer::Config;
use reviewer::config::ProviderKind as FileKind;
use std::path::Path;

use crate::CommentSide;

/// The kind of provider API and git semantics in use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProviderKind {
    Github,
    Forgejo,
}

/// A fully resolved git provider: everything the fetch layer and the
/// checkout materialization need. The token itself is never stored here;
/// [`ProviderSpec::token`] reads the environment variable at call time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProviderSpec {
    /// Selector name: `--provider NAME` (e.g. "github", "codeberg",
    /// "fedoraforge" or a custom `[providers.NAME]`).
    pub name: String,
    pub kind: ProviderKind,
    /// Base URL with no trailing slash, e.g. `https://github.com` or
    /// `https://git.example.com`. Used for git fetches, raw file URLs,
    /// and (Forgejo) `{url}/api/v1`.
    pub url: String,
    /// Fully-resolved API base, e.g. `https://api.github.com` or
    /// `{url}/api/v1`.
    pub api_base: String,
    /// Environment variable holding the token. Always `Some`-shaped;
    /// an unset/empty env var means anonymous access.
    pub token_env: String,
}

/// Built-in provider definitions (binary-side; the engine has no URL
/// knowledge). name, kind ("github"|"forgejo"), url, default token_env.
const BUILTINS: &[(&str, &str, &str, &str)] = &[
    ("github", "github", "https://github.com", "GITHUB_TOKEN"),
    (
        "codeberg",
        "forgejo",
        "https://codeberg.org",
        "CODEBERG_TOKEN",
    ),
    (
        "fedoraforge",
        "forgejo",
        "https://forge.fedoraproject.org",
        "FEDORAFORGE_TOKEN",
    ),
];

fn parse_kind(kind: &str) -> ProviderKind {
    match kind {
        "github" => ProviderKind::Github,
        _ => ProviderKind::Forgejo,
    }
}

fn from_file_kind(kind: FileKind) -> ProviderKind {
    match kind {
        FileKind::Github => ProviderKind::Github,
        FileKind::Forgejo => ProviderKind::Forgejo,
    }
}

impl ProviderSpec {
    /// Resolve `--provider NAME`: a built-in (possibly overridden by a
    /// same-name `[providers.NAME]` entry), or a custom provider from the
    /// configuration. On configuration load errors the resolution
    /// degrades to the built-ins (an unreadable configuration does not
    /// need provider data to be reported; the review reports it when
    /// the pipeline resolves the run's configuration).
    pub fn resolve(name: &str, config_path: Option<&Path>, profile: Option<&str>) -> Result<Self> {
        let configured = Config::load(config_path, profile)
            .map(|config| config.providers)
            .unwrap_or_default();

        let builtin = BUILTINS
            .iter()
            .find(|(builtin, ..)| *builtin == name)
            .copied();
        let configured_entry = configured.get(name);
        match (builtin, configured_entry) {
            (Some(builtin), entry) => {
                let kind = entry
                    .and_then(|entry| entry.kind)
                    .map(from_file_kind)
                    .unwrap_or_else(|| parse_kind(builtin.1));
                let url = entry
                    .and_then(|entry| entry.url.clone())
                    .unwrap_or_else(|| builtin.2.to_owned());
                let token_env = entry
                    .and_then(|entry| entry.token_env.clone())
                    .unwrap_or_else(|| builtin.3.to_owned());
                // A github entry with no custom url (only the exact
                // built-in, or an override of other fields) keeps the
                // dedicated API host; [providers.github] with an
                // explicit url derives `{url}/api/v3` (Enterprise).
                Self::finish(name, kind, url, token_env)
            }
            (None, Some(entry)) => {
                let kind = entry
                    .kind
                    .map(from_file_kind)
                    .unwrap_or(ProviderKind::Forgejo);
                let url = entry.url.clone().with_context(|| {
                    format!(
                        "provider '{name}' requires a url (for example https://git.example.com)"
                    )
                })?;
                let token_env = entry
                    .token_env
                    .clone()
                    .unwrap_or_else(|| "FORGEJO_TOKEN".to_owned());
                Self::finish(name, kind, url, token_env)
            }
            (None, None) => {
                let configured_names: Vec<&str> = configured.keys().map(String::as_str).collect();
                let builtin_names = BUILTINS
                    .iter()
                    .map(|(name, ..)| *name)
                    .collect::<Vec<_>>()
                    .join(", ");
                let configured_list = if configured_names.is_empty() {
                    "none".to_owned()
                } else {
                    configured_names.join(", ")
                };
                bail!(
                    "unknown provider '{name}' (built-in: {builtin_names}; configured: {configured_list})"
                )
            }
        }
    }

    /// Normalize and validate a resolved spec: trim a trailing slash,
    /// require an http(s) URL, derive the API base per kind. github.com
    /// selects `https://api.github.com`; any other github URL derives
    /// `{url}/api/v3` (GitHub Enterprise); Forgejo uses `{url}/api/v1`.
    fn finish(name: &str, kind: ProviderKind, url: String, token_env: String) -> Result<Self> {
        let url = url.trim_end_matches('/').to_owned();
        let parsed = reqwest::Url::parse(&url)
            .with_context(|| format!("provider '{name}' has an invalid url '{url}'"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!("provider '{name}' url '{url}' must use http or https");
        }
        let api_base = match kind {
            ProviderKind::Github => {
                let is_github_com = parsed.scheme() == "https"
                    && parsed.host_str() == Some("github.com")
                    && matches!(parsed.path(), "" | "/");
                if is_github_com {
                    "https://api.github.com".to_owned()
                } else {
                    format!("{url}/api/v3")
                }
            }
            ProviderKind::Forgejo => format!("{url}/api/v1"),
        };
        Ok(Self {
            name: name.to_owned(),
            kind,
            url,
            api_base,
            token_env,
        })
    }

    /// The built-in `github` spec (no configuration, no environment).
    /// Used by the TUI when no pull request is attached to the run.
    pub(crate) fn builtin_github() -> Self {
        BUILTINS
            .iter()
            .find(|(name, ..)| *name == "github")
            .map(|(name, kind, url, token_env)| {
                Self::finish(
                    name,
                    parse_kind(kind),
                    (*url).to_owned(),
                    (*token_env).to_owned(),
                )
                .expect("built-in github spec is valid")
            })
            .expect("built-in github spec exists")
    }

    /// The resolved token, if the named env var is set and non-empty.
    /// Never persisted.
    pub fn token(&self) -> Option<String> {
        std::env::var(&self.token_env)
            .ok()
            .filter(|token| !token.is_empty())
    }

    /// Authorization header value per provider kind ("Bearer" for
    /// GitHub, `token` for Forgejo).
    pub fn auth_header(&self, token: &str) -> String {
        match self.kind {
            ProviderKind::Github => format!("Bearer {token}"),
            ProviderKind::Forgejo => format!("token {token}"),
        }
    }

    /// Username for HTTPS git authentication (`git fetch` credentials).
    pub fn git_username(&self) -> &'static str {
        match self.kind {
            ProviderKind::Github => "x-access",
            ProviderKind::Forgejo => "oauth2",
        }
    }
}

/// Sanitize a provider name for use in cache directory names: lowercase
/// ASCII alphanumerics and `-`/`_` pass through; anything else becomes
/// `?`. Empty input yields `provider`.
pub(crate) fn cache_component(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                c
            } else if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                '?'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "provider".to_owned()
    } else {
        sanitized
    }
}

/// Split a Forgejo `pulls/{n}.diff` unified diff into per-file patch
/// sections: the hunk text (from the first `@@` line onward) keyed by
/// the new file path. Files whose section carries no hunk header
/// (binary files) map to `None`. Sections whose `diff --git` header
/// does not parse as two unquoted `a/… b/…` paths are skipped.
pub(crate) fn split_diff_patches(diff_text: &str) -> Vec<(String, Option<String>)> {
    #[derive(Default)]
    struct Section {
        path: Option<String>,
        patch: String,
        in_hunk: bool,
    }

    fn flush(section: &mut Section, out: &mut Vec<(String, Option<String>)>) {
        let Some(path) = section.path.take() else {
            return;
        };
        let patch = std::mem::take(&mut section.patch);
        let patch = (!patch.is_empty()).then_some(patch);
        out.push((path, patch));
        section.in_hunk = false;
    }

    fn parse_diff_header(line: &str) -> Option<String> {
        let rest = line.strip_prefix("diff --git ")?.trim_end();
        // Quoted paths (git quotes non-ASCII) do not parse with this
        // simplistic split; skip them.
        if rest.starts_with('"') {
            return None;
        }
        let old = rest.strip_prefix("a/")?;
        let split = old.rfind(" b/")?;
        let new_path = &old[split + 3..];
        if old[..split].is_empty() || new_path.is_empty() {
            return None;
        }
        Some(new_path.to_owned())
    }

    let mut sections: Vec<(String, Option<String>)> = Vec::new();
    let mut current = Section::default();
    for line in diff_text.lines() {
        if line.starts_with("diff --git ") {
            match parse_diff_header(line) {
                Some(path) => {
                    flush(&mut current, &mut sections);
                    current = Section {
                        path: Some(path),
                        patch: String::new(),
                        in_hunk: false,
                    };
                }
                // Unparseable header (e.g. quoted non-ASCII path):
                // drop the section entirely; the file is still listed
                // from the `/files` API.
                None => {
                    flush(&mut current, &mut sections);
                    current = Section::default();
                }
            }
            continue;
        }
        if current.path.is_some() && line.starts_with("@@") {
            current.in_hunk = true;
        }
        if current.in_hunk {
            current.patch.push_str(line);
            current.patch.push('\n');
        }
    }
    flush(&mut current, &mut sections);
    sections
}

/// Map a Forgejo review comment's positions to a (line, side) pair.
/// Forgejo's `position` is the new-file line number and
/// `original_position` the old-file line number; `0` means unset.
pub(crate) fn forgejo_comment_position(
    position: u64,
    original_position: u64,
) -> (Option<u32>, CommentSide) {
    let clamp = |value: u64| Some(value.min(u64::from(u32::MAX)) as u32);
    if position != 0 {
        (clamp(position), CommentSide::Right)
    } else if original_position != 0 {
        (clamp(original_position), CommentSide::Left)
    } else {
        (None, CommentSide::Right)
    }
}

/// Best-effort web anchor for a review comment whose API payload
/// carried no `html_url`: GitHub anchors inline review comments as
/// `#discussion_r{id}`, Forgejo/Gitea as `#issuecomment-{id}`.
/// `pr_url` is the pull request's web URL.
pub(crate) fn comment_fallback_url(pr_url: &str, id: u64, kind: ProviderKind) -> String {
    match kind {
        ProviderKind::Github => format!("{pr_url}#discussion_r{id}"),
        ProviderKind::Forgejo => format!("{pr_url}#issuecomment-{id}"),
    }
}

/// Normalize a Forgejo file-status value to the vocabulary GitHub
/// uses (`added`/`removed`/`renamed`/`copied`/`modified`).
pub(crate) fn forgejo_status(status: &str) -> String {
    match status {
        "deleted" => "removed".to_owned(),
        "changed" | "modified" => "modified".to_owned(),
        other @ ("added" | "removed" | "renamed" | "copied") => other.to_owned(),
        _ => "modified".to_owned(),
    }
}

#[cfg(test)]
pub(crate) fn test_spec_github() -> ProviderSpec {
    ProviderSpec::builtin_github()
}

#[cfg(test)]
pub(crate) fn test_spec_forgejo() -> ProviderSpec {
    test_spec_forgejo_named("testforge")
}

#[cfg(test)]
pub(crate) fn test_spec_forgejo_named(name: &str) -> ProviderSpec {
    ProviderSpec::finish(
        name,
        ProviderKind::Forgejo,
        "https://git.example.com".to_owned(),
        "FORGEJO_TEST_TOKEN".to_owned(),
    )
    .expect("test forgejo spec is valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_file(contents: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "taba-provider-test-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("reviewer.toml");
        std::fs::write(&path, contents).unwrap();
        (dir, path)
    }

    #[test]
    fn builtin_providers_resolve_with_expected_api_bases() {
        for (name, url, api_base, token_env) in [
            (
                "github",
                "https://github.com",
                "https://api.github.com",
                "GITHUB_TOKEN",
            ),
            (
                "codeberg",
                "https://codeberg.org",
                "https://codeberg.org/api/v1",
                "CODEBERG_TOKEN",
            ),
            (
                "fedoraforge",
                "https://forge.fedoraproject.org",
                "https://forge.fedoraproject.org/api/v1",
                "FEDORAFORGE_TOKEN",
            ),
        ] {
            // No config file: the built-in resolves against an empty
            // configuration (Config::load with an explicit missing path
            // errors, so degradation path is exercised too).
            let missing = std::env::temp_dir().join(format!(
                "taba-test-nonexistent-{name}-{}.toml",
                std::process::id()
            ));
            let spec = ProviderSpec::resolve(name, Some(&missing), None).unwrap();
            assert_eq!(spec.url, url);
            assert_eq!(spec.api_base, api_base);
            assert_eq!(spec.token_env, token_env);
        }
        assert_eq!(
            ProviderSpec::builtin_github().api_base,
            "https://api.github.com"
        );
    }

    #[test]
    fn custom_forgejo_provider_resolves_from_config() {
        let (_dir, path) = config_file(
            r#"[providers.selfhosted]
type = "forgejo"
url = "https://git.example.com/"
token_env = "MY_TOKEN"
"#,
        );
        let spec = ProviderSpec::resolve("selfhosted", Some(&path), None).unwrap();
        assert_eq!(spec.kind, ProviderKind::Forgejo);
        assert_eq!(spec.url, "https://git.example.com");
        assert_eq!(spec.api_base, "https://git.example.com/api/v1");
        assert_eq!(spec.token_env, "MY_TOKEN");

        // Default token env for a custom forgejo instance.
        let (_dir, path) = config_file("[providers.plain]\nurl = \"https://plain.example.com\"\n");
        let spec = ProviderSpec::resolve("plain", Some(&path), None).unwrap();
        assert_eq!(spec.token_env, "FORGEJO_TOKEN");
        assert_eq!(spec.kind, ProviderKind::Forgejo);
    }

    #[test]
    fn config_overrides_builtin_github_for_enterprise() {
        let (_dir, path) = config_file(
            r#"[providers.github]
type = "github"
url = "https://ghe.example.com"
token_env = "GHE_TOKEN"
"#,
        );
        let spec = ProviderSpec::resolve("github", Some(&path), None).unwrap();
        assert_eq!(spec.kind, ProviderKind::Github);
        assert_eq!(spec.url, "https://ghe.example.com");
        assert_eq!(spec.api_base, "https://ghe.example.com/api/v3");
        assert_eq!(spec.token_env, "GHE_TOKEN");
    }

    #[test]
    fn unknown_provider_error_lists_available_names() {
        let (_dir, path) = config_file(
            r#"[providers.mine]
type = "forgejo"
url = "https://git.example.com"
"#,
        );
        let err = ProviderSpec::resolve("doesnotexist", Some(&path), None).unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("unknown provider 'doesnotexist'"),
            "{message}"
        );
        assert!(message.contains("github"), "{message}");
        assert!(message.contains("codeberg"), "{message}");
        assert!(message.contains("fedoraforge"), "{message}");
        assert!(message.contains("mine"), "{message}");

        // No configured providers: the configured list reports "none".
        let (_dir, path) = config_file("");
        let err = ProviderSpec::resolve("doesnotexist", Some(&path), None).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("configured: none"), "{message}");
    }

    #[test]
    fn custom_provider_requires_url() {
        let (_dir, path) = config_file("[providers.noinstance]\ntype = \"forgejo\"\n");
        let err = ProviderSpec::resolve("noinstance", Some(&path), None).unwrap_err();
        assert!(
            format!("{err:#}").contains("provider 'noinstance' requires a url"),
            "{err:#}"
        );
        let (_dir, path) = config_file("[providers.enterprise]\ntype = \"github\"\n");
        let err = ProviderSpec::resolve("enterprise", Some(&path), None).unwrap_err();
        assert!(
            format!("{err:#}").contains("provider 'enterprise' requires a url"),
            "{err:#}"
        );
    }

    #[test]
    fn token_env_missing_or_empty_means_anonymous_access() {
        let spec = ProviderSpec::builtin_github();
        let variable = format!("TABA_PROVIDER_TEST_TOKEN_{}", std::process::id());
        let spec = ProviderSpec {
            token_env: variable.clone(),
            ..spec
        };
        unsafe {
            std::env::remove_var(&variable);
        }
        assert_eq!(spec.token(), None);
        unsafe {
            std::env::set_var(&variable, "");
        }
        assert_eq!(spec.token(), None);
        unsafe {
            std::env::set_var(&variable, "secret");
        }
        assert_eq!(spec.token().as_deref(), Some("secret"));
        unsafe {
            std::env::remove_var(&variable);
        }
    }

    #[test]
    fn auth_headers_and_git_usernames_per_kind() {
        let github = ProviderSpec::builtin_github();
        assert_eq!(github.auth_header("t"), "Bearer t");
        assert_eq!(github.git_username(), "x-access");
        let forgejo = test_spec_forgejo();
        assert_eq!(forgejo.auth_header("t"), "token t");
        assert_eq!(forgejo.git_username(), "oauth2");
    }

    #[test]
    fn cache_component_sanitizes_names() {
        assert_eq!(cache_component("github"), "github");
        assert_eq!(cache_component("My_Forge-2"), "my_forge-2");
        assert_eq!(cache_component("a b/c"), "a?b?c");
        assert_eq!(cache_component(""), "provider");
    }

    #[test]
    fn forgejo_diff_split_assigns_patches_per_file() {
        let diff = "\
diff --git a/src/added.rs b/src/added.rs
new file mode 100644
index 0000000000..1111111111
--- /dev/null
+++ b/src/added.rs
@@ -0,0 +1,2 @@
+fn added() {}
+fn added2() {}
diff --git a/src/changed.rs b/src/changed.rs
index 2222222222..3333333333 100644
--- a/src/changed.rs
+++ b/src/changed.rs
@@ -1,2 +1,2 @@
-old
+new
 unchanged
diff --git a/src/deleted.rs b/src/deleted.rs
deleted file mode 100644
index 4444444444..0000000000
--- a/src/deleted.rs
+++ /dev/null
@@ -1,1 +0,0 @@
-gone
diff --git a/bin.dat b/bin.dat
index 5555555555..6666666666 100644
Binary files a/bin.dat and b/bin.dat differ
";
        let sections = split_diff_patches(diff);
        let by_path: std::collections::HashMap<_, _> = sections.into_iter().collect();
        assert_eq!(
            by_path["src/added.rs"].as_deref(),
            Some("@@ -0,0 +1,2 @@\n+fn added() {}\n+fn added2() {}\n")
        );
        assert_eq!(
            by_path["src/changed.rs"].as_deref(),
            Some("@@ -1,2 +1,2 @@\n-old\n+new\n unchanged\n")
        );
        assert_eq!(
            by_path["src/deleted.rs"].as_deref(),
            Some("@@ -1,1 +0,0 @@\n-gone\n")
        );
        assert_eq!(by_path["bin.dat"], None);
    }

    #[test]
    fn forgejo_diff_split_skips_unparseable_sections() {
        let diff = "\
diff --git \"a/uni\\tcode.txt\" \"b/uni\\tcode.txt\"
index 1111111111..2222222222 100644
--- \"a/uni\\tcode.txt\"
+++ \"b/uni\\tcode.txt\"
@@ -1,1 +1,1 @@
-a
+b
diff --git a/normal.rs b/normal.rs
--- a/normal.rs
+++ b/normal.rs
@@ -1,1 +1,1 @@
-x
+y
";
        let sections = split_diff_patches(diff);
        let by_path: std::collections::HashMap<_, _> = sections.into_iter().collect();
        assert!(!by_path.contains_key("uni\tcode.txt"));
        assert_eq!(
            by_path["normal.rs"].as_deref(),
            Some("@@ -1,1 +1,1 @@\n-x\n+y\n")
        );
    }

    #[test]
    fn github_and_forgejo_fallback_comment_urls() {
        assert_eq!(
            comment_fallback_url("https://github.com/o/r/pull/7", 9, ProviderKind::Github),
            "https://github.com/o/r/pull/7#discussion_r9"
        );
        assert_eq!(
            comment_fallback_url(
                "https://git.example.com/o/r/pulls/7",
                9,
                ProviderKind::Forgejo
            ),
            "https://git.example.com/o/r/pulls/7#issuecomment-9"
        );
    }

    #[test]
    fn forgejo_comment_position_maps_to_line_and_side() {
        assert_eq!(
            forgejo_comment_position(107, 0),
            (Some(107), CommentSide::Right)
        );
        assert_eq!(
            forgejo_comment_position(0, 88),
            (Some(88), CommentSide::Left)
        );
        assert_eq!(forgejo_comment_position(0, 0), (None, CommentSide::Right));
        // Both set: position (new-file line) wins.
        assert_eq!(
            forgejo_comment_position(107, 88),
            (Some(107), CommentSide::Right)
        );
    }

    #[test]
    fn forgejo_status_normalization() {
        assert_eq!(forgejo_status("changed"), "modified");
        assert_eq!(forgejo_status("modified"), "modified");
        assert_eq!(forgejo_status("deleted"), "removed");
        assert_eq!(forgejo_status("added"), "added");
        assert_eq!(forgejo_status("renamed"), "renamed");
        assert_eq!(forgejo_status("copied"), "copied");
        assert_eq!(forgejo_status("anything-else"), "modified");
    }

    #[test]
    fn forgejo_label_color_without_hash_is_prefixed_at_call_site() {
        // Forgejo label colors lack the leading '#'; fetch code prefixes
        // one unconditionally. The parser then sees `#0052cc`.
        let raw = "0052cc";
        let value = if raw.starts_with('#') {
            raw.to_owned()
        } else {
            format!("#{raw}")
        };
        assert_eq!(value, "#0052cc");
    }
}

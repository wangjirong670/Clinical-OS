//! `@` reference parsing and Tab-completion candidate generation.
//!
//! Supported token bodies (the text after `@`), in plain or `@"..."` quoted form:
//! - local filesystem path (cwd-relative or absolute);
//! - `primary:<rel>` — primary `--source-dir` read-only source (`read_source` rel_path = `<rel>`);
//! - `source:<alias>/<rel>` — named read-only source mount (`read_source` rel_path as-is);
//! - `plugin:<name>/<rel>` — plugin read-only source mount (`read_source` rel_path as-is);
//! - `case:<path>` — current ledger branch (or `main`) file (`ledger_read` path = `<path>`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AtSourceScheme {
    Source,
    Plugin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AtSourceMount {
    pub scheme: AtSourceScheme,
    pub name: String,
    pub root: PathBuf,
}

/// Snapshot used by the Tab completer. Rebuilt by the REPL before every readline so
/// case/branch changes are reflected without restarting the editor.
#[derive(Debug, Clone, Default)]
pub(crate) struct AtCompletionEnv {
    pub cwd: PathBuf,
    pub primary_source: Option<PathBuf>,
    pub source_mounts: Vec<AtSourceMount>,
    pub case_files: Vec<String>,
}

/// The trailing `@...` token being completed at the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AtToken<'a> {
    /// Byte offset of the leading `@` in the edited line.
    pub start: usize,
    /// Text after `@`, quotes excluded.
    pub body: &'a str,
    /// Whether the token was opened with `@"`.
    pub quoted: bool,
}

/// Finds the `@` token that ends at the cursor (`prefix` is the line up to the cursor).
pub(crate) fn parse_at_token_before_cursor(prefix: &str) -> Option<AtToken<'_>> {
    let mut candidates = Vec::new();
    let mut previous_was_whitespace = true;
    for (index, ch) in prefix.char_indices() {
        if ch == '@' && previous_was_whitespace {
            candidates.push(index);
        }
        previous_was_whitespace = ch.is_whitespace();
    }
    for start in candidates.into_iter().rev() {
        let after = &prefix[start + 1..];
        if let Some(inner) = after.strip_prefix('"') {
            if let Some(close) = inner.find('"') {
                if close + 1 == inner.len() {
                    return Some(AtToken {
                        start,
                        body: &inner[..close],
                        quoted: true,
                    });
                }
            } else {
                return Some(AtToken {
                    start,
                    body: inner,
                    quoted: true,
                });
            }
            continue;
        }
        if after.chars().any(char::is_whitespace) {
            continue;
        }
        return Some(AtToken {
            start,
            body: after,
            quoted: false,
        });
    }
    None
}

const NAMESPACES: &[&str] = &["source:", "plugin:", "case:", "primary:"];

/// Pure candidate generation for the `@` token body. Returns full replacement strings
/// (including the leading `@` and any required quotes).
pub(crate) fn at_completion_candidates(
    env: &AtCompletionEnv,
    body: &str,
    quoted: bool,
) -> Vec<String> {
    let mut bodies: Vec<String> = Vec::new();
    if let Some(rest) = body.strip_prefix("source:") {
        bodies.extend(source_mount_candidates(
            env,
            AtSourceScheme::Source,
            "source",
            rest,
        ));
    } else if let Some(rest) = body.strip_prefix("plugin:") {
        bodies.extend(source_mount_candidates(
            env,
            AtSourceScheme::Plugin,
            "plugin",
            rest,
        ));
    } else if let Some(rest) = body.strip_prefix("case:") {
        bodies.extend(
            case_candidates(&env.case_files, rest)
                .into_iter()
                .map(|candidate| format!("case:{candidate}")),
        );
    } else if let Some(rest) = body.strip_prefix("primary:") {
        if let Some(root) = env.primary_source.as_deref() {
            bodies.extend(source_dir_candidates(root, rest, "primary:"));
        }
    } else {
        bodies.extend(local_entry_candidates(env, body));
        for namespace in NAMESPACES {
            if namespace.starts_with(body) {
                bodies.push((*namespace).to_string());
            }
        }
    }

    bodies.sort();
    bodies.dedup();
    bodies
        .into_iter()
        .map(|candidate| replacement(&candidate, quoted))
        .collect()
}

/// The replacement keeps the quoted form whenever the token being completed was quoted
/// or the completed candidate itself contains whitespace.
fn replacement(body: &str, quoted: bool) -> String {
    if quoted || body.chars().any(char::is_whitespace) {
        quoted_replacement(body)
    } else {
        format!("@{body}")
    }
}

fn quoted_replacement(body: &str) -> String {
    format!("@\"{body}\"")
}

fn split_dir_prefix(input: &str) -> (&str, &str) {
    match input.rfind(['/', '\\']) {
        Some(index) => (&input[..=index], &input[index + 1..]),
        None => ("", input),
    }
}

fn list_dir_entries(dir: &Path, file_filter: impl Fn(&str) -> bool) -> Vec<(String, bool)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let is_dir = path.is_dir();
        if is_dir {
            if name == ".git" {
                continue;
            }
        } else if !file_filter(&name) {
            continue;
        }
        out.push((name, is_dir));
    }
    out.sort();
    out
}

fn local_entry_candidates(env: &AtCompletionEnv, body: &str) -> Vec<String> {
    let (dir_part, name_prefix) = split_dir_prefix(body);
    let dir = if dir_part.is_empty() {
        env.cwd.clone()
    } else {
        env.cwd.join(dir_part)
    };
    list_dir_entries(&dir, |_| true)
        .into_iter()
        .filter(|(name, _)| name.starts_with(name_prefix))
        .map(|(name, is_dir)| format!("{dir_part}{name}{}", if is_dir { "/" } else { "" }))
        .collect()
}

fn is_source_text_file(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("txt"))
}

fn source_mount_candidates(
    env: &AtCompletionEnv,
    scheme: AtSourceScheme,
    scheme_label: &str,
    rest: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some((name, inner)) = rest.split_once('/') {
        if let Some(mount) = env
            .source_mounts
            .iter()
            .find(|mount| mount.scheme == scheme && mount.name == name)
        {
            out.extend(source_dir_candidates(
                &mount.root,
                inner,
                &format!("{scheme_label}:{name}/"),
            ));
        }
    } else {
        for mount in env
            .source_mounts
            .iter()
            .filter(|mount| mount.scheme == scheme)
        {
            if mount.name.starts_with(rest) {
                out.push(format!("{scheme_label}:{}/", mount.name));
            }
        }
    }
    out
}

fn source_dir_candidates(root: &Path, inner: &str, prefix: &str) -> Vec<String> {
    let (dir_part, name_prefix) = split_dir_prefix(inner);
    let dir = if dir_part.is_empty() {
        root.to_path_buf()
    } else {
        root.join(dir_part)
    };
    list_dir_entries(&dir, is_source_text_file)
        .into_iter()
        .filter(|(name, _)| name.starts_with(name_prefix))
        .map(|(name, is_dir)| format!("{prefix}{dir_part}{name}{}", if is_dir { "/" } else { "" }))
        .collect()
}

fn case_candidates(files: &[String], rel: &str) -> Vec<String> {
    let (base, name_prefix) = split_dir_prefix(rel);
    let mut entries: BTreeSet<String> = BTreeSet::new();
    for file in files {
        let file = file.trim_start_matches('/');
        let Some(rest) = file.strip_prefix(base) else {
            continue;
        };
        if let Some(slash) = rest.find('/') {
            let dir_name = &rest[..slash];
            if !dir_name.is_empty() && dir_name.starts_with(name_prefix) {
                entries.insert(format!("{base}{dir_name}/"));
            }
        } else if !rest.is_empty() && rest.starts_with(name_prefix) {
            entries.insert(format!("{base}{rest}"));
        }
    }
    entries.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("cos_cli_at_{tag}_{}_{unique}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn fake_env(root: &Path) -> AtCompletionEnv {
        let cwd = root.join("cwd");
        let primary = root.join("primary");
        let named = root.join("named-acup");
        let plugin = root.join("plugin-ortho");
        for dir in [
            cwd.join("notes"),
            cwd.join("empty dir"),
            primary.join("sub"),
            named.join("sub"),
            plugin.join("chapters"),
        ] {
            fs::create_dir_all(&dir).unwrap();
        }
        fs::write(cwd.join("notes").join("a-first.md"), "A").unwrap();
        fs::write(cwd.join("notes").join("b-second.png"), "B").unwrap();
        fs::write(cwd.join("my file.txt"), "C").unwrap();
        fs::write(cwd.join("top.md"), "D").unwrap();
        fs::write(cwd.join("ignored.bin"), "E").unwrap();
        fs::write(primary.join("guide.md"), "G").unwrap();
        fs::write(primary.join("ignore.pdf"), "P").unwrap();
        fs::write(primary.join("sub").join("ref.txt"), "R").unwrap();
        fs::write(named.join("book.md"), "N").unwrap();
        fs::write(named.join("sub").join("chapter.txt"), "S").unwrap();
        fs::write(plugin.join("chapters").join("intro.md"), "I").unwrap();
        AtCompletionEnv {
            cwd,
            primary_source: Some(primary),
            source_mounts: vec![
                AtSourceMount {
                    scheme: AtSourceScheme::Source,
                    name: "acup".to_string(),
                    root: named,
                },
                AtSourceMount {
                    scheme: AtSourceScheme::Plugin,
                    name: "ortho".to_string(),
                    root: plugin,
                },
            ],
            case_files: vec![
                "notes/a-first.md".to_string(),
                "notes/sub/deep.md".to_string(),
                "top.md".to_string(),
            ],
        }
    }

    #[test]
    fn token_parser_finds_only_at_token_at_cursor_and_handles_quotes() {
        let token = parse_at_token_before_cursor("请看 @no").unwrap();
        assert_eq!(token.start, 7);
        assert_eq!(token.body, "no");
        assert!(!token.quoted);

        let token = parse_at_token_before_cursor("请看 @\"my f").unwrap();
        assert_eq!(token.start, 7);
        assert_eq!(token.body, "my f");
        assert!(token.quoted);

        let token = parse_at_token_before_cursor("x @\"my file.txt\"").unwrap();
        assert_eq!(token.body, "my file.txt");
        assert!(token.quoted);

        let token = parse_at_token_before_cursor("@").unwrap();
        assert_eq!(token.start, 0);
        assert_eq!(token.body, "");

        assert!(parse_at_token_before_cursor("name@example.com").is_none());
        assert!(parse_at_token_before_cursor("请看 @no 后续").is_none());
        assert!(parse_at_token_before_cursor("请看 @\"done\" 后续").is_none());
        assert!(parse_at_token_before_cursor("没有引用").is_none());
    }

    #[test]
    fn local_completion_lists_matching_children_and_continues_directories() {
        let tmp = TempDir::new("local");
        let env = fake_env(&tmp.path);

        let all = at_completion_candidates(&env, "", false);
        assert!(all.contains(&"@notes/".to_string()));
        assert!(all.contains(&"@top.md".to_string()));
        assert!(all.contains(&"@\"my file.txt\"".to_string()));
        assert!(all.contains(&"@ignored.bin".to_string()));
        assert!(all.contains(&"@source:".to_string()));
        assert!(all.contains(&"@plugin:".to_string()));
        assert!(all.contains(&"@case:".to_string()));
        assert!(all.contains(&"@primary:".to_string()));

        let filtered = at_completion_candidates(&env, "no", false);
        assert_eq!(filtered, vec!["@notes/".to_string()]);

        let nested = at_completion_candidates(&env, "notes/", false);
        assert_eq!(
            nested,
            vec![
                "@notes/a-first.md".to_string(),
                "@notes/b-second.png".to_string()
            ]
        );
        assert!(at_completion_candidates(&env, "missing/", false).is_empty());

        // Absolute directory continuation and quoted paths with spaces.
        let abs_dir = env.cwd.join("notes");
        let abs_prefix = format!("{}/", abs_dir.display());
        let abs = at_completion_candidates(&env, &abs_prefix, false);
        assert!(
            abs.iter()
                .any(|candidate| candidate.ends_with("a-first.md"))
        );

        let quoted = at_completion_candidates(&env, "my f", true);
        assert_eq!(quoted, vec!["@\"my file.txt\"".to_string()]);
    }

    #[test]
    fn source_plugin_primary_and_case_completion_follow_read_paths() {
        let tmp = TempDir::new("namespaces");
        let env = fake_env(&tmp.path);

        assert!(
            at_completion_candidates(&env, "source:", false).contains(&"@source:acup/".to_string())
        );
        assert_eq!(
            at_completion_candidates(&env, "source:ac", false),
            vec!["@source:acup/".to_string()]
        );
        let named = at_completion_candidates(&env, "source:acup/", false);
        assert_eq!(
            named,
            vec![
                "@source:acup/book.md".to_string(),
                "@source:acup/sub/".to_string()
            ]
        );
        let nested = at_completion_candidates(&env, "source:acup/sub/", false);
        assert_eq!(nested, vec!["@source:acup/sub/chapter.txt".to_string()]);
        assert!(at_completion_candidates(&env, "source:missing/", false).is_empty());

        assert_eq!(
            at_completion_candidates(&env, "plugin:", false),
            vec!["@plugin:ortho/".to_string()]
        );
        assert_eq!(
            at_completion_candidates(&env, "plugin:ortho/", false),
            vec!["@plugin:ortho/chapters/".to_string()]
        );
        assert_eq!(
            at_completion_candidates(&env, "plugin:ortho/chapters/", false),
            vec!["@plugin:ortho/chapters/intro.md".to_string()]
        );

        let primary = at_completion_candidates(&env, "primary:", false);
        assert_eq!(
            primary,
            vec!["@primary:guide.md".to_string(), "@primary:sub/".to_string()],
            "source completion only offers read_source text (.md/.txt) files"
        );
        assert_eq!(
            at_completion_candidates(&env, "primary:sub/", false),
            vec!["@primary:sub/ref.txt".to_string()]
        );

        let case = at_completion_candidates(&env, "case:", false);
        assert_eq!(
            case,
            vec!["@case:notes/".to_string(), "@case:top.md".to_string()]
        );
        assert_eq!(
            at_completion_candidates(&env, "case:notes/", false),
            vec![
                "@case:notes/a-first.md".to_string(),
                "@case:notes/sub/".to_string()
            ]
        );
        assert_eq!(
            at_completion_candidates(&env, "case:notes/sub/", false),
            vec!["@case:notes/sub/deep.md".to_string()]
        );
        assert_eq!(
            at_completion_candidates(&env, "case:no", false),
            vec!["@case:notes/".to_string()]
        );

        // A quoted token shares the same namespace dispatch; replacements stay quoted.
        assert_eq!(
            at_completion_candidates(&env, "case:", true),
            vec![
                "@\"case:notes/\"".to_string(),
                "@\"case:top.md\"".to_string()
            ]
        );
        assert_eq!(
            at_completion_candidates(&env, "source:acup/sub/", true),
            vec!["@\"source:acup/sub/chapter.txt\"".to_string()]
        );
    }

    #[test]
    fn quoted_tokens_complete_all_four_namespaces_in_quoted_form() {
        let tmp = TempDir::new("quoted_namespaces");
        let env = fake_env(&tmp.path);

        // `@"source:...` parses to the same body as `source:...` with quoted = true.
        let token = parse_at_token_before_cursor("读 @\"source:acup/book.md\"").unwrap();
        assert_eq!(token.body, "source:acup/book.md");
        assert!(token.quoted);

        // Root completion keeps both local entries and the namespace prefixes.
        let root = at_completion_candidates(&env, "", true);
        assert!(root.contains(&"@\"source:\"".to_string()));
        assert!(root.contains(&"@\"plugin:\"".to_string()));
        assert!(root.contains(&"@\"case:\"".to_string()));
        assert!(root.contains(&"@\"primary:\"".to_string()));
        assert!(root.contains(&"@\"top.md\"".to_string()));
        assert!(root.contains(&"@\"my file.txt\"".to_string()));

        // source: mount + subdirectory + file.
        assert_eq!(
            at_completion_candidates(&env, "source:", true),
            vec!["@\"source:acup/\"".to_string()]
        );
        assert_eq!(
            at_completion_candidates(&env, "source:acup/", true),
            vec![
                "@\"source:acup/book.md\"".to_string(),
                "@\"source:acup/sub/\"".to_string()
            ]
        );
        assert_eq!(
            at_completion_candidates(&env, "source:acup/sub/", true),
            vec!["@\"source:acup/sub/chapter.txt\"".to_string()]
        );

        // plugin: mount + subdirectory + file.
        assert_eq!(
            at_completion_candidates(&env, "plugin:", true),
            vec!["@\"plugin:ortho/\"".to_string()]
        );
        assert_eq!(
            at_completion_candidates(&env, "plugin:ortho/", true),
            vec!["@\"plugin:ortho/chapters/\"".to_string()]
        );
        assert_eq!(
            at_completion_candidates(&env, "plugin:ortho/chapters/", true),
            vec!["@\"plugin:ortho/chapters/intro.md\"".to_string()]
        );

        // primary: file + subdirectory + nested file.
        assert_eq!(
            at_completion_candidates(&env, "primary:", true),
            vec![
                "@\"primary:guide.md\"".to_string(),
                "@\"primary:sub/\"".to_string()
            ]
        );
        assert_eq!(
            at_completion_candidates(&env, "primary:sub/", true),
            vec!["@\"primary:sub/ref.txt\"".to_string()]
        );

        // case: file + subdirectory + nested file.
        assert_eq!(
            at_completion_candidates(&env, "case:", true),
            vec![
                "@\"case:notes/\"".to_string(),
                "@\"case:top.md\"".to_string()
            ]
        );
        assert_eq!(
            at_completion_candidates(&env, "case:notes/", true),
            vec![
                "@\"case:notes/a-first.md\"".to_string(),
                "@\"case:notes/sub/\"".to_string()
            ]
        );
        assert_eq!(
            at_completion_candidates(&env, "case:notes/sub/", true),
            vec!["@\"case:notes/sub/deep.md\"".to_string()]
        );
    }

    #[test]
    fn quoted_tokens_complete_namespace_paths_containing_spaces() {
        let tmp = TempDir::new("quoted_spaces");
        let root = &tmp.path;
        let cwd = root.join("cwd");
        let primary = root.join("primary dir");
        let named = root.join("named-acup");
        let plugin = root.join("plugin-ortho");
        for dir in [
            cwd.clone(),
            primary.join("sub dir"),
            named.join("chapter one"),
            named.join("sub dir"),
            plugin.join("chapters extra"),
        ] {
            fs::create_dir_all(&dir).unwrap();
        }
        fs::write(primary.join("guide one.md"), "G").unwrap();
        fs::write(primary.join("sub dir").join("ref one.txt"), "R").unwrap();
        fs::write(named.join("chapter one").join("book one.md"), "N").unwrap();
        fs::write(named.join("sub dir").join("page two.txt"), "S").unwrap();
        fs::write(plugin.join("chapters extra").join("intro one.md"), "I").unwrap();

        let env = AtCompletionEnv {
            cwd,
            primary_source: Some(primary),
            source_mounts: vec![
                AtSourceMount {
                    scheme: AtSourceScheme::Source,
                    name: "acup".to_string(),
                    root: named,
                },
                AtSourceMount {
                    scheme: AtSourceScheme::Plugin,
                    name: "ortho".to_string(),
                    root: plugin,
                },
            ],
            case_files: vec![
                "notes/a first.md".to_string(),
                "notes/sub dir/deep one.md".to_string(),
            ],
        };

        // Source directory/file with spaces, completed in quoted form.
        assert_eq!(
            at_completion_candidates(&env, "source:acup/", true),
            vec![
                "@\"source:acup/chapter one/\"".to_string(),
                "@\"source:acup/sub dir/\"".to_string()
            ]
        );
        assert_eq!(
            at_completion_candidates(&env, "source:acup/chapter one/", true),
            vec!["@\"source:acup/chapter one/book one.md\"".to_string()]
        );
        // Candidate whitespace re-quotes even when the token itself was unquoted.
        assert_eq!(
            at_completion_candidates(&env, "source:acup/chapter ", false),
            vec!["@\"source:acup/chapter one/\"".to_string()]
        );

        // Primary subdirectory/file with spaces.
        assert_eq!(
            at_completion_candidates(&env, "primary:", true),
            vec![
                "@\"primary:guide one.md\"".to_string(),
                "@\"primary:sub dir/\"".to_string()
            ]
        );
        assert_eq!(
            at_completion_candidates(&env, "primary:sub dir/", true),
            vec!["@\"primary:sub dir/ref one.txt\"".to_string()]
        );

        // Case file and subdirectory with spaces.
        assert_eq!(
            at_completion_candidates(&env, "case:notes/", true),
            vec![
                "@\"case:notes/a first.md\"".to_string(),
                "@\"case:notes/sub dir/\"".to_string()
            ]
        );
        assert_eq!(
            at_completion_candidates(&env, "case:notes/sub dir/", true),
            vec!["@\"case:notes/sub dir/deep one.md\"".to_string()]
        );

        // Plugin namespace with spaces behaves the same way.
        assert_eq!(
            at_completion_candidates(&env, "plugin:ortho/", true),
            vec!["@\"plugin:ortho/chapters extra/\"".to_string()]
        );
        assert_eq!(
            at_completion_candidates(&env, "plugin:ortho/chapters extra/", true),
            vec!["@\"plugin:ortho/chapters extra/intro one.md\"".to_string()]
        );
    }
}

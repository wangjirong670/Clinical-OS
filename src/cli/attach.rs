//! Terminal-local attachment staging shared by `/attach`, Ctrl+V image paste and `@` references.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use luoyin_daemon::ChatAttachmentRefInput;
use luoyin_runtime::attachments::{AttachmentError, AttachmentStore, MAX_ATTACHMENT_BYTES};
use luoyin_runtime::{AttachmentKind, AttachmentRef};

/// Converts staged attachments into the existing `ChatTurnInput.attachments` input shape
/// (the engine resolves each entry through `AttachmentStore.describe_existing`).
pub(crate) fn pending_to_turn_inputs(pending: &[AttachmentRef]) -> Vec<ChatAttachmentRefInput> {
    pending
        .iter()
        .map(|att| ChatAttachmentRefInput {
            id: att.id.clone(),
            filename: Some(att.filename.clone()),
        })
        .collect()
}

/// Stages an attachment unless the same content-addressed id is already pending.
/// Returns `true` when the attachment was newly staged.
pub(crate) fn stage_attachment(pending: &mut Vec<AttachmentRef>, att: AttachmentRef) -> bool {
    if pending
        .iter()
        .any(|existing| existing.id == att.id || existing.sha256 == att.sha256)
    {
        return false;
    }
    pending.push(att);
    true
}

pub(crate) fn format_attachment_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < KIB * KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{:.1} MiB", bytes as f64 / (KIB * KIB) as f64)
    }
}

fn attachment_kind_label(kind: AttachmentKind) -> &'static str {
    match kind {
        AttachmentKind::Image => "图片",
        AttachmentKind::File => "文件",
    }
}

/// Renders the currently staged attachments for `/attach` and staging confirmations.
pub(crate) fn format_pending_attachments(pending: &[AttachmentRef]) -> String {
    if pending.is_empty() {
        return "（暂无暂存附件）".to_string();
    }
    let mut lines = vec![format!("已暂存附件（{}）：", pending.len())];
    for (idx, att) in pending.iter().enumerate() {
        let short_id: String = att.id.chars().take(12).collect();
        lines.push(format!(
            "  {}. [{}] {} · {} · {} · id={}…",
            idx + 1,
            attachment_kind_label(att.kind),
            att.filename,
            att.mime_type,
            format_attachment_bytes(att.bytes),
            short_id
        ));
    }
    lines.join("\n")
}

pub(crate) fn resolve_local_path(cwd: &Path, raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

/// Reads a local single file and persists it into `<data_dir>/attachments/` via the existing store
/// (sha256 dedup, extension/MIME derivation and the 50 MiB cap are all reused unchanged).
pub(crate) fn save_local_file(
    store: &AttachmentStore,
    path: &Path,
) -> Result<AttachmentRef, String> {
    let meta =
        fs::metadata(path).map_err(|err| format!("无法读取附件 `{}`: {err}", path.display()))?;
    if meta.is_dir() {
        return Err(format!("不支持目录，请指定文件：{}", path.display()));
    }
    if !meta.is_file() {
        return Err(format!("`{}` 不是常规文件", path.display()));
    }
    if meta.len() > MAX_ATTACHMENT_BYTES as u64 {
        return Err(AttachmentError::TooLarge {
            size: usize::try_from(meta.len()).unwrap_or(usize::MAX),
        }
        .to_string());
    }
    let bytes =
        fs::read(path).map_err(|err| format!("读取附件 `{}` 失败: {err}", path.display()))?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("attachment");
    store
        .save_bytes(filename, None, &bytes)
        .map_err(|err| err.to_string())
}

/// `/attach <本机文件路径>`: read + save through the store + stage.
/// `Err` carries a readable message for the REPL; the pending list is left untouched on failure.
pub(crate) fn attach_local_file(
    pending: &mut Vec<AttachmentRef>,
    data_dir: Option<&Path>,
    cwd: &Path,
    raw_path: &str,
) -> Result<(AttachmentRef, bool), String> {
    let Some(data_dir) = data_dir else {
        return Err(
            "未配置 data_dir，无法保存附件；请以 --data-dir 指定数据目录后重试".to_string(),
        );
    };
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("文件路径不能为空".to_string());
    }
    let path = resolve_local_path(cwd, trimmed);
    let store = AttachmentStore::new(data_dir);
    let att = save_local_file(&store, &path)?;
    let newly = stage_attachment(pending, att.clone());
    Ok((att, newly))
}

/// Stages a PNG produced from a clipboard image through the same attachment store.
pub(crate) fn stage_clipboard_png(
    pending: &mut Vec<AttachmentRef>,
    data_dir: Option<&Path>,
    png_bytes: &[u8],
) -> Result<(AttachmentRef, bool), String> {
    let Some(data_dir) = data_dir else {
        return Err(
            "未配置 data_dir，无法保存剪贴板图片；请以 --data-dir 指定数据目录后重试".to_string(),
        );
    };
    let store = AttachmentStore::new(data_dir);
    let att = store
        .save_bytes("clipboard.png", Some("image/png"), png_bytes)
        .map_err(|err| err.to_string())?;
    let newly = stage_attachment(pending, att.clone());
    Ok((att, newly))
}

/// A whitespace-delimited `@...` reference found in user-submitted input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AtReference {
    /// Token text without the leading `@` or surrounding quotes.
    pub body: String,
    pub quoted: bool,
}

/// Extracts `@...` references from free-form user input.
///
/// `@` only starts a reference at the beginning of the line or right after whitespace,
/// so `name@example.com` never matches. Paths containing spaces use `@"..."`.
pub(crate) fn parse_at_references(line: &str) -> Vec<AtReference> {
    let mut refs = Vec::new();
    let mut previous_was_whitespace = true;
    let mut index = 0usize;
    while index < line.len() {
        let Some(ch) = line[index..].chars().next() else {
            break;
        };
        if ch == '@' && previous_was_whitespace {
            let after_at = index + 1;
            if line[after_at..].starts_with('"') {
                let inner_start = after_at + 1;
                if let Some(close) = line[inner_start..].find('"') {
                    let body = &line[inner_start..inner_start + close];
                    if !body.is_empty() {
                        refs.push(AtReference {
                            body: body.to_string(),
                            quoted: true,
                        });
                    }
                    index = inner_start + close + 1;
                    previous_was_whitespace = false;
                    continue;
                }
                let body = &line[inner_start..];
                if !body.is_empty() {
                    refs.push(AtReference {
                        body: body.to_string(),
                        quoted: true,
                    });
                }
                break;
            }
            let tail = &line[after_at..];
            let len = tail.find(char::is_whitespace).unwrap_or(tail.len());
            let body = &tail[..len];
            if !body.is_empty() {
                refs.push(AtReference {
                    body: body.to_string(),
                    quoted: false,
                });
            }
            index = after_at + len;
            previous_was_whitespace = false;
            continue;
        }
        index += ch.len_utf8();
        previous_was_whitespace = ch.is_whitespace();
    }
    refs
}

/// Whether a reference targets a source / case namespace the model reads with its tools
/// (instead of a local file that gets staged as an attachment).
pub(crate) fn is_namespaced_at_reference(body: &str) -> bool {
    ["source:", "plugin:", "case:", "primary:"]
        .iter()
        .any(|prefix| body.starts_with(prefix))
}

/// Whether a local `@` token looks like a path/file reference rather than a plain word
/// mention such as `@张三`. Quoted tokens always count as path/file references.
fn at_reference_is_path_like(reference: &AtReference) -> bool {
    reference.quoted || reference.body.contains(['/', '\\', '.'])
}

fn at_reference_display(reference: &AtReference) -> String {
    if reference.quoted || reference.body.chars().any(char::is_whitespace) {
        format!("@\"{}\"", reference.body)
    } else {
        format!("@{}", reference.body)
    }
}

/// Classifies a failed `fs::metadata` for a local `@` reference into an optional gentle,
/// non-blocking notice. Pure, so the non-NotFound branch is unit-testable with synthetic
/// `io::Error`s.
///
/// - `NotFound` on a quoted/path-like reference: a "not found" notice;
/// - any other error kind: a notice that keeps the real error reason and never calls it
///   "not found";
/// - plain word mentions (`@张三`, unquoted without `/`, `\` or `.`): silent.
fn at_reference_metadata_error_notice(
    reference: &AtReference,
    error: &io::Error,
) -> Option<String> {
    if !at_reference_is_path_like(reference) {
        return None;
    }
    let token = at_reference_display(reference);
    match error.kind() {
        io::ErrorKind::NotFound => Some(format!(
            "无法找到本机文件 `{token}`，将仅按普通文本发送（未作为附件）。"
        )),
        _ => Some(format!(
            "无法访问本机文件 `{token}`（{error}），将仅按普通文本发送（未作为附件）。"
        )),
    }
}

/// Stages local `@path` file references found in a user line.
///
/// Namespaced references (`@source:`, `@plugin:`, `@case:`, `@primary:`) stay in the text
/// for the model to read with `read_source` / `ledger_read`. Returns user-facing notices.
pub(crate) fn stage_at_reference_files(
    line: &str,
    cwd: &Path,
    data_dir: Option<&Path>,
    pending: &mut Vec<AttachmentRef>,
) -> Vec<String> {
    let mut notices = Vec::new();
    for reference in parse_at_references(line) {
        if is_namespaced_at_reference(&reference.body) {
            continue;
        }
        let path = resolve_local_path(cwd, &reference.body);
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                notices.push(format!(
                    "`@{}` 是目录，不会作为附件发送；请继续用 @ 补全到具体文件，或改用 /attach <文件>。",
                    reference.body
                ));
            }
            Ok(meta) if meta.is_file() => {
                let Some(data_dir) = data_dir else {
                    notices.push(
                        "未配置 data_dir，无法暂存 @ 引用的本机文件；请以 --data-dir 指定数据目录后重试。"
                            .to_string(),
                    );
                    continue;
                };
                let store = AttachmentStore::new(data_dir);
                match save_local_file(&store, &path) {
                    Ok(att) => {
                        if stage_attachment(pending, att.clone()) {
                            notices.push(format!(
                                "已从 @ 引用暂存附件 {}（{} · {}）；下一轮对话将随消息发送（当前共 {} 个）。",
                                att.filename,
                                att.mime_type,
                                format_attachment_bytes(att.bytes),
                                pending.len()
                            ));
                        }
                    }
                    Err(err) => {
                        notices.push(format!("无法暂存 @ 引用 `{}`: {err}", reference.body))
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                if let Some(notice) = at_reference_metadata_error_notice(&reference, &err) {
                    notices.push(notice);
                }
            }
        }
    }
    notices
}

#[cfg(test)]
mod tests {
    use super::*;
    use luoyin_runtime::AttachmentKind;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "cos_cli_attach_{tag}_{}_{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_png_bytes() -> Vec<u8> {
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec()
    }

    #[test]
    fn attach_local_file_stages_relative_and_absolute_paths_with_spaces() {
        let tmp = TempDir::new("paths");
        let data_dir = tmp.path.join("data");
        let spaced = tmp.path.join("化验 单.png");
        fs::write(&spaced, sample_png_bytes()).unwrap();

        let mut pending: Vec<AttachmentRef> = Vec::new();
        // Absolute path with spaces (quotes are stripped by the command layer).
        let (abs_att, newly) = attach_local_file(
            &mut pending,
            Some(&data_dir),
            &tmp.path,
            &spaced.display().to_string(),
        )
        .unwrap();
        assert!(newly);
        assert_eq!(abs_att.kind, AttachmentKind::Image);
        assert_eq!(abs_att.mime_type, "image/png");
        assert_eq!(abs_att.filename, "化验 单.png");
        assert_eq!(abs_att.bytes, sample_png_bytes().len() as u64);
        assert!(
            AttachmentStore::new(&data_dir)
                .load_bytes(&abs_att.id)
                .is_ok()
        );
        assert_eq!(pending.len(), 1);

        // Relative path (resolved against cwd passed by the caller) and sha256 dedup.
        let (rel_att, newly_again) =
            attach_local_file(&mut pending, Some(&data_dir), &tmp.path, "化验 单.png").unwrap();
        assert!(!newly_again);
        assert_eq!(rel_att.sha256, abs_att.sha256);
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn attach_local_file_errors_are_readable_for_missing_directory_oversize_and_no_data_dir() {
        let tmp = TempDir::new("errors");
        let data_dir = tmp.path.join("data");
        let mut pending: Vec<AttachmentRef> = Vec::new();

        let missing = attach_local_file(&mut pending, Some(&data_dir), &tmp.path, "missing.png")
            .expect_err("missing file");
        assert!(missing.contains("无法读取附件"), "{missing}");

        let dir = tmp.path.join("not-a-file");
        fs::create_dir_all(&dir).unwrap();
        let dir_err = attach_local_file(&mut pending, Some(&data_dir), &tmp.path, "not-a-file")
            .expect_err("directory");
        assert!(dir_err.contains("不支持目录，请指定文件"), "{dir_err}");

        let no_data = attach_local_file(&mut pending, None, &tmp.path, "missing.png")
            .expect_err("no data_dir");
        assert!(no_data.contains("未配置 data_dir"), "{no_data}");

        let huge = tmp.path.join("huge.bin");
        let file = fs::File::create(&huge).unwrap();
        file.set_len(MAX_ATTACHMENT_BYTES as u64 + 1).unwrap();
        drop(file);
        let oversize = attach_local_file(&mut pending, Some(&data_dir), &tmp.path, "huge.bin")
            .expect_err("oversize");
        assert!(oversize.contains("超限"), "{oversize}");
        assert!(pending.is_empty());
        assert!(!data_dir.join("attachments").exists());
    }

    #[test]
    fn pending_listing_and_turn_input_conversion_keep_ids_and_filenames() {
        let tmp = TempDir::new("listing");
        let data_dir = tmp.path.join("data");
        let file = tmp.path.join("report.md");
        fs::write(&file, b"# report\n").unwrap();
        let mut pending = Vec::new();
        let (att, _) =
            attach_local_file(&mut pending, Some(&data_dir), &tmp.path, "report.md").unwrap();

        assert!(format_pending_attachments(&[]).contains("暂无暂存附件"));
        let rendered = format_pending_attachments(&pending);
        assert!(rendered.contains("已暂存附件（1）"));
        assert!(rendered.contains("report.md"));
        assert!(rendered.contains("text/plain"));
        assert!(rendered.contains(&att.id.chars().take(12).collect::<String>()));

        let inputs = pending_to_turn_inputs(&pending);
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].id, att.id);
        assert_eq!(inputs[0].filename.as_deref(), Some("report.md"));
    }

    #[test]
    fn clipboard_png_uses_the_same_store_and_reports_missing_data_dir() {
        let tmp = TempDir::new("clipboard");
        let data_dir = tmp.path.join("data");
        let png = crate::cli::clipboard::encode_rgba_to_png(1, 1, &[10, 20, 30, 255]).unwrap();
        let mut pending = Vec::new();

        let (att, newly) = stage_clipboard_png(&mut pending, Some(&data_dir), &png).unwrap();
        assert!(newly);
        assert_eq!(att.kind, AttachmentKind::Image);
        assert_eq!(att.mime_type, "image/png");
        assert_eq!(att.filename, "clipboard.png");
        assert!(AttachmentStore::new(&data_dir).load_bytes(&att.id).is_ok());
        assert_eq!(pending.len(), 1);

        let (_, newly_again) = stage_clipboard_png(&mut pending, Some(&data_dir), &png).unwrap();
        assert!(!newly_again);
        assert_eq!(pending.len(), 1);

        let err = stage_clipboard_png(&mut pending, None, &png).expect_err("no data_dir");
        assert!(err.contains("未配置 data_dir"), "{err}");
    }

    #[test]
    fn parse_at_references_handles_plain_quoted_and_namespaced_tokens() {
        let refs = parse_at_references(
            "请读 @a.txt 和 @\"my file.png\"，name@example.com 不算 @source:acup/book.md @case:notes/x.md",
        );
        assert_eq!(
            refs,
            vec![
                AtReference {
                    body: "a.txt".to_string(),
                    quoted: false,
                },
                AtReference {
                    body: "my file.png".to_string(),
                    quoted: true,
                },
                AtReference {
                    body: "source:acup/book.md".to_string(),
                    quoted: false,
                },
                AtReference {
                    body: "case:notes/x.md".to_string(),
                    quoted: false,
                },
            ]
        );
        assert!(parse_at_references("").is_empty());
        assert!(parse_at_references("mail me@example.com").is_empty());
        assert!(is_namespaced_at_reference("plugin:ortho/a.md"));
        assert!(is_namespaced_at_reference("primary:guide.md"));
        assert!(!is_namespaced_at_reference("./plugin:x"));
    }

    #[test]
    fn at_reference_staging_attaches_only_local_files_and_leaves_namespaces() {
        let tmp = TempDir::new("atrefs");
        let data_dir = tmp.path.join("data");
        let notes = tmp.path.join("notes");
        fs::create_dir_all(&notes).unwrap();
        fs::write(notes.join("a.md"), "LOCAL-AT-CONTENT").unwrap();
        fs::write(tmp.path.join("化验 单.txt"), "quoted content").unwrap();
        let mut pending: Vec<AttachmentRef> = Vec::new();
        let line = "请看 @notes/a.md 与 @missing.png 并参考 @source:acup/book.md @case:notes/x.md @primary:guide.md";

        let notices = stage_at_reference_files(line, &tmp.path, Some(&data_dir), &mut pending);
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains("notes/a.md") || notices[0].contains("a.md"));
        // A missing path-like reference now gets one gentle not-found notice instead of silence.
        assert!(notices[1].contains("无法找到本机文件"), "{notices:?}");
        assert!(notices[1].contains("@missing.png"), "{notices:?}");
        assert!(
            notices[1].contains("将仅按普通文本发送（未作为附件）"),
            "{notices:?}"
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].filename, "a.md");
        let (_, stored_bytes) = AttachmentStore::new(&data_dir)
            .load_bytes(&pending[0].id)
            .unwrap();
        assert!(notices.iter().all(|notice| !notice.contains("source:")));
        assert_eq!(String::from_utf8(stored_bytes).unwrap(), "LOCAL-AT-CONTENT");

        // Quoted path with spaces stages too.
        let notices = stage_at_reference_files(
            "读 @\"化验 单.txt\"",
            &tmp.path,
            Some(&data_dir),
            &mut pending,
        );
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[1].filename, "化验 单.txt");
        assert_eq!(notices.len(), 1);

        // Repeating the same reference does not duplicate or re-notify.
        let notices =
            stage_at_reference_files("@notes/a.md", &tmp.path, Some(&data_dir), &mut pending);
        assert!(notices.is_empty());
        assert_eq!(pending.len(), 2);

        // A directory is never staged as an attachment.
        let notices = stage_at_reference_files("@notes", &tmp.path, Some(&data_dir), &mut pending);
        assert!(notices.iter().any(|notice| notice.contains("是目录")));
        assert_eq!(pending.len(), 2);

        // Missing data_dir gives a readable notice and stages nothing.
        let mut no_data: Vec<AttachmentRef> = Vec::new();
        let notices = stage_at_reference_files("@notes/a.md", &tmp.path, None, &mut no_data);
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("未配置 data_dir"))
        );
        assert!(no_data.is_empty());

        // A user-invoked skill line still stages its local `@` references.
        let mut skill_pending: Vec<AttachmentRef> = Vec::new();
        let notices = stage_at_reference_files(
            "/alpha:unique 请结合 @notes/a.md 评估",
            &tmp.path,
            Some(&data_dir),
            &mut skill_pending,
        );
        assert_eq!(skill_pending.len(), 1);
        assert!(notices.iter().any(|notice| notice.contains("a.md")));
    }

    #[test]
    fn missing_local_at_references_get_one_gentle_notice_and_do_not_block_later_files() {
        let tmp = TempDir::new("at_missing");
        let data_dir = tmp.path.join("data");
        let notes = tmp.path.join("notes");
        fs::create_dir_all(&notes).unwrap();
        fs::write(notes.join("a.md"), "LOCAL-AT-CONTENT").unwrap();
        let mut pending: Vec<AttachmentRef> = Vec::new();

        // Unquoted path-like missing reference: gentle notice, nothing staged, later refs still work.
        let notices = stage_at_reference_files(
            "先看 @missing/file.png 再看 @notes/a.md",
            &tmp.path,
            Some(&data_dir),
            &mut pending,
        );
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains("无法找到本机文件"), "{notices:?}");
        assert!(notices[0].contains("`@missing/file.png`"), "{notices:?}");
        assert!(
            notices[0].contains("将仅按普通文本发送（未作为附件）"),
            "{notices:?}"
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].filename, "a.md");
        assert!(
            AttachmentStore::new(&data_dir)
                .load_bytes(&pending[0].id)
                .is_ok()
        );

        // Quoted missing path with spaces: same gentle not-found notice, nothing staged.
        let mut quoted_pending: Vec<AttachmentRef> = Vec::new();
        let notices = stage_at_reference_files(
            "读 @\"missing file.txt\" 即可",
            &tmp.path,
            Some(&data_dir),
            &mut quoted_pending,
        );
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("无法找到本机文件"), "{notices:?}");
        assert!(
            notices[0].contains("`@\"missing file.txt\"`"),
            "{notices:?}"
        );
        assert!(
            notices[0].contains("将仅按普通文本发送（未作为附件）"),
            "{notices:?}"
        );
        assert!(quoted_pending.is_empty());

        // Pure word mentions (unquoted, no `/`, `\` or `.`) stay silent.
        let mut word_pending: Vec<AttachmentRef> = Vec::new();
        let notices = stage_at_reference_files(
            "请 @张三 一起会诊，@李四 也参加",
            &tmp.path,
            Some(&data_dir),
            &mut word_pending,
        );
        assert!(notices.is_empty(), "{notices:?}");
        assert!(word_pending.is_empty());
    }

    #[test]
    fn at_reference_metadata_error_notice_keeps_real_reason_for_non_not_found() {
        let path_ref = AtReference {
            body: "secret/report.pdf".to_string(),
            quoted: false,
        };
        let permission = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "synthetic permission denied by policy",
        );
        let notice = at_reference_metadata_error_notice(&path_ref, &permission)
            .expect("path-like reference must produce a notice");
        assert!(notice.contains("无法访问本机文件"), "{notice}");
        assert!(notice.contains("`@secret/report.pdf`"), "{notice}");
        assert!(
            notice.contains("synthetic permission denied by policy"),
            "{notice}"
        );
        assert!(
            notice.contains("将仅按普通文本发送（未作为附件）"),
            "{notice}"
        );
        assert!(!notice.contains("未找到"), "{notice}");
        assert!(!notice.contains("无法找到"), "{notice}");

        let other = std::io::Error::other("synthetic device I/O failure");
        let notice = at_reference_metadata_error_notice(&path_ref, &other)
            .expect("path-like reference must produce a notice");
        assert!(notice.contains("无法访问本机文件"), "{notice}");
        assert!(notice.contains("synthetic device I/O failure"), "{notice}");
        assert!(!notice.contains("未找到"), "{notice}");
        assert!(!notice.contains("无法找到"), "{notice}");

        // Quoted one-word references are path/file-like even without a separator.
        let quoted_word = AtReference {
            body: "notes".to_string(),
            quoted: true,
        };
        let notice = at_reference_metadata_error_notice(&quoted_word, &permission)
            .expect("quoted reference must produce a notice");
        assert!(
            notice.contains("synthetic permission denied by policy"),
            "{notice}"
        );

        // Plain word mentions stay silent for every error kind.
        let word = AtReference {
            body: "张三".to_string(),
            quoted: false,
        };
        let not_found = std::io::Error::new(std::io::ErrorKind::NotFound, "synthetic missing");
        assert!(at_reference_metadata_error_notice(&word, &permission).is_none());
        assert!(at_reference_metadata_error_notice(&word, &other).is_none());
        assert!(at_reference_metadata_error_notice(&word, &not_found).is_none());

        // NotFound on a path-like reference is reported as a gentle "not found" notice.
        let notice = at_reference_metadata_error_notice(&path_ref, &not_found)
            .expect("path-like missing reference must produce a notice");
        assert!(notice.contains("无法找到本机文件"), "{notice}");
        assert!(!notice.contains("无法访问"), "{notice}");
        assert!(
            notice.contains("将仅按普通文本发送（未作为附件）"),
            "{notice}"
        );
    }
}

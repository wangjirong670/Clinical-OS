use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::protocol::{AttachmentKind, AttachmentRef};
use crate::source::decode::{decode_source_bytes, DecodedText};
use crate::source::{compute_sha256_hex, display_clean_path};

/// Maximum allowed raw attachment upload size (50 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;

/// Maximum text attachment size inlined completely into model prompts (16 KiB).
pub const TEXT_INLINE_MAX_BYTES: usize = 16 * 1024;

/// Maximum number of images inside a folder inlined automatically on the initial turn.
pub const FOLDER_INLINE_MAX_IMAGES: usize = 10;

/// Maximum total image bytes inside a folder inlined automatically on the initial turn (16 MiB).
pub const FOLDER_INLINE_MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum directory tree entries previewed directly in folder context prompts.
pub const FOLDER_CONTEXT_TREE_LIMIT: usize = 80;

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AttachmentError {
    #[error("附件不能为空（0 字节）")]
    EmptyFile,

    #[error("附件过大（{actual} 字节），上限为 {max} 字节")]
    TooLarge { max: usize, actual: usize },

    #[error("非法的附件 ID '{0}'")]
    InvalidId(String),

    #[error("非法的相对路径 '{0}'")]
    InvalidRelativePath(String),

    #[error("附件不存在：{0}")]
    NotFound(String),

    #[error("附件读写错误：{0}")]
    Io(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderSession {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderFileSaved {
    pub folder_id: String,
    pub rel_path: String,
    pub sha256: String,
    pub bytes: u64,
    pub is_image: bool,
}

/// Out-of-repo attachment store under `<data_dir>/attachments/`.
/// Single files live at `<attachments_dir>/<sha256>.<ext>`;
/// uploaded folders live at `<attachments_dir>/folders/dir-<uuid>/<rel_path>`.
/// Never mounted into `SourceRoot` or committed into any case `gix` repository.
#[derive(Debug, Clone)]
pub struct AttachmentStore {
    dir: PathBuf,
}

impl AttachmentStore {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            dir: data_dir.as_ref().join("attachments"),
        }
    }

    pub fn from_attachments_dir(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Validates `<64 lowercase hex>.<ext>` (prevents escaping `<attachments_dir>`).
    pub fn validate_file_id(id: &str) -> Result<(&str, &str), AttachmentError> {
        let Some((sha, ext)) = id.split_once('.') else {
            return Err(AttachmentError::InvalidId(id.to_string()));
        };
        if sha.len() != 64 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(AttachmentError::InvalidId(id.to_string()));
        }
        if ext.is_empty()
            || ext.len() > 12
            || !ext.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9'))
        {
            return Err(AttachmentError::InvalidId(id.to_string()));
        }
        Ok((sha, ext))
    }

    /// Validates a folder ID (`dir-<uuid>`).
    pub fn validate_folder_id(id: &str) -> Result<&str, AttachmentError> {
        let Some(rest) = id.strip_prefix("dir-") else {
            return Err(AttachmentError::InvalidId(id.to_string()));
        };
        if rest.len() != 36
            || !rest
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
            || uuid::Uuid::parse_str(rest).is_err()
        {
            return Err(AttachmentError::InvalidId(id.to_string()));
        }
        Ok(rest)
    }

    pub fn resolve_path(&self, id: &str) -> Result<PathBuf, AttachmentError> {
        Self::validate_file_id(id)?;
        Ok(self.dir.join(id))
    }

    /// Resolves either a single file (`<sha256>.<ext>`), a folder root (`dir-<uuid>`),
    /// or a relative path inside a folder.
    pub fn resolve_entry_path(
        &self,
        att_id: &str,
        rel_path: Option<&str>,
    ) -> Result<PathBuf, AttachmentError> {
        let rel_clean = rel_path.map(str::trim).filter(|s| !s.is_empty());
        if Self::validate_folder_id(att_id).is_ok() {
            let folder_root = self.folder_dir(att_id);
            if !folder_root.is_dir() {
                return Err(AttachmentError::NotFound(att_id.to_string()));
            }
            let Some(rel) = rel_clean else {
                return Ok(folder_root);
            };
            let normalized = sanitize_rel_path(rel, true)?;
            let candidate = folder_root.join(&normalized);
            if !candidate.exists() {
                return Err(AttachmentError::NotFound(format!("{att_id}/{normalized}")));
            }
            return Ok(candidate);
        }

        if rel_clean.is_some() {
            return Err(AttachmentError::InvalidRelativePath(
                "单文件附件不支持 rel_path".to_string(),
            ));
        }
        let path = self.resolve_path(att_id)?;
        if !path.is_file() {
            return Err(AttachmentError::NotFound(att_id.to_string()));
        }
        Ok(path)
    }

    fn folder_dir(&self, folder_id: &str) -> PathBuf {
        self.dir.join("folders").join(folder_id)
    }

    /// Saves a non-empty file up to `MAX_ATTACHMENT_BYTES`, deduplicated by SHA-256.
    /// Image kind is recognized by file extension (`png`/`jpg`/`jpeg`/`webp`/`gif`).
    pub fn save(
        &self,
        filename: &str,
        content_type: Option<&str>,
        bytes: &[u8],
    ) -> Result<AttachmentRef, AttachmentError> {
        if bytes.is_empty() {
            return Err(AttachmentError::EmptyFile);
        }
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(AttachmentError::TooLarge {
                max: MAX_ATTACHMENT_BYTES,
                actual: bytes.len(),
            });
        }

        let raw_ext = file_extension_lower(filename);
        let ext = if (1..=12).contains(&raw_ext.len())
            && raw_ext.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9'))
        {
            raw_ext
        } else {
            "bin".to_string()
        };
        let (kind, mime_type) = if let Some(img_ext) = canon_image_ext(&ext) {
            (AttachmentKind::Image, mime_for_ext(img_ext).to_string())
        } else {
            let ct = content_type
                .and_then(|raw| raw.split(';').next())
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "application/octet-stream")
                .map(str::to_ascii_lowercase)
                .unwrap_or_else(|| mime_for_ext(&ext).to_string());
            (AttachmentKind::File, ct)
        };

        let sha256 = compute_sha256_hex(bytes);
        let id = format!("{sha256}.{ext}");
        fs::create_dir_all(&self.dir).map_err(|e| {
            AttachmentError::Io(format!(
                "创建附件目录 '{}' 失败: {e}",
                display_clean_path(&self.dir)
            ))
        })?;
        let dest = self.dir.join(&id);
        if !dest.is_file() {
            fs::write(&dest, bytes).map_err(|e| {
                AttachmentError::Io(format!("落盘附件 '{}' 失败: {e}", display_clean_path(&dest)))
            })?;
        }

        Ok(AttachmentRef {
            id: id.clone(),
            filename: clean_basename(filename, &id),
            mime_type,
            sha256,
            bytes: bytes.len() as u64,
            kind,
            file_count: None,
        })
    }

    pub fn read_bytes(&self, id: &str) -> Result<Vec<u8>, AttachmentError> {
        let path = self.resolve_path(id)?;
        fs::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => AttachmentError::NotFound(id.to_string()),
            _ => AttachmentError::Io(format!("读取附件 '{id}' 失败: {e}")),
        })
    }

    pub fn describe_existing(
        &self,
        id: &str,
        filename_hint: Option<&str>,
    ) -> Result<AttachmentRef, AttachmentError> {
        if Self::validate_folder_id(id).is_ok() {
            return self.describe_folder(id, filename_hint);
        }

        let (sha256, ext) = Self::validate_file_id(id)?;
        let path = self.dir.join(id);
        let meta = fs::metadata(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => AttachmentError::NotFound(id.to_string()),
            _ => AttachmentError::Io(format!("读取附件元数据 '{id}' 失败: {e}")),
        })?;
        if !meta.is_file() {
            return Err(AttachmentError::NotFound(id.to_string()));
        }
        let bytes_len = meta.len();
        if bytes_len == 0 {
            return Err(AttachmentError::EmptyFile);
        }
        if bytes_len as usize > MAX_ATTACHMENT_BYTES {
            return Err(AttachmentError::TooLarge {
                max: MAX_ATTACHMENT_BYTES,
                actual: bytes_len as usize,
            });
        }

        let kind = if is_image_ext(ext) {
            AttachmentKind::Image
        } else {
            AttachmentKind::File
        };
        Ok(AttachmentRef {
            id: id.to_string(),
            filename: clean_basename(filename_hint.unwrap_or(id), id),
            mime_type: mime_for_ext(ext).to_string(),
            sha256: sha256.to_string(),
            bytes: bytes_len,
            kind,
            file_count: None,
        })
    }

    pub fn create_folder(&self, name: &str) -> Result<FolderSession, AttachmentError> {
        let id = format!("dir-{}", uuid::Uuid::new_v4());
        let folder_dir = self.folder_dir(&id);
        fs::create_dir_all(&folder_dir).map_err(|e| {
            AttachmentError::Io(format!(
                "创建文件夹附件目录 '{}' 失败: {e}",
                display_clean_path(&folder_dir)
            ))
        })?;
        Ok(FolderSession {
            id: id.clone(),
            name: clean_basename(name, &id),
        })
    }

    pub fn save_folder_file(
        &self,
        folder_id: &str,
        rel_path: &str,
        bytes: &[u8],
    ) -> Result<FolderFileSaved, AttachmentError> {
        Self::validate_folder_id(folder_id)?;
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(AttachmentError::TooLarge {
                max: MAX_ATTACHMENT_BYTES,
                actual: bytes.len(),
            });
        }
        let folder_dir = self.folder_dir(folder_id);
        if !folder_dir.is_dir() {
            return Err(AttachmentError::NotFound(folder_id.to_string()));
        }

        let clean_rel = sanitize_rel_path(rel_path, false)?;
        let dest = folder_dir.join(&clean_rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                AttachmentError::Io(format!("创建子目录 '{}' 失败: {e}", display_clean_path(parent)))
            })?;
        }
        fs::write(&dest, bytes).map_err(|e| {
            AttachmentError::Io(format!("落盘附件 '{}' 失败: {e}", display_clean_path(&dest)))
        })?;

        let ext = file_extension_lower(&clean_rel);
        Ok(FolderFileSaved {
            folder_id: folder_id.to_string(),
            rel_path: clean_rel,
            sha256: compute_sha256_hex(bytes),
            bytes: bytes.len() as u64,
            is_image: is_image_ext(&ext),
        })
    }

    pub fn describe_folder(
        &self,
        folder_id: &str,
        name_hint: Option<&str>,
    ) -> Result<AttachmentRef, AttachmentError> {
        Self::validate_folder_id(folder_id)?;
        let folder_dir = self.folder_dir(folder_id);
        if !folder_dir.is_dir() {
            return Err(AttachmentError::NotFound(folder_id.to_string()));
        }

        let entries = scan_folder_files(&folder_dir)?;
        let mut hasher = Sha256::new();
        let mut total_bytes: u64 = 0;
        for entry in &entries {
            total_bytes = total_bytes.saturating_add(entry.bytes);
            hasher.update(entry.rel_path.as_bytes());
            hasher.update([0u8]);
            hasher.update(entry.bytes.to_le_bytes());
            hasher.update(entry.sha256.as_bytes());
            hasher.update(b"\n");
        }
        let manifest_sha: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let display_name = name_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| clean_basename(s, folder_id))
            .unwrap_or_else(|| folder_id.to_string());

        Ok(AttachmentRef {
            id: folder_id.to_string(),
            filename: display_name,
            mime_type: "inode/directory".to_string(),
            sha256: manifest_sha,
            bytes: total_bytes,
            kind: AttachmentKind::Folder,
            file_count: Some(entries.len()),
        })
    }
}

#[derive(Debug, Clone)]
pub struct ScannedFolderFile {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
    pub is_image: bool,
    pub mime_type: String,
}

pub fn scan_folder_files(root: &Path) -> Result<Vec<ScannedFolderFile>, AttachmentError> {
    let mut visited = HashSet::new();
    let canon_root = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    visited.insert(canon_root.clone());
    let mut out = Vec::new();
    scan_dir_recursive(&canon_root, &canon_root, &mut visited, &mut out)?;
    out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(out)
}

fn scan_dir_recursive(
    root: &Path,
    dir: &Path,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<ScannedFolderFile>,
) -> Result<(), AttachmentError> {
    let entries = fs::read_dir(dir).map_err(|e| {
        AttachmentError::Io(format!("读取目录 '{}' 失败: {e}", display_clean_path(dir)))
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| {
            AttachmentError::Io(format!("遍历目录 '{}' 失败: {e}", display_clean_path(dir)))
        })?;
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            let canon = dunce::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if visited.insert(canon.clone()) {
                scan_dir_recursive(root, &canon, visited, out)?;
            }
        } else if meta.is_file() {
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if rel_str.is_empty() {
                continue;
            }
            let bytes = fs::read(&path).map_err(|e| {
                AttachmentError::Io(format!("读取文件 '{}' 失败: {e}", display_clean_path(&path)))
            })?;
            let ext = file_extension_lower(&rel_str);
            out.push(ScannedFolderFile {
                rel_path: rel_str,
                abs_path: path,
                bytes: bytes.len() as u64,
                sha256: compute_sha256_hex(&bytes),
                is_image: is_image_ext(&ext),
                mime_type: mime_for_ext(&ext).to_string(),
            });
        }
    }
    Ok(())
}

/// Maps a safe extension to a best-effort MIME type.
pub fn mime_for_ext(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "md" | "markdown" => "text/markdown",
        "txt" | "log" => "text/plain",
        "json" => "application/json",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "yaml" | "yml" => "application/yaml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

pub fn is_image_ext(ext: &str) -> bool {
    canon_image_ext(ext).is_some()
}

pub fn canon_image_ext(ext: &str) -> Option<&'static str> {
    match ext {
        "png" => Some("png"),
        "jpg" | "jpeg" => Some("jpg"),
        "webp" => Some("webp"),
        "gif" => Some("gif"),
        _ => None,
    }
}

/// Minimal header check before sending image bytes to an upstream vision API (avoids HTTP 400 on corrupt files).
pub fn is_valid_image_header(ext: &str, bytes: &[u8]) -> bool {
    match ext {
        "png" => bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        "jpg" | "jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "webp" => bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

pub fn file_extension_lower(filename: &str) -> String {
    Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

/// Basic relative path normalization preventing `..` escape out of target directory.
pub fn sanitize_rel_path(raw: &str, allow_trailing_slash: bool) -> Result<String, AttachmentError> {
    let mut trimmed = raw.trim();
    if allow_trailing_slash {
        trimmed = trimmed.trim_end_matches(['/', '\\']);
    }
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(AttachmentError::InvalidRelativePath(raw.to_string()));
    }
    let normalized = trimmed.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(AttachmentError::InvalidRelativePath(raw.to_string()));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(AttachmentError::InvalidRelativePath(raw.to_string()));
    }
    Ok(parts.join("/"))
}

fn clean_basename(raw: &str, fallback_id: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if base.is_empty() {
        fallback_id.to_string()
    } else {
        base.to_string()
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Decodes bytes as clean human-readable text (UTF-8 / UTF-16 / GBK), rejecting binary control blobs.
pub fn decode_clean_text_bytes(bytes: &[u8]) -> Result<DecodedText, String> {
    let decoded = decode_source_bytes(bytes).map_err(|e| e.to_string())?;
    if decoded
        .text
        .chars()
        .any(|c| (c as u32) < 0x20 && !matches!(c, '\n' | '\r' | '\t' | '\x0c' | '\x0b'))
    {
        return Err("包含非文本控制字符，判定为二进制文件".to_string());
    }
    Ok(decoded)
}

/// Pure-Rust RFC 4648 standard Base64 encoder (with `=` padding).
pub fn encode_base64(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(BASE64_ALPHABET[((triple >> 18) & 0x3F) as usize] as char);
        out.push(BASE64_ALPHABET[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            BASE64_ALPHABET[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            BASE64_ALPHABET[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Zero-copy image path resolver supporting 3 forms:
/// 1. Existing local absolute path (`Path::new(id).is_absolute()`)
/// 2. Folder image reference (`dir-<uuid>/<rel_path>`)
/// 3. Single uploaded file (`<sha256>.<ext>`)
pub fn resolve_image_disk_path(id: &str, attachments_dir: Option<&Path>) -> Result<PathBuf, String> {
    let p = Path::new(id);
    if p.is_absolute() {
        if !p.is_file() {
            return Err(format!("图片路径不存在: {id}"));
        }
        return Ok(p.to_path_buf());
    }
    let Some(dir) = attachments_dir else {
        return Err("未配置 attachments_dir".to_string());
    };
    let store = AttachmentStore::from_attachments_dir(dir);
    if let Some((folder_id, rel_path)) = id.split_once('/') {
        if AttachmentStore::validate_folder_id(folder_id).is_ok() {
            return store
                .resolve_entry_path(folder_id, Some(rel_path))
                .map_err(|e| e.to_string());
        }
    }
    store.resolve_path(id).map_err(|e| e.to_string())
}

/// Reads an image on demand via zero-copy path resolution and encodes it as Base64.
/// Validates image header before returning Base64 so corrupt files degrade cleanly instead of causing 400.
pub fn load_image_base64(att: &AttachmentRef, attachments_dir: Option<&Path>) -> Result<String, String> {
    if att.kind != AttachmentKind::Image {
        return Err("非图片附件".to_string());
    }
    let path = resolve_image_disk_path(&att.id, attachments_dir)?;
    let bytes = fs::read(&path).map_err(|e| format!("读取图片失败: {e}"))?;
    if bytes.is_empty() || bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(format!("图片大小越界: {} 字节", bytes.len()));
    }
    let ext = file_extension_lower(&att.id);
    if !is_valid_image_header(&ext, &bytes) {
        return Err("图片文件头损坏或与扩展名不符".to_string());
    }
    Ok(encode_base64(&bytes))
}

/// Resolved image payload ready to embed into a provider request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    pub mime_type: String,
    pub base64: String,
}

/// Extracts inlineable images from attachments (degrading corrupt/missing images to text placeholders).
pub fn collect_inline_images(
    attachments: &[AttachmentRef],
    attachments_dir: Option<&Path>,
) -> (Vec<InlineImage>, Vec<String>) {
    let mut images = Vec::new();
    let mut notes = Vec::new();

    for att in attachments {
        match att.kind {
            AttachmentKind::Image => match load_image_base64(att, attachments_dir) {
                Ok(b64) => images.push(InlineImage {
                    mime_type: att.mime_type.clone(),
                    base64: b64,
                }),
                Err(reason) => notes.push(missing_image_placeholder(att, &reason)),
            },
            AttachmentKind::File => {}
            AttachmentKind::Folder => {
                let Some(dir) = attachments_dir else {
                    continue;
                };
                let store = AttachmentStore::from_attachments_dir(dir);
                let Ok(folder_root) = store.resolve_entry_path(&att.id, None) else {
                    continue;
                };
                let Ok(scanned) = scan_folder_files(&folder_root) else {
                    continue;
                };
                let img_files: Vec<&ScannedFolderFile> =
                    scanned.iter().filter(|f| f.is_image).collect();
                if img_files.is_empty() {
                    continue;
                }
                let total_img_bytes: u64 = img_files.iter().map(|f| f.bytes).sum();
                if img_files.len() <= FOLDER_INLINE_MAX_IMAGES
                    && total_img_bytes <= FOLDER_INLINE_MAX_IMAGE_BYTES as u64
                {
                    let mut inlined_paths = Vec::new();
                    for f in &img_files {
                        if let Ok(raw) = fs::read(&f.abs_path) {
                            let ext = file_extension_lower(&f.rel_path);
                            if !is_valid_image_header(&ext, &raw) {
                                notes.push(format!(
                                    "[文件夹图片头损坏已跳过直喂（仅文本占位）: {}/{}]",
                                    att.id, f.rel_path
                                ));
                                continue;
                            }
                            images.push(InlineImage {
                                mime_type: f.mime_type.clone(),
                                base64: encode_base64(&raw),
                            });
                            inlined_paths.push(f.rel_path.as_str());
                        }
                    }
                    if !inlined_paths.is_empty() {
                        notes.push(format!(
                            "[文件夹「{}」(id={}) 内共 {} 张图片已首轮直喂（仅视觉观察，非绿灯依据）：{}]",
                            att.filename,
                            att.id,
                            inlined_paths.len(),
                            inlined_paths.join(", ")
                        ));
                    }
                } else {
                    notes.push(format!(
                        "[文件夹「{}」(id={}) 内含 {} 张图片（共 {} 字节），超出单轮直喂预算（上限 {} 张 / {} MiB），请按需调用 view_image(attachment_id=\"{}\", rel_path=\"...\") 查看]",
                        att.filename,
                        att.id,
                        img_files.len(),
                        total_img_bytes,
                        FOLDER_INLINE_MAX_IMAGES,
                        FOLDER_INLINE_MAX_IMAGE_BYTES / (1024 * 1024),
                        att.id
                    ));
                }
            }
        }
    }

    (images, notes)
}

/// Formats an attachment into concise model context (disk path, sha256, inline text or folder tree).
pub fn format_attachment_context_for_model(
    att: &AttachmentRef,
    attachments_dir: Option<&Path>,
) -> String {
    match att.kind {
        AttachmentKind::Image => format!(
            "[图片附件（仅视觉观察，非绿灯依据）: filename={}, id={}, sha256={}]",
            att.filename, att.id, att.sha256
        ),
        AttachmentKind::File => format_single_file_context(att, attachments_dir),
        AttachmentKind::Folder => format_folder_context(att, attachments_dir),
    }
}

fn format_single_file_context(att: &AttachmentRef, attachments_dir: Option<&Path>) -> String {
    let Some(dir) = attachments_dir else {
        return missing_file_placeholder(att, "未配置 attachments_dir");
    };
    let store = AttachmentStore::from_attachments_dir(dir);
    let Ok(path) = store.resolve_path(&att.id) else {
        return missing_file_placeholder(att, "非法附件 ID");
    };
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) => return missing_file_placeholder(att, &e.to_string()),
    };

    let display_path = display_clean_path(&dunce::canonicalize(&path).unwrap_or(path));
    match decode_clean_text_bytes(&bytes) {
        Ok(decoded) => {
            let text = decoded.text;
            let total_lines = if text.is_empty() { 0 } else { text.lines().count() };
            if bytes.len() <= TEXT_INLINE_MAX_BYTES {
                format!(
                    "[对话文件（非验真源）] attachment_id={} | 文件名={} | 路径={} | sha256={} | {} B ({} 行)\n---\n{}\n---",
                    att.id, att.filename, display_path, att.sha256, bytes.len(), total_lines, text
                )
            } else {
                let preview = truncate_utf8_bytes(&text, TEXT_INLINE_MAX_BYTES);
                format!(
                    "[对话文件（非验真源，已截断）] attachment_id={} | 文件名={} | 路径={} | sha256={} | {} B (共 {} 行，可用 read_attachment 续读)\n---\n{}\n---",
                    att.id, att.filename, display_path, att.sha256, bytes.len(), total_lines, preview
                )
            }
        }
        Err(_) => format!(
            "[对话二进制文件（非验真源）] attachment_id={} | 文件名={} | MIME={} | 路径={} | sha256={} | {} B",
            att.id, att.filename, att.mime_type, display_path, att.sha256, bytes.len()
        ),
    }
}

fn format_folder_context(att: &AttachmentRef, attachments_dir: Option<&Path>) -> String {
    let Some(dir) = attachments_dir else {
        return missing_file_placeholder(att, "未配置 attachments_dir");
    };
    let store = AttachmentStore::from_attachments_dir(dir);
    let canon_root = match store.resolve_entry_path(&att.id, None) {
        Ok(p) => dunce::canonicalize(&p).unwrap_or(p),
        Err(e) => return missing_file_placeholder(att, &e.to_string()),
    };
    let display_path = display_clean_path(&canon_root);
    let scanned = match scan_folder_files(&canon_root) {
        Ok(list) => list,
        Err(e) => return missing_file_placeholder(att, &e.to_string()),
    };
    let total_files = scanned.len();
    let total_bytes: u64 = scanned.iter().map(|f| f.bytes).sum();
    let image_count = scanned.iter().filter(|f| f.is_image).count();

    let mut tree_lines: Vec<String> = scanned
        .iter()
        .take(FOLDER_CONTEXT_TREE_LIMIT)
        .map(|f| format!("- {} ({}, {} B)", f.rel_path, if f.is_image { "image" } else { "file" }, f.bytes))
        .collect();
    if total_files > FOLDER_CONTEXT_TREE_LIMIT {
        tree_lines.push(format!(
            "... 其余 {} 个文件（共 {} 个）可用 read_attachment 查看",
            total_files - FOLDER_CONTEXT_TREE_LIMIT,
            total_files
        ));
    }

    format!(
        "[对话文件夹（非验真源）] attachment_id={} | 文件夹={} | 路径={} | sha256={} | 共 {} 文件（图片 {} 个），{} B\n{}",
        att.id,
        att.filename,
        display_path,
        att.sha256,
        total_files,
        image_count,
        total_bytes,
        if tree_lines.is_empty() {
            "(空文件夹)".to_string()
        } else {
            tree_lines.join("\n")
        }
    )
}

fn missing_file_placeholder(att: &AttachmentRef, reason: &str) -> String {
    format!(
        "[对话材料缺失（非验真源）: filename={}, id={}, sha256={}, bytes={}, reason={}]",
        att.filename, att.id, att.sha256, att.bytes, reason
    )
}

pub fn missing_image_placeholder(att: &AttachmentRef, reason: &str) -> String {
    format!(
        "[图片附件无法读取或格式异常（已降级为文本占位，非绿灯依据）: filename={}, id={}, sha256={}, reason={}]",
        att.filename, att.id, att.sha256, reason
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedUserAttachments {
    pub text: String,
    pub images: Vec<InlineImage>,
}

pub fn resolve_user_message_attachments(
    content: &str,
    attachments: &[AttachmentRef],
    attachments_dir: Option<&Path>,
) -> ResolvedUserAttachments {
    if attachments.is_empty() {
        return ResolvedUserAttachments {
            text: content.to_string(),
            images: Vec::new(),
        };
    }

    let mut text_blocks = Vec::new();
    if !content.is_empty() {
        text_blocks.push(content.to_string());
    }
    for att in attachments {
        if matches!(att.kind, AttachmentKind::File | AttachmentKind::Folder) {
            text_blocks.push(format_attachment_context_for_model(att, attachments_dir));
        }
    }
    let (images, image_notes) = collect_inline_images(attachments, attachments_dir);
    text_blocks.extend(image_notes);

    ResolvedUserAttachments {
        text: text_blocks.join("\n\n"),
        images,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn encode_base64_matches_rfc4648_vectors() {
        for (input, expected) in [
            (b"".as_slice(), ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode_base64(input), expected);
        }
    }

    #[test]
    fn validate_ids_reject_parent_escape() {
        let valid_sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(
            AttachmentStore::validate_file_id(&format!("{valid_sha}.png")).unwrap(),
            (valid_sha, "png")
        );
        assert!(AttachmentStore::validate_file_id("../evil.png").is_err());
        assert!(AttachmentStore::validate_folder_id(&format!("dir-{}", uuid::Uuid::new_v4())).is_ok());
        assert!(AttachmentStore::validate_folder_id("../dir-123").is_err());
    }

    #[test]
    fn save_deduplicates_recognizes_ext_and_degrades_corrupt_image_on_read() {
        let tmp = TempDir::new("att_save");
        let store = AttachmentStore::new(&tmp.path);

        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let r1 = store.save("lab_report.png", None, png_bytes).unwrap();
        assert_eq!(r1.kind, AttachmentKind::Image);
        assert_eq!(r1.mime_type, "image/png");
        let r2 = store.save("dup.png", None, png_bytes).unwrap();
        assert_eq!(r2.id, r1.id);

        // Corrupt PNG bytes upload is allowed by extension, but load_image_base64 / collect_inline_images
        // cleanly degrades it to text placeholder instead of sending invalid bytes upstream.
        let bad_img = store.save("broken.png", None, b"not-actually-a-png").unwrap();
        assert_eq!(bad_img.kind, AttachmentKind::Image);
        let (imgs, notes) = collect_inline_images(&[bad_img], Some(store.dir()));
        assert!(imgs.is_empty());
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("降级为文本占位"));
    }

    #[test]
    fn zero_copy_resolves_abs_path_and_folder_image_without_duplicate_copy() {
        let tmp = TempDir::new("att_zero_copy");
        let store = AttachmentStore::new(&tmp.path);
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

        // 1. Absolute path on disk
        let abs_img = tmp.path.join("local_scan.png");
        fs::write(&abs_img, png).unwrap();
        let abs_ref = AttachmentRef {
            id: abs_img.to_string_lossy().into_owned(),
            filename: "local_scan.png".to_string(),
            mime_type: "image/png".to_string(),
            sha256: compute_sha256_hex(png),
            bytes: png.len() as u64,
            kind: AttachmentKind::Image,
            file_count: None,
        };
        assert_eq!(load_image_base64(&abs_ref, None).unwrap(), encode_base64(png));

        // 2. Folder image reference `dir-<uuid>/<rel_path>` reads directly from folders/
        let sess = store.create_folder("ortho-bundle").unwrap();
        store.save_folder_file(&sess.id, "scans/ap.png", png).unwrap();
        let folder_img_ref = AttachmentRef {
            id: format!("{}/scans/ap.png", sess.id),
            filename: "ap.png".to_string(),
            mime_type: "image/png".to_string(),
            sha256: compute_sha256_hex(png),
            bytes: png.len() as u64,
            kind: AttachmentKind::Image,
            file_count: None,
        };
        assert_eq!(
            load_image_base64(&folder_img_ref, Some(store.dir())).unwrap(),
            encode_base64(png)
        );
    }

    #[test]
    fn folder_upload_enforces_inline_budget_and_formats_context() {
        let tmp = TempDir::new("att_folder");
        let store = AttachmentStore::new(&tmp.path);
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

        let big_sess = store.create_folder("many-imgs").unwrap();
        for i in 0..11 {
            store
                .save_folder_file(&big_sess.id, &format!("img_{i:02}.png"), png)
                .unwrap();
        }
        let big_att = store.describe_folder(&big_sess.id, Some("many-imgs")).unwrap();
        assert_eq!(big_att.file_count, Some(11));
        let (big_imgs, big_notes) = collect_inline_images(&[big_att.clone()], Some(store.dir()));
        assert!(big_imgs.is_empty());
        assert!(big_notes[0].contains("view_image"));

        let ctx = format_attachment_context_for_model(&big_att, Some(store.dir()));
        assert!(ctx.contains("非验真源"));
        assert!(!ctx.contains("plugin_author"));
    }
}

use encoding_rs::{Encoding, UTF_16BE, UTF_16LE};
use thiserror::Error;

/// Decoded source file text along with the detected encoding label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedText {
    pub text: String,
    pub encoding: &'static str,
}

/// Errors produced when decoding raw source file bytes.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DecodeError {
    #[error("检测到 UTF-32 {endian} BOM，当前只读源解码不支持 UTF-32，请转换为 UTF-8 或 UTF-16")]
    UnsupportedUtf32 { endian: &'static str },

    #[error("检测到 UTF-16 {endian} BOM，但 BOM 后字节数为奇数 ({byte_len})，文件可能已截断")]
    OddUtf16ByteCount {
        endian: &'static str,
        byte_len: usize,
    },

    #[error("UTF-16 {endian} 解码失败：包含非法代理对或损坏字节序列")]
    InvalidUtf16 { endian: &'static str },

    #[error("检测到 UTF-8 BOM，但后续字节不是合法 UTF-8")]
    InvalidUtf8AfterBom,

    #[error("源文件疑似二进制或包含未声明编码的 NUL 字节，无法按文本解码")]
    BinaryOrNulBytes,

    #[error("无法将源文件按推测编码 {guessed_encoding} 无损解码为文本")]
    Undecodable { guessed_encoding: String },
}

/// Decode raw on-disk bytes into UTF-8 `String` without touching the source file.
///
/// Order of precedence (Tier 2 #22):
/// 1. UTF-8 BOM (`EF BB BF`) -> strict UTF-8 after stripping BOM.
/// 2. UTF-32 LE/BE BOM (`FF FE 00 00` / `00 00 FE FF`) -> explicit error (checked BEFORE UTF-16!).
/// 3. UTF-16 LE/BE BOM (`FF FE` / `FE FF`) -> require even byte count after BOM, decode via `encoding_rs`.
/// 4. Fast-path strict UTF-8.
/// 5. Reject raw NUL bytes (binary guard).
/// 6. Non-UTF-8 fallback via `chardetng::EncodingDetector` + `encoding_rs` (supports GBK/GB18030).
pub fn decode_source_bytes(bytes: &[u8]) -> Result<DecodedText, DecodeError> {
    // 1. UTF-8 BOM
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        let s = std::str::from_utf8(rest).map_err(|_| DecodeError::InvalidUtf8AfterBom)?;
        return Ok(DecodedText {
            text: s.to_string(),
            encoding: "UTF-8-BOM",
        });
    }

    // 2. UTF-32 BOM (must precede UTF-16 BOM check because FF FE 00 00 starts with FF FE)
    if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return Err(DecodeError::UnsupportedUtf32 { endian: "LE" });
    }
    if bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Err(DecodeError::UnsupportedUtf32 { endian: "BE" });
    }

    // 3. UTF-16 LE / BE BOM
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, UTF_16LE, "LE", "UTF-16LE");
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, UTF_16BE, "BE", "UTF-16BE");
    }

    // 4. Fast-path UTF-8
    if let Ok(s) = std::str::from_utf8(bytes) {
        return Ok(DecodedText {
            text: s.to_string(),
            encoding: "UTF-8",
        });
    }

    // 5. Reject binary/un-BOMmed multi-byte NUL sequences
    if bytes.contains(&0) {
        return Err(DecodeError::BinaryOrNulBytes);
    }

    // 6. Non-UTF-8 fallback: chardetng + encoding_rs
    let mut detector = chardetng::EncodingDetector::new();
    detector.feed(bytes, true);
    let encoding = detector.guess(None, true);

    if let Some(decoded) = encoding.decode_without_bom_handling_and_without_replacement(bytes) {
        return Ok(DecodedText {
            text: decoded.into_owned(),
            encoding: encoding.name(),
        });
    }

    // Fallback to GB18030 if chardetng guessed a narrower encoding (e.g., windows-1252) on mixed CJK bytes
    if encoding != encoding_rs::GB18030 {
        if let Some(decoded) =
            encoding_rs::GB18030.decode_without_bom_handling_and_without_replacement(bytes)
        {
            return Ok(DecodedText {
                text: decoded.into_owned(),
                encoding: encoding_rs::GB18030.name(),
            });
        }
    }

    Err(DecodeError::Undecodable {
        guessed_encoding: encoding.name().to_string(),
    })
}

fn decode_utf16(
    rest: &[u8],
    encoding: &'static Encoding,
    endian: &'static str,
    label: &'static str,
) -> Result<DecodedText, DecodeError> {
    if rest.len() % 2 != 0 {
        return Err(DecodeError::OddUtf16ByteCount {
            endian,
            byte_len: rest.len(),
        });
    }

    let decoded = encoding
        .decode_without_bom_handling_and_without_replacement(rest)
        .ok_or(DecodeError::InvalidUtf16 { endian })?;

    Ok(DecodedText {
        text: decoded.into_owned(),
        encoding: label,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_utf8_and_strips_utf8_bom() {
        let plain = "中医骨伤科学（第4版）".as_bytes();
        let res = decode_source_bytes(plain).unwrap();
        assert_eq!(res.encoding, "UTF-8");
        assert_eq!(res.text, "中医骨伤科学（第4版）");

        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(plain);
        let res_bom = decode_source_bytes(&with_bom).unwrap();
        assert_eq!(res_bom.encoding, "UTF-8-BOM");
        assert_eq!(res_bom.text, "中医骨伤科学（第4版）");
        assert!(!res_bom.text.starts_with('\u{FEFF}'));
    }

    #[test]
    fn rejects_utf32_le_and_be_explicitly() {
        let mut utf32_le = vec![0xFF, 0xFE, 0x00, 0x00];
        utf32_le.extend_from_slice(&[0x41, 0x00, 0x00, 0x00]);
        assert!(matches!(
            decode_source_bytes(&utf32_le),
            Err(DecodeError::UnsupportedUtf32 { endian: "LE" })
        ));

        let mut utf32_be = vec![0x00, 0x00, 0xFE, 0xFF];
        utf32_be.extend_from_slice(&[0x00, 0x00, 0x00, 0x41]);
        assert!(matches!(
            decode_source_bytes(&utf32_be),
            Err(DecodeError::UnsupportedUtf32 { endian: "BE" })
        ));
    }

    #[test]
    fn decodes_utf16_and_rejects_odd_byte_count() {
        let text = "骨伤复位";
        let mut le = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            le.extend_from_slice(&unit.to_le_bytes());
        }
        let res = decode_source_bytes(&le).unwrap();
        assert_eq!(res.encoding, "UTF-16LE");
        assert_eq!(res.text, text);

        // Truncated by 1 byte -> must error, never silently drop trailing byte
        le.pop();
        assert!(matches!(
            decode_source_bytes(&le),
            Err(DecodeError::OddUtf16ByteCount { endian: "LE", .. })
        ));

        let mut be = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            be.extend_from_slice(&unit.to_be_bytes());
        }
        let res_be = decode_source_bytes(&be).unwrap();
        assert_eq!(res_be.encoding, "UTF-16BE");
        assert_eq!(res_be.text, text);
    }

    #[test]
    fn decodes_gbk_chinese_text() {
        let sample = "中医骨伤科学临床诊疗指南：闭合性骨折应先评估神经血管状态。";
        let (encoded, _, had_errors) = encoding_rs::GBK.encode(sample);
        assert!(!had_errors);

        let res = decode_source_bytes(&encoded).unwrap();
        assert_eq!(res.text, sample);
    }

    #[test]
    fn rejects_binary_with_nul_bytes() {
        let binary = [0x89, 0x50, 0x4E, 0x47, 0x00, 0x00, 0x01, 0xFF];
        assert!(matches!(
            decode_source_bytes(&binary),
            Err(DecodeError::BinaryOrNulBytes)
        ));
    }
}

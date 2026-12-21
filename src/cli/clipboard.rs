//! Clipboard image capture for REPL Ctrl+V, isolated behind thin boundaries.

use std::io::Cursor;
use std::sync::{Arc, Mutex};

use rustyline::{Cmd, ConditionalEventHandler, Event, EventContext, RepeatCount};

/// An event captured by the Ctrl+V handler and consumed by the REPL after readline returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClipboardEvent {
    Image {
        png_bytes: Vec<u8>,
        width: usize,
        height: usize,
    },
    Notice(String),
}

/// Outcome of probing the OS clipboard on Ctrl+V.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClipboardPaste {
    /// An image was read and encoded as PNG.
    Image {
        png_bytes: Vec<u8>,
        width: usize,
        height: usize,
    },
    /// No image, but plain text is available: fall through to the editor's normal paste path.
    NotImage,
    /// Empty clipboard or read failure: show a gentle hint instead of pasting.
    Notice(String),
}

/// Encodes clipboard RGBA pixels (arboard's `ImageData` layout) as PNG.
pub(crate) fn encode_rgba_to_png(
    width: usize,
    height: usize,
    rgba: &[u8],
) -> Result<Vec<u8>, String> {
    let (Ok(w), Ok(h)) = (u32::try_from(width), u32::try_from(height)) else {
        return Err(format!("剪贴板图片尺寸无效: {width}x{height}"));
    };
    if w == 0 || h == 0 {
        return Err(format!("剪贴板图片尺寸为空: {width}x{height}"));
    }
    let expected = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "剪贴板图片尺寸溢出".to_string())?;
    if rgba.len() != expected {
        return Err(format!(
            "剪贴板像素长度不符: 期望 {expected} 字节，实际 {} 字节",
            rgba.len()
        ));
    }
    let image = image::RgbaImage::from_raw(w, h, rgba.to_vec())
        .ok_or_else(|| "无法构造剪贴板图片缓冲".to_string())?;
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|err| format!("剪贴板图片 PNG 编码失败: {err}"))?;
    Ok(png)
}

/// Thin injectable boundary around the real OS clipboard for Ctrl+V images.
///
/// Tests never call this function; they exercise the pure PNG encoder and the bridge directly.
pub(crate) fn read_clipboard_paste() -> ClipboardPaste {
    let mut clipboard = match arboard::Clipboard::new() {
        Ok(clipboard) => clipboard,
        Err(err) => return ClipboardPaste::Notice(format!("无法访问系统剪贴板: {err}")),
    };
    match clipboard.get_image() {
        Ok(image) => match encode_rgba_to_png(image.width, image.height, image.bytes.as_ref()) {
            Ok(png_bytes) => ClipboardPaste::Image {
                png_bytes,
                width: image.width,
                height: image.height,
            },
            Err(err) => ClipboardPaste::Notice(err),
        },
        Err(arboard::Error::ContentNotAvailable) => match clipboard.get_text() {
            Ok(text) if !text.is_empty() => ClipboardPaste::NotImage,
            Ok(_) => ClipboardPaste::Notice("剪贴板里没有可粘贴的图片或文本。".to_string()),
            Err(arboard::Error::ContentNotAvailable) => {
                ClipboardPaste::Notice("剪贴板里没有可粘贴的图片或文本。".to_string())
            }
            Err(err) => ClipboardPaste::Notice(format!("无法读取系统剪贴板: {err}")),
        },
        Err(err) => ClipboardPaste::Notice(format!("无法读取剪贴板图片: {err}")),
    }
}

/// Shared hand-off from the Ctrl+V key handler to the REPL loop.
#[derive(Default)]
pub(crate) struct ClipboardBridge {
    events: Mutex<Vec<ClipboardEvent>>,
}

impl ClipboardBridge {
    /// Records a clipboard probe outcome. Returns `true` when the key press was consumed
    /// (image or gentle notice), or `false` when the editor's default text paste should run.
    pub(crate) fn record(&self, paste: ClipboardPaste) -> bool {
        let event = match paste {
            ClipboardPaste::NotImage => return false,
            ClipboardPaste::Image {
                png_bytes,
                width,
                height,
            } => ClipboardEvent::Image {
                png_bytes,
                width,
                height,
            },
            ClipboardPaste::Notice(message) => ClipboardEvent::Notice(message),
        };
        self.events
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(event);
        true
    }

    pub(crate) fn drain(&self) -> Vec<ClipboardEvent> {
        std::mem::take(&mut *self.events.lock().unwrap_or_else(|err| err.into_inner()))
    }

    #[cfg(test)]
    pub(crate) fn has_captured_image(&self) -> bool {
        self.events
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .any(|event| matches!(event, ClipboardEvent::Image { .. }))
    }
}

/// Records a clipboard probe outcome and maps it to a rustyline command.
///
/// Consumed outcomes return `Some(Cmd::Repaint)` so `SlashHelper::hint()` redraws immediately.
pub(crate) fn clipboard_paste_cmd(bridge: &ClipboardBridge, paste: ClipboardPaste) -> Option<Cmd> {
    if bridge.record(paste) {
        Some(Cmd::Repaint)
    } else {
        None
    }
}

/// Rustyline conditional handler bound to Ctrl+V.
pub(crate) struct ClipboardPasteHandler {
    bridge: Arc<ClipboardBridge>,
}

impl ClipboardPasteHandler {
    pub(crate) fn new(bridge: Arc<ClipboardBridge>) -> Self {
        Self { bridge }
    }
}

impl ConditionalEventHandler for ClipboardPasteHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        _ctx: &EventContext,
    ) -> Option<Cmd> {
        clipboard_paste_cmd(&self.bridge, read_clipboard_paste())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_rgba_to_png_roundtrips_pixels_and_rejects_bad_dimensions() {
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 128,
        ];
        let png = encode_rgba_to_png(2, 2, &rgba).unwrap();
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 2));
        assert_eq!(decoded.into_raw(), rgba);

        assert!(encode_rgba_to_png(0, 2, &[]).is_err());
        assert!(encode_rgba_to_png(2, 2, &rgba[..12]).is_err());
    }

    #[test]
    fn bridge_keeps_text_paste_default_and_queues_images_or_notices() {
        let bridge = ClipboardBridge::default();
        assert!(!bridge.record(ClipboardPaste::NotImage));
        assert!(!bridge.has_captured_image());
        assert!(bridge.drain().is_empty());

        assert!(bridge.record(ClipboardPaste::Notice("没有图片".to_string())));
        assert!(!bridge.has_captured_image());
        let drained = bridge.drain();
        assert_eq!(
            drained,
            vec![ClipboardEvent::Notice("没有图片".to_string())]
        );
        assert!(bridge.drain().is_empty());

        assert!(bridge.record(ClipboardPaste::Image {
            png_bytes: vec![1, 2, 3],
            width: 10,
            height: 20,
        }));
        assert!(bridge.has_captured_image());
        assert_eq!(
            bridge.drain(),
            vec![ClipboardEvent::Image {
                png_bytes: vec![1, 2, 3],
                width: 10,
                height: 20,
            }]
        );
        assert!(!bridge.has_captured_image());
    }

    #[test]
    fn clipboard_paste_cmd_repaints_when_consumed_and_falls_through_for_text() {
        let bridge = ClipboardBridge::default();

        assert_eq!(clipboard_paste_cmd(&bridge, ClipboardPaste::NotImage), None);
        assert!(bridge.drain().is_empty());

        assert_eq!(
            clipboard_paste_cmd(&bridge, ClipboardPaste::Notice("没有图片".to_string())),
            Some(Cmd::Repaint)
        );
        assert!(!bridge.has_captured_image());
        assert_eq!(
            bridge.drain(),
            vec![ClipboardEvent::Notice("没有图片".to_string())]
        );

        assert_eq!(
            clipboard_paste_cmd(
                &bridge,
                ClipboardPaste::Image {
                    png_bytes: vec![1, 2, 3],
                    width: 10,
                    height: 20,
                }
            ),
            Some(Cmd::Repaint)
        );
        assert!(bridge.has_captured_image());
    }
}

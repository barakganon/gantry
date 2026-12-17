//! The clipboard's image when it also holds text. GPUI reads a clipboard with text as text only, so an image copied
//! in a browser ("Copy Image", which adds the image's address as text) looks like a URL to it.

/// The clipboard's image as PNG bytes, `Some(None)` when it holds an image in another form (TIFF), `None` when it
/// holds no image.
#[cfg(target_os = "macos")]
pub(crate) fn image() -> Option<Option<Vec<u8>>> {
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::NSString;
    let pasteboard = NSPasteboard::generalPasteboard();
    let types = pasteboard.types()?;
    // NSPasteboardTypePNG and NSPasteboardTypeTIFF, by their type identifiers.
    let (png, tiff) = (NSString::from_str("public.png"), NSString::from_str("public.tiff"));
    if types.containsObject(&png) {
        return Some(pasteboard.dataForType(&png).map(|data| data.to_vec()));
    }
    types.containsObject(&tiff).then_some(None)
}

/// Not read on other systems.
#[cfg(not(target_os = "macos"))]
pub(crate) fn image() -> Option<Option<Vec<u8>>> {
    None
}

/// Whether text copied with an image is only its label: a URL or file name, one line with no spaces. Anything longer
/// is text to paste (a copied part of a page with pictures in it).
pub(crate) fn text_is_label(text: &str) -> bool {
    let text = text.trim();
    text.is_empty() || !text.contains(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_or_file_name_is_a_label_and_prose_is_not() {
        assert!(text_is_label("https://example.com/cat.png"));
        assert!(text_is_label(" cat.png\n"));
        assert!(text_is_label(""));
        assert!(!text_is_label("A cat on a mat"));
        assert!(!text_is_label("line one\nline two"));
    }
}

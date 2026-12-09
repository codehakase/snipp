//! Clipboard image writes.
//!
//! On macOS, this module writes the PNG bytes to the pasteboard as they are.
//! The old path decoded the PNG and went through arboard. arboard builds
//! CGImage and NSImage objects without an autoreleasepool. Tokio worker
//! threads never drain their implicit pool, so each write leaked the pixels.
//! Here, an explicit autoreleasepool frees every temporary object per write.

use tauri::AppHandle;

#[cfg(target_os = "macos")]
pub fn write_png(_app_handle: &AppHandle, png: &[u8]) -> Result<(), String> {
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypePNG};
    use objc2_foundation::NSData;
    use std::sync::Mutex;

    // One write at a time, so clearContents and setData cannot interleave.
    static WRITE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|error| error.into_inner());

    autoreleasepool(|_| {
        let data = NSData::with_bytes(png);
        // SAFETY: These are plain AppKit calls with valid arguments. The write lock
        // serializes them. NSPasteboardTypePNG is a constant that AppKit defines.
        let written = unsafe {
            let pasteboard = NSPasteboard::generalPasteboard();
            pasteboard.clearContents();
            pasteboard.setData_forType(Some(&data), NSPasteboardTypePNG)
        };
        if written {
            Ok(())
        } else {
            Err("Failed to write image to clipboard".to_string())
        }
    })
}

#[cfg(not(target_os = "macos"))]
pub fn write_png(app_handle: &AppHandle, png: &[u8]) -> Result<(), String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;

    let decoded = image::load_from_memory(png)
        .map_err(|error| format!("Failed to decode image data: {error}"))?;
    let rgba = decoded.into_rgba8();
    let (width, height) = rgba.dimensions();
    let image = tauri::image::Image::new_owned(rgba.into_raw(), width, height);
    app_handle
        .clipboard()
        .write_image(&image)
        .map_err(|error| format!("Failed to write image to clipboard: {error}"))
}

use tauri::{App, AppHandle, Emitter, Listener, Manager, State, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_shell::ShellExt;
use tauri_plugin_dialog::DialogExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::collections::HashMap;
use base64::prelude::*;
use chrono::{Local, TimeZone};


type ScreenshotCache = Mutex<HashMap<String, Arc<CachedCapture>>>;
static SCREENSHOT_CACHE: std::sync::OnceLock<ScreenshotCache> = std::sync::OnceLock::new();
static LAST_CAPTURE_TIMESTAMP: Mutex<u64> = Mutex::new(0);
static CAPTURE_PUBLICATION: tokio::sync::Mutex<CapturePublication> =
    tokio::sync::Mutex::const_new(CapturePublication { last_auto_copy: 0 });
const MAX_CACHE_ENTRIES: usize = 50;

struct CapturePublication {
    last_auto_copy: u64,
}

impl CapturePublication {
    fn auto_copy_if_newer(
        &mut self,
        timestamp: u64,
        write: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        if timestamp > self.last_auto_copy {
            write()?;
            self.last_auto_copy = timestamp;
        }
        Ok(())
    }
}

struct StyledCapture {
    png: Vec<u8>,
    gradient_id: String,
}

struct CachedCapture {
    original_png: Vec<u8>,
    styled: Option<StyledCapture>,
}

impl CachedCapture {
    fn output_png(&self) -> &[u8] {
        self.styled
            .as_ref()
            .map_or(self.original_png.as_slice(), |styled| styled.png.as_slice())
    }

    fn editor_gradient<'a>(&'a self, default: &'a str) -> &'a str {
        self.styled
            .as_ref()
            .map_or(default, |styled| styled.gradient_id.as_str())
    }
}

fn pending_capture(key: &str) -> Result<Arc<CachedCapture>, String> {
    SCREENSHOT_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|error| format!("Failed to read screenshot cache: {error}"))?
        .get(key)
        .cloned()
        .ok_or_else(|| "Screenshot data not found in memory cache".into())
}

/// Keeps the newest captures by timestamp, even when processing finishes out of order.
/// Returns the evicted timestamp so the popup can drop it too.
fn insert_with_fifo_eviction(
    cache: &mut HashMap<String, Arc<CachedCapture>>,
    key: String,
    data: Arc<CachedCapture>,
) -> Option<u64> {
    cache.insert(key, data);
    if cache.len() <= MAX_CACHE_ENTRIES {
        return None;
    }
    let oldest_key = cache
        .keys()
        .min_by_key(|k| k.parse::<u64>().unwrap_or(u64::MAX))?
        .clone();
    cache.remove(&oldest_key);
    oldest_key.parse().ok()
}

/// True while the capture shelf holds captures the user has not handled.
pub(crate) fn has_pending_captures() -> bool {
    SCREENSHOT_CACHE
        .get()
        .and_then(|cache| cache.lock().ok().map(|guard| !guard.is_empty()))
        .unwrap_or(false)
}

mod config;
mod history;
mod screenshot_background;
mod stats;
mod thumbnail;
mod tray;

use config::{AppConfig, ConfigManager};
use history::HistoryManager;
use stats::ScreenshotCounter;
use thumbnail::ThumbnailGenerator;

type ConfigState = Mutex<ConfigManager>;
type HistoryState = Mutex<HistoryManager>;
type ThumbnailState = Mutex<ThumbnailGenerator>;
type ScreenshotCounterState = Arc<ScreenshotCounter>;

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
pub struct ScreenshotData {
    pub base64_image: String,
    pub filename: String,
    pub timestamp: u64,
    pub file_path: Option<String>, // Only set when saved to disk
}

/// `timestamp` is milliseconds; the displayed name is second-resolution.
fn build_screenshot_filename(timestamp: u64, suffix: Option<&str>) -> String {
    let formatted = Local
        .timestamp_opt((timestamp / 1000) as i64, 0)
        .single()
        .map(|dt| dt.format("%y-%m-%d at %H.%M.%S").to_string())
        .unwrap_or_else(|| timestamp.to_string());
    match suffix {
        Some(s) => format!("Snipp {}{}.png", formatted, s),
        None => format!("Snipp {}.png", formatted),
    }
}

fn next_capture_timestamp() -> Result<u64, String> {
    let mut previous = LAST_CAPTURE_TIMESTAMP
        .lock()
        .map_err(|error| format!("Failed to allocate capture timestamp: {error}"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default();
    *previous = now.max(previous.saturating_add(1));
    Ok(*previous)
}

fn private_temp_dir(prefix: &str) -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

/// Appends ` (n)` when the path is taken, so same-named captures don't overwrite.
fn resolve_unique_path(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }

    let parent = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Snipp")
        .to_string();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{}", e))
        .unwrap_or_default();

    let mut counter = 1;
    loop {
        let candidate = parent.join(format!("{} ({}){}", stem, counter, ext));
        if !candidate.exists() {
            return candidate;
        }
        counter += 1;
    }
}

#[tauri::command]
async fn capture_screenshot(app_handle: AppHandle) -> Result<ScreenshotData, String> {
    capture(app_handle, true).await
}

#[tauri::command]
async fn capture_full_screen(app_handle: AppHandle) -> Result<ScreenshotData, String> {
    capture(app_handle, false).await
}

/// Captures the screen (interactive area selection when `interactive`, else full
/// screen), caches the PNG, optionally copies it, and shows the preview popup.
async fn capture(
    app_handle: AppHandle,
    interactive: bool,
) -> Result<ScreenshotData, String> {
    let (auto_copy, gradient_id) = {
        let config_state = app_handle.state::<ConfigState>();
        let config = config_state
            .lock()
            .map_err(|error| format!("Failed to read capture settings: {error}"))?;
        let config = config.get_config();
        let gradient_id = config
            .auto_apply_capture_background
            .then(|| config.default_gradient_id.clone());
        (config.auto_copy_after_capture, gradient_id)
    };
    log::debug!("Starting screen capture (interactive={}, auto_copy={})...", interactive, auto_copy);

    let directory = private_temp_dir("snipp-capture-")
        .map_err(|error| format!("Failed to create capture temp directory: {error}"))?;
    let temp_path = directory.path().join("capture.png");

    let mut command = app_handle.shell().command("screencapture");
    if interactive {
        command = command.arg("-i");
    }

    let output = command
        .args(["-t", "png"])
        .arg(&temp_path)
        .output()
        .await
        .map_err(|e| format!("Failed to execute screencapture: {}", e))?;

    if !output.status.success() {
        return Err("Screenshot capture was cancelled or failed".to_string());
    }

    let timestamp = next_capture_timestamp()?;
    let filename = build_screenshot_filename(timestamp, None);
    let prepared = tokio::task::spawn_blocking(move || {
        let original_png = std::fs::read(temp_path)
            .map_err(|error| format!("Failed to read captured screenshot: {error}"));
        drop(directory);
        prepare_capture(original_png?, gradient_id, auto_copy)
    })
    .await
    .map_err(|error| format!("Screenshot processing task failed: {error}"))??;
    let screenshot_data = ScreenshotData {
        base64_image: prepared.base64_image,
        filename,
        timestamp,
        file_path: None,
    };

    publish_capture(
        &app_handle,
        &screenshot_data,
        prepared.capture,
        prepared.clipboard_image,
    )
    .await?;
    record_successful_capture(&app_handle).await;

    Ok(screenshot_data)
}

struct PreparedCapture {
    capture: CachedCapture,
    base64_image: String,
    clipboard_image: Option<tauri::image::Image<'static>>,
}

fn prepare_capture(
    original_png: Vec<u8>,
    gradient_id: Option<String>,
    auto_copy: bool,
) -> Result<PreparedCapture, String> {
    if original_png.is_empty() {
        return Err("No image data captured".into());
    }
    log::debug!("Captured {} bytes of image data", original_png.len());

    let styled = gradient_id.and_then(|gradient_id| {
        match screenshot_background::apply_gradient(&original_png, &gradient_id) {
            Ok(png) => Some(StyledCapture { png, gradient_id }),
            Err(error) => {
                log::warn!("Using original screenshot after background rendering failed: {error}");
                None
            }
        }
    });
    let capture = CachedCapture { original_png, styled };
    let base64_image = BASE64_STANDARD.encode(capture.output_png());
    let clipboard_image = if auto_copy {
        match decode_clipboard_image(capture.output_png()) {
            Ok(image) => Some(image),
            Err(error) => {
                log::error!("Auto-copy failed: {error}");
                None
            }
        }
    } else {
        None
    };
    Ok(PreparedCapture {
        capture,
        base64_image,
        clipboard_image,
    })
}

async fn publish_capture(
    app_handle: &AppHandle,
    screenshot: &ScreenshotData,
    capture: CachedCapture,
    clipboard_image: Option<tauri::image::Image<'static>>,
) -> Result<(), String> {
    // Keep cache changes, their shelf events, and auto-copy in the same order.
    // Image processing is complete before a capture takes this lock.
    let mut publication = CAPTURE_PUBLICATION.lock().await;
    let timestamp = screenshot.timestamp;
    let cache = SCREENSHOT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let evicted = {
        let mut cache_guard = cache
            .lock()
            .map_err(|error| format!("Failed to cache screenshot: {error}"))?;
        insert_with_fifo_eviction(&mut cache_guard, timestamp.to_string(), Arc::new(capture))
    };

    if evicted == Some(timestamp) {
        log::debug!("Skipping shelf preview for expired capture: {timestamp}");
        return Ok(());
    }

    // Keep the popup's shelf in step with the cache, so it never lists a
    // capture whose bytes are gone.
    if let Some(evicted_timestamp) = evicted {
        log::debug!(
            "Cache at capacity, evicted oldest entry: {}",
            evicted_timestamp
        );
        if let Some(popup_window) = app_handle.get_webview_window("popup") {
            if let Err(e) = popup_window.emit("screenshot-evicted", evicted_timestamp) {
                log::error!("Failed to emit screenshot eviction: {}", e);
            }
        }
    }

    if let Some(image) = clipboard_image {
        if let Err(error) = publication.auto_copy_if_newer(timestamp, || {
            write_clipboard_image(app_handle, &image)?;
            log::debug!("Auto-copied screenshot to clipboard after capture");
            Ok(())
        }) {
            log::error!("Auto-copy failed: {error}");
        }
    }

    show_popup_window(app_handle, screenshot).await
}

async fn record_successful_capture(app_handle: &AppHandle) {
    let counter = Arc::clone(app_handle.state::<ScreenshotCounterState>().inner());
    let increment_result = tokio::task::spawn_blocking(move || counter.increment()).await;

    match increment_result {
        Ok(Ok(_)) => {
            if let Err(error) = tray::update_tray_menu(app_handle) {
                log::error!("Failed to update screenshot count in tray: {}", error);
            }
        }
        Ok(Err(error)) => log::error!("Failed to increment screenshot counter: {}", error),
        Err(error) => log::error!("Screenshot counter task failed: {}", error),
    }
}

/// Waits (up to 3s) for a freshly built window's "ready" handshake.
async fn wait_for_window_ready(window: &tauri::WebviewWindow, ready_event: &str) {
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let ready_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(ready_tx)));
    let ready_tx_clone = ready_tx.clone();

    let unlisten_id = window.listen(ready_event.to_string(), move |_event| {
        if let Ok(mut guard) = ready_tx_clone.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(());
            }
        }
    });

    let _ = tokio::time::timeout(tokio::time::Duration::from_secs(3), ready_rx).await;
    window.unlisten(unlisten_id);
}

async fn show_popup_window(app_handle: &AppHandle, screenshot_data: &ScreenshotData) -> Result<(), String> {
    log::debug!("Showing popup window for screenshot: {}", screenshot_data.filename);

    let popup_width = 340.0;
    let popup_height = 360.0;
    let padding = 20.0;

    let (x_position, y_position) = if let Some(monitor) = app_handle.primary_monitor().ok().flatten() {
        let screen_size = monitor.size();
        let scale_factor = monitor.scale_factor();
        let screen_height = screen_size.height as f64 / scale_factor;
        (padding, screen_height - popup_height - padding - 50.0)
    } else {
        (padding, 600.0)
    };

    // Reuse the live popup window; only build (and await ready) when it's missing.
    let popup_window = match app_handle.get_webview_window("popup") {
        Some(window) => window,
        None => {
            let window = WebviewWindowBuilder::new(
                app_handle,
                "popup",
                WebviewUrl::App("popup.html".into())
            )
            .title("Screenshot Captured")
            .inner_size(popup_width, popup_height)
            .position(x_position, y_position)
            .decorations(false)
            .transparent(true)
            .always_on_top(true)
            .skip_taskbar(true)
            .resizable(false)
            .minimizable(false)
            .maximizable(false)
            .visible(false)
            .disable_drag_drop_handler()
            .build()
            .map_err(|e| format!("Failed to create popup window: {}", e))?;

            wait_for_window_ready(&window, "popup-ready").await;
            window
        }
    };

    popup_window
        .set_position(tauri::LogicalPosition::new(x_position, y_position))
        .map_err(|e| format!("Failed to position popup: {}", e))?;

    // Emit before showing so the reused webview doesn't flash the previous shot.
    popup_window.emit("screenshot-data", screenshot_data)
        .map_err(|e| format!("Failed to emit screenshot data: {}", e))?;

    popup_window.show()
        .map_err(|e| format!("Failed to show popup: {}", e))?;
    let _ = popup_window.set_focus();

    log::debug!("Screenshot data emitted successfully");

    Ok(())
}

fn write_png_bytes_to_clipboard(app_handle: &AppHandle, png_bytes: &[u8]) -> Result<(), String> {
    write_clipboard_image(app_handle, &decode_clipboard_image(png_bytes)?)
}

fn decode_clipboard_image(png_bytes: &[u8]) -> Result<tauri::image::Image<'static>, String> {
    let decoded = image::load_from_memory(png_bytes)
        .map_err(|e| format!("Failed to decode image data: {}", e))?;
    let rgba = decoded.into_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(tauri::image::Image::new_owned(rgba.into_raw(), width, height))
}

fn write_clipboard_image(app_handle: &AppHandle, image: &tauri::image::Image<'_>) -> Result<(), String> {
    app_handle
        .clipboard()
        .write_image(image)
        .map_err(|error| format!("Failed to write image to clipboard: {error}"))
}


#[tauri::command]
async fn copy_to_clipboard(
    app_handle: AppHandle,
    timestamp: u64,
) -> Result<(), String> {
    log::debug!("Copying screenshot to clipboard from memory cache: {}", timestamp);
    
    let cache_key = timestamp.to_string();
    let capture = pending_capture(&cache_key)?;
    let image = tokio::task::spawn_blocking(move || decode_clipboard_image(capture.output_png()))
        .await
        .map_err(|error| format!("Clipboard image task failed: {error}"))??;
    write_clipboard_image(&app_handle, &image)?;
    log::debug!("Successfully copied screenshot to clipboard");

    // Copying finishes a capture, like saving: drop it from the shelf cache.
    {
        let cache = SCREENSHOT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut cache_guard = cache.lock().unwrap();
        cache_guard.remove(&cache_key);
        log::debug!("Evicted screenshot from memory cache after copy");
    }
    Ok(())
}

#[tauri::command]
async fn save_to_disk(
    timestamp: u64,
    config_state: State<'_, ConfigState>,
    history_state: State<'_, HistoryState>,
) -> Result<String, String> {
    log::debug!("Saving screenshot to disk from memory cache: {}", timestamp);
    
    let save_location = {
        let config = config_state.lock().unwrap();
        config.get_config().default_save_location.clone()
    };
    
    let cache_key = timestamp.to_string();
    let capture = pending_capture(&cache_key)?;
    
    let filename = build_screenshot_filename(timestamp, None);
    let file_path = resolve_unique_path(PathBuf::from(&save_location).join(&filename));

    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create save directory: {}", e))?;
    }
    
    std::fs::write(&file_path, capture.output_png())
        .map_err(|e| format!("Failed to save file: {}", e))?;
    
    let file_path_str = file_path.to_string_lossy().to_string();
    log::debug!("Successfully saved screenshot to: {}", file_path_str);

    {
        let cache = SCREENSHOT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut cache_guard = cache.lock().unwrap();
        cache_guard.remove(&cache_key);
        log::debug!("Evicted screenshot from memory cache after save");
    }
    
    {
        let mut history = history_state.lock().unwrap();
        if let Err(e) = history.add_screenshot(file_path_str.clone()) {
            log::error!("Failed to add screenshot to history: {}", e);
        }
    }
    
    Ok(file_path_str)
}

#[tauri::command]
async fn delete_from_memory(timestamp: u64) -> Result<(), String> {
    log::debug!("Deleting screenshot from memory cache: {}", timestamp);
    
    let cache_key = timestamp.to_string();
    let cache = SCREENSHOT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let mut cache_guard = cache.lock().unwrap();
        cache_guard.remove(&cache_key);
        log::debug!("Removed screenshot from memory cache");
    }
    
    Ok(())
}

#[tauri::command]
async fn close_popup_window(app_handle: AppHandle) -> Result<(), String> {
    // Hiding is non-destructive: pending captures remain available in the shelf
    // until the user saves or explicitly deletes them.
    if let Some(popup_window) = app_handle.get_webview_window("popup") {
        popup_window.hide()
            .map_err(|e| format!("Failed to hide popup: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
async fn get_config(config_state: State<'_, ConfigState>) -> Result<AppConfig, String> {
    let config = config_state.lock().unwrap();
    Ok(config.get_config().clone())
}

#[tauri::command]
async fn update_config(
    app_handle: AppHandle,
    config_state: State<'_, ConfigState>,
    new_config: AppConfig,
) -> Result<(), String> {
    let updated_config = {
        let mut config = config_state.lock().unwrap();
        config.update_config(new_config)
            .map_err(|e| format!("Failed to update config: {}", e))?;
        config.get_config().clone()
    };

    apply_global_shortcuts(&app_handle, &updated_config)?;
    tray::update_tray_menu(&app_handle)
        .map_err(|e| format!("Failed to update tray menu: {}", e))?;
    Ok(())
}



#[tauri::command]
async fn hide_window(app_handle: AppHandle) -> Result<(), String> {
    if let Some(main_window) = app_handle.get_webview_window("main") {
        main_window
            .hide()
            .map_err(|e| format!("Failed to hide main window: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
async fn show_window(app_handle: AppHandle) -> Result<(), String> {
    if let Some(main_window) = app_handle.get_webview_window("main") {
        main_window
            .show()
            .map_err(|e| format!("Failed to show main window: {}", e))?;
        let _ = main_window.set_focus();
    }
    Ok(())
}

#[tauri::command]
async fn choose_save_location(app_handle: AppHandle) -> Result<Option<String>, String> {
    use tokio::sync::oneshot;
    
    let (sender, receiver) = oneshot::channel();
    
    app_handle.dialog().file()
        .set_title("Choose Save Location")
        .pick_folder(move |folder_path| {
            let result = folder_path.map(|p| p.to_string());
            let _ = sender.send(result);
        });
    
    let folder = receiver.await
        .map_err(|e| format!("Dialog receiver error: {}", e))?;
    
    Ok(folder)
}

#[tauri::command]
async fn get_recent_screenshots(
    history_state: State<'_, HistoryState>,
    thumbnail_state: State<'_, ThumbnailState>,
) -> Result<Vec<serde_json::Value>, String> {
    // Snapshot under the locks, then release them before any thumbnail IO/CPU.
    let recent: Vec<(String, chrono::DateTime<chrono::Utc>, String)> = {
        let history = history_state
            .lock()
            .map_err(|e| format!("History lock poisoned: {}", e))?;
        history
            .get_recent_screenshots(10)
            .into_iter()
            .map(|s| (s.file_path.clone(), s.timestamp, s.filename.clone()))
            .collect()
    };

    let thumbnail_gen = {
        let guard = thumbnail_state
            .lock()
            .map_err(|e| format!("Thumbnail lock poisoned: {}", e))?;
        guard.clone()
    };

    // Decode/resize/encode is blocking work; keep it off the async runtime.
    let screenshots = tokio::task::spawn_blocking(move || {
        recent
            .into_iter()
            .map(|(file_path, timestamp, filename)| {
                let thumbnail = if std::path::Path::new(&file_path).exists() {
                    thumbnail_gen
                        .get_thumbnail_base64(&file_path, 64)
                        .unwrap_or_default()
                } else {
                    String::new()
                };

                serde_json::json!({
                    "file_path": file_path,
                    "timestamp": timestamp,
                    "filename": filename,
                    "thumbnail": thumbnail,
                })
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| format!("Thumbnail generation task failed: {}", e))?;

    Ok(screenshots)
}

#[tauri::command]
async fn copy_screenshot_from_path(
    app_handle: AppHandle,
    file_path: String,
) -> Result<(), String> {
    let image_data = std::fs::read(&file_path)
        .map_err(|e| format!("Failed to read image file: {}", e))?;

    write_png_bytes_to_clipboard(&app_handle, &image_data)?;
    log::debug!("Successfully copied screenshot to clipboard");
    Ok(())
}

#[tauri::command]
async fn open_in_finder(app_handle: AppHandle, file_path: String) -> Result<(), String> {
    let output = app_handle
        .shell()
        .command("open")
        .args(["-R", &file_path])
        .output()
        .await
        .map_err(|e| format!("Failed to open in Finder: {}", e))?;

    if output.status.success() {
        Ok(())
    } else {
        let error = String::from_utf8_lossy(&output.stderr);
        Err(format!("Failed to reveal in Finder: {}", error))
    }
}

#[tauri::command]
async fn delete_screenshot(
    file_path: String,
    history_state: State<'_, HistoryState>,
    thumbnail_state: State<'_, ThumbnailState>,
) -> Result<(), String> {
    if std::path::Path::new(&file_path).exists() {
        std::fs::remove_file(&file_path)
            .map_err(|e| format!("Failed to delete file: {}", e))?;
    }
    
    {
        let mut history = history_state.lock().unwrap();
        if let Err(e) = history.remove_screenshot(&file_path) {
            log::error!("Failed to remove screenshot from history: {}", e);
        }
    }
    
    {
        let thumbnail_gen = thumbnail_state.lock().unwrap();
        if let Err(e) = thumbnail_gen.remove_thumbnail(&file_path, 64) {
            log::error!("Failed to remove thumbnail: {}", e);
        }
    }
    
    Ok(())
}

#[tauri::command]
async fn close_recent_window(app_handle: AppHandle) -> Result<(), String> {
    if let Some(recent_window) = app_handle.get_webview_window("recent_screenshots") {
        recent_window.close()
            .map_err(|e| format!("Failed to close recent window: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
async fn open_editor_window(
    app_handle: AppHandle,
    timestamp: u64,
    config_state: State<'_, ConfigState>,
) -> Result<(), String> {
    log::debug!("Opening editor window for screenshot: {}", timestamp);

    let capture = pending_capture(&timestamp.to_string())?;
    let gradient_id = {
        let config = config_state
            .lock()
            .map_err(|error| format!("Failed to read editor settings: {error}"))?;
        capture.editor_gradient(&config.get_config().default_gradient_id).to_owned()
    };
    let base64_image =
        tokio::task::spawn_blocking(move || BASE64_STANDARD.encode(&capture.original_png))
            .await
            .map_err(|error| format!("Editor image encoding task failed: {error}"))?;

    if let Some(existing_editor) = app_handle.get_webview_window("editor") {
        existing_editor.close().map_err(|e| format!("Failed to close existing editor: {}", e))?;
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    }

    let editor_window = WebviewWindowBuilder::new(
        &app_handle,
        "editor",
        WebviewUrl::App("editor.html".into())
    )
    .title("Snipp Editor")
    .inner_size(1200.0, 800.0)
    .min_inner_size(800.0, 600.0)
    .center()
    .resizable(true)
    .build()
    .map_err(|e| format!("Failed to create editor window: {}", e))?;

    editor_window.show().map_err(|e| format!("Failed to show editor: {}", e))?;

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let ready_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(ready_tx)));
    let ready_tx_clone = ready_tx.clone();

    let unlisten_id = editor_window.listen("editor-ready", move |_event| {
        if let Some(tx) = ready_tx_clone.lock().unwrap().take() {
            let _ = tx.send(());
        }
    });

    log::debug!("Waiting for editor-ready signal (3s timeout)...");
    let result = tokio::time::timeout(
        tokio::time::Duration::from_secs(3),
        ready_rx
    ).await;

    let _ = editor_window.unlisten(unlisten_id);

    match result {
        Ok(Ok(_)) => log::debug!("Received editor-ready signal"),
        Ok(Err(_)) => log::debug!("Ready channel closed unexpectedly"),
        Err(_) => log::debug!("Timeout waiting for editor-ready, emitting anyway"),
    }

    let editor_data = serde_json::json!({
        "base64_image": base64_image,
        "gradient_id": gradient_id,
        "timestamp": timestamp,
    });

    editor_window.emit("editor-data", &editor_data)
        .map_err(|e| format!("Failed to emit editor data: {}", e))?;

    log::debug!("Editor data emitted successfully");

    Ok(())
}

#[tauri::command]
async fn close_editor_window(app_handle: AppHandle) -> Result<(), String> {
    if let Some(editor_window) = app_handle.get_webview_window("editor") {
        editor_window.close()
            .map_err(|e| format!("Failed to close editor: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
async fn save_edited_screenshot(
    app_handle: AppHandle,
    base64_image: String,
    timestamp: u64,
    config_state: State<'_, ConfigState>,
    history_state: State<'_, HistoryState>,
) -> Result<String, String> {
    log::debug!("Saving edited screenshot: {}", timestamp);

    let save_location = {
        let config = config_state.lock().unwrap();
        config.get_config().default_save_location.clone()
    };

    // Decode base64 image
    let image_data = base64::prelude::BASE64_STANDARD
        .decode(&base64_image)
        .map_err(|e| format!("Failed to decode image: {}", e))?;

    let filename = build_screenshot_filename(timestamp, Some("-edited"));
    let file_path = resolve_unique_path(std::path::PathBuf::from(&save_location).join(&filename));

    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create save directory: {}", e))?;
    }

    std::fs::write(&file_path, &image_data)
        .map_err(|e| format!("Failed to save file: {}", e))?;

    let file_path_str = file_path.to_string_lossy().to_string();
    log::debug!("Successfully saved edited screenshot to: {}", file_path_str);

    // Add to history
    {
        let mut history = history_state.lock().unwrap();
        if let Err(e) = history.add_screenshot(file_path_str.clone()) {
            log::error!("Failed to add screenshot to history: {}", e);
        }
    }

    // Auto-copy edited screenshot to clipboard if enabled
    let should_auto_copy_edited = {
        let config = config_state.lock().unwrap();
        config.get_config().auto_copy_after_edit
    };

    if should_auto_copy_edited {
        if let Err(e) = write_png_bytes_to_clipboard(&app_handle, &image_data) {
            log::error!("Auto-copy edited screenshot failed: {}", e);
        } else {
            log::debug!("Auto-copied edited screenshot to clipboard after save");
        }
    }

    // Close editor after save
    if let Some(editor_window) = app_handle.get_webview_window("editor") {
        let _ = editor_window.close();
    }

    Ok(file_path_str)
}

#[tauri::command]
async fn copy_edited_screenshot(
    app_handle: AppHandle,
    base64_image: String,
    _timestamp: u64,
) -> Result<(), String> {
    log::debug!("Copying edited screenshot to clipboard");

    let image_data = base64::prelude::BASE64_STANDARD
        .decode(&base64_image)
        .map_err(|e| format!("Failed to decode image: {}", e))?;

    write_png_bytes_to_clipboard(&app_handle, &image_data)?;
    log::debug!("Successfully copied edited screenshot to clipboard");
    Ok(())
}

#[tauri::command]
async fn prepare_drag_file(app_handle: AppHandle, timestamp: u64) -> Result<String, String> {
    let capture = pending_capture(&timestamp.to_string())?;
    tokio::task::spawn_blocking(move || {
        app_handle.state::<DragFiles>().prepare(timestamp, &capture)
    })
    .await
    .map_err(|error| format!("Drag file preparation task failed: {error}"))?
}

#[tauri::command]
async fn cleanup_drag_file(app_handle: AppHandle, path: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || app_handle.state::<DragFiles>().cleanup(&path))
        .await
        .map_err(|error| format!("Drag file cleanup task failed: {error}"))?
}

#[derive(Default)]
struct DragFiles(Mutex<HashMap<String, tempfile::TempDir>>);

impl DragFiles {
    fn prepare(&self, timestamp: u64, capture: &CachedCapture) -> Result<String, String> {
        let directory = private_temp_dir("snipp-drag-")
            .map_err(|error| format!("Failed to create drag temp directory: {error}"))?;
        let path = directory.path().join(build_screenshot_filename(timestamp, None));
        let key = path
            .to_str()
            .ok_or("Drag temp path is not valid UTF-8")?
            .to_owned();
        std::fs::write(&path, capture.output_png())
            .map_err(|error| format!("Failed to write drag temp file: {error}"))?;
        self.0
            .lock()
            .map_err(|error| format!("Failed to track drag temp directory: {error}"))?
            .insert(key.clone(), directory);
        Ok(key)
    }

    fn cleanup(&self, path: &str) -> Result<(), String> {
        let directory = self.0
            .lock()
            .map_err(|error| format!("Failed to find drag temp directory: {error}"))?
            .remove(path);
        if let Some(directory) = directory {
            directory
                .close()
                .map_err(|error| format!("Failed to remove drag temp directory: {error}"))?;
        }
        Ok(())
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
fn setup_global_shortcuts(app: &App) -> Result<(), Box<dyn std::error::Error>> {
    app.handle()
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())?;

    let config_state = app.state::<ConfigState>();
    let config = config_state.lock().unwrap().get_config().clone();

    apply_global_shortcuts(&app.handle(), &config)
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    Ok(())
}

fn apply_global_shortcuts(app_handle: &AppHandle, config: &AppConfig) -> Result<(), String> {
    use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

    let global_shortcut = app_handle.global_shortcut();
    global_shortcut
        .unregister_all()
        .map_err(|e| format!("Failed to unregister shortcuts: {}", e))?;

    let capture_hotkey = config.capture_hotkey.clone();
    global_shortcut
        .on_shortcut(capture_hotkey.as_str(), move |app, _shortcut, event| {
            if event.state() == ShortcutState::Pressed {
                let app_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = capture(app_handle, true).await {
                        log::error!("Failed to capture screenshot: {}", e);
                    }
                });
            }
        })
        .map_err(|e| format!("Failed to register capture hotkey: {}", e))?;

    Ok(())
}

pub fn run() {
    // Verbose in debug builds, warnings-and-above in release; override with RUST_LOG.
    let default_level = if cfg!(debug_assertions) { "debug" } else { "warn" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default_level)).init();

    let config_manager = ConfigManager::new().expect("Failed to initialize config manager");
    let history_manager = HistoryManager::new().expect("Failed to initialize history manager");
    let thumbnail_generator = ThumbnailGenerator::new().expect("Failed to initialize thumbnail generator");
    let screenshot_counter = match ScreenshotCounter::new() {
        Ok(counter) => Arc::new(counter),
        Err(error) => {
            log::error!("Failed to initialize screenshot counter: {}", error);
            return;
        }
    };
    
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_positioner::init())
        .plugin(tauri_plugin_drag::init())
        .manage(ConfigState::new(config_manager))
        .manage(HistoryState::new(history_manager))
        .manage(ThumbnailState::new(thumbnail_generator))
        .manage(DragFiles::default())
        .manage(screenshot_counter)
        .setup(|app| {
            #[cfg(target_os = "macos")]
            {
                app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            }
            tray::setup_system_tray(app.handle())?;
            
            app.get_webview_window("main").unwrap().hide().unwrap();
            
            setup_global_shortcuts(app)?;
            
            Ok(())
        })
        .on_window_event(|window, event| {
            // The "main" (preferences) window is a tray app surface: closing it
            // should hide it, not destroy it. Destroying leaves get_webview_window
            // returning None, so the tray "Open Snipp" item can no longer reopen it
            // until the app is restarted.
            if window.label() == "main" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            capture_screenshot,
            capture_full_screen,
            copy_to_clipboard,
            save_to_disk,
            delete_from_memory,
            close_popup_window,
            get_config,
            update_config,
            choose_save_location,
            get_recent_screenshots,
            copy_screenshot_from_path,
            open_in_finder,
            delete_screenshot,
            close_recent_window,
            open_editor_window,
            close_editor_window,
            save_edited_screenshot,
            copy_edited_screenshot,
            prepare_drag_file,
            cleanup_drag_file,
            hide_window,
            show_window
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_screenshot_data_creation() {
        let data = ScreenshotData {
            base64_image: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChAGAWA".to_string(),
            filename: "test-1234567890.png".to_string(),
            timestamp: 1234567890,
            file_path: None,
        };

        assert_eq!(data.filename, "test-1234567890.png");
        assert_eq!(data.timestamp, 1234567890);
        assert!(data.file_path.is_none());
        assert!(!data.base64_image.is_empty());
    }

    #[test]
    fn test_screenshot_data_with_file_path() {
        let mut data = ScreenshotData {
            base64_image: "test_data".to_string(),
            filename: "screenshot.png".to_string(),
            timestamp: 9876543210,
            file_path: None,
        };

        data.file_path = Some("/home/user/Desktop/screenshot.png".to_string());
        
        assert_eq!(data.file_path, Some("/home/user/Desktop/screenshot.png".to_string()));
    }

    #[test]
    fn test_screenshot_cache_operations() {
        let cache = SCREENSHOT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let test_key = "test_timestamp".to_string();
        let test_data = vec![1, 2, 3, 4, 5];

        // Hold the lock for the whole insert/read/remove sequence so this test
        // cannot interleave with other tests that share the global cache.
        let mut cache_guard = cache.lock().unwrap();

        cache_guard.insert(test_key.clone(), unstyled_capture(test_data.clone()));
        assert_eq!(cache_guard.get(&test_key).unwrap().output_png(), test_data);

        cache_guard.remove(&test_key);
        assert!(cache_guard.get(&test_key).is_none());
    }

    fn unstyled_capture(png: Vec<u8>) -> Arc<CachedCapture> {
        Arc::new(CachedCapture {
            original_png: png,
            styled: None,
        })
    }

    #[test]
    fn cached_capture_routes_original_and_applied_style_independently() {
        let original = unstyled_capture(vec![1, 2, 3]);
        assert_eq!(original.output_png(), original.original_png.as_slice());
        assert_eq!(original.editor_gradient("dark-teal"), "dark-teal");

        let styled = CachedCapture {
            original_png: original.original_png.clone(),
            styled: Some(StyledCapture { png: vec![4, 5, 6], gradient_id: "blue-cyan".into() }),
        };
        assert_eq!(styled.output_png(), [4, 5, 6]);
        assert_eq!(styled.original_png.as_slice(), [1, 2, 3]);
        assert_eq!(styled.editor_gradient("dark-teal"), "blue-cyan");
    }

    #[test]
    fn test_cache_fifo_eviction_at_capacity() {
        // Use a private map so this test is independent of the shared global
        // cache state; capture() uses the same helper on the global cache.
        let mut map = HashMap::new();

        // Fill to capacity with sequential timestamp keys; nothing is evicted.
        let base: u64 = 1_700_000_000_000;
        for i in 0..MAX_CACHE_ENTRIES as u64 {
            let evicted = insert_with_fifo_eviction(
                &mut map, (base + i).to_string(), unstyled_capture(vec![i as u8]),
            );
            assert_eq!(evicted, None);
        }
        assert_eq!(map.len(), MAX_CACHE_ENTRIES);

        // Each insert beyond capacity evicts and reports the oldest timestamp.
        for i in 0..5u64 {
            let key = (base + MAX_CACHE_ENTRIES as u64 + i).to_string();
            let evicted = insert_with_fifo_eviction(&mut map, key, unstyled_capture(vec![0]));
            assert_eq!(evicted, Some(base + i));
            assert!(!map.contains_key(&(base + i).to_string()));
        }

        // Never exceeds the cap, and the newest entry is present.
        assert_eq!(map.len(), MAX_CACHE_ENTRIES);
        assert!(map.contains_key(&(base + MAX_CACHE_ENTRIES as u64 + 4).to_string()));
    }

    #[test]
    fn late_capture_cannot_evict_newer_entries() {
        let mut map = HashMap::new();
        for timestamp in 2..=MAX_CACHE_ENTRIES + 1 {
            insert_with_fifo_eviction(&mut map, timestamp.to_string(), unstyled_capture(vec![1]));
        }

        let evicted = insert_with_fifo_eviction(&mut map, "1".into(), unstyled_capture(vec![2]));

        assert_eq!(evicted, Some(1));
        assert_eq!(map.len(), MAX_CACHE_ENTRIES);
        assert!(!map.contains_key("1"));
        assert!(map.contains_key("2"));
    }

    #[test]
    fn late_capture_cannot_replace_newer_auto_copy() {
        let mut publication = CapturePublication { last_auto_copy: 0 };
        let mut clipboard = None;

        for (timestamp, expected) in [(2, 2), (1, 2), (3, 3)] {
            publication
                .auto_copy_if_newer(timestamp, || {
                    clipboard = Some(timestamp);
                    Ok(())
                })
                .unwrap();
            assert_eq!(clipboard, Some(expected));
        }
    }

    #[test]
    fn failed_auto_copy_leaves_the_last_successful_timestamp() {
        let mut publication = CapturePublication { last_auto_copy: 1 };
        assert!(publication
            .auto_copy_if_newer(3, || Err("write failed".into()))
            .is_err());
        assert_eq!(publication.last_auto_copy, 1);
    }

    #[test]
    fn test_filename_generation() {
        let timestamp = 1234567890u64;
        let filename = build_screenshot_filename(timestamp, None);

        assert!(filename.starts_with("Snipp "));
        assert!(filename.contains(" at "));
        assert!(filename.ends_with(".png"));
        assert_eq!(filename.len(), 30);
    }

    #[test]
    fn test_filename_generation_with_suffix() {
        let timestamp = 1234567890u64;
        let filename = build_screenshot_filename(timestamp, Some("-edited"));

        assert!(filename.starts_with("Snipp "));
        assert!(filename.contains(" at "));
        assert!(filename.ends_with("-edited.png"));
        assert_eq!(filename.len(), 37);
    }

    #[test]
    fn drag_files_with_the_same_display_name_keep_their_own_output() {
        let files = DragFiles::default();
        let raw = 8_888_888_800u64;
        let styled = raw + 1;
        let raw_capture = unstyled_capture(vec![1]);
        let styled_capture = CachedCapture {
            original_png: vec![2],
            styled: Some(StyledCapture {
                png: vec![3],
                gradient_id: "blue-cyan".into(),
            }),
        };
        let raw_path = files.prepare(raw, &raw_capture).unwrap();
        let styled_path = files.prepare(styled, &styled_capture).unwrap();
        let raw_file = std::path::Path::new(&raw_path);
        let styled_file = std::path::Path::new(&styled_path);
        assert!(raw_file.is_absolute());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = raw_file
                .parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }
        assert_eq!(raw_file.file_name(), styled_file.file_name());
        assert_eq!(std::fs::read(raw_file).unwrap(), [1]);
        assert_eq!(std::fs::read(styled_file).unwrap(), [3]);

        files.cleanup(&raw_path).unwrap();
        assert!(!raw_file.exists());
        assert_eq!(std::fs::read(styled_file).unwrap(), [3]);
        files.cleanup(&styled_path).unwrap();
        assert!(!styled_file.exists());
    }

    #[test]
    fn late_drag_cleanup_keeps_the_replacement_for_the_same_capture() {
        let files = DragFiles::default();
        let capture = unstyled_capture(vec![1]);
        let first = files.prepare(42, &capture).unwrap();
        let second = files.prepare(42, &capture).unwrap();
        assert_ne!(first, second);

        files.cleanup(&first).unwrap();
        files.cleanup(&first).unwrap();
        assert_eq!(std::fs::read(second).unwrap(), [1]);
    }

    #[test]
    fn test_resolve_unique_path_returns_original_when_free() {
        let dir = std::env::temp_dir().join(format!("snipp_unique_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Snipp test.png");
        let _ = std::fs::remove_file(&path);

        assert_eq!(resolve_unique_path(path.clone()), path);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_resolve_unique_path_appends_counter_on_collision() {
        let dir = std::env::temp_dir().join(format!("snipp_unique_collide_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Snipp test.png");
        std::fs::write(&path, b"x").unwrap();

        let resolved = resolve_unique_path(path.clone());
        assert_ne!(resolved, path);
        assert_eq!(resolved, dir.join("Snipp test (1).png"));

        std::fs::remove_dir_all(&dir).ok();
    }
}

use base64::Engine as _;
use jpeg_encoder::{ColorType as JpegColorType, Encoder as JpegEncoder, SamplingFactor as JpegSamplingFactor};
use obox_ext_sdk::{
    obox_export_extension, AiChatRequest, ExtensionContext, FileDialogFilter,
    KeybindingRegistration, OboxApi, OpenDialogOptions, OpenNewWindowOptions, SaveDialogOptions,
    ShowNotificationOptions, TrayMenuActionItem, TrayMenuItemRegistration,
};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{BufWriter, Cursor, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use xcap::Monitor;

const DB_NAME: &str = "screenshots.db";
const APP_ID: &str = "screenshots-studio";
const MAX_HISTORY_ITEMS: i64 = 40;
const MAX_STITCH_HEIGHT: u32 = 24_000;
const MAX_COMPOSITE_WIDTH: u32 = 16_384;
const MAX_COMPOSITE_HEIGHT: u32 = 8_192;

static PENDING_ACTION: OnceLock<Mutex<Option<Value>>> = OnceLock::new();
static STORAGE_DIR: OnceLock<Mutex<String>> = OnceLock::new();
static RECORDING_SLOT: OnceLock<Mutex<Option<ActiveRecording>>> = OnceLock::new();
static PRE_RECORDING_MASKS: OnceLock<Mutex<Vec<MaskRegion>>> = OnceLock::new();
static PRE_RECORDING_ANNOTATIONS: OnceLock<Mutex<Vec<RecordingAnnotationLayer>>> = OnceLock::new();
static SCROLL_SLOT: OnceLock<Mutex<Option<ActiveScrollSession>>> = OnceLock::new();

fn normalize_posix_path(raw: &str) -> String {
    let pass1 = raw.trim().replace('\\', "/");
    // Extra explicit replacement pass to guarantee Linux '/' path separators everywhere
    pass1.replace('\\', "/")
}

fn pending_action_slot() -> &'static Mutex<Option<Value>> {
    PENDING_ACTION.get_or_init(|| Mutex::new(None))
}

fn storage_dir_slot() -> &'static Mutex<String> {
    STORAGE_DIR.get_or_init(|| Mutex::new(String::new()))
}

fn recording_slot() -> &'static Mutex<Option<ActiveRecording>> {
    RECORDING_SLOT.get_or_init(|| Mutex::new(None))
}

fn pre_recording_masks_slot() -> &'static Mutex<Vec<MaskRegion>> {
    PRE_RECORDING_MASKS.get_or_init(|| Mutex::new(Vec::new()))
}

fn pre_recording_annotations_slot() -> &'static Mutex<Vec<RecordingAnnotationLayer>> {
    PRE_RECORDING_ANNOTATIONS.get_or_init(|| Mutex::new(Vec::new()))
}

fn scroll_slot() -> &'static Mutex<Option<ActiveScrollSession>> {
    SCROLL_SLOT.get_or_init(|| Mutex::new(None))
}

fn set_pending_action(payload: Value) {
    if let Ok(mut guard) = pending_action_slot().lock() {
        *guard = Some(payload);
    }
}

fn take_pending_action() -> Option<Value> {
    pending_action_slot()
        .lock()
        .ok()
        .and_then(|mut guard| guard.take())
}

fn expand_tilde_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        if let Some(home) = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|h| !h.is_empty())
        {
            return PathBuf::from(home).join(rest);
        }
    } else if trimmed == "~" {
        if let Some(home) = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|h| !h.is_empty())
        {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(trimmed)
}

fn ensure_writable_dir(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".obox-write-probe-{}", now_ms()));
    match File::create(&probe) {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn get_recordings_dir() -> PathBuf {
    let stored = storage_dir_slot()
        .lock()
        .ok()
        .map(|s| s.clone())
        .filter(|s| !s.is_empty());
    if let Some(raw) = stored {
        let candidate = expand_tilde_path(&raw).join("recordings");
        if ensure_writable_dir(&candidate) {
            return candidate;
        }
    }
    let fallback = std::env::temp_dir().join("obox-screenshots").join("recordings");
    let _ = fs::create_dir_all(&fallback);
    fallback
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn default_config() -> Value {
    json!({
        "resolution": "source",
        "fps": 24,
        "bitrateMode": "high",
        "imageFormat": "png",
        "jpegQuality": 92,
        "saveDirectory": "",
        "recordingSaveDirectory": "",
        "fileNamePrefix": "screenshot",
        "defaultCaptureAction": "copy",
        "autoCopyOnCapture": false,
        "autoCopyOnSave": false,
        "showNotification": true,
        "defaultColor": "#ef4444",
        "defaultStrokeWidth": 3,
        "maskOpacity": 0.40,
        "blurStrength": 14,
        "mosaicBlockSize": 14,
        "coverColor": "#0f172a",
        "showRecordingBorder": true,
        "scrollIntervalMs": 1800,
        "scrollAutoIntervalMs": 360,
        "scrollStepTicks": 120,
        "scrollMaxOverlap": 0.96,
        "ocrTargetLang": "简体中文",
        "ocrCustomPrompt": "",
        "ocrAutoCopy": false,
        "historyLimit": 40
    })
}

fn init_database(obox: &OboxApi, ext_id: &str) {
    let Ok(handle) = obox.db.open(ext_id, Some(DB_NAME)) else {
        return;
    };
    let _ = handle.exec(
        "CREATE TABLE IF NOT EXISTS config (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS captures (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            title TEXT NOT NULL,
            width INTEGER NOT NULL,
            height INTEGER NOT NULL,
            data_url TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_captures_created_at ON captures(created_at DESC);",
    );
}

fn parse_json_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
        .or_else(|| v.as_f64().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n.round() as u64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()).filter(|n| n.is_finite() && *n >= 0.0).map(|n| n.round() as u64))
}

fn parse_json_f64(v: &Value) -> Option<f64> {
    v.as_f64()
        .filter(|n| n.is_finite())
        .or_else(|| v.as_i64().map(|n| n as f64))
        .or_else(|| v.as_u64().map(|n| n as f64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()).filter(|n| n.is_finite()))
}

fn load_config(obox: &OboxApi, ext_id: &str) -> Value {
    let mut cfg = default_config();
    if let Ok(handle) = obox.db.open(ext_id, Some(DB_NAME)) {
        if let Ok(Some(row)) = handle.get(
            "SELECT value FROM config WHERE key = ?1",
            &[Value::String("settings".to_string())],
        ) {
            if let Some(raw) = row.get("value").and_then(Value::as_str) {
                if let Ok(Value::Object(saved)) = serde_json::from_str::<Value>(raw) {
                    if let Some(base) = cfg.as_object_mut() {
                        for (k, v) in saved {
                            base.insert(k, v);
                        }
                    }
                }
            }
        }
    }

    // Overlay live settings configured under obox Settings -> Extensions -> 截图工具
    if let Some(obj) = cfg.as_object_mut() {
        let string_keys = [
            "imageFormat",
            "fileNamePrefix",
            "saveDirectory",
            "defaultCaptureAction",
            "defaultColor",
            "coverColor",
            "resolution",
            "bitrateMode",
            "recordingSaveDirectory",
            "ocrTargetLang",
            "ocrCustomPrompt",
        ];
        for key in string_keys {
            if let Some(val) = obox.workspace.get_configuration(&format!("screenshots.{key}")) {
                if let Some(s) = val.as_str() {
                    obj.insert(key.to_string(), Value::String(s.to_string()));
                }
            }
        }

        let bool_keys = [
            "autoCopyOnSave",
            "autoCopyOnCapture",
            "showNotification",
            "showRecordingBorder",
            "ocrAutoCopy",
        ];
        for key in bool_keys {
            if let Some(val) = obox.workspace.get_configuration(&format!("screenshots.{key}")) {
                if let Some(b) = val.as_bool() {
                    obj.insert(key.to_string(), Value::Bool(b));
                }
            }
        }

        let u64_keys = [
            "jpegQuality",
            "defaultStrokeWidth",
            "blurStrength",
            "mosaicBlockSize",
            "fps",
            "scrollIntervalMs",
            "historyLimit",
        ];
        for key in u64_keys {
            if let Some(val) = obox.workspace.get_configuration(&format!("screenshots.{key}")) {
                if let Some(n) = parse_json_u64(&val) {
                    obj.insert(key.to_string(), Value::from(n));
                }
            }
        }

        if let Some(val) = obox.workspace.get_configuration("screenshots.maskOpacity") {
            if let Some(raw) = parse_json_f64(&val) {
                let normalized = if raw > 1.0 { raw / 100.0 } else { raw };
                obj.insert(
                    "maskOpacity".to_string(),
                    Value::from(normalized.clamp(0.15, 0.70)),
                );
            }
        }

        if let Some(val) = obox.workspace.get_configuration("screenshots.scrollMaxOverlap") {
            if let Some(raw) = parse_json_f64(&val) {
                obj.insert(
                    "scrollMaxOverlap".to_string(),
                    Value::from(raw.clamp(0.35, 0.90)),
                );
            }
        }

        for key in ["saveDirectory", "recordingSaveDirectory"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str).map(normalize_posix_path) {
                obj.insert(key.to_string(), Value::String(s));
            }
        }
    }
    cfg
}

fn save_config(obox: &OboxApi, ext_id: &str, patch: &Value) -> Result<Value, String> {
    let mut merged = load_config(obox, ext_id);
    if let (Some(base), Some(updates)) = (merged.as_object_mut(), patch.as_object()) {
        for (k, v) in updates {
            let stored_val = if (k == "saveDirectory" || k == "recordingSaveDirectory") && v.is_string() {
                Value::String(normalize_posix_path(v.as_str().unwrap_or("")))
            } else {
                v.clone()
            };
            base.insert(k.clone(), stored_val.clone());

            // Mirror updates into obox Settings -> Extensions -> 截图工具
            let host_val = if k == "maskOpacity" {
                let raw = parse_json_f64(&stored_val).unwrap_or(0.40);
                let pct = if raw <= 1.0 { (raw * 100.0).round() as i64 } else { raw.round() as i64 };
                Value::from(pct.clamp(15, 70))
            } else if matches!(
                k.as_str(),
                "defaultStrokeWidth" | "fps" | "scrollIntervalMs" | "scrollMaxOverlap" | "historyLimit"
            ) {
                match &stored_val {
                    Value::String(_) => stored_val.clone(),
                    other => Value::String(other.to_string()),
                }
            } else {
                stored_val
            };
            let _ = obox
                .workspace
                .update_configuration(&format!("screenshots.{k}"), host_val);
        }
    }
    let handle = obox.db.open(ext_id, Some(DB_NAME))?;
    handle.run(
        "INSERT INTO config (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        &[
            Value::String("settings".to_string()),
            Value::String(merged.to_string()),
        ],
    )?;
    Ok(merged)
}

fn save_capture_history_entry(
    obox: &OboxApi,
    ext_id: &str,
    kind: &str,
    title: &str,
    width: u32,
    height: u32,
    data_url: &str,
) {
    if data_url.is_empty() {
        return;
    }
    let Ok(handle) = obox.db.open(ext_id, Some(DB_NAME)) else {
        return;
    };
    let id = format!("cap-{}", now_ms());
    let created_at = now_ms();
    let _ = handle.run(
        "INSERT OR REPLACE INTO captures (id, kind, title, width, height, data_url, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        &[
            Value::String(id),
            Value::String(kind.to_string()),
            Value::String(title.to_string()),
            Value::from(width as i64),
            Value::from(height as i64),
            Value::String(data_url.to_string()),
            Value::from(created_at),
        ],
    );
    let _ = handle.run(
        "DELETE FROM captures WHERE id NOT IN (
            SELECT id FROM captures ORDER BY created_at DESC LIMIT ?1
        )",
        &[Value::from(MAX_HISTORY_ITEMS)],
    );
}

// ============================================================================
// Multi-Monitor Native Rust Screen Capture (`xcap`)
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct RectI32 {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone)]
struct CaptureSpec {
    all_monitors: bool,
    monitor_index: Option<usize>,
    display_id: Option<String>,
    display_bounds: Option<RectI32>,
    local_bounds: Option<RectI32>,
    global_bounds: Option<RectI32>,
    scale_factor: f64,
}

struct RgbaFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

fn parse_rect(v: Option<&Value>) -> Option<RectI32> {
    let obj = v?.as_object()?;
    let x = obj.get("x").and_then(Value::as_f64)?.round() as i32;
    let y = obj.get("y").and_then(Value::as_f64)?.round() as i32;
    let w = obj.get("width").and_then(Value::as_f64)?.round().max(1.0) as u32;
    let h = obj.get("height").and_then(Value::as_f64)?.round().max(1.0) as u32;
    Some(RectI32 {
        x,
        y,
        width: w,
        height: h,
    })
}

fn parse_capture_spec(v: &Value) -> CaptureSpec {
    let display_id = v
        .get("displayId")
        .and_then(|d| {
            d.as_str()
                .map(String::from)
                .or_else(|| d.as_i64().map(|n| n.to_string()))
        })
        .filter(|s| !s.is_empty());
    let all_monitors = v
        .get("allMonitors")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || display_id.as_deref() == Some("all");
    let monitor_index = v
        .get("monitorIndex")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let display_bounds = parse_rect(v.get("displayBounds"));
    let local_bounds = parse_rect(v.get("localBounds"));
    let global_bounds = parse_rect(v.get("bounds"));
    let scale_factor = v
        .get("scaleFactor")
        .and_then(Value::as_f64)
        .unwrap_or(1.0)
        .clamp(0.5, 4.0);
    CaptureSpec {
        all_monitors,
        monitor_index,
        display_id,
        display_bounds,
        local_bounds,
        global_bounds,
        scale_factor,
    }
}

fn list_monitors_json() -> Result<Value, String> {
    let monitors = Monitor::all().map_err(|e| format!("Failed to enumerate monitors: {e}"))?;
    let mut items = Vec::with_capacity(monitors.len());
    for (idx, m) in monitors.iter().enumerate() {
        let id = m.id().unwrap_or(idx as u32);
        let name = m
            .name()
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Display {}", idx + 1));
        let x = m.x().unwrap_or(0);
        let y = m.y().unwrap_or(0);
        let width = m.width().unwrap_or(0);
        let height = m.height().unwrap_or(0);
        let scale_factor = m.scale_factor().unwrap_or(1.0);
        let is_primary = m.is_primary().unwrap_or(idx == 0);
        items.push(json!({
            "index": idx,
            "id": id.to_string(),
            "name": name,
            "x": x,
            "y": y,
            "width": width,
            "height": height,
            "scaleFactor": scale_factor,
            "isPrimary": is_primary
        }));
    }
    Ok(json!({
        "ok": true,
        "monitors": items
    }))
}

fn pick_matching_monitor_index(monitors: &[Monitor], spec: &CaptureSpec) -> usize {
    if let Some(idx) = spec.monitor_index {
        if idx < monitors.len() {
            return idx;
        }
    }

    if let Some(ref did) = spec.display_id {
        if let Ok(parsed_id) = did.parse::<u32>() {
            if let Some((idx, _)) = monitors
                .iter()
                .enumerate()
                .find(|(_, m)| m.id().ok() == Some(parsed_id))
            {
                return idx;
            }
        }
    }

    if let Some(db) = spec.display_bounds {
        let sf = spec.scale_factor;
        let target_cx_log = db.x as f64 + db.width as f64 * 0.5;
        let target_cy_log = db.y as f64 + db.height as f64 * 0.5;
        let target_cx_phys = target_cx_log * sf;
        let target_cy_phys = target_cy_log * sf;
        let target_w_phys = db.width as f64 * sf;
        let target_h_phys = db.height as f64 * sf;

        let mut best_idx = 0usize;
        let mut best_score = f64::MAX;

        for (idx, m) in monitors.iter().enumerate() {
            let mx = m.x().unwrap_or(0) as f64;
            let my = m.y().unwrap_or(0) as f64;
            let mw = m.width().unwrap_or(1) as f64;
            let mh = m.height().unwrap_or(1) as f64;
            let mcx = mx + mw * 0.5;
            let mcy = my + mh * 0.5;

            // Compare in both logical (macOS/Linux DIP) and physical (Windows px) spaces
            let score_log = (mcx - target_cx_log).abs()
                + (mcy - target_cy_log).abs()
                + (mw - db.width as f64).abs() * 0.5
                + (mh - db.height as f64).abs() * 0.5;
            let score_phys = (mcx - target_cx_phys).abs()
                + (mcy - target_cy_phys).abs()
                + (mw - target_w_phys).abs() * 0.5
                + (mh - target_h_phys).abs() * 0.5;
            let score = score_log.min(score_phys);
            if score < best_score {
                best_score = score;
                best_idx = idx;
            }
        }
        return best_idx;
    }

    monitors
        .iter()
        .enumerate()
        .find(|(_, m)| m.is_primary().unwrap_or(false))
        .map(|(idx, _)| idx)
        .unwrap_or(0)
}

fn crop_rgba(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
) -> RgbaFrame {
    let cx = x.min(src_w.saturating_sub(1));
    let cy = y.min(src_h.saturating_sub(1));
    let cw = w.max(1).min(src_w.saturating_sub(cx)).max(1);
    let ch = h.max(1).min(src_h.saturating_sub(cy)).max(1);

    if cx == 0 && cy == 0 && cw == src_w && ch == src_h {
        return RgbaFrame {
            width: src_w,
            height: src_h,
            rgba: src.to_vec(),
        };
    }

    let src_stride = src_w as usize * 4;
    let dst_stride = cw as usize * 4;
    let mut out = vec![0u8; dst_stride * ch as usize];
    for row in 0..ch as usize {
        let src_off = (cy as usize + row) * src_stride + cx as usize * 4;
        let dst_off = row * dst_stride;
        if src_off + dst_stride <= src.len() {
            out[dst_off..dst_off + dst_stride]
                .copy_from_slice(&src[src_off..src_off + dst_stride]);
        }
    }
    RgbaFrame {
        width: cw,
        height: ch,
        rgba: out,
    }
}

fn capture_all_monitors_composite(monitors: &[Monitor]) -> Result<RgbaFrame, String> {
    if monitors.is_empty() {
        return Err("No displays found".to_string());
    }
    if monitors.len() == 1 {
        let img = monitors[0]
            .capture_image()
            .map_err(|e| format!("Monitor capture failed: {e}"))?;
        let w = img.width();
        let h = img.height();
        return Ok(RgbaFrame {
            width: w,
            height: h,
            rgba: img.into_raw(),
        });
    }

    struct MonCapture {
        px_x: i32,
        px_y: i32,
        w: u32,
        h: u32,
        rgba: Vec<u8>,
    }

    let mut caps = Vec::with_capacity(monitors.len());
    for m in monitors {
        let Ok(img) = m.capture_image() else {
            continue;
        };
        let iw = img.width();
        let ih = img.height();
        if iw == 0 || ih == 0 {
            continue;
        }
        let mx = m.x().unwrap_or(0);
        let my = m.y().unwrap_or(0);
        let mw = m.width().unwrap_or(iw).max(1);
        // On macOS Retina, monitor.x()/y()/width() are in points while capture_image() is 2x px.
        let ratio = if iw as f64 > mw as f64 * 1.15 {
            iw as f64 / mw as f64
        } else {
            1.0
        };
        caps.push(MonCapture {
            px_x: (mx as f64 * ratio).round() as i32,
            px_y: (my as f64 * ratio).round() as i32,
            w: iw,
            h: ih,
            rgba: img.into_raw(),
        });
    }

    if caps.is_empty() {
        return Err("Failed to capture any monitor".to_string());
    }

    let min_x = caps.iter().map(|c| c.px_x).min().unwrap_or(0);
    let min_y = caps.iter().map(|c| c.px_y).min().unwrap_or(0);
    let max_x = caps
        .iter()
        .map(|c| c.px_x + c.w as i32)
        .max()
        .unwrap_or(1);
    let max_y = caps
        .iter()
        .map(|c| c.px_y + c.h as i32)
        .max()
        .unwrap_or(1);

    let raw_w = (max_x - min_x).max(1) as u32;
    let raw_h = (max_y - min_y).max(1) as u32;
    let out_w = raw_w.min(MAX_COMPOSITE_WIDTH);
    let out_h = raw_h.min(MAX_COMPOSITE_HEIGHT);

    let mut canvas = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
    // Fill opaque dark background for dead zones between misaligned monitors
    for px in canvas.chunks_exact_mut(4) {
        px[0] = 14;
        px[1] = 16;
        px[2] = 22;
        px[3] = 255;
    }

    let dst_stride = out_w as usize * 4;
    for c in &caps {
        let ox = (c.px_x - min_x).max(0) as usize;
        let oy = (c.px_y - min_y).max(0) as usize;
        let copy_w = (c.w as usize).min((out_w as usize).saturating_sub(ox));
        let copy_h = (c.h as usize).min((out_h as usize).saturating_sub(oy));
        let src_stride = c.w as usize * 4;
        let row_bytes = copy_w * 4;
        if row_bytes == 0 || copy_h == 0 {
            continue;
        }
        for row in 0..copy_h {
            let src_off = row * src_stride;
            let dst_off = (oy + row) * dst_stride + ox * 4;
            if src_off + row_bytes <= c.rgba.len() && dst_off + row_bytes <= canvas.len() {
                canvas[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&c.rgba[src_off..src_off + row_bytes]);
            }
        }
    }

    Ok(RgbaFrame {
        width: out_w,
        height: out_h,
        rgba: canvas,
    })
}

fn capture_spec_rgba(spec: &CaptureSpec) -> Result<RgbaFrame, String> {
    let monitors = Monitor::all().map_err(|e| format!("Failed to enumerate monitors: {e}"))?;
    if monitors.is_empty() {
        return Err("No displays detected by xcap".to_string());
    }

    if spec.all_monitors {
        return capture_all_monitors_composite(&monitors);
    }

    let idx = pick_matching_monitor_index(&monitors, spec);
    let mon = &monitors[idx];
    let img = mon
        .capture_image()
        .map_err(|e| format!("Native screen capture failed: {e}"))?;
    let iw = img.width();
    let ih = img.height();
    let raw = img.into_raw();

    // Map logical localBounds proportionally onto the captured physical image dimensions.
    // This makes cropping 100% invariant to Windows/macOS/Linux DPI scaling differences.
    if let Some(lb) = spec.local_bounds {
        let (disp_w, disp_h) = if let Some(db) = spec.display_bounds {
            (db.width.max(1) as f64, db.height.max(1) as f64)
        } else {
            let mw = mon.width().unwrap_or(iw).max(1) as f64;
            let mh = mon.height().unwrap_or(ih).max(1) as f64;
            (mw, mh)
        };
        let sx = iw as f64 / disp_w;
        let sy = ih as f64 / disp_h;
        let cx = ((lb.x.max(0) as f64) * sx).round() as u32;
        let cy = ((lb.y.max(0) as f64) * sy).round() as u32;
        let cw = ((lb.width as f64) * sx).round().max(2.0) as u32;
        let ch = ((lb.height as f64) * sy).round().max(2.0) as u32;
        return Ok(crop_rgba(&raw, iw, ih, cx, cy, cw, ch));
    }

    Ok(RgbaFrame {
        width: iw,
        height: ih,
        rgba: raw,
    })
}

// ============================================================================
// PNG & JPEG Encoding / Decoding + Scrolling Stitcher
// ============================================================================

fn encode_png_bytes(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("Failed to write PNG header: {e}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| format!("Failed to encode PNG pixels: {e}"))?;
    }
    Ok(out)
}

fn encode_png_data_url(width: u32, height: u32, rgba: &[u8]) -> Result<String, String> {
    let bytes = encode_png_bytes(width, height, rgba)?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(format!("data:image/png;base64,{b64}"))
}

fn decode_png_data_url(data_url: &str) -> Result<RgbaFrame, String> {
    let b64 = match data_url.find("base64,") {
        Some(idx) => &data_url[idx + 7..],
        None => data_url,
    };
    let raw_bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|e| format!("Invalid base64 PNG frame: {e}"))?;

    let mut decoder = png::Decoder::new(Cursor::new(raw_bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND
            | png::Transformations::STRIP_16
            | png::Transformations::ALPHA,
    );
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("Failed to read PNG header: {e}"))?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("Failed to decode PNG frame: {e}"))?;
    let bytes = &buf[..info.buffer_size()];
    let width = info.width;
    let height = info.height;
    if width == 0 || height == 0 {
        return Err("Empty PNG frame dimensions".to_string());
    }

    let pixel_count = (width as usize) * (height as usize);
    let rgba = match info.color_type {
        png::ColorType::Rgba => {
            if bytes.len() < pixel_count * 4 {
                return Err("Truncated RGBA PNG frame".to_string());
            }
            bytes[..pixel_count * 4].to_vec()
        }
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for chunk in bytes.chunks_exact(3).take(pixel_count) {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for chunk in bytes.chunks_exact(2).take(pixel_count) {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &g in bytes.iter().take(pixel_count) {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        other => return Err(format!("Unsupported PNG color type: {other:?}")),
    };

    Ok(RgbaFrame {
        width,
        height,
        rgba,
    })
}

fn composite_rgba_over(dst: &mut RgbaFrame, overlay: &RgbaFrame) {
    if dst.width == 0 || dst.height == 0 || overlay.width == 0 || overlay.height == 0 {
        return;
    }
    let dw = dst.width as usize;
    let dh = dst.height as usize;
    let ow = overlay.width as usize;
    let oh = overlay.height as usize;
    if dst.rgba.len() < dw * dh * 4 || overlay.rgba.len() < ow * oh * 4 {
        return;
    }
    let same_size = dw == ow && dh == oh;
    for y in 0..dh {
        let oy = if same_size {
            y
        } else {
            ((y as u64) * (oh as u64) / (dh as u64)).min((oh - 1) as u64) as usize
        };
        let dst_row = y * dw * 4;
        let ov_row = oy * ow * 4;
        for x in 0..dw {
            let ox = if same_size {
                x
            } else {
                ((x as u64) * (ow as u64) / (dw as u64)).min((ow - 1) as u64) as usize
            };
            let s_idx = ov_row + ox * 4;
            let sa = overlay.rgba[s_idx + 3] as u32;
            if sa == 0 {
                continue;
            }
            let d_idx = dst_row + x * 4;
            if sa == 255 {
                dst.rgba[d_idx] = overlay.rgba[s_idx];
                dst.rgba[d_idx + 1] = overlay.rgba[s_idx + 1];
                dst.rgba[d_idx + 2] = overlay.rgba[s_idx + 2];
                dst.rgba[d_idx + 3] = 255;
            } else {
                let inv_a = 255 - sa;
                for c in 0..3 {
                    let s = overlay.rgba[s_idx + c] as u32;
                    let d = dst.rgba[d_idx + c] as u32;
                    dst.rgba[d_idx + c] = ((s * sa + d * inv_a + 127) / 255) as u8;
                }
                let da = dst.rgba[d_idx + 3] as u32;
                dst.rgba[d_idx + 3] = (sa + (da * inv_a + 127) / 255).min(255) as u8;
            }
        }
    }
}

#[derive(Clone)]
struct MaskRegion {
    id: String,
    kind: String, // "blur" | "cover" | "mosaic"
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    color: String,
    strength: u32,
    label: String,
    enabled: bool,
}

fn mask_to_json(m: &MaskRegion) -> Value {
    json!({
        "id": m.id,
        "kind": m.kind,
        "x": m.x,
        "y": m.y,
        "width": m.width,
        "height": m.height,
        "color": m.color,
        "strength": m.strength,
        "label": m.label,
        "enabled": m.enabled
    })
}

fn masks_to_json(masks: &[MaskRegion]) -> Vec<Value> {
    masks.iter().map(mask_to_json).collect()
}

fn active_masks_to_overlay_json(masks: &[MaskRegion]) -> Vec<Value> {
    masks.iter().filter(|m| m.enabled).map(mask_to_json).collect()
}

fn parse_mask_from_value(v: &Value, default_id: String) -> MaskRegion {
    let id = v
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .unwrap_or(default_id);
    let raw_kind = v.get("kind").and_then(Value::as_str).unwrap_or("blur");
    let kind = match raw_kind {
        "cover" | "mosaic" | "blur" => raw_kind.to_string(),
        _ => "blur".to_string(),
    };
    let x = v.get("x").and_then(Value::as_f64).unwrap_or(0.3).clamp(0.0, 0.98);
    let y = v.get("y").and_then(Value::as_f64).unwrap_or(0.3).clamp(0.0, 0.98);
    let width = v
        .get("width")
        .and_then(Value::as_f64)
        .unwrap_or(0.28)
        .clamp(0.01, 1.0 - x);
    let height = v
        .get("height")
        .and_then(Value::as_f64)
        .unwrap_or(0.18)
        .clamp(0.01, 1.0 - y);
    let color = v
        .get("color")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("#0f172a")
        .to_string();
    let strength = v
        .get("strength")
        .and_then(Value::as_u64)
        .unwrap_or(14)
        .clamp(4, 36) as u32;
    let default_label = match kind.as_str() {
        "cover" => "遮挡",
        "mosaic" => "马赛克",
        _ => "模糊",
    };
    let label = v
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_label)
        .to_string();
    let enabled = v.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    MaskRegion {
        id,
        kind,
        x,
        y,
        width,
        height,
        color,
        strength,
        label,
        enabled,
    }
}

fn parse_hex_rgb(hex: &str) -> [u8; 3] {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&clean[0..2], 16),
            u8::from_str_radix(&clean[2..4], 16),
            u8::from_str_radix(&clean[4..6], 16),
        ) {
            return [r, g, b];
        }
    }
    [15, 23, 42]
}

fn apply_cover_rect(
    frame: &mut RgbaFrame,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    rgb: [u8; 3],
) {
    let fw = frame.width as usize;
    for py in y0..y1 {
        let row = py * fw * 4;
        for px in x0..x1 {
            let idx = row + px * 4;
            frame.rgba[idx] = rgb[0];
            frame.rgba[idx + 1] = rgb[1];
            frame.rgba[idx + 2] = rgb[2];
            frame.rgba[idx + 3] = 255;
        }
    }
}

fn apply_mosaic_rect(
    frame: &mut RgbaFrame,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    block: usize,
) {
    let fw = frame.width as usize;
    let b = block.clamp(4, 48);
    let mut py = y0;
    while py < y1 {
        let bh = (y1 - py).min(b);
        let sy = (py + bh / 2).min(y1 - 1);
        let mut px = x0;
        while px < x1 {
            let bw = (x1 - px).min(b);
            let sx = (px + bw / 2).min(x1 - 1);
            let s_idx = (sy * fw + sx) * 4;
            let r = frame.rgba[s_idx];
            let g = frame.rgba[s_idx + 1];
            let bl = frame.rgba[s_idx + 2];
            for yy in py..(py + bh) {
                let row = yy * fw * 4;
                for xx in px..(px + bw) {
                    let idx = row + xx * 4;
                    frame.rgba[idx] = r;
                    frame.rgba[idx + 1] = g;
                    frame.rgba[idx + 2] = bl;
                }
            }
            px += b;
        }
        py += b;
    }
}

fn apply_box_blur_rect(
    frame: &mut RgbaFrame,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    radius: usize,
) {
    let fw = frame.width as usize;
    let rw = x1.saturating_sub(x0);
    let rh = y1.saturating_sub(y0);
    if rw < 2 || rh < 2 || radius == 0 {
        return;
    }
    let r = radius.clamp(1, 32);
    let mut buf = vec![0u8; rw * rh * 3];
    let mut tmp = vec![0u8; rw * rh * 3];
    for py in 0..rh {
        let src_row = (y0 + py) * fw * 4;
        let dst_row = py * rw * 3;
        for px in 0..rw {
            let si = src_row + (x0 + px) * 4;
            let di = dst_row + px * 3;
            buf[di] = frame.rgba[si];
            buf[di + 1] = frame.rgba[si + 1];
            buf[di + 2] = frame.rgba[si + 2];
        }
    }
    for _pass in 0..2 {
        for py in 0..rh {
            let row = py * rw * 3;
            let mut sr: u32 = 0;
            let mut sg: u32 = 0;
            let mut sb: u32 = 0;
            let mut cnt: u32 = 0;
            let init_end = r.min(rw - 1);
            for kx in 0..=init_end {
                let idx = row + kx * 3;
                sr += buf[idx] as u32;
                sg += buf[idx + 1] as u32;
                sb += buf[idx + 2] as u32;
                cnt += 1;
            }
            for px in 0..rw {
                let di = row + px * 3;
                let div = cnt.max(1);
                tmp[di] = (sr / div) as u8;
                tmp[di + 1] = (sg / div) as u8;
                tmp[di + 2] = (sb / div) as u8;
                if px + r + 1 < rw {
                    let add_idx = row + (px + r + 1) * 3;
                    sr += buf[add_idx] as u32;
                    sg += buf[add_idx + 1] as u32;
                    sb += buf[add_idx + 2] as u32;
                    cnt += 1;
                }
                if px >= r {
                    let rem_idx = row + (px - r) * 3;
                    sr -= buf[rem_idx] as u32;
                    sg -= buf[rem_idx + 1] as u32;
                    sb -= buf[rem_idx + 2] as u32;
                    cnt -= 1;
                }
            }
        }
        for px in 0..rw {
            let mut sr: u32 = 0;
            let mut sg: u32 = 0;
            let mut sb: u32 = 0;
            let mut cnt: u32 = 0;
            let init_end = r.min(rh - 1);
            for ky in 0..=init_end {
                let idx = (ky * rw + px) * 3;
                sr += tmp[idx] as u32;
                sg += tmp[idx + 1] as u32;
                sb += tmp[idx + 2] as u32;
                cnt += 1;
            }
            for py in 0..rh {
                let di = (py * rw + px) * 3;
                let div = cnt.max(1);
                buf[di] = (sr / div) as u8;
                buf[di + 1] = (sg / div) as u8;
                buf[di + 2] = (sb / div) as u8;
                if py + r + 1 < rh {
                    let add_idx = ((py + r + 1) * rw + px) * 3;
                    sr += tmp[add_idx] as u32;
                    sg += tmp[add_idx + 1] as u32;
                    sb += tmp[add_idx + 2] as u32;
                    cnt += 1;
                }
                if py >= r {
                    let rem_idx = ((py - r) * rw + px) * 3;
                    sr -= tmp[rem_idx] as u32;
                    sg -= tmp[rem_idx + 1] as u32;
                    sb -= tmp[rem_idx + 2] as u32;
                    cnt -= 1;
                }
            }
        }
    }
    for py in 0..rh {
        let dst_row = (y0 + py) * fw * 4;
        let src_row = py * rw * 3;
        for px in 0..rw {
            let di = dst_row + (x0 + px) * 4;
            let si = src_row + px * 3;
            frame.rgba[di] = buf[si];
            frame.rgba[di + 1] = buf[si + 1];
            frame.rgba[di + 2] = buf[si + 2];
        }
    }
}

fn apply_masks_to_frame(frame: &mut RgbaFrame, masks: &[MaskRegion]) {
    if masks.is_empty() || frame.width < 2 || frame.height < 2 {
        return;
    }
    let fw = frame.width as usize;
    let fh = frame.height as usize;
    if frame.rgba.len() < fw * fh * 4 {
        return;
    }
    for m in masks {
        if !m.enabled {
            continue;
        }
        let x0 = ((m.x.clamp(0.0, 1.0) * fw as f64).round() as usize).min(fw);
        let y0 = ((m.y.clamp(0.0, 1.0) * fh as f64).round() as usize).min(fh);
        let x1 = (((m.x + m.width).clamp(0.0, 1.0) * fw as f64).round() as usize).min(fw);
        let y1 = (((m.y + m.height).clamp(0.0, 1.0) * fh as f64).round() as usize).min(fh);
        if x1 <= x0 + 1 || y1 <= y0 + 1 {
            continue;
        }
        match m.kind.as_str() {
            "cover" => apply_cover_rect(frame, x0, y0, x1, y1, parse_hex_rgb(&m.color)),
            "mosaic" => apply_mosaic_rect(frame, x0, y0, x1, y1, m.strength as usize),
            _ => apply_box_blur_rect(frame, x0, y0, x1, y1, m.strength as usize),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct OverlapMatch {
    overlap: u32,
    sticky_top: u32,
    sticky_bot: u32,
    duplicate_frame: bool,
}

fn row_mad_and_texture(
    a: &RgbaFrame,
    ya: usize,
    b: &RgbaFrame,
    yb: usize,
    start_x: usize,
    end_x: usize,
    step_x: usize,
) -> (f64, f64, f64) {
    let a_stride = a.width as usize * 4;
    let b_stride = b.width as usize * 4;
    let ra = ya * a_stride;
    let rb = yb * b_stride;
    let mut sum_diff: u64 = 0;
    let mut exact_px: u64 = 0;
    let mut px_count: u64 = 0;
    let mut grad_sum: u64 = 0;
    let mut prev_luma: i32 = -1;
    let mut x = start_x;
    while x < end_x {
        let ia = ra + x * 4;
        let ib = rb + x * 4;
        if ia + 2 < a.rgba.len() && ib + 2 < b.rgba.len() {
            let dr = a.rgba[ia].abs_diff(b.rgba[ib]) as u64;
            let dg = a.rgba[ia + 1].abs_diff(b.rgba[ib + 1]) as u64;
            let db = a.rgba[ia + 2].abs_diff(b.rgba[ib + 2]) as u64;
            sum_diff += dr + dg + db;
            if dr <= 4 && dg <= 4 && db <= 4 {
                exact_px += 1;
            }
            let luma = (a.rgba[ia] as i32 * 3 + a.rgba[ia + 1] as i32 * 6 + a.rgba[ia + 2] as i32) / 10;
            if prev_luma >= 0 {
                grad_sum += (luma - prev_luma).unsigned_abs() as u64;
            }
            prev_luma = luma;
            px_count += 1;
        }
        x += step_x;
    }
    if px_count == 0 {
        return (255.0, 0.0, 0.0);
    }
    let mad = sum_diff as f64 / (px_count as f64 * 3.0);
    let exact_ratio = exact_px as f64 / px_count as f64;
    let avg_grad = grad_sum as f64 / px_count as f64;
    (mad, exact_ratio, avg_grad)
}

fn row_horizontal_gradient(frame: &RgbaFrame, y: usize, start_x: usize, end_x: usize, step_x: usize) -> f64 {
    let stride = frame.width as usize * 4;
    let row = y * stride;
    let mut grad_sum: u64 = 0;
    let mut count: u64 = 0;
    let mut prev_luma: i32 = -1;
    let mut x = start_x;
    while x < end_x {
        let off = row + x * 4;
        if off + 2 < frame.rgba.len() {
            let luma = (frame.rgba[off] as i32 * 3 + frame.rgba[off + 1] as i32 * 6 + frame.rgba[off + 2] as i32) / 10;
            if prev_luma >= 0 {
                grad_sum += (luma - prev_luma).unsigned_abs() as u64;
                count += 1;
            }
            prev_luma = luma;
        }
        x += step_x;
    }
    if count == 0 { 0.0 } else { grad_sum as f64 / count as f64 }
}

/// Pixel-accurate vertical overlap detection for scrolling screenshots.
/// - Excludes moving right-edge scrollbar pixels
/// - Detects fixed sticky headers / footers that remain stationary while content scrolls
/// - Searches up to 97% overlap at 1-pixel vertical granularity (never truncated at 72%)
/// - Verifies top candidates with dense pixel-by-pixel MAD, exact-pixel ratio, and edge/text accuracy
fn detect_vertical_overlap_detailed(
    top: &RgbaFrame,
    bottom: &RgbaFrame,
    max_overlap_ratio: f64,
) -> OverlapMatch {
    let w = top.width.min(bottom.width) as usize;
    let h_top = top.height as usize;
    let h_bot = bottom.height as usize;
    let min_h = h_top.min(h_bot);
    if w < 8 || min_h < 24 {
        return OverlapMatch {
            overlap: 0,
            sticky_top: 0,
            sticky_bot: 0,
            duplicate_frame: false,
        };
    }

    if frames_nearly_identical(top, bottom) {
        return OverlapMatch {
            overlap: min_h as u32,
            sticky_top: 0,
            sticky_bot: 0,
            duplicate_frame: true,
        };
    }

    // Exclude narrow left border and right-edge scrollbar (up to 24px) when measuring pixel similarity
    let left_margin = if w > 120 { 6 } else { 2 };
    let right_margin = if w > 120 { 24 } else { (w / 10).max(2) };
    let start_x = left_margin;
    let end_x = w.saturating_sub(right_margin).max(start_x + 4);
    let coarse_step_x = ((end_x - start_x) / 48).max(1);
    let dense_step_x = if (end_x - start_x) <= 640 { 1 } else { 2 };

    // 1. Detect fixed sticky header and fixed sticky footer rows that did not move between frames
    let max_sticky = (min_h / 3).min(240);
    let mut raw_sticky_top = 0usize;
    let mut last_textured_top = 0usize;
    while raw_sticky_top < max_sticky {
        let (mad, exact, grad) =
            row_mad_and_texture(top, raw_sticky_top, bottom, raw_sticky_top, start_x, end_x, coarse_step_x);
        if mad <= 1.8 && exact >= 0.96 {
            raw_sticky_top += 1;
            if grad >= 1.5 {
                last_textured_top = raw_sticky_top;
            }
        } else {
            break;
        }
    }
    // Only treat leading static rows as a sticky header if they contain real textured UI (not just blank margin)
    let sticky_top = if last_textured_top >= 8 { last_textured_top } else { 0 };

    let mut raw_sticky_bot = 0usize;
    let mut last_textured_bot = 0usize;
    let max_sticky_bot = max_sticky.min(min_h.saturating_sub(sticky_top + 28));
    while raw_sticky_bot < max_sticky_bot {
        let ya = h_top - 1 - raw_sticky_bot;
        let yb = h_bot - 1 - raw_sticky_bot;
        let (mad, exact, grad) =
            row_mad_and_texture(top, ya, bottom, yb, start_x, end_x, coarse_step_x);
        if mad <= 1.8 && exact >= 0.96 {
            raw_sticky_bot += 1;
            if grad >= 1.5 {
                last_textured_bot = raw_sticky_bot;
            }
        } else {
            break;
        }
    }
    let sticky_bot = if last_textured_bot >= 8 { last_textured_bot } else { 0 };

    let scroll_h_top = h_top.saturating_sub(sticky_top + sticky_bot);
    let scroll_h_bot = h_bot.saturating_sub(sticky_top + sticky_bot);
    let min_scroll_h = scroll_h_top.min(scroll_h_bot);
    if min_scroll_h < 20 {
        return OverlapMatch {
            overlap: 0,
            sticky_top: 0,
            sticky_bot: 0,
            duplicate_frame: false,
        };
    }

    // Precompute per-row horizontal texture in top scrollable region to pick informative anchor rows
    let mut top_row_grad = vec![0.0f64; scroll_h_top];
    for i in 0..scroll_h_top {
        top_row_grad[i] = row_horizontal_gradient(top, sticky_top + i, start_x, end_x, coarse_step_x);
    }

    let min_ov = 12usize.min(min_scroll_h / 2);
    // Always search up to at least 96% overlap so slow/small mouse-wheel steps are matched to the exact pixel
    let effective_max_ratio = max_overlap_ratio.max(0.96).clamp(0.5, 0.985);
    let max_ov = ((min_scroll_h as f64 * effective_max_ratio) as usize)
        .max(min_ov)
        .min(min_scroll_h.saturating_sub(2));

    let top_stride = top.width as usize * 4;
    let bot_stride = bottom.width as usize * 4;

    // 2. Fast 1px-step coarse scan across the full [min_ov ..= max_ov] range
    let coarse_eval = |ov: usize| -> (f64, f64) {
        let top_base = sticky_top + scroll_h_top - ov;
        let bot_base = sticky_top;
        let sample_rows = 14usize.min(ov);
        let mut total_diff: u64 = 0;
        let mut samples: u64 = 0;
        let mut textured_rows = 0usize;
        for r in 0..sample_rows {
            // Evenly spaced rows inside the candidate overlap band
            let mut dy = if sample_rows <= 1 {
                0
            } else {
                (r * (ov - 1)) / (sample_rows - 1)
            };
            // If this row is completely flat, nudge slightly to a nearby textured row if available
            let grad_idx = (scroll_h_top - ov) + dy;
            if top_row_grad[grad_idx] < 1.2 {
                for off in [1usize, 2, 3, 4] {
                    if dy + off < ov && top_row_grad[grad_idx + off] >= 1.5 {
                        dy += off;
                        break;
                    }
                    if dy >= off && top_row_grad[grad_idx - off] >= 1.5 {
                        dy -= off;
                        break;
                    }
                }
            }
            if top_row_grad[(scroll_h_top - ov) + dy] >= 1.2 {
                textured_rows += 1;
            }
            let ra = (top_base + dy) * top_stride;
            let rb = (bot_base + dy) * bot_stride;
            let mut x = start_x;
            while x < end_x {
                let ia = ra + x * 4;
                let ib = rb + x * 4;
                total_diff += top.rgba[ia].abs_diff(bottom.rgba[ib]) as u64
                    + top.rgba[ia + 1].abs_diff(bottom.rgba[ib + 1]) as u64
                    + top.rgba[ia + 2].abs_diff(bottom.rgba[ib + 2]) as u64;
                samples += 3;
                x += coarse_step_x;
            }
        }
        let mad = if samples == 0 {
            255.0
        } else {
            total_diff as f64 / samples as f64
        };
        let tex_frac = textured_rows as f64 / sample_rows.max(1) as f64;
        (mad, tex_frac)
    };

    // Keep top-K diverse coarse candidates (preferring low MAD; slight penalty for all-blank bands)
    let mut top_candidates: Vec<(f64, usize)> = Vec::with_capacity(24);
    for ov in min_ov..=max_ov {
        let (mad, tex_frac) = coarse_eval(ov);
        let rank_score = mad + if tex_frac < 0.15 { 6.0 } else { 0.0 };
        if top_candidates.len() < 18 {
            top_candidates.push((rank_score, ov));
            top_candidates.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        } else if rank_score < top_candidates.last().map(|x| x.0).unwrap_or(f64::MAX) {
            top_candidates.pop();
            top_candidates.push((rank_score, ov));
            top_candidates.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        }
    }

    // Expand candidate set by +/- 1px around each coarse winner to guarantee pixel-exact alignment
    let mut verify_list: Vec<usize> = Vec::with_capacity(top_candidates.len() * 3);
    for &(_, ov) in &top_candidates {
        for cand in [ov.saturating_sub(1), ov, (ov + 1).min(max_ov)] {
            if cand >= min_ov && cand <= max_ov && !verify_list.contains(&cand) {
                verify_list.push(cand);
            }
        }
    }

    // 3. Dense pixel-by-pixel verification on all shortlisted candidates
    let mut best_ov = 0usize;
    let mut best_score = f64::MAX;
    let mut best_mad = f64::MAX;
    let mut best_exact = 0.0f64;

    for ov in verify_list {
        let top_base = sticky_top + scroll_h_top - ov;
        let bot_base = sticky_top;
        let step_y = if ov <= 160 { 1 } else { (ov / 160).max(1) };

        let mut total_diff: u64 = 0;
        let mut total_px: u64 = 0;
        let mut exact_px: u64 = 0;
        let mut edge_diff: u64 = 0;
        let mut edge_px: u64 = 0;

        let mut dy = 0usize;
        while dy < ov {
            let ra = (top_base + dy) * top_stride;
            let rb = (bot_base + dy) * bot_stride;
            let mut prev_luma: i32 = -1;
            let mut x = start_x;
            while x < end_x {
                let ia = ra + x * 4;
                let ib = rb + x * 4;
                let dr = top.rgba[ia].abs_diff(bottom.rgba[ib]) as u64;
                let dg = top.rgba[ia + 1].abs_diff(bottom.rgba[ib + 1]) as u64;
                let db = top.rgba[ia + 2].abs_diff(bottom.rgba[ib + 2]) as u64;
                let dsum = dr + dg + db;
                total_diff += dsum;
                total_px += 1;
                if dr <= 4 && dg <= 4 && db <= 4 {
                    exact_px += 1;
                }
                let luma = (top.rgba[ia] as i32 * 3 + top.rgba[ia + 1] as i32 * 6 + top.rgba[ia + 2] as i32) / 10;
                if prev_luma >= 0 && (luma - prev_luma).abs() >= 8 {
                    edge_diff += dsum;
                    edge_px += 1;
                }
                prev_luma = luma;
                x += dense_step_x;
            }
            dy += step_y;
        }

        if total_px == 0 {
            continue;
        }
        let mad = total_diff as f64 / (total_px as f64 * 3.0);
        let exact_ratio = exact_px as f64 / total_px as f64;
        let edge_mad = if edge_px >= 16 {
            edge_diff as f64 / (edge_px as f64 * 3.0)
        } else {
            mad + 4.0
        };

        // Combined pixel accuracy score: strongly favors exact edge/text pixel match;
        // small tie-breaker prefers larger verified overlap on periodic/flat backgrounds.
        let coverage_bonus = (ov as f64 / min_scroll_h as f64) * 0.85;
        let score = mad + edge_mad * 0.65 - exact_ratio * 2.5 - coverage_bonus;

        let acceptable = (mad <= 10.0 && exact_ratio >= 0.85)
            || (mad <= 16.0 && exact_ratio >= 0.90 && edge_mad <= 18.0);
        if acceptable && score < best_score {
            best_score = score;
            best_ov = ov;
            best_mad = mad;
            best_exact = exact_ratio;
        }
    }

    if best_ov > 0 && best_mad <= 16.0 && best_exact >= 0.85 {
        OverlapMatch {
            overlap: best_ov as u32,
            sticky_top: sticky_top as u32,
            sticky_bot: sticky_bot as u32,
            duplicate_frame: false,
        }
    } else {
        OverlapMatch {
            overlap: 0,
            sticky_top: 0,
            sticky_bot: 0,
            duplicate_frame: false,
        }
    }
}

#[allow(dead_code)]
fn detect_vertical_overlap(top: &RgbaFrame, bottom: &RgbaFrame, max_overlap_ratio: f64) -> u32 {
    detect_vertical_overlap_detailed(top, bottom, max_overlap_ratio).overlap
}

fn frames_nearly_identical(a: &RgbaFrame, b: &RgbaFrame) -> bool {
    if a.width != b.width || a.height != b.height || a.width == 0 || a.height == 0 {
        return false;
    }
    let w = a.width as usize;
    let h = a.height as usize;
    let left_m = if w > 120 { 6 } else { 0 };
    let right_m = if w > 120 { 24 } else { 0 };
    let end_x = w.saturating_sub(right_m).max(left_m + 1);
    let step_x = ((end_x - left_m) / 48).max(1);
    let step_y = (h / 48).max(1);
    let mut sum_diff: u64 = 0;
    let mut samples: u64 = 0;
    let mut y = 0usize;
    while y < h {
        let mut x = left_m;
        let row = y * w * 4;
        while x < end_x {
            let off = row + x * 4;
            if off + 2 < a.rgba.len() && off + 2 < b.rgba.len() {
                sum_diff += a.rgba[off].abs_diff(b.rgba[off]) as u64;
                sum_diff += a.rgba[off + 1].abs_diff(b.rgba[off + 1]) as u64;
                sum_diff += a.rgba[off + 2].abs_diff(b.rgba[off + 2]) as u64;
                samples += 3;
            }
            x += step_x;
        }
        y += step_y;
    }
    if samples == 0 {
        return false;
    }
    (sum_diff as f64 / samples as f64) < 1.5
}

fn stitch_rgba_frames(
    frames: &[RgbaFrame],
    max_overlap_ratio: f64,
) -> Result<(RgbaFrame, Vec<u32>), String> {
    if frames.is_empty() {
        return Err("At least one frame is required".to_string());
    }
    let out_w = frames.iter().map(|f| f.width).min().unwrap_or(0);
    if out_w == 0 {
        return Err("Invalid frame width".to_string());
    }

    if frames.len() == 1 {
        let f0 = &frames[0];
        let mut out_rgba = vec![0u8; (out_w as usize) * (f0.height as usize) * 4];
        let src_stride = f0.width as usize * 4;
        let dst_stride = out_w as usize * 4;
        for y in 0..(f0.height as usize) {
            out_rgba[y * dst_stride..(y + 1) * dst_stride]
                .copy_from_slice(&f0.rgba[y * src_stride..y * src_stride + dst_stride]);
        }
        return Ok((
            RgbaFrame {
                width: out_w,
                height: f0.height,
                rgba: out_rgba,
            },
            Vec::new(),
        ));
    }

    // Deduplicate consecutive identical frames and compute exact pixel overlap per transition
    let mut kept_indices: Vec<usize> = vec![0];
    let mut matches: Vec<OverlapMatch> = Vec::with_capacity(frames.len().saturating_sub(1));
    let mut overlaps: Vec<u32> = Vec::with_capacity(frames.len().saturating_sub(1));

    for i in 1..frames.len() {
        let prev_idx = *kept_indices.last().unwrap();
        let m = detect_vertical_overlap_detailed(&frames[prev_idx], &frames[i], max_overlap_ratio);
        if m.duplicate_frame {
            continue;
        }
        overlaps.push(m.overlap);
        matches.push(m);
        kept_indices.push(i);
    }

    // Build exact (frame_idx, start_y, end_y) row slices with zero duplicate pixels and single header/footer
    let mut slices: Vec<(usize, usize, usize)> = Vec::with_capacity(kept_indices.len() + 1);
    let first_bot_trim = matches.first().map(|m| m.sticky_bot as usize).unwrap_or(0);
    let f0_h = frames[kept_indices[0]].height as usize;
    slices.push((kept_indices[0], 0, f0_h.saturating_sub(first_bot_trim)));

    for (k, m) in matches.iter().enumerate() {
        let f_idx = kept_indices[k + 1];
        let fh = frames[f_idx].height as usize;
        let start_y = (m.sticky_top as usize + m.overlap as usize).min(fh);
        let end_y = fh.saturating_sub(m.sticky_bot as usize).max(start_y);
        if end_y > start_y {
            slices.push((f_idx, start_y, end_y));
        }
    }

    // Append final sticky footer once at the very bottom if one was trimmed
    if let Some(last_m) = matches.last() {
        let last_bot = last_m.sticky_bot as usize;
        if last_bot > 0 {
            let last_idx = *kept_indices.last().unwrap();
            let lh = frames[last_idx].height as usize;
            slices.push((last_idx, lh.saturating_sub(last_bot), lh));
        }
    }

    let total_h: usize = slices
        .iter()
        .map(|&(_, y0, y1)| y1.saturating_sub(y0))
        .sum::<usize>()
        .min(MAX_STITCH_HEIGHT as usize)
        .max(1);

    let dst_stride = out_w as usize * 4;
    let mut out_rgba = vec![0u8; total_h * dst_stride];
    let mut cursor_y: usize = 0;

    for (f_idx, y0, y1) in slices {
        let frame = &frames[f_idx];
        let src_stride = frame.width as usize * 4;
        for src_y in y0..y1 {
            if cursor_y >= total_h {
                break;
            }
            let src_offset = src_y * src_stride;
            let dst_offset = cursor_y * dst_stride;
            if src_offset + dst_stride <= frame.rgba.len()
                && dst_offset + dst_stride <= out_rgba.len()
            {
                out_rgba[dst_offset..dst_offset + dst_stride]
                    .copy_from_slice(&frame.rgba[src_offset..src_offset + dst_stride]);
                cursor_y += 1;
            }
        }
    }

    let final_h = cursor_y.max(1) as u32;
    out_rgba.truncate((out_w as usize) * (final_h as usize) * 4);
    Ok((
        RgbaFrame {
            width: out_w,
            height: final_h,
            rgba: out_rgba,
        },
        overlaps,
    ))
}

fn stitch_png_frames(frames_raw: &[String], max_overlap_ratio: f64) -> Result<Value, String> {
    if frames_raw.is_empty() {
        return Err("At least one PNG frame is required".to_string());
    }
    let mut frames = Vec::with_capacity(frames_raw.len());
    for raw in frames_raw {
        frames.push(decode_png_data_url(raw)?);
    }
    let (stitched, overlaps) = stitch_rgba_frames(&frames, max_overlap_ratio)?;
    let data_url = encode_png_data_url(stitched.width, stitched.height, &stitched.rgba)?;

    Ok(json!({
        "ok": true,
        "dataUrl": data_url,
        "width": stitched.width,
        "height": stitched.height,
        "frameCount": frames.len(),
        "overlaps": overlaps
    }))
}

// ============================================================================
// Pure-Rust RIFF MJPEG AVI Streaming Recorder
// ============================================================================

const AVI_HEADER_BYTES: usize = 224;

struct MjpegAviWriter {
    writer: BufWriter<File>,
    width: u32,
    height: u32,
    target_fps: u32,
    index: Vec<(u32, u32)>,
    max_frame_size: u32,
    bytes_written: u64,
}

impl MjpegAviWriter {
    fn create(path: &Path, width: u32, height: u32, target_fps: u32) -> Result<Self, String> {
        let file = File::create(path)
            .map_err(|e| format!("Failed to create recording file {}: {e}", path.display()))?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        let placeholder = [0u8; AVI_HEADER_BYTES];
        writer
            .write_all(&placeholder)
            .map_err(|e| format!("Failed to reserve AVI header: {e}"))?;
        Ok(Self {
            writer,
            width,
            height,
            target_fps: target_fps.clamp(5, 60),
            index: Vec::with_capacity(1024),
            max_frame_size: 0,
            bytes_written: AVI_HEADER_BYTES as u64,
        })
    }

    fn write_frame(&mut self, jpeg: &[u8]) -> Result<(), String> {
        if jpeg.is_empty() {
            return Ok(());
        }
        let chunk_offset = (self.bytes_written.saturating_sub(220)) as u32;
        let len = jpeg.len() as u32;
        self.writer
            .write_all(b"00dc")
            .map_err(|e| format!("AVI frame write error: {e}"))?;
        self.writer
            .write_all(&len.to_le_bytes())
            .map_err(|e| format!("AVI frame size write error: {e}"))?;
        self.writer
            .write_all(jpeg)
            .map_err(|e| format!("AVI JPEG payload write error: {e}"))?;
        self.bytes_written += 8 + jpeg.len() as u64;
        if jpeg.len() % 2 == 1 {
            self.writer
                .write_all(&[0u8])
                .map_err(|e| format!("AVI pad write error: {e}"))?;
            self.bytes_written += 1;
        }
        if len > self.max_frame_size {
            self.max_frame_size = len;
        }
        self.index.push((chunk_offset, len));
        Ok(())
    }

    fn finalize(mut self, elapsed_ms: u64) -> Result<(u32, u64), String> {
        let frame_count = self.index.len() as u32;
        let movi_list_size = self.bytes_written.saturating_sub(220) as u32;

        // Write `idx1` keyframe index table so every player supports instant seeking
        let idx1_size = (self.index.len() * 16) as u32;
        self.writer
            .write_all(b"idx1")
            .map_err(|e| format!("AVI idx1 write error: {e}"))?;
        self.writer
            .write_all(&idx1_size.to_le_bytes())
            .map_err(|e| format!("AVI idx1 size error: {e}"))?;
        for &(offset, size) in &self.index {
            self.writer
                .write_all(b"00dc")
                .map_err(|e| format!("AVI idx1 entry error: {e}"))?;
            self.writer
                .write_all(&0x10u32.to_le_bytes())
                .map_err(|e| format!("AVI idx1 flag error: {e}"))?;
            self.writer
                .write_all(&offset.to_le_bytes())
                .map_err(|e| format!("AVI idx1 offset error: {e}"))?;
            self.writer
                .write_all(&size.to_le_bytes())
                .map_err(|e| format!("AVI idx1 len error: {e}"))?;
        }
        self.bytes_written += 8 + idx1_size as u64;
        self.writer
            .flush()
            .map_err(|e| format!("AVI flush error: {e}"))?;

        let riff_size = self.bytes_written.saturating_sub(8) as u32;
        // Lock AVI playback rate accurately to actual captured duration using dwScale=1000
        let (dw_scale, dw_rate, usec_per_frame) = if frame_count >= 2 && elapsed_ms >= 200 {
            let rate = ((frame_count as u64 * 1_000_000) / elapsed_ms)
                .clamp(1_000, 120_000) as u32;
            let usec = ((elapsed_ms * 1000) / frame_count as u64).clamp(8_000, 1_000_000) as u32;
            (1000u32, rate, usec)
        } else {
            let fps = self.target_fps.max(1);
            (1u32, fps, 1_000_000 / fps)
        };

        let max_bytes_per_sec = self
            .max_frame_size
            .saturating_mul(self.target_fps.max(1));

        let mut hdr = Vec::with_capacity(AVI_HEADER_BYTES);
        // RIFF header (12 bytes)
        hdr.extend_from_slice(b"RIFF");
        hdr.extend_from_slice(&riff_size.to_le_bytes());
        hdr.extend_from_slice(b"AVI ");
        // LIST hdrl (12 bytes, size = 192)
        hdr.extend_from_slice(b"LIST");
        hdr.extend_from_slice(&192u32.to_le_bytes());
        hdr.extend_from_slice(b"hdrl");
        // avih chunk (8 + 56 = 64 bytes)
        hdr.extend_from_slice(b"avih");
        hdr.extend_from_slice(&56u32.to_le_bytes());
        hdr.extend_from_slice(&usec_per_frame.to_le_bytes());
        hdr.extend_from_slice(&max_bytes_per_sec.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes()); // dwPaddingGranularity
        hdr.extend_from_slice(&0x10u32.to_le_bytes()); // AVIF_HASINDEX
        hdr.extend_from_slice(&frame_count.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes()); // dwInitialFrames
        hdr.extend_from_slice(&1u32.to_le_bytes()); // dwStreams
        hdr.extend_from_slice(&self.max_frame_size.to_le_bytes());
        hdr.extend_from_slice(&self.width.to_le_bytes());
        hdr.extend_from_slice(&self.height.to_le_bytes());
        hdr.extend_from_slice(&[0u8; 16]); // dwReserved[4]
        // LIST strl (12 bytes, size = 116)
        hdr.extend_from_slice(b"LIST");
        hdr.extend_from_slice(&116u32.to_le_bytes());
        hdr.extend_from_slice(b"strl");
        // strh chunk (8 + 56 = 64 bytes)
        hdr.extend_from_slice(b"strh");
        hdr.extend_from_slice(&56u32.to_le_bytes());
        hdr.extend_from_slice(b"vids");
        hdr.extend_from_slice(b"MJPG");
        hdr.extend_from_slice(&0u32.to_le_bytes()); // dwFlags
        hdr.extend_from_slice(&0u16.to_le_bytes()); // wPriority
        hdr.extend_from_slice(&0u16.to_le_bytes()); // wLanguage
        hdr.extend_from_slice(&0u32.to_le_bytes()); // dwInitialFrames
        hdr.extend_from_slice(&dw_scale.to_le_bytes());
        hdr.extend_from_slice(&dw_rate.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes()); // dwStart
        hdr.extend_from_slice(&frame_count.to_le_bytes());
        hdr.extend_from_slice(&self.max_frame_size.to_le_bytes());
        hdr.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // dwQuality
        hdr.extend_from_slice(&0u32.to_le_bytes()); // dwSampleSize
        hdr.extend_from_slice(&0i16.to_le_bytes()); // left
        hdr.extend_from_slice(&0i16.to_le_bytes()); // top
        hdr.extend_from_slice(&(self.width.min(i16::MAX as u32) as i16).to_le_bytes());
        hdr.extend_from_slice(&(self.height.min(i16::MAX as u32) as i16).to_le_bytes());
        // strf chunk (8 + 40 = 48 bytes)
        hdr.extend_from_slice(b"strf");
        hdr.extend_from_slice(&40u32.to_le_bytes());
        hdr.extend_from_slice(&40u32.to_le_bytes()); // biSize
        hdr.extend_from_slice(&(self.width as i32).to_le_bytes());
        hdr.extend_from_slice(&(self.height as i32).to_le_bytes());
        hdr.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
        hdr.extend_from_slice(&24u16.to_le_bytes()); // biBitCount
        hdr.extend_from_slice(b"MJPG"); // biCompression
        hdr.extend_from_slice(&(self.width.saturating_mul(self.height).saturating_mul(3)).to_le_bytes());
        hdr.extend_from_slice(&0i32.to_le_bytes());
        hdr.extend_from_slice(&0i32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        // LIST movi (12 bytes)
        hdr.extend_from_slice(b"LIST");
        hdr.extend_from_slice(&movi_list_size.to_le_bytes());
        hdr.extend_from_slice(b"movi");

        debug_assert_eq!(hdr.len(), AVI_HEADER_BYTES);

        let mut file = self
            .writer
            .into_inner()
            .map_err(|e| format!("AVI inner flush error: {e}"))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|e| format!("AVI seek error: {e}"))?;
        file.write_all(&hdr)
            .map_err(|e| format!("AVI header rewrite error: {e}"))?;
        file.flush()
            .map_err(|e| format!("AVI final flush error: {e}"))?;
        let _ = file.sync_all();

        Ok((frame_count, self.bytes_written))
    }
}

fn compute_recording_dimensions(src_w: u32, src_h: u32, resolution: &str) -> (u32, u32) {
    let (max_w, max_h) = match resolution {
        "source" => (7680u32, 4320u32),
        "1440p" => (2560u32, 1440u32),
        "720p" => (1280u32, 720u32),
        "480p" => (854u32, 480u32),
        "1080p" => (1920u32, 1080u32),
        _ => (7680u32, 4320u32),
    };
    let ratio = (max_w as f64 / src_w.max(1) as f64)
        .min(max_h as f64 / src_h.max(1) as f64)
        .min(1.0);
    let w = (((src_w as f64 * ratio).round() as u32) & !1).clamp(16, 7680);
    let h = (((src_h as f64 * ratio).round() as u32) & !1).clamp(16, 4320);
    (w, h)
}

fn rgba_to_scaled_rgb(
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst_rgb: &mut Vec<u8>,
) {
    dst_rgb.clear();
    let needed = (dst_w as usize) * (dst_h as usize) * 3;
    if dst_rgb.capacity() < needed {
        dst_rgb.reserve(needed - dst_rgb.capacity());
    }

    if src_w == dst_w && src_h == dst_h {
        for px in src_rgba.chunks_exact(4).take((src_w as usize) * (src_h as usize)) {
            dst_rgb.push(px[0]);
            dst_rgb.push(px[1]);
            dst_rgb.push(px[2]);
        }
        return;
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    // 1px odd-to-even trim: direct 1:1 crop with zero resampling or ClearType color fringing
    if sw >= dw && (sw - dw) <= 1 && sh >= dh && (sh - dh) <= 1 {
        for dy in 0..dh {
            let row_off = dy * sw * 4;
            for dx in 0..dw {
                let off = row_off + dx * 4;
                if off + 2 < src_rgba.len() {
                    dst_rgb.push(src_rgba[off]);
                    dst_rgb.push(src_rgba[off + 1]);
                    dst_rgb.push(src_rgba[off + 2]);
                } else {
                    dst_rgb.extend_from_slice(&[0, 0, 0]);
                }
            }
        }
        return;
    }

    // Smooth bilinear resampling when actually downscaling to eliminate subpixel rainbow noise
    let scale_x = sw as f64 / dw.max(1) as f64;
    let scale_y = sh as f64 / dh.max(1) as f64;
    let max_x = sw.saturating_sub(1);
    let max_y = sh.saturating_sub(1);

    for dy in 0..dh {
        let fy = ((dy as f64 + 0.5) * scale_y - 0.5).clamp(0.0, max_y as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(max_y);
        let wy = fy - y0 as f64;
        let iy = 1.0 - wy;
        let row0 = y0 * sw * 4;
        let row1 = y1 * sw * 4;
        for dx in 0..dw {
            let fx = ((dx as f64 + 0.5) * scale_x - 0.5).clamp(0.0, max_x as f64);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(max_x);
            let wx = fx - x0 as f64;
            let ix = 1.0 - wx;

            let o00 = row0 + x0 * 4;
            let o10 = row0 + x1 * 4;
            let o01 = row1 + x0 * 4;
            let o11 = row1 + x1 * 4;

            if o11 + 2 < src_rgba.len() {
                let w00 = ix * iy;
                let w10 = wx * iy;
                let w01 = ix * wy;
                let w11 = wx * wy;
                for c in 0..3 {
                    let v = src_rgba[o00 + c] as f64 * w00
                        + src_rgba[o10 + c] as f64 * w10
                        + src_rgba[o01 + c] as f64 * w01
                        + src_rgba[o11 + c] as f64 * w11;
                    dst_rgb.push(v.round().clamp(0.0, 255.0) as u8);
                }
            } else {
                dst_rgb.extend_from_slice(&[0, 0, 0]);
            }
        }
    }
}

fn encode_rgb_to_jpeg(rgb: &[u8], w: u32, h: u32, quality: u8, out: &mut Vec<u8>) -> Result<(), String> {
    out.clear();
    let mut encoder = JpegEncoder::new(out, quality);
    // 4:4:4 full chroma resolution eliminates 4:2:0 color blur on UI text, thin lines, and icons
    encoder.set_sampling_factor(JpegSamplingFactor::F_1_1);
    encoder.set_progressive(false);
    encoder.set_optimized_huffman_tables(false);
    encoder
        .encode(rgb, w as u16, h as u16, JpegColorType::Rgb)
        .map_err(|e| format!("JPEG encode error: {e}"))
}

#[derive(Clone)]
struct RecordingAnnotationLayer {
    id: String,
    label: String,
    frame: Arc<RgbaFrame>,
    data_url: String,
}

fn annotations_summary_json(list: &[RecordingAnnotationLayer]) -> Vec<Value> {
    list.iter()
        .map(|item| {
            json!({
                "id": item.id,
                "label": item.label,
                "width": item.frame.width,
                "height": item.frame.height
            })
        })
        .collect()
}

fn annotations_overlay_json(list: &[RecordingAnnotationLayer]) -> Vec<Value> {
    list.iter()
        .map(|item| {
            json!({
                "id": item.id,
                "dataUrl": item.data_url
            })
        })
        .collect()
}

struct RecordingShared {
    stop_flag: AtomicBool,
    paused_flag: AtomicBool,
    esc_requested: AtomicBool,
    countdown_done: AtomicBool,
    frame_count: AtomicU32,
    bytes_written: AtomicU64,
    elapsed_ms: AtomicU64,
    width: u32,
    height: u32,
    fps: u32,
    file_path: PathBuf,
    user_configured_dir: bool,
    region_bounds: Option<RectI32>,
    show_border: bool,
    masks: Mutex<Vec<MaskRegion>>,
    annotations: Mutex<Vec<RecordingAnnotationLayer>>,
    last_error: Mutex<Option<String>>,
}

struct ActiveRecording {
    shared: Arc<RecordingShared>,
    handle: Option<JoinHandle<Result<(u32, u64, u64), String>>>,
}

fn resolve_recording_dir(rec_dir: Option<&str>, fallback_save_dir: Option<&str>) -> (PathBuf, bool) {
    for cand in [rec_dir, fallback_save_dir].into_iter().flatten() {
        let normalized = normalize_posix_path(cand);
        if !normalized.is_empty() {
            let p = expand_tilde_path(&normalized);
            if ensure_writable_dir(&p) {
                return (p, true);
            }
        }
    }
    (get_recordings_dir(), false)
}

fn sync_recording_indicator_from_shared(obox: &OboxApi, shared: &RecordingShared) {
    if !shared.show_border {
        return;
    }
    let Some(b) = shared.region_bounds else {
        return;
    };
    let paused = shared.paused_flag.load(Ordering::Relaxed);
    let countdown_done = shared.countdown_done.load(Ordering::Relaxed);
    let status = if paused {
        "paused"
    } else if !countdown_done {
        "countdown"
    } else {
        "recording"
    };
    let masks = shared
        .masks
        .lock()
        .map(|g| active_masks_to_overlay_json(&g))
        .unwrap_or_default();
    let annotations = shared
        .annotations
        .lock()
        .map(|g| annotations_overlay_json(&g))
        .unwrap_or_default();
    let _ = obox.env.set_recording_indicator(json!({
        "active": true,
        "x": b.x,
        "y": b.y,
        "width": b.width,
        "height": b.height,
        "status": status,
        "paused": paused,
        "escHint": "Ctrl+1 暂停 · Esc 退出",
        "masks": masks,
        "annotations": annotations
    }));
}

fn sync_active_recording_indicator(obox: &OboxApi) {
    if let Ok(guard) = recording_slot().lock() {
        if let Some(rec) = guard.as_ref() {
            sync_recording_indicator_from_shared(obox, &rec.shared);
        }
    }
}

fn resolve_default_region_bounds(spec: &CaptureSpec, indicator_bounds: Option<RectI32>) -> Option<RectI32> {
    if let Some(b) = indicator_bounds {
        return Some(b);
    }
    if let Some(b) = spec.global_bounds {
        return Some(b);
    }
    if let Ok(monitors) = Monitor::all() {
        if let Some(m) = spec
            .monitor_index
            .and_then(|idx| monitors.get(idx))
            .or_else(|| monitors.first())
        {
            return Some(RectI32 {
                x: m.x().unwrap_or(0),
                y: m.y().unwrap_or(0),
                width: m.width().unwrap_or(1).max(1),
                height: m.height().unwrap_or(1).max(1),
            });
        }
    }
    None
}

fn start_native_recording(
    obox: &OboxApi,
    spec: CaptureSpec,
    resolution: &str,
    fps: u32,
    bitrate_mode: &str,
    indicator_bounds: Option<RectI32>,
    save_dir: Option<&str>,
    fallback_save_dir: Option<&str>,
    show_border: bool,
) -> Result<Value, String> {
    // Stop any previous active recording silently
    let _ = stop_native_recording_internal(obox, false);

    let initial_masks = pre_recording_masks_slot()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    // Probe one frame synchronously to verify permissions and determine exact output dimensions
    let mut first_frame = capture_spec_rgba(&spec)?;
    if !initial_masks.is_empty() {
        apply_masks_to_frame(&mut first_frame, &initial_masks);
    }

    // Preserve native 1:1 physical pixel dimensions (identical to screenshots) for region & source modes
    let (out_w, out_h) = if spec.local_bounds.is_some() || resolution == "source" || resolution.is_empty() {
        let w = (first_frame.width & !1).clamp(16, 7680);
        let h = (first_frame.height & !1).clamp(16, 4320);
        (w, h)
    } else {
        compute_recording_dimensions(first_frame.width, first_frame.height, resolution)
    };
    let target_fps = fps.clamp(5, 30);
    let jpeg_quality: u8 = match bitrate_mode {
        "ultra" => 98,
        "high" => 96,
        _ => 94,
    };

    let (dir, user_configured_dir) = resolve_recording_dir(save_dir, fallback_save_dir);
    let file_path = dir.join(format!("recording-{}.avi", now_ms()));
    let mut avi = MjpegAviWriter::create(&file_path, out_w, out_h, target_fps)?;

    let initial_annotations = pre_recording_annotations_slot()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    let rgb_scratch = Vec::with_capacity((out_w as usize) * (out_h as usize) * 3);
    let jpeg_scratch = Vec::with_capacity(256 * 1024);

    let region_bounds = resolve_default_region_bounds(&spec, indicator_bounds);
    let show_indicator = show_border && region_bounds.is_some();

    let shared = Arc::new(RecordingShared {
        stop_flag: AtomicBool::new(false),
        paused_flag: AtomicBool::new(false),
        esc_requested: AtomicBool::new(false),
        countdown_done: AtomicBool::new(false),
        frame_count: AtomicU32::new(0),
        bytes_written: AtomicU64::new(avi.bytes_written),
        elapsed_ms: AtomicU64::new(0),
        width: out_w,
        height: out_h,
        fps: target_fps,
        file_path: file_path.clone(),
        user_configured_dir,
        region_bounds,
        show_border: show_indicator,
        masks: Mutex::new(initial_masks.clone()),
        annotations: Mutex::new(initial_annotations.clone()),
        last_error: Mutex::new(None),
    });

    // Show click-through cinema 3-second countdown + border + edge badge + masks/annotations
    if show_indicator {
        if let Some(b) = region_bounds {
            let _ = obox.env.set_recording_indicator(json!({
                "active": true,
                "x": b.x,
                "y": b.y,
                "width": b.width,
                "height": b.height,
                "status": "countdown",
                "countdown": 3,
                "paused": false,
                "escHint": "Ctrl+1 暂停 · Esc 退出",
                "masks": active_masks_to_overlay_json(&initial_masks),
                "annotations": annotations_overlay_json(&initial_annotations)
            }));
        }
    }

    let worker_shared = Arc::clone(&shared);
    let handle = thread::spawn(move || {
        let frame_interval = Duration::from_micros(1_000_000 / target_fps.max(1) as u64);
        let mut active_elapsed_ms: u64 = 0;
        let mut rgb_buf = rgb_scratch;
        let mut jpg_buf = jpeg_scratch;

        // Arm Esc only after any residual key press is released; edge-detect Ctrl+1 for pause/resume
        let mut esc_armed = !is_escape_pressed();
        let mut was_ctrl_1 = is_ctrl_1_pressed();

        // Wait 3.45s so the cinema film-leader countdown ("3 -> 2 -> 1") completely disappears before Frame 0
        let countdown_start = Instant::now();
        while countdown_start.elapsed() < Duration::from_millis(3450) {
            let esc_now = is_escape_pressed();
            if !esc_now {
                esc_armed = true;
            } else if esc_armed {
                worker_shared.esc_requested.store(true, Ordering::SeqCst);
                worker_shared.stop_flag.store(true, Ordering::SeqCst);
            }
            let ctrl1_now = is_ctrl_1_pressed();
            if ctrl1_now && !was_ctrl_1 {
                let prev = worker_shared.paused_flag.load(Ordering::SeqCst);
                worker_shared.paused_flag.store(!prev, Ordering::SeqCst);
            }
            was_ctrl_1 = ctrl1_now;

            if worker_shared.stop_flag.load(Ordering::Relaxed) {
                drop(avi);
                return Ok((0, 0, 0));
            }
            thread::sleep(Duration::from_millis(35));
        }
        worker_shared.countdown_done.store(true, Ordering::SeqCst);

        let mut last_tick = Instant::now();

        while !worker_shared.stop_flag.load(Ordering::Relaxed) {
            let loop_start = Instant::now();

            let esc_now = is_escape_pressed();
            if !esc_now {
                esc_armed = true;
            } else if esc_armed {
                worker_shared.esc_requested.store(true, Ordering::SeqCst);
                worker_shared.stop_flag.store(true, Ordering::SeqCst);
                break;
            }
            let ctrl1_now = is_ctrl_1_pressed();
            if ctrl1_now && !was_ctrl_1 {
                let prev = worker_shared.paused_flag.load(Ordering::SeqCst);
                worker_shared.paused_flag.store(!prev, Ordering::SeqCst);
            }
            was_ctrl_1 = ctrl1_now;

            if worker_shared.paused_flag.load(Ordering::Relaxed) {
                last_tick = Instant::now();
                thread::sleep(Duration::from_millis(35));
                continue;
            }

            let dt = last_tick.elapsed().as_millis() as u64;
            last_tick = Instant::now();
            active_elapsed_ms = active_elapsed_ms.saturating_add(dt);
            worker_shared
                .elapsed_ms
                .store(active_elapsed_ms, Ordering::Relaxed);

            match capture_spec_rgba(&spec) {
                Ok(mut frame) => {
                    let live_masks = worker_shared
                        .masks
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    if !live_masks.is_empty() {
                        apply_masks_to_frame(&mut frame, &live_masks);
                    }
                    let live_annotations = worker_shared
                        .annotations
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    for layer in &live_annotations {
                        composite_rgba_over(&mut frame, &layer.frame);
                    }
                    rgba_to_scaled_rgb(
                        &frame.rgba,
                        frame.width,
                        frame.height,
                        out_w,
                        out_h,
                        &mut rgb_buf,
                    );
                    if encode_rgb_to_jpeg(&rgb_buf, out_w, out_h, jpeg_quality, &mut jpg_buf)
                        .is_ok()
                    {
                        if let Err(err) = avi.write_frame(&jpg_buf) {
                            if let Ok(mut g) = worker_shared.last_error.lock() {
                                *g = Some(err.clone());
                            }
                            break;
                        }
                        worker_shared.frame_count.fetch_add(1, Ordering::Relaxed);
                        worker_shared
                            .bytes_written
                            .store(avi.bytes_written, Ordering::Relaxed);
                    }
                }
                Err(err) => {
                    if let Ok(mut g) = worker_shared.last_error.lock() {
                        *g = Some(err);
                    }
                    thread::sleep(Duration::from_millis(60));
                }
            }

            let spent = loop_start.elapsed();
            if spent < frame_interval {
                thread::sleep(frame_interval - spent);
            }
        }

        if worker_shared.frame_count.load(Ordering::Relaxed) == 0 {
            drop(avi);
            return Ok((0, 0, 0));
        }

        let (frames, bytes) = avi.finalize(active_elapsed_ms.max(100))?;
        Ok((frames, bytes, active_elapsed_ms))
    });

    if let Ok(mut guard) = recording_slot().lock() {
        *guard = Some(ActiveRecording {
            shared: Arc::clone(&shared),
            handle: Some(handle),
        });
    }

    Ok(json!({
        "ok": true,
        "recording": true,
        "paused": false,
        "countingDown": true,
        "width": out_w,
        "height": out_h,
        "fps": target_fps,
        "filePath": normalize_posix_path(&file_path.to_string_lossy()),
        "masks": masks_to_json(&initial_masks),
        "annotations": annotations_summary_json(&initial_annotations)
    }))
}

fn stop_native_recording(obox: &OboxApi) -> Result<Value, String> {
    stop_native_recording_internal(obox, true)
}

fn stop_native_recording_internal(obox: &OboxApi, prompt_if_default: bool) -> Result<Value, String> {
    let _ = obox
        .env
        .set_recording_indicator(json!({ "active": false, "masks": [], "annotations": [] }));
    // Always wipe all pre-recording masks and annotations when recording ends
    if let Ok(mut pre_m) = pre_recording_masks_slot().lock() {
        pre_m.clear();
    }
    if let Ok(mut pre_a) = pre_recording_annotations_slot().lock() {
        pre_a.clear();
    }

    let active = recording_slot()
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());
    let Some(mut rec) = active else {
        return Ok(json!({
            "ok": false,
            "recording": false,
            "masks": [],
            "annotations": [],
            "error": "No active recording session"
        }));
    };
    rec.shared.stop_flag.store(true, Ordering::SeqCst);
    if let Ok(mut m) = rec.shared.masks.lock() {
        m.clear();
    }
    if let Ok(mut a) = rec.shared.annotations.lock() {
        a.clear();
    }

    let outcome = if let Some(handle) = rec.handle.take() {
        match handle.join() {
            Ok(Ok((frames, bytes, elapsed_ms))) => Ok((frames, bytes, elapsed_ms)),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("Recording thread panicked".to_string()),
        }
    } else {
        Ok((
            rec.shared.frame_count.load(Ordering::Relaxed),
            rec.shared.bytes_written.load(Ordering::Relaxed),
            rec.shared.elapsed_ms.load(Ordering::Relaxed),
        ))
    };
    let (frame_count, file_size_bytes, duration_ms) = outcome?;
    let verified_size = fs::metadata(&rec.shared.file_path)
        .map(|m| m.len())
        .unwrap_or(file_size_bytes);
    if frame_count == 0 || verified_size <= AVI_HEADER_BYTES as u64 {
        let _ = fs::remove_file(&rec.shared.file_path);
        return Ok(json!({
            "ok": true,
            "recording": false,
            "discarded": true,
            "saved": false,
            "masks": [],
            "annotations": []
        }));
    }

    let mut final_saved_path = normalize_posix_path(&rec.shared.file_path.to_string_lossy());
    if !rec.shared.user_configured_dir {
        if !prompt_if_default {
            let _ = fs::remove_file(&rec.shared.file_path);
            return Ok(json!({
                "ok": true,
                "recording": false,
                "discarded": true,
                "saved": false,
                "masks": [],
                "annotations": []
            }));
        }
        let default_name = rec
            .shared
            .file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("recording.avi")
            .to_string();
        let picked = obox.window.show_save_dialog(Some(&SaveDialogOptions {
            title: Some("保存录屏视频".to_string()),
            default_path: Some(default_name),
            filters: Some(vec![FileDialogFilter {
                name: "AVI Video (MJPEG)".to_string(),
                extensions: vec!["avi".to_string()],
            }]),
        }));
        if let Some(dest) = picked {
            let dest_norm = normalize_posix_path(&dest);
            if !dest_norm.is_empty() && fs::copy(&rec.shared.file_path, &dest_norm).is_ok() {
                let _ = fs::remove_file(&rec.shared.file_path);
                final_saved_path = normalize_posix_path(&dest_norm);
            } else {
                let _ = fs::remove_file(&rec.shared.file_path);
                return Ok(json!({
                    "ok": true,
                    "recording": false,
                    "discarded": true,
                    "saved": false,
                    "masks": [],
                    "annotations": []
                }));
            }
        } else {
            // User did not pick a save location: discard recording and remove temp file
            let _ = fs::remove_file(&rec.shared.file_path);
            return Ok(json!({
                "ok": true,
                "recording": false,
                "discarded": true,
                "saved": false,
                "masks": [],
                "annotations": []
            }));
        }
    }

    let final_posix = normalize_posix_path(&final_saved_path);
    if prompt_if_default {
        let _ = obox.window.show_notification(&ShowNotificationOptions {
            title: Some("录屏已保存".to_string()),
            body: Some(format!(
                "{}×{} · {}",
                rec.shared.width, rec.shared.height, final_posix
            )),
            tone: Some("success".to_string()),
            icon: Some("Video".to_string()),
            duration_ms: Some(3600),
            ..Default::default()
        });
    }

    Ok(json!({
        "ok": true,
        "recording": false,
        "discarded": false,
        "saved": true,
        "filePath": final_posix,
        "savedPath": final_posix,
        "internalPath": final_posix,
        "width": rec.shared.width,
        "height": rec.shared.height,
        "fps": rec.shared.fps,
        "frameCount": frame_count,
        "durationMs": duration_ms,
        "fileSizeBytes": verified_size,
        "masks": [],
        "annotations": []
    }))
}

fn current_masks_list() -> Vec<MaskRegion> {
    if let Ok(guard) = recording_slot().lock() {
        if let Some(rec) = guard.as_ref() {
            if let Ok(m) = rec.shared.masks.lock() {
                return m.clone();
            }
        }
    }
    pre_recording_masks_slot()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

fn mutate_masks<F>(obox: &OboxApi, f: F) -> Vec<MaskRegion>
where
    F: FnOnce(&mut Vec<MaskRegion>),
{
    let mut cb = Some(f);
    let mut updated = Vec::new();
    let mut applied_to_active = false;
    if let Ok(guard) = recording_slot().lock() {
        if let Some(rec) = guard.as_ref() {
            if let Ok(mut masks) = rec.shared.masks.lock() {
                if let Some(func) = cb.take() {
                    func(&mut masks);
                }
                updated = masks.clone();
                applied_to_active = true;
            }
            if applied_to_active {
                sync_recording_indicator_from_shared(obox, &rec.shared);
            }
        }
    }
    if let Ok(mut pre) = pre_recording_masks_slot().lock() {
        if applied_to_active {
            *pre = updated.clone();
        } else {
            if let Some(func) = cb.take() {
                func(&mut pre);
            }
            updated = pre.clone();
        }
    }
    updated
}

fn current_annotations_list() -> Vec<RecordingAnnotationLayer> {
    if let Ok(guard) = recording_slot().lock() {
        if let Some(rec) = guard.as_ref() {
            if let Ok(a) = rec.shared.annotations.lock() {
                return a.clone();
            }
        }
    }
    pre_recording_annotations_slot()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

fn mutate_annotations<F>(obox: &OboxApi, f: F) -> Vec<RecordingAnnotationLayer>
where
    F: FnOnce(&mut Vec<RecordingAnnotationLayer>),
{
    let mut cb = Some(f);
    let mut updated = Vec::new();
    let mut applied_to_active = false;
    if let Ok(guard) = recording_slot().lock() {
        if let Some(rec) = guard.as_ref() {
            if let Ok(mut annots) = rec.shared.annotations.lock() {
                if let Some(func) = cb.take() {
                    func(&mut annots);
                }
                updated = annots.clone();
                applied_to_active = true;
            }
            if applied_to_active {
                sync_recording_indicator_from_shared(obox, &rec.shared);
            }
        }
    }
    if let Ok(mut pre) = pre_recording_annotations_slot().lock() {
        if applied_to_active {
            *pre = updated.clone();
        } else {
            if let Some(func) = cb.take() {
                func(&mut pre);
            }
            updated = pre.clone();
        }
    }
    updated
}

fn recording_status_json() -> Value {
    let guard = match recording_slot().lock() {
        Ok(g) => g,
        Err(_) => {
            return json!({
                "ok": true,
                "recording": false,
                "masks": masks_to_json(&current_masks_list()),
                "annotations": annotations_summary_json(&current_annotations_list())
            });
        }
    };
    let Some(rec) = guard.as_ref() else {
        let pre = pre_recording_masks_slot()
            .lock()
            .map(|g| masks_to_json(&g))
            .unwrap_or_default();
        let pre_ann = pre_recording_annotations_slot()
            .lock()
            .map(|g| annotations_summary_json(&g))
            .unwrap_or_default();
        return json!({
            "ok": true,
            "recording": false,
            "masks": pre,
            "annotations": pre_ann
        });
    };
    let last_error = rec.shared.last_error.lock().ok().and_then(|g| g.clone());
    let masks = rec
        .shared
        .masks
        .lock()
        .map(|g| masks_to_json(&g))
        .unwrap_or_default();
    let annotations = rec
        .shared
        .annotations
        .lock()
        .map(|g| annotations_summary_json(&g))
        .unwrap_or_default();
    let region_json = rec.shared.region_bounds.map(|b| {
        json!({
            "x": b.x,
            "y": b.y,
            "width": b.width,
            "height": b.height
        })
    });
    json!({
        "ok": true,
        "recording": true,
        "paused": rec.shared.paused_flag.load(Ordering::Relaxed),
        "escRequested": rec.shared.esc_requested.load(Ordering::Relaxed),
        "countingDown": !rec.shared.countdown_done.load(Ordering::Relaxed),
        "frameCount": rec.shared.frame_count.load(Ordering::Relaxed),
        "bytesWritten": rec.shared.bytes_written.load(Ordering::Relaxed),
        "durationMs": rec.shared.elapsed_ms.load(Ordering::Relaxed),
        "width": rec.shared.width,
        "height": rec.shared.height,
        "fps": rec.shared.fps,
        "filePath": normalize_posix_path(&rec.shared.file_path.to_string_lossy()),
        "regionBounds": region_json,
        "masks": masks,
        "annotations": annotations,
        "error": last_error
    })
}

// ============================================================================
// Simulated Slow Auto-Scroll Engine (Up/Down Mouse Wheel + Live Stitching)
// ============================================================================

#[cfg(target_os = "windows")]
mod win_scroll {
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetCursorPos(lp_point: *mut Point) -> i32;
        fn SetCursorPos(x: i32, y: i32) -> i32;
        fn GetAsyncKeyState(v_key: i32) -> i16;
        fn mouse_event(dw_flags: u32, dx: u32, dy: u32, dw_data: i32, dw_extra_info: usize);
    }

    const MOUSEEVENTF_WHEEL: u32 = 0x0800;
    const VK_ESCAPE: i32 = 0x1B;
    const VK_CONTROL: i32 = 0x11;
    const VK_KEY_1: i32 = 0x31;
    const VK_NUMPAD1: i32 = 0x61;

    pub fn get_cursor() -> Option<(i32, i32)> {
        let mut pt = Point { x: 0, y: 0 };
        let ok = unsafe { GetCursorPos(&mut pt as *mut Point) };
        if ok != 0 { Some((pt.x, pt.y)) } else { None }
    }

    pub fn set_cursor(x: i32, y: i32) {
        unsafe {
            let _ = SetCursorPos(x, y);
        }
    }

    pub fn is_escape_down() -> bool {
        unsafe { (GetAsyncKeyState(VK_ESCAPE) as u16 & 0x8000) != 0 }
    }

    pub fn is_ctrl_1_down() -> bool {
        unsafe {
            let ctrl = (GetAsyncKeyState(VK_CONTROL) as u16 & 0x8000) != 0;
            let k1 = (GetAsyncKeyState(VK_KEY_1) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_NUMPAD1) as u16 & 0x8000) != 0;
            ctrl && k1
        }
    }

    pub fn wheel_down_at(x: i32, y: i32, ticks: i32) {
        unsafe {
            let _ = SetCursorPos(x, y);
            let step = -(ticks.abs().clamp(30, 360));
            mouse_event(MOUSEEVENTF_WHEEL, 0, 0, step, 0);
        }
    }
}

fn get_cursor_pos() -> Option<(i32, i32)> {
    #[cfg(target_os = "windows")]
    {
        return win_scroll::get_cursor();
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = std::process::Command::new("xdotool")
            .args(["getmouselocation", "--shell"])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let mut x = None;
                let mut y = None;
                for line in text.lines() {
                    if let Some(v) = line.strip_prefix("X=") {
                        x = v.trim().parse::<i32>().ok();
                    } else if let Some(v) = line.strip_prefix("Y=") {
                        y = v.trim().parse::<i32>().ok();
                    }
                }
                if let (Some(px), Some(py)) = (x, y) {
                    return Some((px, py));
                }
            }
        }
        return None;
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        None
    }
}

fn set_cursor_pos(x: i32, y: i32) {
    #[cfg(target_os = "windows")]
    {
        win_scroll::set_cursor(x, y);
    }
    #[cfg(target_os = "linux")]
    {
        let sx = x.to_string();
        let sy = y.to_string();
        let _ = std::process::Command::new("xdotool")
            .args(["mousemove", "--sync", &sx, &sy])
            .status();
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (x, y);
    }
}

fn is_escape_pressed() -> bool {
    #[cfg(target_os = "windows")]
    {
        return win_scroll::is_escape_down();
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

fn is_ctrl_1_pressed() -> bool {
    #[cfg(target_os = "windows")]
    {
        return win_scroll::is_ctrl_1_down();
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

fn compute_outside_cursor_pos(spec: &CaptureSpec) -> (i32, i32) {
    if let Ok(monitors) = Monitor::all() {
        if !monitors.is_empty() {
            let idx = pick_matching_monitor_index(&monitors, spec);
            let mon = &monitors[idx];
            let mx = mon.x().unwrap_or(0);
            let my = mon.y().unwrap_or(0);
            let mw = mon.width().unwrap_or(1920).max(1) as i32;
            let mh = mon.height().unwrap_or(1080).max(1) as i32;
            if let (Some(lb), Some(db)) = (spec.local_bounds, spec.display_bounds) {
                let rx0 = mx + ((lb.x as f64 / db.width.max(1) as f64) * mw as f64).round() as i32;
                let ry0 = my + ((lb.y as f64 / db.height.max(1) as f64) * mh as f64).round() as i32;
                let rx1 = mx + (((lb.x as f64 + lb.width as f64) / db.width.max(1) as f64) * mw as f64).round() as i32;
                let ry1 = my + (((lb.y as f64 + lb.height as f64) / db.height.max(1) as f64) * mh as f64).round() as i32;
                let mid_y = ((ry0 + ry1) / 2).clamp(my + 8, my + mh - 8);
                let mid_x = ((rx0 + rx1) / 2).clamp(mx + 8, mx + mw - 8);
                if rx1 + 32 < mx + mw {
                    return (rx1 + 32, mid_y);
                }
                if rx0 - 32 > mx {
                    return (rx0 - 32, mid_y);
                }
                if ry1 + 32 < my + mh {
                    return (mid_x, ry1 + 32);
                }
                if ry0 - 32 > my {
                    return (mid_x, ry0 - 32);
                }
            }
            return (mx + mw - 2, my + mh - 2);
        }
    }
    if let Some(gb) = spec.global_bounds {
        return ((gb.x - 40).max(0), (gb.y - 40).max(0));
    }
    (0, 0)
}

fn simulate_wheel_down(x: i32, y: i32, ticks: i32) {
    #[cfg(target_os = "windows")]
    {
        win_scroll::wheel_down_at(x, y, ticks);
    }
    #[cfg(target_os = "linux")]
    {
        let steps = ((ticks.abs() + 90) / 120).clamp(1, 3);
        let sx = x.to_string();
        let sy = y.to_string();
        let _ = std::process::Command::new("xdotool")
            .args(["mousemove", "--sync", &sx, &sy])
            .status();
        for _ in 0..steps {
            let _ = std::process::Command::new("xdotool")
                .args(["click", "5"])
                .status();
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (x, y, ticks);
    }
}

fn compute_scroll_cursor_pos(spec: &CaptureSpec) -> (i32, i32) {
    if let Ok(monitors) = Monitor::all() {
        if !monitors.is_empty() {
            let idx = pick_matching_monitor_index(&monitors, spec);
            let mon = &monitors[idx];
            let mx = mon.x().unwrap_or(0) as f64;
            let my = mon.y().unwrap_or(0) as f64;
            let mw = mon.width().unwrap_or(1920).max(1) as f64;
            let mh = mon.height().unwrap_or(1080).max(1) as f64;
            if let (Some(lb), Some(db)) = (spec.local_bounds, spec.display_bounds) {
                let rx = (lb.x as f64 + lb.width as f64 * 0.5) / db.width.max(1) as f64;
                let ry = (lb.y as f64 + lb.height as f64 * 0.5) / db.height.max(1) as f64;
                return (
                    (mx + rx * mw).round() as i32,
                    (my + ry * mh).round() as i32,
                );
            }
            return ((mx + mw * 0.5).round() as i32, (my + mh * 0.5).round() as i32);
        }
    }
    if let Some(gb) = spec.global_bounds {
        return (
            gb.x + (gb.width as i32) / 2,
            gb.y + (gb.height as i32) / 2,
        );
    }
    (400, 400)
}

#[derive(Clone)]
struct ScrollCaptureResult {
    data_url: String,
    width: u32,
    height: u32,
    frame_count: u32,
    overlaps: Vec<u32>,
}

struct ScrollShared {
    stop_flag: AtomicBool,
    running: AtomicBool,
    frame_count: AtomicU32,
    estimated_height: AtomicU32,
    stopped_reason: Mutex<String>,
    region_bounds: Option<RectI32>,
    result: Mutex<Option<ScrollCaptureResult>>,
    last_error: Mutex<Option<String>>,
}

struct ActiveScrollSession {
    shared: Arc<ScrollShared>,
    handle: Option<JoinHandle<()>>,
}

fn stop_active_scroll_session(obox: &OboxApi) -> Result<Value, String> {
    let _ = obox.env.set_recording_indicator(json!({ "active": false }));
    let active = scroll_slot()
        .lock()
        .ok()
        .and_then(|mut g| g.take());
    let Some(mut sess) = active else {
        return Ok(json!({ "ok": false, "error": "No active scroll capture session" }));
    };
    sess.shared.stop_flag.store(true, Ordering::SeqCst);
    if let Some(handle) = sess.handle.take() {
        let _ = handle.join();
    }
    let reason = sess
        .shared
        .stopped_reason
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "user".to_string());
    let err = sess
        .shared
        .last_error
        .lock()
        .ok()
        .and_then(|g| g.clone());
    let res_opt = sess
        .shared
        .result
        .lock()
        .ok()
        .and_then(|g| g.clone());
    let region_json = sess.shared.region_bounds.map(|b| {
        json!({
            "x": b.x,
            "y": b.y,
            "width": b.width,
            "height": b.height
        })
    });
    if let Some(res) = res_opt {
        Ok(json!({
            "ok": true,
            "dataUrl": res.data_url,
            "width": res.width,
            "height": res.height,
            "frameCount": res.frame_count,
            "overlaps": res.overlaps,
            "stoppedReason": reason,
            "regionBounds": region_json
        }))
    } else {
        Err(err.unwrap_or_else(|| "滚动截屏未捕获到有效画面".to_string()))
    }
}

fn start_auto_scroll_session(
    obox: &OboxApi,
    spec: CaptureSpec,
    region_bounds: Option<RectI32>,
    interval_ms: u64,
    step_ticks: i32,
    max_overlap_ratio: f64,
) -> Result<Value, String> {
    let _ = stop_active_scroll_session(obox);

    let init_w = region_bounds.map(|b| b.width).unwrap_or(800);
    let init_h = region_bounds.map(|b| b.height).unwrap_or(600);
    let (scroll_x, scroll_y) = compute_scroll_cursor_pos(&spec);
    let (park_x, park_y) = compute_outside_cursor_pos(&spec);
    let saved_cursor = get_cursor_pos();
    let interval = interval_ms.clamp(220, 2000);
    let ticks = step_ticks.clamp(40, 360);
    let max_ov = max_overlap_ratio.clamp(0.35, 0.90);

    if let Some(b) = region_bounds {
        let _ = obox.env.set_recording_indicator(json!({
            "active": true,
            "x": b.x,
            "y": b.y,
            "width": b.width,
            "height": b.height,
            "status": "scroll-countdown",
            "countdown": 3,
            "paused": false,
            "borderColor": "#38bdf8",
            "escHint": "按 Esc 退出",
            "masks": [],
            "annotations": []
        }));
    }

    let shared = Arc::new(ScrollShared {
        stop_flag: AtomicBool::new(false),
        running: AtomicBool::new(true),
        frame_count: AtomicU32::new(0),
        estimated_height: AtomicU32::new(init_h),
        stopped_reason: Mutex::new(String::new()),
        region_bounds,
        result: Mutex::new(None),
        last_error: Mutex::new(None),
    });

    let worker_shared = Arc::clone(&shared);
    let handle = thread::spawn(move || {
        // 1. Wait 3.45s so the cinema countdown ("3 -> 2 -> 1") completely disappears from screen before Frame 0
        let countdown_start = Instant::now();
        while countdown_start.elapsed() < Duration::from_millis(3450) {
            if worker_shared.stop_flag.load(Ordering::Relaxed) || is_escape_pressed() {
                worker_shared.stop_flag.store(true, Ordering::SeqCst);
                if let Ok(mut g) = worker_shared.stopped_reason.lock() {
                    *g = "esc_canceled".to_string();
                }
                if let Some((ox, oy)) = saved_cursor {
                    set_cursor_pos(ox, oy);
                }
                worker_shared.running.store(false, Ordering::SeqCst);
                return;
            }
            thread::sleep(Duration::from_millis(35));
        }

        // 2. Park cursor strictly OUTSIDE capture region before capturing Frame 0 (never capture cursor!)
        set_cursor_pos(park_x, park_y);
        thread::sleep(Duration::from_millis(45));

        let mut frames: Vec<RgbaFrame> = Vec::with_capacity(32);
        let first_frame = match capture_spec_rgba(&spec) {
            Ok(f) => f,
            Err(e) => {
                if let Ok(mut g) = worker_shared.last_error.lock() {
                    *g = Some(e);
                }
                if let Some((ox, oy)) = saved_cursor {
                    set_cursor_pos(ox, oy);
                }
                worker_shared.running.store(false, Ordering::SeqCst);
                return;
            }
        };
        let mut est_h = first_frame.height;
        frames.push(first_frame);
        worker_shared.frame_count.store(1, Ordering::Relaxed);
        worker_shared.estimated_height.store(est_h, Ordering::Relaxed);

        let mut reason = "user".to_string();

        while !worker_shared.stop_flag.load(Ordering::Relaxed) {
            if is_escape_pressed() {
                reason = "esc".to_string();
                break;
            }

            // Smooth downward mouse wheel scroll inside region, then IMMEDIATELY park cursor outside region
            let half_ticks = (ticks / 2).max(30);
            simulate_wheel_down(scroll_x, scroll_y, half_ticks);
            thread::sleep(Duration::from_millis(50));
            if worker_shared.stop_flag.load(Ordering::Relaxed) || is_escape_pressed() {
                reason = "esc".to_string();
                break;
            }
            simulate_wheel_down(scroll_x, scroll_y, ticks - half_ticks);
            set_cursor_pos(park_x, park_y);

            // Wait interval in tiny slices so Esc exits immediately
            let mut waited = 0u64;
            let mut hit_esc = false;
            while waited < interval {
                if worker_shared.stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                if is_escape_pressed() {
                    hit_esc = true;
                    break;
                }
                let step = (interval - waited).min(35);
                thread::sleep(Duration::from_millis(step));
                waited += step;
            }
            if hit_esc {
                reason = "esc".to_string();
                break;
            }
            if worker_shared.stop_flag.load(Ordering::Relaxed) {
                break;
            }

            // Ensure cursor stays outside before capture
            set_cursor_pos(park_x, park_y);
            thread::sleep(Duration::from_millis(20));

            match capture_spec_rgba(&spec) {
                Ok(next_frame) => {
                    if let Some(prev) = frames.last() {
                        if frames_nearly_identical(prev, &next_frame) {
                            // Brief settle check (120ms) in case target app had smooth-scroll lag;
                            // if still no pixel change, exit immediately!
                            thread::sleep(Duration::from_millis(120));
                            if worker_shared.stop_flag.load(Ordering::Relaxed) || is_escape_pressed() {
                                reason = "esc".to_string();
                                break;
                            }
                            match capture_spec_rgba(&spec) {
                                Ok(recheck) if !frames_nearly_identical(prev, &recheck) => {
                                    let ov = detect_vertical_overlap(prev, &recheck, max_ov);
                                    let added = recheck.height.saturating_sub(ov);
                                    est_h = est_h.saturating_add(added).min(MAX_STITCH_HEIGHT);
                                    frames.push(recheck);
                                }
                                _ => {
                                    reason = "no_change".to_string();
                                    break;
                                }
                            }
                        } else {
                            let ov = detect_vertical_overlap(prev, &next_frame, max_ov);
                            let added = next_frame.height.saturating_sub(ov);
                            est_h = est_h.saturating_add(added).min(MAX_STITCH_HEIGHT);
                            frames.push(next_frame);
                        }
                    } else {
                        frames.push(next_frame);
                    }
                    worker_shared
                        .frame_count
                        .store(frames.len() as u32, Ordering::Relaxed);
                    worker_shared
                        .estimated_height
                        .store(est_h, Ordering::Relaxed);
                    if est_h >= MAX_STITCH_HEIGHT || frames.len() >= 80 {
                        reason = "max_height".to_string();
                        break;
                    }
                }
                Err(e) => {
                    if let Ok(mut g) = worker_shared.last_error.lock() {
                        *g = Some(e);
                    }
                    reason = "error".to_string();
                    break;
                }
            }
        }

        // Restore original cursor position
        if let Some((ox, oy)) = saved_cursor {
            set_cursor_pos(ox, oy);
        }

        if let Ok(mut g) = worker_shared.stopped_reason.lock() {
            *g = reason;
        }

        match stitch_rgba_frames(&frames, max_ov) {
            Ok((stitched, overlaps)) => {
                match encode_png_data_url(stitched.width, stitched.height, &stitched.rgba) {
                    Ok(data_url) => {
                        if let Ok(mut g) = worker_shared.result.lock() {
                            *g = Some(ScrollCaptureResult {
                                data_url,
                                width: stitched.width,
                                height: stitched.height,
                                frame_count: frames.len() as u32,
                                overlaps,
                            });
                        }
                    }
                    Err(e) => {
                        if let Ok(mut g) = worker_shared.last_error.lock() {
                            *g = Some(e);
                        }
                    }
                }
            }
            Err(e) => {
                if let Ok(mut g) = worker_shared.last_error.lock() {
                    *g = Some(e);
                }
            }
        }

        worker_shared.running.store(false, Ordering::SeqCst);
    });

    if let Ok(mut guard) = scroll_slot().lock() {
        *guard = Some(ActiveScrollSession {
            shared: Arc::clone(&shared),
            handle: Some(handle),
        });
    }

    Ok(json!({
        "ok": true,
        "running": true,
        "countingDown": true,
        "width": init_w,
        "height": init_h,
        "frameCount": 0
    }))
}

fn scroll_status_json() -> Value {
    let guard = match scroll_slot().lock() {
        Ok(g) => g,
        Err(_) => return json!({ "ok": true, "active": false, "running": false }),
    };
    let Some(sess) = guard.as_ref() else {
        return json!({ "ok": true, "active": false, "running": false });
    };
    let running = sess.shared.running.load(Ordering::Relaxed);
    let frame_count = sess.shared.frame_count.load(Ordering::Relaxed);
    let estimated_height = sess.shared.estimated_height.load(Ordering::Relaxed);
    let reason = sess
        .shared
        .stopped_reason
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let has_result = sess
        .shared
        .result
        .lock()
        .map(|g| g.is_some())
        .unwrap_or(false);
    let pending_finish = !running && has_result;
    let canceled_during_countdown = !running && !has_result && reason == "esc_canceled";
    json!({
        "ok": true,
        "active": true,
        "running": running,
        "frameCount": frame_count,
        "estimatedHeight": estimated_height,
        "stoppedReason": reason,
        "hasResult": has_result,
        "pendingFinish": pending_finish,
        "canceledDuringCountdown": canceled_during_countdown
    })
}

#[allow(dead_code)]
fn build_scroll_hud_html() -> String {
    r##"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="UTF-8" />
<title>自动滚动截屏</title>
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body {
    width: 100%; height: 100%; overflow: hidden;
    background: transparent; color: #f1f5f9;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif;
    user-select: none;
  }
  .hud {
    width: 100%; height: 100%;
    display: flex; align-items: center; justify-content: space-between; gap: 10px;
    padding: 0 12px;
    border: 1px solid rgba(56,189,248,0.45);
    border-radius: 10px;
    background: linear-gradient(180deg, #171c28 0%, #11151e 100%);
    -webkit-app-region: drag;
  }
  .left { display: flex; align-items: center; gap: 8px; min-width: 0; }
  .dot {
    width: 8px; height: 8px; border-radius: 50%; background: #38bdf8; flex-shrink: 0;
    animation: pulse 1s ease-in-out infinite;
  }
  @keyframes pulse { 0%,100% { opacity: 1; transform: scale(1); } 50% { opacity: 0.45; transform: scale(0.85); } }
  .meta { font-size: 12px; font-weight: 500; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .sub { color: #94a3b8; font-family: ui-monospace, Consolas, monospace; font-size: 11px; margin-left: 4px; }
  .btn-stop {
    -webkit-app-region: no-drag;
    border: none; border-radius: 6px; padding: 6px 12px;
    background: #ef4444; color: #ffffff; font-size: 12px; font-weight: 600;
    cursor: pointer; flex-shrink: 0; transition: background 0.12s;
  }
  .btn-stop:hover { background: #dc2626; }
  .btn-stop:disabled { opacity: 0.6; cursor: default; }
</style>
</head>
<body>
  <div class="hud">
    <div class="left">
      <span class="dot" id="dot"></span>
      <span class="meta" id="statusText">自动向下滚动截屏中… <span class="sub" id="metrics">1 帧</span></span>
    </div>
    <button class="btn-stop" id="btnStop">停止并标注</button>
  </div>
  <script>
    var finishing = false;
    var pollTimer = null;

    async function execCmd(cmd, arg) {
      if (window.electronAPI && typeof window.electronAPI.executeHostCommand === 'function') {
        return window.electronAPI.executeHostCommand(cmd, arg);
      }
      if (window.obox && window.obox.commands && window.obox.commands.executeCommand) {
        return arg === undefined
          ? window.obox.commands.executeCommand(cmd)
          : window.obox.commands.executeCommand(cmd, arg);
      }
      return null;
    }

    async function finishScroll() {
      if (finishing) return;
      finishing = true;
      if (pollTimer) { clearInterval(pollTimer); pollTimer = null; }
      var btn = document.getElementById('btnStop');
      btn.disabled = true;
      btn.textContent = '拼接中…';
      document.getElementById('statusText').textContent = '正在拼接长图并打开标注蒙版…';
      try {
        await execCmd('screenshots.finishScrollAndAnnotate');
      } catch (e) {}
      window.close();
    }

    document.getElementById('btnStop').addEventListener('click', finishScroll);
    window.addEventListener('keydown', function(e) {
      if (e.key === 'Escape' || e.key === ' ' || e.key === 'Enter') {
        e.preventDefault();
        finishScroll();
      }
    });

    pollTimer = setInterval(async function() {
      if (finishing) return;
      try {
        var st = await execCmd('screenshots.scrollStatus');
        if (!st || !st.active) {
          finishScroll();
          return;
        }
        document.getElementById('metrics').textContent =
          (st.frameCount || 1) + ' 帧 · ' + (st.estimatedHeight || 0) + 'px';
        if (!st.running) {
          finishScroll();
        }
      } catch (e) {}
    }, 260);
  </script>
</body>
</html>"##.to_string()
}

// ============================================================================
// Floating Pin-to-Top & Scroll Region Mask Interactive Annotation Window
// ============================================================================

fn build_interactive_image_window_html(
    data_url: &str,
    width: u32,
    height: u32,
    is_scroll_mask: bool,
) -> String {
    let template = r##"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="UTF-8" />
<title>__TITLE__</title>
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body {
    width: 100%; height: 100%; overflow: hidden;
    background: #0d1017; color: #e2e8f0;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif;
    user-select: none;
  }
  .root {
    display: flex; flex-direction: column; width: 100%; height: 100%;
    border: 1.5px solid __BORDER_COLOR__;
    border-radius: 6px; overflow: hidden; background: #0d1017;
  }
  .top-strip {
    height: 30px; flex-shrink: 0;
    display: flex; align-items: center; justify-content: space-between; gap: 8px;
    padding: 0 8px; background: #141923; border-bottom: 1px solid rgba(255,255,255,0.1);
    -webkit-app-region: drag; font-size: 11px;
  }
  .strip-left { display: flex; align-items: center; gap: 6px; min-width: 0; }
  .strip-title { font-weight: 600; color: #f8fafc; white-space: nowrap; }
  .strip-dim { color: #94a3b8; font-family: ui-monospace, Consolas, monospace; font-size: 11px; }
  .strip-actions { display: flex; align-items: center; gap: 4px; -webkit-app-region: no-drag; }
  .sbtn {
    border: 1px solid rgba(255,255,255,0.14); background: rgba(255,255,255,0.06);
    color: #e2e8f0; font-size: 11px; padding: 2px 7px; height: 22px;
    border-radius: 4px; cursor: pointer; display: inline-flex; align-items: center; gap: 3px;
  }
  .sbtn:hover { background: rgba(255,255,255,0.14); color: #fff; }
  .sbtn.primary { background: #10b981; border-color: #10b981; color: #052e16; font-weight: 600; }
  .sbtn.primary:hover { background: #34d399; }
  .sbtn.accent { background: #38bdf8; border-color: #38bdf8; color: #082f49; font-weight: 600; }
  .sbtn.accent:hover { background: #7dd3fc; }
  .sbtn.danger:hover { background: rgba(239,68,68,0.28); border-color: rgba(239,68,68,0.5); color: #fecaca; }

  .toolbar-wrap {
    flex-shrink: 0; background: #151a24; border-bottom: 1px solid rgba(255,255,255,0.12);
    padding: 5px 8px; display: none; flex-direction: column; gap: 5px;
    -webkit-app-region: no-drag;
  }
  .toolbar-wrap.visible { display: flex; }
  .tool-row { display: flex; flex-wrap: wrap; align-items: center; gap: 3px; }
  .style-row { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; font-size: 11px; color: #cbd5e1; }
  .tbtn {
    border: 1px solid transparent; background: transparent; color: #cbd5e1;
    height: 24px; padding: 0 7px; border-radius: 4px; font-size: 11px; cursor: pointer;
    display: inline-flex; align-items: center; justify-content: center;
  }
  .tbtn:hover { background: rgba(255,255,255,0.1); color: #fff; }
  .tbtn.active { background: #38bdf8; color: #082f49; font-weight: 600; }
  .tbtn:disabled { opacity: 0.35; pointer-events: none; }
  .sep { width: 1px; height: 15px; background: rgba(255,255,255,0.15); margin: 0 2px; }
  .ctl { display: inline-flex; align-items: center; gap: 4px; }
  .color-chip {
    position: relative; width: 18px; height: 18px; border-radius: 4px;
    border: 1px solid rgba(255,255,255,0.35); overflow: hidden; cursor: pointer; display: inline-block;
  }
  .color-chip input[type="color"] {
    position: absolute; inset: 0; width: 100%; height: 100%; opacity: 0; cursor: pointer;
  }
  select, input[type="text"] {
    height: 22px; border-radius: 4px; border: 1px solid rgba(255,255,255,0.2);
    background: #0b0e14; color: #f8fafc; font-size: 11px; padding: 0 5px; outline: none;
  }
  input[type="range"] { width: 68px; accent-color: #38bdf8; cursor: pointer; }

  .viewport {
    position: relative; flex: 1; overflow: auto;
    display: flex; align-items: flex-start; justify-content: center;
    background: #0a0d13;
  }
  .viewport.pin-center { align-items: center; }
  .canvas-holder {
    position: relative; flex-shrink: 0; line-height: 0;
  }
  #mainCanvas {
    display: block; transform-origin: 0 0;
  }

  .inline-pop {
    position: fixed; z-index: 40; display: none; align-items: center; gap: 4px;
    padding: 4px 6px; border-radius: 6px;
    border: 1px solid rgba(56,189,248,0.7); background: #111622;
    box-shadow: 0 12px 30px rgba(0,0,0,0.55);
  }
  .inline-pop input { width: 180px; height: 26px; font-size: 13px; }

  .modal-bg {
    position: fixed; inset: 0; z-index: 60; display: none;
    align-items: center; justify-content: center;
    background: rgba(0,0,0,0.52);
  }
  .modal-bg.open { display: flex; }
  .modal-card {
    width: 300px; border-radius: 10px; border: 1px solid rgba(255,255,255,0.16);
    background: #161b26; padding: 14px; color: #f8fafc;
    box-shadow: 0 20px 45px rgba(0,0,0,0.6);
  }
  .modal-title { font-size: 13px; font-weight: 600; }
  .modal-desc { margin-top: 6px; font-size: 11.5px; color: #cbd5e1; line-height: 1.5; }
  .modal-actions { margin-top: 12px; display: flex; justify-content: flex-end; gap: 6px; }

  .toast {
    position: fixed; bottom: 12px; left: 50%; transform: translateX(-50%);
    z-index: 50; padding: 5px 12px; border-radius: 6px;
    background: rgba(15,23,42,0.92); border: 1px solid rgba(255,255,255,0.18);
    color: #f8fafc; font-size: 11.5px; pointer-events: none;
    opacity: 0; transition: opacity 0.16s;
  }
  .toast.show { opacity: 1; }
</style>
</head>
<body>
  <div class="root">
    <div class="top-strip">
      <div class="strip-left">
        <span class="strip-title" id="modeTitle">__HEADER_TITLE__</span>
        <span class="strip-dim">__IMG_W__×__IMG_H__</span>
        <span class="strip-dim" id="zoomBadge">100%</span>
      </div>
      <div class="strip-actions">
        <button class="sbtn" id="btnZoomOut" title="缩小">−</button>
        <button class="sbtn" id="btnZoomFit" title="自适应窗口缩放">适应</button>
        <button class="sbtn" id="btnZoom100" title="原始大小 100%">1:1</button>
        <button class="sbtn" id="btnZoomIn" title="放大">+</button>
        <button class="sbtn accent" id="btnToggleToolbar" title="右键图片也可唤出/隐藏标注工具栏">标注</button>
        <button class="sbtn" id="btnPinOut" title="置顶贴图" style="display:__PIN_BTN_DISPLAY__;">贴图</button>
        <button class="sbtn" id="btnSaveOut" title="保存图片">保存</button>
        <button class="sbtn primary" id="btnCopyOut" title="复制图片 (Ctrl+C)">复制</button>
        <button class="sbtn danger" id="btnCloseWin" title="关闭 (Esc)">×</button>
      </div>
    </div>

    <div class="toolbar-wrap __TOOLBAR_INIT_CLASS__" id="toolbarWrap">
      <div class="tool-row" id="toolButtons">
        <button class="tbtn" data-tool="rect" title="矩形">矩形</button>
        <button class="tbtn" data-tool="roundRect" title="圆角矩形">圆角</button>
        <button class="tbtn" data-tool="ellipse" title="圆形/椭圆">圆形</button>
        <button class="tbtn" data-tool="arrow" title="箭头">箭头</button>
        <button class="tbtn" data-tool="line" title="直线">直线</button>
        <button class="tbtn" data-tool="pen" title="画笔">画笔</button>
        <button class="tbtn" data-tool="highlighter" title="荧光笔">荧光</button>
        <button class="tbtn" data-tool="blur" title="模糊（不显示文字）">模糊</button>
        <button class="tbtn" data-tool="mosaic" title="马赛克">马赛克</button>
        <button class="tbtn" data-tool="cover" title="纯色遮挡">遮挡</button>
        <button class="tbtn" data-tool="step" title="标数字（自动累加）">①标号</button>
        <button class="tbtn" data-tool="text" title="文本标注">文本</button>
        <button class="tbtn" data-tool="eraser" id="btnEraserTool" title="橡皮擦（支持局部擦除形状/笔画；双击清空所有标注）">橡皮擦</button>
        <button class="tbtn" data-tool="select" title="移动/选中标注">移动</button>
        <span class="sep"></span>
        <button class="tbtn" id="btnUndo" disabled title="撤销 (Ctrl+Z)">撤销</button>
        <button class="tbtn" id="btnRedo" disabled title="重做 (Ctrl+Y)">重做</button>
        <button class="tbtn" id="btnClearAll" disabled title="清空所有标注">清空</button>
      </div>
      <div class="style-row" id="styleBar">
        <label class="ctl" id="ctlStrokeWidth">线宽
          <select id="selStrokeWidth">
            <option value="2">细 2px</option>
            <option value="4" selected>中 4px</option>
            <option value="7">粗 7px</option>
            <option value="10">特粗 10px</option>
          </select>
        </label>
        <label class="ctl" id="ctlMainColor">
          <span id="lblMainColor">颜色</span>
          <span class="color-chip" id="chipMainColor" style="background:#ef4444;">
            <input type="color" id="inpMainColor" value="#ef4444" />
          </span>
        </label>
        <label class="ctl" id="ctlShapeFill" style="display:none;">
          背景色
          <span class="color-chip" id="chipShapeFill" style="background:#38bdf8;">
            <input type="color" id="inpShapeFill" value="#38bdf8" />
          </span>
          透明度
          <input type="range" id="rngShapeOpacity" min="0" max="100" value="0" />
          <span id="lblShapeOpacity">0%</span>
        </label>
        <span class="ctl" id="ctlTextProps" style="display:none;">
          <select id="selFontFamily">
            <option value='-apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif'>系统默认</option>
            <option value='"Microsoft YaHei", "PingFang SC", sans-serif'>微软雅黑</option>
            <option value='Georgia, "Songti SC", "SimSun", serif'>衬线宋体</option>
            <option value='"KaiTi", "STKaiti", serif'>楷体</option>
            <option value='ui-monospace, SFMono-Regular, Consolas, monospace'>等宽代码</option>
          </select>
          <select id="selFontSize">
            <option value="14">14px</option>
            <option value="18">18px</option>
            <option value="22" selected>22px</option>
            <option value="28">28px</option>
            <option value="36">36px</option>
            <option value="48">48px</option>
            <option value="64">64px</option>
          </select>
          背景
          <span class="color-chip" id="chipTextBg" style="background:#0f172a;">
            <input type="color" id="inpTextBg" value="#0f172a" />
          </span>
          <input type="range" id="rngTextBgOpacity" min="0" max="100" value="0" />
          <span id="lblTextBgOpacity">0%</span>
        </span>
        <label class="ctl" id="ctlBlurStrength" style="display:none;">
          强度 <input type="range" id="rngBlurStrength" min="6" max="32" value="14" />
          <span id="lblBlurStrength">14</span>
        </label>
        <span class="ctl" id="ctlStepNext" style="display:none;">
          标号 <input type="text" id="inpStepVal" value="1" style="width:52px; text-align:center;" />
          尺寸 <input type="range" id="rngStepSize" min="20" max="80" value="32" style="width:68px;" />
          <span id="lblStepSize">32px</span>
          <button class="sbtn" id="btnStepReset">重置1</button>
        </span>
        <span class="ctl" id="ctlEraserSize" style="display:none;">
          橡皮大小 <input type="range" id="rngEraserSize" min="8" max="64" value="24" />
          <span id="lblEraserSize">24px</span>
          <span style="color:#94a3b8;">· 双击橡皮擦清空全部</span>
        </span>
      </div>
    </div>

    <div class="viewport __VIEWPORT_CLASS__" id="viewport">
      <div class="canvas-holder" id="canvasHolder">
        <canvas id="mainCanvas"></canvas>
      </div>
    </div>
  </div>

  <div class="inline-pop" id="inlinePop">
    <input type="text" id="inlineInput" placeholder="输入标注文字，回车确认" />
    <button class="sbtn primary" id="inlineOk">确定</button>
    <button class="sbtn" id="inlineCancel">取消</button>
  </div>

  <div class="modal-bg" id="clearModal">
    <div class="modal-card">
      <div class="modal-title">确认清空所有标注？</div>
      <div class="modal-desc" id="clearModalDesc">清空后可通过 Ctrl+Z 撤销恢复。</div>
      <div class="modal-actions">
        <button class="sbtn" id="btnClearCancel">取消</button>
        <button class="sbtn danger" id="btnClearConfirm" style="background:#ef4444;border-color:#ef4444;color:#fff;font-weight:600;">确认清空</button>
      </div>
    </div>
  </div>

  <div class="toast" id="toast"></div>

  <script>
  (function() {
    var IS_SCROLL_MASK = __IS_SCROLL_MASK__;
    var IMG_DATA_URL = "__DATA_URL__";
    var IMG_W = __IMG_W__;
    var IMG_H = __IMG_H__;

    var canvas = document.getElementById('mainCanvas');
    var ctx = canvas.getContext('2d');
    var viewport = document.getElementById('viewport');
    var holder = document.getElementById('canvasHolder');
    var toolbarWrap = document.getElementById('toolbarWrap');

    var baseImg = new Image();
    var baseCanvas = document.createElement('canvas');
    var annotLayer = document.createElement('canvas');

    var state = {
      zoom: 1,
      opacity: 1,
      tool: null,
      color: '#ef4444',
      coverColor: '#0f172a',
      strokeWidth: 4,
      fillColor: '#38bdf8',
      fillOpacity: 0,
      fontFamily: '-apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif',
      fontSize: 22,
      textBgColor: '#0f172a',
      textBgOpacity: 0,
      blurStrength: 14,
      eraserSize: 24,
      stepValue: '1',
      stepSize: 32,
      annotations: [],
      redoStack: [],
      draft: null,
      selectedId: null,
      dragMove: null,
      cursorPt: null,
      inlineState: null
    };

    function showToast(msg) {
      var el = document.getElementById('toast');
      el.textContent = msg;
      el.classList.add('show');
      clearTimeout(el._t);
      el._t = setTimeout(function() { el.classList.remove('show'); }, 2000);
    }

    async function execCmd(cmd, arg) {
      if (window.electronAPI && typeof window.electronAPI.executeHostCommand === 'function') {
        return window.electronAPI.executeHostCommand(cmd, arg);
      }
      if (window.obox && window.obox.commands && window.obox.commands.executeCommand) {
        return arg === undefined
          ? window.obox.commands.executeCommand(cmd)
          : window.obox.commands.executeCommand(cmd, arg);
      }
      return null;
    }

    function computeInitialZoom() {
      var vw = Math.max(120, viewport.clientWidth - 16);
      var vh = Math.max(120, viewport.clientHeight - 16);
      // Auto-scale stitched long image to fit viewport cleanly (user can zoom in/out anytime)
      return Math.min(1, vw / Math.max(1, IMG_W), vh / Math.max(1, IMG_H));
    }

    function applyZoom(z) {
      state.zoom = Math.max(0.12, Math.min(4.0, z));
      var dw = Math.max(1, Math.round(IMG_W * state.zoom));
      var dh = Math.max(1, Math.round(IMG_H * state.zoom));
      canvas.style.width = dw + 'px';
      canvas.style.height = dh + 'px';
      holder.style.width = dw + 'px';
      holder.style.height = dh + 'px';
      document.getElementById('zoomBadge').textContent = Math.round(state.zoom * 100) + '%';
      if (!IS_SCROLL_MASK) {
        viewport.classList.toggle('pin-center', dh <= viewport.clientHeight);
      }
    }

    function drawRoundRect(c, x, y, w, h, r) {
      var rx = w < 0 ? x + w : x;
      var ry = h < 0 ? y + h : y;
      var rw = Math.abs(w);
      var rh = Math.abs(h);
      var rad = Math.max(0, Math.min(r, rw / 2, rh / 2));
      c.beginPath();
      c.moveTo(rx + rad, ry);
      c.lineTo(rx + rw - rad, ry);
      c.quadraticCurveTo(rx + rw, ry, rx + rw, ry + rad);
      c.lineTo(rx + rw, ry + rh - rad);
      c.quadraticCurveTo(rx + rw, ry + rh, rx + rw - rad, ry + rh);
      c.lineTo(rx + rad, ry + rh);
      c.quadraticCurveTo(rx, ry + rh, rx, ry + rh - rad);
      c.lineTo(rx, ry + rad);
      c.quadraticCurveTo(rx, ry, rx + rad, ry);
      c.closePath();
    }

    function applyEffectRegion(targetCtx, ann) {
      var rx = Math.max(0, Math.round(Math.min(ann.x1, ann.x2)));
      var ry = Math.max(0, Math.round(Math.min(ann.y1, ann.y2)));
      var rw = Math.min(IMG_W - rx, Math.round(Math.abs(ann.x2 - ann.x1)));
      var rh = Math.min(IMG_H - ry, Math.round(Math.abs(ann.y2 - ann.y1)));
      if (rw < 2 || rh < 2) return;

      if (ann.type === 'blur') {
        targetCtx.save();
        targetCtx.beginPath();
        targetCtx.rect(rx, ry, rw, rh);
        targetCtx.clip();
        targetCtx.filter = 'blur(' + Math.max(4, Math.round((ann.strength || 14) * 0.7)) + 'px)';
        targetCtx.drawImage(baseCanvas, 0, 0);
        targetCtx.filter = 'none';
        targetCtx.restore();
      } else if (ann.type === 'mosaic') {
        var block = Math.max(6, Math.round(ann.strength || 14));
        var imgData = baseCanvas.getContext('2d').getImageData(rx, ry, rw, rh);
        var d = imgData.data;
        for (var by = 0; by < rh; by += block) {
          for (var bx = 0; bx < rw; bx += block) {
            var bw = Math.min(block, rw - bx);
            var bh = Math.min(block, rh - by);
            var rSum = 0, gSum = 0, bSum = 0, cnt = 0;
            for (var py = by; py < by + bh; py++) {
              for (var px = bx; px < bx + bw; px++) {
                var off = (py * rw + px) * 4;
                rSum += d[off]; gSum += d[off + 1]; bSum += d[off + 2]; cnt++;
              }
            }
            if (cnt > 0) {
              targetCtx.fillStyle = 'rgb(' + Math.round(rSum / cnt) + ',' + Math.round(gSum / cnt) + ',' + Math.round(bSum / cnt) + ')';
              targetCtx.fillRect(rx + bx, ry + by, bw, bh);
            }
          }
        }
      }
    }

    function drawRasterAnn(c, ann) {
      c.save();
      c.strokeStyle = ann.color;
      c.fillStyle = ann.color;
      c.lineWidth = ann.strokeWidth;
      c.lineCap = 'round';
      c.lineJoin = 'round';

      if (ann.type === 'eraser') {
        var pts = ann.points || [];
        if (pts.length > 0) {
          c.globalCompositeOperation = 'destination-out';
          c.strokeStyle = 'rgba(0,0,0,1)';
          c.fillStyle = 'rgba(0,0,0,1)';
          c.lineWidth = Math.max(4, ann.strokeWidth);
          if (pts.length === 1) {
            c.beginPath();
            c.arc(pts[0].x, pts[0].y, Math.max(2, ann.strokeWidth / 2), 0, Math.PI * 2);
            c.fill();
          } else {
            c.beginPath();
            c.moveTo(pts[0].x, pts[0].y);
            for (var i = 1; i < pts.length; i++) c.lineTo(pts[i].x, pts[i].y);
            c.stroke();
          }
        }
        c.restore();
        return;
      }

      if (ann.type === 'rect') {
        var w = ann.x2 - ann.x1, h = ann.y2 - ann.y1;
        if (ann.fillOpacity > 0 && ann.fillColor) {
          c.save();
          c.globalAlpha = ann.fillOpacity;
          c.fillStyle = ann.fillColor;
          c.fillRect(ann.x1, ann.y1, w, h);
          c.restore();
        }
        c.strokeRect(ann.x1, ann.y1, w, h);
      } else if (ann.type === 'roundRect') {
        var w2 = ann.x2 - ann.x1, h2 = ann.y2 - ann.y1;
        var rad = Math.min(24, Math.max(8, Math.min(Math.abs(w2), Math.abs(h2)) * 0.22));
        drawRoundRect(c, ann.x1, ann.y1, w2, h2, rad);
        if (ann.fillOpacity > 0 && ann.fillColor) {
          c.save();
          c.globalAlpha = ann.fillOpacity;
          c.fillStyle = ann.fillColor;
          c.fill();
          c.restore();
        }
        c.stroke();
      } else if (ann.type === 'ellipse') {
        var cx = (ann.x1 + ann.x2) / 2, cy = (ann.y1 + ann.y2) / 2;
        var rx = Math.abs(ann.x2 - ann.x1) / 2, ry = Math.abs(ann.y2 - ann.y1) / 2;
        if (rx >= 0.5 && ry >= 0.5) {
          c.beginPath();
          c.ellipse(cx, cy, rx, ry, 0, 0, Math.PI * 2);
          if (ann.fillOpacity > 0 && ann.fillColor) {
            c.save();
            c.globalAlpha = ann.fillOpacity;
            c.fillStyle = ann.fillColor;
            c.fill();
            c.restore();
          }
          c.stroke();
        }
      } else if (ann.type === 'line') {
        c.beginPath(); c.moveTo(ann.x1, ann.y1); c.lineTo(ann.x2, ann.y2); c.stroke();
      } else if (ann.type === 'arrow') {
        var head = Math.max(14, ann.strokeWidth * 4.2);
        var ang = Math.atan2(ann.y2 - ann.y1, ann.x2 - ann.x1);
        c.beginPath();
        c.moveTo(ann.x1, ann.y1);
        c.lineTo(ann.x2 - head * 0.65 * Math.cos(ang), ann.y2 - head * 0.65 * Math.sin(ang));
        c.stroke();
        c.beginPath();
        c.moveTo(ann.x2, ann.y2);
        c.lineTo(ann.x2 - head * Math.cos(ang - Math.PI / 6.5), ann.y2 - head * Math.sin(ang - Math.PI / 6.5));
        c.lineTo(ann.x2 - head * Math.cos(ang + Math.PI / 6.5), ann.y2 - head * Math.sin(ang + Math.PI / 6.5));
        c.closePath(); c.fill();
      } else if (ann.type === 'pen' || ann.type === 'highlighter') {
        var pts2 = ann.points || [];
        if (pts2.length > 1) {
          if (ann.type === 'highlighter') {
            c.globalAlpha = 0.36;
            c.lineWidth = Math.max(14, ann.strokeWidth * 4);
          }
          c.beginPath();
          c.moveTo(pts2[0].x, pts2[0].y);
          for (var j = 1; j < pts2.length; j++) c.lineTo(pts2[j].x, pts2[j].y);
          c.stroke();
        }
      } else if (ann.type === 'cover') {
        c.fillStyle = ann.color;
        c.fillRect(Math.min(ann.x1, ann.x2), Math.min(ann.y1, ann.y2), Math.abs(ann.x2 - ann.x1), Math.abs(ann.y2 - ann.y1));
      } else if (ann.type === 'step') {
        var lbl = String(ann.label || '1');
        var diam = Math.max(20, Math.min(80, Number(ann.stepSize || (ann.strokeWidth * 6 + 16) || 32)));
        var radius = diam / 2;
        var fontFam = '-apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif';
        var fz = Math.max(9, Math.round(radius * 1.12));
        c.font = '700 ' + fz + 'px ' + fontFam;
        var tw = c.measureText(lbl).width;
        var maxInner = radius * 1.52;
        if (tw > maxInner && tw > 0) {
          fz = Math.max(8, Math.floor(fz * (maxInner / tw)));
          c.font = '700 ' + fz + 'px ' + fontFam;
        }
        c.beginPath(); c.arc(ann.x1, ann.y1, radius, 0, Math.PI * 2); c.fill();
        c.lineWidth = Math.max(1.5, Math.min(3, radius * 0.11)); c.strokeStyle = '#ffffff'; c.stroke();
        c.fillStyle = '#ffffff';
        c.textAlign = 'center';
        c.textBaseline = 'alphabetic';
        var tm = c.measureText(lbl);
        var asc = typeof tm.actualBoundingBoxAscent === 'number' && tm.actualBoundingBoxAscent > 0 ? tm.actualBoundingBoxAscent : fz * 0.72;
        var desc = typeof tm.actualBoundingBoxDescent === 'number' && tm.actualBoundingBoxDescent >= 0 ? tm.actualBoundingBoxDescent : fz * 0.18;
        c.fillText(lbl, ann.x1, ann.y1 + (asc - desc) / 2);
      } else if (ann.type === 'text') {
        var fsz = ann.fontSize || 22;
        var ff = ann.fontFamily || state.fontFamily;
        c.font = '600 ' + fsz + 'px ' + ff;
        c.textAlign = 'left';
        c.textBaseline = 'alphabetic';
        var txt = ann.text || '';
        var tm2 = c.measureText(txt || 'Hg');
        var asc2 = typeof tm2.actualBoundingBoxAscent === 'number' && tm2.actualBoundingBoxAscent > 0 ? tm2.actualBoundingBoxAscent : fsz * 0.76;
        var desc2 = typeof tm2.actualBoundingBoxDescent === 'number' && tm2.actualBoundingBoxDescent >= 0 ? tm2.actualBoundingBoxDescent : fsz * 0.2;
        var textH = Math.max(fsz, asc2 + desc2);
        var px = Math.max(5, Math.round(fsz * 0.28));
        var py = Math.max(4, Math.round(fsz * 0.2));
        var boxH = textH + py * 2;
        if (ann.textBgOpacity > 0 && ann.textBgColor && txt) {
          c.save();
          c.globalAlpha = ann.textBgOpacity;
          c.fillStyle = ann.textBgColor;
          drawRoundRect(c, ann.x1 - px, ann.y1 - boxH / 2, tm2.width + px * 2, boxH, 5);
          c.fill();
          c.restore();
        }
        c.fillStyle = ann.color;
        c.fillText(txt, ann.x1, ann.y1 + (asc2 - desc2) / 2);
      }
      c.restore();
    }

    function render(forExport) {
      if (!baseCanvas.width) return;
      ctx.clearRect(0, 0, IMG_W, IMG_H);
      ctx.drawImage(baseCanvas, 0, 0);

      var all = state.draft ? state.annotations.concat([state.draft]) : state.annotations;

      // 1. Blur / Mosaic effects directly onto image pixels (no text labels!)
      for (var i = 0; i < all.length; i++) {
        if (all[i].type === 'blur' || all[i].type === 'mosaic') {
          applyEffectRegion(ctx, all[i]);
        }
      }

      // 2. Raster annotations + partial eraser strokes on dedicated offscreen layer
      var lctx = annotLayer.getContext('2d');
      lctx.clearRect(0, 0, IMG_W, IMG_H);
      for (var j = 0; j < all.length; j++) {
        if (all[j].type !== 'blur' && all[j].type !== 'mosaic') {
          drawRasterAnn(lctx, all[j]);
        }
      }
      ctx.drawImage(annotLayer, 0, 0);

      // 3. Live eraser cursor preview ring
      if (!forExport && state.tool === 'eraser' && state.cursorPt) {
        ctx.save();
        ctx.beginPath();
        ctx.arc(state.cursorPt.x, state.cursorPt.y, Math.max(3, state.eraserSize / 2), 0, Math.PI * 2);
        ctx.fillStyle = 'rgba(255,255,255,0.16)';
        ctx.fill();
        ctx.strokeStyle = 'rgba(255,255,255,0.92)';
        ctx.lineWidth = Math.max(1, 1.5 / state.zoom);
        ctx.stroke();
        ctx.restore();
      }

      document.getElementById('btnUndo').disabled = state.annotations.length === 0;
      document.getElementById('btnRedo').disabled = state.redoStack.length === 0;
      document.getElementById('btnClearAll').disabled = state.annotations.length === 0;
    }

    function advanceStep(v) {
      var t = String(v || '').trim();
      if (/^\d+$/.test(t)) return String(Number(t) + 1);
      return t || '1';
    }

    function syncStyleBar() {
      var t = state.tool;
      var isShape = t === 'rect' || t === 'roundRect' || t === 'ellipse';
      var isText = t === 'text';
      var isBlur = t === 'blur' || t === 'mosaic';
      var isEraser = t === 'eraser';
      var isStep = t === 'step';

      document.getElementById('ctlStrokeWidth').style.display = (isText || isEraser || isBlur || isStep) ? 'none' : 'inline-flex';
      document.getElementById('ctlMainColor').style.display = (isBlur || isEraser) ? 'none' : 'inline-flex';
      document.getElementById('lblMainColor').textContent = t === 'cover' ? '遮挡色' : isText ? '文字色' : '颜色';
      var mainCol = t === 'cover' ? state.coverColor : state.color;
      document.getElementById('inpMainColor').value = mainCol;
      document.getElementById('chipMainColor').style.background = mainCol;

      document.getElementById('ctlShapeFill').style.display = isShape ? 'inline-flex' : 'none';
      document.getElementById('ctlTextProps').style.display = isText ? 'inline-flex' : 'none';
      document.getElementById('ctlBlurStrength').style.display = isBlur ? 'inline-flex' : 'none';
      document.getElementById('ctlStepNext').style.display = isStep ? 'inline-flex' : 'none';
      document.getElementById('ctlEraserSize').style.display = isEraser ? 'inline-flex' : 'none';

      var btns = document.querySelectorAll('#toolButtons .tbtn[data-tool]');
      btns.forEach(function(b) {
        b.classList.toggle('active', b.getAttribute('data-tool') === t);
      });
      canvas.style.cursor = isEraser ? 'none' : isText ? 'text' : t === 'select' ? 'move' : t ? 'crosshair' : 'default';
    }

    function setTool(t) {
      state.tool = state.tool === t ? null : t;
      syncStyleBar();
      render(false);
    }

    function canvasPt(ev) {
      var rect = canvas.getBoundingClientRect();
      return {
        x: (ev.clientX - rect.left) * (IMG_W / Math.max(1, rect.width)),
        y: (ev.clientY - rect.top) * (IMG_H / Math.max(1, rect.height))
      };
    }

    function hitTest(pt) {
      for (var i = state.annotations.length - 1; i >= 0; i--) {
        var a = state.annotations[i];
        if (a.type === 'eraser') continue;
        if (a.type === 'step') {
          var sr = Math.max(10, (Number(a.stepSize || 32)) / 2) + 8;
          if (Math.hypot(pt.x - a.x1, pt.y - a.y1) <= sr) return a;
        } else if (a.type === 'text') {
          var fsz = a.fontSize || 22;
          if (pt.x >= a.x1 - 8 && pt.x <= a.x1 + Math.max(60, (a.text || '').length * fsz) && pt.y >= a.y1 - fsz * 0.85 && pt.y <= a.y1 + fsz * 0.85) return a;
        } else if (a.points && a.points.length) {
          for (var k = 0; k < a.points.length; k++) {
            if (Math.hypot(pt.x - a.points[k].x, pt.y - a.points[k].y) <= Math.max(12, a.strokeWidth + 6)) return a;
          }
        } else {
          var x0 = Math.min(a.x1, a.x2) - 8, x1 = Math.max(a.x1, a.x2) + 8;
          var y0 = Math.min(a.y1, a.y2) - 8, y1 = Math.max(a.y1, a.y2) + 8;
          if (pt.x >= x0 && pt.x <= x1 && pt.y >= y0 && pt.y <= y1) return a;
        }
      }
      return null;
    }

    function translateAnn(a, dx, dy) {
      if (a.points) {
        for (var i = 0; i < a.points.length; i++) { a.points[i].x += dx; a.points[i].y += dy; }
      } else {
        a.x1 += dx; a.y1 += dy; a.x2 += dx; a.y2 += dy;
      }
    }

    function openInline(mode, pt, screenX, screenY, initialVal, targetAnn) {
      state.inlineState = { mode: mode, pt: pt, target: targetAnn || null };
      var pop = document.getElementById('inlinePop');
      var inp = document.getElementById('inlineInput');
      pop.style.display = 'flex';
      pop.style.left = Math.max(8, Math.min(window.innerWidth - 280, Math.round(screenX))) + 'px';
      pop.style.top = Math.max(24, Math.min(window.innerHeight - 28, Math.round(screenY))) + 'px';
      pop.style.transform = 'translateY(-50%)';
      inp.value = initialVal || '';
      inp.placeholder = mode === 'edit-step' ? '输入标号或文字' : '输入标注文字，回车确认';
      inp.focus();
      inp.select();
    }

    function commitInline() {
      var st = state.inlineState;
      document.getElementById('inlinePop').style.display = 'none';
      state.inlineState = null;
      if (!st) return;
      var val = document.getElementById('inlineInput').value.trim();
      if (!val) return;
      if (st.mode === 'new-text') {
        state.annotations.push({
          id: 'a-' + Date.now(),
          type: 'text',
          color: state.color,
          strokeWidth: state.strokeWidth,
          x1: st.pt.x, y1: st.pt.y, x2: st.pt.x, y2: st.pt.y,
          text: val,
          fontFamily: state.fontFamily,
          fontSize: state.fontSize,
          textBgColor: state.textBgColor,
          textBgOpacity: state.textBgOpacity
        });
        state.redoStack = [];
      } else if (st.mode === 'edit-text' && st.target) {
        st.target.text = val;
        state.redoStack = [];
      } else if (st.mode === 'edit-step' && st.target) {
        st.target.label = val;
        state.redoStack = [];
      }
      render(false);
    }

    function openClearConfirm() {
      if (state.annotations.length === 0) return;
      document.getElementById('clearModalDesc').textContent =
        '当前共有 ' + state.annotations.length + ' 项标注，清空后可通过 Ctrl+Z 撤销恢复。';
      document.getElementById('clearModal').classList.add('open');
    }

    function flattenPng() {
      render(true);
      var out = canvas.toDataURL('image/png');
      render(false);
      return out;
    }

    // Wire toolbar controls
    document.querySelectorAll('#toolButtons .tbtn[data-tool]').forEach(function(btn) {
      btn.addEventListener('click', function() {
        setTool(btn.getAttribute('data-tool'));
      });
    });
    document.getElementById('btnEraserTool').addEventListener('dblclick', function(e) {
      e.stopPropagation();
      openClearConfirm();
    });
    document.getElementById('btnUndo').addEventListener('click', function() {
      if (state.annotations.length === 0) return;
      state.redoStack.push(state.annotations.slice());
      state.annotations.pop();
      render(false);
    });
    document.getElementById('btnRedo').addEventListener('click', function() {
      if (state.redoStack.length === 0) return;
      state.annotations = state.redoStack.pop();
      render(false);
    });
    document.getElementById('btnClearAll').addEventListener('click', openClearConfirm);
    document.getElementById('btnClearCancel').addEventListener('click', function() {
      document.getElementById('clearModal').classList.remove('open');
    });
    document.getElementById('btnClearConfirm').addEventListener('click', function() {
      state.redoStack.push(state.annotations.slice());
      state.annotations = [];
      state.stepValue = '1';
      document.getElementById('inpStepVal').value = '1';
      document.getElementById('clearModal').classList.remove('open');
      render(false);
    });

    document.getElementById('selStrokeWidth').addEventListener('change', function(e) {
      state.strokeWidth = Number(e.target.value) || 4;
    });
    document.getElementById('inpMainColor').addEventListener('input', function(e) {
      var v = e.target.value;
      if (state.tool === 'cover') state.coverColor = v;
      else state.color = v;
      document.getElementById('chipMainColor').style.background = v;
    });
    document.getElementById('inpShapeFill').addEventListener('input', function(e) {
      state.fillColor = e.target.value;
      document.getElementById('chipShapeFill').style.background = e.target.value;
      if (state.fillOpacity === 0) {
        state.fillOpacity = 0.35;
        document.getElementById('rngShapeOpacity').value = '35';
        document.getElementById('lblShapeOpacity').textContent = '35%';
      }
    });
    document.getElementById('rngShapeOpacity').addEventListener('input', function(e) {
      var pct = Number(e.target.value) || 0;
      state.fillOpacity = pct / 100;
      document.getElementById('lblShapeOpacity').textContent = pct + '%';
    });
    document.getElementById('selFontFamily').addEventListener('change', function(e) {
      state.fontFamily = e.target.value;
    });
    document.getElementById('selFontSize').addEventListener('change', function(e) {
      state.fontSize = Number(e.target.value) || 22;
    });
    document.getElementById('inpTextBg').addEventListener('input', function(e) {
      state.textBgColor = e.target.value;
      document.getElementById('chipTextBg').style.background = e.target.value;
      if (state.textBgOpacity === 0) {
        state.textBgOpacity = 0.75;
        document.getElementById('rngTextBgOpacity').value = '75';
        document.getElementById('lblTextBgOpacity').textContent = '75%';
      }
    });
    document.getElementById('rngTextBgOpacity').addEventListener('input', function(e) {
      var pct = Number(e.target.value) || 0;
      state.textBgOpacity = pct / 100;
      document.getElementById('lblTextBgOpacity').textContent = pct + '%';
    });
    document.getElementById('rngBlurStrength').addEventListener('input', function(e) {
      state.blurStrength = Number(e.target.value) || 14;
      document.getElementById('lblBlurStrength').textContent = String(state.blurStrength);
    });
    document.getElementById('inpStepVal').addEventListener('input', function(e) {
      state.stepValue = e.target.value;
    });
    document.getElementById('rngStepSize').addEventListener('input', function(e) {
      state.stepSize = Math.max(20, Math.min(80, Number(e.target.value) || 32));
      document.getElementById('lblStepSize').textContent = state.stepSize + 'px';
    });
    document.getElementById('btnStepReset').addEventListener('click', function() {
      state.stepValue = '1';
      document.getElementById('inpStepVal').value = '1';
    });
    document.getElementById('rngEraserSize').addEventListener('input', function(e) {
      state.eraserSize = Number(e.target.value) || 24;
      document.getElementById('lblEraserSize').textContent = state.eraserSize + 'px';
    });

    document.getElementById('inlineOk').addEventListener('click', commitInline);
    document.getElementById('inlineCancel').addEventListener('click', function() {
      document.getElementById('inlinePop').style.display = 'none';
      state.inlineState = null;
    });
    document.getElementById('inlineInput').addEventListener('keydown', function(e) {
      e.stopPropagation();
      if (e.key === 'Enter') { e.preventDefault(); commitInline(); }
      if (e.key === 'Escape') { e.preventDefault(); document.getElementById('inlinePop').style.display = 'none'; state.inlineState = null; }
    });

    // Zoom & Toolbar toggle & Actions
    document.getElementById('btnZoomOut').addEventListener('click', function() { applyZoom(state.zoom * 0.85); });
    document.getElementById('btnZoomIn').addEventListener('click', function() { applyZoom(state.zoom * 1.18); });
    document.getElementById('btnZoomFit').addEventListener('click', function() { applyZoom(computeInitialZoom()); });
    document.getElementById('btnZoom100').addEventListener('click', function() { applyZoom(1); });
    document.getElementById('btnToggleToolbar').addEventListener('click', function() {
      toolbarWrap.classList.toggle('visible');
    });
    document.getElementById('btnCloseWin').addEventListener('click', function() {
      if (window.electronAPI && window.electronAPI.close) window.electronAPI.close();
      else window.close();
    });

    document.getElementById('btnCopyOut').addEventListener('click', async function() {
      var png = flattenPng();
      if (window.electronAPI && window.electronAPI.writeClipboardImage) {
        await window.electronAPI.writeClipboardImage(png);
        showToast('已复制到剪贴板');
        return;
      }
      if (window.obox && window.obox.env && window.obox.env.clipboard && window.obox.env.clipboard.writeImage) {
        await window.obox.env.clipboard.writeImage(png);
        showToast('已复制到剪贴板');
      }
    });
    document.getElementById('btnSaveOut').addEventListener('click', async function() {
      var png = flattenPng();
      if (window.electronAPI && window.electronAPI.showSaveDialog && window.electronAPI.fsWriteBase64File) {
        var dlg = await window.electronAPI.showSaveDialog({
          title: '保存截图',
          defaultPath: (IS_SCROLL_MASK ? 'scroll-' : 'pin-') + Date.now() + '.png',
          filters: [{ name: 'PNG Image', extensions: ['png'] }]
        });
        if (dlg && !dlg.canceled && dlg.filePath) {
          var b64 = png.replace(/^data:image\/[a-zA-Z0-9+.-]+;base64,/, '');
          await window.electronAPI.fsWriteBase64File(dlg.filePath, b64);
          showToast('已保存: ' + dlg.filePath);
        }
        return;
      }
      var res = await execCmd('screenshots.saveDataUrl', {
        dataUrl: png,
        prefix: IS_SCROLL_MASK ? 'scroll' : 'pin'
      });
      if (res && res.ok) showToast('已保存: ' + (res.filePath || ''));
    });
    document.getElementById('btnPinOut').addEventListener('click', async function() {
      var png = flattenPng();
      await execCmd('screenshots.pinImage', {
        dataUrl: png,
        width: IMG_W,
        height: IMG_H
      });
      showToast('已生成置顶贴图');
      if (IS_SCROLL_MASK) window.close();
    });

    // Right-click anywhere on canvas/viewport toggles annotation toolbar (Pin mode requirement!)
    viewport.addEventListener('contextmenu', function(e) {
      e.preventDefault();
      toolbarWrap.classList.toggle('visible');
      if (toolbarWrap.classList.contains('visible') && !state.tool) {
        setTool('rect');
      }
    });

    // Mouse wheel:
    // - In Pin mode: smooth zoom (Alt+Wheel adjusts opacity; Shift+Wheel scrolls vertically if zoomed)
    // - In Scroll Mask mode: natural vertical scroll (Ctrl+Wheel zooms!)
    viewport.addEventListener('wheel', function(e) {
      if (e.altKey) {
        e.preventDefault();
        state.opacity = Math.max(0.25, Math.min(1, state.opacity + (e.deltaY < 0 ? 0.08 : -0.08)));
        canvas.style.opacity = String(state.opacity);
        return;
      }
      if (!IS_SCROLL_MASK && !e.shiftKey) {
        e.preventDefault();
        var factor = e.deltaY < 0 ? 1.1 : 0.9;
        applyZoom(state.zoom * factor);
      } else if (IS_SCROLL_MASK && (e.ctrlKey || e.metaKey)) {
        e.preventDefault();
        var factor2 = e.deltaY < 0 ? 1.1 : 0.9;
        applyZoom(state.zoom * factor2);
      }
    }, { passive: false });

    // Canvas drawing & annotation interaction
    canvas.addEventListener('mousedown', function(ev) {
      if (ev.button !== 0) return;
      if (state.inlineState) commitInline();
      if (!state.tool) return;

      var pt = canvasPt(ev);
      if (state.tool === 'select') {
        var hit = hitTest(pt);
        if (hit) {
          state.selectedId = hit.id;
          state.dragMove = { target: hit, last: pt };
        } else {
          state.selectedId = null;
        }
        return;
      }
      if (state.tool === 'step') {
        var lbl = (state.stepValue || '1').trim() || '1';
        state.annotations.push({
          id: 'a-' + Date.now(),
          type: 'step',
          color: state.color,
          strokeWidth: state.strokeWidth,
          stepSize: state.stepSize,
          x1: pt.x, y1: pt.y, x2: pt.x, y2: pt.y,
          label: lbl
        });
        state.redoStack = [];
        state.stepValue = advanceStep(lbl);
        document.getElementById('inpStepVal').value = state.stepValue;
        render(false);
        return;
      }
      if (state.tool === 'text') {
        openInline('new-text', pt, ev.clientX, ev.clientY, '', null);
        return;
      }

      var isShape = state.tool === 'rect' || state.tool === 'roundRect' || state.tool === 'ellipse';
      var isFree = state.tool === 'pen' || state.tool === 'highlighter' || state.tool === 'eraser';
      state.draft = {
        id: 'a-' + Date.now(),
        type: state.tool,
        color: state.tool === 'cover' ? state.coverColor : state.color,
        strokeWidth: state.tool === 'eraser' ? state.eraserSize : state.strokeWidth,
        x1: pt.x, y1: pt.y, x2: pt.x, y2: pt.y,
        points: isFree ? [pt] : null,
        fillColor: isShape ? state.fillColor : null,
        fillOpacity: isShape ? state.fillOpacity : 0,
        strength: (state.tool === 'blur' || state.tool === 'mosaic') ? state.blurStrength : 0
      };
      render(false);
    });

    canvas.addEventListener('mousemove', function(ev) {
      var pt = canvasPt(ev);
      state.cursorPt = pt;
      if (state.dragMove) {
        var dx = pt.x - state.dragMove.last.x;
        var dy = pt.y - state.dragMove.last.y;
        state.dragMove.last = pt;
        translateAnn(state.dragMove.target, dx, dy);
        render(false);
        return;
      }
      if (state.draft) {
        var d = state.draft;
        if (d.points) {
          d.points.push(pt);
        } else {
          d.x2 = pt.x;
          d.y2 = pt.y;
        }
        render(false);
        return;
      }
      if (state.tool === 'eraser') {
        render(false);
      }
    });

    canvas.addEventListener('mouseleave', function() {
      state.cursorPt = null;
      if (state.tool === 'eraser') render(false);
    });

    window.addEventListener('mouseup', function() {
      if (state.dragMove) {
        state.dragMove = null;
        return;
      }
      if (state.draft) {
        var d = state.draft;
        state.draft = null;
        var ok = d.type === 'eraser'
          ? (d.points && d.points.length >= 1)
          : d.points
            ? d.points.length >= 2
            : Math.hypot(d.x2 - d.x1, d.y2 - d.y1) >= 4;
        if (ok) {
          state.annotations.push(d);
          state.redoStack = [];
        }
        render(false);
      }
    });

    canvas.addEventListener('dblclick', function(ev) {
      var pt = canvasPt(ev);
      var hit = hitTest(pt);
      if (hit && (hit.type === 'text' || hit.type === 'step')) {
        openInline(
          hit.type === 'step' ? 'edit-step' : 'edit-text',
          pt,
          ev.clientX,
          ev.clientY,
          hit.type === 'step' ? hit.label : hit.text,
          hit
        );
      }
    });

    window.addEventListener('keydown', function(e) {
      if (document.activeElement && (document.activeElement.tagName === 'INPUT' || document.activeElement.tagName === 'SELECT')) {
        return;
      }
      if (e.key === 'Escape') {
        if (document.getElementById('clearModal').classList.contains('open')) {
          document.getElementById('clearModal').classList.remove('open');
        } else if (state.tool) {
          state.tool = null;
          syncStyleBar();
        } else {
          window.close();
        }
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'z') {
        e.preventDefault();
        if (e.shiftKey) document.getElementById('btnRedo').click();
        else document.getElementById('btnUndo').click();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'y') {
        e.preventDefault();
        document.getElementById('btnRedo').click();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'c') {
        e.preventDefault();
        document.getElementById('btnCopyOut').click();
      }
    });

    baseImg.onload = function() {
      IMG_W = baseImg.naturalWidth || IMG_W;
      IMG_H = baseImg.naturalHeight || IMG_H;
      canvas.width = IMG_W;
      canvas.height = IMG_H;
      baseCanvas.width = IMG_W;
      baseCanvas.height = IMG_H;
      annotLayer.width = IMG_W;
      annotLayer.height = IMG_H;
      baseCanvas.getContext('2d').drawImage(baseImg, 0, 0);
      applyZoom(computeInitialZoom());
      if (IS_SCROLL_MASK) {
        setTool('rect');
      } else {
        syncStyleBar();
      }
      render(false);
    };
    baseImg.src = IMG_DATA_URL;
  })();
  </script>
</body>
</html>"##;

    let title = if is_scroll_mask {
        format!("滚动截屏标注 ({width}×{height})")
    } else {
        format!("贴图置顶 ({width}×{height})")
    };
    let header_title = if is_scroll_mask {
        "滚动长图 · 蒙版标注（滚轮上下浏览）"
    } else {
        "置顶贴图（滚轮缩放 · 右键标注）"
    };
    template
        .replace("__TITLE__", &title)
        .replace("__HEADER_TITLE__", header_title)
        .replace("__BORDER_COLOR__", if is_scroll_mask { "rgba(56,189,248,0.85)" } else { "rgba(255,255,255,0.2)" })
        .replace("__PIN_BTN_DISPLAY__", if is_scroll_mask { "inline-flex" } else { "none" })
        .replace("__TOOLBAR_INIT_CLASS__", if is_scroll_mask { "visible" } else { "" })
        .replace("__VIEWPORT_CLASS__", if is_scroll_mask { "" } else { "pin-center" })
        .replace("__IS_SCROLL_MASK__", if is_scroll_mask { "true" } else { "false" })
        .replace("__DATA_URL__", data_url)
        .replace("__IMG_W__", &width.to_string())
        .replace("__IMG_H__", &height.to_string())
}

fn build_pin_window_html(
    data_url: &str,
    width: u32,
    height: u32,
    init_w: u32,
    init_h: u32,
) -> String {
    let template = r##"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="UTF-8" />
<title>贴图</title>
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body {
    width: 100%; height: 100%; overflow: hidden;
    background: transparent !important;
    color: #f8fafc;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif;
    user-select: none;
  }
  .stage {
    position: fixed;
    inset: 0;
    background: transparent;
    overflow: hidden;
  }
  .pin-box {
    position: absolute;
    left: 0;
    top: 0;
    background: transparent;
    line-height: 0;
    cursor: grab;
  }
  .pin-box.dragging { cursor: grabbing; }
  .pin-box.annotating { cursor: crosshair; }
  .pin-box.tool-select { cursor: default; }
  .pin-box.tool-eraser { cursor: none; }
  #mainCanvas {
    display: block;
    width: 100%;
    height: 100%;
    background: transparent;
  }
  /* Floating screenshot-style toolbar (identical aesthetic to fullscreen capture overlay) */
  .float-toolbar {
    position: fixed;
    z-index: 40;
    display: none;
    flex-direction: column;
    align-items: flex-start;
    gap: 6px;
    pointer-events: auto;
  }
  .float-toolbar.visible { display: flex; }
  .tb-row {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 2px;
    padding: 4px 6px;
    border-radius: 8px;
    border: 1px solid rgba(255, 255, 255, 0.15);
    background: rgba(21, 25, 34, 0.96);
    color: #f8fafc;
    box-shadow: 0 12px 32px rgba(0, 0, 0, 0.55);
    backdrop-filter: blur(12px);
  }
  .tb-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 28px;
    height: 28px;
    border: none;
    border-radius: 6px;
    background: transparent;
    color: #e2e8f0;
    cursor: pointer;
    transition: background 0.12s, color 0.12s;
    padding: 0;
    flex-shrink: 0;
  }
  .tb-btn:hover { background: rgba(255, 255, 255, 0.12); color: #ffffff; }
  .tb-btn.active { background: #0ea5e9; color: #020617; }
  .tb-btn:disabled { opacity: 0.35; pointer-events: none; }
  .tb-btn.danger:hover { background: rgba(239, 68, 68, 0.22); color: #fca5a5; }
  .tb-btn svg { width: 14px; height: 14px; stroke: currentColor; fill: none; stroke-width: 1.8; stroke-linecap: round; stroke-linejoin: round; }
  .tb-step-ico {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 16px;
    height: 16px;
    border-radius: 999px;
    border: 1.6px solid currentColor;
    font-size: 10px;
    font-weight: 700;
    line-height: 1;
  }
  .tb-act {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 28px;
    padding: 0 8px;
    border: none;
    border-radius: 6px;
    background: transparent;
    color: #e2e8f0;
    font-size: 12px;
    font-weight: 500;
    cursor: pointer;
    white-space: nowrap;
    transition: background 0.12s, color 0.12s;
  }
  .tb-act:hover { background: rgba(255, 255, 255, 0.12); color: #ffffff; }
  .tb-act.primary {
    background: #10b981;
    color: #020617;
    font-weight: 600;
    padding: 0 10px;
  }
  .tb-act.primary:hover { background: #34d399; color: #020617; }
  .tb-act svg { width: 14px; height: 14px; stroke: currentColor; fill: none; stroke-width: 1.8; stroke-linecap: round; stroke-linejoin: round; }
  .tb-sep {
    width: 1px;
    height: 16px;
    background: rgba(255, 255, 255, 0.15);
    margin: 0 3px;
    flex-shrink: 0;
  }
  .style-bar {
    display: none;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    padding: 5px 10px;
    border-radius: 8px;
    border: 1px solid rgba(255, 255, 255, 0.15);
    background: rgba(21, 25, 34, 0.96);
    color: #f8fafc;
    font-size: 11px;
    box-shadow: 0 10px 24px rgba(0, 0, 0, 0.5);
    backdrop-filter: blur(12px);
  }
  .style-bar.visible { display: flex; }
  .sz-group { display: inline-flex; align-items: center; gap: 3px; }
  .sz-btn {
    width: 24px; height: 24px; border: none; border-radius: 5px;
    background: transparent; display: inline-flex; align-items: center; justify-content: center;
    cursor: pointer; transition: background 0.12s;
  }
  .sz-btn:hover { background: rgba(255, 255, 255, 0.12); }
  .sz-btn.active { background: rgba(14, 165, 233, 0.3); box-shadow: inset 0 0 0 1px #38bdf8; }
  .sz-dot { display: block; border-radius: 999px; background: #ffffff; }
  .ctl {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    color: #cbd5e1;
    white-space: nowrap;
  }
  .color-chip {
    position: relative;
    width: 20px; height: 20px;
    border-radius: 4px;
    border: 1px solid rgba(255, 255, 255, 0.35);
    overflow: hidden;
    display: inline-block;
    cursor: pointer;
    flex-shrink: 0;
  }
  .color-chip input[type="color"] {
    position: absolute; inset: 0; width: 100%; height: 100%;
    opacity: 0; cursor: pointer;
  }
  .ctl select, .ctl input[type="text"] {
    height: 24px;
    padding: 0 6px;
    border-radius: 5px;
    border: 1px solid rgba(255, 255, 255, 0.2);
    background: rgba(0, 0, 0, 0.45);
    color: #f8fafc;
    font-size: 11px;
    outline: none;
  }
  .ctl input[type="range"] { width: 68px; accent-color: #38bdf8; cursor: pointer; }
  .mono-val { font-family: ui-monospace, Consolas, monospace; color: #7dd3fc; min-width: 28px; }
  .mini-btn {
    height: 22px; padding: 0 6px; border-radius: 4px;
    border: 1px solid rgba(255, 255, 255, 0.18);
    background: rgba(255, 255, 255, 0.08);
    color: #e2e8f0; font-size: 11px; cursor: pointer;
  }
  .mini-btn:hover { background: rgba(255, 255, 255, 0.16); color: #fff; }
  .inline-pop {
    position: fixed;
    z-index: 60;
    display: none;
    align-items: center;
    gap: 6px;
    padding: 4px 6px;
    border-radius: 8px;
    border: 1px solid rgba(56, 189, 248, 0.7);
    background: rgba(15, 23, 42, 0.96);
    box-shadow: 0 12px 28px rgba(0, 0, 0, 0.6);
  }
  .inline-pop.visible { display: flex; }
  .inline-pop input {
    min-width: 170px;
    border: none; outline: none;
    background: transparent; color: #f8fafc;
    padding: 3px 6px; border-radius: 4px; font-weight: 600;
  }
  .modal-bg {
    position: fixed; inset: 0; z-index: 80;
    background: rgba(2, 6, 23, 0.55);
    display: none; align-items: center; justify-content: center;
  }
  .modal-bg.visible { display: flex; }
  .modal-card {
    width: 290px;
    padding: 16px;
    border-radius: 10px;
    background: #151922;
    border: 1px solid rgba(255, 255, 255, 0.18);
    box-shadow: 0 18px 40px rgba(0, 0, 0, 0.65);
  }
  .modal-title { font-size: 14px; font-weight: 600; color: #f8fafc; margin-bottom: 6px; }
  .modal-desc { font-size: 12px; color: #94a3b8; line-height: 1.5; margin-bottom: 14px; }
  .modal-actions { display: flex; justify-content: flex-end; gap: 8px; }
  .mbtn {
    height: 28px; padding: 0 12px; border-radius: 6px;
    border: 1px solid rgba(255, 255, 255, 0.16);
    background: rgba(255, 255, 255, 0.08);
    color: #e2e8f0; font-size: 12px; cursor: pointer;
  }
  .mbtn:hover { background: rgba(255, 255, 255, 0.16); }
  .mbtn.danger { background: #ef4444; border-color: #ef4444; color: #fff; font-weight: 600; }
  .mbtn.danger:hover { background: #dc2626; }
  .hud-pill {
    position: fixed;
    z-index: 70;
    padding: 4px 10px;
    border-radius: 6px;
    background: rgba(15, 23, 42, 0.88);
    border: 1px solid rgba(255, 255, 255, 0.15);
    color: #f8fafc;
    font-size: 12px;
    font-weight: 500;
    pointer-events: none;
    opacity: 0;
    transition: opacity 0.16s;
    transform: translate(-50%, -50%);
  }
  .hud-pill.show { opacity: 1; }
</style>
</head>
<body>
  <div class="stage" id="stage">
    <div class="pin-box" id="pinBox">
      <canvas id="mainCanvas"></canvas>
    </div>

    <div class="float-toolbar" id="floatToolbar">
      <div class="tb-row" id="mainRow">
        <button class="tb-btn" data-tool="rect" title="矩形">
          <svg viewBox="0 0 16 16"><rect x="2.5" y="3" width="11" height="10" rx="1"/></svg>
        </button>
        <button class="tb-btn" data-tool="roundRect" title="圆弧矩形">
          <svg viewBox="0 0 16 16"><rect x="2" y="3" width="12" height="10" rx="3.5"/></svg>
        </button>
        <button class="tb-btn" data-tool="ellipse" title="圆形 / 椭圆">
          <svg viewBox="0 0 16 16"><circle cx="8" cy="8" r="5.5"/></svg>
        </button>
        <button class="tb-btn" data-tool="arrow" title="箭头">
          <svg viewBox="0 0 16 16"><line x1="3.5" y1="12.5" x2="12.5" y2="3.5"/><polyline points="6.5 3.5 12.5 3.5 12.5 9.5"/></svg>
        </button>
        <button class="tb-btn" data-tool="line" title="直线">
          <svg viewBox="0 0 16 16"><line x1="3" y1="13" x2="13" y2="3"/></svg>
        </button>
        <button class="tb-btn" data-tool="pen" title="画笔">
          <svg viewBox="0 0 16 16"><path d="M11.5 2.5l2 2-7.5 7.5-3 .8.8-3 7.7-7.3z"/></svg>
        </button>
        <button class="tb-btn" data-tool="highlighter" title="荧光笔">
          <svg viewBox="0 0 16 16"><path d="M9.5 2.5l4 4-6.5 6.5-4.5.5.5-4.5 6.5-6.5z"/><line x1="2" y1="14" x2="14" y2="14"/></svg>
        </button>
        <button class="tb-btn" data-tool="blur" title="模糊打码">
          <svg viewBox="0 0 16 16"><path d="M8 2.2C8 2.2 3.5 7.2 3.5 10.2a4.5 4.5 0 0 0 9 0C12.5 7.2 8 2.2 8 2.2z"/></svg>
        </button>
        <button class="tb-btn" data-tool="mosaic" title="马赛克">
          <svg viewBox="0 0 16 16"><rect x="2.5" y="2.5" width="4.5" height="4.5"/><rect x="9" y="2.5" width="4.5" height="4.5"/><rect x="2.5" y="9" width="4.5" height="4.5"/><rect x="9" y="9" width="4.5" height="4.5"/></svg>
        </button>
        <button class="tb-btn" data-tool="cover" title="纯色遮挡">
          <svg viewBox="0 0 16 16"><path d="M2 8s2.5-4 6-4 6 4 6 4-2.5 4-6 4-6-4-6-4z"/><line x1="2.5" y1="2.5" x2="13.5" y2="13.5"/></svg>
        </button>
        <button class="tb-btn" data-tool="step" id="btnStepTool" title="标数字（自动累加，可手输文本）">
          <span class="tb-step-ico" id="stepIconLbl">1</span>
        </button>
        <button class="tb-btn" data-tool="text" title="文本标注">
          <svg viewBox="0 0 16 16"><polyline points="3 4.5 3 3 13 3 13 4.5"/><line x1="8" y1="3" x2="8" y2="13"/><line x1="5.5" y1="13" x2="10.5" y2="13"/></svg>
        </button>
        <button class="tb-btn" data-tool="eraser" id="btnEraserTool" title="橡皮擦（支持局部擦除；双击清空所有标注）">
          <svg viewBox="0 0 16 16"><path d="M9.5 3l4 4-6 6H4.2L2 10.8 9.5 3z"/><line x1="7" y1="13" x2="14" y2="13"/></svg>
        </button>
        <button class="tb-btn" data-tool="select" title="移动 / 选中标注">
          <svg viewBox="0 0 16 16"><polyline points="8 2 8 14"/><polyline points="2 8 14 8"/><polyline points="6 4 8 2 10 4"/><polyline points="6 12 8 14 10 12"/><polyline points="4 6 2 8 4 10"/><polyline points="12 6 14 8 12 10"/></svg>
        </button>

        <span class="tb-sep"></span>

        <button class="tb-btn" id="btnUndo" disabled title="撤销 (Ctrl+Z)">
          <svg viewBox="0 0 16 16"><polyline points="5 4 2 7 5 10"/><path d="M2 7h7.5a3.5 3.5 0 1 1 0 7H8"/></svg>
        </button>
        <button class="tb-btn" id="btnRedo" disabled title="重做 (Ctrl+Y)">
          <svg viewBox="0 0 16 16"><polyline points="11 4 14 7 11 10"/><path d="M14 7H6.5a3.5 3.5 0 1 0 0 7H8"/></svg>
        </button>
        <button class="tb-btn danger" id="btnClearAll" disabled title="清空标注">
          <svg viewBox="0 0 16 16"><polyline points="3 4.5 13 4.5"/><path d="M5.5 4.5V3h5v1.5"/><path d="M4.2 4.5l.7 8.5h6.2l.7-8.5"/></svg>
        </button>

        <span class="tb-sep"></span>

        <button class="tb-act" id="btnResetZoom" title="恢复原始大小 (0)">1:1</button>
        <button class="tb-act" id="btnSaveOut" title="保存图片 (Ctrl+S)">
          <svg viewBox="0 0 16 16" style="color:#7dd3fc;"><path d="M8 2.5v7.5"/><polyline points="5 7.5 8 10.5 11 7.5"/><path d="M2.5 11.5v2h11v-2"/></svg>
          <span>保存</span>
        </button>
        <button class="tb-act primary" id="btnCopyOut" title="复制图片 (Ctrl+C)">
          <svg viewBox="0 0 16 16"><rect x="5.5" y="5.5" width="8" height="8" rx="1.5"/><path d="M10.5 5.5V3.5a1 1 0 0 0-1-1h-6a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2"/></svg>
          <span>复制</span>
        </button>

        <span class="tb-sep"></span>

        <button class="tb-btn danger" id="btnCloseWin" title="关闭贴图 (Esc)">
          <svg viewBox="0 0 16 16"><line x1="4" y1="4" x2="12" y2="12"/><line x1="12" y1="4" x2="4" y2="12"/></svg>
        </button>
      </div>

      <div class="style-bar" id="styleBar">
        <div class="sz-group" id="ctlStrokeWidth">
          <button class="sz-btn" data-sz="2" title="细 2px"><span class="sz-dot" style="width:6px;height:6px;"></span></button>
          <button class="sz-btn active" data-sz="4" title="中 4px"><span class="sz-dot" style="width:8px;height:8px;"></span></button>
          <button class="sz-btn" data-sz="7" title="粗 7px"><span class="sz-dot" style="width:11px;height:11px;"></span></button>
          <button class="sz-btn" data-sz="10" title="特粗 10px"><span class="sz-dot" style="width:14px;height:14px;"></span></button>
        </div>
        <label class="ctl" id="ctlMainColor">
          <span id="lblMainColor">颜色</span>
          <span class="color-chip" id="chipMainColor" style="background:#ef4444;">
            <input type="color" id="inpMainColor" value="#ef4444" />
          </span>
        </label>
        <span class="ctl" id="ctlShapeFill" style="display:none;">
          <span>背景色</span>
          <span class="color-chip" id="chipShapeFill" style="background:#38bdf8;">
            <input type="color" id="inpShapeFill" value="#38bdf8" />
          </span>
          <span>透明度</span>
          <input type="range" id="rngShapeOpacity" min="0" max="100" value="0" />
          <span class="mono-val" id="lblShapeOpacity">0%</span>
        </span>
        <span class="ctl" id="ctlTextProps" style="display:none;">
          <select id="selFontFamily" title="字体">
            <option value='-apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif'>系统默认</option>
            <option value='"Microsoft YaHei", "PingFang SC", sans-serif'>微软雅黑</option>
            <option value='Georgia, "Songti SC", "SimSun", serif'>衬线宋体</option>
            <option value='"KaiTi", "STKaiti", serif'>楷体</option>
            <option value='ui-monospace, SFMono-Regular, Consolas, monospace'>等宽代码</option>
          </select>
          <select id="selFontSize" title="字号">
            <option value="14">14px</option>
            <option value="18">18px</option>
            <option value="22" selected>22px</option>
            <option value="28">28px</option>
            <option value="36">36px</option>
            <option value="48">48px</option>
            <option value="64">64px</option>
          </select>
          <span>背景</span>
          <span class="color-chip" id="chipTextBg" style="background:#0f172a;">
            <input type="color" id="inpTextBg" value="#0f172a" />
          </span>
          <input type="range" id="rngTextBgOpacity" min="0" max="100" value="0" />
          <span class="mono-val" id="lblTextBgOpacity">0%</span>
        </span>
        <span class="ctl" id="ctlBlurStrength" style="display:none;">
          <span id="lblBlurName">模糊强度</span>
          <input type="range" id="rngBlurStrength" min="6" max="32" value="14" />
          <span class="mono-val" id="lblBlurStrength">14</span>
        </span>
        <span class="ctl" id="ctlStepNext" style="display:none;">
          <span>标号</span>
          <input type="text" id="inpStepVal" value="1" style="width:50px;text-align:center;" />
          <span>尺寸</span>
          <input type="range" id="rngStepSize" min="20" max="80" value="32" style="width:68px;" />
          <span class="mono-val" id="lblStepSize">32px</span>
          <button class="mini-btn" id="btnStepReset">重置1</button>
        </span>
        <span class="ctl" id="ctlEraserSize" style="display:none;">
          <span>橡皮大小</span>
          <input type="range" id="rngEraserSize" min="8" max="64" value="24" />
          <span class="mono-val" id="lblEraserSize">24px</span>
          <span style="color:#94a3b8;">· 双击橡皮擦可一键清空</span>
        </span>
      </div>
    </div>
  </div>

  <div class="inline-pop" id="inlinePop">
    <input type="text" id="inlineInput" placeholder="输入文字，回车确认" />
    <button class="mini-btn" id="inlineOk" style="background:#38bdf8;border-color:#38bdf8;color:#020617;font-weight:600;">确定</button>
    <button class="mini-btn" id="inlineCancel">取消</button>
  </div>

  <div class="modal-bg" id="clearModal">
    <div class="modal-card">
      <div class="modal-title">确认清空所有标注？</div>
      <div class="modal-desc" id="clearModalDesc">清空后可通过 Ctrl+Z 撤销恢复。</div>
      <div class="modal-actions">
        <button class="mbtn" id="btnClearCancel">取消</button>
        <button class="mbtn danger" id="btnClearConfirm">确认清空</button>
      </div>
    </div>
  </div>

  <div class="hud-pill" id="hudPill"></div>

  <script>
  (function() {
    var IMG_DATA_URL = "__DATA_URL__";
    var IMG_W = __IMG_W__;
    var IMG_H = __IMG_H__;
    var INIT_W = __INIT_W__;
    var INIT_H = __INIT_H__;

    var stage = document.getElementById('stage');
    var pinBox = document.getElementById('pinBox');
    var canvas = document.getElementById('mainCanvas');
    var ctx = canvas.getContext('2d');
    var floatToolbar = document.getElementById('floatToolbar');
    var styleBar = document.getElementById('styleBar');
    var hudPill = document.getElementById('hudPill');

    var baseImg = new Image();
    var baseCanvas = document.createElement('canvas');
    var annotLayer = document.createElement('canvas');

    var geom = {
      imgX: 0,
      imgY: 0,
      dispW: INIT_W,
      dispH: INIT_H,
      winX: 0,
      winY: 0,
      winW: INIT_W,
      winH: INIT_H,
      imgOffX: 0,
      imgOffY: 0,
      workArea: { x: 0, y: 0, width: window.screen.availWidth || 1920, height: window.screen.availHeight || 1080 },
      initialized: false
    };

    var state = {
      toolbarOpen: false,
      opacity: 1,
      tool: null,
      color: '#ef4444',
      coverColor: '#0f172a',
      strokeWidth: 4,
      fillColor: '#38bdf8',
      fillOpacity: 0,
      fontFamily: '-apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif',
      fontSize: 22,
      textBgColor: '#0f172a',
      textBgOpacity: 0,
      blurStrength: 14,
      eraserSize: 24,
      stepValue: '1',
      stepSize: 32,
      annotations: [],
      redoStack: [],
      draft: null,
      selectedId: null,
      dragMove: null,
      winDrag: null,
      cursorPt: null,
      inlineState: null
    };

    var boundsTimer = null;
    function pushWindowBounds(x, y, w, h) {
      geom.winX = Math.round(x);
      geom.winY = Math.round(y);
      geom.winW = Math.max(48, Math.round(w));
      geom.winH = Math.max(48, Math.round(h));
      if (window.electronAPI && typeof window.electronAPI.setWindowBounds === 'function') {
        window.electronAPI.setWindowBounds({
          x: geom.winX,
          y: geom.winY,
          width: geom.winW,
          height: geom.winH
        });
      }
    }

    function applyLayout(syncWindow) {
      var wa = geom.workArea;
      var dispW = Math.max(48, Math.round(geom.dispW));
      var dispH = Math.max(48, Math.round(geom.dispH));
      geom.dispW = dispW;
      geom.dispH = dispH;

      if (!state.toolbarOpen) {
        geom.imgOffX = 0;
        geom.imgOffY = 0;
        pinBox.style.left = '0px';
        pinBox.style.top = '0px';
        pinBox.style.width = dispW + 'px';
        pinBox.style.height = dispH + 'px';
        floatToolbar.classList.remove('visible');
        if (syncWindow) {
          pushWindowBounds(geom.imgX, geom.imgY, dispW, dispH);
        }
        return;
      }

      var tbMinW = Math.min(Math.max(420, wa.width - 16), 748);
      var tbH = 104;
      var gap = 8;

      var canResizeWin = Boolean(window.electronAPI && typeof window.electronAPI.setWindowBounds === 'function');
      var spaceBelow = (wa.y + wa.height) - (geom.imgY + dispH);
      var spaceAbove = geom.imgY - wa.y;
      var place = 'bottom';
      if (!canResizeWin) {
        place = 'overlay';
      } else if (spaceBelow >= tbH + gap + 6) {
        place = 'bottom';
      } else if (spaceAbove >= tbH + gap + 6) {
        place = 'top';
      } else {
        place = 'overlay';
      }

      var targetWinW = Math.min(wa.width - 8, Math.max(dispW, tbMinW));
      var winX = geom.imgX;
      if (winX + targetWinW > wa.x + wa.width - 4) {
        winX = Math.max(wa.x + 4, (wa.x + wa.width - 4) - targetWinW);
      }
      if (winX > geom.imgX) winX = geom.imgX;
      var imgOffX = Math.max(0, geom.imgX - winX);
      targetWinW = Math.max(targetWinW, imgOffX + dispW);

      var winY = geom.imgY;
      var imgOffY = 0;
      var targetWinH = dispH;
      var tbLeft = Math.max(0, Math.min(imgOffX, targetWinW - tbMinW));
      var tbTop = 0;

      if (place === 'bottom') {
        winY = geom.imgY;
        imgOffY = 0;
        targetWinH = dispH + gap + tbH;
        tbTop = dispH + gap;
      } else if (place === 'top') {
        winY = geom.imgY - (tbH + gap);
        imgOffY = tbH + gap;
        targetWinH = dispH + gap + tbH;
        tbTop = 0;
      } else {
        winY = geom.imgY;
        imgOffY = 0;
        targetWinH = Math.max(dispH, tbH + 16);
        tbTop = Math.max(6, dispH - tbH - 8);
      }

      geom.imgOffX = imgOffX;
      geom.imgOffY = imgOffY;
      pinBox.style.left = imgOffX + 'px';
      pinBox.style.top = imgOffY + 'px';
      pinBox.style.width = dispW + 'px';
      pinBox.style.height = dispH + 'px';

      floatToolbar.style.left = Math.round(tbLeft) + 'px';
      floatToolbar.style.top = Math.round(tbTop) + 'px';
      floatToolbar.style.maxWidth = Math.max(260, targetWinW - Math.round(tbLeft) - 4) + 'px';
      floatToolbar.classList.add('visible');

      if (syncWindow) {
        pushWindowBounds(winX, winY, targetWinW, targetWinH);
      }
    }

    async function syncBoundsFromNative() {
      if (window.electronAPI && typeof window.electronAPI.getWindowBounds === 'function') {
        try {
          var b = await window.electronAPI.getWindowBounds();
          if (b) {
            geom.workArea = b.workArea || geom.workArea;
            if (!geom.initialized) {
              geom.imgX = b.x;
              geom.imgY = b.y;
              geom.dispW = INIT_W;
              geom.dispH = INIT_H;
              geom.initialized = true;
              applyLayout(true);
            } else {
              geom.winX = b.x;
              geom.winY = b.y;
              geom.imgX = b.x + geom.imgOffX;
              geom.imgY = b.y + geom.imgOffY;
            }
          }
        } catch (e) {}
      } else if (!geom.initialized) {
        geom.initialized = true;
        applyLayout(false);
      }
    }

    function showHud(msg) {
      hudPill.textContent = msg;
      hudPill.style.left = Math.round(geom.imgOffX + geom.dispW / 2) + 'px';
      hudPill.style.top = Math.round(geom.imgOffY + geom.dispH / 2) + 'px';
      hudPill.classList.add('show');
      clearTimeout(hudPill._t);
      hudPill._t = setTimeout(function() { hudPill.classList.remove('show'); }, 850);
    }

    function closePinWindow() {
      if (window.electronAPI && typeof window.electronAPI.close === 'function') {
        window.electronAPI.close();
      } else {
        window.close();
      }
    }

    async function execHostCmd(cmd, arg) {
      if (window.electronAPI && typeof window.electronAPI.executeHostCommand === 'function') {
        return window.electronAPI.executeHostCommand(cmd, arg);
      }
      if (window.obox && window.obox.commands && window.obox.commands.executeCommand) {
        return arg === undefined
          ? window.obox.commands.executeCommand(cmd)
          : window.obox.commands.executeCommand(cmd, arg);
      }
      return null;
    }

    function drawRoundRect(c, x, y, w, h, r) {
      var rx = w < 0 ? x + w : x;
      var ry = h < 0 ? y + h : y;
      var rw = Math.abs(w);
      var rh = Math.abs(h);
      var rad = Math.min(r, rw / 2, rh / 2);
      c.beginPath();
      c.moveTo(rx + rad, ry);
      c.arcTo(rx + rw, ry, rx + rw, ry + rh, rad);
      c.arcTo(rx + rw, ry + rh, rx, ry + rh, rad);
      c.arcTo(rx, ry + rh, rx, ry, rad);
      c.arcTo(rx, ry, rx + rw, ry, rad);
      c.closePath();
    }

    function hexToRgba(hex, alpha) {
      var clean = String(hex || '#000000').replace('#', '');
      if (clean.length === 3) clean = clean[0]+clean[0]+clean[1]+clean[1]+clean[2]+clean[2];
      var n = parseInt(clean, 16);
      if (isNaN(n)) return 'rgba(0,0,0,' + alpha + ')';
      return 'rgba(' + ((n >> 16) & 255) + ',' + ((n >> 8) & 255) + ',' + (n & 255) + ',' + alpha + ')';
    }

    function nextStepVal(cur) {
      var m = String(cur || '').trim().match(/^(\D*)(\d+)(\D*)$/);
      return m ? (m[1] + String(parseInt(m[2], 10) + 1) + m[3]) : (cur || '1');
    }

    function getImgPoint(e) {
      var r = canvas.getBoundingClientRect();
      var sx = IMG_W / Math.max(1, r.width);
      var sy = IMG_H / Math.max(1, r.height);
      return {
        x: Math.max(0, Math.min(IMG_W, (e.clientX - r.left) * sx)),
        y: Math.max(0, Math.min(IMG_H, (e.clientY - r.top) * sy))
      };
    }

    function applyBlurOrMosaic(targetCtx, a) {
      var rx = Math.max(0, Math.round(Math.min(a.x, a.x + a.w)));
      var ry = Math.max(0, Math.round(Math.min(a.y, a.y + a.h)));
      var rw = Math.min(IMG_W - rx, Math.round(Math.abs(a.w)));
      var rh = Math.min(IMG_H - ry, Math.round(Math.abs(a.h)));
      if (rw < 2 || rh < 2) return;
      var strength = Math.max(4, Math.min(36, a.strength || 14));
      if (a.type === 'mosaic') {
        var blk = Math.max(4, Math.round(strength * 0.85));
        var sw = Math.max(1, Math.round(rw / blk));
        var sh = Math.max(1, Math.round(rh / blk));
        var tmp = document.createElement('canvas');
        tmp.width = sw; tmp.height = sh;
        var tctx = tmp.getContext('2d');
        tctx.imageSmoothingEnabled = true;
        tctx.drawImage(baseCanvas, rx, ry, rw, rh, 0, 0, sw, sh);
        targetCtx.save();
        targetCtx.imageSmoothingEnabled = false;
        targetCtx.drawImage(tmp, 0, 0, sw, sh, rx, ry, rw, rh);
        targetCtx.restore();
      } else {
        targetCtx.save();
        targetCtx.beginPath();
        targetCtx.rect(rx, ry, rw, rh);
        targetCtx.clip();
        targetCtx.filter = 'blur(' + Math.max(4, Math.round(strength * 0.75)) + 'px)';
        targetCtx.drawImage(baseCanvas, 0, 0);
        targetCtx.filter = 'none';
        targetCtx.restore();
      }
    }

    function drawAnn(c, a) {
      c.save();
      c.lineCap = 'round';
      c.lineJoin = 'round';
      if (a.type === 'eraser') {
        var pts = a.points || [];
        if (pts.length > 0) {
          c.globalCompositeOperation = 'destination-out';
          c.strokeStyle = 'rgba(0,0,0,1)';
          c.fillStyle = 'rgba(0,0,0,1)';
          c.lineWidth = a.eraserSize || 24;
          if (pts.length === 1) {
            c.beginPath();
            c.arc(pts[0].x, pts[0].y, (a.eraserSize || 24) / 2, 0, Math.PI * 2);
            c.fill();
          } else {
            c.beginPath();
            c.moveTo(pts[0].x, pts[0].y);
            for (var i = 1; i < pts.length; i++) c.lineTo(pts[i].x, pts[i].y);
            c.stroke();
          }
        }
        c.restore();
        return;
      }
      if (a.type === 'rect') {
        var rx = a.w < 0 ? a.x + a.w : a.x;
        var ry = a.h < 0 ? a.y + a.h : a.y;
        var rw = Math.abs(a.w), rh = Math.abs(a.h);
        if (a.fillColor && a.fillOpacity > 0) {
          c.fillStyle = hexToRgba(a.fillColor, a.fillOpacity);
          c.fillRect(rx, ry, rw, rh);
        }
        c.strokeStyle = a.color;
        c.lineWidth = a.strokeWidth;
        c.strokeRect(rx, ry, rw, rh);
      } else if (a.type === 'roundRect') {
        drawRoundRect(c, a.x, a.y, a.w, a.h, Math.min(20, Math.min(Math.abs(a.w), Math.abs(a.h)) * 0.22));
        if (a.fillColor && a.fillOpacity > 0) {
          c.fillStyle = hexToRgba(a.fillColor, a.fillOpacity);
          c.fill();
        }
        c.strokeStyle = a.color;
        c.lineWidth = a.strokeWidth;
        c.stroke();
      } else if (a.type === 'ellipse') {
        c.beginPath();
        c.ellipse(a.x + a.w / 2, a.y + a.h / 2, Math.abs(a.w / 2), Math.abs(a.h / 2), 0, 0, Math.PI * 2);
        if (a.fillColor && a.fillOpacity > 0) {
          c.fillStyle = hexToRgba(a.fillColor, a.fillOpacity);
          c.fill();
        }
        c.strokeStyle = a.color;
        c.lineWidth = a.strokeWidth;
        c.stroke();
      } else if (a.type === 'cover') {
        var cx = a.w < 0 ? a.x + a.w : a.x;
        var cy = a.h < 0 ? a.y + a.h : a.y;
        c.fillStyle = a.color;
        c.fillRect(cx, cy, Math.abs(a.w), Math.abs(a.h));
      } else if (a.type === 'line') {
        c.strokeStyle = a.color;
        c.lineWidth = a.strokeWidth;
        c.beginPath();
        c.moveTo(a.x, a.y);
        c.lineTo(a.x2, a.y2);
        c.stroke();
      } else if (a.type === 'arrow') {
        var dx = a.x2 - a.x, dy = a.y2 - a.y;
        var ang = Math.atan2(dy, dx);
        var head = Math.max(12, a.strokeWidth * 4.2);
        c.strokeStyle = a.color;
        c.fillStyle = a.color;
        c.lineWidth = a.strokeWidth;
        c.beginPath();
        c.moveTo(a.x, a.y);
        c.lineTo(a.x2 - Math.cos(ang) * head * 0.65, a.y2 - Math.sin(ang) * head * 0.65);
        c.stroke();
        c.beginPath();
        c.moveTo(a.x2, a.y2);
        c.lineTo(a.x2 - head * Math.cos(ang - Math.PI / 6.5), a.y2 - head * Math.sin(ang - Math.PI / 6.5));
        c.lineTo(a.x2 - head * Math.cos(ang + Math.PI / 6.5), a.y2 - head * Math.sin(ang + Math.PI / 6.5));
        c.closePath();
        c.fill();
      } else if (a.type === 'pen' || a.type === 'highlighter') {
        var ps = a.points || [];
        if (ps.length > 0) {
          c.strokeStyle = a.color;
          c.lineWidth = a.type === 'highlighter' ? Math.max(12, a.strokeWidth * 4) : a.strokeWidth;
          c.globalAlpha = a.type === 'highlighter' ? 0.36 : 1;
          c.beginPath();
          c.moveTo(ps[0].x, ps[0].y);
          for (var j = 1; j < ps.length; j++) c.lineTo(ps[j].x, ps[j].y);
          c.stroke();
        }
      } else if (a.type === 'step') {
        var diam = Math.max(20, Math.min(80, Number(a.stepSize || (a.radius ? a.radius * 2 : 32))));
        var r = diam / 2;
        c.beginPath();
        c.arc(a.x, a.y, r, 0, Math.PI * 2);
        c.fillStyle = a.color;
        c.fill();
        c.lineWidth = Math.max(1.5, Math.min(3, r * 0.11));
        c.strokeStyle = '#ffffff';
        c.stroke();
        c.fillStyle = '#ffffff';
        var txt = String(a.text || '1');
        var fontFam = '-apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif';
        var fs = Math.max(9, Math.round(r * 1.12));
        c.font = '700 ' + fs + 'px ' + fontFam;
        var twStep = c.measureText(txt).width;
        var maxInner = r * 1.52;
        if (twStep > maxInner && twStep > 0) {
          fs = Math.max(8, Math.floor(fs * (maxInner / twStep)));
          c.font = '700 ' + fs + 'px ' + fontFam;
        }
        c.textAlign = 'center';
        c.textBaseline = 'alphabetic';
        var tmStep = c.measureText(txt);
        var ascStep = typeof tmStep.actualBoundingBoxAscent === 'number' && tmStep.actualBoundingBoxAscent > 0 ? tmStep.actualBoundingBoxAscent : fs * 0.72;
        var descStep = typeof tmStep.actualBoundingBoxDescent === 'number' && tmStep.actualBoundingBoxDescent >= 0 ? tmStep.actualBoundingBoxDescent : fs * 0.18;
        c.fillText(txt, a.x, a.y + (ascStep - descStep) / 2);
      } else if (a.type === 'text') {
        var fsz = a.fontSize || 22;
        var ff = a.fontFamily || state.fontFamily;
        c.font = '600 ' + fsz + 'px ' + ff;
        c.textAlign = 'left';
        c.textBaseline = 'alphabetic';
        var txt2 = a.text || '';
        var tmTxt = c.measureText(txt2 || 'Hg');
        var ascTxt = typeof tmTxt.actualBoundingBoxAscent === 'number' && tmTxt.actualBoundingBoxAscent > 0 ? tmTxt.actualBoundingBoxAscent : fsz * 0.76;
        var descTxt = typeof tmTxt.actualBoundingBoxDescent === 'number' && tmTxt.actualBoundingBoxDescent >= 0 ? tmTxt.actualBoundingBoxDescent : fsz * 0.2;
        var textH = Math.max(fsz, ascTxt + descTxt);
        var padX = Math.max(5, Math.round(fsz * 0.26));
        var padY = Math.max(4, Math.round(fsz * 0.2));
        var boxH = textH + padY * 2;
        if (a.textBgColor && a.textBgOpacity > 0 && txt2) {
          drawRoundRect(c, a.x - padX, a.y - boxH / 2, tmTxt.width + padX * 2, boxH, 5);
          c.fillStyle = hexToRgba(a.textBgColor, a.textBgOpacity);
          c.fill();
        }
        c.fillStyle = a.color;
        c.fillText(txt2, a.x, a.y + (ascTxt - descTxt) / 2);
      }
      c.restore();
    }

    function annBounds(a) {
      if (a.type === 'rect' || a.type === 'roundRect' || a.type === 'ellipse' || a.type === 'blur' || a.type === 'mosaic' || a.type === 'cover') {
        return { x: Math.min(a.x, a.x + a.w), y: Math.min(a.y, a.y + a.h), w: Math.abs(a.w), h: Math.abs(a.h) };
      }
      if (a.type === 'line' || a.type === 'arrow') {
        return { x: Math.min(a.x, a.x2), y: Math.min(a.y, a.y2), w: Math.abs(a.x2 - a.x), h: Math.abs(a.y2 - a.y) };
      }
      if (a.type === 'step') {
        var r = Math.max(10, Number(a.stepSize || (a.radius ? a.radius * 2 : 32)) / 2);
        return { x: a.x - r, y: a.y - r, w: r * 2, h: r * 2 };
      }
      if (a.type === 'text') {
        var fszB = a.fontSize || 22;
        ctx.save();
        ctx.font = '600 ' + fszB + 'px ' + (a.fontFamily || state.fontFamily);
        var w = Math.max(24, ctx.measureText(a.text || '').width);
        ctx.restore();
        var bh = fszB * 1.4;
        return { x: a.x, y: a.y - bh / 2, w: w, h: bh };
      }
      var pts = a.points || [];
      if (!pts.length) return { x: 0, y: 0, w: 0, h: 0 };
      var minX = pts[0].x, maxX = pts[0].x, minY = pts[0].y, maxY = pts[0].y;
      for (var i = 1; i < pts.length; i++) {
        if (pts[i].x < minX) minX = pts[i].x;
        if (pts[i].x > maxX) maxX = pts[i].x;
        if (pts[i].y < minY) minY = pts[i].y;
        if (pts[i].y > maxY) maxY = pts[i].y;
      }
      return { x: minX, y: minY, w: maxX - minX, h: maxY - minY };
    }

    function hitTest(a, x, y) {
      if (a.type === 'eraser') return false;
      var b = annBounds(a);
      var pad = 8;
      return x >= b.x - pad && x <= b.x + b.w + pad && y >= b.y - pad && y <= b.y + b.h + pad;
    }

    function translateAnn(a, dx, dy) {
      if (a.type === 'pen' || a.type === 'highlighter' || a.type === 'eraser') {
        for (var i = 0; i < (a.points || []).length; i++) {
          a.points[i].x += dx; a.points[i].y += dy;
        }
      } else if (a.type === 'line' || a.type === 'arrow') {
        a.x += dx; a.y += dy; a.x2 += dx; a.y2 += dy;
      } else {
        a.x += dx; a.y += dy;
      }
    }

    function render(forExport) {
      if (!baseCanvas.width || !baseCanvas.height) return;
      ctx.clearRect(0, 0, IMG_W, IMG_H);
      ctx.drawImage(baseCanvas, 0, 0);
      var all = state.draft ? state.annotations.concat([state.draft]) : state.annotations;
      for (var i = 0; i < all.length; i++) {
        if (all[i].type === 'blur' || all[i].type === 'mosaic') {
          applyBlurOrMosaic(ctx, all[i]);
        }
      }
      var lctx = annotLayer.getContext('2d');
      lctx.clearRect(0, 0, IMG_W, IMG_H);
      for (var j = 0; j < all.length; j++) {
        if (all[j].type !== 'blur' && all[j].type !== 'mosaic') {
          drawAnn(lctx, all[j]);
        }
      }
      ctx.drawImage(annotLayer, 0, 0);

      if (!forExport && state.tool === 'select' && state.selectedId) {
        var found = state.annotations.find(function(x) { return x.id === state.selectedId; });
        if (found) {
          var b = annBounds(found);
          ctx.save();
          ctx.strokeStyle = '#38bdf8';
          ctx.lineWidth = 2;
          ctx.setLineDash([6, 4]);
          ctx.strokeRect(b.x - 4, b.y - 4, b.w + 8, b.h + 8);
          ctx.restore();
        }
      }
      if (!forExport && state.tool === 'eraser' && state.cursorPt) {
        ctx.save();
        ctx.beginPath();
        ctx.arc(state.cursorPt.x, state.cursorPt.y, state.eraserSize / 2, 0, Math.PI * 2);
        ctx.fillStyle = 'rgba(255,255,255,0.18)';
        ctx.fill();
        ctx.strokeStyle = 'rgba(255,255,255,0.92)';
        ctx.lineWidth = 1.5;
        ctx.stroke();
        ctx.restore();
      }
      document.getElementById('btnUndo').disabled = state.annotations.length === 0;
      document.getElementById('btnRedo').disabled = state.redoStack.length === 0;
      document.getElementById('btnClearAll').disabled = state.annotations.length === 0;
    }

    function flattenPng() {
      render(true);
      var out = canvas.toDataURL('image/png');
      render(false);
      return out;
    }

    function updateStyleBar() {
      var t = state.tool;
      var showStyle = Boolean(t && t !== 'select');
      styleBar.classList.toggle('visible', showStyle);
      if (!showStyle) return;
      var isShape = (t === 'rect' || t === 'roundRect' || t === 'ellipse');
      var isBlur = (t === 'blur' || t === 'mosaic');
      document.getElementById('ctlStrokeWidth').style.display = (t === 'text' || t === 'eraser' || isBlur || t === 'cover' || t === 'step') ? 'none' : 'inline-flex';
      document.getElementById('ctlMainColor').style.display = (isBlur || t === 'eraser') ? 'none' : 'inline-flex';
      document.getElementById('lblMainColor').textContent = t === 'cover' ? '遮挡色' : (t === 'text' ? '文字色' : '颜色');
      var col = t === 'cover' ? state.coverColor : state.color;
      document.getElementById('inpMainColor').value = col;
      document.getElementById('chipMainColor').style.background = col;
      document.getElementById('ctlShapeFill').style.display = isShape ? 'inline-flex' : 'none';
      document.getElementById('ctlTextProps').style.display = t === 'text' ? 'inline-flex' : 'none';
      document.getElementById('ctlBlurStrength').style.display = isBlur ? 'inline-flex' : 'none';
      document.getElementById('lblBlurName').textContent = t === 'mosaic' ? '块大小' : '模糊强度';
      document.getElementById('ctlStepNext').style.display = t === 'step' ? 'inline-flex' : 'none';
      document.getElementById('ctlEraserSize').style.display = t === 'eraser' ? 'inline-flex' : 'none';
    }

    function setTool(t) {
      state.tool = (state.tool === t) ? null : t;
      var btns = document.querySelectorAll('#mainRow [data-tool]');
      for (var i = 0; i < btns.length; i++) {
        btns[i].classList.toggle('active', btns[i].getAttribute('data-tool') === state.tool);
      }
      pinBox.classList.toggle('annotating', Boolean(state.tool && state.tool !== 'select' && state.tool !== 'eraser'));
      pinBox.classList.toggle('tool-select', state.tool === 'select');
      pinBox.classList.toggle('tool-eraser', state.tool === 'eraser');
      if (state.tool !== 'select') state.selectedId = null;
      updateStyleBar();
      render(false);
    }

    function setToolbarOpen(open) {
      if (state.toolbarOpen === open) return;
      state.toolbarOpen = open;
      if (!open) {
        state.tool = null;
        state.selectedId = null;
        closeInline();
        var btns = document.querySelectorAll('#mainRow [data-tool]');
        for (var i = 0; i < btns.length; i++) btns[i].classList.remove('active');
        pinBox.classList.remove('annotating', 'tool-select', 'tool-eraser');
        updateStyleBar();
      }
      applyLayout(true);
      render(false);
    }

    function openInline(mode, imgX, imgY, initVal, targetId) {
      state.inlineState = { mode: mode, x: imgX, y: imgY, targetId: targetId || null };
      var pop = document.getElementById('inlinePop');
      var inp = document.getElementById('inlineInput');
      var r = canvas.getBoundingClientRect();
      var sx = r.width / Math.max(1, IMG_W);
      var sy = r.height / Math.max(1, IMG_H);
      pop.style.left = Math.max(6, Math.min(window.innerWidth - 260, Math.round(r.left + imgX * sx))) + 'px';
      pop.style.top = Math.max(24, Math.min(window.innerHeight - 24, Math.round(r.top + imgY * sy))) + 'px';
      pop.style.transform = 'translateY(-50%)';
      inp.value = initVal || '';
      inp.style.fontFamily = mode === 'edit-step' ? 'sans-serif' : state.fontFamily;
      inp.style.fontSize = mode === 'edit-step' ? '14px' : Math.max(13, Math.min(24, Math.round(state.fontSize * 0.72))) + 'px';
      inp.style.color = mode === 'edit-step' ? '#f8fafc' : state.color;
      inp.style.background = (mode !== 'edit-step' && state.textBgOpacity > 0) ? hexToRgba(state.textBgColor, state.textBgOpacity) : 'transparent';
      pop.classList.add('visible');
      setTimeout(function() { inp.focus(); inp.select(); }, 0);
    }

    function closeInline() {
      state.inlineState = null;
      document.getElementById('inlinePop').classList.remove('visible');
    }

    function commitInline() {
      var st = state.inlineState;
      if (!st) return;
      var val = document.getElementById('inlineInput').value.trim();
      closeInline();
      if (!val) return;
      state.redoStack = [];
      if (st.mode === 'new-text') {
        state.annotations.push({
          id: 'a-' + Date.now(), type: 'text', x: st.x, y: st.y, text: val,
          color: state.color, fontFamily: state.fontFamily, fontSize: state.fontSize,
          textBgColor: state.textBgColor, textBgOpacity: state.textBgOpacity
        });
      } else if (st.mode === 'edit-text' && st.targetId) {
        var tItem = state.annotations.find(function(x) { return x.id === st.targetId; });
        if (tItem) {
          tItem.text = val;
          tItem.color = state.color;
          tItem.fontFamily = state.fontFamily;
          tItem.fontSize = state.fontSize;
          tItem.textBgColor = state.textBgColor;
          tItem.textBgOpacity = state.textBgOpacity;
        }
      } else if (st.mode === 'edit-step' && st.targetId) {
        var sItem = state.annotations.find(function(x) { return x.id === st.targetId; });
        if (sItem) sItem.text = val;
      }
      render(false);
    }

    function openClearModal() {
      if (state.annotations.length === 0) return;
      document.getElementById('clearModalDesc').textContent = '当前共有 ' + state.annotations.length + ' 处标注，清空后可通过 Ctrl+Z 撤销恢复。';
      document.getElementById('clearModal').classList.add('visible');
    }
    function closeClearModal() {
      document.getElementById('clearModal').classList.remove('visible');
    }

    function zoomByFactor(factor, clientX, clientY) {
      var wa = geom.workArea;
      var aspect = IMG_W / Math.max(1, IMG_H);
      var maxW = Math.round(wa.width * 0.92);
      var maxH = Math.round(wa.height * 0.92);
      var minDim = 64;
      var oldW = geom.dispW;
      var oldH = geom.dispH;
      var targetW = oldW * factor;
      var targetH = targetW / aspect;

      var maxZoomW = Math.min(maxW, IMG_W * 4);
      var maxZoomH = Math.min(maxH, IMG_H * 4);
      var minZoomW = Math.max(minDim, Math.min(IMG_W, Math.round(IMG_W * 0.1)));
      var minZoomH = Math.max(minDim, Math.min(IMG_H, Math.round(IMG_H * 0.1)));

      if (targetW > maxZoomW) { targetW = maxZoomW; targetH = targetW / aspect; }
      if (targetH > maxZoomH) { targetH = maxZoomH; targetW = targetH * aspect; }
      if (targetW < minZoomW && targetH < minZoomH) {
        if (aspect >= 1) { targetW = minZoomW; targetH = targetW / aspect; }
        else { targetH = minZoomH; targetW = targetH * aspect; }
      }

      targetW = Math.max(48, Math.round(targetW));
      targetH = Math.max(48, Math.round(targetH));
      if (targetW === oldW && targetH === oldH) return;

      var relX = typeof clientX === 'number' ? Math.max(0, Math.min(1, (clientX - geom.imgOffX) / Math.max(1, oldW))) : 0.5;
      var relY = typeof clientY === 'number' ? Math.max(0, Math.min(1, (clientY - geom.imgOffY) / Math.max(1, oldH))) : 0.5;
      geom.imgX = Math.round(geom.imgX - (targetW - oldW) * relX);
      geom.imgY = Math.round(geom.imgY - (targetH - oldH) * relY);
      geom.dispW = targetW;
      geom.dispH = targetH;
      applyLayout(true);
      var pct = Math.round((targetW / Math.max(1, IMG_W)) * 100);
      showHud(pct + '%');
    }

    function resetZoom100() {
      var wa = geom.workArea;
      var maxW = Math.round(wa.width * 0.88);
      var maxH = Math.round(wa.height * 0.88);
      var scale = Math.min(1, maxW / Math.max(1, IMG_W), maxH / Math.max(1, IMG_H));
      var targetW = Math.max(48, Math.round(IMG_W * scale));
      var targetH = Math.max(48, Math.round(IMG_H * scale));
      geom.imgX = Math.round(geom.imgX + (geom.dispW - targetW) / 2);
      geom.imgY = Math.round(geom.imgY + (geom.dispH - targetH) / 2);
      geom.dispW = targetW;
      geom.dispH = targetH;
      applyLayout(true);
      showHud(Math.round((targetW / Math.max(1, IMG_W)) * 100) + '%');
    }

    var toolBtns = document.querySelectorAll('#mainRow [data-tool]');
    for (var ti = 0; ti < toolBtns.length; ti++) {
      (function(btn) {
        btn.addEventListener('click', function() { setTool(btn.getAttribute('data-tool')); });
      })(toolBtns[ti]);
    }
    document.getElementById('btnEraserTool').addEventListener('dblclick', function(e) {
      e.stopPropagation();
      openClearModal();
    });

    var szBtns = document.querySelectorAll('#ctlStrokeWidth .sz-btn');
    for (var si = 0; si < szBtns.length; si++) {
      (function(btn) {
        btn.addEventListener('click', function() {
          state.strokeWidth = parseInt(btn.getAttribute('data-sz'), 10) || 4;
          for (var k = 0; k < szBtns.length; k++) szBtns[k].classList.toggle('active', szBtns[k] === btn);
        });
      })(szBtns[si]);
    }

    document.getElementById('inpMainColor').addEventListener('input', function(e) {
      var v = e.target.value;
      if (state.tool === 'cover') state.coverColor = v; else state.color = v;
      document.getElementById('chipMainColor').style.background = v;
    });
    document.getElementById('inpShapeFill').addEventListener('input', function(e) {
      state.fillColor = e.target.value;
      document.getElementById('chipShapeFill').style.background = e.target.value;
      if (state.fillOpacity === 0) {
        state.fillOpacity = 0.35;
        document.getElementById('rngShapeOpacity').value = '35';
        document.getElementById('lblShapeOpacity').textContent = '35%';
      }
    });
    document.getElementById('rngShapeOpacity').addEventListener('input', function(e) {
      var v = parseInt(e.target.value, 10) || 0;
      state.fillOpacity = v / 100;
      document.getElementById('lblShapeOpacity').textContent = v + '%';
    });
    document.getElementById('selFontFamily').addEventListener('change', function(e) { state.fontFamily = e.target.value; });
    document.getElementById('selFontSize').addEventListener('change', function(e) { state.fontSize = parseInt(e.target.value, 10) || 22; });
    document.getElementById('inpTextBg').addEventListener('input', function(e) {
      state.textBgColor = e.target.value;
      document.getElementById('chipTextBg').style.background = e.target.value;
      if (state.textBgOpacity === 0) {
        state.textBgOpacity = 0.75;
        document.getElementById('rngTextBgOpacity').value = '75';
        document.getElementById('lblTextBgOpacity').textContent = '75%';
      }
    });
    document.getElementById('rngTextBgOpacity').addEventListener('input', function(e) {
      var v = parseInt(e.target.value, 10) || 0;
      state.textBgOpacity = v / 100;
      document.getElementById('lblTextBgOpacity').textContent = v + '%';
    });
    document.getElementById('rngBlurStrength').addEventListener('input', function(e) {
      state.blurStrength = parseInt(e.target.value, 10) || 14;
      document.getElementById('lblBlurStrength').textContent = String(state.blurStrength);
    });
    document.getElementById('rngEraserSize').addEventListener('input', function(e) {
      state.eraserSize = parseInt(e.target.value, 10) || 24;
      document.getElementById('lblEraserSize').textContent = state.eraserSize + 'px';
    });
    document.getElementById('inpStepVal').addEventListener('input', function(e) {
      state.stepValue = e.target.value || '1';
      document.getElementById('stepIconLbl').textContent = state.stepValue.length <= 2 ? state.stepValue : '#';
    });
    document.getElementById('rngStepSize').addEventListener('input', function(e) {
      state.stepSize = Math.max(20, Math.min(80, parseInt(e.target.value, 10) || 32));
      document.getElementById('lblStepSize').textContent = state.stepSize + 'px';
    });
    document.getElementById('btnStepReset').addEventListener('click', function() {
      state.stepValue = '1';
      document.getElementById('inpStepVal').value = '1';
      document.getElementById('stepIconLbl').textContent = '1';
    });

    document.getElementById('btnUndo').addEventListener('click', function() {
      if (!state.annotations.length) return;
      state.redoStack.push(state.annotations.slice());
      state.annotations = state.annotations.slice(0, -1);
      render(false);
    });
    document.getElementById('btnRedo').addEventListener('click', function() {
      if (!state.redoStack.length) return;
      state.annotations = state.redoStack.pop();
      render(false);
    });
    document.getElementById('btnClearAll').addEventListener('click', openClearModal);
    document.getElementById('btnClearCancel').addEventListener('click', closeClearModal);
    document.getElementById('btnClearConfirm').addEventListener('click', function() {
      if (state.annotations.length) {
        state.redoStack.push(state.annotations.slice());
        state.annotations = [];
        state.selectedId = null;
      }
      closeClearModal();
      render(false);
    });
    document.getElementById('inlineOk').addEventListener('click', commitInline);
    document.getElementById('inlineCancel').addEventListener('click', closeInline);
    document.getElementById('inlineInput').addEventListener('keydown', function(e) {
      if (e.key === 'Enter') { e.preventDefault(); commitInline(); }
      else if (e.key === 'Escape') { e.preventDefault(); closeInline(); }
    });

    document.getElementById('btnResetZoom').addEventListener('click', resetZoom100);
    document.getElementById('btnCloseWin').addEventListener('click', closePinWindow);

    async function doCopy() {
      var png = flattenPng();
      if (window.electronAPI && typeof window.electronAPI.writeClipboardImage === 'function') {
        await window.electronAPI.writeClipboardImage(png);
        showHud('已复制');
        return;
      }
      if (window.obox && window.obox.env && window.obox.env.clipboard && window.obox.env.clipboard.writeImage) {
        await window.obox.env.clipboard.writeImage(png);
        showHud('已复制');
      }
    }

    async function doSave() {
      var png = flattenPng();
      if (window.electronAPI && window.electronAPI.showSaveDialog && window.electronAPI.fsWriteBase64File) {
        var dlg = await window.electronAPI.showSaveDialog({
          title: '保存贴图',
          defaultPath: 'pin-' + Date.now() + '.png',
          filters: [{ name: 'PNG Image', extensions: ['png'] }]
        });
        if (dlg && !dlg.canceled && dlg.filePath) {
          var b64 = png.replace(/^data:image\/[a-zA-Z0-9+.-]+;base64,/, '');
          await window.electronAPI.fsWriteBase64File(dlg.filePath, b64);
          showHud('已保存');
        }
        return;
      }
      var res = await execHostCmd('screenshots.saveDataUrl', { dataUrl: png, prefix: 'pin' });
      if (res && res.ok) showHud('已保存');
    }

    document.getElementById('btnCopyOut').addEventListener('click', doCopy);
    document.getElementById('btnSaveOut').addEventListener('click', doSave);

    floatToolbar.addEventListener('mousedown', function(e) { e.stopPropagation(); });
    floatToolbar.addEventListener('contextmenu', function(e) { e.preventDefault(); e.stopPropagation(); });

    stage.addEventListener('mousedown', function(e) {
      if (e.target === stage && state.toolbarOpen) {
        setToolbarOpen(false);
      }
    });
    stage.addEventListener('contextmenu', function(e) {
      e.preventDefault();
      if (state.inlineState) { closeInline(); return; }
      setToolbarOpen(!state.toolbarOpen);
    });

    pinBox.addEventListener('contextmenu', function(e) {
      e.preventDefault();
      e.stopPropagation();
      if (state.inlineState) { closeInline(); return; }
      setToolbarOpen(!state.toolbarOpen);
    });

    pinBox.addEventListener('wheel', function(e) {
      e.preventDefault();
      e.stopPropagation();
      if (e.altKey) {
        state.opacity = Math.max(0.25, Math.min(1, state.opacity + (e.deltaY < 0 ? 0.08 : -0.08)));
        canvas.style.opacity = String(state.opacity);
        showHud('透明度 ' + Math.round(state.opacity * 100) + '%');
        return;
      }
      var factor = e.deltaY < 0 ? 1.12 : (1 / 1.12);
      zoomByFactor(factor, e.clientX, e.clientY);
    }, { passive: false });

    canvas.addEventListener('mousedown', function(e) {
      if (e.button !== 0) return;
      if (state.inlineState) commitInline();

      if (!state.tool) {
        if (!geom.initialized) {
          geom.winX = typeof window.screenX === 'number' ? window.screenX : geom.winX;
          geom.winY = typeof window.screenY === 'number' ? window.screenY : geom.winY;
          geom.imgX = geom.winX + geom.imgOffX;
          geom.imgY = geom.winY + geom.imgOffY;
          geom.initialized = true;
        }
        state.winDrag = {
          startScreenX: e.screenX,
          startScreenY: e.screenY,
          originImgX: geom.imgX,
          originImgY: geom.imgY,
          originWinX: geom.winX,
          originWinY: geom.winY
        };
        pinBox.classList.add('dragging');
        return;
      }

      var pt = getImgPoint(e);
      if (state.tool === 'select') {
        var hit = null;
        for (var i = state.annotations.length - 1; i >= 0; i--) {
          if (hitTest(state.annotations[i], pt.x, pt.y)) { hit = state.annotations[i]; break; }
        }
        if (hit) {
          state.selectedId = hit.id;
          state.dragMove = { id: hit.id, lastX: pt.x, lastY: pt.y };
        } else {
          state.selectedId = null;
        }
        render(false);
        return;
      }
      if (state.tool === 'step') {
        state.redoStack = [];
        state.annotations.push({
          id: 'a-' + Date.now(), type: 'step', x: pt.x, y: pt.y,
          text: state.stepValue || '1', color: state.color,
          stepSize: state.stepSize,
          radius: state.stepSize / 2
        });
        state.stepValue = nextStepVal(state.stepValue);
        document.getElementById('inpStepVal').value = state.stepValue;
        document.getElementById('stepIconLbl').textContent = state.stepValue.length <= 2 ? state.stepValue : '#';
        render(false);
        return;
      }
      if (state.tool === 'text') {
        openInline('new-text', pt.x, pt.y, '');
        return;
      }
      if (state.tool === 'eraser') {
        state.draft = { id: 'a-' + Date.now(), type: 'eraser', eraserSize: state.eraserSize, points: [pt] };
        render(false);
        return;
      }
      if (state.tool === 'pen' || state.tool === 'highlighter') {
        state.draft = { id: 'a-' + Date.now(), type: state.tool, color: state.color, strokeWidth: state.strokeWidth, points: [pt] };
        render(false);
        return;
      }
      if (state.tool === 'line' || state.tool === 'arrow') {
        state.draft = { id: 'a-' + Date.now(), type: state.tool, color: state.color, strokeWidth: state.strokeWidth, x: pt.x, y: pt.y, x2: pt.x, y2: pt.y };
        render(false);
        return;
      }
      state.draft = {
        id: 'a-' + Date.now(),
        type: state.tool,
        color: state.tool === 'cover' ? state.coverColor : state.color,
        strokeWidth: state.strokeWidth,
        fillColor: state.fillColor,
        fillOpacity: state.fillOpacity,
        strength: state.blurStrength,
        x: pt.x, y: pt.y, w: 0, h: 0
      };
      render(false);
    });

    canvas.addEventListener('dblclick', function(e) {
      if (!state.toolbarOpen) return;
      var pt = getImgPoint(e);
      for (var i = state.annotations.length - 1; i >= 0; i--) {
        var a = state.annotations[i];
        if ((a.type === 'text' || a.type === 'step') && hitTest(a, pt.x, pt.y)) {
          openInline(a.type === 'text' ? 'edit-text' : 'edit-step', a.x, a.y, a.text || '', a.id);
          return;
        }
      }
    });

    window.addEventListener('mousemove', function(e) {
      if (state.winDrag) {
        var dx = e.screenX - state.winDrag.startScreenX;
        var dy = e.screenY - state.winDrag.startScreenY;
        geom.imgX = state.winDrag.originImgX + dx;
        geom.imgY = state.winDrag.originImgY + dy;
        var nx = state.winDrag.originWinX + dx;
        var ny = state.winDrag.originWinY + dy;
        if (!boundsTimer) {
          boundsTimer = requestAnimationFrame(function() {
            boundsTimer = null;
            pushWindowBounds(nx, ny, geom.winW, geom.winH);
          });
        }
        return;
      }

      var pt = getImgPoint(e);
      state.cursorPt = pt;
      if (state.dragMove) {
        var item = state.annotations.find(function(x) { return x.id === state.dragMove.id; });
        if (item) {
          translateAnn(item, pt.x - state.dragMove.lastX, pt.y - state.dragMove.lastY);
          state.dragMove.lastX = pt.x;
          state.dragMove.lastY = pt.y;
          render(false);
        }
        return;
      }
      if (!state.draft) {
        if (state.tool === 'eraser') render(false);
        return;
      }
      if (state.draft.type === 'pen' || state.draft.type === 'highlighter' || state.draft.type === 'eraser') {
        state.draft.points.push(pt);
      } else if (state.draft.type === 'line' || state.draft.type === 'arrow') {
        state.draft.x2 = pt.x; state.draft.y2 = pt.y;
      } else {
        state.draft.w = pt.x - state.draft.x;
        state.draft.h = pt.y - state.draft.y;
      }
      render(false);
    });

    window.addEventListener('mouseup', function() {
      if (state.winDrag) {
        state.winDrag = null;
        pinBox.classList.remove('dragging');
        syncBoundsFromNative();
        return;
      }
      if (state.dragMove) { state.dragMove = null; return; }
      if (!state.draft) return;
      var d = state.draft;
      state.draft = null;
      var valid = true;
      if (d.type === 'line' || d.type === 'arrow') {
        valid = Math.hypot(d.x2 - d.x, d.y2 - d.y) >= 3;
      } else if (d.type === 'rect' || d.type === 'roundRect' || d.type === 'ellipse' || d.type === 'blur' || d.type === 'mosaic' || d.type === 'cover') {
        valid = Math.abs(d.w) >= 3 && Math.abs(d.h) >= 3;
      }
      if (valid) {
        state.redoStack = [];
        state.annotations.push(d);
      }
      render(false);
    });

    window.addEventListener('keydown', function(e) {
      if (state.inlineState) return;
      if (e.key === 'Escape') {
        if (document.getElementById('clearModal').classList.contains('visible')) {
          closeClearModal();
        } else if (state.tool) {
          setTool(null);
        } else if (state.toolbarOpen) {
          setToolbarOpen(false);
        } else {
          closePinWindow();
        }
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'z') {
        e.preventDefault();
        if (e.shiftKey) document.getElementById('btnRedo').click();
        else document.getElementById('btnUndo').click();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'y') {
        e.preventDefault();
        document.getElementById('btnRedo').click();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'c') {
        e.preventDefault();
        doCopy();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
        e.preventDefault();
        doSave();
      } else if (e.key === '0' && !e.ctrlKey && !e.metaKey) {
        resetZoom100();
      } else if ((e.key === 'Delete' || e.key === 'Backspace') && state.selectedId) {
        state.redoStack.push(state.annotations.slice());
        state.annotations = state.annotations.filter(function(x) { return x.id !== state.selectedId; });
        state.selectedId = null;
        render(false);
      }
    });

    baseImg.onload = function() {
      IMG_W = baseImg.naturalWidth || IMG_W;
      IMG_H = baseImg.naturalHeight || IMG_H;
      canvas.width = IMG_W;
      canvas.height = IMG_H;
      baseCanvas.width = IMG_W;
      baseCanvas.height = IMG_H;
      annotLayer.width = IMG_W;
      annotLayer.height = IMG_H;
      baseCanvas.getContext('2d').drawImage(baseImg, 0, 0);
      applyLayout(false);
      syncBoundsFromNative();
      render(false);
    };
    baseImg.src = IMG_DATA_URL;
  })();
  </script>
</body>
</html>"##;

    template
        .replace("__DATA_URL__", data_url)
        .replace("__IMG_W__", &width.to_string())
        .replace("__IMG_H__", &height.to_string())
        .replace("__INIT_W__", &init_w.to_string())
        .replace("__INIT_H__", &init_h.to_string())
}

fn open_pin_window(
    obox: &OboxApi,
    data_url: &str,
    img_w: u32,
    img_h: u32,
    preferred_bounds: Option<RectI32>,
) {
    let (screen_w, screen_h) = Monitor::all()
        .ok()
        .and_then(|ms| {
            ms.iter()
                .find(|m| m.is_primary().unwrap_or(false))
                .or_else(|| ms.first())
                .map(|m| {
                    let sf = m.scale_factor().unwrap_or(1.0).max(1.0) as f64;
                    let lw = (m.width().unwrap_or(1440) as f64 / sf).round() as u32;
                    let lh = (m.height().unwrap_or(900) as f64 / sf).round() as u32;
                    (lw.clamp(800, 3840), lh.clamp(600, 2160))
                })
        })
        .unwrap_or((1440, 900));

    let max_w = ((screen_w as f64) * 0.84).round().clamp(480.0, 1600.0);
    let max_h = ((screen_h as f64) * 0.84).round().clamp(420.0, 1080.0);

    let aspect = (img_w.max(1) as f64) / (img_h.max(1) as f64);
    let (base_w, base_h) = if let Some(b) = preferred_bounds.filter(|b| img_h <= img_w.saturating_mul(2)) {
        (b.width.max(48) as f64, b.height.max(48) as f64)
    } else {
        (img_w.max(48) as f64, img_h.max(48) as f64)
    };
    let scale = (max_w / base_w).min(max_h / base_h).min(1.0);
    let mut win_w = (base_w * scale).round().max(48.0) as u32;
    let mut win_h = ((win_w as f64) / aspect).round().max(48.0) as u32;
    if win_h as f64 > max_h {
        win_h = max_h as u32;
        win_w = ((win_h as f64) * aspect).round().max(48.0) as u32;
    }

    let init_x = preferred_bounds
        .map(|b| b.x)
        .unwrap_or_else(|| ((screen_w.saturating_sub(win_w)) / 2) as i32);
    let init_y = preferred_bounds
        .map(|b| b.y)
        .unwrap_or_else(|| ((screen_h.saturating_sub(win_h)) / 2) as i32);

    let html = build_pin_window_html(data_url, img_w, img_h, win_w, win_h);
    let _ = obox.window.open_window(&OpenNewWindowOptions {
        id: Some(format!("screenshots-pin-{}", now_ms())),
        title: format!("贴图 {}×{}", img_w, img_h),
        icon: Some("Pin".to_string()),
        target: Some("floating".to_string()),
        width: Some(win_w),
        height: Some(win_h),
        min_width: Some(48),
        min_height: Some(48),
        x: Some(init_x),
        y: Some(init_y),
        resizable: Some(false),
        always_on_top: Some(true),
        frame: Some(false),
        transparent: Some(true),
        has_shadow: Some(false),
        html: Some(html),
        ..Default::default()
    });
}

fn open_scroll_annotate_window(
    obox: &OboxApi,
    data_url: &str,
    img_w: u32,
    img_h: u32,
    region_bounds: Option<RectI32>,
) {
    let (mon_x, mon_y, mon_w, mon_h) = Monitor::all()
        .ok()
        .and_then(|ms| ms.into_iter().next())
        .map(|m| {
            (
                m.x().unwrap_or(0),
                m.y().unwrap_or(0),
                m.width().unwrap_or(1440).max(800),
                m.height().unwrap_or(900).max(600),
            )
        })
        .unwrap_or((0, 0, 1440, 900));
    let max_w = ((mon_w as f64) * 0.82).round() as u32;
    let max_h = ((mon_h as f64) * 0.84).round() as u32;
    let desired_w = region_bounds
        .map(|b| b.width.max(img_w.min(960)))
        .unwrap_or(img_w)
        .saturating_add(48);
    let desired_h = img_h.saturating_add(112);
    let win_w = desired_w.clamp(680, max_w.max(680));
    let win_h = desired_h.clamp(460, max_h.max(460));
    let cx = mon_x + ((mon_w.saturating_sub(win_w)) / 2) as i32;
    let cy = mon_y + ((mon_h.saturating_sub(win_h)) / 2) as i32;

    let html = build_interactive_image_window_html(data_url, img_w, img_h, true);
    let _ = obox.window.open_window(&OpenNewWindowOptions {
        id: Some(format!("screenshots-scroll-annot-{}", now_ms())),
        title: format!("滚动截屏标注 {}×{}", img_w, img_h),
        icon: Some("ScrollText".to_string()),
        target: Some("floating".to_string()),
        width: Some(win_w),
        height: Some(win_h),
        x: Some(cx),
        y: Some(cy),
        resizable: Some(true),
        always_on_top: Some(true),
        frame: Some(false),
        html: Some(html),
        ..Default::default()
    });
}

// ============================================================================
// Fullscreen Multi-Screen Overlay Workflow Dispatcher
// ============================================================================

fn run_overlay_workflow(obox: &OboxApi, ext_id: &str, mode: &str) -> Result<Value, String> {
    let cfg = load_config(obox, ext_id);
    let sel = obox.env.select_screen_region(json!({
        "mode": mode,
        "defaultColor": cfg.get("defaultColor").and_then(Value::as_str).unwrap_or("#ef4444"),
        "defaultStrokeWidth": cfg.get("defaultStrokeWidth").and_then(Value::as_u64).unwrap_or(3),
        "defaultAction": cfg.get("defaultCaptureAction").and_then(Value::as_str).unwrap_or("copy"),
        "maskOpacity": cfg.get("maskOpacity").and_then(Value::as_f64).unwrap_or(0.40),
        "blurStrength": cfg.get("blurStrength").and_then(Value::as_u64).unwrap_or(14),
        "mosaicBlockSize": cfg.get("mosaicBlockSize").and_then(Value::as_u64).unwrap_or(14),
        "coverColor": cfg.get("coverColor").and_then(Value::as_str).unwrap_or("#0f172a")
    }))?;
    if sel.get("canceled").and_then(Value::as_bool).unwrap_or(true)
        || !sel.get("ok").and_then(Value::as_bool).unwrap_or(false)
    {
        return Ok(json!({ "ok": false, "canceled": true }));
    }

    let action = sel
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or(match mode {
            "record" => "record",
            "scroll" => "scroll",
            "ocr" => "ocr",
            _ => cfg.get("defaultCaptureAction").and_then(Value::as_str).unwrap_or("copy"),
        })
        .to_string();

    let spec = parse_capture_spec(&sel);
    let show_notif = cfg.get("showNotification").and_then(Value::as_bool).unwrap_or(true);

    // Recording starts immediately in Rust with click-through dashed red border + privacy masks
    if action == "record" || mode == "record" {
        let resolution = cfg
            .get("resolution")
            .and_then(Value::as_str)
            .unwrap_or("source");
        let fps = cfg.get("fps").and_then(Value::as_u64).unwrap_or(24) as u32;
        let bitrate_mode = cfg
            .get("bitrateMode")
            .and_then(Value::as_str)
            .unwrap_or("high");
        let save_dir = cfg.get("recordingSaveDirectory").and_then(Value::as_str);
        let fallback_save_dir = cfg.get("saveDirectory").and_then(Value::as_str);
        let show_border = cfg
            .get("showRecordingBorder")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let indicator_bounds = if spec.all_monitors {
            None
        } else {
            spec.global_bounds
        };
        let started = match start_native_recording(
            obox,
            spec,
            resolution,
            fps,
            bitrate_mode,
            indicator_bounds,
            save_dir,
            fallback_save_dir,
            show_border,
        ) {
            Ok(v) => v,
            Err(err) => {
                let _ = obox.window.show_notification(&ShowNotificationOptions {
                    title: Some("区域录屏启动失败".to_string()),
                    body: Some(err.clone()),
                    tone: Some("error".to_string()),
                    icon: Some("Video".to_string()),
                    duration_ms: Some(4500),
                    ..Default::default()
                });
                return Err(err);
            }
        };
        set_pending_action(json!({
            "action": "recording-active",
            "selection": sel,
            "recording": started
        }));
        obox.apps.open(APP_ID, Some("window"));
        return Ok(started);
    }

    // Auto-scroll capture: immediately simulate slow downward scrolling and open Stop HUD outside region
    if action == "scroll" || mode == "scroll" {
        let interval_ms = cfg
            .get("scrollAutoIntervalMs")
            .and_then(Value::as_u64)
            .unwrap_or(360);
        let step_ticks = cfg
            .get("scrollStepTicks")
            .and_then(Value::as_i64)
            .unwrap_or(120) as i32;
        let max_ov = cfg
            .get("scrollMaxOverlap")
            .and_then(Value::as_f64)
            .unwrap_or(0.75);
        let region_bounds = spec.global_bounds;
        let started = start_auto_scroll_session(
            obox,
            spec,
            region_bounds,
            interval_ms,
            step_ticks,
            max_ov,
        )?;
        return Ok(started);
    }

    // Native Rust multi-monitor capture of the exact selected region
    let mut frame = capture_spec_rgba(&spec)?;

    // 1. Apply any blur / mosaic / cover effectRegions drawn directly on the live mask
    if let Some(arr) = sel.get("effectRegions").and_then(Value::as_array) {
        let effect_masks: Vec<MaskRegion> = arr
            .iter()
            .enumerate()
            .map(|(i, v)| parse_mask_from_value(v, format!("fx-{i}")))
            .collect();
        if !effect_masks.is_empty() {
            apply_masks_to_frame(&mut frame, &effect_masks);
        }
    }

    // 2. Alpha-composite raster annotations (shapes, arrows, text, numbered badges, highlighter, cover)
    if let Some(overlay_url) = sel
        .get("overlayDataUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if let Ok(ov_frame) = decode_png_data_url(overlay_url) {
            composite_rgba_over(&mut frame, &ov_frame);
        }
    }

    let png_bytes = encode_png_bytes(frame.width, frame.height, &frame.rgba)?;
    let data_url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&png_bytes)
    );
    save_capture_history_entry(
        obox,
        ext_id,
        if action == "ocr" { "ocr" } else { "screenshot" },
        &format!("{}×{}", frame.width, frame.height),
        frame.width,
        frame.height,
        &data_url,
    );

    match action.as_str() {
        "copy" => {
            let _ = obox.env.clipboard.write_image(&data_url);
            if show_notif {
                let _ = obox.window.show_notification(&ShowNotificationOptions {
                    title: Some("截图已复制到剪贴板".to_string()),
                    body: Some(format!("尺寸 {} × {} px", frame.width, frame.height)),
                    tone: Some("success".to_string()),
                    icon: Some("Camera".to_string()),
                    duration_ms: Some(2600),
                    ..Default::default()
                });
            }
            Ok(json!({
                "ok": true,
                "action": "copy",
                "width": frame.width,
                "height": frame.height
            }))
        }
        "save" => {
            let prefix = cfg
                .get("fileNamePrefix")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("screenshot");
            let img_fmt = cfg
                .get("imageFormat")
                .and_then(Value::as_str)
                .unwrap_or("png");
            let is_jpeg = img_fmt.eq_ignore_ascii_case("jpeg") || img_fmt.eq_ignore_ascii_case("jpg");
            let ext = if is_jpeg { "jpg" } else { "png" };
            let file_name = format!("{prefix}-{}.{ext}", now_ms());
            let save_dir = cfg
                .get("saveDirectory")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let default_path = if !save_dir.is_empty() && Path::new(save_dir).is_dir() {
                Path::new(save_dir).join(&file_name).to_string_lossy().to_string()
            } else {
                file_name
            };
            let filter = if is_jpeg {
                FileDialogFilter {
                    name: "JPEG Image".to_string(),
                    extensions: vec!["jpg".to_string(), "jpeg".to_string()],
                }
            } else {
                FileDialogFilter {
                    name: "PNG Image".to_string(),
                    extensions: vec!["png".to_string()],
                }
            };
            let picked = obox.window.show_save_dialog(Some(&SaveDialogOptions {
                title: Some("保存截图".to_string()),
                default_path: Some(default_path),
                filters: Some(vec![filter]),
            }));
            if let Some(save_path) = picked {
                let out_bytes = if is_jpeg || save_path.to_lowercase().ends_with(".jpg") || save_path.to_lowercase().ends_with(".jpeg") {
                    let q = cfg.get("jpegQuality").and_then(Value::as_u64).unwrap_or(92).clamp(50, 100) as u8;
                    let mut rgb = Vec::with_capacity((frame.width as usize) * (frame.height as usize) * 3);
                    rgba_to_scaled_rgb(&frame.rgba, frame.width, frame.height, frame.width, frame.height, &mut rgb);
                    let mut jpg = Vec::with_capacity(128 * 1024);
                    encode_rgb_to_jpeg(&rgb, frame.width, frame.height, q, &mut jpg)?;
                    jpg
                } else {
                    png_bytes
                };
                fs::write(&save_path, &out_bytes)
                    .map_err(|e| format!("Failed to save image file: {e}"))?;
                if cfg.get("autoCopyOnSave").and_then(Value::as_bool).unwrap_or(false) {
                    let _ = obox.env.clipboard.write_image(&data_url);
                }
                let save_path_posix = normalize_posix_path(&save_path);
                if show_notif {
                    let _ = obox.window.show_notification(&ShowNotificationOptions {
                        title: Some("截图已保存".to_string()),
                        body: Some(save_path_posix.clone()),
                        tone: Some("success".to_string()),
                        icon: Some("Download".to_string()),
                        duration_ms: Some(3000),
                        ..Default::default()
                    });
                }
                Ok(json!({
                    "ok": true,
                    "action": "save",
                    "filePath": save_path_posix,
                    "width": frame.width,
                    "height": frame.height
                }))
            } else {
                Ok(json!({ "ok": false, "canceled": true, "action": "save" }))
            }
        }
        "pin" => {
            open_pin_window(obox, &data_url, frame.width, frame.height, spec.global_bounds);
            Ok(json!({
                "ok": true,
                "action": "pin",
                "width": frame.width,
                "height": frame.height
            }))
        }
        "ocr" => {
            set_pending_action(json!({
                "action": "ocr",
                "dataUrl": data_url,
                "width": frame.width,
                "height": frame.height,
                "selection": sel
            }));
            obox.apps.open(APP_ID, Some("window"));
            Ok(json!({
                "ok": true,
                "action": "ocr",
                "width": frame.width,
                "height": frame.height
            }))
        }
        "scroll" => {
            set_pending_action(json!({
                "action": "scroll",
                "dataUrl": data_url,
                "width": frame.width,
                "height": frame.height,
                "selection": sel
            }));
            obox.apps.open(APP_ID, Some("window"));
            Ok(json!({
                "ok": true,
                "action": "scroll",
                "width": frame.width,
                "height": frame.height
            }))
        }
        _ => {
            let cfg = load_config(obox, ext_id);
            if cfg
                .get("autoCopyOnCapture")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let _ = obox.env.clipboard.write_image(&data_url);
            }
            set_pending_action(json!({
                "action": "annotate",
                "dataUrl": data_url,
                "width": frame.width,
                "height": frame.height,
                "selection": sel
            }));
            obox.apps.open(APP_ID, Some("window"));
            Ok(json!({
                "ok": true,
                "action": "annotate",
                "width": frame.width,
                "height": frame.height
            }))
        }
    }
}

fn parse_ocr_translation_content(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    let json_candidate = if let Some(start) = trimmed.find('{') {
        if let Some(end) = trimmed.rfind('}') {
            if end > start {
                Some(&trimmed[start..=end])
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    if let Some(cand) = json_candidate {
        if let Ok(parsed) = serde_json::from_str::<Value>(cand) {
            let ocr = parsed
                .get("ocrText")
                .or_else(|| parsed.get("ocr"))
                .or_else(|| parsed.get("original"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let translated = parsed
                .get("translatedText")
                .or_else(|| parsed.get("translation"))
                .or_else(|| parsed.get("translated"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if !ocr.is_empty() || !translated.is_empty() {
                return (ocr, translated);
            }
        }
    }
    (String::new(), trimmed.to_string())
}

// ============================================================================
// Extension Activation & Deactivation
// ============================================================================

fn activate(ctx: &mut ExtensionContext, obox: &OboxApi) -> Result<Value, String> {
    let ext_id = ctx.extension_id.clone();
    if let Ok(mut guard) = storage_dir_slot().lock() {
        let resolved = expand_tilde_path(&ctx.global_storage_path);
        *guard = resolved.to_string_lossy().to_string();
    }
    init_database(obox, &ext_id);

    // Register global shortcuts (merged cleanly by ID with manifest.json)
    let shortcuts = [
        (
            "screenshots.kb.capture",
            "screenshots.capture",
            "区域截图与标注",
            "Ctrl+Shift+A",
            "Meta+Shift+A",
        ),
        (
            "screenshots.kb.scrollCapture",
            "screenshots.scrollCapture",
            "滚动长截图",
            "Ctrl+Shift+S",
            "Meta+Shift+S",
        ),
        (
            "screenshots.kb.recordRegion",
            "screenshots.recordRegion",
            "指定区域录屏",
            "Ctrl+Shift+R",
            "Meta+Shift+R",
        ),
        (
            "screenshots.kb.ocrTranslate",
            "screenshots.ocrTranslate",
            "截图 OCR 翻译",
            "Ctrl+Shift+T",
            "Meta+Shift+T",
        ),
    ];
    for (id, command, title, key, mac) in shortcuts {
        if let Ok(disp) = obox.keybindings.register(&KeybindingRegistration {
            id: Some(id.to_string()),
            command: command.to_string(),
            title: Some(Value::String(title.to_string())),
            key: key.to_string(),
            mac: Some(mac.to_string()),
            scope: Some("global".to_string()),
            args: None,
        }) {
            ctx.subscriptions.push(disp);
        }
    }

    // Register SINGLE-ROW icon-only tray right-click action bar (hover shows name + shortcut)
    if let Ok(disp) = obox.tray.register_menu_item(&TrayMenuItemRegistration {
        id: "screenshots.tray.bar".to_string(),
        label: Value::String("截图工具 Screenshots".to_string()),
        order: Some(20),
        separator_before: Some(true),
        separator_after: Some(true),
        actions: Some(vec![
            TrayMenuActionItem {
                id: "screenshots.tray.capture".to_string(),
                label: Value::String("区域截图".to_string()),
                icon: "Camera".to_string(),
                shortcut: Some("Ctrl+Shift+A".to_string()),
                command: "screenshots.capture".to_string(),
                ..Default::default()
            },
            TrayMenuActionItem {
                id: "screenshots.tray.scroll".to_string(),
                label: Value::String("滚动长截图".to_string()),
                icon: "ScrollText".to_string(),
                shortcut: Some("Ctrl+Shift+S".to_string()),
                command: "screenshots.scrollCapture".to_string(),
                ..Default::default()
            },
            TrayMenuActionItem {
                id: "screenshots.tray.record".to_string(),
                label: Value::String("区域录屏".to_string()),
                icon: "Video".to_string(),
                shortcut: Some("Ctrl+Shift+R".to_string()),
                command: "screenshots.recordRegion".to_string(),
                ..Default::default()
            },
            TrayMenuActionItem {
                id: "screenshots.tray.ocr".to_string(),
                label: Value::String("AI OCR 翻译".to_string()),
                icon: "Languages".to_string(),
                shortcut: Some("Ctrl+Shift+T".to_string()),
                command: "screenshots.ocrTranslate".to_string(),
                ..Default::default()
            },
            TrayMenuActionItem {
                id: "screenshots.tray.open".to_string(),
                label: Value::String("打开截图工作台".to_string()),
                icon: "Scissors".to_string(),
                shortcut: None,
                command: "screenshots.open".to_string(),
                ..Default::default()
            },
        ]),
        ..Default::default()
    }) {
        ctx.subscriptions.push(disp);
    }

    // Open studio window
    {
        let apps = obox.apps.clone();
        let d = obox.commands.register_command("screenshots.open", move |_| {
            apps.open(APP_ID, Some("window"));
            Ok(json!({ "ok": true, "opened": APP_ID }))
        });
        ctx.subscriptions.push(d);
    }

    // Live multi-screen transparent mask overlay commands
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.capture", move |_| {
                run_overlay_workflow(&obox_c, &eid, "capture")
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.scrollCapture", move |_| {
                run_overlay_workflow(&obox_c, &eid, "scroll")
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.recordRegion", move |_| {
                run_overlay_workflow(&obox_c, &eid, "record")
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.recordScreen", move |args| {
                let opts = args.first().cloned().unwrap_or_else(|| json!({}));
                let cfg = load_config(&obox_c, &eid);
                let resolution = opts
                    .get("resolution")
                    .and_then(Value::as_str)
                    .or_else(|| cfg.get("resolution").and_then(Value::as_str))
                    .unwrap_or("source");
                let fps = opts
                    .get("fps")
                    .and_then(Value::as_u64)
                    .or_else(|| cfg.get("fps").and_then(Value::as_u64))
                    .unwrap_or(24) as u32;
                let bitrate_mode = opts
                    .get("bitrateMode")
                    .and_then(Value::as_str)
                    .or_else(|| cfg.get("bitrateMode").and_then(Value::as_str))
                    .unwrap_or("high");
                let spec = parse_capture_spec(&opts);
                let save_dir = cfg.get("recordingSaveDirectory").and_then(Value::as_str);
                let fallback_save_dir = cfg.get("saveDirectory").and_then(Value::as_str);
                let show_border = cfg
                    .get("showRecordingBorder")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let started = start_native_recording(
                    &obox_c,
                    spec,
                    resolution,
                    fps,
                    bitrate_mode,
                    None,
                    save_dir,
                    fallback_save_dir,
                    show_border,
                )?;
                set_pending_action(json!({
                    "action": "recording-active",
                    "recording": started
                }));
                obox_c.apps.open(APP_ID, Some("window"));
                Ok(started)
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.ocrTranslate", move |_| {
                run_overlay_workflow(&obox_c, &eid, "ocr")
            });
        ctx.subscriptions.push(d);
    }

    // Native Rust multi-monitor query & direct capture commands
    {
        let d = obox
            .commands
            .register_command("screenshots.listMonitors", move |_| list_monitors_json());
        ctx.subscriptions.push(d);
    }
    {
        let d = obox
            .commands
            .register_command("screenshots.captureRegion", move |args| {
                let payload = args.first().cloned().unwrap_or_else(|| json!({}));
                let spec = parse_capture_spec(&payload);
                let frame = capture_spec_rgba(&spec)?;
                let data_url = encode_png_data_url(frame.width, frame.height, &frame.rgba)?;
                Ok(json!({
                    "ok": true,
                    "dataUrl": data_url,
                    "width": frame.width,
                    "height": frame.height
                }))
            });
        ctx.subscriptions.push(d);
    }

    // Native Rust MJPEG AVI recording lifecycle commands
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.startRecording", move |args| {
                let payload = args.first().cloned().unwrap_or_else(|| json!({}));
                let cfg = load_config(&obox_c, &eid);
                let resolution = payload
                    .get("resolution")
                    .and_then(Value::as_str)
                    .or_else(|| cfg.get("resolution").and_then(Value::as_str))
                    .unwrap_or("source");
                let fps = payload
                    .get("fps")
                    .and_then(Value::as_u64)
                    .or_else(|| cfg.get("fps").and_then(Value::as_u64))
                    .unwrap_or(24) as u32;
                let bitrate_mode = payload
                    .get("bitrateMode")
                    .and_then(Value::as_str)
                    .or_else(|| cfg.get("bitrateMode").and_then(Value::as_str))
                    .unwrap_or("high");
                let spec = parse_capture_spec(&payload);
                let indicator_bounds = if spec.all_monitors {
                    None
                } else {
                    spec.global_bounds
                };
                let save_dir = cfg.get("recordingSaveDirectory").and_then(Value::as_str);
                let fallback_save_dir = cfg.get("saveDirectory").and_then(Value::as_str);
                let show_border = cfg
                    .get("showRecordingBorder")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                start_native_recording(
                    &obox_c,
                    spec,
                    resolution,
                    fps,
                    bitrate_mode,
                    indicator_bounds,
                    save_dir,
                    fallback_save_dir,
                    show_border,
                )
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.pauseRecording", move |_| {
                let mut ok = false;
                if let Ok(guard) = recording_slot().lock() {
                    if let Some(rec) = guard.as_ref() {
                        rec.shared.paused_flag.store(true, Ordering::SeqCst);
                        ok = true;
                    }
                }
                if ok {
                    sync_active_recording_indicator(&obox_c);
                }
                Ok(json!({ "ok": ok, "paused": ok }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.resumeRecording", move |_| {
                let mut ok = false;
                if let Ok(guard) = recording_slot().lock() {
                    if let Some(rec) = guard.as_ref() {
                        rec.shared.paused_flag.store(false, Ordering::SeqCst);
                        ok = true;
                    }
                }
                if ok {
                    sync_active_recording_indicator(&obox_c);
                }
                Ok(json!({ "ok": ok, "paused": false }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.togglePauseRecording", move |_| {
                let mut ok = false;
                let mut next_paused = false;
                if let Ok(guard) = recording_slot().lock() {
                    if let Some(rec) = guard.as_ref() {
                        let cur = rec.shared.paused_flag.load(Ordering::SeqCst);
                        next_paused = !cur;
                        rec.shared.paused_flag.store(next_paused, Ordering::SeqCst);
                        ok = true;
                    }
                }
                if ok {
                    sync_active_recording_indicator(&obox_c);
                }
                Ok(json!({ "ok": ok, "paused": next_paused }))
            });
        ctx.subscriptions.push(d);
    }
    // Real-time Recording Privacy Masks (Blur / Cover / Mosaic) — add, screen-pick, update, remove, clear
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.addRecordingMask", move |args| {
                let payload = args.first().cloned().unwrap_or_else(|| json!({}));
                let mask = parse_mask_from_value(&payload, format!("mask-{}", now_ms()));
                let mask_json = mask_to_json(&mask);
                let updated = mutate_masks(&obox_c, |list| {
                    list.push(mask);
                });
                Ok(json!({
                    "ok": true,
                    "mask": mask_json,
                    "masks": masks_to_json(&updated)
                }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.pickRecordingMask", move |args| {
                let payload = args.first().cloned().unwrap_or_else(|| json!({}));
                let cfg = load_config(&obox_c, &eid);
                let kind = payload
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("blur");
                let sel = obox_c.env.select_screen_region(json!({
                    "mode": "mask",
                    "maskKind": kind,
                    "coverColor": payload
                        .get("color")
                        .and_then(Value::as_str)
                        .or_else(|| cfg.get("coverColor").and_then(Value::as_str))
                        .unwrap_or("#0f172a")
                }))?;
                if sel.get("canceled").and_then(Value::as_bool).unwrap_or(true)
                    || !sel.get("ok").and_then(Value::as_bool).unwrap_or(false)
                {
                    return Ok(json!({ "ok": false, "canceled": true }));
                }
                let picked_bounds = sel.get("bounds").and_then(|b| {
                    Some(RectI32 {
                        x: b.get("x")?.as_i64()? as i32,
                        y: b.get("y")?.as_i64()? as i32,
                        width: b.get("width")?.as_u64()? as u32,
                        height: b.get("height")?.as_u64()? as u32,
                    })
                });
                let Some(pb) = picked_bounds else {
                    return Ok(json!({ "ok": false, "error": "Invalid picked mask bounds" }));
                };
                // Compute normalized 0..1 coordinates against the active recording region (or displayBounds fallback)
                let ref_bounds = recording_slot()
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().and_then(|r| r.shared.region_bounds))
                    .or_else(|| {
                        sel.get("displayBounds").and_then(|b| {
                            Some(RectI32 {
                                x: b.get("x")?.as_i64()? as i32,
                                y: b.get("y")?.as_i64()? as i32,
                                width: b.get("width")?.as_u64()? as u32,
                                height: b.get("height")?.as_u64()? as u32,
                            })
                        })
                    })
                    .unwrap_or(pb);

                let rw = ref_bounds.width.max(1) as f64;
                let rh = ref_bounds.height.max(1) as f64;
                let nx0 = ((pb.x - ref_bounds.x) as f64 / rw).clamp(0.0, 0.98);
                let ny0 = ((pb.y - ref_bounds.y) as f64 / rh).clamp(0.0, 0.98);
                let nx1 = (((pb.x + pb.width as i32) - ref_bounds.x) as f64 / rw).clamp(nx0 + 0.01, 1.0);
                let ny1 = (((pb.y + pb.height as i32) - ref_bounds.y) as f64 / rh).clamp(ny0 + 0.01, 1.0);

                let default_strength = if kind == "mosaic" {
                    cfg.get("mosaicBlockSize").and_then(Value::as_u64).unwrap_or(14)
                } else {
                    cfg.get("blurStrength").and_then(Value::as_u64).unwrap_or(14)
                };
                let strength = payload
                    .get("strength")
                    .and_then(Value::as_u64)
                    .unwrap_or(default_strength)
                    .clamp(4, 36) as u32;
                let color = payload
                    .get("color")
                    .and_then(Value::as_str)
                    .or_else(|| cfg.get("coverColor").and_then(Value::as_str))
                    .unwrap_or("#0f172a")
                    .to_string();
                let label = payload
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| match kind {
                        "cover" => "遮挡".to_string(),
                        "mosaic" => "马赛克".to_string(),
                        _ => "模糊".to_string(),
                    });

                let mask = MaskRegion {
                    id: format!("mask-{}", now_ms()),
                    kind: kind.to_string(),
                    x: nx0,
                    y: ny0,
                    width: (nx1 - nx0).max(0.01),
                    height: (ny1 - ny0).max(0.01),
                    color,
                    strength,
                    label,
                    enabled: true,
                };
                let mask_json = mask_to_json(&mask);
                let updated = mutate_masks(&obox_c, |list| {
                    list.push(mask);
                });
                Ok(json!({
                    "ok": true,
                    "mask": mask_json,
                    "masks": masks_to_json(&updated)
                }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.updateRecordingMask", move |args| {
                let payload = args.first().cloned().unwrap_or_else(|| json!({}));
                let id = payload.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                if id.is_empty() {
                    return Ok(json!({ "ok": false, "error": "id is required" }));
                }
                let updated = mutate_masks(&obox_c, |list| {
                    if let Some(m) = list.iter_mut().find(|item| item.id == id) {
                        if let Some(en) = payload.get("enabled").and_then(Value::as_bool) {
                            m.enabled = en;
                        }
                        if let Some(st) = payload.get("strength").and_then(Value::as_u64) {
                            m.strength = st.clamp(4, 36) as u32;
                        }
                        if let Some(col) = payload.get("color").and_then(Value::as_str) {
                            if !col.trim().is_empty() {
                                m.color = col.to_string();
                            }
                        }
                        if let Some(lbl) = payload.get("label").and_then(Value::as_str) {
                            if !lbl.trim().is_empty() {
                                m.label = lbl.to_string();
                            }
                        }
                        if let Some(v) = payload.get("x").and_then(Value::as_f64) {
                            m.x = v.clamp(0.0, 0.98);
                        }
                        if let Some(v) = payload.get("y").and_then(Value::as_f64) {
                            m.y = v.clamp(0.0, 0.98);
                        }
                        if let Some(v) = payload.get("width").and_then(Value::as_f64) {
                            m.width = v.clamp(0.01, 1.0 - m.x);
                        }
                        if let Some(v) = payload.get("height").and_then(Value::as_f64) {
                            m.height = v.clamp(0.01, 1.0 - m.y);
                        }
                    }
                });
                Ok(json!({ "ok": true, "masks": masks_to_json(&updated) }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.removeRecordingMask", move |args| {
                let id = args
                    .first()
                    .and_then(|v| v.get("id").and_then(Value::as_str).or_else(|| v.as_str()))
                    .unwrap_or("")
                    .to_string();
                let updated = mutate_masks(&obox_c, |list| {
                    list.retain(|m| m.id != id);
                });
                Ok(json!({ "ok": true, "masks": masks_to_json(&updated) }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.clearRecordingMasks", move |_| {
                let updated = mutate_masks(&obox_c, |list| {
                    list.clear();
                });
                Ok(json!({ "ok": true, "masks": masks_to_json(&updated) }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let d = obox
            .commands
            .register_command("screenshots.listRecordingMasks", move |_| {
                Ok(json!({ "ok": true, "masks": masks_to_json(&current_masks_list()) }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.addRecordingAnnotation", move |_| {
                let region_opt = recording_slot()
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().and_then(|r| r.shared.region_bounds))
                    .or_else(|| {
                        Monitor::all().ok().and_then(|ms| {
                            ms.into_iter().next().map(|m| RectI32 {
                                x: m.x().unwrap_or(0),
                                y: m.y().unwrap_or(0),
                                width: m.width().unwrap_or(1280).max(1),
                                height: m.height().unwrap_or(720).max(1),
                            })
                        })
                    });
                let Some(b) = region_opt else {
                    return Ok(json!({ "ok": false, "error": "请先开始录屏后再添加标注" }));
                };
                let sel = obox_c
                    .env
                    .select_screen_region(json!({
                        "mode": "rec-annotate",
                        "maskOpacity": 0.12,
                        "initialBounds": {
                            "x": b.x,
                            "y": b.y,
                            "width": b.width,
                            "height": b.height
                        }
                    }))
                    .map_err(|e| format!("打开录屏标注蒙版失败: {e}"))?;
                if sel.get("canceled").and_then(Value::as_bool).unwrap_or(false)
                    || !sel.get("ok").and_then(Value::as_bool).unwrap_or(false)
                {
                    return Ok(json!({ "ok": false, "canceled": true }));
                }
                let mut added_any = false;
                if let Some(arr) = sel.get("effectRegions").and_then(Value::as_array) {
                    if !arr.is_empty() {
                        let new_masks: Vec<MaskRegion> = arr
                            .iter()
                            .enumerate()
                            .filter_map(|(idx, item)| {
                                let x = item.get("x").and_then(Value::as_f64)?.clamp(0.0, 1.0);
                                let y = item.get("y").and_then(Value::as_f64)?.clamp(0.0, 1.0);
                                let w = item.get("width").and_then(Value::as_f64)?.clamp(0.005, 1.0);
                                let h = item.get("height").and_then(Value::as_f64)?.clamp(0.005, 1.0);
                                let kind = item.get("kind").and_then(Value::as_str).unwrap_or("blur").to_string();
                                let strength = item.get("strength").and_then(Value::as_u64).unwrap_or(14) as u32;
                                let color = item.get("color").and_then(Value::as_str).unwrap_or("#0f172a").to_string();
                                Some(MaskRegion {
                                    id: format!("mask-ann-{}-{}", now_ms(), idx),
                                    kind,
                                    x,
                                    y,
                                    width: w,
                                    height: h,
                                    strength,
                                    color,
                                    label: String::new(),
                                    enabled: true,
                                })
                            })
                            .collect();
                        if !new_masks.is_empty() {
                            added_any = true;
                            let _ = mutate_masks(&obox_c, |list| {
                                list.extend(new_masks);
                            });
                        }
                    }
                }
                if let Some(overlay_url) = sel
                    .get("annotationOverlayDataUrl")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if let Ok(overlay_frame) = decode_png_data_url(overlay_url) {
                        added_any = true;
                        let layer = RecordingAnnotationLayer {
                            id: format!("rec-ann-{}", now_ms()),
                            label: format!("录屏标注 {}×{}", overlay_frame.width, overlay_frame.height),
                            frame: Arc::new(overlay_frame),
                            data_url: overlay_url.to_string(),
                        };
                        let _ = mutate_annotations(&obox_c, |list| {
                            list.push(layer);
                        });
                    }
                }
                Ok(json!({
                    "ok": added_any,
                    "annotations": annotations_summary_json(&current_annotations_list()),
                    "masks": masks_to_json(&current_masks_list())
                }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let d = obox
            .commands
            .register_command("screenshots.listRecordingAnnotations", move |_| {
                Ok(json!({
                    "ok": true,
                    "annotations": annotations_summary_json(&current_annotations_list())
                }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.removeRecordingAnnotation", move |args| {
                let id = args
                    .first()
                    .and_then(|v| v.get("id").and_then(Value::as_str))
                    .unwrap_or("")
                    .to_string();
                let updated = mutate_annotations(&obox_c, |list| {
                    list.retain(|item| item.id != id);
                });
                Ok(json!({
                    "ok": true,
                    "annotations": annotations_summary_json(&updated)
                }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.clearRecordingAnnotations", move |_| {
                let updated = mutate_annotations(&obox_c, |list| {
                    list.clear();
                });
                Ok(json!({
                    "ok": true,
                    "annotations": annotations_summary_json(&updated)
                }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.stopRecording", move |_| {
                stop_native_recording(&obox_c)
            });
        ctx.subscriptions.push(d);
    }
    {
        let d = obox
            .commands
            .register_command("screenshots.recordingStatus", move |_| {
                Ok(recording_status_json())
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.exportRecording", move |args| {
                let payload = args.first().cloned().unwrap_or_else(|| json!({}));
                let source_path = payload
                    .get("filePath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if source_path.is_empty() || !Path::new(&source_path).exists() {
                    return Ok(json!({ "ok": false, "error": "Recording file not found" }));
                }
                let default_name = Path::new(&source_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("recording.avi")
                    .to_string();
                let picked = obox_c.window.show_save_dialog(Some(&SaveDialogOptions {
                    title: Some("保存录屏视频".to_string()),
                    default_path: Some(default_name),
                    filters: Some(vec![FileDialogFilter {
                        name: "AVI Video (MJPEG)".to_string(),
                        extensions: vec!["avi".to_string()],
                    }]),
                }));
                if let Some(dest) = picked {
                    let dest_posix = normalize_posix_path(&dest);
                    fs::copy(&source_path, &dest_posix)
                        .map_err(|e| format!("Failed to export video: {e}"))?;
                    Ok(json!({ "ok": true, "filePath": normalize_posix_path(&dest_posix) }))
                } else {
                    Ok(json!({ "ok": false, "canceled": true }))
                }
            });
        ctx.subscriptions.push(d);
    }

    // Consume pending action when studio UI focuses / mounts
    {
        let d = obox
            .commands
            .register_command("screenshots.takePendingAction", move |_| {
                Ok(json!({
                    "ok": true,
                    "pending": take_pending_action()
                }))
            });
        ctx.subscriptions.push(d);
    }

    // High-performance Rust scrolling screenshot vertical overlap stitcher
    {
        let d = obox
            .commands
            .register_command("screenshots.stitchFrames", move |args| {
                let payload = args.first().cloned().unwrap_or_else(|| json!({}));
                let frames: Vec<String> = payload
                    .get("frames")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let max_overlap = payload
                    .get("maxOverlapRatio")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.65);
                stitch_png_frames(&frames, max_overlap)
            });
        ctx.subscriptions.push(d);
    }

    // Single-turn AI OCR + Translation via `obox.ai.chat` (with vision image)
    {
        let ai = obox.ai.clone();
        let d = obox
            .commands
            .register_command("screenshots.aiTranslate", move |args| {
                let payload = args.first().cloned().unwrap_or_else(|| json!({}));
                let image_url = payload
                    .get("imageDataUrl")
                    .or_else(|| payload.get("image"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if image_url.is_empty() {
                    return Ok(json!({ "ok": false, "error": "Missing screenshot image data" }));
                }
                let target_lang = payload
                    .get("targetLang")
                    .and_then(Value::as_str)
                    .unwrap_or("简体中文")
                    .trim();
                let extra_hint = payload
                    .get("promptHint")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();

                let cfg = ai.get_config().unwrap_or_else(|_| json!({}));
                let configured = cfg
                    .get("configured")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !configured {
                    return Ok(json!({
                        "ok": false,
                        "configured": false,
                        "error": "尚未配置 obox AI 服务，请前往「设置 → AI」配置模型与 API Key 后再使用 OCR 翻译。"
                    }));
                }

                let mut prompt = format!(
                    "Please perform accurate OCR on this screenshot image, then translate the extracted text naturally into {target_lang}. Return strictly a JSON object with two string fields: {{\"ocrText\": \"...\", \"translatedText\": \"...\"}}. Preserve line breaks and code/UI labels faithfully."
                );
                if !extra_hint.is_empty() {
                    prompt.push_str("\nAdditional instruction: ");
                    prompt.push_str(extra_hint);
                }

                let resp = ai.chat(&AiChatRequest {
                    prompt,
                    system_prompt: Some(
                        "You are a precision OCR and translation assistant. Always output valid JSON with keys \"ocrText\" and \"translatedText\".".to_string(),
                    ),
                    images: Some(vec![Value::String(image_url)]),
                    model: None,
                    max_tokens: Some(2048),
                    temperature: Some(0.1),
                    context_length: None,
                })?;

                if resp.get("ok").and_then(Value::as_bool) == Some(false) {
                    return Ok(json!({
                        "ok": false,
                        "configured": true,
                        "error": resp
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("AI OCR 翻译调用失败")
                    }));
                }

                let content = resp
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let (ocr_text, translated_text) = parse_ocr_translation_content(&content);

                Ok(json!({
                    "ok": true,
                    "configured": true,
                    "ocrText": ocr_text,
                    "translatedText": translated_text,
                    "raw": content,
                    "model": resp.get("model").cloned().unwrap_or(Value::Null),
                    "durationMs": resp.get("durationMs").cloned().unwrap_or(Value::Null)
                }))
            });
        ctx.subscriptions.push(d);
    }

    // Persistent config & history commands backed by `<ext>/data/screenshots.db`
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.getConfig", move |_| {
                Ok(json!({ "ok": true, "config": load_config(&obox_c, &eid) }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.saveConfig", move |args| {
                let patch = args.first().cloned().unwrap_or_else(|| json!({}));
                let saved = save_config(&obox_c, &eid, &patch)?;
                Ok(json!({ "ok": true, "config": saved }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.getHistory", move |args| {
                let limit = args
                    .first()
                    .and_then(|v| v.get("limit").and_then(Value::as_i64))
                    .unwrap_or(MAX_HISTORY_ITEMS)
                    .clamp(1, MAX_HISTORY_ITEMS);
                let handle = obox_c.db.open(&eid, Some(DB_NAME))?;
                let rows = handle.query(
                    "SELECT id, kind, title, width, height, data_url, created_at
                     FROM captures ORDER BY created_at DESC LIMIT ?1",
                    &[Value::from(limit)],
                )?;
                Ok(json!({ "ok": true, "items": rows }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.saveHistory", move |args| {
                let item = args.first().cloned().unwrap_or_else(|| json!({}));
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| format!("cap-{}", now_ms()));
                let kind = item
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("screenshot")
                    .to_string();
                let title = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Screenshot")
                    .to_string();
                let width = item.get("width").and_then(Value::as_i64).unwrap_or(0);
                let height = item.get("height").and_then(Value::as_i64).unwrap_or(0);
                let data_url = item
                    .get("dataUrl")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let created_at = now_ms();
                if data_url.is_empty() {
                    return Ok(json!({ "ok": false, "error": "dataUrl is required" }));
                }
                let handle = obox_c.db.open(&eid, Some(DB_NAME))?;
                handle.run(
                    "INSERT OR REPLACE INTO captures (id, kind, title, width, height, data_url, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    &[
                        Value::String(id.clone()),
                        Value::String(kind),
                        Value::String(title),
                        Value::from(width),
                        Value::from(height),
                        Value::String(data_url),
                        Value::from(created_at),
                    ],
                )?;
                let _ = handle.run(
                    "DELETE FROM captures WHERE id NOT IN (
                        SELECT id FROM captures ORDER BY created_at DESC LIMIT ?1
                    )",
                    &[Value::from(MAX_HISTORY_ITEMS)],
                );
                Ok(json!({ "ok": true, "id": id, "createdAt": created_at }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.deleteHistory", move |args| {
                let id = args
                    .first()
                    .and_then(|v| v.get("id").and_then(Value::as_str).or_else(|| v.as_str()))
                    .unwrap_or("")
                    .to_string();
                if id.is_empty() {
                    return Ok(json!({ "ok": false, "error": "id is required" }));
                }
                let handle = obox_c.db.open(&eid, Some(DB_NAME))?;
                handle.run("DELETE FROM captures WHERE id = ?1", &[Value::String(id)])?;
                Ok(json!({ "ok": true }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.clearHistory", move |_| {
                let handle = obox_c.db.open(&eid, Some(DB_NAME))?;
                handle.run("DELETE FROM captures", &[])?;
                Ok(json!({ "ok": true }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.resetConfig", move |_| {
                let defaults = default_config();
                let saved = save_config(&obox_c, &eid, &defaults)?;
                Ok(json!({ "ok": true, "config": saved }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.pickDirectory", move |args| {
                let title = args
                    .first()
                    .and_then(|v| v.get("title").and_then(Value::as_str))
                    .unwrap_or("选择默认保存目录")
                    .to_string();
                let default_path = args
                    .first()
                    .and_then(|v| v.get("defaultPath").and_then(Value::as_str))
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from);
                let picked = obox_c.window.show_open_dialog(Some(&OpenDialogOptions {
                    title: Some(title),
                    default_path,
                    can_select_files: Some(false),
                    can_select_folders: Some(true),
                    can_select_many: Some(false),
                    filters: None,
                }));
                if let Some(dir) = picked.and_then(|v| v.into_iter().next()) {
                    Ok(json!({ "ok": true, "path": normalize_posix_path(&dir) }))
                } else {
                    Ok(json!({ "ok": false, "canceled": true }))
                }
            });
        ctx.subscriptions.push(d);
    }

    // Auto-scroll capture lifecycle, Scroll Mask Annotation, Pin Window, and Save DataURL commands
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.startAutoScroll", move |args| {
                let payload = args.first().cloned().unwrap_or_else(|| json!({}));
                let cfg = load_config(&obox_c, &eid);
                let spec = parse_capture_spec(&payload);
                let interval_ms = payload
                    .get("intervalMs")
                    .and_then(Value::as_u64)
                    .or_else(|| cfg.get("scrollAutoIntervalMs").and_then(Value::as_u64))
                    .unwrap_or(360);
                let step_ticks = payload
                    .get("stepTicks")
                    .and_then(Value::as_i64)
                    .or_else(|| cfg.get("scrollStepTicks").and_then(Value::as_i64))
                    .unwrap_or(120) as i32;
                let max_ov = payload
                    .get("maxOverlapRatio")
                    .and_then(Value::as_f64)
                    .or_else(|| cfg.get("scrollMaxOverlap").and_then(Value::as_f64))
                    .unwrap_or(0.75);
                start_auto_scroll_session(
                    &obox_c,
                    spec.clone(),
                    spec.global_bounds,
                    interval_ms,
                    step_ticks,
                    max_ov,
                )
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.stopAutoScroll", move |_| {
                let res = stop_active_scroll_session(&obox_c)?;
                if let (Some(url), Some(w), Some(h)) = (
                    res.get("dataUrl").and_then(Value::as_str),
                    res.get("width").and_then(Value::as_u64),
                    res.get("height").and_then(Value::as_u64),
                ) {
                    save_capture_history_entry(
                        &obox_c,
                        &eid,
                        "scroll",
                        &format!("滚动长图 {}×{}", w, h),
                        w as u32,
                        h as u32,
                        url,
                    );
                }
                Ok(res)
            });
        ctx.subscriptions.push(d);
    }
    {
        let d = obox
            .commands
            .register_command("screenshots.scrollStatus", move |_| Ok(scroll_status_json()));
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.finishScrollAndAnnotate", move |_| {
                let res = stop_active_scroll_session(&obox_c)?;
                let data_url = res
                    .get("dataUrl")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let w = res.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
                let h = res.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
                if data_url.is_empty() || w == 0 || h == 0 {
                    return Ok(json!({ "ok": false, "error": "No stitched scroll image" }));
                }
                save_capture_history_entry(
                    &obox_c,
                    &eid,
                    "scroll",
                    &format!("滚动长图 {}×{}", w, h),
                    w,
                    h,
                    &data_url,
                );
                let region_bounds = parse_rect(res.get("regionBounds"));
                open_scroll_annotate_window(&obox_c, &data_url, w, h, region_bounds);
                Ok(res)
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let d = obox
            .commands
            .register_command("screenshots.pinImage", move |args| {
                let payload = args.first().cloned().unwrap_or_else(|| json!({}));
                let data_url = payload
                    .get("dataUrl")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if data_url.is_empty() {
                    return Ok(json!({ "ok": false, "error": "dataUrl is required" }));
                }
                let w = payload.get("width").and_then(Value::as_u64).unwrap_or(800) as u32;
                let h = payload.get("height").and_then(Value::as_u64).unwrap_or(600) as u32;
                let bounds = parse_rect(payload.get("bounds"));
                open_pin_window(&obox_c, &data_url, w.max(1), h.max(1), bounds);
                Ok(json!({ "ok": true, "width": w, "height": h }))
            });
        ctx.subscriptions.push(d);
    }
    {
        let obox_c = obox.clone();
        let eid = ext_id.clone();
        let d = obox
            .commands
            .register_command("screenshots.saveDataUrl", move |args| {
                let payload = args.first().cloned().unwrap_or_else(|| json!({}));
                let data_url = payload
                    .get("dataUrl")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if data_url.is_empty() {
                    return Ok(json!({ "ok": false, "error": "dataUrl is required" }));
                }
                let cfg = load_config(&obox_c, &eid);
                let prefix = payload
                    .get("prefix")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| cfg.get("fileNamePrefix").and_then(Value::as_str))
                    .unwrap_or("screenshot");
                let frame = decode_png_data_url(data_url)?;
                let png_bytes = encode_png_bytes(frame.width, frame.height, &frame.rgba)?;
                let file_name = format!("{prefix}-{}.png", now_ms());
                let save_dir = cfg
                    .get("saveDirectory")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let default_path = if !save_dir.is_empty() && Path::new(save_dir).is_dir() {
                    Path::new(save_dir).join(&file_name).to_string_lossy().to_string()
                } else {
                    file_name
                };
                let picked = obox_c.window.show_save_dialog(Some(&SaveDialogOptions {
                    title: Some("保存截图".to_string()),
                    default_path: Some(default_path),
                    filters: Some(vec![FileDialogFilter {
                        name: "PNG Image".to_string(),
                        extensions: vec!["png".to_string()],
                    }]),
                }));
                if let Some(save_path) = picked {
                    let save_posix = normalize_posix_path(&save_path);
                    fs::write(&save_posix, &png_bytes)
                        .map_err(|e| format!("Failed to save image: {e}"))?;
                    Ok(json!({ "ok": true, "filePath": normalize_posix_path(&save_posix) }))
                } else {
                    Ok(json!({ "ok": false, "canceled": true }))
                }
            });
        ctx.subscriptions.push(d);
    }

    ctx.logger.info(
        "screenshots Rust extension activated (xcap multi-screen capture + MJPEG AVI recorder + auto-scroll + pin annotation)",
    );
    Ok(json!({
        "ready": true,
        "extensionId": ext_id,
        "runtime": "rust"
    }))
}

fn deactivate() {
    if let Ok(mut guard) = scroll_slot().lock() {
        if let Some(mut sess) = guard.take() {
            sess.shared.stop_flag.store(true, Ordering::SeqCst);
            if let Some(handle) = sess.handle.take() {
                let _ = handle.join();
            }
        }
    }
    if let Ok(mut guard) = recording_slot().lock() {
        if let Some(mut rec) = guard.take() {
            rec.shared.stop_flag.store(true, Ordering::SeqCst);
            if let Some(handle) = rec.handle.take() {
                let _ = handle.join();
            }
        }
    }
    if let Ok(mut guard) = pending_action_slot().lock() {
        *guard = None;
    }
}

obox_export_extension!(activate, deactivate);

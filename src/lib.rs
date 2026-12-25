use base64::Engine as _;
use jpeg_encoder::{ColorType as JpegColorType, Encoder as JpegEncoder};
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

fn get_recordings_dir() -> PathBuf {
    let base = storage_dir_slot()
        .lock()
        .ok()
        .map(|s| s.clone())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("obox-screenshots"));
    let dir = base.join("recordings");
    let _ = fs::create_dir_all(&dir);
    dir
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn default_config() -> Value {
    json!({
        "resolution": "1080p",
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
        "scrollMaxOverlap": 0.72,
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

fn load_config(obox: &OboxApi, ext_id: &str) -> Value {
    let mut cfg = default_config();
    let Ok(handle) = obox.db.open(ext_id, Some(DB_NAME)) else {
        return cfg;
    };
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
    cfg
}

fn save_config(obox: &OboxApi, ext_id: &str, patch: &Value) -> Result<Value, String> {
    let mut merged = load_config(obox, ext_id);
    if let (Some(base), Some(updates)) = (merged.as_object_mut(), patch.as_object()) {
        for (k, v) in updates {
            base.insert(k.clone(), v.clone());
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

fn detect_vertical_overlap(top: &RgbaFrame, bottom: &RgbaFrame, max_overlap_ratio: f64) -> u32 {
    let w = top.width.min(bottom.width) as usize;
    let min_h = top.height.min(bottom.height) as usize;
    if w < 8 || min_h < 24 {
        return 0;
    }

    let min_ov = 12usize.min(min_h / 2);
    let max_ov = ((min_h as f64 * max_overlap_ratio.clamp(0.2, 0.9)) as usize)
        .max(min_ov)
        .min(min_h.saturating_sub(4));

    let margin_x = (w / 10).min(24);
    let start_x = margin_x;
    let end_x = w.saturating_sub(margin_x).max(start_x + 1);
    let step_x = ((end_x - start_x) / 48).max(1);
    let top_stride = top.width as usize * 4;
    let bot_stride = bottom.width as usize * 4;

    let evaluate_overlap = |ov: usize| -> f64 {
        let step_y = (ov / 28).max(1);
        let mut total_diff: u64 = 0;
        let mut samples: u64 = 0;
        let top_start_y = top.height as usize - ov;
        let mut dy = 0usize;
        while dy < ov {
            let row_a = (top_start_y + dy) * top_stride;
            let row_b = dy * bot_stride;
            let mut x = start_x;
            while x < end_x {
                let ia = row_a + x * 4;
                let ib = row_b + x * 4;
                let dr = top.rgba[ia].abs_diff(bottom.rgba[ib]) as u64;
                let dg = top.rgba[ia + 1].abs_diff(bottom.rgba[ib + 1]) as u64;
                let db = top.rgba[ia + 2].abs_diff(bottom.rgba[ib + 2]) as u64;
                total_diff += dr + dg + db;
                samples += 3;
                x += step_x;
            }
            dy += step_y;
        }
        if samples == 0 {
            255.0
        } else {
            total_diff as f64 / samples as f64
        }
    };

    let mut best_ov = 0usize;
    let mut best_mad = f64::MAX;
    let mut ov = min_ov;
    while ov <= max_ov {
        let mad = evaluate_overlap(ov);
        if mad < best_mad {
            best_mad = mad;
            best_ov = ov;
        }
        ov += 2;
    }

    if best_ov > 0 {
        let lo = best_ov.saturating_sub(3).max(min_ov);
        let hi = (best_ov + 3).min(max_ov);
        for candidate in lo..=hi {
            let mad = evaluate_overlap(candidate);
            if mad < best_mad {
                best_mad = mad;
                best_ov = candidate;
            }
        }
    }

    if best_mad <= 24.0 {
        best_ov as u32
    } else {
        0
    }
}

fn stitch_png_frames(frames_raw: &[String], max_overlap_ratio: f64) -> Result<Value, String> {
    if frames_raw.is_empty() {
        return Err("At least one PNG frame is required".to_string());
    }
    let mut frames = Vec::with_capacity(frames_raw.len());
    for raw in frames_raw {
        frames.push(decode_png_data_url(raw)?);
    }

    let out_w = frames.iter().map(|f| f.width).min().unwrap_or(0);
    if out_w == 0 {
        return Err("Invalid frame width".to_string());
    }

    let mut overlaps: Vec<u32> = Vec::with_capacity(frames.len().saturating_sub(1));
    let mut total_h: u32 = frames[0].height;
    for i in 1..frames.len() {
        let ov = detect_vertical_overlap(&frames[i - 1], &frames[i], max_overlap_ratio);
        overlaps.push(ov);
        let add_h = frames[i].height.saturating_sub(ov);
        total_h = total_h.saturating_add(add_h).min(MAX_STITCH_HEIGHT);
    }

    let mut out_rgba = vec![0u8; (out_w as usize) * (total_h as usize) * 4];
    let dst_stride = out_w as usize * 4;
    let mut cursor_y: usize = 0;

    for (idx, frame) in frames.iter().enumerate() {
        let skip_y = if idx == 0 {
            0usize
        } else {
            overlaps[idx - 1] as usize
        };
        let src_stride = frame.width as usize * 4;
        for src_y in skip_y..(frame.height as usize) {
            if cursor_y >= total_h as usize {
                break;
            }
            let src_offset = src_y * src_stride;
            let dst_offset = cursor_y * dst_stride;
            out_rgba[dst_offset..dst_offset + dst_stride]
                .copy_from_slice(&frame.rgba[src_offset..src_offset + dst_stride]);
            cursor_y += 1;
        }
    }

    let final_h = cursor_y.max(1) as u32;
    out_rgba.truncate((out_w as usize) * (final_h as usize) * 4);
    let data_url = encode_png_data_url(out_w, final_h, &out_rgba)?;

    Ok(json!({
        "ok": true,
        "dataUrl": data_url,
        "width": out_w,
        "height": final_h,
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

        Ok((frame_count, self.bytes_written))
    }
}

fn compute_recording_dimensions(src_w: u32, src_h: u32, resolution: &str) -> (u32, u32) {
    let (max_w, max_h) = match resolution {
        "source" => (3840u32, 2160u32),
        "1440p" => (2560u32, 1440u32),
        "720p" => (1280u32, 720u32),
        "480p" => (854u32, 480u32),
        _ => (1920u32, 1080u32),
    };
    let ratio = (max_w as f64 / src_w.max(1) as f64)
        .min(max_h as f64 / src_h.max(1) as f64)
        .min(1.0);
    let w = (((src_w as f64 * ratio).round() as u32) & !1).clamp(16, 4096);
    let h = (((src_h as f64 * ratio).round() as u32) & !1).clamp(16, 4096);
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

    for dy in 0..dh {
        let sy = (dy * sh / dh).min(sh.saturating_sub(1));
        let row_off = sy * sw * 4;
        for dx in 0..dw {
            let sx = (dx * sw / dw).min(sw.saturating_sub(1));
            let off = row_off + sx * 4;
            if off + 2 < src_rgba.len() {
                dst_rgb.push(src_rgba[off]);
                dst_rgb.push(src_rgba[off + 1]);
                dst_rgb.push(src_rgba[off + 2]);
            } else {
                dst_rgb.extend_from_slice(&[0, 0, 0]);
            }
        }
    }
}

fn encode_rgb_to_jpeg(rgb: &[u8], w: u32, h: u32, quality: u8, out: &mut Vec<u8>) -> Result<(), String> {
    out.clear();
    #[allow(unused_mut)]
    let mut encoder = JpegEncoder::new(out, quality);
    encoder
        .encode(rgb, w as u16, h as u16, JpegColorType::Rgb)
        .map_err(|e| format!("JPEG encode error: {e}"))
}

struct RecordingShared {
    stop_flag: AtomicBool,
    paused_flag: AtomicBool,
    frame_count: AtomicU32,
    bytes_written: AtomicU64,
    elapsed_ms: AtomicU64,
    width: u32,
    height: u32,
    fps: u32,
    file_path: PathBuf,
    region_bounds: Option<RectI32>,
    show_border: bool,
    masks: Mutex<Vec<MaskRegion>>,
    last_error: Mutex<Option<String>>,
}

struct ActiveRecording {
    shared: Arc<RecordingShared>,
    handle: Option<JoinHandle<Result<(u32, u64, u64), String>>>,
}

fn resolve_recording_dir(custom_dir: Option<&str>) -> PathBuf {
    if let Some(raw) = custom_dir {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if fs::create_dir_all(&p).is_ok() {
                return p;
            }
        }
    }
    get_recordings_dir()
}

fn sync_recording_indicator_from_shared(obox: &OboxApi, shared: &RecordingShared) {
    if !shared.show_border {
        return;
    }
    let Some(b) = shared.region_bounds else {
        return;
    };
    let paused = shared.paused_flag.load(Ordering::Relaxed);
    let masks = shared
        .masks
        .lock()
        .map(|g| active_masks_to_overlay_json(&g))
        .unwrap_or_default();
    let _ = obox.env.set_recording_indicator(json!({
        "active": true,
        "x": b.x,
        "y": b.y,
        "width": b.width,
        "height": b.height,
        "paused": paused,
        "masks": masks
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
    show_border: bool,
) -> Result<Value, String> {
    // Stop any previous active recording first
    let _ = stop_native_recording(obox);

    let initial_masks = pre_recording_masks_slot()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    // Probe one frame synchronously to verify permissions and determine exact output dimensions
    let mut first_frame = capture_spec_rgba(&spec)?;
    if !initial_masks.is_empty() {
        apply_masks_to_frame(&mut first_frame, &initial_masks);
    }

    let (out_w, out_h) = compute_recording_dimensions(first_frame.width, first_frame.height, resolution);
    let target_fps = fps.clamp(5, 30);
    let jpeg_quality: u8 = match bitrate_mode {
        "ultra" => 90,
        "high" => 82,
        _ => 72,
    };

    let dir = resolve_recording_dir(save_dir);
    let file_path = dir.join(format!("recording-{}.avi", now_ms()));
    let mut avi = MjpegAviWriter::create(&file_path, out_w, out_h, target_fps)?;

    // Encode & write the initial frame immediately
    let mut rgb_scratch = Vec::with_capacity((out_w as usize) * (out_h as usize) * 3);
    let mut jpeg_scratch = Vec::with_capacity(256 * 1024);
    rgba_to_scaled_rgb(
        &first_frame.rgba,
        first_frame.width,
        first_frame.height,
        out_w,
        out_h,
        &mut rgb_scratch,
    );
    encode_rgb_to_jpeg(&rgb_scratch, out_w, out_h, jpeg_quality, &mut jpeg_scratch)?;
    avi.write_frame(&jpeg_scratch)?;

    let region_bounds = resolve_default_region_bounds(&spec, indicator_bounds);
    let show_indicator = show_border && indicator_bounds.is_some();

    let shared = Arc::new(RecordingShared {
        stop_flag: AtomicBool::new(false),
        paused_flag: AtomicBool::new(false),
        frame_count: AtomicU32::new(1),
        bytes_written: AtomicU64::new(avi.bytes_written),
        elapsed_ms: AtomicU64::new(0),
        width: out_w,
        height: out_h,
        fps: target_fps,
        file_path: file_path.clone(),
        region_bounds,
        show_border: show_indicator,
        masks: Mutex::new(initial_masks.clone()),
        last_error: Mutex::new(None),
    });

    // Show click-through dashed red recording border + any active privacy masks
    if show_indicator {
        sync_recording_indicator_from_shared(obox, &shared);
    }

    let worker_shared = Arc::clone(&shared);
    let handle = thread::spawn(move || {
        let frame_interval = Duration::from_micros(1_000_000 / target_fps.max(1) as u64);
        let mut active_elapsed_ms: u64 = 0;
        let mut last_tick = Instant::now();
        let mut rgb_buf = rgb_scratch;
        let mut jpg_buf = jpeg_scratch;

        while !worker_shared.stop_flag.load(Ordering::Relaxed) {
            let loop_start = Instant::now();
            if worker_shared.paused_flag.load(Ordering::Relaxed) {
                last_tick = Instant::now();
                thread::sleep(Duration::from_millis(40));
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
        "width": out_w,
        "height": out_h,
        "fps": target_fps,
        "filePath": file_path.to_string_lossy().to_string(),
        "masks": masks_to_json(&initial_masks)
    }))
}

fn stop_native_recording(obox: &OboxApi) -> Result<Value, String> {
    let _ = obox.env.set_recording_indicator(json!({ "active": false }));
    let active = recording_slot()
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());
    let Some(mut rec) = active else {
        return Ok(json!({
            "ok": false,
            "recording": false,
            "error": "No active recording session"
        }));
    };
    rec.shared.stop_flag.store(true, Ordering::SeqCst);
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
    Ok(json!({
        "ok": true,
        "recording": false,
        "filePath": rec.shared.file_path.to_string_lossy().to_string(),
        "width": rec.shared.width,
        "height": rec.shared.height,
        "fps": rec.shared.fps,
        "frameCount": frame_count,
        "durationMs": duration_ms,
        "fileSizeBytes": file_size_bytes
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

fn recording_status_json() -> Value {
    let guard = match recording_slot().lock() {
        Ok(g) => g,
        Err(_) => {
            return json!({
                "ok": true,
                "recording": false,
                "masks": masks_to_json(&current_masks_list())
            });
        }
    };
    let Some(rec) = guard.as_ref() else {
        let pre = pre_recording_masks_slot()
            .lock()
            .map(|g| masks_to_json(&g))
            .unwrap_or_default();
        return json!({
            "ok": true,
            "recording": false,
            "masks": pre
        });
    };
    let last_error = rec.shared.last_error.lock().ok().and_then(|g| g.clone());
    let masks = rec
        .shared
        .masks
        .lock()
        .map(|g| masks_to_json(&g))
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
        "frameCount": rec.shared.frame_count.load(Ordering::Relaxed),
        "bytesWritten": rec.shared.bytes_written.load(Ordering::Relaxed),
        "durationMs": rec.shared.elapsed_ms.load(Ordering::Relaxed),
        "width": rec.shared.width,
        "height": rec.shared.height,
        "fps": rec.shared.fps,
        "filePath": rec.shared.file_path.to_string_lossy().to_string(),
        "regionBounds": region_json,
        "masks": masks,
        "error": last_error
    })
}

// ============================================================================
// Floating Pin-to-Top Image Viewer HTML Builder
// ============================================================================

fn build_pin_window_html(data_url: &str, width: u32, height: u32) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="UTF-8" />
<title>贴图置顶 ({width}×{height})</title>
<style>
  * {{ box-sizing: border-box; margin: 0; padding: 0; }}
  html, body {{ width: 100%; height: 100%; overflow: hidden; background: #111318; user-select: none; font-family: system-ui, -apple-system, sans-serif; }}
  .wrap {{ position: relative; width: 100%; height: 100%; display: flex; align-items: center; justify-content: center; -webkit-app-region: drag; }}
  img {{ max-width: 100%; max-height: 100%; object-fit: contain; display: block; pointer-events: none; }}
  .bar {{ position: fixed; top: 8px; right: 8px; display: flex; gap: 6px; opacity: 0; transition: opacity 0.15s; -webkit-app-region: no-drag; }}
  body:hover .bar {{ opacity: 1; }}
  button {{ border: 1px solid rgba(255,255,255,0.2); background: rgba(15,18,24,0.88); color: #fff; font-size: 11px; padding: 4px 8px; border-radius: 6px; cursor: pointer; }}
  button:hover {{ background: rgba(56,189,248,0.85); color: #0b0f17; }}
</style>
</head>
<body>
  <div class="wrap" title="滚轮调透明度 · 双击关闭">
    <img id="img" src="{data_url}" alt="Pinned Screenshot" />
  </div>
  <div class="bar">
    <button id="copyBtn">复制</button>
    <button id="closeBtn">关闭</button>
  </div>
  <script>
    var opacity = 1;
    window.addEventListener('wheel', function(e) {{
      e.preventDefault();
      opacity = Math.max(0.25, Math.min(1, opacity + (e.deltaY < 0 ? 0.08 : -0.08)));
      document.getElementById('img').style.opacity = String(opacity);
    }}, {{ passive: false }});
    document.body.addEventListener('dblclick', function() {{ window.close(); }});
    window.addEventListener('keydown', function(e) {{ if (e.key === 'Escape') window.close(); }});
    document.getElementById('closeBtn').addEventListener('click', function() {{ window.close(); }});
    document.getElementById('copyBtn').addEventListener('click', function() {{
      if (window.obox && window.obox.env && window.obox.env.clipboard && window.obox.env.clipboard.writeImage) {{
        window.obox.env.clipboard.writeImage(document.getElementById('img').src);
      }}
    }});
  </script>
</body>
</html>"#
    )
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
            .unwrap_or("1080p");
        let fps = cfg.get("fps").and_then(Value::as_u64).unwrap_or(24) as u32;
        let bitrate_mode = cfg
            .get("bitrateMode")
            .and_then(Value::as_str)
            .unwrap_or("high");
        let save_dir = cfg.get("recordingSaveDirectory").and_then(Value::as_str);
        let show_border = cfg
            .get("showRecordingBorder")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let indicator_bounds = if spec.all_monitors {
            None
        } else {
            spec.global_bounds
        };
        let started = start_native_recording(
            obox,
            spec,
            resolution,
            fps,
            bitrate_mode,
            indicator_bounds,
            save_dir,
            show_border,
        )?;
        set_pending_action(json!({
            "action": "recording-active",
            "selection": sel,
            "recording": started
        }));
        obox.apps.open(APP_ID, Some("window"));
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
                if show_notif {
                    let _ = obox.window.show_notification(&ShowNotificationOptions {
                        title: Some("截图已保存".to_string()),
                        body: Some(save_path.clone()),
                        tone: Some("success".to_string()),
                        icon: Some("Download".to_string()),
                        duration_ms: Some(3000),
                        ..Default::default()
                    });
                }
                Ok(json!({
                    "ok": true,
                    "action": "save",
                    "filePath": save_path,
                    "width": frame.width,
                    "height": frame.height
                }))
            } else {
                Ok(json!({ "ok": false, "canceled": true, "action": "save" }))
            }
        }
        "pin" => {
            let win_w = spec
                .global_bounds
                .map(|b| b.width)
                .unwrap_or(frame.width)
                .clamp(160, 1280);
            let win_h = spec
                .global_bounds
                .map(|b| b.height)
                .unwrap_or(frame.height)
                .clamp(120, 900);
            let html = build_pin_window_html(&data_url, frame.width, frame.height);
            let _ = obox.window.open_window(&OpenNewWindowOptions {
                id: Some(format!("screenshots-pin-{}", now_ms())),
                title: format!("贴图 {}×{}", frame.width, frame.height),
                icon: Some("Pin".to_string()),
                target: Some("floating".to_string()),
                width: Some(win_w),
                height: Some(win_h),
                x: spec.global_bounds.map(|b| b.x),
                y: spec.global_bounds.map(|b| b.y),
                resizable: Some(true),
                always_on_top: Some(true),
                frame: Some(false),
                html: Some(html),
                ..Default::default()
            });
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
        *guard = ctx.global_storage_path.clone();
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
                    .unwrap_or("1080p");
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
                    .unwrap_or("1080p");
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
                    fs::copy(&source_path, &dest)
                        .map_err(|e| format!("Failed to export video: {e}"))?;
                    Ok(json!({ "ok": true, "filePath": dest }))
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
                let handle = obox_c.db.open(&eid, Some(DB_NAME))?;
                handle.run(
                    "INSERT INTO config (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    &[
                        Value::String("settings".to_string()),
                        Value::String(defaults.to_string()),
                    ],
                )?;
                Ok(json!({ "ok": true, "config": defaults }))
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
                    Ok(json!({ "ok": true, "path": dir }))
                } else {
                    Ok(json!({ "ok": false, "canceled": true }))
                }
            });
        ctx.subscriptions.push(d);
    }

    ctx.logger.info(
        "screenshots Rust extension activated (xcap multi-screen capture + MJPEG AVI recorder + single-row tray bar)",
    );
    Ok(json!({
        "ready": true,
        "extensionId": ext_id,
        "runtime": "rust"
    }))
}

fn deactivate() {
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

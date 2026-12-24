use base64::Engine as _;
use obox_ext_sdk::{
    obox_export_extension, AiChatRequest, ExtensionContext, KeybindingRegistration, OboxApi,
    TrayMenuItemRegistration,
};
use serde_json::{json, Value};
use std::io::Cursor;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const DB_NAME: &str = "screenshots.db";
const APP_ID: &str = "screenshots-studio";
const MAX_HISTORY_ITEMS: i64 = 40;
const MAX_STITCH_HEIGHT: u32 = 24_000;

static PENDING_ACTION: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn pending_action_slot() -> &'static Mutex<Option<String>> {
    PENDING_ACTION.get_or_init(|| Mutex::new(None))
}

fn set_pending_action(action: &str) {
    if let Ok(mut guard) = pending_action_slot().lock() {
        *guard = Some(action.to_string());
    }
}

fn take_pending_action() -> Option<String> {
    pending_action_slot()
        .lock()
        .ok()
        .and_then(|mut guard| guard.take())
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
        "fps": 30,
        "bitrateMode": "high",
        "imageFormat": "png",
        "jpegQuality": 0.92,
        "ocrTargetLang": "简体中文",
        "autoCopyOnCapture": false,
        "scrollIntervalMs": 1800,
        "includeMicAudio": false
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

struct RgbaFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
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
        other => {
            return Err(format!("Unsupported PNG color type: {other:?}"));
        }
    };

    Ok(RgbaFrame {
        width,
        height,
        rgba,
    })
}

fn encode_png_data_url(width: u32, height: u32, rgba: &[u8]) -> Result<String, String> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("Failed to write PNG header: {e}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| format!("Failed to encode PNG data: {e}"))?;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&out);
    Ok(format!("data:image/png;base64,{encoded}"))
}

/// Detects vertical overlap (in pixels) between the bottom of `top` and the top of `bottom`
/// using subsampled mean absolute RGB difference (MAD).
fn detect_vertical_overlap(top: &RgbaFrame, bottom: &RgbaFrame, max_ratio: f64) -> u32 {
    let cmp_w = top.width.min(bottom.width) as usize;
    let min_h = top.height.min(bottom.height) as usize;
    if cmp_w < 8 || min_h < 16 {
        return 0;
    }

    let min_ov = ((min_h as f64 * 0.04).round() as usize).max(8);
    let max_ov = ((min_h as f64 * max_ratio.clamp(0.15, 0.85)).round() as usize)
        .min(top.height as usize - 2)
        .min(bottom.height as usize - 2);
    if max_ov <= min_ov {
        return 0;
    }

    // Ignore 4% horizontal margins (scrollbars / shadows) when matching content
    let margin_x = (cmp_w / 25).min(24);
    let start_x = margin_x;
    let end_x = cmp_w.saturating_sub(margin_x).max(start_x + 1);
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

    // Coarse search (step 2px), then refine +/- 3px around best candidate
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

    // Accept overlap only if visual similarity is strong (MAD < 24 out of 255)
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

fn parse_ocr_translation_content(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    // Try direct JSON or fenced JSON block first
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

fn activate(ctx: &mut ExtensionContext, obox: &OboxApi) -> Result<Value, String> {
    let ext_id = ctx.extension_id.clone();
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

    // Register custom system tray right-click menu entries (merged cleanly by ID)
    let tray_items = [
        (
            "screenshots.tray.capture",
            "区域截图",
            "Camera",
            Some("Ctrl+Shift+A"),
            "screenshots.capture",
            20,
            Some(true),
            None,
        ),
        (
            "screenshots.tray.scroll",
            "滚动长截图",
            "ScrollText",
            Some("Ctrl+Shift+S"),
            "screenshots.scrollCapture",
            21,
            None,
            None,
        ),
        (
            "screenshots.tray.record",
            "区域录屏",
            "Video",
            Some("Ctrl+Shift+R"),
            "screenshots.recordRegion",
            22,
            None,
            None,
        ),
        (
            "screenshots.tray.ocr",
            "AI OCR 翻译",
            "Languages",
            Some("Ctrl+Shift+T"),
            "screenshots.ocrTranslate",
            23,
            None,
            None,
        ),
        (
            "screenshots.tray.open",
            "打开截图工作台",
            "Scissors",
            None,
            "screenshots.open",
            24,
            None,
            Some(true),
        ),
    ];
    for (id, label, icon, shortcut, command, order, sep_before, sep_after) in tray_items {
        if let Ok(disp) = obox.tray.register_menu_item(&TrayMenuItemRegistration {
            id: id.to_string(),
            label: Value::String(label.to_string()),
            icon: Some(icon.to_string()),
            shortcut: shortcut.map(String::from),
            command: command.to_string(),
            args: None,
            order: Some(order),
            separator_before: sep_before,
            separator_after: sep_after,
            danger: None,
            custom_html: None,
            height: None,
        }) {
            ctx.subscriptions.push(disp);
        }
    }

    // Mode launcher commands (triggered via global shortcuts, tray menu, or command palette)
    let mode_commands = [
        ("screenshots.open", "open"),
        ("screenshots.capture", "capture"),
        ("screenshots.scrollCapture", "scroll"),
        ("screenshots.recordScreen", "record-screen"),
        ("screenshots.recordRegion", "record-region"),
        ("screenshots.ocrTranslate", "ocr"),
    ];
    for (cmd_id, action_name) in mode_commands {
        let apps = obox.apps.clone();
        let action = action_name.to_string();
        let d = obox.commands.register_command(cmd_id, move |_| {
            set_pending_action(&action);
            apps.open(APP_ID, Some("window"));
            Ok(json!({ "ok": true, "action": action }))
        });
        ctx.subscriptions.push(d);
    }

    // Consume pending action triggered by tray / global hotkey
    {
        let d = obox
            .commands
            .register_command("screenshots.takePendingAction", move |_| {
                Ok(json!({ "ok": true, "action": take_pending_action() }))
            });
        ctx.subscriptions.push(d);
    }

    // Pure-Rust vertical scrolling screenshot stitching
    {
        let d = obox
            .commands
            .register_command("screenshots.stitchFrames", move |args| {
                let first = args.first().cloned().unwrap_or(Value::Null);
                let frames_val = if let Some(arr) = first.get("frames").and_then(Value::as_array) {
                    arr.clone()
                } else if let Some(arr) = first.as_array() {
                    arr.clone()
                } else {
                    Vec::new()
                };
                let max_ratio = first
                    .get("maxOverlapRatio")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.75);
                let frames: Vec<String> = frames_val
                    .into_iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect();
                stitch_png_frames(&frames, max_ratio)
            });
        ctx.subscriptions.push(d);
    }

    // Single-turn AI OCR & Translation via obox.ai (never touches raw API keys)
    {
        let ai = obox.ai.clone();
        let d = obox
            .commands
            .register_command("screenshots.aiTranslate", move |args| {
                let payload = args.first().cloned().unwrap_or(Value::Null);
                let image_url = payload
                    .get("image")
                    .or_else(|| payload.get("dataUrl"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if image_url.is_empty() {
                    return Ok(json!({
                        "ok": false,
                        "configured": true,
                        "error": "未提供待识别的截图图像"
                    }));
                }

                let target_lang = payload
                    .get("targetLang")
                    .and_then(Value::as_str)
                    .unwrap_or("简体中文");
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
                        "error": resp.get("error").and_then(Value::as_str).unwrap_or("AI OCR 翻译调用失败")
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
                // Keep storage bounded to latest MAX_HISTORY_ITEMS entries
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

    ctx.logger
        .info("screenshots Rust extension activated (shortcuts + tray menu + PNG stitcher ready)");

    Ok(json!({
        "ready": true,
        "extensionId": ext_id,
        "runtime": "rust"
    }))
}

fn deactivate() {
    if let Ok(mut guard) = pending_action_slot().lock() {
        *guard = None;
    }
}

obox_export_extension!(activate, deactivate);

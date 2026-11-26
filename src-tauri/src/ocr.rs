//! Windows 原生 OCR：GDI 截取屏幕区域 → 放大 → WinRT OcrEngine 识别。
//! 所有函数均为阻塞调用，应在 `tauri::async_runtime::spawn_blocking` 中执行。
//!
//! 两个关键改进（针对"小字/人名识别不出来"）：
//!  1. **放大后再识别**：图表里的 10px 小字直接喂给 OCR 很容易漏；
//!     先按 3 倍双线性放大，识别率明显提升。
//!  2. **多语言引擎取最优**：以前写死 `en-US`，中文系统上这个语言包可能没装，
//!     直接报错。现在枚举系统可用的 OCR 语言，逐个跑，取识别字符最多的结果。

use std::mem::size_of;
use windows::{
    core::HSTRING,
    Globalization::Language,
    Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap},
    Media::Ocr::OcrEngine,
    Storage::Streams::DataWriter,
    Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
        HGDIOBJ, SRCCOPY,
    },
};

/// 截取屏幕指定区域并 OCR，返回识别文本。
/// `x, y, w, h` 为物理像素坐标。
pub fn recognize(x: i32, y: i32, w: i32, h: i32) -> Result<String, String> {
    if w <= 0 || h <= 0 {
        return Err("区域无效".into());
    }
    let bgra = unsafe { capture_region_bgra(x, y, w, h) }?;

    // 放大（小字识别率的关键）
    let scale = pick_scale(w, h);
    let (data, sw, sh) = if scale > 1 {
        (
            scale_bgra(&bgra, w as usize, h as usize, scale),
            (w * scale as i32) as u32,
            (h * scale as i32) as u32,
        )
    } else {
        (bgra, w as u32, h as u32)
    };

    let bitmap = make_bitmap(&data, sw, sh)?;

    // 多语言取最优
    let mut best: Option<(usize, String)> = None;
    for tag in candidate_languages() {
        if let Some(text) = unsafe { ocr_with(&bitmap, &tag) } {
            let score = text
                .chars()
                .filter(|c| c.is_alphanumeric())
                .count();
            if score > 0 && best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
                best = Some((score, text));
            }
        }
    }

    match best {
        Some((_, t)) if !t.trim().is_empty() => Ok(t),
        _ => Err("没有识别到文字（可能缺少 OCR 语言包，或框选区域过小）".into()),
    }
}

/// 放大倍数：小区域可以放得更大；同时保证最长边不超过 OCR 上限（约 4000px）。
fn pick_scale(w: i32, h: i32) -> usize {
    let max_dim = w.max(h);
    if max_dim <= 0 {
        return 1;
    }
    let by_limit = (4000 / max_dim).max(1) as usize;
    let by_size = if max_dim < 400 { 3 } else if max_dim < 900 { 2 } else { 1 };
    by_limit.min(by_size).max(1)
}

/// BGRA 双线性放大。
fn scale_bgra(src: &[u8], w: usize, h: usize, scale: usize) -> Vec<u8> {
    let (nw, nh) = (w * scale, h * scale);
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..nh {
        // 源坐标（像素中心对齐）
        let sy = (y as f32 + 0.5) / scale as f32 - 0.5;
        let y0 = sy.floor().max(0.0) as usize;
        let y1 = (y0 + 1).min(h - 1);
        let fy = (sy - y0 as f32).clamp(0.0, 1.0);
        for x in 0..nw {
            let sx = (x as f32 + 0.5) / scale as f32 - 0.5;
            let x0 = sx.floor().max(0.0) as usize;
            let x1 = (x0 + 1).min(w - 1);
            let fx = (sx - x0 as f32).clamp(0.0, 1.0);

            let i00 = (y0 * w + x0) * 4;
            let i01 = (y0 * w + x1) * 4;
            let i10 = (y1 * w + x0) * 4;
            let i11 = (y1 * w + x1) * 4;
            let o = (y * nw + x) * 4;
            for c in 0..3 {
                let top = src[i00 + c] as f32 * (1.0 - fx) + src[i01 + c] as f32 * fx;
                let bot = src[i10 + c] as f32 * (1.0 - fx) + src[i11 + c] as f32 * fx;
                out[o + c] = (top * (1.0 - fy) + bot * fy).round() as u8;
            }
            out[o + 3] = 255;
        }
    }
    out
}

/// 候选 OCR 语言：优先英文/中文，最多 3 个。
fn candidate_languages() -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    if let Ok(list) = OcrEngine::AvailableRecognizerLanguages() {
        let n = list.Size().unwrap_or(0);
        for i in 0..n {
            if let Ok(lang) = list.GetAt(i) {
                if let Ok(tag) = lang.LanguageTag() {
                    tags.push(tag.to_string());
                }
            }
        }
    }

    // 优先级：en* > zh* > 其它
    tags.sort_by_key(|t| {
        let l = t.to_lowercase();
        if l.starts_with("en") {
            0
        } else if l.starts_with("zh") {
            1
        } else {
            2
        }
    });
    tags.dedup();
    tags.truncate(3);

    if tags.is_empty() {
        // 兜底：用户配置里的语言
        if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
            if let Ok(lang) = engine.RecognizerLanguage() {
                if let Ok(tag) = lang.LanguageTag() {
                    tags.push(tag.to_string());
                }
            }
        }
    }
    tags
}

// 把 windows::core::Result 的错误转成 String
fn w<T>(r: windows::core::Result<T>) -> Result<T, String> {
    r.map_err(|e| e.to_string())
}

/// GDI 截取屏幕矩形区域，得到 BGRA8 像素（自上而下）。
#[allow(clippy::too_many_arguments)]
unsafe fn capture_region_bgra(x: i32, y: i32, w: i32, h: i32) -> Result<Vec<u8>, String> {
    let screen = GetDC(None);
    let mem = CreateCompatibleDC(Some(screen));
    let bmp = CreateCompatibleBitmap(screen, w, h);
    let _prev = SelectObject(mem, HGDIOBJ::from(bmp));
    BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY).map_err(|e| format!("BitBlt: {e}"))?;

    let mut bmi = BITMAPINFO::default();
    let bmih = &mut bmi.bmiHeader;
    bmih.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmih.biWidth = w;
    bmih.biHeight = -h; // 负值 = 自上而下
    bmih.biPlanes = 1;
    bmih.biBitCount = 32;
    bmih.biCompression = BI_RGB.0;

    let mut buf = vec![0u8; (w * h * 4) as usize];
    let got = GetDIBits(
        mem,
        bmp,
        0,
        h as u32,
        Some(buf.as_mut_ptr().cast()),
        &mut bmi,
        DIB_RGB_COLORS,
    );

    SelectObject(mem, _prev);
    let _ = DeleteObject(HGDIOBJ::from(bmp));
    let _ = DeleteDC(mem);
    ReleaseDC(None, screen);

    if got <= 0 {
        return Err("GetDIBits 返回 0，截屏失败".into());
    }
    Ok(buf)
}

/// 把 BGRA 像素塞进 SoftwareBitmap（用 DataWriter 正确设置 IBuffer 长度）。
fn make_bitmap(bgra: &[u8], width: u32, height: u32) -> Result<SoftwareBitmap, String> {
    let writer = DataWriter::new().map_err(|e| format!("DataWriter: {e}"))?;
    writer.WriteBytes(bgra).map_err(|e| format!("WriteBytes: {e}"))?;
    let buffer = writer.DetachBuffer().map_err(|e| format!("DetachBuffer: {e}"))?;
    w(SoftwareBitmap::CreateCopyFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        width as i32,
        height as i32,
    ))
    .map_err(|e| format!("SoftwareBitmap: {e}"))
}

/// 用指定语言的 OcrEngine 识别；该语言不可用或失败时返回 None。
unsafe fn ocr_with(bitmap: &SoftwareBitmap, tag: &str) -> Option<String> {
    let lang = Language::CreateLanguage(&HSTRING::from(tag)).ok()?;
    let engine = OcrEngine::TryCreateFromLanguage(&lang).ok()?;
    let op = engine.RecognizeAsync(bitmap).ok()?;
    let result = op.join().ok()?;

    let lines = result.Lines().ok()?;
    let n = lines.Size().ok()?;
    let mut out = String::new();
    for i in 0..n {
        let Ok(line) = lines.GetAt(i) else { continue };
        let Ok(words) = line.Words() else { continue };
        let m = words.Size().unwrap_or(0);
        let mut lt = String::new();
        for j in 0..m {
            let Ok(word) = words.GetAt(j) else { continue };
            let Ok(txt) = word.Text() else { continue };
            let s = txt.to_string();
            // 中日韩之间不插空格，其它语言用空格分词
            let prev_is_cjk = lt.chars().last().map(is_cjk).unwrap_or(false);
            let next_is_cjk = s.chars().next().map(is_cjk).unwrap_or(false);
            if !lt.is_empty() && !(prev_is_cjk && next_is_cjk) {
                lt.push(' ');
            }
            lt.push_str(&s);
        }
        if !lt.trim().is_empty() {
            out.push_str(lt.trim());
            out.push('\n');
        }
    }
    Some(out.trim().to_string())
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF)
}

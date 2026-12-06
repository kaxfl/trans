//! Windows 原生 OCR：GDI 截取屏幕区域 → 放大 → 增强对比度 → WinRT OcrEngine 识别。
//! 所有函数均为阻塞调用，应在 `tauri::async_runtime::spawn_blocking` 中执行。
//!
//! 针对"小字/浅灰字识别不出来"（图表底部的注释、坐标轴标签）做了三步处理：
//!  1. **3 倍放大**（双线性）：10px 的字直接喂 OCR 基本是丢的
//!  2. **灰度 + 百分位拉伸**：浅灰字（如 #9ca3af 配白底）对比度只有 30 左右，
//!     整段像素按 2%~98% 分位拉满，灰字立刻变黑字
//!  3. **轻量锐化**：放大后边缘会糊，3×3 锐化把笔画边缘找回来
//!
//! 另外还有两个可靠性改进：
//!  - 多语言引擎取最优（以前写死 en-US，中文系统常没装这个包）
//!  - 中日韩不加空格

use std::mem::size_of;
use windows::{
    core::HSTRING,
    Globalization::Language,
    Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap},
    Media::Ocr::OcrEngine,
    Storage::Streams::DataWriter,
    Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        HGDIOBJ, SRCCOPY,
    },
};

/// 截取屏幕指定区域并 OCR，返回识别文本。`x, y, w, h` 为物理像素坐标。
pub fn recognize(x: i32, y: i32, w: i32, h: i32) -> Result<String, String> {
    if w <= 0 || h <= 0 {
        return Err("区域无效".into());
    }
    let bgra = unsafe { capture_region_bgra(x, y, w, h) }?;

    // ① 放大
    let scale = pick_scale(w, h);
    let (mut data, sw, sh) = if scale > 1 {
        (
            scale_bgra(&bgra, w as usize, h as usize, scale),
            (w * scale as i32) as u32,
            (h * scale as i32) as u32,
        )
    } else {
        (bgra, w as u32, h as u32)
    };

    // ② 预处理：生成多个版本，各自跑一遍 OCR，取最优。
    //
    // 为什么要多版本：艺术字常见"浅色字 + 深色底"、"渐变底 + 描边字"，
    // 单一对比度拉伸对付不了。这里同时准备：
    //   a) 灰度 + 百分位拉伸（常规文档、浅灰小字）
    //   b) Otsu 自适应二值化（背景有渐变/彩色时更稳）
    //   c) 若整体偏暗，再倒一次（深底浅字）
    let (w_u, h_u) = (sw as usize, sh as usize);
    let dark_bg = mean_luma(&data, w_u, h_u) < 118;
    let mut variants: Vec<Vec<u8>> = Vec::new();

    let mut gray = to_gray(&data, w_u, h_u);
    if dark_bg {
        invert(&mut gray);
    }
    // a) 拉伸 + 锐化
    let mut a = gray.clone();
    stretch(&mut a);
    sharpen(&mut a, w_u, h_u);
    variants.push(a);
    // b) Otsu 二值化（不锐化，避免噪点被放大）
    let mut b = gray.clone();
    otsu(&mut b);
    variants.push(b);

    if std::env::var("JFY_OCR_DEBUG").is_ok() {
        let path = std::env::temp_dir().join(format!("ocr-debug-{x}.bmp"));
        for (i, v) in variants.iter().enumerate() {
            let p = std::env::temp_dir().join(format!("ocr-debug-{x}-{i}.bmp"));
            let mut bgra = gray_to_bgra(v);
            let _ = save_bmp(&mut bgra, w_u, h_u, &p);
        }
        eprintln!("[OCR] 调试图输出到 {}", path.display());
    }

    // ③ 每个版本 × 每种语言都试，取字符数最多的结果
    let mut best: Option<(usize, String)> = None;
    for v in &variants {
        let bgra = gray_to_bgra(v);
        let Ok(bitmap) = make_bitmap(&bgra, sw, sh) else {
            continue;
        };
        for tag in candidate_languages() {
            if let Some(text) = unsafe { ocr_with(&bitmap, &tag) } {
                let score = text.chars().filter(|c| c.is_alphanumeric()).count();
                if score > 0 && best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
                    best = Some((score, text));
                }
            }
        }
    }

    match best {
        Some((_, t)) if !t.trim().is_empty() => Ok(t),
        _ => {
            // 识别失败自动存图（不管有没有开 JFY_OCR_DEBUG）：
            // 用户把 %TEMP%\ocr-fail-*.bmp 发过来，就能看到引擎到底看到了什么。
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!("ocr-fail-{ts}.bmp"));
            if save_bmp(&data, sw as usize, sh as usize, &path).is_ok() {
                eprintln!("[OCR] 识别失败，已存调试图: {}", path.display());
            }
            Err("没有识别到文字（可能框选区域太小，或文字对比度太低）".into())
        }
    }
}

/// 取平均亮度，用于判断是不是"深底浅字"。
fn mean_luma(bgra: &[u8], w: usize, h: usize) -> u32 {
    let n = (w * h).max(1);
    let mut sum: u64 = 0;
    for i in 0..n {
        let p = i * 4;
        if p + 2 >= bgra.len() {
            break;
        }
        let b = bgra[p] as u64;
        let g = bgra[p + 1] as u64;
        let r = bgra[p + 2] as u64;
        sum += (r * 299 + g * 587 + b * 114) / 1000;
    }
    (sum / n as u64) as u32
}

/// BGRA → 灰度单通道。
fn to_gray(bgra: &[u8], w: usize, h: usize) -> Vec<u8> {
    let n = w * h;
    let mut out = vec![255u8; n];
    for i in 0..n {
        let p = i * 4;
        if p + 2 >= bgra.len() {
            break;
        }
        let b = bgra[p] as u32;
        let g = bgra[p + 1] as u32;
        let r = bgra[p + 2] as u32;
        out[i] = ((r * 299 + g * 587 + b * 114) / 1000) as u8;
    }
    out
}

/// 灰度 → BGRA（三通道相同）。
fn gray_to_bgra(gray: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(gray.len() * 4);
    for &v in gray {
        out.extend_from_slice(&[v, v, v, 255]);
    }
    out
}

fn invert(gray: &mut [u8]) {
    for v in gray.iter_mut() {
        *v = 255 - *v;
    }
}

/// 百分位对比度拉伸 + gamma 1.3。
fn stretch(gray: &mut [u8]) {
    let n = gray.len();
    if n == 0 {
        return;
    }
    let mut hist = [0u32; 256];
    for &v in gray.iter() {
        hist[v as usize] += 1;
    }
    let low_target = (n as u32) * 2 / 100;
    let high_target = (n as u32) * 98 / 100;
    let mut acc = 0u32;
    let mut lo = 0u8;
    let mut hi = 255u8;
    for (v, &c) in hist.iter().enumerate() {
        acc += c;
        if acc >= low_target {
            lo = v as u8;
            break;
        }
    }
    acc = 0;
    for (v, &c) in hist.iter().enumerate() {
        acc += c;
        if acc >= high_target {
            hi = v as u8;
            break;
        }
    }
    if hi <= lo + 8 {
        lo = 0;
        hi = 255;
    }
    let span = (hi as i32 - lo as i32).max(1);
    let mut lut = [0u8; 256];
    for v in 0..256usize {
        let mut x = (v as i32 - lo as i32) * 255 / span;
        x = x.clamp(0, 255);
        let f = (x as f32 / 255.0).powf(1.3) * 255.0;
        lut[v] = f.round().clamp(0.0, 255.0) as u8;
    }
    for v in gray.iter_mut() {
        *v = lut[*v as usize];
    }
}

/// 3×3 锐化（中心 5，四周 -1）。
fn sharpen(gray: &mut [u8], w: usize, h: usize) {
    let src = gray.to_vec();
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let i = y * w + x;
            let c = src[i] as i32 * 5
                - src[i - 1] as i32
                - src[i + 1] as i32
                - src[i - w] as i32
                - src[i + w] as i32;
            gray[i] = c.clamp(0, 255) as u8;
        }
    }
}

/// Otsu 全局二值化：自动找前景/背景分界，对渐变底、彩色底比固定阈值稳。
fn otsu(gray: &mut [u8]) {
    let n = gray.len();
    if n == 0 {
        return;
    }
    let mut hist = [0f64; 256];
    for &v in gray.iter() {
        hist[v as usize] += 1.0;
    }
    let total = n as f64;
    let mut sum_all = 0.0;
    for (i, &c) in hist.iter().enumerate() {
        sum_all += i as f64 * c;
    }
    let mut sum_b = 0.0;
    let mut w_b = 0.0;
    let mut best_t = 128usize;
    let mut best_var = -1.0;
    for t in 0..256 {
        w_b += hist[t];
        if w_b == 0.0 {
            continue;
        }
        let w_f = total - w_b;
        if w_f == 0.0 {
            break;
        }
        sum_b += t as f64 * hist[t];
        let m_b = sum_b / w_b;
        let m_f = (sum_all - sum_b) / w_f;
        let var = w_b * w_f * (m_b - m_f) * (m_b - m_f);
        if var > best_var {
            best_var = var;
            best_t = t;
        }
    }
    for v in gray.iter_mut() {
        *v = if (*v as usize) > best_t { 255 } else { 0 };
    }
}

/// 放大倍数：小区域放得更大；同时保证最长边不超过 OCR 上限（约 4000px）。
fn pick_scale(w: i32, h: i32) -> usize {
    let max_dim = w.max(h);
    if max_dim <= 0 {
        return 1;
    }
    let by_limit = (4000 / max_dim).max(1) as usize;
    let by_size = if max_dim < 300 {
        4
    } else if max_dim < 600 {
        3
    } else if max_dim < 1200 {
        2
    } else {
        1
    };
    by_limit.min(by_size).max(1)
}

/// BGRA 双线性放大。
fn scale_bgra(src: &[u8], w: usize, h: usize, scale: usize) -> Vec<u8> {
    let (nw, nh) = (w * scale, h * scale);
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..nh {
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
    bmih.biHeight = -h;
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

/// 把 BGRA 像素塞进 SoftwareBitmap。
fn make_bitmap(bgra: &[u8], width: u32, height: u32) -> Result<SoftwareBitmap, String> {
    let writer = DataWriter::new().map_err(|e| format!("DataWriter: {e}"))?;
    writer
        .WriteBytes(bgra)
        .map_err(|e| format!("WriteBytes: {e}"))?;
    let buffer = writer
        .DetachBuffer()
        .map_err(|e| format!("DetachBuffer: {e}"))?;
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

/// 把 BGRA 存成 24 位 BMP（无第三方依赖，方便人工查看）。
fn save_bmp(bgra: &[u8], w: usize, h: usize, path: &std::path::Path) -> std::io::Result<()> {
    use std::io::Write;
    let row = (w * 3 + 3) & !3; // 4 字节对齐
    let size = 54 + row * h;
    let mut f = std::fs::File::create(path)?;
    let mut hdr = Vec::with_capacity(54);
    hdr.extend_from_slice(b"BM");
    hdr.extend_from_slice(&(size as u32).to_le_bytes());
    hdr.extend_from_slice(&0u32.to_le_bytes());
    hdr.extend_from_slice(&54u32.to_le_bytes());
    hdr.extend_from_slice(&40u32.to_le_bytes());
    hdr.extend_from_slice(&(w as i32).to_le_bytes());
    hdr.extend_from_slice(&(h as i32).to_le_bytes());
    hdr.extend_from_slice(&1u16.to_le_bytes());
    hdr.extend_from_slice(&24u16.to_le_bytes());
    hdr.extend_from_slice(&0u32.to_le_bytes());
    hdr.extend_from_slice(&((row * h) as u32).to_le_bytes());
    hdr.extend_from_slice(&2835u32.to_le_bytes());
    hdr.extend_from_slice(&2835u32.to_le_bytes());
    hdr.extend_from_slice(&0u32.to_le_bytes());
    hdr.extend_from_slice(&0u32.to_le_bytes());
    f.write_all(&hdr)?;

    let mut line = vec![0u8; row];
    for y in (0..h).rev() {
        for x in 0..w {
            let i = (y * w + x) * 4;
            line[x * 3] = bgra[i];
            line[x * 3 + 1] = bgra[i + 1];
            line[x * 3 + 2] = bgra[i + 2];
        }
        f.write_all(&line)?;
    }
    Ok(())
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 浅灰字（153）配白底（255）：拉伸 + Otsu 都应把字变黑、底保持白。
    #[test]
    fn preprocessing_boosts_low_contrast_text() {
        let (w, h) = (60usize, 20usize);
        let mut gray = vec![255u8; w * h];
        for y in 6..14 {
            for x in 10..50 {
                if x % 3 != 0 {
                    gray[y * w + x] = 153;
                }
            }
        }
        let bg_idx = w + 1;
        let mut text_idx = Vec::new();
        for y in 6..14 {
            for x in 10..50 {
                if x % 3 != 0 {
                    text_idx.push(y * w + x);
                }
            }
        }

        // 拉伸
        let mut a = gray.clone();
        stretch(&mut a);
        assert!(a[bg_idx] > 230, "拉伸后背景应保持白，实际 {}", a[bg_idx]);
        let darkest = text_idx.iter().map(|&i| a[i]).min().unwrap();
        assert!(darkest < 100, "拉伸后文字应变黑，实际 {darkest}");

        // Otsu
        let mut b = gray.clone();
        otsu(&mut b);
        assert_eq!(b[bg_idx], 255, "Otsu 后背景应为白");
        assert_eq!(*text_idx.iter().map(|&i| &b[i]).min().unwrap(), 0, "Otsu 后文字应为黑");
    }

    /// 深色底自动反色判断。
    #[test]
    fn dark_background_detected() {
        let (w, h) = (10usize, 10usize);
        let dark = vec![30u8, 30, 30, 255].repeat(w * h);
        let light = vec![240u8, 240, 240, 255].repeat(w * h);
        assert!(mean_luma(&dark, w, h) < 118);
        assert!(mean_luma(&light, w, h) >= 118);
    }

    /// 放大倍数的边界：大区域不放大（避免超过 OCR 尺寸上限）。
    #[test]
    fn pick_scale_limits() {
        assert_eq!(pick_scale(200, 80), 4);
        assert_eq!(pick_scale(500, 300), 3);
        assert_eq!(pick_scale(1000, 600), 2);
        assert_eq!(pick_scale(2000, 1000), 1);
        assert_eq!(pick_scale(4000, 2000), 1);
    }
}

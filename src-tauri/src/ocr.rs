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

    // ② 灰度 + 对比度拉伸 + 锐化
    enhance(&mut data, sw as usize, sh as usize);

    // 诊断开关：设 JFY_OCR_DEBUG=1 时，把 OCR 实际看到的图存成 BMP，
    // 方便判断"识别不出来"到底是预处理问题还是引擎问题。
    if std::env::var("JFY_OCR_DEBUG").is_ok() {
        let path = std::env::temp_dir().join(format!("ocr-debug-{}.bmp", x));
        if let Err(e) = save_bmp(&data, sw as usize, sh as usize, &path) {
            eprintln!("[OCR] 保存调试图失败: {e}");
        } else {
            eprintln!("[OCR] 调试图: {}", path.display());
        }
    }

    let bitmap = make_bitmap(&data, sw, sh)?;

    // ③ 多语言取最优
    let mut best: Option<(usize, String)> = None;
    for tag in candidate_languages() {
        if let Some(text) = unsafe { ocr_with(&bitmap, &tag) } {
            let score = text.chars().filter(|c| c.is_alphanumeric()).count();
            if score > 0 && best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
                best = Some((score, text));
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

/// 灰度化 → 百分位对比度拉伸 → 3×3 锐化。
///
/// 为什么用百分位而不是固定阈值：截图里既有纯白底，也有浅灰底（图表卡片），
/// 固定阈值会在浅色区域把字也一起去掉。按 2%~98% 分位拉满对两种情况都适用。
fn enhance(bgra: &mut [u8], w: usize, h: usize) {
    if w == 0 || h == 0 || bgra.len() < w * h * 4 {
        return;
    }
    let n = w * h;

    // 灰度 + 直方图
    let mut gray = vec![0u8; n];
    let mut hist = [0u32; 256];
    for i in 0..n {
        let b = bgra[i * 4] as u32;
        let g = bgra[i * 4 + 1] as u32;
        let r = bgra[i * 4 + 2] as u32;
        // 亮度（整数近似）
        let l = ((r * 299 + g * 587 + b * 114) / 1000) as u8;
        gray[i] = l;
        hist[l as usize] += 1;
    }

    // 2% / 98% 分位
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
        // 几乎单色（全白/全黑）→ 不做拉伸，免得把噪声放大成整片黑
        lo = 0;
        hi = 255;
    }
    let span = (hi as i32 - lo as i32).max(1);

    // 拉伸 + gamma 1.3（把中灰压深一点，浅灰字更实）
    let mut lut = [0u8; 256];
    for v in 0..256usize {
        let mut x = (v as i32 - lo as i32) * 255 / span;
        if x < 0 {
            x = 0;
        }
        if x > 255 {
            x = 255;
        }
        let f = (x as f32 / 255.0).powf(1.3) * 255.0;
        lut[v] = f.round().clamp(0.0, 255.0) as u8;
    }
    for i in 0..n {
        gray[i] = lut[gray[i] as usize];
    }

    // 3×3 锐化（中心 5，上下左右 -1）
    let mut sharp = gray.clone();
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let i = y * w + x;
            let c = gray[i] as i32 * 5
                - gray[i - 1] as i32
                - gray[i + 1] as i32
                - gray[i - w] as i32
                - gray[i + w] as i32;
            sharp[i] = c.clamp(0, 255) as u8;
        }
    }

    // 写回 BGRA（灰度图）
    for i in 0..n {
        let v = sharp[i];
        bgra[i * 4] = v;
        bgra[i * 4 + 1] = v;
        bgra[i * 4 + 2] = v;
        bgra[i * 4 + 3] = 255;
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

    /// 浅灰字（153）配白底（255）：增强后字应明显变黑、底保持白。
    #[test]
    fn enhance_boost_low_contrast_text() {
        let (w, h) = (60usize, 20usize);
        let mut buf = vec![255u8; w * h * 4];
        // 中间画两行"文字"像素：灰度 153
        for y in 6..14 {
            for x in 10..50 {
                if x % 3 != 0 {
                    let i = (y * w + x) * 4;
                    buf[i] = 153;
                    buf[i + 1] = 153;
                    buf[i + 2] = 153;
                }
            }
        }
        enhance(&mut buf, w, h);

        let bg = buf[(1 * w + 1) * 4] as i32;
        let mut darkest = 255i32;
        for y in 6..14 {
            for x in 10..50 {
                if x % 3 != 0 {
                    let v = buf[(y * w + x) * 4] as i32;
                    darkest = darkest.min(v);
                }
            }
        }
        assert!(bg > 230, "背景应保持白，实际 {bg}");
        assert!(darkest < 100, "文字应变黑，实际最暗 {darkest}");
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

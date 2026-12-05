//! Windows UIA：读取当前焦点程序的选中文本及其屏幕坐标。
//! 阻塞调用，应在 spawn_blocking 里执行。仅适用于通过 UIA 暴露文本选区的程序
//! （浏览器、Office、编辑器、终端等）；游戏/自绘界面读不到。

use serde::Serialize;
use std::mem::size_of;
use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern,
    IUIAutomationTextRange, UIA_TextPatternId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_C, VK_CONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RMENU, VK_RSHIFT, VK_RWIN,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

#[derive(Serialize)]
pub struct Selection {
    pub text: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// 读取当前选中文本及其屏幕矩形（物理像素）。
/// 依次尝试：①鼠标光标下的元素 ②键盘焦点元素；并对每个元素**向上遍历祖先**，
/// 因为很多程序（IDEA/QQ 等）的 TextPattern 提供者在光标/焦点元素的上层（编辑器窗格/文档节点）。
pub fn read_selection() -> Result<Selection, String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("创建 UIA 失败: {e}"))?;
        // 遍历器为可选：创建失败则跳过祖先遍历，但仍先测光标/焦点元素的选区
        let walker = uia.ControlViewWalker().ok();
        let mut diag = String::new();

        let mut candidates: Vec<IUIAutomationElement> = Vec::new();
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            match uia.ElementFromPoint(pt) {
                Ok(e) => candidates.push(e),
                Err(_) => diag.push_str("光标元素查询失败; "),
            }
        }
        match uia.GetFocusedElement() {
            Ok(e) => candidates.push(e),
            Err(_) => diag.push_str("焦点元素查询失败; "),
        }

        for (idx, mut elem) in candidates.iter().cloned().enumerate() {
            let label = if idx == 0 { "光标" } else { "焦点" };
            for _ in 0..16 {
                if let Some(s) = try_selection_from(&elem) {
                    return Ok(s);
                }
                // 记录该元素：名称 + 是否支持文本模式，用于诊断
                let name = elem
                    .CurrentName()
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                let has_tp = elem
                    .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                    .is_ok();
                diag.push_str(&format!("[{label}][{name}]文本模式={has_tp}; "));
                let Some(w) = &walker else { break };
                match w.GetParentElement(&elem) {
                    Ok(p) => elem = p,
                    Err(_) => break,
                }
            }
        }

        // 诊断串很长（每个祖先元素一条），只能进日志。
        // 之前直接拼进错误信息，结果被当成提示文本弹到用户面前，
        // 出现"未选区（光标）[光标][]文本模式=false; ..."这种一屏乱码。
        eprintln!("[选区] UIA 没读到选区。诊断: {diag}");
        Err("没读到选区".into())
    }
}

/// 尝试从单个元素读取 TextPattern 选区；成功则返回 Selection。
unsafe fn try_selection_from(elem: &IUIAutomationElement) -> Option<Selection> {
    let tp = elem
        .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
        .ok()?;
    let ranges = tp.GetSelection().ok()?;
    let count = ranges.Length().ok()?;
    if count <= 0 {
        return None;
    }
    let range = ranges.GetElement(0).ok()?;
    let text = range.GetText(-1).ok()?;
    let text: String = text.to_string();
    if text.trim().is_empty() {
        return None;
    }
    let (x, y, w, h) = unsafe { bounding_rect(&range) };
    Some(Selection { text, x, y, w, h })
}

/// 复制并读取当前选区，结束时**还原剪贴板**（不占用/不破坏用户的剪贴板）。
/// 用于 UIA 读不到选区（IDEA、部分编辑器等）时，Alt+X 内部自动复制。
pub fn copy_selection_and_read() -> Result<String, String> {
    // 只读剪贴板：**不写哨兵、不还原**。
    //
    // 以前的实现是"写哨兵 → Ctrl+C → 读 → 把旧内容写回去"，
    // 这会在 Windows 剪贴板历史里留下三条记录，而且"写回旧内容"会让
    // 旧的截图重新变成最新的那一项——
    // 用户看到的现象就是：刚截的图粘不出来、粘出来是上一张、历史顺序反了。
    //
    // 现在改成用**剪贴板序列号**判断复制有没有生效，全程不写剪贴板。
    let seq_before = clipboard_seq();
    send_ctrl_c_safe();
    let mut text = String::new();
    for _ in 0..12 {
        std::thread::sleep(std::time::Duration::from_millis(70));
        if clipboard_seq() != seq_before {
            if let Ok(t) = arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
                if !t.trim().is_empty() {
                    text = t.trim().to_string();
                    break;
                }
            }
        }
    }
    if text.is_empty() {
        return Err("没抓到选区：目标软件没响应模拟复制。请确认选中了文字后重试，或手动 Ctrl+C 用「复制即译」。".to_string());
    }
    Ok(text)
}

/// 剪贴板序列号：内容每变一次就 +1。用来判断"我们的 Ctrl+C 有没有生效"，
/// 比写哨兵干净得多——不需要动剪贴板。
fn clipboard_seq() -> u32 {
    #[link(name = "user32")]
    extern "system" {
        fn GetClipboardSequenceNumber() -> u32;
    }
    unsafe { GetClipboardSequenceNumber() }
}

/// 合成 Ctrl+C（先松开可能残留的修饰键，否则会变成 Ctrl+Alt+C）。
fn send_ctrl_c_safe() {
    // 等物理按键松开，否则目标软件仍会把它当成 Ctrl+Alt+C
    {
        #[link(name = "user32")]
        extern "system" {
            fn GetAsyncKeyState(vk: i32) -> i16;
        }
        let start = std::time::Instant::now();
        while start.elapsed().as_millis() <= 400 {
            let down = unsafe {
                [0x11, 0x12, 0x10, 0x5B, 0x5C]
                    .iter()
                    .any(|&k| (GetAsyncKeyState(k) as u16 & 0x8000) != 0)
            };
            if !down {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
    }
    for vk in [VK_LMENU, VK_RMENU, VK_LSHIFT, VK_RSHIFT, VK_LWIN, VK_RWIN] {
        tap(vk, true);
    }
    std::thread::sleep(std::time::Duration::from_millis(20));
    tap(VK_CONTROL, false);
    std::thread::sleep(std::time::Duration::from_millis(20));
    tap(VK_C, false);
    std::thread::sleep(std::time::Duration::from_millis(15));
    tap(VK_C, true);
    std::thread::sleep(std::time::Duration::from_millis(15));
    tap(VK_CONTROL, true);
}

/// 发送一次键盘事件（up 为抬起）。
fn tap(vk: VIRTUAL_KEY, up: bool) {
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                time: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(std::slice::from_ref(&input), size_of::<INPUT>() as i32);
    }
}

/// 文本范围的屏幕包围矩形（物理像素）。多行选区取所有行矩形的并集。
unsafe fn bounding_rect(range: &IUIAutomationTextRange) -> (i32, i32, i32, i32) {
    if let Ok(sa) = range.GetBoundingRectangles() {
        let sa = &*sa;
        let n = sa.rgsabound[0].cElements as usize;
        if n >= 4 {
            let p = sa.pvData as *const f64;
            let v = core::slice::from_raw_parts(p, n);
            let (mut minx, mut miny) = (f64::MAX, f64::MAX);
            let (mut maxx, mut maxy) = (f64::MIN, f64::MIN);
            for r in v.chunks(4) {
                if r.len() < 4 || r[2] <= 0.0 || r[3] <= 0.0 {
                    continue;
                }
                let (x, y, w, h) = (r[0], r[1], r[2], r[3]);
                minx = minx.min(x);
                miny = miny.min(y);
                maxx = maxx.max(x + w);
                maxy = maxy.max(y + h);
            }
            if minx <= maxx && miny <= maxy {
                return (
                    minx as i32,
                    miny as i32,
                    (maxx - minx) as i32,
                    (maxy - miny) as i32,
                );
            }
        }
    }
    (0, 0, 0, 0)
}

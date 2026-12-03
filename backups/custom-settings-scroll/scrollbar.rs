//! Windows 标准垂直滚动条。设置页保存内容偏移，轨道和鼠标捕获由系统控件管理。

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Controls::SetScrollInfo;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetScrollInfo, GetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_STYLE, SB_BOTTOM,
    SB_CTL,
    SB_LINEDOWN, SB_LINEUP, SB_PAGEDOWN, SB_PAGEUP, SB_THUMBPOSITION, SB_THUMBTRACK, SB_TOP,
    SBS_VERT, SCROLLBAR_COMMAND, SCROLLINFO, SIF_PAGE, SIF_POS, SIF_RANGE, SIF_TRACKPOS,
    SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WINDOW_STYLE, WS_CHILD,
    WS_VISIBLE,
};

use super::layout::{s, ROW_H};

pub fn create(parent: HWND) -> HWND {
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows::core::w!("SCROLLBAR"),
            windows::core::PCWSTR::null(),
            WS_CHILD | WINDOW_STYLE(SBS_VERT as u32),
            0, 0, 0, 0,
            parent, None, None, None,
        ).unwrap_or_else(|err| {
            crate::probe::log(&format!("settings: native scrollbar creation failed: {err}"));
            HWND::default()
        })
    }
}

pub fn place(control: HWND, dpi: u32, (width, height): (i32, i32)) {
    if control.is_invalid() {
        return;
    }
    let bar_width = s(dpi, 16);
    let top = s(dpi, crate::titlebar::TB_H);
    unsafe {
        let _ = SetWindowPos(
            control, None, width - bar_width, top, bar_width, (height - top).max(0),
            SWP_NOACTIVATE | SWP_NOZORDER,
        );
    }
}

pub fn sync(control: HWND, viewport: i32, content: i32, position: i32) {
    if control.is_invalid() || viewport <= 0 {
        return;
    }
    unsafe {
        let overflow = content > viewport;
        if overflow {
            let info = SCROLLINFO {
                cbSize: size_of::<SCROLLINFO>() as u32,
                fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                nMax: content - 1,
                nPage: viewport as u32,
                nPos: position,
                ..Default::default()
            };
            SetScrollInfo(control, SB_CTL, &info, true);
        }
        let visible = GetWindowLongPtrW(control, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0;
        if visible != overflow {
            let _ = ShowWindow(control, if overflow { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
    }
}

pub fn requested_position(
    control: HWND,
    command: SCROLLBAR_COMMAND,
    reported_thumb: i32,
    current: i32,
    viewport: i32,
    dpi: u32,
) -> Option<i32> {
    let step = s(dpi, ROW_H);
    match command {
        SB_LINEUP => Some(current - step),
        SB_LINEDOWN => Some(current + step),
        SB_PAGEUP => Some(current - viewport),
        SB_PAGEDOWN => Some(current + viewport),
        SB_TOP => Some(0),
        SB_BOTTOM => Some(i32::MAX),
        SB_THUMBPOSITION => Some(reported_thumb),
        SB_THUMBTRACK => {
            let mut info = SCROLLINFO {
                cbSize: size_of::<SCROLLINFO>() as u32,
                fMask: SIF_TRACKPOS,
                ..Default::default()
            };
            unsafe { GetScrollInfo(control, SB_CTL, &mut info) }.ok()?;
            Some(info.nTrackPos)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, WS_POPUP};

    #[test]
    fn native_control_clamps_position_and_hides_when_content_fits() {
        unsafe {
            let parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("STATIC"),
                windows::core::PCWSTR::null(),
                WS_POPUP,
                0, 0, 200, 100,
                None, None, None, None,
            ).expect("create hidden settings test window");
            let control = create(parent);
            place(control, 96, (200, 100));
            sync(control, 100, 300, 250);
            let mut info = SCROLLINFO {
                cbSize: size_of::<SCROLLINFO>() as u32,
                fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                ..Default::default()
            };
            let info_result = GetScrollInfo(control, SB_CTL, &mut info);
            let shown = GetWindowLongPtrW(control, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0;
            sync(control, 300, 300, 0);
            let hidden = GetWindowLongPtrW(control, GWL_STYLE) as u32 & WS_VISIBLE.0 == 0;
            let _ = DestroyWindow(parent);

            assert!(info_result.is_ok());
            assert_eq!((info.nMax, info.nPage, info.nPos), (299, 100, 200));
            assert!(shown && hidden);
        }
    }
}

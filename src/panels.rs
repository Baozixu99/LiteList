//! Native panels for notes, task tags, reminder settings and notification inbox.
#![allow(unsafe_op_in_unsafe_fn)]
use crate::{
    model::{Note, Task},
    render::wide,
};
use std::{
    cell::{Cell, RefCell},
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
};
use windows_sys::Win32::System::SystemServices::{SS_LEFTNOWORDWRAP, SS_NOPREFIX};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{Diagnostics::Debug::MessageBeep, LibraryLoader::*},
    UI::{
        Controls::*,
        HiDpi::*,
        Input::KeyboardAndMouse::*,
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};
pub const PANEL_EVENT: u32 = WM_APP + 20;
#[derive(Clone, Copy)]
pub enum Kind {
    Note,
    Tags,
    Reminder,
    Alert,
}
pub enum Event {
    Changed(HWND),
    Closed(HWND),
    DeleteNote(HWND),
    SaveTags(HWND),
    SaveReminder(HWND),
    Dismiss(HWND),
    Pin(HWND),
}
thread_local! {static QUEUE:RefCell<Vec<Event>>=const{RefCell::new(Vec::new())};}
pub fn drain() -> Vec<Event> {
    QUEUE.with(|q| std::mem::take(&mut *q.borrow_mut()))
}
struct Context {
    main: HWND,
    kind: Kind,
    font: Cell<HFONT>,
    brush: HBRUSH,
    scale: Cell<f32>,
    title_changed: Cell<bool>,
    body_changed: Cell<bool>,
}
impl Drop for Context {
    fn drop(&mut self) {
        unsafe {
            if !self.font.get().is_null() {
                DeleteObject(self.font.get());
            }
            if !self.brush.is_null() {
                DeleteObject(self.brush);
            }
        }
    }
}
unsafe fn signal(c: &Context, event: Event) {
    QUEUE.with(|q| q.borrow_mut().push(event));
    PostMessageW(c.main, PANEL_EVENT, 0, 0);
}
unsafe fn toggle_reminder_controls(hwnd: HWND) {
    let enabled = SendMessageW(GetDlgItem(hwnd, 103), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
    for id in [111, 112, 113, 114, 104] {
        EnableWindow(GetDlgItem(hwnd, id), enabled as i32);
    }
}
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(l as *const CREATESTRUCTW);
        // The caller owns the context until WM_NCCREATE. On creation failure
        // either its local Option or WM_NCDESTROY releases the resources.
        let slot = &mut *cs.lpCreateParams.cast::<Option<Box<Context>>>();
        let Some(context) = slot.take() else {
            return 0;
        };
        let ptr = Box::into_raw(context);
        SetLastError(0);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        if GetLastError() != 0 {
            drop(Box::from_raw(ptr));
            return 0;
        }
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Context;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let c = &*ptr;
    match msg {
        WM_SIZE if w != SIZE_MINIMIZED as usize => {
            layout(hwnd, c);
            return 0;
        }
        DM_GETDEFID => {
            let id = match c.kind {
                Kind::Reminder | Kind::Tags => 201,
                Kind::Alert => 203,
                Kind::Note => return 0,
            };
            return ((DC_HASDEFID << 16) | id) as isize;
        }
        WM_COMMAND => {
            let id = w & 0xffff;
            let code = (w >> 16) & 0xffff;
            if code == EN_CHANGE as usize && matches!(c.kind, Kind::Note) {
                match id {
                    101 => c.title_changed.set(true),
                    102 => c.body_changed.set(true),
                    _ => return 0,
                }
                SetTimer(hwnd, 1, 450, None);
            }
            if code == BN_CLICKED as usize {
                match id {
                    103 => toggle_reminder_controls(hwnd),
                    201 if matches!(c.kind, Kind::Tags) => signal(c, Event::SaveTags(hwnd)),
                    201 if matches!(c.kind, Kind::Reminder) => signal(c, Event::SaveReminder(hwnd)),
                    202 => signal(c, Event::Closed(hwnd)),
                    203 => signal(c, Event::Dismiss(hwnd)),
                    204 => signal(c, Event::Pin(hwnd)),
                    id if id == IDCANCEL as usize => {
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    }
                    205 if MessageBoxW(
                        hwnd,
                        wide("删除这张便签？此操作无法撤销。").as_ptr(),
                        wide("删除便签").as_ptr(),
                        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                    ) == IDYES =>
                    {
                        signal(c, Event::DeleteNote(hwnd));
                    }
                    _ => {}
                }
            }
            return 0;
        }
        WM_TIMER if w == 1 => {
            KillTimer(hwnd, 1);
            signal(c, Event::Changed(hwnd));
            return 0;
        }
        WM_EXITSIZEMOVE if matches!(c.kind, Kind::Note) => {
            signal(c, Event::Changed(hwnd));
            return 0;
        }
        WM_CLOSE => {
            signal(
                c,
                if matches!(c.kind, Kind::Alert) {
                    Event::Dismiss(hwnd)
                } else {
                    Event::Closed(hwnd)
                },
            );
            return 0;
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
            let dc = w as HDC;
            let note = matches!(c.kind, Kind::Note);
            SetTextColor(dc, if note { 0x00313242 } else { 0x00262e36 });
            SetBkColor(dc, if note { 0x00f1f7fb } else { 0x00f7f8fa });
            return c.brush as isize;
        }
        WM_DPICHANGED => {
            let r = *(l as *const RECT);
            c.scale.set(GetDpiForWindow(hwnd).max(96) as f32 / 96.);
            let font = make_font(c.scale.get());
            if !font.is_null() {
                let old = c.font.replace(font);
                let mut child = GetWindow(hwnd, GW_CHILD);
                while !child.is_null() {
                    SendMessageW(child, WM_SETFONT, font as usize, 1);
                    child = GetWindow(child, GW_HWNDNEXT);
                }
                DeleteObject(old);
            }
            SetWindowPos(
                hwnd,
                null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            layout(hwnd, &*ptr);
            return 0;
        }
        WM_GETMINMAXINFO => {
            let m = &mut *(l as *mut MINMAXINFO);
            let s = c.scale.get();
            let (width, height) = match c.kind {
                Kind::Reminder => (380., 375.),
                Kind::Tags => (380., 270.),
                _ => (300., 250.),
            };
            m.ptMinTrackSize = POINT {
                x: (width * s) as i32,
                y: (height * s) as i32,
            };
            return 0;
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            return DefWindowProcW(hwnd, msg, w, l);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, w, l)
}
unsafe fn make_font(scale: f32) -> HFONT {
    CreateFontW(
        -(15. * scale) as i32,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        0,
        0,
        CLEARTYPE_QUALITY as u32,
        0,
        wide("Microsoft YaHei UI").as_ptr(),
    )
}
// Multiline EDIT omits EN_CHANGE for WM_SETTEXT. Include replacements from
// accessibility tools in the same debounced save path as keyboard edits.
unsafe extern "system" fn note_edit_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    subclass_id: usize,
    _: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        RemoveWindowSubclass(hwnd, Some(note_edit_proc), subclass_id);
    }
    let result = DefSubclassProc(hwnd, msg, w, l);
    if msg == WM_SETTEXT && result != 0 {
        let parent = GetParent(hwnd);
        if !parent.is_null() {
            SendMessageW(
                parent,
                WM_COMMAND,
                (EN_CHANGE as usize) << 16 | 102,
                hwnd as isize,
            );
        }
    }
    result
}

unsafe fn control(
    hwnd: HWND,
    class: &str,
    text: &str,
    id: usize,
    style: u32,
) -> Result<HWND, String> {
    let c = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Context);
    // A single huge line (for example a pasted log or URL) makes the native
    // word-wrap path very slow. Preserve it intact using a horizontal scrollbar.
    let style = if class == "EDIT"
        && style & ES_MULTILINE as u32 != 0
        && text.lines().any(|line| line.len() > 8192)
    {
        style | ES_AUTOHSCROLL as u32 | WS_HSCROLL
    } else {
        style
    };
    let child = CreateWindowExW(
        0,
        wide(class).as_ptr(),
        null(),
        WS_CHILD | WS_VISIBLE | style,
        0,
        0,
        10,
        10,
        hwnd,
        id as HMENU,
        GetModuleHandleW(null()),
        null(),
    );
    if child.is_null() {
        return Err(format!(
            "无法创建面板控件 {class}：{}",
            std::io::Error::last_os_error()
        ));
    }
    SendMessageW(child, WM_SETFONT, c.font.get() as usize, 1);
    SetWindowTheme(child, wide("Explorer").as_ptr(), null());
    // CreateWindowExW can fail when a long note is passed as the window name.
    // Populate controls only after creation and check that EDIT received all text.
    if !text.is_empty() {
        if class == "EDIT" && style & ES_MULTILINE as u32 != 0 {
            layout(hwnd, c);
        }
        set_control_text(child, text, class == "EDIT")?;
    }
    if matches!(c.kind, Kind::Note)
        && id == 102
        && SetWindowSubclass(child, Some(note_edit_proc), 1, 0) == 0
    {
        return Err("无法监听便签编辑".into());
    }
    Ok(child)
}
unsafe fn set_control_text(child: HWND, text: &str, verify_length: bool) -> Result<(), String> {
    let value = wide(text);
    if SetWindowTextW(child, value.as_ptr()) == 0
        || (verify_length && GetWindowTextLengthW(child) as usize != value.len() - 1)
    {
        return Err("面板内容未能完整载入，已保留原文".into());
    }
    Ok(())
}
unsafe fn layout(hwnd: HWND, c: &Context) {
    let mut r: RECT = zeroed();
    GetClientRect(hwnd, &mut r);
    let s = c.scale.get();
    let w = r.right as f32 / s;
    let h = r.bottom as f32 / s;
    let place = |id: i32, x: f32, y: f32, width: f32, height: f32| {
        let child = GetDlgItem(hwnd, id);
        if !child.is_null() {
            MoveWindow(
                child,
                (x * s) as i32,
                (y * s) as i32,
                (width.max(1.) * s) as i32,
                (height.max(1.) * s) as i32,
                1,
            );
        }
    };
    match c.kind {
        Kind::Note => {
            place(101, 16., 16., w - 166., 31.);
            place(204, w - 142., 16., 58., 31.);
            place(205, w - 76., 16., 60., 31.);
            place(102, 16., 60., w - 32., h - 76.);
        }
        Kind::Tags => {
            place(301, 18., 14., w - 36., 26.);
            place(302, 18., 47., w - 36., 24.);
            place(105, 18., 76., w - 36., h - 138.);
            place(201, w - 202., h - 47., 88., 31.);
            place(202, w - 104., h - 47., 86., 31.);
        }
        Kind::Reminder => {
            place(301, 18., 14., w - 36., 26.);
            place(103, 18., 48., w - 36., 26.);
            place(302, 18., 83., w - 36., 22.);
            place(111, 18., 107., w - 146., 30.);
            place(112, w - 120., 107., 102., 30.);
            place(303, 18., 150., w - 36., 22.);
            place(113, 18., 174., w - 146., 30.);
            place(114, w - 120., 174., 102., 30.);
            place(304, 18., 217., w - 36., 22.);
            place(104, 18., 241., w - 36., 30.);
            place(201, w - 202., h - 47., 88., 31.);
            place(202, w - 104., h - 47., 86., 31.);
        }
        Kind::Alert => {
            place(301, 18., 12., w - 36., 26.);
            place(102, 18., 47., w - 36., h - 110.);
            place(203, w - 128., h - 47., 110., 31.);
        }
    }
}
// Keep unshown windows scoped until every control has been created successfully.
// An incomplete note must never be read back as an empty one.
struct PendingPanel(HWND);
impl Drop for PendingPanel {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }
}
fn fit_to_work_area([x, y, width, height]: [i32; 4], work: RECT) -> [i32; 4] {
    let width = width.min(work.right - work.left);
    let height = height.min(work.bottom - work.top);
    [
        x.clamp(work.left, work.right - width),
        y.clamp(work.top, work.bottom - height),
        width,
        height,
    ]
}
unsafe fn create(
    main: HWND,
    kind: Kind,
    title: &str,
    [x, y, w, h]: [i32; 4],
    top: bool,
) -> Result<PendingPanel, String> {
    let instance = GetModuleHandleW(null());
    let class = wide("LiteListNativePanelV3");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(proc),
        hInstance: instance,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_WINDOW + 1) as HBRUSH,
        lpszClassName: class.as_ptr(),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err("无法注册桌面面板".into());
    }
    let monitor = if matches!(kind, Kind::Note) {
        MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST)
    } else {
        MonitorFromWindow(main, MONITOR_DEFAULTTONEAREST)
    };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..zeroed()
    };
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return Err("无法获取显示区域".into());
    }
    let scale = GetDpiForWindow(main).max(96) as f32 / 96.;
    let position = |s: f32| {
        let width = (w as f32 * s).round() as i32;
        let height = (h as f32 * s).round() as i32;
        let work = info.rcWork;
        let (x, y) = if matches!(kind, Kind::Note) {
            (x, y)
        } else {
            (
                work.left + (work.right - work.left - width) / 2,
                work.top + (work.bottom - work.top - height) / 2,
            )
        };
        fit_to_work_area([x, y, width, height], work)
    };
    let [x, y, width, height] = position(scale);
    let context = Box::new(Context {
        main,
        kind,
        font: Cell::new(make_font(scale)),
        brush: CreateSolidBrush(if matches!(kind, Kind::Note) {
            0x00f1f7fb
        } else {
            0x00f7f8fa
        }),
        scale: Cell::new(scale),
        title_changed: Cell::new(false),
        body_changed: Cell::new(false),
    });
    if context.font.get().is_null() || context.brush.is_null() {
        return Err("无法初始化桌面面板字体和画刷".into());
    }
    let mut slot = Some(context);
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | if top { WS_EX_TOPMOST } else { 0 },
        class.as_ptr(),
        wide(title).as_ptr(),
        WS_OVERLAPPEDWINDOW,
        x,
        y,
        width,
        height,
        null_mut(),
        null_mut(),
        instance,
        (&mut slot as *mut Option<Box<Context>>).cast(),
    );
    if hwnd.is_null() {
        return Err("无法创建桌面面板".into());
    }
    let panel = PendingPanel(hwnd);
    let c = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Context)
        .as_ref()
        .ok_or("桌面面板未初始化")?;
    // Notes can reopen on a different monitor from the main panel.
    let actual = GetDpiForWindow(hwnd).max(96) as f32 / 96.;
    if actual != c.scale.get() {
        let font = make_font(actual);
        if font.is_null() {
            return Err("无法设置面板字体大小".into());
        }
        c.scale.set(actual);
        DeleteObject(c.font.replace(font));
        let [x, y, width, height] = position(actual);
        SetWindowPos(
            hwnd,
            null_mut(),
            x,
            y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    Ok(panel)
}
unsafe fn show(mut panel: PendingPanel, activate: bool) -> HWND {
    let hwnd = std::mem::replace(&mut panel.0, null_mut());
    let c = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Context);
    layout(hwnd, c);
    ShowWindow(
        hwnd,
        if activate {
            SW_SHOWNORMAL
        } else {
            SW_SHOWNOACTIVATE
        },
    );
    if activate {
        SetForegroundWindow(hwnd);
    }
    hwnd
}
unsafe fn picker(
    hwnd: HWND,
    id: usize,
    time: bool,
    value: Option<SYSTEMTIME>,
    optional: bool,
) -> Result<(), String> {
    let style = WS_TABSTOP
        | if time {
            DTS_TIMEFORMAT
        } else {
            DTS_SHORTDATECENTURYFORMAT
        }
        | if optional { DTS_SHOWNONE } else { 0 };
    let h = control(hwnd, "SysDateTimePick32", "", id, style)?;
    // Scheduling and storage use minutes. Hide seconds so they cannot silently disappear on save.
    if time {
        SendMessageW(h, DTM_SETFORMATW, 0, wide("HH':'mm").as_ptr() as isize);
    }
    let success = if let Some(value) = value {
        SendMessageW(
            h,
            DTM_SETSYSTEMTIME,
            GDT_VALID as usize,
            &value as *const SYSTEMTIME as isize,
        )
    } else {
        SendMessageW(h, DTM_SETSYSTEMTIME, GDT_NONE as usize, 0)
    };
    if success == 0 {
        return Err("无法设置提醒日期或时间".into());
    }
    Ok(())
}
fn note_body(body: &str) -> String {
    body.replace("\r\n", "\n").replace('\n', "\r\n")
}

// WM_SETTEXT synchronously delivers EN_CHANGE, including a synthesized one
// from note_edit_proc. Loading stored content must never trigger autosave.
unsafe fn finish_note_load(hwnd: HWND) {
    for (id, limit) in [(102, 200_000), (101, 150)] {
        let child = GetDlgItem(hwnd, id);
        let length = GetWindowTextLengthW(child) as usize;
        SendMessageW(child, EM_SETLIMITTEXT, length.max(limit), 0);
    }
    let c = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Context);
    c.title_changed.set(false);
    c.body_changed.set(false);
    KillTimer(hwnd, 1);
}

pub unsafe fn note_editing(hwnd: HWND) -> bool {
    let Some(c) = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Context).as_ref() else {
        return true;
    };
    let focus = GetFocus();
    !matches!(c.kind, Kind::Note)
        || c.title_changed.get()
        || c.body_changed.get()
        || !focus.is_null() && (focus == GetDlgItem(hwnd, 101) || focus == GetDlgItem(hwnd, 102))
}

/// Refresh only a changed, idle note. Leave a focused editor (including
/// uncommitted IME input) and any unsaved native edits entirely untouched.
pub unsafe fn sync_note(hwnd: HWND, n: &Note) -> Result<(), String> {
    if note_editing(hwnd) {
        return Err("便签正在编辑，请稍后重试".into());
    }
    let result = (|| {
        if text(hwnd, 101) != n.title {
            set_control_text(GetDlgItem(hwnd, 101), &n.title, true)?;
        }
        let body = note_body(&n.body);
        if text(hwnd, 102) != body {
            set_control_text(GetDlgItem(hwnd, 102), &body, true)?;
        }
        Ok(())
    })();
    finish_note_load(hwnd);
    result
}

pub unsafe fn note(main: HWND, n: &Note) -> Result<HWND, String> {
    let panel = create(
        main,
        Kind::Note,
        "LiteList 便签",
        [n.x, n.y, n.width, n.height],
        n.topmost,
    )?;
    let hwnd = panel.0;
    control(
        hwnd,
        "EDIT",
        &n.title,
        101,
        WS_TABSTOP | ES_AUTOHSCROLL as u32,
    )?;
    control(
        hwnd,
        "BUTTON",
        if n.topmost { "已置顶" } else { "置顶" },
        204,
        WS_TABSTOP | BS_FLAT as u32,
    )?;
    control(hwnd, "BUTTON", "删除", 205, WS_TABSTOP | BS_FLAT as u32)?;
    control(
        hwnd,
        "EDIT",
        &note_body(&n.body),
        102,
        WS_TABSTOP
            | WS_VSCROLL
            | ES_MULTILINE as u32
            | ES_AUTOVSCROLL as u32
            | ES_WANTRETURN as u32,
    )?;
    finish_note_load(hwnd);
    Ok(show(panel, false))
}
unsafe fn save_cancel(hwnd: HWND) -> Result<(), String> {
    control(
        hwnd,
        "BUTTON",
        "保存",
        201,
        WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
    )?;
    control(
        hwnd,
        "BUTTON",
        "取消",
        202,
        WS_TABSTOP | BS_PUSHBUTTON as u32,
    )?;
    Ok(())
}

pub unsafe fn tags(main: HWND, t: &Task) -> Result<HWND, String> {
    let panel = create(
        main,
        Kind::Tags,
        "编辑标签 · LiteList",
        [0, 0, 460, 330],
        true,
    )?;
    let hwnd = panel.0;
    control(
        hwnd,
        "STATIC",
        &t.text,
        301,
        SS_LEFTNOWORDWRAP | SS_NOPREFIX,
    )?;
    control(
        hwnd,
        "STATIC",
        "用逗号或换行分隔，最多 12 个，每个限 32 字",
        302,
        0,
    )?;
    let edit = control(
        hwnd,
        "EDIT",
        &t.tags.join("\r\n"),
        105,
        WS_TABSTOP
            | WS_BORDER
            | WS_VSCROLL
            | ES_MULTILINE as u32
            | ES_AUTOVSCROLL as u32
            | ES_WANTRETURN as u32,
    )?;
    save_cancel(hwnd)?;
    let hwnd = show(panel, true);
    SetFocus(edit);
    SendMessageW(edit, EM_SETSEL, GetWindowTextLengthW(edit) as usize, -1);
    Ok(hwnd)
}

pub unsafe fn tag_values(hwnd: HWND) -> Result<Vec<String>, String> {
    let tags: Vec<_> = text(hwnd, 105)
        .split([',', '，', '\r', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    crate::model::validate_meta(&tags, "normal")?;
    Ok(tags)
}

pub unsafe fn reminder(main: HWND, t: &Task) -> Result<HWND, String> {
    let panel = create(
        main,
        Kind::Reminder,
        "提醒设置 · LiteList",
        [0, 0, 460, 375],
        true,
    )?;
    let hwnd = panel.0;
    control(
        hwnd,
        "STATIC",
        &t.text,
        301,
        SS_LEFTNOWORDWRAP | SS_NOPREFIX,
    )?;
    let checkbox = control(
        hwnd,
        "BUTTON",
        "启用提醒",
        103,
        WS_TABSTOP | BS_AUTOCHECKBOX as u32,
    )?;
    let reminder = t.reminder.as_ref();
    let enabled = reminder.is_some_and(|r| r.enabled);
    SendMessageW(
        checkbox,
        BM_SETCHECK,
        if enabled {
            BST_CHECKED as usize
        } else {
            BST_UNCHECKED as usize
        },
        0,
    );
    let due = reminder.and_then(|r| crate::reminders::local_time(r.due_at));
    let early = reminder
        .and_then(|r| r.early_at)
        .and_then(crate::reminders::local_time);
    let mut now = SYSTEMTIME::default();
    if due.is_none() {
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut now);
    }
    let due = due.unwrap_or(now);
    control(hwnd, "STATIC", "到点提醒", 302, 0)?;
    picker(hwnd, 111, false, Some(due), false)?;
    picker(hwnd, 112, true, Some(due), false)?;
    control(hwnd, "STATIC", "提前提醒（可选）", 303, 0)?;
    picker(hwnd, 113, false, early, true)?;
    picker(hwnd, 114, true, early, true)?;
    control(hwnd, "STATIC", "提醒备注（可选）", 304, 0)?;
    let note = control(
        hwnd,
        "EDIT",
        reminder.map(|r| r.early_note.as_str()).unwrap_or_default(),
        104,
        WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32,
    )?;
    SendMessageW(note, EM_SETLIMITTEXT, 1000, 0);
    save_cancel(hwnd)?;
    toggle_reminder_controls(hwnd);
    Ok(show(panel, true))
}
pub unsafe fn alert(main: HWND, text: &str) -> Result<HWND, String> {
    let panel = create(
        main,
        Kind::Alert,
        "待办提醒 · LiteList",
        [0, 0, 450, 330],
        true,
    )?;
    let hwnd = panel.0;
    control(hwnd, "STATIC", "有待办需要你的注意", 301, 0)?;
    control(
        hwnd,
        "EDIT",
        text,
        102,
        WS_TABSTOP | WS_VSCROLL | ES_MULTILINE as u32 | ES_READONLY as u32 | ES_AUTOVSCROLL as u32,
    )?;
    control(
        hwnd,
        "BUTTON",
        "知道了",
        203,
        WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
    )?;
    let hwnd = show(panel, false);
    MessageBeep(MB_ICONINFORMATION);
    Ok(hwnd)
}
pub unsafe fn text(hwnd: HWND, id: i32) -> String {
    let h = GetDlgItem(hwnd, id);
    let n = GetWindowTextLengthW(h).max(0);
    let mut b = vec![0u16; n as usize + 1];
    let n = GetWindowTextW(h, b.as_mut_ptr(), b.len() as i32).max(0);
    String::from_utf16_lossy(&b[..n as usize])
}
unsafe fn picker_value(hwnd: HWND, id: i32) -> Option<SYSTEMTIME> {
    let mut value = SYSTEMTIME::default();
    if SendMessageW(
        GetDlgItem(hwnd, id),
        DTM_GETSYSTEMTIME,
        0,
        &mut value as *mut SYSTEMTIME as isize,
    ) == GDT_VALID as isize
    {
        Some(value)
    } else {
        None
    }
}
pub unsafe fn reminder_values(
    hwnd: HWND,
) -> Result<(bool, SYSTEMTIME, Option<SYSTEMTIME>, String), String> {
    let enabled = SendMessageW(GetDlgItem(hwnd, 103), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
    let date = picker_value(hwnd, 111).ok_or("请选择到点日期")?;
    let time = picker_value(hwnd, 112).ok_or("请选择到点时间")?;
    let due = SYSTEMTIME {
        wYear: date.wYear,
        wMonth: date.wMonth,
        wDay: date.wDay,
        wHour: time.wHour,
        wMinute: time.wMinute,
        ..Default::default()
    };
    if !enabled {
        return Ok((false, due, None, text(hwnd, 104)));
    }
    let early_date = picker_value(hwnd, 113);
    let early_time = picker_value(hwnd, 114);
    let early = match (early_date, early_time) {
        (None, None) => None,
        (Some(d), Some(t)) => Some(SYSTEMTIME {
            wYear: d.wYear,
            wMonth: d.wMonth,
            wDay: d.wDay,
            wHour: t.wHour,
            wMinute: t.wMinute,
            ..Default::default()
        }),
        _ => return Err("提前提醒请同时选择日期和时间".into()),
    };
    Ok((enabled, due, early, text(hwnd, 104)))
}
pub unsafe fn note_values(hwnd: HWND, n: &mut Note) {
    let Some(c) = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Context).as_ref() else {
        return;
    };
    // Snapshot the controls that changed, retaining untouched imported line
    // endings and avoiding full-body copies on unrelated saves.
    if c.title_changed.replace(false) {
        n.title = text(hwnd, 101);
    }
    if c.body_changed.replace(false) {
        n.body = text(hwnd, 102);
    }
    if IsIconic(hwnd) != 0 || IsZoomed(hwnd) != 0 {
        return;
    }
    let mut r: RECT = zeroed();
    if GetWindowRect(hwnd, &mut r) == 0 {
        return;
    }
    let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.;
    n.x = r.left;
    n.y = r.top;
    n.width = ((r.right - r.left) as f32 / s).round() as i32;
    n.height = ((r.bottom - r.top) as f32 / s).round() as i32;
}
pub unsafe fn is_dialog_message(msg: &MSG) -> bool {
    if !(WM_KEYFIRST..=WM_KEYLAST).contains(&msg.message) {
        return false;
    }
    let root = GetAncestor(msg.hwnd, GA_ROOT);
    let mut name = [0u16; 80];
    let len = GetClassNameW(root, name.as_mut_ptr(), 80);
    if name[..len.max(0) as usize]
        .iter()
        .copied()
        .eq("LiteListNativePanelV3".encode_utf16())
    {
        return IsDialogMessageW(root, msg) != 0;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offscreen_notes_fit_remaining_display() {
        let work = RECT {
            left: -1280,
            right: 0,
            top: 32,
            bottom: 800,
        };
        assert_eq!(
            fit_to_work_area([i32::MAX, i32::MIN, 400, 300], work),
            [-400, 32, 400, 300]
        );
        assert_eq!(
            fit_to_work_area([0, 0, 1500, 900], work),
            [-1280, 32, 1280, 768]
        );
    }

    #[test]
    fn hidden_note_retains_long_body_on_title_change_then_saves_body_edits() {
        unsafe {
            let window = create(null_mut(), Kind::Note, "test", [0, 0, 360, 360], false).unwrap();
            let hwnd = window.0;
            let mut n = Note {
                body: "abcdefgh\r\n".repeat(20_000) + "B",
                ..Note::default()
            };
            let title = control(hwnd, "EDIT", "", 101, 0).unwrap();
            let edit = control(
                hwnd,
                "EDIT",
                &n.body,
                102,
                ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32,
            )
            .unwrap();
            SendMessageW(edit, EM_SETLIMITTEXT, 210_000, 0);
            SetWindowTextW(title, wide("新标题").as_ptr());
            note_values(hwnd, &mut n);
            assert_eq!(n.title, "新标题");
            assert_eq!(n.body.len(), 200_001);
            SendMessageW(edit, EM_SETSEL, 200_001, 200_001);
            SendMessageW(edit, EM_REPLACESEL, 1, wide("尾").as_ptr() as isize);
            note_values(hwnd, &mut n);
            assert!(n.body.ends_with("B尾"));
            SetWindowTextW(edit, wide("替换过的正文").as_ptr());
            note_values(hwnd, &mut n);
            assert_eq!(n.body, "替换过的正文");
        }
    }

    #[test]
    fn syncing_an_idle_note_preserves_line_endings_and_rejects_pending_typing() {
        unsafe {
            let window = create(null_mut(), Kind::Note, "test", [0, 0, 360, 360], false).unwrap();
            let hwnd = window.0;
            let title = control(hwnd, "EDIT", "原题", 101, 0).unwrap();
            let body = control(hwnd, "EDIT", "", 102, ES_MULTILINE as u32).unwrap();
            finish_note_load(hwnd);
            let mut n = Note {
                title: "来自 CLI".into(),
                body: "第一行\n第二行\r\n第三行".into(),
                ..Note::default()
            };
            assert!(!note_editing(hwnd));
            sync_note(hwnd, &n).unwrap();
            assert!(!note_editing(hwnd));
            assert_eq!(text(hwnd, 101), n.title);
            assert_eq!(text(hwnd, 102), "第一行\r\n第二行\r\n第三行");
            SetWindowTextW(title, wide("手动改标题").as_ptr());
            assert!(note_editing(hwnd));
            assert!(sync_note(hwnd, &n).is_err());
            note_values(hwnd, &mut n);
            assert_eq!(n.title, "手动改标题");
            assert_eq!(n.body, "第一行\n第二行\r\n第三行");
            SetWindowTextW(body, wide("手动改正文").as_ptr());
            assert!(note_editing(hwnd));
            assert!(sync_note(hwnd, &n).is_err());
            note_values(hwnd, &mut n);
            assert_eq!(n.body, "手动改正文");
            n.body.clear();
            sync_note(hwnd, &n).unwrap();
            assert_eq!(text(hwnd, 102), "");
            assert!(!note_editing(hwnd));
        }
    }

    #[test]
    fn tags_panel_supports_multiline_editing_validation_and_clearing() {
        unsafe {
            let window = create(null_mut(), Kind::Tags, "test", [0, 0, 460, 330], false).unwrap();
            let hwnd = window.0;
            let edit = control(hwnd, "EDIT", "", 105, ES_MULTILINE as u32).unwrap();
            save_cancel(hwnd).unwrap();
            SetWindowTextW(edit, wide(" 开发，会议\r\n , Release 1,").as_ptr());
            assert_eq!(tag_values(hwnd).unwrap(), ["开发", "会议", "Release 1"]);
            SetWindowTextW(edit, wide("Demo, demo").as_ptr());
            assert!(tag_values(hwnd).is_err());
            SetWindowTextW(edit, wide(&"长".repeat(33)).as_ptr());
            assert!(tag_values(hwnd).is_err());
            SetWindowTextW(edit, wide("").as_ptr());
            assert!(tag_values(hwnd).unwrap().is_empty());
            SendMessageW(hwnd, WM_COMMAND, 201, 0);
            assert!(matches!(drain().as_slice(), [Event::SaveTags(h)] if *h == hwnd));
            SendMessageW(hwnd, WM_COMMAND, 202, 0);
            assert!(matches!(drain().as_slice(), [Event::Closed(h)] if *h == hwnd));
        }
    }

    #[test]
    fn long_unbroken_note_uses_horizontal_scrolling() {
        unsafe {
            let window = create(null_mut(), Kind::Note, "test", [0, 0, 360, 360], false).unwrap();
            let body = "x".repeat(200_000);
            let edit = control(
                window.0,
                "EDIT",
                &body,
                102,
                ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32,
            )
            .unwrap();
            assert_ne!(GetWindowLongW(edit, GWL_STYLE) & ES_AUTOHSCROLL, 0);
            assert_eq!(text(window.0, 102), body);
        }
    }

    #[test]
    fn incomplete_early_time_only_blocks_enabled_reminders() {
        unsafe {
            let init = INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_DATE_CLASSES,
            };
            assert_ne!(InitCommonControlsEx(&init), 0);
            let panel =
                create(null_mut(), Kind::Reminder, "test", [0, 0, 460, 375], false).unwrap();
            let hwnd = panel.0;
            let enabled = control(hwnd, "BUTTON", "", 103, BS_AUTOCHECKBOX as u32).unwrap();
            control(hwnd, "EDIT", "", 104, 0).unwrap();
            let mut now = SYSTEMTIME::default();
            windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut now);
            picker(hwnd, 111, false, Some(now), false).unwrap();
            picker(hwnd, 112, true, Some(now), false).unwrap();
            picker(hwnd, 113, false, Some(now), true).unwrap();
            picker(hwnd, 114, true, None, true).unwrap();
            assert!(!reminder_values(hwnd).unwrap().0);
            SendMessageW(enabled, BM_SETCHECK, BST_CHECKED as usize, 0);
            assert!(reminder_values(hwnd).is_err());
        }
    }
}

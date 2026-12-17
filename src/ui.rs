//! Win32 callbacks enqueue owned events for dispatch outside the window procedure.
//! WM_ENDSESSION additionally tries a synchronous save before Windows terminates us.
#![allow(unsafe_op_in_unsafe_fn)]
use crate::{
    agent::{Access, Gateway, Guard, Permissions, action_label},
    model::Model,
    render::{self, Row, wide},
    storage,
    writer::Writer,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    mem::{size_of, zeroed},
    path::PathBuf,
    ptr::{null, null_mut},
};
use windows_sys::Win32::System::SystemServices::MK_LBUTTON;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{LibraryLoader::*, Registry::*, Threading::*},
    UI::{
        Controls::Dialogs::*, Controls::*, HiDpi::*, Input::KeyboardAndMouse::*, Shell::*,
        WindowsAndMessaging::*,
    },
};

const TRAY: u32 = WM_APP + 1;
const PRIORITIES: [(&str, &str); 3] = [
    ("high", "高优先级"),
    ("normal", "普通优先级"),
    ("low", "低优先级"),
];
const WAKE: u32 = WM_APP + 2;
const SUBMIT: u32 = WM_APP + 3;
const CANCEL: u32 = WM_APP + 4;
const DRAFT: u32 = WM_APP + 5;
const MENU: u32 = WM_APP + 6;
const SAVED: u32 = WM_APP + 7;
const AGENT: u32 = WM_APP + 8;
thread_local! {
    // End-session notifications can arrive inside GetMessageW, without a
    // subsequent dispatch. Never reborrow App during a nested window callback.
    static APP:RefCell<Option<App>>=const{RefCell::new(None)};
    static EVENTS:RefCell<VecDeque<(u32,usize,isize)>>=const{RefCell::new(VecDeque::new())};
    static EDIT_ORIGINAL:Cell<isize>=const{Cell::new(0)};
    static COMPOSING:Cell<bool>=const{Cell::new(false)};
    static EDIT_EPOCH:Cell<usize>=const{Cell::new(1)};
    static MAIN:Cell<HWND>=const{Cell::new(null_mut())};
}
fn queue(msg: u32, w: usize, l: isize) {
    EVENTS.with(|q| q.borrow_mut().push_back((msg, w, l)));
}
pub fn error_box(message: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(message).as_ptr(),
            wide("LiteList").as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_ENDSESSION if w != 0 => {
            APP.with(|slot| {
                if let Ok(mut slot) = slot.try_borrow_mut()
                    && let Some(app) = slot.as_mut()
                {
                    let _ = app.flush_controls();
                }
            });
            return 0;
        }
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut p = zeroed();
            BeginPaint(hwnd, &mut p);
            EndPaint(hwnd, &p);
            queue(msg, w, l);
            return 0;
        }
        WM_CLOSE => {
            queue(msg, w, l);
            return 0;
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return 0;
        }
        WM_DPICHANGED => {
            queue(msg, w, 0);
            return 0;
        }
        WM_LBUTTONDOWN
        | WM_LBUTTONUP
        | WM_MOUSEMOVE
        | WM_LBUTTONDBLCLK
        | WM_RBUTTONUP
        | WM_MOUSEWHEEL
        | WM_KEYDOWN
        | WM_HOTKEY
        | WM_TIMER
        | WM_DISPLAYCHANGE
        | WM_MOVE
        | WM_SIZE
        | WM_MOUSELEAVE
        | WM_CAPTURECHANGED
        | TRAY
        | WAKE
        | SUBMIT
        | CANCEL
        | DRAFT
        | MENU
        | SAVED
        | AGENT
        | crate::panels::PANEL_EVENT => {
            queue(msg, w, l);
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, w, l)
}
unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_IME_STARTCOMPOSITION {
        COMPOSING.with(|v| v.set(true));
    }
    if msg == WM_IME_ENDCOMPOSITION {
        COMPOSING.with(|v| v.set(false));
    }
    if msg == WM_KILLFOCUS {
        MAIN.with(|h| {
            PostMessageW(h.get(), CANCEL, EDIT_EPOCH.with(Cell::get), 1);
        });
    }
    if msg == WM_KEYDOWN && !COMPOSING.with(Cell::get) {
        if w == VK_RETURN as usize && GetKeyState(VK_SHIFT as i32) >= 0 {
            MAIN.with(|h| {
                PostMessageW(h.get(), SUBMIT, EDIT_EPOCH.with(Cell::get), 0);
            });
            return 0;
        }
        if w == VK_ESCAPE as usize {
            MAIN.with(|h| {
                PostMessageW(h.get(), CANCEL, EDIT_EPOCH.with(Cell::get), 0);
            });
            return 0;
        }
    }
    if msg == WM_CHAR && (w == 27 || (w == 13 && GetKeyState(VK_SHIFT as i32) >= 0)) {
        return 0;
    }
    if matches!(
        msg,
        WM_CHAR | WM_PASTE | WM_CUT | WM_CLEAR | WM_UNDO | WM_IME_ENDCOMPOSITION
    ) || (msg == WM_KEYDOWN && w == VK_DELETE as usize)
    {
        MAIN.with(|h| {
            PostMessageW(h.get(), DRAFT, 0, 0);
        });
    }
    let old = EDIT_ORIGINAL.with(Cell::get);
    CallWindowProcW(
        Some(std::mem::transmute::<
            isize,
            unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
        >(old)),
        hwnd,
        msg,
        w,
        l,
    )
}

#[derive(Clone, Copy)]
enum Drag {
    Move {
        screen: POINT,
        rect: RECT,
    },
    Resize {
        screen: POINT,
        width: i32,
        height: i32,
    },
    Task(u64),
}
struct App {
    hwnd: HWND,
    edit: HWND,
    font: HFONT,
    model: Model,
    dir: PathBuf,
    scale: f32,
    archive: bool,
    scroll: f32,
    max_scroll: f32,
    rows: Vec<Row>,
    hover: Option<u64>,
    selected: Option<u64>,
    drag: Option<Drag>,
    moved: bool,
    editing: bool,
    editing_id: Option<u64>,
    status: String,
    writer: Writer,
    gateway: Gateway,
    save_failed: bool,
    next_reminder: Option<u64>,
    next_expiry: Option<u64>,
    review_panel: Option<(u64, HWND)>,
    taskbar_msg: u32,
    notes: Vec<(u64, HWND)>,
    reminder_panel: Option<(u64, HWND)>,
    tags_panel: Option<(u64, HWND)>,
    tag_filter: Option<String>,
    priority_filter: Option<String>,
    alert: Option<HWND>,
    alert_count: usize,
}
impl App {
    unsafe fn copy_task(&mut self) {
        use windows_sys::Win32::System::{DataExchange::*, Memory::*};
        let Some(t) = self
            .selected
            .and_then(|id| self.model.doc.tasks.iter().find(|t| t.id == id))
        else {
            return;
        };
        let value = wide(&t.text);
        let memory = GlobalAlloc(GMEM_MOVEABLE, value.len() * 2);
        if memory.is_null() {
            error_box("无法分配剪贴板内存");
            return;
        }
        let dest = GlobalLock(memory) as *mut u16;
        if dest.is_null() {
            GlobalFree(memory);
            return;
        }
        std::ptr::copy_nonoverlapping(value.as_ptr(), dest, value.len());
        GlobalUnlock(memory);
        if OpenClipboard(self.hwnd) == 0 {
            GlobalFree(memory);
            error_box("剪贴板暂时被占用，请重试");
            return;
        }
        if EmptyClipboard() == 0 || SetClipboardData(13, memory).is_null() {
            GlobalFree(memory);
            CloseClipboard();
            error_box("复制失败，请重试");
            return;
        }
        CloseClipboard();
        self.status = "已复制整条任务".into();
        self.render();
    }
    unsafe fn new_note(&mut self) {
        let id = match self.model.doc.allocate_note_id() {
            Ok(id) => id,
            Err(e) => {
                error_box(&e);
                return;
            }
        };
        let work = self.work_area();
        let note = crate::model::Note {
            id,
            x: work.left + 60 + (id % 6) as i32 * 24,
            y: work.top + 60 + (id % 6) as i32 * 24,
            ..Default::default()
        };
        match crate::panels::note(self.hwnd, &note) {
            Ok(h) => {
                self.notes.push((id, h));
                self.model.doc.notes.push(note);
                self.save();
                SetForegroundWindow(h);
                SetFocus(GetDlgItem(h, 102));
            }
            Err(e) => error_box(&e),
        }
    }
    unsafe fn show_notes(&mut self) {
        for n in &mut self.model.doc.notes {
            n.visible = true;
            if let Some((_, h)) = self.notes.iter().find(|(id, _)| *id == n.id) {
                ShowWindow(*h, SW_SHOWNORMAL);
            } else {
                match crate::panels::note(self.hwnd, n) {
                    Ok(h) => self.notes.push((n.id, h)),
                    Err(e) => error_box(&e),
                }
            }
        }
        self.save();
    }
    unsafe fn open_reminder(&mut self) {
        if let Some((_, h)) = self.reminder_panel {
            SetForegroundWindow(h);
            return;
        }
        if let Some(t) = self
            .selected
            .and_then(|id| self.model.doc.tasks.iter().find(|t| t.id == id))
        {
            match crate::panels::reminder(self.hwnd, t) {
                Ok(h) => self.reminder_panel = Some((t.id, h)),
                Err(e) => error_box(&e),
            }
        }
    }
    unsafe fn check_reminders(&mut self) {
        let now = crate::model::now();
        if self.next_reminder.is_some_and(|at| at <= now) {
            if self.model.collect_reminders(now) {
                self.save();
                self.render();
                self.show_alerts();
            } else {
                self.next_reminder = self.model.next_reminder();
            }
        }
    }
    unsafe fn show_alerts(&mut self) {
        // Bound the native EDIT layout cost after a large import or a long
        // absence. Dismiss acknowledges only this page, then opens the next.
        let pending: Vec<_> = self
            .model
            .doc
            .notifications
            .iter()
            .filter(|n| !n.acknowledged)
            .take(50)
            .collect();
        if pending.is_empty() {
            return;
        }
        if self.alert.is_some() && self.alert_count == pending.len() {
            return;
        }
        let count = pending.len();
        let body = pending
            .iter()
            .map(|n| format!("{}\r\n{}", n.title, n.text))
            .collect::<Vec<_>>()
            .join("\r\n\r\n────────────\r\n\r\n");
        if let Some(h) = self.alert {
            let edit = GetDlgItem(h, 102);
            let content = wide(&body);
            if SetWindowTextW(edit, content.as_ptr()) == 0
                || GetWindowTextLengthW(edit) as usize + 1 != content.len()
            {
                self.status = "提醒显示失败，请重试".into();
                self.render();
                return;
            }
        } else {
            match crate::panels::alert(self.hwnd, &body) {
                Ok(h) => self.alert = Some(h),
                Err(e) => {
                    self.status = e;
                    return;
                }
            }
        }
        self.alert_count = count;
    }
    unsafe fn panel_events(&mut self) {
        use crate::panels::Event;
        for event in crate::panels::drain() {
            match event {
                Event::Changed(h) => {
                    if self.notes.iter().any(|(_, w)| *w == h) {
                        self.save();
                    }
                }
                Event::Closed(h) => {
                    if let Some(index) = self.notes.iter().position(|(_, w)| *w == h) {
                        self.snapshot_notes();
                        let (id, _) = self.notes.remove(index);
                        if let Some(n) = self.model.doc.notes.iter_mut().find(|n| n.id == id) {
                            n.visible = false;
                        }
                        DestroyWindow(h);
                        self.save();
                    } else if self.review_panel.is_some_and(|(_, w)| w == h) {
                        self.review_panel = None;
                        DestroyWindow(h);
                    } else if self.tags_panel.is_some_and(|(_, w)| w == h) {
                        self.tags_panel = None;
                        DestroyWindow(h);
                    } else if self.reminder_panel.is_some_and(|(_, w)| w == h) {
                        self.reminder_panel = None;
                        DestroyWindow(h);
                    }
                }
                Event::DeleteNote(h) => {
                    if let Some(index) = self.notes.iter().position(|(_, w)| *w == h) {
                        let (id, _) = self.notes.remove(index);
                        self.model.doc.notes.retain(|n| n.id != id);
                        DestroyWindow(h);
                        self.save();
                    }
                }
                Event::Pin(h) => {
                    if let Some((id, _)) = self.notes.iter().find(|(_, w)| *w == h)
                        && let Some(n) = self.model.doc.notes.iter_mut().find(|n| n.id == *id)
                    {
                        n.topmost = !n.topmost;
                        SetWindowPos(
                            h,
                            if n.topmost {
                                HWND_TOPMOST
                            } else {
                                HWND_NOTOPMOST
                            },
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                        SetWindowTextW(
                            GetDlgItem(h, 204),
                            wide(if n.topmost { "已置顶" } else { "置顶" }).as_ptr(),
                        );
                    }
                    self.save();
                }
                Event::Dismiss(h) => {
                    if self.alert == Some(h) {
                        for n in self
                            .model
                            .doc
                            .notifications
                            .iter_mut()
                            .filter(|n| !n.acknowledged)
                            .take(self.alert_count)
                        {
                            n.acknowledged = true;
                        }
                        self.alert = None;
                        self.alert_count = 0;
                        DestroyWindow(h);
                        self.save();
                        self.show_alerts();
                    }
                }
                Event::Review(h, action) => self.decide_review(h, action),
                Event::SaveTags(h) => {
                    if let Some((id, w)) = self.tags_panel
                        && h == w
                    {
                        match crate::panels::tag_values(h)
                            .and_then(|tags| self.model.edit_meta(id, None, Some(&tags), None))
                        {
                            Ok(changed) => {
                                self.tags_panel = None;
                                DestroyWindow(h);
                                if changed {
                                    self.save();
                                    self.render();
                                }
                            }
                            Err(e) => error_box(&e),
                        }
                    }
                }
                Event::SaveReminder(h) => {
                    let Some((id, panel)) = self.reminder_panel else {
                        continue;
                    };
                    if panel != h {
                        continue;
                    }
                    let Some(t) = self
                        .model
                        .doc
                        .tasks
                        .iter_mut()
                        .find(|t| t.id == id && t.deleted_at.is_none())
                    else {
                        self.reminder_panel = None;
                        DestroyWindow(h);
                        continue;
                    };
                    match crate::panels::reminder_values(h).and_then(
                        |(enabled, due, early, note)| {
                            crate::reminders::configured_time(
                                enabled,
                                due,
                                early,
                                &note,
                                t.reminder.as_ref(),
                            )
                        },
                    ) {
                        Ok(r) => {
                            if let Err(e) = self.model.set_reminder(id, Some(r)) {
                                error_box(&e);
                                continue;
                            }
                            self.save();
                            self.reminder_panel = None;
                            DestroyWindow(h);
                            self.render();
                            self.check_reminders();
                        }
                        Err(e) => {
                            MessageBoxW(
                                h,
                                wide(&e).as_ptr(),
                                wide("请检查提醒时间").as_ptr(),
                                MB_OK | MB_ICONWARNING,
                            );
                        }
                    }
                }
            }
        }
    }
}
impl App {
    unsafe fn render(&mut self) {
        self.selected = self.selected.filter(|id| {
            self.model.doc.tasks.iter().any(|t| {
                t.id == *id
                    && t.deleted_at.is_none()
                    && t.completed_at.is_some() == self.archive
                    && render::matches_filters(
                        t,
                        self.tag_filter.as_deref(),
                        self.priority_filter.as_deref(),
                    )
            })
        });
        match render::draw(
            self.hwnd,
            render::View {
                model: &mut self.model,
                tag_filter: self.tag_filter.as_deref(),
                priority_filter: self.priority_filter.as_deref(),
                scale: self.scale,
                archive: self.archive,
                scroll: self.scroll,
                hover: self.hover,
                selected: self.selected,
                status: if self.save_failed {
                    "保存失败 · 右键重试"
                } else {
                    &self.status
                },
                editing: self.editing,
                dragging: match self.drag {
                    Some(Drag::Task(id)) => Some(id),
                    _ => None,
                },
            },
        ) {
            Ok(layout) => {
                self.rows = layout.rows;
                self.next_expiry = layout.next_expiry;
                self.max_scroll = layout.max_scroll;
                self.scroll = self.scroll.min(self.max_scroll);
            }
            Err(e) => {
                self.status = format!("绘制失败：{e}");
            }
        }
    }
    unsafe fn snapshot_notes(&mut self) {
        for (id, h) in &self.notes {
            if let Some(n) = self.model.doc.notes.iter_mut().find(|n| n.id == *id) {
                crate::panels::note_values(*h, n);
            }
        }
    }
    unsafe fn save(&mut self) {
        if let Some((id, h)) = self.review_panel
            && !self
                .model
                .doc
                .tasks
                .iter()
                .any(|t| t.id == id && t.deleted_at.is_none() && t.workflow.is_some())
        {
            self.review_panel = None;
            DestroyWindow(h);
        }
        self.next_reminder = self.model.next_reminder();
        if let Some((id, h)) = self.tags_panel
            && !self
                .model
                .doc
                .tasks
                .iter()
                .any(|t| t.id == id && t.deleted_at.is_none())
        {
            self.tags_panel = None;
            DestroyWindow(h);
        }
        if let Some((id, panel)) = self.reminder_panel
            && !self
                .model
                .doc
                .tasks
                .iter()
                .any(|t| t.id == id && t.deleted_at.is_none())
        {
            self.reminder_panel = None;
            DestroyWindow(panel);
        }
        self.snapshot_position();
        self.snapshot_notes();
        self.status = "正在保存…".into();
        if let Err(e) = self.writer.submit(&self.model.doc) {
            self.save_error(e);
        }
    }
    unsafe fn save_error(&mut self, reason: String) {
        self.gateway.saved(false);
        let notify = !self.save_failed;
        self.save_failed = true;
        self.render();
        if notify {
            error_box(&format!(
                "无法保存到 {}。更改仍在内存中。请右键重试保存，或选择“导出当前清单并退出…”。\n{reason}",
                self.dir.display()
            ));
        }
    }
    unsafe fn poll_save(&mut self) {
        match self.writer.poll(&self.model.doc) {
            Some(Ok(())) => {
                self.gateway.saved(true);
                let redraw = self.save_failed || self.status == "正在保存…";
                self.save_failed = false;
                if self.status == "正在保存…" {
                    self.status = "已保存到本机".into();
                }
                if redraw {
                    self.render();
                }
            }
            Some(Err(e)) => self.save_error(e),
            None => {}
        }
    }
    unsafe fn snapshot_controls(&mut self) {
        self.snapshot_position();
        self.snapshot_notes();
        if self.editing {
            let value = self.editor_text();
            if let Some(id) = self.editing_id {
                self.model.edit(id, &value);
            } else {
                self.model.doc.settings.draft = value;
            }
        }
    }
    unsafe fn flush_controls(&mut self) -> Result<(), String> {
        self.snapshot_controls();
        let result = self.writer.finish(&self.model.doc);
        self.gateway.saved(result.is_ok());
        result
    }
    unsafe fn snapshot_position(&mut self) {
        let mut r: RECT = zeroed();
        GetWindowRect(self.hwnd, &mut r);
        self.model.doc.settings.x = r.left;
        self.model.doc.settings.y = r.top;
    }
    unsafe fn work_area(&self) -> RECT {
        let s = &self.model.doc.settings;
        let monitor = if s.x == -32000 {
            MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromPoint(POINT { x: s.x, y: s.y }, MONITOR_DEFAULTTONEAREST)
        };
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) != 0 {
            info.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: GetSystemMetrics(SM_CXSCREEN),
                bottom: GetSystemMetrics(SM_CYSCREEN),
            }
        }
    }
    fn dimensions(&self) -> (i32, i32) {
        let s = &self.model.doc.settings;
        let (w, h) = if s.collapsed {
            (148, 42)
        } else {
            (s.width, s.height)
        };
        (
            (w as f32 * self.scale).round() as i32,
            (h as f32 * self.scale).round() as i32,
        )
    }
    unsafe fn place(&mut self) {
        let work = self.work_area();
        let s = &mut self.model.doc.settings;
        let fit = |pixels: i32| (pixels as f32 / self.scale).floor() as i32;
        s.width = s.width.min(fit(work.right - work.left).max(260));
        s.height = s.height.min(fit(work.bottom - work.top).max(240));
        let (w, h) = self.dimensions();
        let s = &mut self.model.doc.settings;
        if s.x == -32000 {
            s.x = work.right - w - 28;
            s.y = work.top + 80;
        }
        s.x = s.x.clamp(work.left, (work.right - w).max(work.left));
        s.y = s.y.clamp(work.top, (work.bottom - h).max(work.top));
        SetWindowPos(
            self.hwnd,
            if s.topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            },
            s.x,
            s.y,
            w,
            h,
            SWP_NOACTIVATE,
        );
        self.render();
        self.position_editor();
    }
    unsafe fn position_editor(&mut self) {
        if !self.editing {
            return;
        }
        let mut r: RECT = zeroed();
        GetWindowRect(self.hwnd, &mut r);
        let px = |v: f32| (v * self.scale).round() as i32;
        if let Some(id) = self.editing_id
            && let Some(row) = self.rows.iter().find(|row| row.id == id)
        {
            let height = (row.height - 12.)
                .max(32.)
                .min(self.model.doc.settings.height as f32 - 204.);
            let top =
                (row.y + 9.).clamp(96., self.model.doc.settings.height as f32 - 106. - height);
            SetWindowPos(
                self.edit,
                HWND_TOP,
                r.left + px(49.),
                r.top + px(top),
                r.right - r.left - px(99.),
                px(height),
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            return;
        }
        SetWindowPos(
            self.edit,
            HWND_TOP,
            r.left + px(23.),
            r.bottom - px(90.),
            r.right - r.left - px(46.),
            px(34.),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    unsafe fn editor_text(&self) -> String {
        let n = GetWindowTextLengthW(self.edit).clamp(0, 100_000) as usize;
        let mut s = vec![0u16; n + 1];
        let len = GetWindowTextW(self.edit, s.as_mut_ptr(), s.len() as i32);
        String::from_utf16_lossy(&s[..len.max(0) as usize])
    }
    unsafe fn begin_edit(&mut self, id: Option<u64>) {
        if let Some(id) = id
            && self.has_workflow(id)
        {
            self.open_review(id);
            return;
        }
        if self.model.doc.settings.collapsed {
            self.model.doc.settings.collapsed = false;
            self.place();
        }
        if self.editing {
            self.finish_edit();
        }
        if id.is_some_and(|id| !self.rows.iter().any(|r| r.id == id)) {
            return;
        }
        EDIT_EPOCH.with(|v| v.set(v.get().wrapping_add(1)));
        self.editing_id = id;
        self.editing = true;
        let content = id
            .and_then(|id| {
                self.model
                    .doc
                    .tasks
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| t.text.clone())
            })
            .unwrap_or_else(|| self.model.doc.settings.draft.clone());
        let initial = wide(&content);
        if SetWindowTextW(self.edit, initial.as_ptr()) == 0
            || GetWindowTextLengthW(self.edit) as usize + 1 != initial.len()
        {
            self.editing = false;
            self.editing_id = None;
            error_box("编辑器无法完整载入文字，保留原始内容。");
            return;
        }
        if IsWindowVisible(self.hwnd) != 0 {
            self.position_editor();
            ShowWindow(self.edit, SW_SHOW);
            SetForegroundWindow(self.edit);
            SetFocus(self.edit);
        }
        SendMessageW(
            self.edit,
            EM_SETSEL,
            if id.is_some() {
                0
            } else {
                content.encode_utf16().count()
            },
            -1,
        );
        self.status = if id.is_some() {
            "回车保存 · Esc 取消"
        } else {
            "回车添加 · 支持多行粘贴"
        }
        .into();
        self.render();
    }
    unsafe fn finish_edit(&mut self) {
        if self.editing
            && let Some(id) = self.editing_id
        {
            self.model.edit(id, &self.editor_text());
        }
        self.end_edit(false);
    }
    unsafe fn end_edit(&mut self, submit: bool) {
        if !self.editing {
            return;
        }
        let value = self.editor_text();
        if submit {
            if value.trim().is_empty() {
                return;
            }
            if let Some(id) = self.editing_id {
                self.model.edit(id, &value);
            } else {
                if self.model.add(&value) == 0 {
                    self.model.doc.settings.draft = value;
                    self.save();
                    error_box(
                        "无法添加任务，已保留草稿。请检查任务数量（上限 10 万条）和任务 ID。",
                    );
                    return;
                }
                self.tag_filter = None;
                self.priority_filter = None;
                self.model.doc.settings.draft.clear();
            }
        } else if self.editing_id.is_none() {
            self.model.doc.settings.draft = value;
        }
        let again = submit && self.editing_id.is_none();
        EDIT_EPOCH.with(|v| v.set(v.get().wrapping_add(1)));
        self.editing = false;
        self.editing_id = None;
        ShowWindow(self.edit, SW_HIDE);
        KillTimer(self.hwnd, 2);
        self.save();
        if again {
            self.archive = false;
            self.scroll = f32::MAX;
            self.begin_edit(None);
        } else {
            self.render();
        }
    }
    unsafe fn collapse(&mut self) {
        self.finish_edit();
        self.model.doc.settings.collapsed = !self.model.doc.settings.collapsed;
        self.save();
        self.place();
    }
    unsafe fn tray(&self, action: u32) {
        let mut n: NOTIFYICONDATAW = zeroed();
        n.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        n.hWnd = self.hwnd;
        n.uID = 1;
        n.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        n.uCallbackMessage = TRAY;
        n.hIcon = LoadIconW(GetModuleHandleW(null()), std::ptr::without_provenance(1));
        if n.hIcon.is_null() {
            n.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
        }
        let tip = wide(if custom_directory() {
            "轻单 LiteList · 独立数据目录"
        } else {
            "轻单 LiteList · Ctrl+Alt+Space 唤出"
        });
        n.szTip[..tip.len()].copy_from_slice(&tip);
        Shell_NotifyIconW(action, &n);
    }
    unsafe fn configure_agent(&mut self, levels: [Permissions; 2]) -> Result<(), String> {
        let target = self.hwnd as usize;
        self.gateway.configure(&self.dir, levels, move || {
            PostMessageW(target as HWND, AGENT, 0, 0);
        })
    }
    unsafe fn process_agent(&mut self) {
        if !self.gateway.enabled() {
            return;
        }
        let busy = self.editing_id.is_some()
            || self.save_failed
            || self.drag.is_some()
            || GetCapture() == self.hwnd
            || self.reminder_panel.is_some()
            || self.tags_panel.is_some();
        let editing_notes: Vec<_> = self
            .notes
            .iter()
            .filter(|(_, h)| crate::panels::note_editing(*h))
            .map(|(id, _)| *id)
            .collect();
        if !editing_notes.is_empty() {
            self.snapshot_notes();
        }
        let guard = Guard {
            reviewing: self.review_panel.map(|(id, _)| id),
            busy,
            editing_notes: &editing_notes,
            confirm: &|message| {
                MessageBoxW(
                    null_mut(),
                    wide(message).as_ptr(),
                    wide("确认 Agent 写入（请在 15 秒内操作）").as_ptr(),
                    MB_TASKMODAL | MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
                ) == IDYES
            },
        };
        if let Some(ids) = self.gateway.process(&mut self.model, guard) {
            for id in ids {
                let Some(note) = self
                    .model
                    .doc
                    .notes
                    .iter()
                    .find(|n| n.id == id && n.visible)
                else {
                    continue;
                };
                if let Some(i) = self.notes.iter().position(|(n, _)| *n == id) {
                    if let Err(e) = crate::panels::sync_note(self.notes[i].1, note) {
                        if !crate::panels::note_editing(self.notes[i].1) {
                            DestroyWindow(self.notes.remove(i).1);
                        }
                        error_box(&e);
                    }
                } else {
                    match crate::panels::note(self.hwnd, note) {
                        Ok(h) => self.notes.push((id, h)),
                        Err(e) => error_box(&e),
                    }
                }
            }
            self.hover = None;
            self.save();
            self.render();
            self.check_reminders();
        }
    }
    unsafe fn agent_menu(&self, parent: HMENU) {
        let menu = CreatePopupMenu();
        let levels = self.gateway.levels();
        for (index, name) in ["CLI", "MCP"].iter().enumerate() {
            let p = levels[index];
            let base = 100 + index * 20;
            let sub = CreatePopupMenu();
            for (offset, title, current) in [
                (0, "任务", p.tasks),
                (4, "便签", p.notes),
                (8, "提醒和今日汇总", p.reminders),
                (16, "协作进度与结果", p.workflow),
            ] {
                let items = CreatePopupMenu();
                for (n, level) in Access::LEVELS.iter().enumerate() {
                    if offset >= 8 && *level == Access::Create {
                        continue;
                    }
                    AppendMenuW(
                        items,
                        MF_STRING | if current == *level { MF_CHECKED } else { 0 },
                        base + offset + n,
                        wide(level.label()).as_ptr(),
                    );
                }
                AppendMenuW(
                    sub,
                    MF_POPUP,
                    items as usize,
                    wide(&format!("{title} · {}", current.label())).as_ptr(),
                );
            }
            for (offset, title, checked) in [
                (12, "允许查看回收站、删除和恢复", p.delete),
                (13, "修改已有内容时逐次确认", p.confirm),
                (14, "禁止修改任务文本、标签和优先级", p.no_edits),
                (15, "禁止完成和重新打开任务", p.no_status),
                (10, "关闭此入口", false),
            ] {
                AppendMenuW(
                    sub,
                    MF_STRING | if checked { MF_CHECKED } else { 0 },
                    base + offset,
                    wide(title).as_ptr(),
                );
            }
            AppendMenuW(
                menu,
                MF_POPUP | if p.enabled() { MF_CHECKED } else { 0 },
                sub as usize,
                wide(name).as_ptr(),
            );
        }
        if let Some(port) = self.gateway.http_port() {
            AppendMenuW(
                menu,
                MF_STRING | MF_CHECKED,
                149,
                wide(&format!("关闭本机 HTTP（127.0.0.1 {port}）")).as_ptr(),
            );
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, 148, wide("最近的接口写入…").as_ptr());
        AppendMenuW(
            parent,
            MF_POPUP
                | if self.gateway.enabled() {
                    MF_CHECKED
                } else {
                    0
                },
            menu as usize,
            wide("Agent 接口（本次运行）").as_ptr(),
        );
    }
    unsafe fn agent_command(&mut self, cmd: usize) {
        if cmd == 149 {
            self.gateway.disable_http();
            self.status = "本机 HTTP 已关闭".into();
            self.render();
            return;
        }
        if cmd == 148 {
            let mut lines = vec![];
            for r in self.model.doc.agent_receipts.iter().rev().take(10) {
                let action = action_label(&r.tool);
                let client = match r.client.as_str() {
                    "cli" => "CLI",
                    "http" => "HTTP",
                    _ => "MCP",
                };
                let ids = r
                    .ids
                    .iter()
                    .take(4)
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                let suffix = if r.ids.len() > 4 { "…" } else { "" };
                lines.push(format!(
                    "{client}  {action} {} 条  ID {ids}{suffix}",
                    r.ids.len()
                ));
            }
            if lines.is_empty() {
                lines.push("暂无接口写入".into());
            }
            MessageBoxW(
                self.hwnd,
                wide(&lines.join("\n")).as_ptr(),
                wide("最近的接口写入（最新在前，含已撤销操作）").as_ptr(),
                MB_OK,
            );
            return;
        }
        let mut levels = self.gateway.levels();
        let index = (cmd - 100) / 20;
        let option = (cmd - 100) % 20;
        let p = &mut levels[index];
        let old = *p;
        match option {
            0..=3 => {
                p.tasks = Access::LEVELS[option];
                if p.tasks < Access::Write {
                    p.delete = false;
                }
                if p.tasks == Access::Off {
                    p.reminders = Access::Off;
                    p.workflow = Access::Off;
                }
            }
            4..=7 => p.notes = Access::LEVELS[option - 4],
            8 | 9 | 11 => {
                p.reminders = Access::LEVELS[option - 8];
                if p.reminders != Access::Off && p.tasks == Access::Off {
                    error_box("请先开启任务读取权限");
                    return;
                }
            }
            12 => {
                if p.tasks < Access::Write {
                    error_box("请先开启任务修改权限");
                    return;
                }
                p.delete = !p.delete;
                if p.delete {
                    p.confirm = true;
                }
            }
            13 => p.confirm = !p.confirm,
            14 => p.no_edits = !p.no_edits,
            15 => p.no_status = !p.no_status,
            10 => *p = Permissions::default(),
            16 | 17 | 19 => {
                p.workflow = Access::LEVELS[option - 16];
                if p.workflow != Access::Off && p.tasks == Access::Off {
                    error_box("请先开启任务读取权限");
                    return;
                }
            }
            _ => return,
        }
        if p.enabled()
            && (p.tasks > old.tasks
                || p.notes > old.notes
                || p.reminders > old.reminders
                || p.workflow > old.workflow
                || p.delete && !old.delete
                || !p.confirm && old.confirm
                || !p.no_status && old.no_status
                || !p.no_edits && old.no_edits)
        {
            let name = ["CLI", "MCP"][index];
            let warning = format!(
                "允许 {name} 在本次运行中使用所选权限？\n任务 · {}　便签 · {}　提醒 · {}　协作 · {}\n\n此权限适用于能运行该工具的本机同账户程序。外部 Agent 可能把内容发送到其模型服务。请仅授权信任的工具。",
                p.tasks.label(),
                p.notes.label(),
                p.reminders.label(),
                p.workflow.label()
            );
            if MessageBoxW(
                self.hwnd,
                wide(&warning).as_ptr(),
                wide("更改 Agent 接口权限").as_ptr(),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            ) != IDYES
            {
                return;
            }
        }
        if let Err(e) = self.configure_agent(levels) {
            error_box(&e);
        }
    }
    unsafe fn change_filter(&mut self, cmd: usize, tag: Option<String>) {
        match cmd {
            54 => {
                self.priority_filter = None;
                self.tag_filter = None;
            }
            55..=57 => {
                let p = PRIORITIES[cmd - 55].0;
                self.priority_filter =
                    (self.priority_filter.as_deref() != Some(p)).then(|| p.to_owned());
            }
            _ => self.tag_filter = tag.filter(|t| Some(t) != self.tag_filter.as_ref()),
        }
        self.scroll = 0.;
        self.selected = None;
        self.hover = None;
        self.render();
    }
    unsafe fn menu(&mut self, task: Option<u64>) {
        let menu = CreatePopupMenu();
        let add = |id: usize, text: &str, checked: bool| {
            AppendMenuW(
                menu,
                MF_STRING | if checked { MF_CHECKED } else { 0 },
                id,
                wide(text).as_ptr(),
            );
        };
        if let Some(id) = task {
            self.selected = Some(id);
            add(23, "复制整条任务", false);
            if self.has_workflow(id) {
                add(25, "协作进度与审核…", false);
                if self.archive {
                    add(21, "重新打开任务（清除协作记录）", false);
                    add(22, "删除任务（可撤销）", false);
                }
            } else if let Some(t) = self.model.doc.tasks.iter().find(|t| t.id == id) {
                let sub = CreatePopupMenu();
                for (i, (value, label)) in PRIORITIES.iter().enumerate() {
                    AppendMenuW(
                        sub,
                        MF_STRING | if t.priority == *value { MF_CHECKED } else { 0 },
                        50 + i,
                        wide(label).as_ptr(),
                    );
                }
                AppendMenuW(menu, MF_POPUP, sub as usize, wide("设置优先级").as_ptr());
                add(53, "编辑标签…", false);
                add(20, "编辑 / 选中文字", false);
                add(21, "完成 / 恢复任务", false);
                add(22, "删除任务（可撤销）", false);
            }
            add(24, "提醒设置…", false);
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
        }
        let filter = CreatePopupMenu();
        AppendMenuW(filter, MF_STRING, 54, wide("清除全部筛选").as_ptr());
        for (i, (value, label)) in PRIORITIES.iter().enumerate() {
            AppendMenuW(
                filter,
                MF_STRING
                    | if self.priority_filter.as_deref() == Some(*value) {
                        MF_CHECKED
                    } else {
                        0
                    },
                55 + i,
                wide(label).as_ptr(),
            );
        }
        let mut names = std::collections::BTreeMap::new();
        for tag in self
            .model
            .doc
            .tasks
            .iter()
            .filter(|t| t.deleted_at.is_none())
            .flat_map(|t| &t.tags)
        {
            names
                .entry(tag.to_lowercase())
                .or_insert_with(|| tag.clone());
            if names.len() >= 1000 {
                break;
            }
        }
        let tags: Vec<_> = names.into_values().collect();
        if !tags.is_empty() {
            AppendMenuW(filter, MF_SEPARATOR, 0, null());
        }
        for (i, tag) in tags.iter().enumerate() {
            let checked = self
                .tag_filter
                .as_ref()
                .is_some_and(|s| s.to_lowercase() == tag.to_lowercase());
            AppendMenuW(
                filter,
                MF_STRING | if checked { MF_CHECKED } else { 0 },
                1000 + i,
                wide(&tag.replace('&', "&&")).as_ptr(),
            );
        }
        AppendMenuW(menu, MF_POPUP, filter as usize, wide("筛选任务").as_ptr());
        add(30, "新建桌面便签", false);
        add(31, "显示全部便签", false);
        add(32, "查看未读提醒", false);
        add(1, "展开 / 收起", false);
        add(2, "始终置顶", self.model.doc.settings.topmost);
        add(3, "浅色主题", self.model.doc.settings.light);
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        for (id, label, alpha) in [
            (4, "背景不透明度 40%", 102),
            (5, "背景不透明度 65%", 166),
            (6, "背景不透明度 85%", 220),
            (7, "背景不透明度 100%", 255),
        ] {
            add(id, label, self.model.doc.settings.opacity == alpha);
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        add(8, "撤销上一步任务操作", false);
        add(9, "恢复最近删除的任务", false);
        add(10, "打开数据文件夹", false);
        add(11, "导出备份到文件夹", false);
        add(12, "导入 JSON 备份…", false);
        self.agent_menu(menu);
        if self.save_failed {
            add(16, "重试保存", false);
            add(17, "导出当前清单并退出…", false);
        }
        if !custom_directory() {
            add(13, "开机启动", autostart_enabled());
        }
        add(14, "使用帮助", false);
        add(15, "退出 LiteList", false);
        let mut p: POINT = zeroed();
        GetCursorPos(&mut p);
        SetForegroundWindow(self.hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            p.x,
            p.y,
            0,
            self.hwnd,
            null(),
        );
        DestroyMenu(menu);
        PostMessageW(self.hwnd, WM_NULL, 0, 0);
        if (100..=139).contains(&cmd) || matches!(cmd, 148 | 149) {
            self.agent_command(cmd as usize);
        } else if (54..=57).contains(&cmd) || cmd >= 1000 {
            self.change_filter(
                cmd as usize,
                tags.get((cmd as usize).wrapping_sub(1000)).cloned(),
            );
        } else if cmd != 0 {
            self.command(cmd as u32);
        }
    }
    fn has_workflow(&self, id: u64) -> bool {
        self.model
            .doc
            .tasks
            .iter()
            .any(|t| t.id == id && t.workflow.is_some() && t.deleted_at.is_none())
    }
    unsafe fn open_review(&mut self, id: u64) {
        if let Some((_, h)) = self.review_panel {
            ShowWindow(h, SW_RESTORE);
            SetForegroundWindow(h);
            return;
        }
        if let Some(t) = self
            .model
            .doc
            .tasks
            .iter()
            .find(|t| t.id == id && t.workflow.is_some() && t.deleted_at.is_none())
        {
            match crate::panels::review(self.hwnd, t) {
                Ok(h) => self.review_panel = Some((id, h)),
                Err(e) => error_box(&e),
            }
        }
    }
    unsafe fn decide_review(&mut self, h: HWND, decision: crate::panels::ReviewAction) {
        use crate::{panels::ReviewAction, workflow::Action};
        let Some((id, w)) = self.review_panel else {
            return;
        };
        if h != w {
            return;
        }
        let comment = crate::panels::review_comment(h);
        let action = match decision {
            ReviewAction::Approve => Action::Approve,
            ReviewAction::Reject => Action::Reject { comment: &comment },
            ReviewAction::Release => {
                if MessageBoxW(
                    h,
                    wide("释放后将清除本次领取、进度及结果，其他 Agent 可以重新领取。继续吗？")
                        .as_ptr(),
                    wide("释放任务").as_ptr(),
                    MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
                ) != IDYES
                {
                    return;
                }
                Action::Revoke
            }
        };
        if let Err(e) = self.model.workflow_action(id, action, crate::model::now()) {
            MessageBoxW(
                h,
                wide(&e).as_ptr(),
                wide("无法更新协作任务").as_ptr(),
                MB_OK | MB_ICONWARNING,
            );
            return;
        }
        self.review_panel = None;
        DestroyWindow(h);
        self.selected = None;
        self.save();
        self.render();
    }
    unsafe fn command(&mut self, id: u32) {
        if matches!(id, 21 | 22 | 25)
            && let Some(task) = self.selected
            && self.has_workflow(task)
        {
            if !self.archive || id == 25 {
                self.open_review(task);
                return;
            }
            if id == 21
                && MessageBoxW(
                    self.hwnd,
                    wide("重新打开将清除本次协作记录和验收结果。继续吗？").as_ptr(),
                    wide("重新打开任务").as_ptr(),
                    MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
                ) != IDYES
            {
                return;
            }
        }
        match id {
            1 => {
                self.collapse();
                return;
            }
            2 => {
                self.model.doc.settings.topmost = !self.model.doc.settings.topmost;
                self.place();
            }
            3 => self.model.doc.settings.light = !self.model.doc.settings.light,
            4..=7 => self.model.doc.settings.opacity = [102, 166, 220, 255][(id - 4) as usize],
            8 => {
                self.model.undo();
            }
            9 => {
                self.model.restore_deleted();
            }
            10 => {
                let _ = std::fs::create_dir_all(&self.dir);
                open_path(&self.dir);
                return;
            }
            11 => {
                self.snapshot_controls();
                let p = self.dir.join("exports");
                let result = std::fs::create_dir_all(&p)
                    .map_err(|e| e.to_string())
                    .and_then(|_| {
                        storage::write_document(
                            &p.join(format!("LiteList-{}.json", crate::model::now())),
                            &self.model.doc,
                        )
                    });
                if let Err(e) = result {
                    error_box(&e);
                } else {
                    open_path(&p);
                }
                return;
            }
            12 => {
                self.import();
                return;
            }
            13 if !custom_directory() => {
                if let Err(e) = set_autostart(!autostart_enabled()) {
                    error_box(&e);
                }
                return;
            }
            14 => {
                MessageBoxW(self.hwnd,wide(concat!("轻单 LiteList ",env!("CARGO_PKG_VERSION"),"\n\n点击底部：添加任务；回车连续添加\n双击任务：编辑；复选框：完成 / 恢复\n拖动右侧手柄：排序；右键：更多操作\n拖动顶栏：移动；右下角：缩放\n右上角箭头：胶囊展开 / 收起\nCtrl+Z：撤销任务操作（输入框内为文本撤销）\nCtrl+Alt+Space：唤出\n\n完全本地运行，无需登录。\n退出请使用右键或托盘菜单。\n数据与备份可从右键菜单打开。")).as_ptr(),wide("关于轻单").as_ptr(),MB_OK);
                return;
            }
            15 => {
                self.exit();
                return;
            }
            16 => {
                self.save_failed = false;
            }
            17 if self.save_failed => {
                self.choose_recovery_file();
                return;
            }
            20 => {
                if let Some(id) = self.selected {
                    self.begin_edit(Some(id));
                }
                return;
            }
            21 => {
                if let Some(id) = self.selected.take() {
                    self.model.toggle(id);
                }
            }
            22 => {
                if let Some(id) = self.selected.take() {
                    self.model.delete(id);
                }
            }
            23 => {
                self.copy_task();
                return;
            }
            24 => {
                self.open_reminder();
                return;
            }
            50..=52 => {
                if let Some(task) = self.selected
                    && let Err(e) = self.model.edit_meta(
                        task,
                        None,
                        None,
                        Some(PRIORITIES[(id - 50) as usize].0),
                    )
                {
                    error_box(&e);
                    return;
                }
            }
            53 => {
                if let Some((_, h)) = self.tags_panel {
                    SetForegroundWindow(h);
                } else if let Some(id) = self.selected
                    && let Some(t) = self.model.doc.tasks.iter().find(|t| t.id == id)
                {
                    match crate::panels::tags(self.hwnd, t) {
                        Ok(h) => self.tags_panel = Some((id, h)),
                        Err(e) => error_box(&e),
                    }
                }
                return;
            }
            30 => {
                self.new_note();
                return;
            }
            31 => {
                self.show_notes();
                return;
            }
            32 => {
                self.show_alerts();
                if let Some(h) = self.alert {
                    ShowWindow(h, SW_RESTORE);
                    SetForegroundWindow(h);
                } else if !self.model.doc.notifications.iter().any(|n| !n.acknowledged) {
                    self.status = "没有未读提醒".into();
                    self.render();
                }
                return;
            }
            _ => return,
        }
        self.save();
        self.render();
    }
    unsafe fn choose_recovery_file(&mut self) {
        use std::os::windows::ffi::OsStringExt;
        let mut buffer = vec![0u16; 32768];
        let name = wide(&format!("LiteList-recovery-{}.json", crate::model::now()));
        buffer[..name.len()].copy_from_slice(&name);
        let filter = wide("JSON 备份\0*.json\0");
        let title = wide("将当前清单导出到新文件并退出 LiteList");
        let ext = wide("json");
        let mut ofn: OPENFILENAMEW = zeroed();
        ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = self.hwnd;
        ofn.lpstrFile = buffer.as_mut_ptr();
        ofn.nMaxFile = buffer.len() as u32;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrTitle = title.as_ptr();
        ofn.lpstrDefExt = ext.as_ptr();
        ofn.Flags = OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
        if GetSaveFileNameW(&mut ofn) == 0 {
            return;
        }
        let n = buffer.iter().position(|v| *v == 0).unwrap_or(0);
        let path = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..n]));
        if MessageBoxW(
            self.hwnd,
            wide(&format!("将当前清单另存到以下文件并退出？\n{}\n下次启动仍会读取原数据目录，请核对两份清单后再导入。", path.display())).as_ptr(),
            wide("导出当前清单并退出").as_ptr(),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING | MB_TASKMODAL,
        ) == IDYES && let Err(e) = self.export_and_exit(&path) {
            error_box(&format!("未能导出，程序仍在运行。请选择新的文件名和可写入的目录。\n{e}"));
        }
    }
    unsafe fn export_and_exit(&mut self, path: &std::path::Path) -> Result<(), String> {
        self.snapshot_controls();
        storage::write_document(path, &self.model.doc)?;
        self.close_windows();
        Ok(())
    }
    unsafe fn import(&mut self) {
        let mut buffer = vec![0u16; 32768];
        let mut ofn: OPENFILENAMEW = zeroed();
        let filter = wide("JSON 备份\0*.json\0所有文件\0*.*\0");
        ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = self.hwnd;
        ofn.lpstrFile = buffer.as_mut_ptr();
        ofn.nMaxFile = buffer.len() as u32;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.Flags = OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR;
        if GetOpenFileNameW(&mut ofn) == 0 {
            return;
        }
        use std::os::windows::ffi::OsStringExt;
        let n = buffer.iter().position(|v| *v == 0).unwrap_or(0);
        let path = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..n]));
        match storage::read_document(&path) {
            Ok(doc) => {
                if MessageBoxW(
                    self.hwnd,
                    wide("用此备份替换当前清单？\n当前清单会另存为导入前备份。").as_ptr(),
                    wide("导入备份").as_ptr(),
                    MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                ) != IDYES
                {
                    return;
                }
                if let Err(e) = self.replace_document(doc) {
                    error_box(&format!("导入未完成，保留当前清单。\n{e}"));
                }
            }
            Err(e) => error_box(&format!("无法导入：{e}")),
        }
    }
    unsafe fn replace_document(&mut self, mut doc: crate::model::Document) -> Result<(), String> {
        self.finish_edit();
        if let Err(e) = self.flush_controls() {
            self.save_failed = true;
            self.render();
            return Err(e);
        }
        self.save_failed = false;
        self.status = "已保存到本机".into();
        let before = self
            .dir
            .join(format!("before-import-{}.json", crate::model::now()));
        storage::write_document(&before, &self.model.doc)?;
        let draft = std::mem::take(&mut doc.settings.draft);
        doc.settings = self.model.doc.settings.clone();
        doc.settings.draft = draft;
        doc.agent_receipts.clear();
        doc.events = Default::default();
        doc.next_note_id = doc.next_note_id.max(self.model.doc.next_note_id);
        let imported = Model::new(doc);
        // Commit first. Neither the live model nor its open note HWNDs
        // may be replaced if the disk runs out of space mid-import.
        self.writer.finish(&imported.doc)?;
        // Do not grant pre-import clients access to the replacement document.
        self.gateway.disable_http();
        self.configure_agent(Default::default())?;
        self.tag_filter = None;
        self.priority_filter = None;
        self.close_panels();
        self.model = imported;
        self.scroll = 0.;
        self.archive = false;
        self.hover = None;
        self.selected = None;
        self.status = "已导入备份".into();
        self.restore_notes();
        self.next_reminder = self.model.next_reminder();
        self.check_reminders();
        self.show_alerts();
        self.render();
        Ok(())
    }
    unsafe fn restore_notes(&mut self) {
        for n in self.model.doc.notes.iter().filter(|n| n.visible) {
            match crate::panels::note(self.hwnd, n) {
                Ok(h) => self.notes.push((n.id, h)),
                Err(e) => error_box(&e),
            }
        }
    }
    unsafe fn close_panels(&mut self) {
        for (_, h) in self.notes.drain(..) {
            DestroyWindow(h);
        }
        if let Some((_, h)) = self.reminder_panel.take() {
            DestroyWindow(h);
        }
        if let Some((_, h)) = self.tags_panel.take() {
            DestroyWindow(h);
        }
        if let Some((_, h)) = self.review_panel.take() {
            DestroyWindow(h);
        }
        if let Some(h) = self.alert.take() {
            DestroyWindow(h);
        }
        self.alert_count = 0;
        crate::panels::drain();
    }
    unsafe fn exit(&mut self) {
        if let Err(e) = self.flush_controls() {
            self.save_failed = false;
            self.save_error(e);
            return;
        }
        self.close_windows();
    }
    unsafe fn close_windows(&mut self) {
        // Retire both transports before destroying the target of their wakes.
        self.gateway = Gateway::default();
        self.close_panels();
        self.tray(NIM_DELETE);
        UnregisterHotKey(self.hwnd, 1);
        DestroyWindow(self.edit);
        DestroyWindow(self.hwnd);
    }
    fn row_at(&self, x: f32, y: f32) -> Option<u64> {
        if self.model.doc.settings.collapsed
            || x < 15.
            || y < 96.
            || y > self.model.doc.settings.height as f32 - 106.
        {
            return None;
        }
        self.rows
            .iter()
            .find(|r| y >= r.y && y < r.y + r.height)
            .map(|r| r.id)
    }
    unsafe fn event(&mut self, msg: u32, w: usize, l: isize) {
        let x = (l as u16 as i16) as f32 / self.scale;
        let y = ((l as u32 >> 16) as u16 as i16) as f32 / self.scale;
        if self.taskbar_msg != 0 && msg == self.taskbar_msg {
            self.tray(NIM_ADD);
            return;
        }
        match msg {
            WM_PAINT => self.render(),
            WAKE | WM_HOTKEY => {
                ShowWindow(self.hwnd, SW_SHOWNORMAL);
                self.model.doc.settings.collapsed = false;
                self.place();
                self.begin_edit(None);
            }
            WM_CLOSE => {
                if !self.model.doc.settings.collapsed {
                    self.collapse();
                }
            }
            SUBMIT if w == EDIT_EPOCH.with(Cell::get) => self.end_edit(true),
            CANCEL => {
                if w == EDIT_EPOCH.with(Cell::get) && self.editing {
                    if l == 1
                        && let Some(id) = self.editing_id
                    {
                        self.model.edit(id, &self.editor_text());
                    }
                    self.end_edit(false);
                }
            }
            crate::panels::PANEL_EVENT => self.panel_events(),
            SAVED => self.poll_save(),
            AGENT => self.process_agent(),
            WM_TIMER if w == 10 => {
                self.poll_save();
                self.check_reminders();
                self.process_agent();
                if self
                    .next_expiry
                    .is_some_and(|when| when <= crate::model::now())
                {
                    self.render();
                }
            }
            MENU if w == 15 => self.command(15),
            DRAFT => {
                if self.editing && self.editing_id.is_none() {
                    self.model.doc.settings.draft = self.editor_text();
                    SetTimer(self.hwnd, 2, 700, None);
                }
            }
            WM_TIMER if w == 2 => {
                KillTimer(self.hwnd, 2);
                if self.editing && self.editing_id.is_none() {
                    self.save();
                    self.render();
                }
            }
            WM_TIMER if w == 3 => {
                KillTimer(self.hwnd, 3);
                self.snapshot_position();
                self.save();
            }
            WM_DPICHANGED => {
                self.scale = GetDpiForWindow(self.hwnd) as f32 / 96.;
                self.refresh_font();
                self.place();
            }
            WM_DISPLAYCHANGE => {
                self.snapshot_position();
                self.place();
                self.save();
            }
            WM_MOVE => {
                self.position_editor();
            }
            WM_SIZE => self.render(),
            TRAY => {
                if l as u32 == WM_LBUTTONUP {
                    self.collapse();
                    ShowWindow(self.hwnd, SW_SHOW);
                } else if l as u32 == WM_RBUTTONUP {
                    self.menu(None);
                }
            }
            WM_RBUTTONUP => {
                self.finish_edit();
                self.menu(self.row_at(x, y));
            }
            WM_LBUTTONDBLCLK => {
                if let Some(id) = self.row_at(x, y)
                    && x > 45.
                    && x < (self.model.doc.settings.width - 48) as f32
                {
                    self.begin_edit(Some(id));
                }
            }
            WM_LBUTTONDOWN => {
                SetCapture(self.hwnd);
                self.moved = false;
                let mut screen: POINT = zeroed();
                GetCursorPos(&mut screen);
                let mut rect: RECT = zeroed();
                GetWindowRect(self.hwnd, &mut rect);
                let s = &self.model.doc.settings;
                if s.collapsed || (y < 85. && !(y < 40. && x > s.width as f32 - 113.)) {
                    self.drag = Some(Drag::Move { screen, rect });
                } else if x > s.width as f32 - 25. && y > s.height as f32 - 25. {
                    self.drag = Some(Drag::Resize {
                        screen,
                        width: s.width,
                        height: s.height,
                    });
                } else if x > s.width as f32 - 48.
                    && let Some(id) = self.row_at(x, y)
                {
                    self.drag = Some(Drag::Task(id));
                }
                if let Some(id) = self.row_at(x, y) {
                    self.selected = Some(id);
                    if x > 46. && x < (self.model.doc.settings.width - 48) as f32 {
                        ReleaseCapture();
                        self.drag = None;
                        self.begin_edit(Some(id));
                        if !self.editing {
                            return;
                        }
                        let mut p: POINT = zeroed();
                        GetCursorPos(&mut p);
                        ScreenToClient(self.edit, &mut p);
                        SendMessageW(
                            self.edit,
                            WM_LBUTTONDOWN,
                            MK_LBUTTON as usize,
                            ((p.y as u32) << 16 | (p.x as u32 & 0xffff)) as isize,
                        );
                    }
                }
            }
            WM_MOUSEMOVE => {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: self.hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut track);
                if let Some(drag) = self.drag {
                    let mut p: POINT = zeroed();
                    GetCursorPos(&mut p);
                    match drag {
                        Drag::Move { screen, rect } => {
                            let dx = p.x - screen.x;
                            let dy = p.y - screen.y;
                            if dx.abs() + dy.abs() > 4 {
                                self.moved = true;
                            }
                            if self.moved {
                                SetWindowPos(
                                    self.hwnd,
                                    null_mut(),
                                    rect.left + dx,
                                    rect.top + dy,
                                    0,
                                    0,
                                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                                );
                                self.position_editor();
                            }
                        }
                        Drag::Resize {
                            screen,
                            width,
                            height,
                        } => {
                            self.moved = true;
                            self.model.doc.settings.width = (width
                                + ((p.x - screen.x) as f32 / self.scale) as i32)
                                .clamp(260, 1000);
                            self.model.doc.settings.height = (height
                                + ((p.y - screen.y) as f32 / self.scale) as i32)
                                .clamp(280, 1200);
                            self.snapshot_position();
                            self.place();
                        }
                        Drag::Task(_) => {
                            self.moved = true;
                            let hover = self.row_at(x, y);
                            if self.hover != hover {
                                self.hover = hover;
                                self.render();
                            }
                        }
                    }
                } else {
                    let hover = self.row_at(x, y);
                    if self.hover != hover {
                        self.hover = hover;
                        self.render();
                    }
                }
            }
            WM_MOUSELEAVE => {
                if self.drag.is_none() {
                    self.hover = None;
                    self.render();
                }
            }
            WM_LBUTTONUP => {
                let drag = self.drag.take();
                ReleaseCapture();
                if self.moved {
                    if let Some(Drag::Task(from)) = drag
                        && let Some(to) = self.row_at(x, y)
                    {
                        self.model.reorder(from, to);
                    }
                    self.snapshot_position();
                    self.place();
                    self.save();
                    return;
                }
                if self.model.doc.settings.collapsed {
                    self.collapse();
                    return;
                }
                let width = self.model.doc.settings.width as f32;
                let height = self.model.doc.settings.height as f32;
                if y < 40. && x > width - 49. {
                    self.collapse();
                } else if y < 40. && x > width - 82. {
                    self.menu(None);
                } else if y < 40. && x > width - 113. {
                    self.command(2);
                } else if let Some(id) = self.row_at(x, y) {
                    self.selected = Some(id);
                    if x < 46. {
                        self.finish_edit();
                        self.selected = Some(id);
                        self.command(21);
                        return;
                    }
                    self.render();
                } else if y > height - 97. && y < height - 49. {
                    self.begin_edit(None);
                } else if y > height - 45. && x < 130. {
                    self.finish_edit();
                    self.archive = !self.archive;
                    self.scroll = 0.;
                    self.selected = None;
                    self.render();
                }
            }
            WM_CAPTURECHANGED => {
                self.drag = None;
            }
            WM_MOUSEWHEEL => {
                if !self.model.doc.settings.collapsed {
                    if self.editing_id.is_some() {
                        self.finish_edit();
                    }
                    let delta = ((w >> 16) as u16 as i16) as f32;
                    let step = render::ROW_STEP
                        * ((self.model.doc.settings.height as f32 - 204.) / 133.).clamp(0.2, 1.);
                    self.scroll = (self.scroll - delta / 120. * step).clamp(0., self.max_scroll);
                    self.render();
                }
            }
            WM_KEYDOWN => {
                if w == VK_ESCAPE as usize {
                    if !self.model.doc.settings.collapsed {
                        self.collapse();
                    }
                } else if w == b'C' as usize && GetKeyState(VK_CONTROL as i32) < 0 {
                    self.copy_task();
                } else if w == b'Z' as usize && GetKeyState(VK_CONTROL as i32) < 0 {
                    self.command(8);
                } else if w == VK_DELETE as usize {
                    self.command(22);
                } else if w == VK_F2 as usize {
                    self.command(20);
                } else if w == VK_RETURN as usize {
                    self.begin_edit(None);
                }
            }
            _ => {}
        }
    }
    unsafe fn refresh_font(&mut self) {
        let old = self.font;
        self.font = CreateFontW(
            -(15. * self.scale) as i32,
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
        );
        SendMessageW(self.edit, WM_SETFONT, self.font as usize, 1);
        if !old.is_null() {
            DeleteObject(old);
        }
    }
}

unsafe fn open_path(path: &std::path::Path) {
    ShellExecuteW(
        null_mut(),
        wide("open").as_ptr(),
        wide(&path.to_string_lossy()).as_ptr(),
        null(),
        null(),
        SW_SHOWNORMAL,
    );
}
fn custom_directory() -> bool {
    std::env::args_os().any(|arg| arg == "--data-dir")
}
fn autostart_command() -> Result<Vec<u16>, String> {
    use std::os::windows::ffi::OsStrExt;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok(std::iter::once(34)
        .chain(exe.as_os_str().encode_wide())
        .chain([34, 0])
        .collect())
}
unsafe fn autostart_enabled() -> bool {
    let Ok(command) = autostart_command() else {
        return false;
    };
    let mut key = null_mut();
    if RegOpenKeyExW(
        HKEY_CURRENT_USER,
        wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run").as_ptr(),
        0,
        KEY_QUERY_VALUE,
        &mut key,
    ) != 0
    {
        return false;
    }
    let mut value = vec![0u16; command.len()];
    let mut bytes = (value.len() * 2) as u32;
    let mut kind = 0;
    let status = RegQueryValueExW(
        key,
        wide("LiteList").as_ptr(),
        null(),
        &mut kind,
        value.as_mut_ptr().cast(),
        &mut bytes,
    );
    RegCloseKey(key);
    status == 0 && kind == REG_SZ && value == command
}
unsafe fn set_autostart(enable: bool) -> Result<(), String> {
    let value = autostart_command()?;
    let mut key = null_mut();
    let result = RegCreateKeyExW(
        HKEY_CURRENT_USER,
        wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run").as_ptr(),
        0,
        null(),
        0,
        KEY_SET_VALUE,
        null(),
        &mut key,
        null_mut(),
    );
    if result != 0 {
        return Err(format!("无法设置开机启动：{result}"));
    }
    let result = if enable {
        RegSetValueExW(
            key,
            wide("LiteList").as_ptr(),
            0,
            REG_SZ,
            value.as_ptr().cast(),
            (value.len() * 2) as u32,
        )
    } else {
        RegDeleteValueW(key, wide("LiteList").as_ptr())
    };
    RegCloseKey(key);
    if result != 0 {
        return Err(format!("无法更新开机启动：{result}"));
    }
    Ok(())
}

pub fn run() -> Result<(), String> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let controls = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_DATE_CLASSES | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&controls);
        let dir = storage::data_dir()?;
        // Isolate developer/test instances by data directory, not by executable name.
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        dir.to_string_lossy().to_lowercase().hash(&mut hash);
        let class = wide(&format!("LiteListWindow-{:x}", hash.finish()));
        let quit = std::env::args_os().any(|a| a == "--quit");
        let mutex = CreateMutexW(
            null(),
            0,
            wide(&format!("Local\\LiteList-{:x}", hash.finish())).as_ptr(),
        );
        if mutex.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let existing = FindWindowW(class.as_ptr(), null());
            if !existing.is_null() {
                if quit {
                    PostMessageW(existing, MENU, 15, 0);
                } else {
                    PostMessageW(existing, WAKE, 0, 0);
                }
            }
            CloseHandle(mutex);
            return Ok(());
        }
        if quit {
            CloseHandle(mutex);
            return Ok(());
        }
        let _lock = storage::lock_directory(&dir)?;
        let _gdi = render::GdiSession::new()?;
        let (mut doc, notice, baseline) = storage::open_profile(&dir)?;
        // Recovery rolls history back. Never reuse a previously delivered cursor.
        if notice.is_some() && !doc.events.disabled() {
            doc.events = crate::events::Journal::fresh();
        }
        let instance = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hIcon: LoadIconW(instance, std::ptr::without_provenance(1)),
            lpszClassName: class.as_ptr(),
            ..zeroed()
        };
        if RegisterClassW(&wc) == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let visible_test = custom_directory() && std::env::args_os().any(|a| a == "--test-window");
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED
                | if visible_test {
                    WS_EX_APPWINDOW
                } else {
                    WS_EX_TOOLWINDOW
                },
            class.as_ptr(),
            wide("轻单 LiteList").as_ptr(),
            WS_POPUP,
            100,
            100,
            340,
            440,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let app = App::attach(hwnd, dir, doc, baseline)?;
        let result = App::run_loop(app, visible_test, notice);
        drop(_lock);
        CloseHandle(mutex);
        result
    }
}

impl App {
    unsafe fn attach(
        hwnd: HWND,
        dir: PathBuf,
        doc: crate::model::Document,
        baseline: storage::Baseline,
    ) -> Result<Self, String> {
        let instance = GetModuleHandleW(null());
        MAIN.with(|v| v.set(hwnd));
        // A small owned native EDIT popup renders correctly alongside per-pixel alpha.
        let edit = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            wide("EDIT").as_ptr(),
            wide("添加待办").as_ptr(),
            WS_POPUP | WS_BORDER | ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32,
            0,
            0,
            280,
            34,
            hwnd,
            null_mut(),
            instance,
            null(),
        );
        if edit.is_null() {
            return Err("无法创建中文输入控件".into());
        }
        let previous = SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_proc as *const () as isize);
        if previous == 0 {
            return Err("无法初始化输入控件".into());
        }
        EDIT_ORIGINAL.with(|p| p.set(previous));
        SendMessageW(edit, EM_SETLIMITTEXT, 10000, 0);
        let scale = GetDpiForWindow(hwnd) as f32 / 96.;
        let target = hwnd as usize;
        let gateway = Gateway::default();
        let writer = Writer::new(dir.clone(), baseline, gateway.events.clone(), move || {
            PostMessageW(target as HWND, SAVED, 0, 0);
        })?;
        let mut app = App {
            hwnd,
            edit,
            font: null_mut(),
            model: Model::new(doc),
            dir,
            scale,
            archive: false,
            scroll: 0.,
            max_scroll: 0.,
            rows: vec![],
            hover: None,
            selected: None,
            drag: None,
            moved: false,
            editing: false,
            editing_id: None,
            status: "本地保存 · 随手记下".into(),
            writer,
            gateway,
            save_failed: false,
            next_reminder: None,
            next_expiry: None,
            review_panel: None,
            taskbar_msg: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            notes: vec![],
            reminder_panel: None,
            tags_panel: None,
            tag_filter: None,
            priority_filter: None,
            alert: None,
            alert_count: 0,
        };
        app.refresh_font();
        app.place();
        Ok(app)
    }
    unsafe fn run_loop(
        mut app: Self,
        visible_test: bool,
        notice: Option<String>,
    ) -> Result<(), String> {
        let hwnd = app.hwnd;
        let [cli, mcp, http] = Permissions::startup()?;
        app.configure_agent([cli, mcp])?;
        if let Some(endpoint) = crate::http::Endpoint::startup(http)? {
            if endpoint.events() {
                if app.model.doc.events.disabled() {
                    app.model.doc.events = crate::events::Journal::fresh();
                    app.writer.finish(&app.model.doc)?;
                }
                app.gateway.events.publish(&app.model.doc.events);
            }
            let target = hwnd as usize;
            app.gateway.start_http(endpoint, move || {
                PostMessageW(target as HWND, AGENT, 0, 0);
            })?;
        }
        app.tray(NIM_ADD);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        app.render();
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        if visible_test {
            let _ = std::fs::create_dir_all(&app.dir);
            let mut r: RECT = zeroed();
            GetWindowRect(hwnd, &mut r);
            let _ = std::fs::write(
                app.dir.join("startup-diagnostics.txt"),
                format!(
                    "visible={} rect={},{},{},{} status={} hwnd={:?} http_port={}",
                    IsWindowVisible(hwnd),
                    r.left,
                    r.top,
                    r.right,
                    r.bottom,
                    app.status,
                    hwnd,
                    app.gateway.http_port().unwrap_or_default()
                ),
            );
        }
        if !custom_directory()
            && RegisterHotKey(
                hwnd,
                1,
                MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                VK_SPACE as u32,
            ) == 0
        {
            app.status = "快捷键被占用，可从托盘唤出".into();
            app.render();
        }
        if let Some(notice) = notice {
            MessageBoxW(
                hwnd,
                wide(&notice).as_ptr(),
                wide("数据恢复").as_ptr(),
                MB_OK | MB_ICONINFORMATION,
            );
        }
        app.restore_notes();
        app.next_reminder = app.model.next_reminder();
        if !app
            .dir
            .join("state.json")
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            app.save();
        }
        app.check_reminders();
        app.show_alerts();
        if SetTimer(hwnd, 10, 1000, None) == 0 {
            return Err("无法启动提醒定时器".into());
        }
        let taskbar_msg = app.taskbar_msg;
        APP.with(|slot| slot.replace(Some(app)));
        let mut msg: MSG = zeroed();
        loop {
            let result = GetMessageW(&mut msg, null_mut(), 0, 0);
            if result <= 0 {
                break;
            }
            if taskbar_msg != 0 && msg.message == taskbar_msg {
                queue(taskbar_msg, 0, 0);
            }
            if !crate::panels::is_dialog_message(&msg) {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            APP.with(|slot| {
                let mut guard = slot.borrow_mut();
                let app = guard.as_mut().unwrap();
                while let Some((m, w, l)) = EVENTS.with(|q| q.borrow_mut().pop_front()) {
                    app.event(m, w, l);
                    if IsWindow(hwnd) == 0 {
                        break;
                    }
                }
            });
        }
        let mut app = APP.with(|slot| slot.take().unwrap());
        let result = if IsWindow(hwnd) != 0 {
            app.flush_controls()
        } else {
            Ok(())
        };
        if !app.font.is_null() {
            DeleteObject(app.font);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Document, Note};

    #[test]
    fn hidden_ui_remains_editable_during_a_blocked_save() {
        use std::{
            sync::mpsc,
            time::{Duration, Instant},
        };
        let _gdi = render::GdiSession::new().unwrap();
        let (recorded, seen) = mpsc::channel();
        let (unblock, blocked) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW,
                wide("STATIC").as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                340,
                440,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!hwnd.is_null());
            let mut app = App::attach(
                hwnd,
                std::env::temp_dir(),
                Document::default(),
                Default::default(),
            )
            .unwrap();
            app.writer = Writer::start(
                move |doc| {
                    recorded.send(doc.tasks.len()).unwrap();
                    if doc.tasks.len() == 1 {
                        blocked.recv_timeout(timeout).unwrap();
                    }
                    Ok(())
                },
                || {},
            )
            .unwrap();
            app.begin_edit(None);
            SetWindowTextW(app.edit, wide("正在保存的任务").as_ptr());
            app.event(SUBMIT, EDIT_EPOCH.with(Cell::get), 0);
            assert_eq!(seen.recv_timeout(timeout).unwrap(), 1);
            let start = Instant::now();
            for i in 0..10 {
                SetWindowTextW(app.edit, wide(&format!("第 {i} 条新增任务")).as_ptr());
                app.event(SUBMIT, EDIT_EPOCH.with(Cell::get), 0);
            }
            let elapsed = start.elapsed();
            assert_eq!(app.model.doc.pending(), 11);
            assert_eq!(app.rows.last().unwrap().id, 11);
            assert!(seen.try_recv().is_err());
            unblock.send(()).unwrap();
            app.flush_controls().unwrap();
            assert_eq!(seen.recv_timeout(timeout).unwrap(), 11);
            eprintln!("10 submissions and redraws while writer was blocked: {elapsed:?}");
            DestroyWindow(hwnd);
            DeleteObject(app.font);
        }
    }

    #[test]
    fn desktop_review_returns_work_then_accepts_only_the_resubmission() {
        use crate::workflow::Action::*;
        let dir = std::env::temp_dir().join(format!(
            "LiteList-review-{}",
            litelist::client::request_id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let _gdi = render::GdiSession::new().unwrap();
        let token = &litelist::client::request_id();
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW,
                wide("STATIC").as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                340,
                440,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!hwnd.is_null());
            let mut app =
                App::attach(hwnd, dir.clone(), Document::default(), Default::default()).unwrap();
            app.model.add("验收发布包");
            let at = crate::model::now();
            app.model
                .workflow_action(
                    1,
                    Claim {
                        assignee: "打包",
                        token,
                        lease_seconds: 60,
                    },
                    at,
                )
                .unwrap();
            for (result, button) in [("首次提交", 207), ("重测通过", 206)] {
                app.model
                    .workflow_action(1, Submit { token, result }, at)
                    .unwrap();
                app.model
                    .workflow_action(1, RequestReview { token }, at)
                    .unwrap();
                let panel = crate::panels::hidden_review(hwnd, &app.model.doc.tasks[0]);
                app.review_panel = Some((1, panel));
                SetWindowTextW(GetDlgItem(panel, 114), wide("请补充测试记录").as_ptr());
                SendMessageW(panel, WM_COMMAND, button, 0);
                app.panel_events();
                assert!(app.review_panel.is_none());
                app.flush_controls().unwrap();
                let saved = storage::load(&dir).unwrap().0;
                let task = &saved.tasks[0];
                let work = task.workflow.as_ref().unwrap();
                assert_eq!(work.result, result);
                assert_eq!(task.completed_at.is_some(), button == 206);
                if button == 207 {
                    assert_eq!(work.status, "changes_requested");
                    assert_eq!(work.message, "请补充测试记录");
                } else {
                    assert_eq!(work.status, "approved");
                }
            }
            app.exit();
            DeleteObject(app.font);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recovery_export_keeps_the_window_open_until_a_new_file_is_written() {
        let dir = std::env::temp_dir().join(format!(
            "litelist-ui-recovery-{}-{}",
            std::process::id(),
            crate::model::now()
        ));
        std::fs::create_dir(&dir).unwrap();
        let _gdi = render::GdiSession::new().unwrap();
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED,
                wide("STATIC").as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                340,
                440,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!hwnd.is_null());
            let mut app =
                App::attach(hwnd, dir.clone(), Document::default(), Default::default()).unwrap();
            app.model.add("仅在内存中");
            app.begin_edit(None);
            SetWindowTextW(app.edit, wide("未提交的草稿").as_ptr());
            let main = dir.join("state.json");
            storage::write_document(&main, &Document::default()).unwrap();
            assert!(app.flush_controls().is_err());
            app.save_failed = true;
            assert!(app.export_and_exit(&main).is_err());
            assert_ne!(IsWindow(hwnd), 0);
            let recovery = dir.join("我的备份.json");
            app.export_and_exit(&recovery).unwrap();
            assert_eq!(IsWindow(hwnd), 0);
            DeleteObject(app.font);
            drop(app);
            let exported = storage::read_document(&recovery).unwrap();
            assert_eq!(exported.tasks[0].text, "仅在内存中");
            assert_eq!(exported.settings.draft, "未提交的草稿");
            assert_eq!(storage::read_document(&main).unwrap(), Document::default());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hidden_editor_save_import_and_restart() {
        let dir = std::env::temp_dir().join(format!(
            "litelist-ui-{}-{}",
            std::process::id(),
            crate::model::now()
        ));
        std::fs::create_dir(&dir).unwrap();
        let _gdi = render::GdiSession::new().unwrap();
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED,
                wide("STATIC").as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                340,
                440,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!hwnd.is_null());
            let mut app =
                App::attach(hwnd, dir.clone(), Document::default(), Default::default()).unwrap();
            app.begin_edit(None);
            let entry = EDIT_EPOCH.with(Cell::get);
            SetWindowTextW(app.edit, wide("一条待办\r\n发布检查 📝").as_ptr());
            app.event(SUBMIT, entry, 0);
            assert_eq!(app.model.doc.pending(), 2);
            assert!(app.editing);
            SetWindowTextW(app.edit, wide("正在输入的草稿").as_ptr());
            app.event(SUBMIT, entry, 0); // stale Enter from the previous editor
            app.flush_controls().unwrap();
            let (saved, _) = storage::load(&dir).unwrap();
            assert_eq!(saved.settings.draft, "正在输入的草稿");
            assert_eq!(saved.tasks.len(), 2);
            assert_eq!(saved.tasks[1].text, "发布检查 📝");
            app.finish_edit();
            app.begin_edit(Some(1));
            SetWindowTextW(app.edit, wide("编辑后取消").as_ptr());
            app.event(CANCEL, EDIT_EPOCH.with(Cell::get), 0);
            assert_eq!(app.model.doc.tasks[0].text, "一条待办");
            app.begin_edit(Some(1));
            SetWindowTextW(app.edit, wide("失焦时保存").as_ptr());
            app.event(CANCEL, EDIT_EPOCH.with(Cell::get), 1);
            app.selected = Some(1);
            app.command(21);
            assert_eq!(app.model.doc.pending(), 1);
            app.command(8);
            assert_eq!(app.model.doc.pending(), 2);
            let mut imported = Document::default();
            imported.settings.draft = "导入的草稿".into();
            imported.notes.push(Note {
                id: 1,
                visible: false,
                body: "新便签".into(),
                ..Default::default()
            });
            app.model.doc.notes.push(Note {
                id: 1,
                visible: false,
                body: "旧便签".into(),
                ..Default::default()
            });
            // Build the real nested Win32 menu without opening a modal dialog.
            let menu = CreatePopupMenu();
            app.agent_menu(menu);
            let gateway = GetSubMenu(menu, 0);
            assert!(!gateway.is_null());
            for index in 0..2 {
                let sub = GetSubMenu(GetSubMenu(gateway, index), 0);
                assert_eq!(GetMenuItemCount(sub), 4);
                assert_ne!(GetMenuState(sub, 0, MF_BYPOSITION) & MF_CHECKED, 0);
                assert_eq!(GetMenuItemID(sub, 3), 103 + index as u32 * 20);
            }
            DestroyMenu(menu);
            app.event(MENU, 103, 0);
            assert_eq!(app.gateway.levels(), [Permissions::default(); 2]);
            app.replace_document(imported).unwrap();
            app.flush_controls().unwrap();
            let before = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .map(|f| f.path())
                .find(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("before-import-")
                })
                .unwrap();
            let previous = storage::read_document(&before).unwrap();
            assert_eq!(previous.tasks[0].text, "失焦时保存");
            assert_eq!(previous.notes[0].body, "旧便签");
            assert!(app.model.doc.tasks.is_empty());
            // An unreadable on-disk main must block import without swapping the model.
            let lock = std::os::windows::fs::OpenOptionsExt::share_mode(
                std::fs::OpenOptions::new().read(true),
                0,
            )
            .open(dir.join("state.json"))
            .unwrap();
            assert!(app.replace_document(Document::default()).is_err());
            assert_eq!(app.model.doc.notes[0].body, "新便签");
            drop(lock);
            app.exit();
            assert_eq!(IsWindow(hwnd), 0);
            DeleteObject(app.font);
            drop(app);
        }
        let (doc, notice) = storage::load(&dir).unwrap();
        assert!(notice.is_none());
        assert_eq!(doc.settings.draft, "导入的草稿");
        assert_eq!(doc.notes[0].body, "新便签");
        assert!(doc.tasks.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

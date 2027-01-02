#![deny(clippy::undocumented_unsafe_blocks)]

use super::model;
use crate::{
    client::{self, Link},
    proto::{Directory, LinkInfo, Request},
    util,
};
use anyhow::{Result, bail};
use std::{
    cell::{Cell, RefCell},
    mem::size_of,
    process::Stdio,
    ptr::{null, null_mut},
    rc::Rc,
    time::Duration,
};
use tokio::sync::mpsc;
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{
            DataExchange::*,
            LibraryLoader::GetModuleHandleW,
            Memory::*,
            SystemServices::{SS_LEFT, SS_NOPREFIX},
        },
        UI::{Controls::*, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::w,
};

const ACTION: u32 = WM_APP + 1;
const UPDATED: u32 = WM_APP + 2;
const SEARCH: usize = 101;
const WORKING: usize = 102;
const UNREAD: usize = 103;
const REFRESH: usize = 104;
const COPY_ADDRESS: usize = 105;
const COPY_LINK: usize = 106;

fn away() -> String {
    format!("Local daemon unavailable. Run `{} who` to start it, then refresh.", crate::CLI)
}

enum Command {
    Refresh,
    CopyTeamLink,
}

enum Update {
    /// None while the daemon is away.
    Directory(Option<Directory>),
    TeamLink(String),
    Notice(&'static str),
}

// Windows may call this while a method of `Ui` runs (a call there can send us a message), so what changes in `Ui` is in
// cells, and it is only ever borrowed shared.
unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: Windows calls this on the thread that owns `hwnd`, so the handle is live. The window's pointer is null
    // but while its `Ui` is there: `Ui::new` sets it and `drop` clears it. `lp` is read as a pointer for two messages
    // only, as each documents it: WM_DPICHANGED's suggested RECT and the MINMAXINFO that WM_GETMINMAXINFO asks to be
    // filled in, both valid until we return.
    unsafe {
        let ui = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Ui).as_ref();
        match (message, ui) {
            // Posted, for when the control that sent it is done.
            (WM_COMMAND, _) => {
                PostMessageW(hwnd, ACTION, wp, lp);
            }
            (ACTION, Some(ui)) => ui.action(wp),
            (UPDATED, Some(ui)) => ui.receive(),
            // On opening, and coming back from another window: the keyboard goes to the search.
            (WM_SETFOCUS, Some(ui)) => {
                SetFocus(ui.search);
            }
            (WM_SIZE, Some(ui)) => ui.resized(wp == SIZE_MINIMIZED as usize),
            (WM_DPICHANGED, Some(ui)) => {
                let rect = &*(lp as *const RECT);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                ui.layout();
            }
            (WM_GETMINMAXINFO, _) => {
                let info = &mut *(lp as *mut MINMAXINFO);
                let dpi = GetDpiForWindow(hwnd).max(96) as i32;
                info.ptMinTrackSize = POINT { x: 560 * dpi / 96, y: 360 * dpi / 96 };
            }
            (WM_DESTROY, _) => PostQuitMessage(0),
            _ => return DefWindowProcW(hwnd, message, wp, lp),
        }
        0
    }
}

/// Opens the window in a process of its own, which leaves the terminal free and stays when that closes.
pub fn start() -> Result<()> {
    let mut cmd = std::process::Command::new(util::current_exe()?);
    cmd.args(["desktop", "--window"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    client::detach(&mut cmd)?;
    Ok(())
}

/// The window itself, until it is closed.
pub fn run() -> Result<()> {
    open().inspect_err(|e| {
        // No terminal shows what this process prints.
        // SAFETY: the text is NUL-terminated and lives until the call returns.
        unsafe {
            MessageBoxW(
                null_mut(),
                wide(&format!("{e:#}")).as_ptr(),
                w!("Reason Network Desktop"),
                MB_OK | MB_ICONERROR,
            );
        }
    })
}

fn open() -> Result<()> {
    let (commands, receive) = mpsc::channel(8);
    let (updates, incoming) = mpsc::channel(8);
    let ui = Ui::new(commands, incoming)?;
    let task = tokio::spawn(poll(receive, updates, ui.window as isize));
    // SAFETY: `ui` holds the window for all of the loop, on the thread that made it. The message is ours, and no call
    // keeps a pointer to it.
    let result = (|| unsafe {
        ShowWindow(ui.window, SW_SHOW);
        let mut message = MSG::default();
        loop {
            match GetMessageW(&mut message, null_mut(), 0, 0) {
                -1 => bail!("Couldn't read desktop window messages"),
                0 => return Ok(()),
                _ => (),
            }
            // Not with Alt: AltGr is both, and types a character on some keyboards.
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0 && GetKeyState(VK_MENU as i32) >= 0;
            if message.message == WM_KEYDOWN && message.wParam == b'F' as usize && ctrl {
                SetFocus(ui.search);
            } else if IsDialogMessageW(ui.window, &message) == 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    })();
    task.abort();
    result
}

struct Ui {
    window: HWND,
    commands: mpsc::Sender<Command>,
    updates: RefCell<mpsc::Receiver<Update>>,
    font: Cell<HFONT>,
    dpi: Cell<u32>,
    minimised: Cell<bool>,
    title: HWND,
    status: HWND,
    search: HWND,
    working: HWND,
    unread: HWND,
    refresh: HWND,
    copy_address: HWND,
    copy_link: HWND,
    session_label: HWND,
    sessions: HWND,
    machine_label: HWND,
    machines: HWND,
    notice: HWND,
    directory: RefCell<Option<Directory>>,
    session_rows: RefCell<Vec<Vec<String>>>,
    machine_rows: RefCell<Vec<Vec<String>>>,
}

impl Drop for Ui {
    fn drop(&mut self) {
        // SAFETY: the window and the font are ours. Closing the window has already destroyed it, hence the check. It
        // lets go of us first, and the font goes last, when no control draws with it.
        unsafe {
            SetWindowLongPtrW(self.window, GWLP_USERDATA, 0);
            if IsWindow(self.window) != 0 {
                DestroyWindow(self.window);
            }
            if !self.font.get().is_null() {
                DeleteObject(self.font.get());
            }
        }
    }
}

impl Ui {
    fn new(commands: mpsc::Sender<Command>, updates: mpsc::Receiver<Update>) -> Result<Rc<Self>> {
        // SAFETY: every pointer passed is a static string (`w!`), a struct that outlives its call, or null where the
        // call allows it. `window_proc` has a window procedure's signature and is there as long as the program. The
        // pointer the window keeps is good until `drop` clears it: an `Rc` doesn't move what it holds.
        unsafe {
            let controls =
                INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_LISTVIEW_CLASSES };
            if InitCommonControlsEx(&controls) == 0 {
                bail!("Couldn't initialize Windows list controls");
            }
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: GetModuleHandleW(null()),
                lpszClassName: w!("ReasonNetworkDesktop"),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: (COLOR_BTNFACE + 1) as _,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                bail!("Couldn't register the desktop window");
            }
            let window = CreateWindowExW(
                WS_EX_CONTROLPARENT,
                class.lpszClassName,
                w!("Reason Network Desktop"),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                null_mut(),
                null_mut(),
                class.hInstance,
                null(),
            );
            if window.is_null() {
                bail!("Couldn't create the desktop window");
            }
            // Own the window before creating children, so failures close all resources.
            let mut ui = Self {
                window,
                commands,
                updates: RefCell::new(updates),
                font: Cell::new(null_mut()),
                dpi: Cell::new(0),
                minimised: Cell::new(false),
                title: null_mut(),
                status: null_mut(),
                search: null_mut(),
                working: null_mut(),
                unread: null_mut(),
                refresh: null_mut(),
                copy_address: null_mut(),
                copy_link: null_mut(),
                session_label: null_mut(),
                sessions: null_mut(),
                machine_label: null_mut(),
                machines: null_mut(),
                notice: null_mut(),
                directory: RefCell::default(),
                session_rows: RefCell::default(),
                machine_rows: RefCell::default(),
            };
            let label = |text| child(window, w!("STATIC"), text, SS_LEFT | SS_NOPREFIX, 0);
            ui.title = label("Reason Network — your team's directory")?;
            ui.status = label("Connecting to the local daemon…")?;
            ui.search = child(window, w!("EDIT"), "", WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32, SEARCH)?;
            SendMessageW(ui.search, EM_SETLIMITTEXT, 256, 0);
            SendMessageW(ui.search, EM_SETCUEBANNER, 1, w!("Search sessions") as isize);
            ui.working = child(window, w!("BUTTON"), "&Working", WS_TABSTOP | BS_AUTOCHECKBOX as u32, WORKING)?;
            ui.unread = child(window, w!("BUTTON"), "&Unread here", WS_TABSTOP | BS_AUTOCHECKBOX as u32, UNREAD)?;
            ui.refresh = child(window, w!("BUTTON"), "&Refresh", WS_TABSTOP, REFRESH)?;
            ui.copy_address = child(window, w!("BUTTON"), "Copy &address", WS_TABSTOP, COPY_ADDRESS)?;
            ui.copy_link = child(window, w!("BUTTON"), "Copy team &link", WS_TABSTOP, COPY_LINK)?;
            ui.session_label = label("Sessions — select a row to copy its exact address")?;
            ui.sessions =
                list(window, &["Address", "Agent", "Project / branch", "Activity", "Unread here", "Delivery"])?;
            ui.machine_label = label("Machines and connections")?;
            ui.machines = list(window, &["Machine", "Person", "Connection", "Latency"])?;
            ui.notice = label("Read-only directory. Messages remain in their agents' inboxes.")?;
            EnableWindow(ui.copy_link, 0);
            let ui = Rc::new(ui);
            SetWindowLongPtrW(window, GWLP_USERDATA, Rc::as_ptr(&ui) as isize);
            // In the middle of its monitor, within what the taskbar leaves.
            let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            GetMonitorInfoW(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST), &mut monitor);
            let area = monitor.rcWork;
            let dpi = GetDpiForWindow(window).max(96) as i32;
            let width = (1060 * dpi / 96).min(area.right - area.left);
            let height = (720 * dpi / 96).min(area.bottom - area.top);
            let (x, y) = ((area.left + area.right - width) / 2, (area.top + area.bottom - height) / 2);
            SetWindowPos(window, null_mut(), x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE);
            ui.layout();
            Ok(ui)
        }
    }

    fn resized(&self, minimised: bool) {
        if minimised {
            self.minimised.set(true);
            return;
        }
        self.layout();
        // `poll` didn't refresh meanwhile.
        if self.minimised.take() {
            let _ = self.commands.try_send(Command::Refresh);
        }
    }

    fn layout(&self) {
        // SAFETY: the handles are our own window's and its controls', used on the thread that made them. `rect` lives
        // until its call returns, and the old font is deleted only once every control has the new one.
        unsafe {
            let dpi = GetDpiForWindow(self.window).max(96);
            let scale = |v: i32| v * dpi as i32 / 96;
            let mut rect = RECT::default();
            GetClientRect(self.window, &mut rect);
            let right = rect.right * 96 / dpi as i32 - 16;
            let bottom = rect.bottom * 96 / dpi as i32;
            let width = right - 16;
            let place = |hwnd, x, y, w: i32, h: i32| {
                MoveWindow(hwnd, scale(x), scale(y), scale(w.max(1)), scale(h.max(1)), 1);
            };
            place(self.title, 16, 12, width, 24);
            place(self.status, 16, 38, width, 38);
            place(self.search, 16, 82, width - 318, 28);
            place(self.working, right - 310, 82, 90, 28);
            place(self.unread, right - 214, 82, 116, 28);
            place(self.refresh, right - 90, 82, 90, 28);
            place(self.session_label, 16, 122, width - 276, 22);
            place(self.copy_address, right - 266, 116, 130, 30);
            place(self.copy_link, right - 130, 116, 130, 30);
            // A low window is all sessions.
            let machines = bottom >= 500;
            let table = bottom - 198 - if machines { 145 } else { 0 };
            place(self.sessions, 16, 154, width, table);
            place(self.machine_label, 16, 162 + table, width, 22);
            place(self.machines, 16, 186 + table, width, 112);
            for hwnd in [self.machine_label, self.machines] {
                ShowWindow(hwnd, if machines { SW_SHOWNA } else { SW_HIDE });
            }
            place(self.notice, 16, bottom - 38, width, 38);
            if self.dpi.replace(dpi) != dpi {
                for (table, widths) in
                    [(self.sessions, &[260, 90, 210, 240, 95, 85][..]), (self.machines, &[300, 220, 240, 100][..])]
                {
                    for (column, w) in widths.iter().enumerate() {
                        SendMessageW(table, LVM_SETCOLUMNWIDTH, column, scale(*w) as isize);
                    }
                }
                let font = CreateFontW(
                    -scale(15),
                    0,
                    0,
                    0,
                    FW_NORMAL as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET as u32,
                    OUT_DEFAULT_PRECIS as u32,
                    CLIP_DEFAULT_PRECIS as u32,
                    CLEARTYPE_QUALITY as u32,
                    DEFAULT_PITCH as u32,
                    w!("Segoe UI"),
                );
                if !font.is_null() {
                    for hwnd in [
                        self.title,
                        self.status,
                        self.search,
                        self.working,
                        self.unread,
                        self.refresh,
                        self.copy_address,
                        self.copy_link,
                        self.session_label,
                        self.sessions,
                        self.machine_label,
                        self.machines,
                        self.notice,
                    ] {
                        SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
                    }
                    let old = self.font.replace(font);
                    if !old.is_null() {
                        DeleteObject(old);
                    }
                }
            }
        }
    }

    fn action(&self, wp: usize) {
        match wp & 0xffff {
            SEARCH if wp >> 16 == EN_CHANGE as usize => self.render_sessions(),
            WORKING | UNREAD => self.render_sessions(),
            REFRESH => self.ask(Command::Refresh),
            COPY_LINK => self.ask(Command::CopyTeamLink),
            COPY_ADDRESS => match self.selected() {
                Some(address) => self.copy(&address, "Address copied"),
                None => set_text(self.notice, "Select a session first."),
            },
            _ => (),
        }
    }

    fn ask(&self, command: Command) {
        if self.commands.try_send(command).is_err() {
            set_text(self.notice, "A request is already pending. Try again shortly.");
        }
    }

    fn copy(&self, text: &str, copied: &str) {
        set_text(self.notice, if copy(self.window, text) { copied } else { "Clipboard unavailable. Try again." });
    }

    /// The address in the selected row.
    fn selected(&self) -> Option<String> {
        // SAFETY: a message without pointers, to our own list. No selection is -1, which no row has.
        let row = unsafe { SendMessageW(self.sessions, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize) };
        self.session_rows.borrow().get(row as usize).map(|cells| cells[0].clone())
    }

    fn select(&self, row: Option<usize>) {
        let mask = LVIS_SELECTED | LVIS_FOCUSED;
        // -1 is every row.
        let (row, state) = row.map_or((usize::MAX, 0), |row| (row, mask));
        let item = LVITEMW { state, stateMask: mask, ..Default::default() };
        // SAFETY: the item lives until the call returns.
        unsafe {
            SendMessageW(self.sessions, LVM_SETITEMSTATE, row, &item as *const _ as isize);
        }
    }

    fn receive(&self) {
        while let Ok(update) = self.updates.borrow_mut().try_recv() {
            self.update(update);
        }
    }

    fn update(&self, update: Update) {
        match update {
            Update::Notice(text) => set_text(self.notice, text),
            Update::TeamLink(url) => self.copy(&url, "Team link copied. Anyone with it can join."),
            Update::Directory(directory) => {
                let live = directory.is_some();
                if live {
                    *self.directory.borrow_mut() = directory;
                }
                let directory = self.directory.borrow();
                let in_team = directory.as_ref().is_some_and(|d| d.team.is_some());
                // SAFETY: takes no pointers; the button is ours.
                unsafe {
                    EnableWindow(self.copy_link, (live && in_team) as i32);
                }
                if let Some(d) = &*directory {
                    let unread: u64 =
                        d.sessions.iter().filter(|s| model::is_local(s, d)).map(|s| s.unread as u64).sum();
                    let machines = d.machines.iter().filter(|m| m.is_me || m.online).count();
                    set_text(
                        self.title,
                        &format!(
                            "{} — {} online machines · {} sessions · {unread} unread here",
                            d.team.as_deref().unwrap_or("Your team"),
                            machines,
                            d.sessions.len()
                        ),
                    );
                    set_text(
                        self.status,
                        if live {
                            "Live directory · refreshes every 3 seconds"
                        } else {
                            "Connection interrupted — showing the last available directory. Reconnecting…"
                        },
                    );
                    let rows = d
                        .machines
                        .iter()
                        .map(|m| {
                            vec![
                                m.machine.clone(),
                                m.person.clone(),
                                if m.is_me {
                                    "Local".into()
                                } else if m.online {
                                    m.link.as_deref().unwrap_or("Connected").into()
                                } else {
                                    "Offline".into()
                                },
                                m.rtt_ms.map(|n| format!("{n} ms")).unwrap_or_else(|| "—".into()),
                            ]
                        })
                        .collect();
                    fill(self.machines, &mut self.machine_rows.borrow_mut(), rows);
                } else {
                    set_text(self.status, &away());
                }
                self.render_sessions();
            }
        }
    }

    fn render_sessions(&self) {
        let directory = self.directory.borrow();
        let Some(d) = &*directory else { return };
        let query = get_text(self.search);
        // SAFETY: a message without pointers, to our own checkboxes.
        let checked = |hwnd| unsafe { SendMessageW(hwnd, BM_GETCHECK, 0, 0) == BST_CHECKED as isize };
        let sessions = model::visible_sessions(d, &query, checked(self.working), checked(self.unread));
        let rows = sessions
            .iter()
            .map(|s| {
                vec![
                    s.address.clone(),
                    s.agent.clone(),
                    format!(
                        "{}{}",
                        s.repo.as_deref().unwrap_or(&s.cwd),
                        s.branch.as_ref().map(|b| format!(" / {b}")).unwrap_or_default()
                    ),
                    format!("{}{}", s.status, s.doing.as_ref().map(|t| format!(" · {t}")).unwrap_or_default()),
                    if model::is_local(s, d) { s.unread.to_string() } else { "—".into() },
                    s.tier.as_str().into(),
                ]
            })
            .collect();
        let selected = self.selected();
        fill(self.sessions, &mut self.session_rows.borrow_mut(), rows);
        if self.selected() != selected {
            let row = self.session_rows.borrow().iter().position(|cells| Some(&cells[0]) == selected.as_ref());
            self.select(row);
        }
        set_text(
            self.session_label,
            if sessions.is_empty() {
                if d.sessions.is_empty() {
                    "No sessions — open a connected coding agent"
                } else {
                    "No matching sessions — adjust search or filters"
                }
            } else {
                "Sessions — select a row to copy its exact address"
            },
        );
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
fn set_text(hwnd: HWND, text: &str) {
    // SAFETY: the text is NUL-terminated and lives until the call returns; the control keeps its own copy.
    unsafe {
        SetWindowTextW(hwnd, wide(text).as_ptr());
    }
}
fn get_text(hwnd: HWND) -> String {
    let mut text = [0u16; 257];
    // SAFETY: writes no more than the length passed, which is the buffer's.
    let len = unsafe { GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32) };
    String::from_utf16_lossy(&text[..len.max(0) as usize])
}
fn child(parent: HWND, class: *const u16, text: &str, style: u32, id: usize) -> Result<HWND> {
    // SAFETY: `class` is a static string at every call, and `text` is NUL-terminated and lives until the call returns.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class,
            wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            0,
            0,
            1,
            1,
            parent,
            id as HMENU,
            GetModuleHandleW(null()),
            null(),
        )
    };
    if hwnd.is_null() {
        bail!("Couldn't create a desktop control");
    }
    Ok(hwnd)
}
fn list(parent: HWND, columns: &[&str]) -> Result<HWND> {
    let hwnd =
        child(parent, WC_LISTVIEWW, "", WS_TABSTOP | WS_BORDER | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS, 0)?;
    // SAFETY: each column and its NUL-terminated title live until their call returns; the list keeps its own copy.
    unsafe {
        SendMessageW(
            hwnd,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            0,
            (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP) as isize,
        );
        for (index, title) in columns.iter().enumerate() {
            let mut text = wide(title);
            let column =
                LVCOLUMNW { mask: LVCF_TEXT | LVCF_WIDTH, cx: 140, pszText: text.as_mut_ptr(), ..Default::default() };
            SendMessageW(hwnd, LVM_INSERTCOLUMNW, index, &column as *const _ as isize);
        }
    }
    Ok(hwnd)
}

/// Has `list`, which shows the rows `shown`, show `rows`. Only what differs is written, so a scrolled list stays put.
fn fill(list: HWND, shown: &mut Vec<Vec<String>>, rows: Vec<Vec<String>>) {
    for row in (rows.len()..shown.len()).rev() {
        // SAFETY: a message without pointers, to our own list.
        unsafe { SendMessageW(list, LVM_DELETEITEM, row, 0) };
    }
    for (row, cells) in rows.iter().enumerate() {
        let before = shown.get(row);
        if before.is_none() {
            let item = LVITEMW { iItem: row as i32, ..Default::default() };
            // SAFETY: the item lives until the call returns.
            unsafe { SendMessageW(list, LVM_INSERTITEMW, 0, &item as *const _ as isize) };
        }
        for (column, text) in cells.iter().enumerate() {
            if before.is_some_and(|b| b[column] == *text) {
                continue;
            }
            let mut text = wide(text);
            let item = LVITEMW { iSubItem: column as i32, pszText: text.as_mut_ptr(), ..Default::default() };
            // SAFETY: the item and its NUL-terminated text live until the call returns; the list keeps its own copy.
            unsafe { SendMessageW(list, LVM_SETITEMTEXTW, row, &item as *const _ as isize) };
        }
    }
    *shown = rows;
}

/// `text` as the clipboard takes it: a moveable block of NUL-terminated UTF-16, the caller's to free.
fn clipboard_block(text: &str) -> Option<HGLOBAL> {
    let text = wide(text);
    // SAFETY: the block is allocated for exactly the units written to it, and written only while locked.
    unsafe {
        let block = GlobalAlloc(GMEM_MOVEABLE, text.len() * size_of::<u16>());
        if block.is_null() {
            return None;
        }
        let start = GlobalLock(block) as *mut u16;
        if start.is_null() {
            GlobalFree(block);
            return None;
        }
        std::ptr::copy_nonoverlapping(text.as_ptr(), start, text.len());
        GlobalUnlock(block);
        Some(block)
    }
}

fn copy(hwnd: HWND, text: &str) -> bool {
    const CF_UNICODETEXT: u32 = 13;
    let Some(block) = clipboard_block(text) else { return false };
    // SAFETY: the clipboard owns the block once SetClipboardData succeeds; on every other path it is still ours, and
    // freed once.
    unsafe {
        let mut copied = false;
        // Another program may have it open for a moment.
        let opened = (0..5).any(|i| {
            std::thread::sleep(Duration::from_millis(10 * i));
            OpenClipboard(hwnd) != 0
        });
        if opened {
            copied = EmptyClipboard() != 0 && !SetClipboardData(CF_UNICODETEXT, block).is_null();
            CloseClipboard();
        }
        if !copied {
            GlobalFree(block);
        }
        copied
    }
}

/// Asks the daemon, and tells `window` when there is something to `receive`.
async fn poll(mut commands: mpsc::Receiver<Command>, updates: mpsc::Sender<Update>, window: isize) {
    let link = Link::existing();
    // SAFETY: takes no pointers; a window that is gone isn't minimised.
    let minimised = || unsafe { IsIconic(window as HWND) } != 0;
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let command = tokio::select! {
            _ = tick.tick() => if minimised() { continue } else { Command::Refresh },
            command = commands.recv() => match command { Some(c) => c, None => return },
        };
        let update = match command {
            Command::Refresh => {
                let who = Request::Who { me: None, filter: None, all: false };
                // Longer than `Who` itself waits for git in a folder that doesn't answer (2 s).
                Update::Directory(link.call_within(who, Duration::from_secs(4)).await.ok())
            }
            Command::CopyTeamLink => {
                match link.call_within::<LinkInfo>(Request::Link { new: false }, Duration::from_secs(7)).await {
                    Ok(info) => Update::TeamLink(info.url),
                    Err(_) => Update::Notice("Couldn't copy a team link. Check the daemon connection."),
                }
            }
        };
        if updates.send(update).await.is_err() {
            return;
        }
        // SAFETY: takes no pointers; posting to a window that is gone just fails.
        unsafe { PostMessageW(window as HWND, UPDATED, 0, 0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::model::tests::directory,
        proto::{MachineInfo, SessionInfo},
    };

    // The tests run the real window, never shown, each on its own thread, and read back what its controls hold.
    fn window() -> (Rc<Ui>, mpsc::Receiver<Command>) {
        let (commands, received) = mpsc::channel(8);
        let (_, updates) = mpsc::channel(8);
        (Ui::new(commands, updates).unwrap(), received)
    }

    fn show(ui: &Ui, directory: Option<Directory>) {
        ui.update(Update::Directory(directory));
    }

    fn send(hwnd: HWND, message: u32, wp: usize) -> isize {
        // SAFETY: only messages without pointers are sent with it.
        unsafe { SendMessageW(hwnd, message, wp, 0) }
    }

    fn rows(table: HWND, columns: usize) -> Vec<Vec<String>> {
        let cell = |row: usize, column: usize| {
            let mut text = [0u16; 600];
            let mut item = LVITEMW {
                iSubItem: column as i32,
                cchTextMax: text.len() as i32,
                pszText: text.as_mut_ptr(),
                ..Default::default()
            };
            // SAFETY: the item and its buffer, of the length passed, live until the call returns. The list may point
            // the item at its own text instead, so that is what's read, as many units as it says.
            unsafe {
                let len = SendMessageW(table, LVM_GETITEMTEXTW, row, &mut item as *mut _ as isize);
                String::from_utf16_lossy(std::slice::from_raw_parts(item.pszText, len as usize))
            }
        };
        let count = send(table, LVM_GETITEMCOUNT, 0) as usize;
        (0..count).map(|row| (0..columns).map(|column| cell(row, column)).collect()).collect()
    }

    fn addresses(ui: &Ui) -> Vec<String> {
        rows(ui.sessions, 1).into_iter().flatten().collect()
    }

    /// Does what the controls asked for since, as the message loop does.
    fn act(ui: &Ui) {
        let mut message = MSG::default();
        // SAFETY: the message is ours, filled from this thread's queue.
        unsafe {
            while PeekMessageW(&mut message, ui.window, ACTION, ACTION, PM_REMOVE) != 0 {
                DispatchMessageW(&message);
            }
        }
    }

    fn click(ui: &Ui, id: usize) {
        send(ui.window, WM_COMMAND, id);
        act(ui);
    }

    fn check(ui: &Ui, id: usize, on: bool) {
        let checkbox = if id == WORKING { ui.working } else { ui.unread };
        let state = if on { BST_CHECKED } else { BST_UNCHECKED };
        send(checkbox, BM_SETCHECK, state as usize);
        click(ui, id);
    }

    fn link_enabled(ui: &Ui) -> bool {
        // SAFETY: takes no pointers; the button is ours.
        unsafe { IsWindowEnabled(ui.copy_link) != 0 }
    }

    #[test]
    fn the_window_shows_the_directory() {
        let (ui, _received) = window();
        let mut d = directory();
        let machine = |person: &str, machine: &str, is_me, online, link: Option<&str>, rtt_ms| MachineInfo {
            person: person.into(),
            machine: machine.into(),
            endpoint: String::new(),
            is_me,
            online,
            link: link.map(Into::into),
            rtt_ms,
            last_seen: None,
            verified: false,
            has_proof: false,
        };
        d.machines = vec![
            machine("alice", "pc", true, false, None, None),
            machine("alice", "laptop", false, false, None, None),
            machine("bob", "台式机", false, true, Some("direct"), Some(4)),
        ];
        show(&ui, Some(d));
        assert_eq!(get_text(ui.title), "test — 2 online machines · 3 sessions · 3 unread here");
        assert_eq!(
            rows(ui.sessions, 6),
            [
                ["alice/项目-codex", "codex", "REASON / feat/desktop", "busy · Review Unicode", "3", "pull"],
                ["alice/remote", "codex", "REASON / feat/desktop", "idle · Review Unicode", "—", "pull"],
                ["bob/codex", "codex", "REASON / feat/desktop", "busy · Review Unicode", "—", "pull"],
            ]
        );
        assert_eq!(
            rows(ui.machines, 4),
            [["pc", "alice", "Local", "—"], ["laptop", "alice", "Offline", "—"], ["台式机", "bob", "direct", "4 ms"]]
        );
    }

    #[test]
    fn search_and_filters_choose_the_rows() {
        let (ui, _received) = window();
        show(&ui, Some(directory()));
        set_text(ui.search, "REMOTE");
        act(&ui);
        assert_eq!(addresses(&ui), ["alice/remote"]);
        set_text(ui.search, "nobody");
        act(&ui);
        assert!(addresses(&ui).is_empty());
        assert_eq!(get_text(ui.session_label), "No matching sessions — adjust search or filters");
        set_text(ui.search, "");
        act(&ui);
        assert_eq!(addresses(&ui).len(), 3);
        check(&ui, WORKING, true);
        assert_eq!(addresses(&ui), ["alice/项目-codex", "bob/codex"]);
        check(&ui, UNREAD, true);
        assert_eq!(addresses(&ui), ["alice/项目-codex"]);
        check(&ui, WORKING, false);
        check(&ui, UNREAD, false);
        assert_eq!(addresses(&ui).len(), 3);
    }

    #[test]
    fn a_lost_daemon_is_never_shown_as_live() {
        let (ui, _received) = window();
        show(&ui, None);
        assert_eq!(get_text(ui.status), away());
        assert!(!link_enabled(&ui));
        show(&ui, Some(directory()));
        assert!(get_text(ui.status).starts_with("Live directory"));
        assert!(link_enabled(&ui));
        show(&ui, None);
        assert!(get_text(ui.status).starts_with("Connection interrupted"));
        assert!(!link_enabled(&ui));
        assert_eq!(addresses(&ui).len(), 3);
    }

    #[test]
    fn the_selection_stays_with_its_session() {
        let (ui, _received) = window();
        let mut d = directory();
        show(&ui, Some(d.clone()));
        click(&ui, COPY_ADDRESS);
        assert_eq!(get_text(ui.notice), "Select a session first.");

        ui.select(Some(1));
        assert_eq!(ui.selected().as_deref(), Some("alice/remote"));
        // A refresh moves it to another row.
        d.sessions.rotate_left(1);
        show(&ui, Some(d.clone()));
        assert_eq!(addresses(&ui), ["alice/remote", "bob/codex", "alice/项目-codex"]);
        assert_eq!(ui.selected().as_deref(), Some("alice/remote"));
        // It is gone with it, rather than on whichever session took its place.
        d.sessions.remove(0);
        show(&ui, Some(d));
        assert_eq!(addresses(&ui), ["bob/codex", "alice/项目-codex"]);
        assert_eq!(ui.selected(), None);
    }

    #[test]
    fn a_scrolled_list_stays_put_when_a_session_changes() {
        let (ui, _received) = window();
        let mut d = directory();
        let session = d.sessions[1].clone();
        d.sessions = (0..200).map(|i| SessionInfo { address: format!("alice/s{i}"), ..session.clone() }).collect();
        show(&ui, Some(d.clone()));
        send(ui.sessions, LVM_ENSUREVISIBLE, 150);
        let top = send(ui.sessions, LVM_GETTOPINDEX, 0);
        assert!(top > 0);
        d.sessions[140].status = "busy".into();
        show(&ui, Some(d));
        assert_eq!(rows(ui.sessions, 4)[140][3], "busy · Review Unicode");
        assert_eq!(send(ui.sessions, LVM_GETTOPINDEX, 0), top);
    }

    #[test]
    fn what_poll_sends_reaches_the_window() {
        let (commands, _received) = mpsc::channel(8);
        let (updates, incoming) = mpsc::channel(8);
        let ui = Ui::new(commands, incoming).unwrap();
        assert!(updates.try_send(Update::Directory(Some(directory()))).is_ok());
        send(ui.window, UPDATED, 0);
        assert_eq!(addresses(&ui).len(), 3);
    }

    #[test]
    fn a_window_back_from_the_taskbar_refreshes() {
        let (ui, mut received) = window();
        send(ui.window, WM_SIZE, SIZE_MINIMIZED as usize);
        assert!(received.try_recv().is_err());
        send(ui.window, WM_SIZE, SIZE_RESTORED as usize);
        assert!(matches!(received.try_recv(), Ok(Command::Refresh)));
        send(ui.window, WM_SIZE, SIZE_RESTORED as usize);
        assert!(received.try_recv().is_err());
    }

    /// The controls that show, by their place in the window, and the window's own size.
    fn places(ui: &Ui) -> (Vec<RECT>, RECT) {
        let controls = [
            ui.title,
            ui.status,
            ui.search,
            ui.working,
            ui.unread,
            ui.refresh,
            ui.session_label,
            ui.copy_address,
            ui.copy_link,
            ui.sessions,
            ui.machine_label,
            ui.machines,
            ui.notice,
        ];
        let mut client = RECT::default();
        // SAFETY: the rectangles live until their calls return, and one is two points.
        unsafe {
            GetClientRect(ui.window, &mut client);
            let shown = controls.into_iter().filter(|c| GetWindowLongPtrW(*c, GWL_STYLE) as u32 & WS_VISIBLE != 0);
            let place = |control| {
                let mut rect = RECT::default();
                GetWindowRect(control, &mut rect);
                MapWindowPoints(null_mut(), ui.window, &mut rect as *mut _ as *mut POINT, 2);
                rect
            };
            (shown.map(place).collect(), client)
        }
    }

    #[test]
    fn the_controls_follow_the_window_down_to_its_smallest() {
        let (ui, _received) = window();
        // Asked for nothing, Windows gives it the least it may have.
        for (width, height, shown) in [(1000, 700, 13), (0, 700, 13), (0, 0, 11)] {
            // SAFETY: takes no pointers; the window is ours.
            unsafe {
                let dpi = GetDpiForWindow(ui.window) as i32;
                let (width, height) = (width * dpi / 96, height * dpi / 96);
                SetWindowPos(ui.window, null_mut(), 0, 0, width, height, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            let (places, client) = places(&ui);
            assert_eq!(places.len(), shown);
            for (i, a) in places.iter().enumerate() {
                let at = (a.left, a.top, a.right, a.bottom);
                assert!(a.left >= 0 && a.top >= 0 && a.right <= client.right && a.bottom <= client.bottom, "{at:?}");
                assert!(a.right - a.left > 50 && a.bottom - a.top > 15, "{at:?}");
                let over = |b: &RECT| a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom;
                assert!(!places[i + 1..].iter().any(over), "{at:?}");
            }
        }
    }

    /// Without it Windows scales the window up, blurred, and gives it the old controls, which have no cue banner.
    #[test]
    fn the_program_has_its_manifest() {
        let (ui, _received) = window();
        // SAFETY: takes a static string; the rest have no pointers.
        unsafe {
            let sharp = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
            assert!(AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), sharp) != 0);
            assert!(SendMessageW(ui.search, EM_SETCUEBANNER, 1, w!("Search") as isize) != 0);
        }
    }

    // Short of the clipboard itself, which belongs to whoever runs this.
    #[test]
    fn the_clipboard_gets_the_exact_text() {
        for text in ["", "alice/项目 🦀-codex"] {
            let block = clipboard_block(text).unwrap();
            // SAFETY: the block is ours, read only while locked and no further than its size, and freed once.
            let units = unsafe {
                let start = GlobalLock(block) as *const u16;
                let units = std::slice::from_raw_parts(start, GlobalSize(block) / size_of::<u16>()).to_vec();
                GlobalUnlock(block);
                GlobalFree(block);
                units
            };
            let end = units.iter().position(|u| *u == 0).unwrap();
            assert_eq!(String::from_utf16(&units[..end]).unwrap(), text);
        }
    }
}

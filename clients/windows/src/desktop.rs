//! Native command window for the Windows client.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SendError, Sender, SyncSender, channel, sync_channel};

use freefall_client_core::consent::{Gate, default_path};
use freefall_client_core::protocol::DEFAULT_BRAIN_URL;
use freefall_client_core::runner::{Args, parse_args};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, DEFAULT_GUI_FONT, GetStockObject, HBRUSH};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{EM_LIMITTEXT, EM_SCROLLCARET, EM_SETSEL};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, SetFocus, UnregisterHotKey, VK_RETURN, VK_SPACE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    BS_PUSHBUTTON, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EN_CHANGE,
    ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY, GetMessageW, GetWindowTextLengthW, GetWindowTextW,
    HMENU, IDC_ARROW, IDYES, IsDialogMessageW, LoadCursorW, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONQUESTION, MB_OK,
    MB_YESNO, MSG, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL,
    SendMessageW, SetForegroundWindow, SetWindowDisplayAffinity, SetWindowPos, SetWindowTextW, ShowWindow,
    TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY,
    WM_HOTKEY, WM_KEYDOWN, WM_SETFONT, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_GROUP, WS_MINIMIZEBOX,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{PCWSTR, w};

use crate::LiveVoice;
use crate::brain::{self, Ensured};
use crate::browser::{self, Request as BrowserRequest};

const RUN: usize = 101;
const ACT: usize = 102;
const STOP: usize = 103;
const CLOSE: usize = 104;
const LIVE: usize = 105;
const MUTE: usize = 106;
const PROMPT: usize = 107;
const TARGET: usize = 108;
const INPUT_CHANGED: usize = 109;
const ACTION: u32 = WM_APP + 1;
const WORKER_UPDATE: u32 = WM_APP + 2;

struct Request {
    args: Args,
    live: Option<LiveVoice>,
    cancelled: Arc<AtomicBool>,
}

struct ActiveRun {
    cancelled: Arc<AtomicBool>,
    voice: Option<VoiceControls>,
}

struct VoiceControls {
    prompts: SyncSender<String>,
    muted: Arc<AtomicBool>,
}

enum Update {
    Line(String),
    TranscriptPreview(Option<String>),
    Consent(String, std::sync::mpsc::SyncSender<bool>),
    Done(Result<(), String>),
}

#[derive(Clone)]
struct Updates {
    channel: Sender<Update>,
    window: usize,
}

impl Updates {
    fn send(&self, update: Update) -> Result<(), SendError<Update>> {
        self.channel.send(update)?;
        // The window outlives the worker. Post only a wakeup; the channel
        // owns the update and the UI thread reads it.
        let _ = unsafe { PostMessageW(Some(HWND(self.window as *mut _)), WORKER_UPDATE, WPARAM(0), LPARAM(0)) };
        Ok(())
    }
}

fn worker(requests: Receiver<Request>, updates: Updates) -> Result<(), String> {
    crate::win::init()?;
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate Freefall: {e}"))?;
    let mut ready = brain::ensure(DEFAULT_BRAIN_URL, &exe, brain::START_WAIT).ok();
    while let Ok(Request {
        mut args,
        live,
        cancelled,
    }) = requests.recv()
    {
        if ready
            .as_mut()
            .and_then(|b| b.started.as_mut())
            .and_then(|b| b.exited())
            .is_some()
        {
            ready = None;
        }
        let run = (|| -> Result<(), String> {
            if cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
            if ready.is_none() {
                ready = Some(brain::ensure(DEFAULT_BRAIN_URL, &exe, brain::START_WAIT)?);
            }
            let Ensured { url, owner_token, .. } = ready.as_ref().expect("brain is ready");
            if cancelled.load(Ordering::Acquire) {
                let _ = updates.send(Update::Line("Stopped".into()));
                return Ok(());
            }
            args.brain.clone_from(url);
            let sender = updates.clone();
            let stop = cancelled.clone();
            let gate = Gate::new(
                default_path(),
                false,
                Box::new(move |question| {
                    let (reply, answer) = sync_channel(1);
                    if stop.load(Ordering::Acquire) || sender.send(Update::Consent(question.into(), reply)).is_err() {
                        return Some("n".into());
                    }
                    Some(if answer.recv().unwrap_or(false) { "yes" } else { "n" }.into())
                }),
            );
            crate::run_with_consent(
                &args,
                owner_token.clone(),
                gate,
                live,
                move || cancelled.load(Ordering::Acquire),
                |line| {
                    let _ = updates.send(Update::Line(line));
                },
                |text| {
                    let _ = updates.send(Update::TranscriptPreview(text));
                },
            )
        })();
        let result = match ready.as_mut().and_then(|b| b.started.as_mut()).and_then(|b| b.exited()) {
            Some(why) => {
                ready = None;
                run.map_err(|e| format!("{e}\n{why}"))
            }
            None => run.map_err(crate::explain),
        };
        if updates.send(Update::Done(result)).is_err() {
            break;
        }
    }
    // SAFETY: balanced with the successful COM initialization on this thread.
    unsafe { windows::Win32::System::Com::CoUninitialize() };
    Ok(())
}

struct Controls {
    window: HWND,
    prompt: HWND,
    target: HWND,
    run: HWND,
    act: HWND,
    stop: HWND,
    live: HWND,
    mute: HWND,
    transcript: HWND,
    output: HWND,
}

impl Controls {
    fn create() -> windows::core::Result<Self> {
        // SAFETY: all windows belong to this thread; literals and temporary
        // UTF-16 buffers outlive their respective Win32 calls.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let instance = GetModuleHandleW(None)?;
            let class = w!("FreefallDesktop");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: class,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("Freefall"),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                1,
                1,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            let dpi = GetDpiForWindow(window).max(96) as i32;
            let px = |n: i32| n * dpi / 96;
            SetWindowPos(
                window,
                None,
                0,
                0,
                px(560),
                px(435),
                windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
            )?;
            let font = GetStockObject(DEFAULT_GUI_FONT);
            let child = |class: PCWSTR, label: PCWSTR, style: WINDOW_STYLE, id: usize, rect: [i32; 4]| {
                let [x, y, width, height] = rect;
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class,
                    label,
                    style | WS_CHILD | WS_VISIBLE,
                    px(x),
                    px(y),
                    px(width),
                    px(height),
                    Some(window),
                    Some(HMENU(id as *mut _)),
                    Some(instance.into()),
                    None,
                )?;
                SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
                Ok::<HWND, windows::core::Error>(hwnd)
            };
            let label = WINDOW_STYLE(0);
            let input = WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
            let button = WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32);
            child(
                w!("STATIC"),
                w!("Task (type or press Win+H to dictate)"),
                WS_GROUP,
                0,
                [18, 16, 490, 20],
            )?;
            let prompt = child(w!("EDIT"), w!(""), input, PROMPT, [18, 38, 510, 27])?;
            SendMessageW(prompt, EM_LIMITTEXT, Some(WPARAM(4096)), None);
            child(
                w!("STATIC"),
                w!("Target app (e.g. notepad). Leave blank to preview."),
                label,
                0,
                [18, 79, 510, 20],
            )?;
            let target = child(w!("EDIT"), w!(""), input, TARGET, [18, 101, 510, 26])?;
            SendMessageW(target, EM_LIMITTEXT, Some(WPARAM(260)), None);
            let run = child(w!("BUTTON"), w!("Preview"), button, RUN, [18, 143, 112, 32])?;
            let act = child(w!("BUTTON"), w!("Act in app"), button, ACT, [140, 143, 112, 32])?;
            let live = child(w!("BUTTON"), w!("Live voice"), button, LIVE, [262, 143, 112, 32])?;
            let stop = child(w!("BUTTON"), w!("Stop"), button, STOP, [384, 143, 58, 32])?;
            let mute = child(w!("BUTTON"), w!("Mute mic"), button, MUTE, [452, 143, 76, 32])?;
            child(w!("STATIC"), w!("Activity"), label, 0, [18, 191, 70, 20])?;
            let transcript = child(
                w!("EDIT"),
                w!(""),
                WINDOW_STYLE((ES_READONLY | ES_AUTOHSCROLL) as u32),
                0,
                [92, 191, 436, 20],
            )?;
            let output = child(
                w!("EDIT"),
                w!("Ready"),
                WS_BORDER
                    | WS_VSCROLL
                    | WS_TABSTOP
                    | WINDOW_STYLE((ES_READONLY | ES_MULTILINE | ES_AUTOVSCROLL) as u32),
                0,
                [18, 214, 510, 155],
            )?;
            // The system yellow border remains visible around the shared screen.
            let _ = SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
            let _ = EnableWindow(stop, false);
            let _ = EnableWindow(mute, false);
            let _ = ShowWindow(window, SW_SHOW);
            let _ = SetFocus(Some(prompt));
            Ok(Self {
                window,
                prompt,
                target,
                run,
                act,
                stop,
                live,
                mute,
                transcript,
                output,
            })
        }
    }

    fn set_busy(&self, busy: bool, live: bool) {
        // SAFETY: these controls belong to this thread.
        unsafe {
            let _ = EnableWindow(self.run, !busy || live);
            let _ = EnableWindow(self.act, !busy);
            let _ = EnableWindow(self.live, !busy);
            let _ = EnableWindow(self.stop, busy);
            let _ = EnableWindow(self.target, !busy);
            let _ = EnableWindow(self.mute, live);
            let _ = SetWindowTextW(self.run, if live { w!("Send text") } else { w!("Preview") });
            let _ = SetWindowTextW(self.mute, w!("Mute mic"));
        }
    }

    fn clear(&self) {
        // SAFETY: these controls belong to this thread.
        let _ = unsafe { SetWindowTextW(self.output, w!("")) };
    }

    fn browser_request<'a>(&self, text: &'a str) -> Option<BrowserRequest<'a>> {
        if !read(self.target).trim().is_empty() {
            return None;
        }
        browser::request(text)
    }

    fn update_ready_action(&self) {
        let label = match self.browser_request(&read(self.prompt)) {
            Some(BrowserRequest::Site(_)) => w!("Open website"),
            Some(BrowserRequest::Search(_)) => w!("Search web"),
            None => w!("Preview"),
        };
        // SAFETY: this button belongs to the UI thread.
        let _ = unsafe { SetWindowTextW(self.run, label) };
    }

    fn open_browser(&self, request: BrowserRequest<'_>) {
        let url = wide(&request.url());
        // SAFETY: the UI thread supplies a valid owner and a known HTTPS URL
        // for the duration of the Shell call. Balance COM on success.
        let result = unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
                .ok()
                .map(|()| {
                    let result = ShellExecuteW(
                        Some(self.window),
                        w!("open"),
                        PCWSTR(url.as_ptr()),
                        None,
                        None,
                        SW_SHOWNORMAL,
                    );
                    CoUninitialize();
                    result.0 as isize
                })
        };
        match result {
            Ok(code) if code > 32 => self.append(match request {
                BrowserRequest::Site(_) => "Website sent to your default browser.",
                BrowserRequest::Search(_) => "DuckDuckGo search sent to your default browser.",
            }),
            Ok(code) => self.append(&format!("Windows couldn't open your default browser (code {code}).")),
            Err(e) => self.append(&format!("Windows couldn't start the browser: {e}")),
        }
    }

    fn append(&self, line: &str) {
        let mut activity = read(self.output);
        if !activity.is_empty() {
            activity.push_str("\r\n");
        }
        activity.push_str(&line.replace('\n', "\r\n"));
        let text = wide(&activity);
        // SAFETY: synchronous messages on this thread's edit control.
        unsafe {
            let _ = SetWindowTextW(self.output, PCWSTR(text.as_ptr()));
            let end = text.len() - 1;
            SendMessageW(self.output, EM_SETSEL, Some(WPARAM(end)), Some(LPARAM(end as isize)));
            SendMessageW(self.output, EM_SCROLLCARET, None, None);
        }
    }

    fn request(&self, action: usize) -> Result<Args, String> {
        let mut args = Vec::new();
        if action != LIVE {
            args.extend(["--text".into(), read(self.prompt).trim().into()]);
        }
        let target = read(self.target);
        let target = target.trim();
        if !target.is_empty() {
            args.extend(["--private".into(), target.into()]);
        }
        if action == ACT || (action == LIVE && !target.is_empty()) {
            args.extend(["--mode".into(), "background".into()]);
        }
        parse_args(&args)
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().filter(|&c| c != 0).chain(Some(0)).collect()
}

fn read(hwnd: HWND) -> String {
    // SAFETY: child of this window on the same thread.
    unsafe {
        let mut text = vec![0; (GetWindowTextLengthW(hwnd).max(0) + 1) as usize];
        let n = GetWindowTextW(hwnd, &mut text).max(0) as usize;
        String::from_utf16_lossy(&text[..n])
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: the messages target this same thread and contain only button
    // IDs. The event loop handles them after the callback returns.
    unsafe {
        match msg {
            WM_COMMAND if matches!(wp.0, RUN | ACT | LIVE | STOP | MUTE) => {
                let _ = PostMessageW(Some(hwnd), ACTION, wp, LPARAM(0));
                LRESULT(0)
            }
            WM_COMMAND if matches!(wp.0 & 0xffff, PROMPT | TARGET) && wp.0 >> 16 == EN_CHANGE as usize => {
                let _ = PostMessageW(Some(hwnd), ACTION, WPARAM(INPUT_CHANGED), LPARAM(0));
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = PostMessageW(Some(hwnd), ACTION, WPARAM(CLOSE), LPARAM(0));
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn run() -> windows::core::Result<()> {
    let ui = Controls::create()?;
    let (requests, next) = channel();
    let (updates, messages) = channel();
    let updates = Updates {
        channel: updates,
        window: ui.window.0 as usize,
    };
    let worker = std::thread::spawn(move || {
        if let Err(e) = worker(next, updates.clone()) {
            let _ = updates.send(Update::Done(Err(e)));
        }
    });
    let mut current: Option<ActiveRun> = None;
    let mut closing = false;

    // SAFETY: UI operations stay on the owning thread. The worker sends
    // values through channels and never calls into a window procedure.
    unsafe {
        let hotkey = RegisterHotKey(
            Some(ui.window),
            1,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            VK_SPACE.0.into(),
        );
        if hotkey.is_ok() {
            ui.append("Ctrl+Alt+Space opens Freefall. Press Esc twice or select Stop to cancel a task.");
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.hwnd == ui.prompt && msg.message == WM_KEYDOWN && msg.wParam.0 == usize::from(VK_RETURN.0) {
                let _ = PostMessageW(Some(ui.window), ACTION, WPARAM(RUN), LPARAM(0));
                continue;
            }
            if msg.hwnd == ui.window {
                match (msg.message, msg.wParam.0) {
                    (WM_HOTKEY, 1) => {
                        let _ = ShowWindow(ui.window, SW_RESTORE);
                        let _ = SetForegroundWindow(ui.window);
                        let _ = SetFocus(Some(ui.prompt));
                        continue;
                    }
                    (ACTION, STOP | CLOSE) => {
                        closing |= msg.wParam.0 == CLOSE;
                        if let Some(active) = &current {
                            active.cancelled.store(true, Ordering::Release);
                            ui.append("Stopping…");
                        } else if closing {
                            break;
                        }
                        continue;
                    }
                    (ACTION, RUN | MUTE) if current.is_some() => {
                        if let Some(active) = current.as_ref()
                            && !active.cancelled.load(Ordering::Acquire)
                            && let Some(voice) = &active.voice
                        {
                            if msg.wParam.0 == MUTE {
                                let muted = !voice.muted.fetch_xor(true, Ordering::AcqRel);
                                let _ = SetWindowTextW(ui.mute, if muted { w!("Unmute mic") } else { w!("Mute mic") });
                            } else {
                                let prompt = read(ui.prompt);
                                let text = prompt.trim();
                                if !text.is_empty() {
                                    if voice.prompts.try_send(text.into()).is_ok() {
                                        let _ = SetWindowTextW(ui.prompt, w!(""));
                                        ui.append(&format!("You (typed): {text}"));
                                    } else {
                                        ui.append("Couldn't queue the follow-up. Try again in a moment.");
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    (ACTION, INPUT_CHANGED) => {
                        if current.is_none() {
                            ui.update_ready_action();
                        }
                        continue;
                    }
                    (ACTION, action @ (RUN | ACT | LIVE)) if current.is_none() => {
                        ui.clear();
                        if action == RUN
                            && let Some(request) = ui.browser_request(&read(ui.prompt))
                        {
                            ui.open_browser(request);
                            continue;
                        }
                        match ui.request(action) {
                            Ok(args) => {
                                let cancelled = Arc::new(AtomicBool::new(false));
                                let (live, voice) = if action == LIVE {
                                    let (sender, prompts) = sync_channel(4);
                                    let muted = Arc::new(AtomicBool::new(false));
                                    (
                                        Some(LiveVoice {
                                            prompts,
                                            muted: muted.clone(),
                                        }),
                                        Some(VoiceControls { prompts: sender, muted }),
                                    )
                                } else {
                                    (None, None)
                                };
                                if requests
                                    .send(Request {
                                        args,
                                        live,
                                        cancelled: cancelled.clone(),
                                    })
                                    .is_ok()
                                {
                                    current = Some(ActiveRun { cancelled, voice });
                                    ui.set_busy(true, action == LIVE);
                                    ui.append(if action == LIVE {
                                        "Connecting Live voice…"
                                    } else {
                                        "Working…"
                                    });
                                } else {
                                    ui.append("The Freefall worker stopped. Close and reopen Freefall.");
                                }
                            }
                            Err(e) => ui.append(&e),
                        }
                        continue;
                    }
                    (WORKER_UPDATE, _) => {
                        while let Ok(update) = messages.try_recv() {
                            match update {
                                Update::Line(line) => ui.append(&line),
                                Update::TranscriptPreview(text) => {
                                    let text = wide(text.as_deref().unwrap_or_default());
                                    let _ = SetWindowTextW(ui.transcript, PCWSTR(text.as_ptr()));
                                }
                                Update::Consent(text, reply) => {
                                    let text = wide(&text);
                                    let yes = current
                                        .as_ref()
                                        .is_some_and(|active| !active.cancelled.load(Ordering::Acquire))
                                        && MessageBoxW(
                                            Some(ui.window),
                                            PCWSTR(text.as_ptr()),
                                            w!("Allow sharing?"),
                                            MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                                        ) == IDYES;
                                    let _ = reply.send(yes);
                                }
                                Update::Done(result) => {
                                    let _ = SetWindowTextW(ui.transcript, w!(""));
                                    current = None;
                                    ui.set_busy(false, false);
                                    ui.update_ready_action();
                                    if let Err(e) = result {
                                        ui.append(&e);
                                    }
                                }
                            }
                        }
                        if closing && current.is_none() {
                            break;
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            if !IsDialogMessageW(ui.window, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if hotkey.is_ok() {
            let _ = UnregisterHotKey(Some(ui.window), 1);
        }
    }
    if let Some(active) = current {
        active.cancelled.store(true, Ordering::Release);
    }
    // Drop queued prompts before joining: the worker may be waiting for an answer.
    drop(messages);
    drop(requests);
    let _ = worker.join();
    // SAFETY: destroyed on the thread that created it, after the last wakeup.
    let _ = unsafe { DestroyWindow(ui.window) };
    Ok(())
}

pub fn main() {
    if let Err(e) = run() {
        let message = wide(&format!("Freefall could not open: {e}"));
        // SAFETY: null owner and a valid string for the duration of the call.
        unsafe { MessageBoxW(None, PCWSTR(message.as_ptr()), w!("Freefall"), MB_OK | MB_ICONERROR) };
    }
}

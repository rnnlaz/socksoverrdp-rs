use std::ffi::OsStr;
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::slice;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::debug;
use tracing::warn;
use windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS;
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Foundation::GlobalFree;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::Foundation::LRESULT;
use windows::Win32::Foundation::WPARAM;
use windows::Win32::System::DataExchange::AddClipboardFormatListener;
use windows::Win32::System::DataExchange::CloseClipboard;
use windows::Win32::System::DataExchange::EmptyClipboard;
use windows::Win32::System::DataExchange::GetClipboardData;
use windows::Win32::System::DataExchange::IsClipboardFormatAvailable;
use windows::Win32::System::DataExchange::OpenClipboard;
use windows::Win32::System::DataExchange::RemoveClipboardFormatListener;
use windows::Win32::System::DataExchange::SetClipboardData;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::GMEM_MOVEABLE;
use windows::Win32::System::Memory::GlobalAlloc;
use windows::Win32::System::Memory::GlobalLock;
use windows::Win32::System::Memory::GlobalSize;
use windows::Win32::System::Memory::GlobalUnlock;
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::WindowsAndMessaging::CreateWindowExW;
use windows::Win32::UI::WindowsAndMessaging::DefWindowProcW;
use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
use windows::Win32::UI::WindowsAndMessaging::DispatchMessageW;
use windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA;
use windows::Win32::UI::WindowsAndMessaging::GetMessageW;
use windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW;
use windows::Win32::UI::WindowsAndMessaging::HWND_MESSAGE;
use windows::Win32::UI::WindowsAndMessaging::MSG;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::Win32::UI::WindowsAndMessaging::PostQuitMessage;
use windows::Win32::UI::WindowsAndMessaging::RegisterClassExW;
use windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW;
use windows::Win32::UI::WindowsAndMessaging::TranslateMessage;
use windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE;
use windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE;
use windows::Win32::UI::WindowsAndMessaging::WM_APP;
use windows::Win32::UI::WindowsAndMessaging::WM_CLIPBOARDUPDATE;
use windows::Win32::UI::WindowsAndMessaging::WNDCLASSEXW;
use windows::core::PCWSTR;

use crate::ClipboardDecoder;
use crate::ClipboardItem;
use crate::EchoGuard;

const WINDOW_CLASS_NAME: &str = "SocksOverRdpClipboardSink";
const WM_APP_SET_CLIPBOARD: u32 = WM_APP + 1;
const WM_APP_QUIT: u32 = WM_APP + 2;
const CLIPBOARD_RETRIES: usize = 5;
const CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(15);

struct WindowState {
    outbound: mpsc::Sender<Bytes>,
    pending_write: Arc<Mutex<Option<String>>>,
    echo: EchoGuard,
}

/// Ensures the hidden clipboard window thread exits even if the async task is aborted or dropped.
struct WindowQuitGuard(usize);

impl WindowQuitGuard {
    fn post(&self, msg: u32) {
        let hwnd = HWND(self.0 as *mut std::ffi::c_void);
        unsafe {
            let _ = PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0));
        }
    }
}

impl Drop for WindowQuitGuard {
    fn drop(&mut self) {
        self.post(WM_APP_QUIT);
    }
}

/// Spawns bidirectional Windows clipboard synchronization over the mux control stream.
pub fn spawn_sync(
    mut inbound: mpsc::Receiver<Bytes>,
    outbound: mpsc::Sender<Bytes>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let pending_write = Arc::new(Mutex::new(None::<String>));
    let pending_for_thread = Arc::clone(&pending_write);
    let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Option<usize>>(1);

    let thread_res = thread::Builder::new()
        .name("rdp-clipboard".to_owned())
        .spawn(move || {
            run_clipboard_thread(outbound, pending_for_thread, ready_tx);
        });

    if let Err(err) = thread_res {
        warn!(error = %err, "failed to spawn clipboard listener thread");
        return tokio::spawn(async {});
    }

    tokio::spawn(async move {
        let hwnd_raw = match tokio::task::spawn_blocking(move || ready_rx.recv()).await {
            Ok(Ok(Some(raw))) => raw,
            _ => {
                warn!("clipboard listener window failed to initialize");
                return;
            }
        };
        let guard = WindowQuitGuard(hwnd_raw);
        let mut decoder = ClipboardDecoder::new();

        loop {
            let chunk = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown) => break,
                maybe = inbound.recv() => match maybe {
                    Some(data) => data,
                    None => break,
                },
            };

            if chunk.is_empty() {
                continue;
            }

            decoder.push(&chunk);
            loop {
                match decoder.next_item() {
                    Ok(Some(ClipboardItem::Text(text))) => {
                        if let Ok(mut slot) = pending_write.lock() {
                            *slot = Some(text);
                        }
                        guard.post(WM_APP_SET_CLIPBOARD);
                    }
                    Ok(None) => break,
                    Err(err) => {
                        warn!(error = %err, "clipboard protocol decode error; stopping sync");
                        return;
                    }
                }
            }
        }
    })
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn run_clipboard_thread(
    outbound: mpsc::Sender<Bytes>,
    pending_write: Arc<Mutex<Option<String>>>,
    ready_tx: std_mpsc::SyncSender<Option<usize>>,
) {
    let class_name = to_wide_null(WINDOW_CLASS_NAME);
    let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or(HMODULE(ptr::null_mut()));

    let wc = WNDCLASSEXW {
        cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(clipboard_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };

    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 && unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS {
        warn!("RegisterClassExW failed for clipboard window");
        let _ = ready_tx.send(None);
        return;
    }

    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        )
    } {
        Ok(hwnd) => hwnd,
        Err(err) => {
            warn!(error = %err, "CreateWindowExW failed for clipboard window");
            let _ = ready_tx.send(None);
            return;
        }
    };

    let mut state = Box::new(WindowState {
        outbound,
        pending_write,
        echo: EchoGuard::new(),
    });
    // Seed echo guard with current clipboard text so startup does not re-broadcast stale text.
    if let Some(current) = read_clipboard_text(hwnd) {
        let _ = state.echo.accept_local(&current);
    }

    let state_ptr = Box::into_raw(state);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    if let Err(err) = unsafe { AddClipboardFormatListener(hwnd) } {
        warn!(error = %err, "AddClipboardFormatListener failed");
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
            drop(Box::from_raw(state_ptr));
        }
        let _ = ready_tx.send(None);
        return;
    }

    let _ = ready_tx.send(Some(hwnd.0 as usize));

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(state_ptr));
    }
}

unsafe extern "system" fn clipboard_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowState;
    if !state_ptr.is_null() {
        let state = unsafe { &mut *state_ptr };
        match msg {
            WM_CLIPBOARDUPDATE => {
                handle_local_update(hwnd, state);
                return LRESULT(0);
            }
            WM_APP_SET_CLIPBOARD => {
                handle_remote_write(hwnd, state);
                return LRESULT(0);
            }
            WM_APP_QUIT => {
                unsafe {
                    let _ = RemoveClipboardFormatListener(hwnd);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    let _ = DestroyWindow(hwnd);
                    PostQuitMessage(0);
                }
                return LRESULT(0);
            }
            _ => {}
        }
    }

    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn handle_local_update(hwnd: HWND, state: &mut WindowState) {
    let Some(text) = read_clipboard_text(hwnd) else {
        return;
    };
    if !state.echo.accept_local(&text) {
        return;
    }

    let encoded = match ClipboardItem::Text(text).encode() {
        Ok(bytes) => bytes,
        Err(err) => {
            debug!(error = %err, "skipping local clipboard text");
            return;
        }
    };

    if state.outbound.try_send(encoded).is_err() {
        debug!("clipboard outbound queue full or closed; dropping update");
    }
}

fn handle_remote_write(hwnd: HWND, state: &mut WindowState) {
    let text = match state.pending_write.lock() {
        Ok(mut slot) => slot.take(),
        Err(_) => None,
    };
    let Some(text) = text else {
        return;
    };
    if !state.echo.accept_remote(&text) {
        return;
    }

    if !write_clipboard_text(hwnd, &text) {
        state.echo.clear();
        warn!("failed to write remote clipboard text");
    }
}

fn open_clipboard_with_retry(hwnd: HWND) -> bool {
    for attempt in 0..CLIPBOARD_RETRIES {
        if unsafe { OpenClipboard(Some(hwnd)) }.is_ok() {
            return true;
        }
        if attempt + 1 < CLIPBOARD_RETRIES {
            thread::sleep(CLIPBOARD_RETRY_DELAY);
        }
    }
    false
}

fn read_clipboard_text(hwnd: HWND) -> Option<String> {
    if unsafe { IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0)) }.is_err() {
        return None;
    }
    if !open_clipboard_with_retry(hwnd) {
        return None;
    }

    let result = (|| {
        let handle = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT.0)) }.ok()?;
        let hglobal = HGLOBAL(handle.0);
        let byte_len = unsafe { GlobalSize(hglobal) };
        if byte_len < 2 {
            return Some(String::new());
        }

        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            return None;
        }

        let u16_len = byte_len / 2;
        let slice = unsafe { slice::from_raw_parts(ptr.cast::<u16>(), u16_len) };
        let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..nul_pos]);

        unsafe {
            let _ = GlobalUnlock(hglobal);
        }
        Some(text)
    })();

    unsafe {
        let _ = CloseClipboard();
    }
    result
}

fn write_clipboard_text(hwnd: HWND, text: &str) -> bool {
    let wide = to_wide_null(text);
    let byte_len = wide.len() * mem::size_of::<u16>();

    if !open_clipboard_with_retry(hwnd) {
        return false;
    }

    let ok = (|| {
        if unsafe { EmptyClipboard() }.is_err() {
            return false;
        }

        let Ok(hglobal) = (unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }) else {
            return false;
        };

        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return false;
        }

        unsafe {
            ptr::copy_nonoverlapping(wide.as_ptr(), ptr.cast::<u16>(), wide.len());
            let _ = GlobalUnlock(hglobal);
        }

        // On success, the system owns `hglobal`; only free it on failure.
        if unsafe { SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(hglobal.0))) }
            .is_err()
        {
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return false;
        }

        true
    })();

    unsafe {
        let _ = CloseClipboard();
    }
    ok
}

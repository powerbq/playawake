//! Windows: уровень сигнала на всех активных выходах через WASAPI (IAudioMeterInformation),
//! запрет гашения — SetThreadExecutionState(ES_DISPLAY_REQUIRED).
//! Флаг привязан к потоку и снимается сам при завершении процесса.
//!
//! Значок в трее — Shell_NotifyIcon на скрытом окне. Весь UI и опрос звука живут
//! в одном потоке (цикл сообщений + WM_TIMER), поэтому запрет гашения держится
//! на том же потоке, что и окно.

use std::iter::once;
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{eRender, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetWindowLongPtrW, LoadIconW, PostMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, TrackPopupMenu, GetMessageW,
    TranslateMessage, GWLP_USERDATA, HWND_MESSAGE, IDI_APPLICATION, MF_CHECKED,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_RIGHTBUTTON, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONUP, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
};

use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

use crate::{Control, Keeper, POLL};

/// Сообщение обратного вызова значка в трее.
const WM_TRAYICON: u32 = WM_APP + 1;
const TIMER_ID: usize = 1;
const ID_PAUSE: usize = 1;
const ID_QUIT: usize = 2;

/// Состояние, живущее за указателем в GWLP_USERDATA окна.
struct State {
    control: Arc<Control>,
    keeper: Keeper<Inhibitor>,
    nid: NOTIFYICONDATAW,
}

pub fn run(grace: Duration, control: Arc<Control>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        let hinstance = HINSTANCE(GetModuleHandleW(None).expect("GetModuleHandleW").0);
        // Буферы имён должны жить, пока класс зарегистрирован, — до конца run().
        let class_buf = to_wide("playawake-tray");
        let title_buf = to_wide("playawake");
        let class_name = PCWSTR(class_buf.as_ptr());
        let icon = LoadIconW(None, IDI_APPLICATION).expect("LoadIconW");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: class_name,
            hIcon: icon,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            panic!("RegisterClassW failed");
        }

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            PCWSTR(title_buf.as_ptr()),
            WINDOW_STYLE(0),
            0, 0, 0, 0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            None,
        )
        .expect("CreateWindowExW");

        // Значок в трее.
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAYICON,
            hIcon: icon,
            ..Default::default()
        };
        write_tip(&mut nid.szTip, "playawake — простой");
        if Shell_NotifyIconW(NIM_ADD, &nid).ok().is_err() {
            panic!("Shell_NotifyIconW(NIM_ADD) failed");
        }

        let state = Box::new(State {
            keeper: Keeper::new(grace, Inhibitor, Arc::clone(&control)),
            control,
            nid,
        });
        // Указатель на состояние — в окно, чтобы его видел wndproc.
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);

        let _ = SetTimer(Some(hwnd), TIMER_ID, POLL.as_millis() as u32, None);

        // Цикл сообщений.
        let mut msg = MSG::default();
        loop {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 == 0 || r.0 == -1 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Снять значок и запрет гашения.
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        if !ptr.is_null() {
            let state = Box::from_raw(ptr);
            let _ = Shell_NotifyIconW(NIM_DELETE, &state.nid);
        }
        SetThreadExecutionState(ES_CONTINUOUS);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = &mut *ptr;

        match msg {
            WM_TIMER => {
                let playing = any_playing();
                if state.keeper.tick(playing) {
                    refresh_tray(state);
                }
                LRESULT(0)
            }
            WM_TRAYICON => {
                let event = (lparam.0 as u32) & 0xFFFF;
                if event == WM_RBUTTONUP || event == WM_LBUTTONUP {
                    show_menu(hwnd, state);
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                match (wparam.0 & 0xFFFF) as usize {
                    ID_PAUSE => {
                        let paused = !state.control.paused.load(Relaxed);
                        state.control.paused.store(paused, Relaxed);
                        let playing = any_playing();
                        state.keeper.tick(playing);
                        refresh_tray(state);
                    }
                    ID_QUIT => {
                        state.control.quit.store(true, Relaxed);
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Показать контекстное меню значка.
unsafe fn show_menu(hwnd: HWND, state: &State) {
    let paused = state.control.paused.load(Relaxed);
    let active = state.control.active.load(Relaxed);
    let status = if paused {
        "playawake — на паузе"
    } else if active {
        "playawake — держит экран"
    } else {
        "playawake — простой"
    };

    let Ok(menu) = CreatePopupMenu() else { return };
    let status_w = to_wide(status);
    let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(status_w.as_ptr()));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let pause_w = to_wide("Пауза");
    let pause_flags = if paused { MF_STRING | MF_CHECKED } else { MF_STRING };
    let _ = AppendMenuW(menu, pause_flags, ID_PAUSE, PCWSTR(pause_w.as_ptr()));
    let quit_w = to_wide("Выход");
    let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, PCWSTR(quit_w.as_ptr()));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
    let _ = PostMessageW(Some(hwnd), 0, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

/// Обновить подсказку значка под текущее состояние.
unsafe fn refresh_tray(state: &mut State) {
    let paused = state.control.paused.load(Relaxed);
    let active = state.control.active.load(Relaxed);
    let tip = if paused {
        "playawake — на паузе"
    } else if active {
        "playawake — держит экран"
    } else {
        "playawake — простой"
    };
    write_tip(&mut state.nid.szTip, tip);
    let _ = Shell_NotifyIconW(NIM_MODIFY, &state.nid);
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(once(0)).collect()
}

/// Записать строку в фиксированный буфер подсказки (с усечением и нулём).
fn write_tip(buf: &mut [u16; 128], s: &str) {
    let mut i = 0;
    for u in s.encode_utf16().take(buf.len() - 1) {
        buf[i] = u;
        i += 1;
    }
    for b in &mut buf[i..] {
        *b = 0;
    }
}

/// Хотя бы на одном активном выходе пиковый уровень больше нуля.
/// Устройства перечисляются заново каждый раз: при выключении монитора
/// HDMI-выход пропадает и потом появляется снова.
fn any_playing() -> bool {
    unsafe {
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return false;
        };
        let Ok(col) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return false };
        (0..col.GetCount().unwrap_or(0)).filter_map(|i| col.Item(i).ok()).any(|dev| {
            dev.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None)
                .and_then(|m| m.GetPeakValue())
                .is_ok_and(|p| p > 0.0)
        })
    }
}

struct Inhibitor;

impl crate::Inhibit for Inhibitor {
    fn set(&mut self, on: bool) {
        let flags = if on { ES_CONTINUOUS | ES_DISPLAY_REQUIRED } else { ES_CONTINUOUS };
        unsafe {
            SetThreadExecutionState(flags);
        }
    }
}

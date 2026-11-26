//! Windows: уровень сигнала на всех активных выходах через WASAPI (IAudioMeterInformation),
//! запрет гашения — SetThreadExecutionState(ES_DISPLAY_REQUIRED).
//! Флаг привязан к потоку и снимается сам при завершении процесса.
//!
//! Значок в трее — Shell_NotifyIcon на скрытом окне. Весь UI и опрос звука живут
//! в одном потоке (цикл сообщений + WM_TIMER), поэтому запрет гашения держится
//! на том же потоке, что и окно.

use std::iter::once;
use std::time::Duration;

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HGDIOBJ};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{eRender, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetWindowLongPtrW, PostMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, TrackPopupMenu,
    GetMessageW, TranslateMessage, GWLP_USERDATA, HICON, HWND_MESSAGE, ICONINFO, MF_CHECKED,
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
    icon_active: HICON,
    icon_idle: HICON,
    icon_paused: HICON,
}

impl State {
    /// Значок под текущее состояние.
    fn icon(&self) -> HICON {
        if self.control.paused.load(Relaxed) {
            self.icon_paused
        } else if self.control.active.load(Relaxed) {
            self.icon_active
        } else {
            self.icon_idle
        }
    }
}

pub(crate) fn run(grace: Duration, control: Arc<Control>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        let hinstance = HINSTANCE(GetModuleHandleW(None).expect("GetModuleHandleW").0);
        // Буферы имён должны жить, пока класс зарегистрирован, — до конца run().
        let class_buf = to_wide("playawake-tray");
        let title_buf = to_wide("playawake");
        let class_name = PCWSTR(class_buf.as_ptr());

        // Значки состояния, нарисованные в коде (play / stop / pause).
        let icon_active = make_icon(Shape::Play, 0x2ECC71);
        let icon_idle = make_icon(Shape::Stop, 0x9AA0A6);
        let icon_paused = make_icon(Shape::Pause, 0xE0A030);

        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: class_name,
            hIcon: icon_idle,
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
            hIcon: icon_idle,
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
            icon_active,
            icon_idle,
            icon_paused,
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
            let _ = DestroyIcon(state.icon_active);
            let _ = DestroyIcon(state.icon_idle);
            let _ = DestroyIcon(state.icon_paused);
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
    state.nid.hIcon = state.icon();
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

#[derive(Clone, Copy)]
enum Shape {
    Play,
    Stop,
    Pause,
}

/// Поставить пиксель: цвет в рисунок и снять бит прозрачности в маске.
fn plot(color: &mut [u32; 256], mask: &mut [u8; 32], rgb: u32, x: usize, y: usize) {
    color[y * 16 + x] = rgb;
    mask[y * 2 + x / 8] &= !(1u8 << (7 - (x % 8)));
}

/// Нарисовать значок 16×16 (цветной рисунок + 1-битная маска прозрачности)
/// и собрать из него HICON. Цвет — 0x00RRGGBB.
unsafe fn make_icon(shape: Shape, rgb: u32) -> HICON {
    let mut color = [0u32; 256];
    let mut mask = [0xFFu8; 32]; // 1 = прозрачно; снимаем бит там, где рисуем

    match shape {
        Shape::Stop => {
            for y in 3..=12 {
                for x in 3..=12 {
                    plot(&mut color, &mut mask, rgb, x, y);
                }
            }
        }
        Shape::Pause => {
            for y in 3..=12 {
                for x in 4..=6 {
                    plot(&mut color, &mut mask, rgb, x, y);
                }
                for x in 9..=11 {
                    plot(&mut color, &mut mask, rgb, x, y);
                }
            }
        }
        Shape::Play => {
            for y in 3..=12 {
                let d = (y as f32 - 7.5).abs();
                let xr = 4 + ((1.0 - d / 4.5) * 8.0).round() as usize;
                for x in 4..=xr {
                    plot(&mut color, &mut mask, rgb, x, y);
                }
            }
        }
    }

    let color_bmp = CreateBitmap(16, 16, 1, 32, Some(color.as_ptr().cast()));
    let mask_bmp = CreateBitmap(16, 16, 1, 1, Some(mask.as_ptr().cast()));
    let info = ICONINFO {
        fIcon: BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let icon = CreateIconIndirect(&info).expect("CreateIconIndirect");
    let _ = DeleteObject(HGDIOBJ(color_bmp.0));
    let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
    icon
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

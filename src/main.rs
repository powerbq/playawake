//! playawake — пока запущено, не даёт экрану погаснуть, если где-либо
//! что-либо играет (и ещё GRACE секунд после того, как звук затих).
//!
//! Использование:  playawake [GRACE_СЕК]      (по умолчанию 60)
//! Значок в трее показывает состояние; меню — пауза и выход.
//! Запрет гашения снимается сам при завершении процесса.

// В release-сборке под Windows не открывать окно консоли.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(windows, path = "windows.rs")]
mod platform;

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Как часто пересчитывать состояние.
const POLL: Duration = Duration::from_secs(5);

/// State shared between the audio-watching loop and the tray thread.
#[derive(Default)]
struct Control {
    /// User paused the keeper from the tray menu.
    paused: AtomicBool,
    /// The inhibitor is currently engaged (drives the tray icon).
    active: AtomicBool,
}

trait Inhibit {
    fn set(&mut self, on: bool);
}

/// Общая логика: держим запрет, пока играет и ещё `grace` после тишины.
struct Keeper<I: Inhibit> {
    grace: Duration,
    last_playing: Option<Instant>,
    on: bool,
    inhibitor: I,
    control: Arc<Control>,
}

impl<I: Inhibit> Keeper<I> {
    fn new(grace: Duration, inhibitor: I, control: Arc<Control>) -> Self {
        Self { grace, last_playing: None, on: false, inhibitor, control }
    }

    /// Recompute the inhibit state. Returns `true` if it changed.
    fn tick(&mut self, playing: bool) -> bool {
        if playing {
            self.last_playing = Some(Instant::now());
        }
        let want = !self.control.paused.load(Relaxed)
            && self.last_playing.is_some_and(|t| t.elapsed() < self.grace);
        if want != self.on {
            self.inhibitor.set(want);
            self.on = want;
            self.control.active.store(want, Relaxed);
            true
        } else {
            false
        }
    }
}

fn main() {
    let grace = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(60));
    let control = Arc::new(Control::default());
    platform::run(grace, control);
}

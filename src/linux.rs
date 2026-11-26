//! Linux: события PipeWire (нативный API) + org.freedesktop.ScreenSaver.Inhibit по D-Bus.
//! «Играет» = хотя бы один поток воспроизведения (media.class = Stream/Output/Audio)
//! в состоянии Running. Поток на паузе в PipeWire уходит в Idle/Suspended и не считается.
//!
//! Значок в трее (StatusNotifierItem через ksni, его понимает KDE) живёт в отдельном
//! потоке; с циклом PipeWire он общается через Arc<Control> и pw::channel.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::Duration;

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};
use pipewire as pw;
use pw::channel::Sender;
use pw::node::{Node, NodeListener, NodeState};
use pw::types::ObjectType;
use zbus::blocking::Connection;

use crate::{Control, Keeper, POLL};

/// id узла -> (прокси, слушатель, играет ли)
type Streams = HashMap<u32, (Node, NodeListener, Rc<RefCell<bool>>)>;

/// Команды из потока трея в цикл PipeWire.
enum Cmd {
    /// Применить изменения немедленно (пауза переключена).
    Apply,
    /// Завершить работу.
    Quit,
}

/// Значок в трее. Состояние читается из общего Control, действия идут обратно
/// через атомики и канал к циклу PipeWire.
struct AwakeTray {
    control: Arc<Control>,
    tx: Sender<Cmd>,
}

impl ksni::Tray for AwakeTray {
    fn id(&self) -> String {
        env!("CARGO_PKG_NAME").into()
    }

    fn title(&self) -> String {
        "playawake".into()
    }

    fn icon_name(&self) -> String {
        if self.control.paused.load(Relaxed) {
            "media-playback-pause".into()
        } else if self.control.active.load(Relaxed) {
            "media-playback-start".into()
        } else {
            "media-playback-stop".into()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let paused = self.control.paused.load(Relaxed);
        let active = self.control.active.load(Relaxed);
        let status = if paused {
            "на паузе"
        } else if active {
            "держит экран"
        } else {
            "простой"
        };
        vec![
            StandardItem {
                label: format!("playawake — {status}"),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            CheckmarkItem {
                label: "Пауза".into(),
                checked: paused,
                activate: Box::new(|t: &mut Self| {
                    let paused = !t.control.paused.load(Relaxed);
                    t.control.paused.store(paused, Relaxed);
                    let _ = t.tx.send(Cmd::Apply);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Выход".into(),
                activate: Box::new(|t: &mut Self| {
                    t.control.quit.store(true, Relaxed);
                    let _ = t.tx.send(Cmd::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Пересчитать состояние запрета и, если оно изменилось, обновить значок.
fn recompute(streams: &Rc<RefCell<Streams>>, keeper: &RefCell<Keeper<Inhibitor>>, tray: &Handle<AwakeTray>) {
    let playing = streams.borrow().values().any(|(_, _, r)| *r.borrow());
    if keeper.borrow_mut().tick(playing) {
        tray.update(|_| {});
    }
}

pub fn run(grace: Duration, control: Arc<Control>) {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None).expect("PipeWire: main loop");
    let context = pw::context::ContextRc::new(&main_loop, None).expect("PipeWire: context");
    let core = context.connect_rc(None).expect("PipeWire: не удалось подключиться к демону");
    let registry = core.get_registry_rc().expect("PipeWire: registry");

    let (tx, rx) = pw::channel::channel::<Cmd>();

    let tray = Rc::new(
        AwakeTray { control: control.clone(), tx }
            .spawn()
            .expect("не удалось создать значок в трее"),
    );

    let streams: Rc<RefCell<Streams>> = Rc::default();

    let registry_weak = registry.downgrade();
    let streams_add = streams.clone();
    let streams_del = streams.clone();
    let _reg_listener = registry
        .add_listener_local()
        .global(move |obj| {
            if obj.type_ != ObjectType::Node {
                return;
            }
            let is_playback = obj
                .props
                .and_then(|p| p.get("media.class"))
                .is_some_and(|c| c == "Stream/Output/Audio");
            let Some(registry) = registry_weak.upgrade() else { return };
            if !is_playback {
                return;
            }
            let Ok(node) = registry.bind::<Node, _>(obj) else { return };
            let running = Rc::new(RefCell::new(false));
            let r = running.clone();
            let listener = node
                .add_listener_local()
                .info(move |info| *r.borrow_mut() = matches!(info.state(), NodeState::Running))
                .register();
            streams_add.borrow_mut().insert(obj.id, (node, listener, running));
        })
        .global_remove(move |id| {
            streams_del.borrow_mut().remove(&id);
        })
        .register();

    let keeper = Rc::new(RefCell::new(Keeper::new(grace, Inhibitor::new(), control)));

    let timer = {
        let (streams, keeper, tray) = (streams.clone(), keeper.clone(), tray.clone());
        main_loop.loop_().add_timer(move |_| recompute(&streams, &keeper, &tray))
    };
    timer.update_timer(Some(Duration::from_secs(1)), Some(POLL));

    let main_loop_quit = main_loop.clone();
    let _recv = rx.attach(main_loop.loop_(), move |cmd| match cmd {
        Cmd::Apply => recompute(&streams, &keeper, &tray),
        Cmd::Quit => main_loop_quit.quit(),
    });

    main_loop.run();
}

/// Запрет гашения через org.freedesktop.ScreenSaver (его учитывает KDE PowerDevil).
/// Если процесс завершится, D-Bus-соединение закроется и запрет снимется сам.
pub struct Inhibitor {
    conn: Connection,
    cookie: Option<u32>,
}

const DEST: &str = "org.freedesktop.ScreenSaver";
const PATH: &str = "/org/freedesktop/ScreenSaver";

impl Inhibitor {
    fn new() -> Self {
        let conn = Connection::session().expect("не удалось подключиться к сессионной шине D-Bus");
        Self { conn, cookie: None }
    }
}

impl crate::Inhibit for Inhibitor {
    fn set(&mut self, on: bool) {
        match (on, self.cookie) {
            (true, None) => {
                let reply = self.conn.call_method(
                    Some(DEST), PATH, Some(DEST), "Inhibit",
                    &("playawake", "Audio is playing"),
                );
                match reply.and_then(|m| m.body().deserialize::<u32>()) {
                    Ok(c) => self.cookie = Some(c),
                    Err(e) => eprintln!("Inhibit failed: {e}"),
                }
            }
            (false, Some(c)) => {
                if let Err(e) = self.conn.call_method(Some(DEST), PATH, Some(DEST), "UnInhibit", &(c,)) {
                    eprintln!("UnInhibit failed: {e}");
                }
                self.cookie = None;
            }
            _ => {}
        }
    }
}

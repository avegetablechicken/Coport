//! Menu bar (macOS) / notification area (Windows) / StatusNotifierItem (Linux).
//!
//! A left click toggles the panel; the context menu (right click, or any
//! click on GNOME) only offers the essentials. The lighthouse's lens turns
//! half a circle when a model call reaches its upstream, its light in the
//! app's color on the macOS menu bar. When an upstream refuses a request with
//! a client error other than rate limiting, its lamp pulses a red alarm.

use crate::{
    AppState,
    icon::{self, Status, Turn},
    panel,
    placement::Rect,
    proxy::Phase,
};
use coport::routing::Service;
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tauri::{
    AppHandle, Manager, Wry,
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent},
};

/// How long the lens takes for its half turn, and how many frames it shows.
const TURN: Duration = Duration::from_millis(2200);
const FRAMES: u32 = 66;

/// How long one pulse of the alarm takes, how many frames it shows, and how
/// many pulses the latest refusal plays.
const FLASH: Duration = Duration::from_millis(1000);
const FLASH_FRAMES: u32 = 30;
const FLASHES: u32 = 4;

/// What the tray currently shows, so updates only touch what changed.
#[derive(Clone, PartialEq)]
struct View {
    status: Status,
    headline: String,
    stats: String,
    running: bool,
    busy: bool,
}

pub struct Tray {
    native: MainThreadOnly<Native>,
    /// The last 30 minutes' requests and errors, as Home counts All traffic.
    traffic: Mutex<Option<String>>,
    /// Model calls sent upstream as of the last update.
    sent: AtomicU64,
    beacon: Mutex<Beacon>,
    /// Requests refused upstream as of the last update.
    refused: AtomicU64,
    alarm: Mutex<Alarm>,
}

/// The icon, its menu and what they show, which only the main thread
/// reaches. Native setters wait for the main thread, so a worker calling one
/// while holding `view` deadlocks against an update already running there.
struct Native {
    icon: TrayIcon,
    headline: MenuItem<Wry>,
    stats: MenuItem<Wry>,
    open: MenuItem<Wry>,
    toggle: MenuItem<Wry>,
    restart: MenuItem<Wry>,
    quit: MenuItem<Wry>,
    view: Mutex<Option<View>>,
    /// Whether an alarm frame is showing, which the turn's frames leave alone.
    alarming: AtomicBool,
}

use main_thread::{MainThread, MainThreadOnly, on_main_thread};
mod main_thread {
    use std::marker::PhantomData;
    use tauri::AppHandle;

    /// Proof that code runs on the main thread: only `on_main_thread` makes
    /// one, and it cannot leave that thread.
    pub struct MainThread(PhantomData<*const ()>);

    /// `T`, reached only with proof of the main thread.
    pub struct MainThreadOnly<T>(T);

    impl<T> MainThreadOnly<T> {
        pub fn new(value: T) -> Self {
            Self(value)
        }

        pub fn get(&self, _: &MainThread) -> &T {
            &self.0
        }
    }

    impl MainThreadOnly<super::Native> {
        /// The icon's on-screen rectangle, which any thread may read.
        pub fn rect(&self) -> tauri::Result<Option<tauri::Rect>> {
            self.0.icon.rect()
        }
    }

    /// Runs `f` on the main thread, with its proof; called on another
    /// thread, it only queues `f` there.
    pub fn on_main_thread(
        app: &AppHandle,
        f: impl FnOnce(&AppHandle, &MainThread) + Send + 'static,
    ) {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || f(&handle, &MainThread(PhantomData)));
    }
}

#[derive(Default)]
struct Beacon {
    playing: bool,
    /// The app of a call sent while a turn played, which turns once more.
    next: Option<Service>,
}

#[derive(Default)]
struct Alarm {
    playing: bool,
    /// Flashes left; a refusal while the alarm plays starts the count again.
    left: u32,
}

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    let item = |id: &str, enabled: bool| MenuItem::with_id(app, id, "", enabled, None::<&str>);
    let headline = item("headline", false)?;
    let stats = item("stats", false)?;
    let open = item("open", true)?;
    let toggle = item("toggle", true)?;
    let restart = item("restart", true)?;
    let quit = item("quit", true)?;
    let menu = Menu::with_items(
        app,
        &[
            &headline,
            &stats,
            &PredefinedMenuItem::separator(app)?,
            &open,
            &PredefinedMenuItem::separator(app)?,
            &toggle,
            &restart,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )?;
    let icon = TrayIconBuilder::with_id("main")
        .icon(image(Status::Stopped))
        .icon_as_template(cfg!(target_os = "macos"))
        .tooltip("Coport")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => {
                let anchor = app.state::<Tray>().rect();
                // Let GNOME's tray menu fade out before capturing the screen.
                #[cfg(target_os = "linux")]
                {
                    // The pointer is still on the menu, under the tray icon.
                    let anchor = anchor.or_else(|| panel::menu_anchor(app));
                    let handle = app.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        let app = handle.clone();
                        let _ = handle.run_on_main_thread(move || panel::show(&app, anchor));
                    });
                }
                #[cfg(not(target_os = "linux"))]
                panel::show(app, anchor);
            }
            "toggle" => {
                let state = app.state::<AppState>();
                let mut core = state.core.lock().unwrap();
                if core.controller.is_running() {
                    let _ = core.stop();
                } else {
                    let _ = core.start();
                }
            }
            "restart" => {
                let _ = app.state::<AppState>().core.lock().unwrap().start();
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                rect,
                position,
                ..
            } = event
            {
                let p = rect.position.to_physical::<f64>(1.0);
                let s = rect.size.to_physical::<f64>(1.0);
                let anchor = if s.width > 0.0 {
                    Rect {
                        x: p.x,
                        y: p.y,
                        w: s.width,
                        h: s.height,
                    }
                } else {
                    // Some StatusNotifierItem hosts report only the click point.
                    Rect {
                        x: position.x,
                        y: position.y,
                        w: 0.0,
                        h: 0.0,
                    }
                };
                panel::toggle(tray.app_handle(), Some(anchor));
            }
            #[cfg(all(target_os = "macos", tray_icon_attached_menu))]
            if let TrayIconEvent::Click {
                button: MouseButton::Right,
                button_state: MouseButtonState::Down,
                ..
            } = event
            {
                status_item::show_menu();
            }
        })
        .build(app)?;
    #[cfg(target_os = "macos")]
    {
        let anchor = |app: &AppHandle| app.try_state::<Tray>().and_then(|tray| tray.rect());
        let (press, begin, end) = (app.clone(), app.clone(), app.clone());
        status_item::install(
            &icon,
            status_item::Handlers {
                press: Box::new(move || panel::toggle(&press, anchor(&press))),
                begin: Box::new(move |clicked| panel::present(&begin, anchor(&begin), !clicked)),
                end: Box::new(move || panel::hide(&end)),
            },
        );
    }
    let (sent, refused) = {
        let state = app.state::<AppState>();
        let core = state.core.lock().unwrap();
        (core.logs.sent().count, core.logs.refused())
    };
    app.manage(Tray {
        native: MainThreadOnly::new(Native {
            icon,
            headline,
            stats,
            open,
            toggle,
            restart,
            quit,
            view: Mutex::new(None),
            alarming: AtomicBool::new(false),
        }),
        traffic: Mutex::new(None),
        sent: AtomicU64::new(sent),
        beacon: Mutex::default(),
        refused: AtomicU64::new(refused),
        alarm: Mutex::default(),
    });
    sync(app);
    Ok(())
}

impl Tray {
    fn native(&self, main: &MainThread) -> &Native {
        self.native.get(main)
    }

    /// The icon's on-screen rectangle, when the platform reports one.
    pub fn rect(&self) -> Option<Rect> {
        let r = self.native.rect().ok().flatten()?;
        let p = r.position.to_physical::<f64>(1.0);
        let s = r.size.to_physical::<f64>(1.0);
        Some(Rect {
            x: p.x,
            y: p.y,
            w: s.width,
            h: s.height,
        })
    }
}

/// Schedule the entire update on the main thread, the only one that reaches
/// the tray's native state.
pub fn sync(app: &AppHandle) {
    on_main_thread(app, sync_on_main_thread);
}

/// Counts the last 30 minutes of All traffic from the logs, as Home does,
/// without holding the shared state while reading. Returns whether the line
/// changed; `None` before the tray or the proxy is ready to count.
pub fn refresh_traffic(app: &AppHandle) -> Option<bool> {
    let tray = app.try_state::<Tray>()?;
    let path = {
        let state = app.try_state::<AppState>()?;
        let core = state.core.lock().unwrap();
        // Stopped, the line is not shown; nothing needs counting.
        describe(&core.controller.phase())
            .2
            .is_none()
            .then(|| core.logs.path())
    };
    let Some(path) = path else { return Some(false) };
    let traffic = coport_gui::traffic::read(
        &path,
        30,
        &Default::default(),
        coport_gui::traffic::TrafficScope::All,
        &Default::default(),
    )
    .ok()?;
    let line = traffic_line(traffic.stats.requests, traffic.stats.errors);
    let mut last = tray.traffic.lock().unwrap();
    let changed = last.as_deref() != Some(line.as_str());
    *last = Some(line);
    Some(changed)
}

fn traffic_line(requests: u64, errors: u64) -> String {
    format!("{requests} requests · {errors} errors")
}

/// Icon status, headline and, unless running, the line shown instead of stats.
/// Failed covers start and stop errors and lost daemon contact, so it claims
/// neither that the proxy never started nor that it stopped listening.
fn describe(phase: &Phase) -> (Status, String, Option<&'static str>) {
    match phase {
        Phase::Running { port, .. } => (
            Status::Running,
            format!("Running on 127.0.0.1:{port}"),
            None,
        ),
        Phase::Stopped => (
            Status::Stopped,
            "Proxy stopped".to_owned(),
            Some("Not listening"),
        ),
        Phase::Failed(_) => (
            Status::Failed,
            "Proxy status unavailable".to_owned(),
            Some("Open the panel for details"),
        ),
    }
}

/// Ends the status item's session after the panel was hidden some other way.
#[cfg(target_os = "macos")]
pub fn end_session(app: &AppHandle) {
    status_item::end_session(app);
}

/// Moves keyboard navigation of the menu bar from the open panel to the
/// neighbouring item.
#[cfg(target_os = "macos")]
pub fn navigate(app: &AppHandle, right: bool) {
    status_item::navigate(app, right);
}

/// Pushes proxy state to the icon, tooltip and menu on the main thread only.
fn sync_on_main_thread(app: &AppHandle, main: &MainThread) {
    let Some(tray) = app.try_state::<Tray>() else {
        return;
    };
    let (view, sent, refused) = {
        let state = app.state::<AppState>();
        let core = state.core.lock().unwrap();
        let phase = core.controller.phase();
        let (status, headline, idle) = describe(&phase);
        let stats = match idle {
            None => tray
                .traffic
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "Reading traffic…".into()),
            Some(idle) => idle.to_owned(),
        };
        let view = View {
            status,
            headline,
            stats,
            running: matches!(phase, Phase::Running { .. }),
            busy: core.controller.busy(),
        };
        (view, core.logs.sent(), core.logs.refused())
    };
    let native = tray.native(main);
    let mut last = native.view.lock().unwrap();
    let old = last.as_ref();
    if old.map(|v| v.status) != Some(view.status) {
        let _ = native.icon.set_icon(Some(image(view.status)));
        #[cfg(target_os = "macos")]
        let _ = native.icon.set_icon_as_template(true);
    }
    if old.map(|v| &v.headline) != Some(&view.headline) {
        let _ = native.headline.set_text(&view.headline);
        let _ = native
            .icon
            .set_tooltip(Some(format!("Coport — {}", view.headline)));
    }
    if old.map(|v| &v.stats) != Some(&view.stats) {
        let _ = native.stats.set_text(&view.stats);
    }
    let relabel = old.is_none();
    if relabel || old.map(|v| (v.running, v.busy)) != Some((view.running, view.busy)) {
        let _ = native.toggle.set_text(if view.running {
            "Stop Proxy"
        } else {
            "Start Proxy"
        });
        let _ = native.toggle.set_enabled(!view.busy);
        let _ = native.restart.set_enabled(view.running && !view.busy);
    }
    if relabel {
        let _ = native.open.set_text("Open Panel");
        let _ = native.restart.set_text("Restart Proxy");
        let _ = native.quit.set_text("Quit Coport");
    }
    let running = view.status == Status::Running;
    *last = Some(view);
    drop(last);
    if tray.sent.swap(sent.count, Ordering::Relaxed) < sent.count
        && running
        && let Some(service) = sent.latest
    {
        turn(app, &tray, service);
    }
    if tray.refused.swap(refused, Ordering::Relaxed) < refused && running {
        alarm(app, &tray);
    }
}

/// Flashes the alarm from a worker thread, as the turn plays. A refusal while
/// it flashes starts the count of flashes again.
fn alarm(app: &AppHandle, tray: &Tray) {
    {
        let mut alarm = tray.alarm.lock().unwrap();
        alarm.left = FLASHES;
        if alarm.playing {
            return;
        }
        alarm.playing = true;
    }
    let worker = app.clone();
    let spawned = std::thread::Builder::new()
        .name("tray-alarm".into())
        .spawn(move || {
            loop {
                {
                    let tray = worker.state::<Tray>();
                    let mut alarm = tray.alarm.lock().unwrap();
                    if alarm.left == 0 {
                        on_main_thread(&worker, |app, main| show_alarm(app, main, None));
                        alarm.playing = false;
                        return;
                    }
                    alarm.left -= 1;
                }
                flash(&worker);
            }
        });
    if spawned.is_err() {
        tray.alarm.lock().unwrap().playing = false;
    }
}

/// One flash, paced by the clock like a turn.
fn flash(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    let dark = menu_bar_is_dark(app);
    let start = Instant::now();
    for i in 1..=FLASH_FRAMES {
        let level = flash_level(i as f32 / FLASH_FRAMES as f32);
        #[cfg(target_os = "macos")]
        let frame = Image::new_owned(icon::alarm(44, level, dark), 44, 44);
        #[cfg(not(target_os = "macos"))]
        let frame = Image::new_owned(icon::alarm_badge(64, level), 64, 64);
        std::thread::sleep(
            (start + FLASH * i / FLASH_FRAMES).saturating_duration_since(Instant::now()),
        );
        on_main_thread(app, move |app, main| show_alarm(app, main, Some(frame)));
    }
}

/// How red the alarm is at `progress` through a pulse: it flares up quickly,
/// then fades out slowly, gone just before the next.
fn flash_level(progress: f32) -> f32 {
    let p = progress.clamp(0.0, 1.0);
    let step = |e0: f32, e1: f32| {
        let t = ((p - e0) / (e1 - e0)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    step(0.0, 0.16) * (1.0 - step(0.28, 0.98))
}

/// Shows a frame of the alarm while the proxy still runs, or with `None` the
/// icon for the current status once it is over.
fn show_alarm(app: &AppHandle, main: &MainThread, frame: Option<Image<'static>>) {
    let Some(tray) = app.try_state::<Tray>() else {
        return;
    };
    let native = tray.native(main);
    let view = native.view.lock().unwrap();
    let Some(status) = view.as_ref().map(|v| v.status) else {
        return;
    };
    match frame {
        Some(frame) if status == Status::Running => {
            native.alarming.store(true, Ordering::Relaxed);
            let _ = native.icon.set_icon_with_as_template(Some(frame), false);
        }
        Some(_) => {}
        None => {
            native.alarming.store(false, Ordering::Relaxed);
            let _ = native
                .icon
                .set_icon_with_as_template(Some(image(status)), cfg!(target_os = "macos"));
        }
    }
}

/// Plays the turn from a worker thread, which renders each frame and queues it
/// on the main thread. Calls sent while it plays add one more turn, in the
/// color of the latest.
fn turn(app: &AppHandle, tray: &Tray, service: Service) {
    {
        let mut beacon = tray.beacon.lock().unwrap();
        if beacon.playing {
            beacon.next = Some(service);
            return;
        }
        beacon.playing = true;
    }
    let worker = app.clone();
    let spawned = std::thread::Builder::new()
        .name("tray-beacon".into())
        .spawn(move || {
            let mut service = service;
            loop {
                play(&worker, service);
                let tray = worker.state::<Tray>();
                let mut beacon = tray.beacon.lock().unwrap();
                match beacon.next.take() {
                    Some(next) => service = next,
                    None => {
                        on_main_thread(&worker, |app, main| show_frame(app, main, None));
                        beacon.playing = false;
                        return;
                    }
                }
            }
        });
    if spawned.is_err() {
        tray.beacon.lock().unwrap().playing = false;
    }
}

/// One turn, paced by the clock so slow frames are not made up later.
fn play(app: &AppHandle, service: Service) {
    #[cfg(target_os = "macos")]
    let dark = menu_bar_is_dark(app);
    let start = Instant::now();
    for i in 1..FRAMES {
        let turn = Turn::at(i as f32 / FRAMES as f32);
        #[cfg(target_os = "macos")]
        let frame = Image::new_owned(icon::beacon(44, turn, service, dark), 44, 44);
        #[cfg(not(target_os = "macos"))]
        let frame = {
            let _ = service;
            Image::new_owned(icon::badge(64, Some(Status::Running), turn), 64, 64)
        };
        std::thread::sleep((start + TURN * i / FRAMES).saturating_duration_since(Instant::now()));
        on_main_thread(app, move |app, main| show_frame(app, main, Some(frame)));
    }
    std::thread::sleep((start + TURN).saturating_duration_since(Instant::now()));
}

/// The tray's macOS status item. tray-icon handles mouse clicks in a view over
/// its button, and accessibility clients press the button itself, which
/// toggles the panel.
///
/// macOS 27 opens a status item's attached menu on any click, and only a
/// status item's expanded interface session joins keyboard navigation of the
/// menu bar (Control-F8). There the panel follows that session, as the system's
/// own items do: a left click or navigation begins it, and a click elsewhere,
/// another item or Escape ends it. The panel is focused either way, as a menu
/// takes keys. The focused panel receives ←/→ too, and AppKit only moves on
/// when the item's own navigation window has them, so the frontend hands the
/// ones it does not use back through `navigate`. tray-icon releases before 0.25.1
/// keep the menu attached (see build.rs), so it is taken off the item and pops
/// up on a right click; an attached menu or a clicked button would begin a
/// session as well.
#[cfg(target_os = "macos")]
mod status_item {
    #[cfg(tray_icon_attached_menu)]
    use block2::RcBlock;
    use objc2::{
        DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained,
        runtime::AnyObject, runtime::NSObject, runtime::NSObjectProtocol, sel,
    };
    #[cfg(tray_icon_attached_menu)]
    use objc2::{extern_protocol, runtime::Bool};
    use objc2_app_kit::NSStatusItem;
    #[cfg(tray_icon_attached_menu)]
    use objc2_app_kit::{NSEvent, NSEventMask, NSEventType, NSMenu};
    #[cfg(tray_icon_attached_menu)]
    use objc2_foundation::{NSPoint, NSProcessInfo};
    use std::cell::RefCell;
    #[cfg(tray_icon_attached_menu)]
    use std::{cell::Cell, ptr::NonNull};
    use tauri::{AppHandle, tray::TrayIcon};

    pub struct Handlers {
        /// The button was pressed other than by the mouse.
        pub press: Box<dyn Fn() + Send>,
        /// The expanded interface session began: show the panel, told whether a
        /// click on the item rather than keyboard navigation began it.
        pub begin: Box<dyn Fn(bool) + Send>,
        /// The session ended: hide the panel.
        pub end: Box<dyn Fn() + Send>,
    }

    #[cfg(tray_icon_attached_menu)]
    extern_protocol!(
        /// `NSStatusItemExpandedInterfaceDelegate` (macOS 27), not yet in objc2-app-kit.
        ///
        /// # Safety
        ///
        /// Implementors must implement the protocol's required methods.
        // The lint misreads the macro's expansion, not this documentation.
        #[allow(clippy::missing_safety_doc)]
        unsafe trait NSStatusItemExpandedInterfaceDelegate: NSObjectProtocol {}
    );

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = Handlers]
        struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}

        #[cfg(tray_icon_attached_menu)]
        unsafe impl NSStatusItemExpandedInterfaceDelegate for Delegate {
            #[unsafe(method(statusItem:didBeginExpandedInterfaceSession:))]
            fn did_begin(&self, _item: &NSStatusItem, _session: &AnyObject) {
                let now = NSProcessInfo::processInfo().systemUptime();
                BEGAN.with(|began| began.set(now));
                let clicked = CLICKED.with(Cell::get) > now - CLICK_BEGINS;
                (self.ivars().begin)(clicked);
            }

            #[unsafe(method(statusItemDidEndExpandedInterfaceSession:animated:))]
            fn did_end(&self, _item: &NSStatusItem, _animated: Bool) {
                (self.ivars().end)();
            }
        }

        impl Delegate {
            #[unsafe(method(press:))]
            fn press(&self, _sender: Option<&AnyObject>) {
                (self.ivars().press)();
            }
        }
    );

    struct Installed {
        item: Retained<NSStatusItem>,
        /// The button and the item only reference it weakly.
        _delegate: Retained<Delegate>,
        /// The detached menu, when the panel follows sessions.
        #[cfg(tray_icon_attached_menu)]
        menu: Option<Retained<NSMenu>>,
        #[cfg(tray_icon_attached_menu)]
        _monitor: Option<Retained<AnyObject>>,
    }

    thread_local! {
        static INSTALLED: RefCell<Option<Installed>> = const { RefCell::new(None) };
        /// When the current session began, in system uptime like event timestamps.
        #[cfg(tray_icon_attached_menu)]
        static BEGAN: Cell<f64> = const { Cell::new(0.0) };
        /// When the item was last clicked without an open session.
        #[cfg(tray_icon_attached_menu)]
        static CLICKED: Cell<f64> = const { Cell::new(0.0) };
    }

    /// How soon after a click on the item a session counts as begun by it.
    #[cfg(tray_icon_attached_menu)]
    const CLICK_BEGINS: f64 = 0.5;

    pub fn install(tray: &TrayIcon, handlers: Handlers) {
        let _ = tray.with_inner_tray_icon(move |inner| {
            let (Some(mtm), Some(item)) = (MainThreadMarker::new(), inner.ns_status_item()) else {
                return;
            };
            let Some(button) = item.button(mtm) else {
                return;
            };
            let delegate = mtm.alloc::<Delegate>().set_ivars(handlers);
            // SAFETY: NSObject's `init` takes no arguments.
            let delegate: Retained<Delegate> = unsafe { msg_send![super(delegate), init] };
            // SAFETY: `press:` takes the sender, and INSTALLED keeps the target alive.
            unsafe {
                button.setTarget(Some(&delegate));
                button.setAction(Some(sel!(press:)));
            }
            #[cfg(tray_icon_attached_menu)]
            let (menu, monitor) = if item.respondsToSelector(sel!(setExpandedInterfaceDelegate:)) {
                inner.set_show_menu_on_right_click(false);
                let menu = item.menu(mtm);
                item.setMenu(None);
                // SAFETY: the delegate implements the protocol, and INSTALLED keeps it alive.
                let () = unsafe { msg_send![&**item, setExpandedInterfaceDelegate: &*delegate] };
                (menu, monitor())
            } else {
                (None, None)
            };
            INSTALLED.with(|cell| {
                *cell.borrow_mut() = Some(Installed {
                    item: item.clone(),
                    _delegate: delegate,
                    #[cfg(tray_icon_attached_menu)]
                    menu,
                    #[cfg(tray_icon_attached_menu)]
                    _monitor: monitor,
                })
            });
        });
    }

    /// Pops the detached menu up under the button.
    #[cfg(tray_icon_attached_menu)]
    pub fn show_menu() {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Some((menu, button)) = INSTALLED.with(|cell| {
            let installed = cell.borrow();
            let installed = installed.as_ref()?;
            Some((installed.menu.clone()?, installed.item.button(mtm)?))
        }) else {
            return;
        };
        let below = NSPoint::new(0.0, button.bounds().size.height + 5.0);
        button.highlight(true);
        menu.popUpMenuPositioningItem_atLocation_inView(None, below, Some(&button));
        button.highlight(false);
    }

    /// Ends the session after the panel was hidden some other way.
    pub fn end_session(app: &AppHandle) {
        let _ = app.run_on_main_thread(|| {
            INSTALLED.with(|cell| {
                if let Some(session) = cell.borrow().as_ref().and_then(|i| session(&i.item)) {
                    // SAFETY: `cancel` takes no arguments.
                    let () = unsafe { msg_send![&*session, cancel] };
                }
            })
        });
    }

    /// Moves menu bar navigation to the item beside this one, ending this
    /// item's session, as ←/→ do in an open menu. AppKit has no public call for
    /// it; `_navigateLeft` and `_navigateRight` are what its own handling of
    /// the keys uses. Without a session there is no navigation to move.
    pub fn navigate(app: &AppHandle, right: bool) {
        let _ = app.run_on_main_thread(move || {
            let Some(item) = INSTALLED.with(|cell| Some(cell.borrow().as_ref()?.item.clone()))
            else {
                return;
            };
            if session(&item).is_none() {
                return;
            }
            let step = if right {
                sel!(_navigateRight)
            } else {
                sel!(_navigateLeft)
            };
            if item.respondsToSelector(step) {
                // SAFETY: the item responds to the selector, which takes no
                // arguments and returns nothing.
                let () = unsafe {
                    if right {
                        msg_send![&*item, _navigateRight]
                    } else {
                        msg_send![&*item, _navigateLeft]
                    }
                };
            }
        });
    }

    fn session(item: &NSStatusItem) -> Option<Retained<AnyObject>> {
        if !item.respondsToSelector(sel!(expandedInterfaceSession)) {
            return None;
        }
        // SAFETY: the item responds to the getter, which returns an object or nil.
        unsafe { msg_send![item, expandedInterfaceSession] }
    }

    /// A click outside the app ends an open session, as for a menu; that includes
    /// the item, whose own process never sees the click. The system reports the
    /// mouse down that begins a session before beginning it, so a later session is
    /// this click's.
    #[cfg(tray_icon_attached_menu)]
    fn monitor() -> Option<Retained<AnyObject>> {
        let handler = RcBlock::new(|event: NonNull<NSEvent>| {
            // SAFETY: AppKit passes a valid event.
            let event = unsafe { event.as_ref() };
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let point = NSEvent::mouseLocation();
            let Some((on_item, session)) = INSTALLED.with(|cell| {
                let installed = cell.borrow();
                let item = &installed.as_ref()?.item;
                let frame = item.button(mtm)?.window()?.frame();
                let on_item = point.x >= frame.origin.x
                    && point.x <= frame.origin.x + frame.size.width
                    && point.y >= frame.origin.y
                    && point.y <= frame.origin.y + frame.size.height;
                Some((on_item, session(item)))
            }) else {
                return;
            };
            match session.filter(|_| BEGAN.with(Cell::get) < event.timestamp()) {
                // SAFETY: `cancel` takes no arguments.
                Some(session) => unsafe { msg_send![&*session, cancel] },
                None if on_item && event.r#type() == NSEventType::LeftMouseDown => {
                    CLICKED.with(|clicked| clicked.set(event.timestamp()))
                }
                None => {}
            }
        });
        let mask =
            NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown | NSEventMask::OtherMouseDown;
        NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &handler)
    }
}

/// Whether the menu bar around the icon is dark, which can differ from the
/// app's appearance. Asked on the main thread, without holding any lock.
#[cfg(target_os = "macos")]
fn menu_bar_is_dark(app: &AppHandle) -> bool {
    use objc2_app_kit::{
        NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    on_main_thread(app, move |app, main| {
        let dark = app.try_state::<Tray>().is_some_and(|tray| {
            tray.native(main)
                .icon
                .with_inner_tray_icon(|inner| {
                    let mtm = objc2::MainThreadMarker::new()?;
                    let button = inner.ns_status_item()?.button(mtm)?;
                    // SAFETY: AppKit's appearance names are immutable statics.
                    let (aqua, dark) = unsafe { (NSAppearanceNameAqua, NSAppearanceNameDarkAqua) };
                    let names = objc2_foundation::NSArray::from_slice(&[aqua, dark]);
                    let best = button
                        .effectiveAppearance()
                        .bestMatchFromAppearancesWithNames(&names)?;
                    Some(&*best == dark)
                })
                .ok()
                .flatten()
                .unwrap_or(false)
        });
        let _ = tx.send(dark);
    });
    rx.recv_timeout(Duration::from_secs(1)).unwrap_or(false)
}

/// Shows a frame of the turn while the proxy still runs, or with `None` the
/// icon for the current status. A status update during a turn has already set
/// its own icon, which later frames leave alone, as they do the alarm's.
fn show_frame(app: &AppHandle, main: &MainThread, frame: Option<Image<'static>>) {
    let Some(tray) = app.try_state::<Tray>() else {
        return;
    };
    let native = tray.native(main);
    if native.alarming.load(Ordering::Relaxed) {
        return;
    }
    let view = native.view.lock().unwrap();
    let Some(status) = view.as_ref().map(|v| v.status) else {
        return;
    };
    match frame {
        Some(frame) if status == Status::Running => {
            let _ = native.icon.set_icon_with_as_template(Some(frame), false);
        }
        Some(_) => {}
        None => {
            let _ = native
                .icon
                .set_icon_with_as_template(Some(image(status)), cfg!(target_os = "macos"));
        }
    }
}

fn image(status: Status) -> Image<'static> {
    #[cfg(target_os = "macos")]
    let (size, rgba) = (44, icon::template(44, status));
    #[cfg(not(target_os = "macos"))]
    let (size, rgba) = (64, icon::badge(64, Some(status), Turn::REST));
    Image::new_owned(rgba, size, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_alarm_pulse_flares_quickly_and_fades_slowly() {
        assert_eq!(flash_level(0.0), 0.0);
        assert_eq!(flash_level(1.0), 0.0);
        assert!(flash_level(0.1) > 0.5);
        for p in [0.16, 0.2, 0.28] {
            assert_eq!(flash_level(p), 1.0);
        }
        // Still glowing well after its peak, fading with no sudden drop.
        let fade: Vec<_> = (28..=98).map(|i| flash_level(i as f32 / 100.0)).collect();
        assert!(fade.windows(2).all(|w| w[0] >= w[1] && w[0] - w[1] < 0.05));
        assert!((0.2..0.8).contains(&flash_level(0.6)));
        assert!(flash_level(0.98) < 0.01);
    }

    #[test]
    fn failures_are_not_described_as_failed_starts() {
        for message in [
            "Lost contact with the proxy daemon. Restart to reconnect.",
            "Cannot stop proxy daemon: timed out",
            "Cannot start: address in use",
        ] {
            let (status, headline, idle) = describe(&Phase::Failed(message.into()));
            assert_eq!(status, Status::Failed);
            assert_eq!(headline, "Proxy status unavailable");
            assert_eq!(idle, Some("Open the panel for details"));
        }
        let (status, headline, idle) = describe(&Phase::Stopped);
        assert_eq!(
            (status, headline.as_str(), idle),
            (Status::Stopped, "Proxy stopped", Some("Not listening"))
        );
    }
}

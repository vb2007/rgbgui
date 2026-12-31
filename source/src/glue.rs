//! Connects the Slint UI to the I/O worker: converts the device model into the UI's
//! structs and turns UI callbacks into worker commands.

use crate::animation::{self, AnimationState};
use crate::grid::GridState;
use crate::keymap;
use crate::macros::{self, MacroState};
use crate::picture::{self, PictureState};
use crate::record;
use crate::{
    AppWindow, Backend, Control, ControlKind, Device, DeviceState, Key, SavedScene, SceneRow,
    Theme, Tray,
};
use i_slint_core::item_tree::{ItemRc, ItemTreeRc, ParentItemTraversalMode};
use i_slint_core::items::TextInput;
use i_slint_core::lengths::{LogicalRect, LogicalSize};
use rgbgui::config;
use rgbgui::model::Fit;
use rgbgui::model::{self, Kind, Rgb, Scene, Value};
use rgbgui::scene::SceneResult;
use rgbgui::tray_host;
use rgbgui::worker::{self, Command, Status, Update};
use slint::winit_030::winit::keyboard::{KeyCode, PhysicalKey};
use slint::winit_030::winit::{self, event::WindowEvent};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::window::UserAttentionType};
use slint::{
    Color, ComponentHandle, Model, ModelExt, ModelRc, SharedString, Timer, TimerMode, VecModel,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The link to the I/O worker. Call `finish` after the event loop ends, so that writes still
/// queued (the rest of a Fill all, a Save) reach the devices before the process exits.
pub struct Connection {
    // Holds the only Sender: callbacks borrow it, so `finish` can close the channel even while
    // the window, and its callbacks, still exist.
    link: Arc<Mutex<Link>>,
    _refresh: Timer,
    /// Taken by the one who waits for it to end: `finish`, or `on_exit`.
    worker: Arc<Mutex<Option<worker::Worker>>>,
    /// What the tray shows; Arc/Mutex because the worker's reply closure updates it.
    tray: Arc<Mutex<TrayState>>,
    #[cfg(test)]
    macros: Arc<Mutex<MacroState>>,
}

type AtExit = (
    Arc<Mutex<Link>>,
    Arc<Mutex<Option<worker::Worker>>>,
    Option<rgbgui::instance::Closer>,
);
/// See `Connection::finish_at_exit`.
static AT_EXIT: std::sync::OnceLock<AtExit> = std::sync::OnceLock::new();

extern "C" fn on_exit() {
    let Some((link, worker, closer)) = AT_EXIT.get() else {
        return;
    };
    // never a blocking lock: this thread may hold it, as Xlib exits from wherever it was
    let Some(worker) = worker.try_lock().ok().and_then(|mut w| w.take()) else {
        return;
    };
    if let Some(closer) = closer {
        closer.close();
    }
    if let Ok(mut link) = link.try_lock() {
        link.tx.take();
    }
    if !ends_within(&worker, DRAIN) {
        worker.stop.store(true, Ordering::Release);
        // no message (the terminal may be gone), and a limit: nothing else ends this process
        ends_within(&worker, Duration::from_secs(45));
    }
}

/// How long the queued writes may take once the app ends.
pub const DRAIN: Duration = Duration::from_secs(15);

/// Waits for the worker to end; false if it still runs after `limit`.
fn ends_within(worker: &worker::Worker, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while !worker.handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    worker.handle.is_finished()
}

/// The tray icon, once created, and the last scene's summary for its tooltip.
#[derive(Default)]
struct TrayState {
    tray: Option<slint::Weak<Tray>>,
    scene: Option<String>,
    /// The saved scenes (#76), as on the Scenes page; the tray lists the first few.
    saved: Vec<(String, Scene)>,
}

/// Dropping a Connection without `finish` (tests do) still closes the channel, so the worker
/// drains what is queued and ends instead of waiting for commands forever: its reply closure
/// holds the Link, and with it the Sender. The app's own one also waits for the worker: a panic
/// in `main` skips `finish`, and the instance lock goes right after this (#487).
impl Drop for Connection {
    fn drop(&mut self) {
        let link = self.link.lock();
        link.unwrap_or_else(|e| e.into_inner()).tx.take();
        if AT_EXIT.get().is_some_and(|a| Arc::ptr_eq(&a.0, &self.link)) {
            on_exit();
        }
    }
}

impl Connection {
    /// Stops the 30 s refresh, so an e2e wait can only pass through the path it checks.
    #[cfg(test)]
    pub(crate) fn stop_refresh(&self) {
        self._refresh.stop();
    }

    /// A key event as the window hands it to `record_key`: tests have no real window.
    #[cfg(test)]
    pub(crate) fn key(&self, ui: &AppWindow, key: KeyCode, down: bool, repeat: bool) -> bool {
        let key = PhysicalKey::Code(key);
        record_key(&ui.as_weak(), &self.macros, key, down, repeat)
    }

    /// Sends a command through the Link, numbered like every other command, so its replies
    /// settle what was sent before it. Returns whether it was queued: not once `finish` has
    /// closed the channel. Callable from any thread (#143's socket requests).
    pub fn sender(&self) -> impl Fn(Command) -> bool + Send + Sync + 'static {
        let link = self.link.clone();
        move |c| link.lock().unwrap().send(c).is_some()
    }

    /// Whether the tray's icon can be seen now, for `insist`: call it in the event loop.
    pub fn icon_there(&self) -> impl Fn() -> bool + Clone + Send + Sync + 'static {
        let state = self.tray.clone();
        move || {
            let tray = state.lock().unwrap().tray.clone();
            tray.and_then(|t| t.upgrade())
                .is_some_and(|t| t.get_shown() && tray_host::ready(tray_host::TIMEOUT))
        }
    }

    /// Makes the worker drop what is still queued, from any thread: for a signal, whose sender
    /// doesn't wait long. The command in progress still finishes.
    pub fn hurry(&self) -> impl FnOnce() + Send + 'static {
        let stop = self.worker.lock().unwrap().as_ref().unwrap().stop.clone();
        move || stop.store(true, Ordering::Release)
    }

    /// Lets the queue drain, too, when something ends the process without coming back to
    /// `main`: Xlib calls `exit` when the X server goes away (#427). `finish` leaves nothing to
    /// do. `closer` marks the instance closing, as the app's own quit does. Call it once.
    pub fn finish_at_exit(&self, closer: Option<rgbgui::instance::Closer>) {
        let _ = AT_EXIT.set((self.link.clone(), self.worker.clone(), closer));
        // SAFETY: a plain function, which doesn't unwind.
        unsafe { libc::atexit(on_exit) };
        // When the display goes away, Slint 1.19 frees its connection while its clipboard thread
        // still uses it, and that crash would cut off `finish` (#978). A reference that is never
        // given back keeps the connection until the process ends. The testing backend has none.
        let _ = slint::winit_030::invoke_from_active_event_loop(|event_loop| {
            std::mem::forget(event_loop.owned_display_handle());
        });
    }

    /// Closes the command channel and lets the worker drain it. After `limit`, the worker
    /// drops what is still queued but finishes the command in flight (of a scene, the device in
    /// progress), so no device is left with half a write; then this returns.
    pub fn finish(self, limit: Duration) {
        self._refresh.stop();
        let limit = {
            let mut link = self.link.lock().unwrap();
            link.tx.take();
            // "Close anyway": stop at the next command boundary
            if link.abandon { Duration::ZERO } else { limit }
        };
        let Some(worker) = self.worker.lock().unwrap().take() else {
            return;
        };
        if !ends_within(&worker, limit) {
            eprintln!(
                "rgbgui: device writes still queued after {limit:?}; finishing the current one"
            );
            worker.stop.store(true, Ordering::Release);
        }
        let _ = worker.handle.join();
    }
}

/// The tray menu's quick scenes (#81), always listed before the saved ones.
pub const QUICK_SCENES: [(&str, Scene); 3] = [
    ("Rainbow", Scene::Rainbow),
    ("All white", Scene::Static([255, 255, 255])),
    ("All off", Scene::Off),
];

/// The quick scene at tray menu index `i`, if any.
fn quick_scene(i: i32) -> Option<Scene> {
    let i = usize::try_from(i).ok()?;
    QUICK_SCENES.get(i).map(|q| q.1)
}

/// Brings the window forward from minimized, hidden or another workspace: un-minimize, show,
/// then ask the compositor for focus (on Wayland only that works: xdg-activation focuses the
/// window or, as on Hyprland, only marks it urgent). A window shown from hidden
/// has no platform window until the loop has run, so the focus request then waits a moment.
/// For a second launch (#107) and the tray.
pub fn bring_forward(ui: &AppWindow) -> Result<(), slint::PlatformError> {
    // asked for while closing waits on device writes: stay (see `on_close`)
    ui.global::<Backend>().set_finishing(false);
    ui.global::<Backend>().set_unsaved("".into());
    present(ui)
}

fn present(ui: &AppWindow) -> Result<(), slint::PlatformError> {
    let window = ui.window();
    window.set_minimized(false);
    ui.global::<Backend>().set_out_of_sight(false);
    // on Wayland a hidden window is made anew, and Slint 1.19 then leaves out its limits, that
    // it was maximized, and a size the app didn't set itself (#984)
    let usual = SIZE
        .get()
        .filter(|_| window.is_maximized() || window.is_fullscreen() || MAXIMIZE.get());
    let size = usual.unwrap_or_else(|| window.size().to_logical(window.scale_factor()));
    let maximize = usual.is_some() && (window.is_maximized() || MAXIMIZE.get());
    // X11 keeps the window, but it's the same if the window manager forgot this (#1037)
    let hidden = window.with_winit_window(|_| ()).is_none() && size.width > 0.0
        || usual.is_some()
            && !window.is_visible()
            && window.with_winit_window(|w| w.is_maximized()) == Some(false);
    if hidden && usual.is_some() {
        close_popups(ui); // before the size changes, see `before_resize`
    }
    let mut was = waiting(ui).map(|(p, _)| p).or_else(|| place(ui));
    if let Some(p) = was.as_mut().filter(|_| maximize) {
        p.whole = [false; 2]; // only a step: what's out of sight in it stays there
    }
    // two redraws: on X11 the resize comes only inside the first
    PLACE.set(was.map(|p| (p, 2)));
    if hidden {
        // on Wayland hiding makes Slint 1.19.1 forget which layouts a text belongs to, and a text
        // that changes later keeps its old room (#1050). A new scale has them all measured again.
        // Not needed once Slint has its commit 984bee0a9 (#15414 there).
        let scale_factor = window.scale_factor();
        for scale_factor in [scale_factor * 2.0, scale_factor] {
            window
                .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor });
        }
        window.set_size(size);
        MAXIMIZE.set(maximize);
    }
    ui.show()?;
    // showing a visible window again makes Slint 1.19 forget a pending redraw: it froze on X11 (#540)
    ui.window().request_redraw();
    if focus(ui).is_none() {
        let weak = ui.as_weak();
        Timer::single_shot(Duration::from_millis(50), move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| {
                    let (width, height) = (ui.get_least_width(), ui.get_least_height());
                    let least = slint::LogicalSize::new(width, height)
                        .to_physical(ui.window().scale_factor());
                    w.set_min_inner_size(Some(winit::dpi::PhysicalSize::new(
                        least.width,
                        least.height,
                    )));
                });
                focus(&ui);
            }
        });
    }
    Ok(())
}

thread_local! {
    /// The window's last size while it was neither maximized nor full screen, to go back to
    /// (#1006). None on Hyprland, which calls every window maximized: there it must not be asked
    /// for.
    pub static SIZE: Cell<Option<slint::LogicalSize>> = const { Cell::new(None) };
    /// The window made anew was maximized. It is again only once the desktop has placed it: GNOME
    /// would else go back to a place under its top bar.
    static MAXIMIZE: Cell<bool> = const { Cell::new(false) };
    /// The page's place before a resize, and at how many redraws to go back to it.
    pub static PLACE: Cell<Option<(Place, u8)>> = const { Cell::new(None) };
    /// Frames `insist` still waits for, and its timer: a second click starts both again.
    static FRAMES: Cell<u8> = const { Cell::new(0) };
    static INSIST: Timer = Timer::default();
}

/// For the tray, whose click no toolkit hands on as the user's wish to the compositor: many then
/// only mark a window that asks for the focus. They do show one that was hidden, so a window
/// that has neither the focus after a moment nor is in sight is hidden and shown (#986). In
/// sight it stays: a tiling compositor would give it another place. Only with the tray's icon
/// there: without it, hiding the window ends the app. A second launch (#1016) asks `may_hide`.
pub fn insist(ui: &AppWindow, may_hide: impl Fn() -> bool + 'static) {
    // Wayland tells only by asking for no frames that a window is out of sight. The first redraw
    // comes in any case, each further one once the compositor has shown the one before. Some
    // (niri) ask unseen windows for one a second, so one alone proves nothing.
    FRAMES.set(3);
    ui.window().with_winit_window(|w| w.request_redraw());
    let weak = ui.as_weak();
    let decide = move || {
        let unseen = FRAMES.take() > 0;
        if let Some(ui) = weak.upgrade()
            && ui.window().is_visible()
            // (only on Wayland winit can't tell whether a window is visible; the window test has
            // no winit window)
            && ui.window().with_winit_window(|w| {
                !w.has_focus() && (unseen || w.is_visible().is_some())
            }) != Some(false)
            && may_hide()
        {
            show_again(&ui);
        }
    };
    INSIST.with(|t| t.start(TimerMode::SingleShot, Duration::from_millis(300), decide));
}

/// Not `bring_forward`, which takes an open question back: this only moves the window.
pub fn show_again(ui: &AppWindow) {
    hide(ui);
    let _ = present(ui);
}

/// Hides the window so that the next show brings it to the current workspace, as it was.
fn hide(ui: &AppWindow) {
    note_maximized(ui);
    let _ = ui.hide();
    if let Err(e) = withdraw(ui) {
        eprintln!("rgbgui: the window may stay on its workspace: {e}");
    }
}

/// Before the window is hidden: marco and openbox then forget that it was maximized (#1037).
/// Slint only looks when the size changes, which it doesn't always on Xfce.
fn note_maximized(ui: &AppWindow) {
    let maximized = ui.window().with_winit_window(|w| w.is_maximized());
    // (one that is still to be maximized stays so)
    MAXIMIZE.set(SIZE.get().is_some() && (MAXIMIZE.get() || maximized == Some(true)));
}

/// On X11, tells the window manager that the window was hidden. Some (marco, openbox) unmap the
/// windows of other workspaces themselves, so hiding one there causes no event, and they take the
/// next show as a request for attention only. ICCCM 4.1.4 asks for this message; winit 0.30 sends
/// none (#1037).
fn withdraw(ui: &AppWindow) -> Result<(), Box<dyn std::error::Error>> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt, EventMask, UNMAP_NOTIFY_EVENT, UnmapNotifyEvent};
    let id = |w: &winit::window::Window| match w.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(h) => u32::try_from(h.window).ok(),
        RawWindowHandle::Xcb(h) => Some(h.window.get()),
        _ => None,
    };
    let Some(window) = ui.window().with_winit_window(id).flatten() else {
        return Ok(()); // Wayland
    };
    let (x11, screen) = x11rb::connect(None)?;
    let root = x11.setup().roots[screen].root;
    let event = UnmapNotifyEvent {
        response_type: UNMAP_NOTIFY_EVENT,
        sequence: 0,
        event: root,
        window,
        from_configure: false,
    };
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    // waits for the answer: the show that follows goes over winit's own connection
    x11.send_event(false, root, mask, event)?.check()?;
    Ok(())
}

/// Where the page stands.
#[derive(Clone, Copy)]
pub struct Place {
    /// `None`: where it is by then.
    page: Option<[f32; 2]>,
    /// Whether a resize may move the page for the focused control, sideways and down: it was
    /// wholly in sight, or for down only cut off at a side (#1082).
    whole: [bool; 2],
}

fn page(ui: &AppWindow) -> [f32; 2] {
    let backend = ui.global::<Backend>();
    [backend.get_page_x(), backend.get_page_y()]
}

/// A place still waiting for its redraw, before Slint moves the page: it's the right one.
fn waiting(ui: &AppWindow) -> Option<(Place, u8)> {
    let (mut place, times) = PLACE.take()?;
    place.page = place.page.or(Some(page(ui)));
    Some((place, times))
}

/// `None` without a control that has the focus.
pub fn place(ui: &AppWindow) -> Option<Place> {
    let window = slint::private_unstable_api::re_exports::WindowInner::from_pub(ui.window());
    window.focus_item.borrow().upgrade()?;
    Some(Place {
        page: Some(page(ui)),
        whole: out_of_sight(ui).map_or([false; 2], |(way, own, pane)| {
            [way == [0.0; 2], way[1] == 0.0 && own.intersects(&pane)]
        }),
    })
}

/// How far the focused control has to move to be wholly in sight, right and down, where it stands
/// and the pane it's in. One that has no room comes to the pane's top or left edge; sideways only
/// if its start isn't in sight, as the page would cut off the start of every line (#1082).
fn out_of_sight(ui: &AppWindow) -> Option<([f32; 2], LogicalRect, LogicalRect)> {
    const STOP: ParentItemTraversalMode = ParentItemTraversalMode::StopAtPopups;
    const RING: f32 = 2.0; // the sliders' FocusRing stands out by it
    let in_window = |i: &ItemRc| {
        let geometry = i.geometry();
        LogicalRect::new(i.map_to_window(geometry.origin), geometry.size)
    };
    let window = slint::private_unstable_api::re_exports::WindowInner::from_pub(ui.window());
    let opener = opener_of_field(ui);
    let popup = opener.is_some();
    let item = opener.or_else(|| window.focus_item.borrow().upgrade())?;
    // Slint 1.19 has the focus on an item in the control's top left corner: without a width in a
    // button, without any size in a slider
    let at = item.geometry().size;
    let mut own = if at.is_empty() && !popup {
        let ring = if at.height > 0.0 { 0.0 } else { RING };
        in_window(&item.parent_item(STOP)?).inflate(ring, ring)
    } else {
        in_window(&item)
    };
    let size = ui.window().size().to_logical(ui.window().scale_factor());
    let mut pane = LogicalRect::from_size(LogicalSize::new(size.width, size.height));
    // the outermost that clips is the page's or the list's pane; one in it, as a text field's, goes
    // with the page and only cuts the control
    let mut clip = None;
    let mut next = item.parent_item(STOP);
    while let Some(parent) = next {
        if parent.borrow().as_ref().clips_children()
            && let Some(inner) = clip.replace(in_window(&parent))
        {
            own = own.intersection(&inner).unwrap_or(own);
        }
        next = parent.parent_item(STOP);
    }
    if let Some(clip) = clip {
        // in a window too low for any of the page, its place in the page's pane counts
        pane = pane.intersection(&clip).unwrap_or(clip);
    }
    let way = |start: f32, end: f32, from: f32, to: f32| {
        if end - start > to - from || start < from - 0.5 {
            from - start
        } else if end > to + 0.5 {
            to - end
        } else {
            0.0 // half a pixel is rounding
        }
    };
    let starts = own.min_x() >= pane.min_x() - 0.5 && own.min_x() < pane.max_x();
    let x = match own.width() > pane.width() && starts {
        true => 0.0,
        false => way(own.min_x(), own.max_x(), pane.min_x(), pane.max_x()),
    };
    let y = way(own.min_y(), own.max_y(), pane.min_y(), pane.max_y());
    Some(([x, y], own, pane))
}

/// The item that an open pop-up belongs to, while a text field in the pop-up has the focus.
fn opener_of_field(ui: &AppWindow) -> Option<ItemRc> {
    let window = slint::private_unstable_api::re_exports::WindowInner::from_pub(ui.window());
    let field = window.focus_item.borrow().upgrade()?;
    field.downcast::<TextInput>()?;
    let popups = window.active_popups();
    let popup = popups.last()?;
    ItemTreeRc::ptr_eq(&popup.component, field.item_tree())
        .then(|| popup.parent_item.upgrade())
        .flatten()
}

/// Before Slint takes a new size (in physical pixels): closes every open pop-up and says where the
/// page is. Slint 1.19 leaves most pop-ups where they are, so one could be out of sight and still
/// have the keyboard (#1039). Later than here, one whose opener is then out of sight would give
/// the focus to the device list.
/// One with a text field stays if only the height changes: a touch screen's keyboard comes up for
/// that field and makes the window lower (#1047). Such a pop-up has to follow its opener.
pub fn before_resize(ui: &AppWindow, width: u32, height: u32) -> Option<Place> {
    let was = ui.window().size();
    if was.width != width || was.height != height && opener_of_field(ui).is_none() {
        close_popups(ui);
    }
    place(ui)
}

/// Slint 1.19 scrolls to the focused control at every resize, also when a window is shown again
/// (#1022): to one that was out of sight too, before the lines of the page wrap anew, and only to
/// the corner of a slider or button. So the page goes back to where it was, also sideways (a tile
/// can be narrower than the page), and then only as far as a control that was wholly in sight
/// needs to stay so (#1052).
pub fn keep_place(ui: &AppWindow, was: Place) {
    let to = |page: [f32; 2]| {
        ui.global::<Backend>().set_page_x(page[0]);
        ui.global::<Backend>().set_page_y(page[1]);
    };
    // the rows' heights follow the new width only in Slint's next round (PageRow in
    // app-window.slint, #1209), and this comes before the frame that brings it
    slint::private_unstable_api::re_exports::WindowInner::from_pub(ui.window())
        .ensure_tree_instantiated();
    let page = was.page.unwrap_or_else(|| page(ui));
    to(page);
    let Some((way, at, _)) = out_of_sight(ui) else {
        return;
    };
    let [x, y] = [0, 1].map(|i| if was.whole[i] { way[i] } else { 0.0 });
    if [x, y] == [0.0; 2] {
        return;
    }
    to([page[0] + x, page[1] + y]);
    if out_of_sight(ui).is_some_and(|(_, now, _)| now == at) {
        to(page); // it isn't on the page
    }
}

/// What stands above the open page's controls and changes its height with a reply.
fn above(ui: &AppWindow) -> Option<(SharedString, DeviceState, SharedString, bool)> {
    let backend = ui.global::<Backend>();
    if backend.get_scenes_page() {
        // the results come with a new summary
        let summary = backend.get_scene_summary();
        return Some((SharedString::new(), DeviceState::Ok, summary, false));
    }
    let shown = usize::try_from(backend.get_selected()).ok()?;
    let d = backend.get_devices().row_data(shown)?;
    Some((d.id, d.state, d.message, d.reading))
}

fn focus(ui: &AppWindow) -> Option<()> {
    ui.window().with_winit_window(|w| {
        w.focus_window();
        w.request_user_attention(Some(UserAttentionType::Informational));
    })
}

/// App-level settings in settings.conf: a section no device id can take (ids have a colon).
const APP_SECTION: &str = "app";
const KEEP_RUNNING: &str = "keep_running";

/// Whether closing the window leaves the app in the tray (#231): on unless the user switched
/// it off, so a missing or unreadable setting means on.
fn keep_running() -> bool {
    let app = config::load_in(config::SETTINGS, APP_SECTION);
    app.get(KEEP_RUNNING).is_none_or(|v| v != "off")
}

/// Saves the tray's keep-running choice, keeping the section's other values.
fn save_keep_running(on: bool) -> std::io::Result<()> {
    let mut app = config::load_in(config::SETTINGS, APP_SECTION);
    let v = if on { "on" } else { "off" };
    app.insert(KEEP_RUNNING.into(), v.into());
    config::save_in(config::SETTINGS, APP_SECTION, &app)
}

/// Shows what `config` has to say about its files (#357).
fn show_file_notices(ui: &AppWindow) {
    ui.global::<Backend>()
        .set_file_notice(config::notices().into());
}

/// Creates the tray icon and wires it to the window and the worker. It shows once a tray host
/// is there (see `tray_host`), which can be later than the app (#618). `None` when it can't be
/// made: the app then runs as usual.
pub fn tray(ui: &AppWindow, connection: &Connection) -> Option<Tray> {
    let tray = Tray::new().ok()?;
    tray.set_close_to_tray(keep_running());
    let (window, icon) = (ui.as_weak(), tray.as_weak());
    tray.on_close_to_tray_changed(move |on| {
        if let Err(e) = save_keep_running(on) {
            eprintln!("rgbgui: keep running when the window closes: {e}");
            let what = "\"Keep running when the window closes\" couldn't be changed";
            config::note_unsaved(APP_SECTION, format!("{what}: {e}"));
            // back to what the next start will find
            icon.upgrade()
                .inspect(|t| t.set_close_to_tray(keep_running()));
        }
        window.upgrade().inspect(show_file_notices);
    });
    let names: Vec<SharedString> = QUICK_SCENES.iter().map(|(n, _)| (*n).into()).collect();
    tray.set_scenes(ModelRc::new(VecModel::from(names)));
    let send = connection.sender();
    let (state, send_saved) = (connection.tray.clone(), connection.sender());
    tray.on_saved_scene(move |i| {
        let saved = state.lock().unwrap().saved.get(index(i)).map(|s| s.1);
        if let Some(scene) = saved {
            send_saved(Command::Scene(scene));
        }
    });
    tray.on_scene(move |i| {
        if let Some(scene) = quick_scene(i) {
            send(Command::Scene(scene));
        }
    });
    let window = ui.as_weak();
    tray.on_show_window(move || {
        if let Some(ui) = window.upgrade() {
            let shown = ui.window().is_visible();
            let _ = bring_forward(&ui);
            if shown {
                insist(&ui, || true);
            }
        }
    });
    let window = ui.as_weak();
    let ask = ask_to_quit(ui, connection, false);
    tray.on_quit(move || {
        let shown = window.upgrade().is_some_and(|ui| ui.window().is_visible());
        ask();
        if shown
            && let Some(ui) = window.upgrade()
            && (ui.global::<Backend>().get_finishing()
                || !ui.global::<Backend>().get_unsaved().is_empty())
        {
            insist(&ui, || true);
        }
    });
    let mut state = connection.tray.lock().unwrap();
    state.tray = Some(tray.as_weak());
    tray.set_saved(ModelRc::new(VecModel::from(tray_names(&state.saved))));
    drop(state);
    if tray_host::ready(tray_host::TIMEOUT) {
        tray.show().ok()?;
        tray.set_shown(true);
    } else {
        // Slint shows an icon by itself on the event loop's first turn, and one that fails then
        // never comes back: hidden before that, it waits for `show`
        tray.hide().ok()?;
        let limit = tray_host::TIMEOUT;
        eprintln!("rgbgui: no tray host answered within {limit:?}; the icon shows once one does");
        let icon = tray.as_weak();
        tray_host::when_ready(move || {
            let _ = icon.upgrade_in_event_loop(|tray| {
                tray.set_shown(tray.show().is_ok());
            });
        });
    }
    Some(tray)
}

/// Whether closing the window hides it: only while the icon is there to bring it back. Hiding
/// the window before the icon has come (#750), or after its host went (waybar quit, #231), would
/// end the app without a question, or leave it running invisibly; close quits as usual then.
pub fn hides_to_tray(tray: &Tray, host_ready: impl FnOnce() -> bool) -> bool {
    tray.get_shown() && tray.get_close_to_tray() && host_ready()
}

/// The tray's Quit: closes the window as if keep-running were off. With device writes still
/// queued the window comes forward, says so, and offers "Close anyway" (#427).
pub fn ask_to_quit(
    ui: &AppWindow,
    connection: &Connection,
    drop_edits: bool,
) -> impl Fn() + 'static {
    let (weak, l) = (ui.as_weak(), connection.link.clone());
    move || {
        if let Some(ui) = weak.upgrade() {
            close_to_quit(&ui, &l, drop_edits);
        }
    }
}

/// Closes the window to quit, whatever keep-running says. Call it with the Link unlocked.
fn close_to_quit(ui: &AppWindow, l: &Mutex<Link>, drop_edits: bool) {
    // the question or the cover needs the keys, and this close doesn't pass the winit filter
    ui.global::<Backend>().invoke_macro_record(false, false);
    let idle = l.lock().unwrap().idle();
    if !idle {
        close_popups(ui); // before the cover takes the focus, as each gives it back to the page
        let _ = bring_forward(ui);
    }
    ui.global::<Backend>().set_finishing(true);
    {
        let mut link = l.lock().unwrap();
        link.quitting = true;
        link.drop_edits = drop_edits;
        link.closing = None; // a barrier from before may not cover the latest writes
    }
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::CloseRequested);
}

/// Closes every open pop-up, menu and drop-down list. Slint has no public call for it; one that
/// goes missing in an upgrade stops the build.
pub fn close_popups(ui: &AppWindow) {
    slint::private_unstable_api::re_exports::WindowInner::from_pub(ui.window()).close_all_popups();
}

/// What quitting now would lose, one line each (#447): the drivers' unsaved edits, animation
/// uploads still running (#319), and the macro and the key being edited here.
fn unsaved(ui: &AppWindow, drivers: &HashMap<String, String>) -> String {
    let backend = ui.global::<Backend>();
    let devices: Vec<Device> = backend.get_devices().iter().collect();
    let on = |id: &SharedString, what: &str| {
        let name = devices.iter().find(|d| d.id == *id).map_or(id, |d| &d.name);
        format!("• {name}: {what}")
    };
    let edits = |d: &Device| Some(on(&d.id, drivers.get(d.id.as_str())?));
    let mut lost: Vec<String> = devices.iter().filter_map(edits).collect();
    let cut = "the animation still uploading, which stays incomplete until you upload it again";
    lost.extend(
        devices
            .iter()
            .filter(|d| uploading(d))
            .map(|d| on(&d.id, cut)),
    );
    let edit = backend.get_macro_edit();
    if edit.dirty || edit.recording {
        lost.push(on(&edit.device, &format!("changes to {}", edit.name)));
    }
    let edit = backend.get_grid_edit();
    if edit.dirty
        && let Some(grid) = find(&backend.get_devices(), &edit.device, &edit.control)
    {
        let key = grid.keys.row_data(index(edit.key)).unwrap_or_default();
        let what = format!("changes to {}, key {}", grid.label, key.name);
        lost.push(on(&edit.device, &what));
    }
    lost.join("\n")
}

/// Closing the window hides it and calls `quit`, unless `close_to_tray` says to keep running
/// (the tray menu's "Keep running when the window closes": on unless switched off, kept in
/// settings.conf's [app]; and a tray host still shows the icon, #231).
///
/// Without the tray's keep-running, closing waits for device writes still queued (slow flash
/// writes take seconds each): the window stays with "Finishing device writes…" until a Refresh
/// sent as a barrier is answered (the worker runs commands in order), and so is every write
/// sent meanwhile; the glue then asks to close again. "Close anyway" quits at once and makes
/// `Connection::finish` drop the rest of the queue. A show request meanwhile
/// (`bring_forward`) cancels the close. `quit` stays
/// the only way out, so the instance is marked closing before the loop stops (#107).
///
/// Before quitting it asks about edits and uploads that would be lost (`unsaved`, #447). If the
/// last of them is an upload that ends whole meanwhile, it quits without an answer (#319).
/// "Close anyway", a signal and a lost display don't ask.
pub fn on_close(
    ui: &AppWindow,
    connection: &Connection,
    close_to_tray: impl Fn() -> bool + 'static,
    quit: impl Fn() + 'static,
) {
    let quit = Rc::new(quit);
    let (weak, l, q) = (ui.as_weak(), connection.link.clone(), quit.clone());
    ui.window().on_close_requested(move || {
        let quitting = {
            let mut link = l.lock().unwrap();
            // a show request meanwhile cancels the tray's Quit too
            let on = weak
                .upgrade()
                .is_some_and(|ui| ui.global::<Backend>().get_finishing());
            link.quitting &= on;
            link.drop_edits &= link.quitting;
            link.quitting
        };
        if !quitting && close_to_tray() {
            // hidden to the tray: a close waiting on writes is off, or a later reply would
            // quit the app once keep-running is switched off again
            if let Some(ui) = weak.upgrade() {
                ui.global::<Backend>().set_finishing(false);
                ui.global::<Backend>().set_unsaved("".into());
                ui.global::<Backend>().set_out_of_sight(true);
                hide(&ui); // the answer below would do only a part of it (#1103)
            }
            return slint::CloseRequestResponse::HideWindow;
        }
        let mut link = l.lock().unwrap();
        // not `drained`: a write sent since the barrier has its own reply to come, and the
        // 30 s refresh answers one that gets none
        if link.idle() {
            link.closing = None;
            let ask = !link.drop_edits;
            let drivers = link.unsaved.clone();
            drop(link);
            // only now, with every write done: a save still queued isn't lost, an edit is known
            if ask
                && let Some(ui) = weak.upgrade()
                && let lost = unsaved(&ui, &drivers)
                && !lost.is_empty()
            {
                // first, as each gives the focus back to the page: the question takes it last
                close_popups(&ui);
                let _ = bring_forward(&ui);
                ui.global::<Backend>().set_unsaved(lost.into());
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            q();
            return slint::CloseRequestResponse::HideWindow;
        }
        // a fresh barrier unless one is already being waited for: an earlier close that a
        // show request cancelled doesn't cover writes sent since
        let finishing = weak
            .upgrade()
            .is_some_and(|ui| ui.global::<Backend>().get_finishing());
        if link.closing.is_none() || !finishing {
            link.closing = link.send(Command::Refresh);
        }
        drop(link);
        if let Some(ui) = weak.upgrade() {
            if !finishing {
                close_popups(&ui); // as in close_to_quit
            }
            ui.global::<Backend>().set_finishing(true);
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
    // the answer drops the edits, not a write sent since, such as a scene from the tray
    let (weak, close) = (ui.as_weak(), ask_to_quit(ui, connection, true));
    ui.global::<Backend>().on_quit_anyway(move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<Backend>().set_unsaved("".into());
        }
        close();
    });
    let l = connection.link.clone();
    ui.global::<Backend>().on_close_now(move || {
        l.lock().unwrap().abandon = true;
        quit();
    });
}

/// Whether an animation upload runs on the device (#319).
fn uploading(d: &Device) -> bool {
    let mut controls = d.controls.iter();
    controls.any(|c| c.kind == ControlKind::Animation && c.on)
}

/// Whether the device's last upload was sent whole, by the driver's own words: "Sent 2 frames …"
fn sent_whole(d: &Device) -> bool {
    let mut controls = d.controls.iter();
    controls.any(|c| c.kind == ControlKind::Animation && !c.on && c.text.starts_with("Sent "))
}

/// One line on what a scene did, for the tray tooltip and stderr: how many devices show it,
/// which only approximately, and which don't and why.
fn scene_summary(results: &[SceneResult], name: impl Fn(&str) -> String) -> String {
    let shown: Vec<&SceneResult> = results
        .iter()
        .filter(|r| r.error.is_none() && !matches!(r.fit, Fit::Unsupported(_)))
        .collect();
    let mut line = format!(
        "Last scene: shown on {} of {}",
        shown.len(),
        devices(results.len())
    );
    let close: Vec<String> = shown
        .iter()
        .filter(|r| matches!(r.fit, Fit::Close(_)))
        .map(|r| name(&r.device))
        .collect();
    if !close.is_empty() {
        line += &format!(" (details on the Scenes page for {})", close.join(", "));
    }
    let missed: Vec<String> = results
        .iter()
        .filter_map(|r| match (&r.error, &r.fit) {
            (Some(e), _) => Some(format!("{} ({e})", name(&r.device))),
            (None, Fit::Unsupported(why)) => Some(format!("{} ({why})", name(&r.device))),
            _ => None,
        })
        .collect();
    if !missed.is_empty() {
        line += &format!(". Not shown: {}", missed.join("; "));
    }
    line
}

/// "1 device", "3 devices".
fn devices(n: usize) -> String {
    format!("{n} device{}", if n == 1 { "" } else { "s" })
}

/// Whether the device itself is fine: a refused change says nothing about it.
fn fine(state: DeviceState) -> bool {
    matches!(state, DeviceState::Ok | DeviceState::Refused)
}

/// The tray tooltip: the app's status (devices, and how many need attention) and the last
/// scene's summary.
/// `reading`: devices listed at startup but not read yet (#226).
fn tray_status(
    devices: &[(SharedString, DeviceState)],
    reading: usize,
    scene: Option<&str>,
) -> String {
    let attention = devices.iter().filter(|d| !fine(d.1)).count();
    let mut s = format!("RGB GUI · {}", self::devices(devices.len()));
    if reading > 0 {
        s += &format!(" · {reading} being read");
    }
    if attention > 0 {
        let need = if attention == 1 { "needs" } else { "need" };
        s += &format!(" · {attention} {need} attention");
    }
    if let Some(scene) = scene {
        s += &format!("\n{scene}");
    }
    s
}

/// The Scenes page's choices, in the order of its kind ComboBox.
const SCENE_KINDS: [&str; 4] = ["Off", "One colour", "Rainbow", "Two colours"];

/// The scene the page describes: its kind (an index into `SCENE_KINDS`) and colours.
fn scene_from(kind: i32, a: Rgb, b: Rgb) -> Option<Scene> {
    Some(match kind {
        0 => Scene::Off,
        1 => Scene::Static(a),
        2 => Scene::Rainbow,
        3 => Scene::TwoColour(a, b),
        _ => return None,
    })
}

/// The scene that is picked on the Scenes page.
fn picked_scene(ui: &AppWindow) -> Option<Scene> {
    let b = ui.global::<Backend>();
    let (first, second) = (rgb(b.get_scene_a()), rgb(b.get_scene_b()));
    scene_from(b.get_scene_kind(), first, second)
}

/// A saved scene as the page shows it: kind, colours for its solid chips, and a description.
fn saved_row(name: &str, scene: &Scene) -> SavedScene {
    let (kind, a, b) = match *scene {
        Scene::Off => (0, [0; 3], [0; 3]),
        Scene::Static(c) => (1, c, c),
        Scene::Rainbow => (2, [0; 3], [0; 3]),
        Scene::TwoColour(a, b) => (3, a, b),
    };
    SavedScene {
        name: name.into(),
        kind,
        a: color(a),
        b: color(b),
        text: scene_words(scene).into(),
    }
}

/// A scene in the page's words, with its colours.
fn scene_words(scene: &Scene) -> String {
    match *scene {
        Scene::Off => "Off".into(),
        Scene::Static(c) => format!("One colour {}", hex(color(c))),
        Scene::Rainbow => "Rainbow".into(),
        Scene::TwoColour(a, b) => format!("Two colours {}, {}", hex(color(a)), hex(color(b))),
    }
}

/// What the Scenes page says while the scene is under way.
fn sent(scene: &Scene) -> SharedString {
    format!("{}: sent to the devices…", scene_words(scene)).into()
}

/// The tray's saved entries: the first `TRAY_SAVED` names; the rest are on the page.
fn tray_names(saved: &[(String, Scene)]) -> Vec<SharedString> {
    let shown = saved.iter().take(rgbgui::scene::TRAY_SAVED);
    shown.map(|(n, _)| n.as_str().into()).collect()
}

/// The page's one-line summary of a scene's result, announced to a screen reader.
fn results_summary(scene: &Scene, results: &[SceneResult]) -> String {
    let shown = results
        .iter()
        .filter(|r| r.error.is_none() && !matches!(r.fit, Fit::Unsupported(_)))
        .count();
    format!(
        "{}: shown on {shown} of {}",
        scene_words(scene),
        devices(results.len())
    )
}

/// One device's line in a scene's result: the dot (see `SceneRow`) and what happened, in the
/// tray summary's words.
fn result_row(r: &SceneResult) -> (DeviceState, String) {
    match (&r.error, &r.fit) {
        (Some(e), _) => (DeviceState::Error, format!("Failed: {e}")),
        (None, Fit::Unsupported(why)) => (DeviceState::Disconnected, format!("Not shown: {why}")),
        (None, Fit::Close(why)) => (DeviceState::Permission, format!("Shown, but {why}")),
        (None, Fit::Exact) => (DeviceState::Ok, "Shown".into()),
    }
}

/// Wires the Scenes page (#76): applying the scene it describes, and saving, showing and
/// deleting named scenes. Saved scenes are loaded here, from scenes.conf.
fn scenes_page(ui: &AppWindow, link: &Arc<Mutex<Link>>, state: &Arc<Mutex<TrayState>>) {
    let backend = ui.global::<Backend>();
    state.lock().unwrap().saved = rgbgui::scene::load_saved();
    let refresh = {
        let (weak, state) = (ui.as_weak(), state.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            show_file_notices(&ui);
            let state = state.lock().unwrap();
            let rows: Vec<SavedScene> = state.saved.iter().map(|(n, s)| saved_row(n, s)).collect();
            ui.global::<Backend>()
                .set_saved_scenes(ModelRc::new(VecModel::from(rows)));
            if let Some(tray) = state.tray.as_ref().and_then(|w| w.upgrade()) {
                tray.set_saved(ModelRc::new(VecModel::from(tray_names(&state.saved))));
            }
        }
    };
    refresh();
    let weak = ui.as_weak();
    backend.on_dismiss_file_notice(move || {
        config::dismiss_notices();
        weak.upgrade().inspect(show_file_notices);
    });
    let send = {
        let (weak, link) = (ui.as_weak(), link.clone());
        move |scene: Scene| {
            // until the result comes: the last scene's would pass for this one's, and one that
            // reads the same wouldn't be announced (#666)
            let done = link.lock().unwrap().send(Command::Scene(scene));
            if let (Some(_), Some(ui)) = (done, weak.upgrade()) {
                ui.global::<Backend>().set_scene_summary(sent(&scene));
            }
        }
    };

    let (weak, s) = (ui.as_weak(), send.clone());
    backend.on_apply_scene(move || {
        let Some(ui) = weak.upgrade() else { return };
        if let Some(scene) = picked_scene(&ui) {
            s(scene);
        }
    });
    let weak = ui.as_weak();
    backend.on_scene_kind_text(move |text| {
        let i = SCENE_KINDS.iter().position(|k| *k == text.as_str());
        if let (Some(ui), Some(i)) = (weak.upgrade(), i) {
            ui.global::<Backend>().set_scene_kind(i as i32);
        }
    });
    let weak = ui.as_weak();
    backend.on_scene_color_text(move |slot, text| {
        let (Some(ui), Some(c)) = (weak.upgrade(), parse_hex(&text)) else {
            return;
        };
        match slot {
            0 => ui.global::<Backend>().set_scene_a(color(c)),
            _ => ui.global::<Backend>().set_scene_b(color(c)),
        }
    });
    let st = state.clone();
    backend.on_scene_name_check(move |name, _count| {
        let checked = rgbgui::scene::can_save(&st.lock().unwrap().saved, &name);
        checked.err().unwrap_or_default().into()
    });
    backend.on_scene_name_spoken(|name, error| {
        if name.is_empty() {
            return rgbgui::scene::NAME_SHAPE.into();
        }
        // without the name, or each letter typed would have the whole rule read again (#1091)
        error
            .replacen(&format!("{:?} isn't", name.as_str()), "This isn't", 1)
            .into()
    });
    let st = state.clone();
    let weak = ui.as_weak();
    // whether the scene saved under a name, if there is one, is the picked one
    let saved_as_picked = move |name: &str| {
        let picked = picked_scene(&weak.upgrade()?);
        let state = st.lock().unwrap();
        let (_, scene) = state.saved.iter().find(|(n, _)| n == name)?;
        Some(Some(*scene) == picked)
    };
    let as_picked = saved_as_picked.clone();
    backend.on_scene_replaces(move |name| as_picked(&name) == Some(false));
    // (in a binding, reading the picked scene makes it follow the kind and the colours)
    backend.on_scene_is_saved(move |name, _count| saved_as_picked(&name) == Some(true));
    // Saving writes scenes.conf (and fsyncs): only on a click, never per keystroke.
    // shortcut: the write runs on the UI thread and can wait on config's SAVING lock while
    // the worker saves settings.conf; move it off the UI thread if that ever shows as a stall.
    let (weak, st, r) = (ui.as_weak(), state.clone(), refresh.clone());
    backend.on_save_scene(move |name| {
        let Some(ui) = weak.upgrade() else { return };
        let b = ui.global::<Backend>();
        let Some(scene) = picked_scene(&ui) else {
            return;
        };
        let page = st.lock().unwrap().saved.clone();
        let saved = rgbgui::scene::can_save(&page, &name).and_then(|()| {
            rgbgui::scene::store_saved(&page, &name, Some(scene)).map_err(|e| e.to_string())
        });
        match saved {
            Ok(list) => {
                st.lock().unwrap().saved = list;
                b.set_scene_save_error(SharedString::new());
                r();
                b.invoke_say(format!("{name}: saved").into());
            }
            Err(e) => scene_refused(&b, e.into()),
        }
    });
    let (weak, st, r) = (ui.as_weak(), state.clone(), refresh.clone());
    backend.on_delete_saved(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let page = st.lock().unwrap().saved.clone();
        let Some((name, _)) = page.get(index(i)) else {
            return;
        };
        match rgbgui::scene::store_saved(&page, name, None) {
            Ok(list) => {
                st.lock().unwrap().saved = list;
                let b = ui.global::<Backend>();
                b.set_scene_save_error(SharedString::new());
                r();
                b.invoke_say(format!("{name}: deleted").into());
            }
            Err(e) => scene_refused(
                &ui.global::<Backend>(),
                format!("Couldn't delete {name:?}: {e}").into(),
            ),
        }
    });
    let st = state.clone();
    backend.on_apply_saved(move |i| {
        let saved = st.lock().unwrap().saved.get(index(i)).map(|s| s.1);
        if let Some(scene) = saved {
            send(scene);
        }
    });
}

pub fn connect(ui: &AppWindow) -> Connection {
    let backend = ui.global::<Backend>();
    // A model the glue owns, so updates can edit its rows in place.
    let devices = Rc::new(VecModel::<Device>::default());
    backend.set_devices(devices.clone().into());

    // Arc/Mutex only because the worker's closure must be Send; it runs on the event loop.
    let link = Arc::new(Mutex::new(Link::default()));
    let tray_state = Arc::new(Mutex::new(TrayState::default()));
    let t = tray_state.clone();
    let pictures = Arc::new(Mutex::new(PictureState::default()));
    let animations = Arc::new(Mutex::new(AnimationState::default()));
    let an = animations.clone();
    let macro_state = Arc::new(Mutex::new(MacroState::default()));
    let weak = ui.as_weak();
    let grid = Arc::new(Mutex::new(GridState::default()));
    let (l, ps, ms, gs) = (
        link.clone(),
        pictures.clone(),
        macro_state.clone(),
        grid.clone(),
    );
    let (tx, worker) = worker::spawn(move |mut update| {
        let (target, refused, under_way) = {
            let mut link = l.lock().unwrap();
            let target = link.target(&update);
            let refused = link.refused(&update);
            link.replied(&update);
            link.keep_open_values(&mut update);
            (target, refused, link.scene)
        };
        ps.lock().unwrap().observe(&update);
        gs.lock().unwrap().observe(&update);
        let started = an.lock().unwrap().observe(&update);
        let saved = {
            let mut macros = ms.lock().unwrap();
            let before = macros.view();
            macros.observe(&update);
            macro_saved(&before, &macros.view(), &update)
        };
        let Some(ui) = weak.upgrade() else { return };
        let (was_above, at) = (above(&ui), place(&ui));
        // also one from the tray or `--scene`, which the page didn't send itself (#844, #915)
        if let Some((_, scene)) = under_way {
            ui.global::<Backend>().set_scene_summary(sent(&scene));
        }
        show_file_notices(&ui);
        publish_picture(&ui, &ps.lock().unwrap());
        if started {
            ui.global::<Backend>()
                .set_animation(an.lock().unwrap().view());
        }
        publish_macro(&ui, ms.lock().unwrap().view());
        let model = ui.global::<Backend>().get_devices();
        let Some(devices) = model.as_any().downcast_ref::<VecModel<Device>>() else {
            return;
        };
        let ended = restore_ended(&model, target.as_deref(), &update);
        let done = action_done(target.as_deref(), &update);
        let before = outcomes(&ui);
        // the device whose change this reply refuses, and the banner it has
        let refused_by = match &update {
            Update::Device(d) if refused.as_ref().is_some_and(|c| !c.is_empty()) => {
                Some(d.id.clone())
            }
            _ => None,
        };
        let banner = message_shown(&ui);
        let away = shown_device(&ui).and_then(|d| away(&d));
        let running: Vec<SharedString> = devices.iter().filter(uploading).map(|d| d.id).collect();
        match update {
            Update::Devices(list) => {
                // any list, an empty one too, ends "Looking for devices…"
                let first = !ui.global::<Backend>().get_devices_listed();
                ui.global::<Backend>().set_devices_listed(true);
                sync_all(&ui, devices, rows(list, first))
            }
            Update::Device(state) => sync_one(&ui, devices, device(state), refused.as_deref()),
            // a pushed event syncs like a refresh: a failed read in it is no refused write
            Update::Pushed(state) => sync_one(&ui, devices, device(state), None),
            // The rows go to the Scenes page, the summary to the tray tooltip and stderr; each
            // written device already updated above.
            Update::Scene { scene, results, .. } => {
                let name = |id: &str| {
                    devices
                        .iter()
                        .find(|d| d.id == id)
                        .map_or(id.to_string(), |d| d.name.to_string())
                };
                let rows: Vec<SceneRow> = results
                    .iter()
                    .map(|r| {
                        let (state, text) = result_row(r);
                        SceneRow {
                            device: r.device.clone().into(),
                            name: name(&r.device).into(),
                            state,
                            text: text.into(),
                        }
                    })
                    .collect();
                let b = ui.global::<Backend>();
                // else a scene sent since is under way, and the page names that one
                if under_way.is_none() {
                    b.set_scene_results(ModelRc::new(VecModel::from(rows)));
                    b.set_scene_summary(results_summary(&scene, &results).into());
                }
                let line = scene_summary(&results, name);
                eprintln!("rgbgui: {line}");
                t.lock().unwrap().scene = Some(line);
            }
        }
        follow_grid(&ui, &mut gs.lock().unwrap());
        let mut link = l.lock().unwrap();
        mark_pending(&model, &link);
        hold_batch_errors(devices, &link);
        // a message that comes would push the focused control out of sight (#1126)
        if let (Some(was), Some(now), Some(at)) = (was_above, above(&ui), at)
            && was != now
            && was.0 == now.0
        {
            // two redraws: a refused control has its new row only after the first
            let new = Place { page: None, ..at };
            let (place, times) = PLACE.get().unwrap_or((new, 0));
            PLACE.set(Some((place, times.max(2))));
            ui.window().request_redraw();
        }
        let batch = Some(std::mem::take(&mut link.applied)).filter(|s| !s.is_empty());
        // one sentence for each reply: what the user did last says more than the lines it changed
        let said = batch.map(SharedString::from).or(ended).or(saved);
        // an animation's upload can end while another page is open (#1147)
        let said = said.or_else(|| {
            let mut ended = devices
                .iter()
                .filter(|d| running.contains(&d.id) && !uploading(d));
            let kind = |c: &Control| c.kind == ControlKind::Animation;
            let text = ended.next()?.controls.iter().find(kind)?.text;
            (!text.is_empty()).then_some(text)
        });
        let said = said.or_else(|| {
            let after = outcomes(&ui)?;
            let done = done.filter(|(device, _)| *device == after.0.as_str());
            new_outcomes(before?, after).or(done.map(|(_, said)| said))
        });
        // The banner is silent when it stays the same: the same refusal once more is said here. Not
        // each in a batch of several, whose banner says at the end how many there were.
        let said = said.or_else(|| {
            let id =
                refused_by.filter(|id| link.batches.get(id).is_none_or(|b| b.writes.len() < 2))?;
            let shown = message_shown(&ui).filter(|b| Some(b) == banner.as_ref())?;
            let (device, state, message) = shown;
            let title = ui.global::<Theme>().invoke_state_text(state);
            (device == id.as_str() && !message.is_empty())
                .then(|| format!("{title}: {message}").into())
        });
        let said = said.or_else(|| back(away?, &shown_device(&ui)?));
        if let Some(said) = said {
            let backend = ui.global::<Backend>();
            if backend.get_applied() == said {
                backend.invoke_say(said); // or the same words again would stay silent
            } else {
                backend.set_applied(said);
            }
        }
        // an open quit question: an upload that ends meanwhile can't be cut short any more
        let backend = ui.global::<Backend>();
        let mut quit = false;
        if !backend.get_unsaved().is_empty() {
            let lost = unsaved(&ui, &link.unsaved);
            // nothing left to ask once it was sent whole; one that broke off says why on its page
            quit = lost.is_empty()
                && !running.is_empty()
                && running
                    .iter()
                    .all(|id| devices.iter().any(|d| d.id == *id && sent_whole(&d)));
            backend.set_unsaved(lost.into());
        }
        drop(link);
        // after hold_batch_errors, whose errors count too
        let state = t.lock().unwrap();
        if let Some(tray) = state.tray.as_ref().and_then(|w| w.upgrade()) {
            let reading = devices.iter().filter(|d| d.reading).count();
            let list: Vec<_> = devices.iter().map(|d| (d.name, d.state)).collect();
            tray.set_status(tray_status(&list, reading, state.scene.as_deref()).into());
        }
        drop(state);
        // A screen cooling down after an upload reads as disabled; ask again shortly rather
        // than at the next periodic refresh, so it's usable as soon as it is (for 30 s after
        // a write, so a screen disabled for another reason isn't polled for ever).
        let cooling = model.iter().any(|d| {
            d.controls
                .iter()
                .any(|c| c.kind == ControlKind::Picture && c.disabled)
        }) && !model.iter().any(|d| uploading(&d));
        // one poll at a time: every update while cooling (a slider drag) would start another
        let mut pictures = ps.lock().unwrap();
        if cooling && pictures.cooling() && !pictures.polling {
            pictures.polling = true;
            let (l, ps) = (l.clone(), ps.clone());
            Timer::single_shot(Duration::from_secs(1), move || {
                ps.lock().unwrap().polling = false;
                l.lock().unwrap().send(Command::Refresh);
            });
        }
        drop(pictures);
        // last, with no lock held: closing again runs on_close, which locks the Link
        if quit {
            close_to_quit(&ui, &l, false);
        } else {
            close_when_drained(&ui, &l);
        }
    });

    link.lock().unwrap().tx = Some(tx);

    // Read-only values (battery and so on) aren't pushed by the worker.
    let refresh = Timer::default();
    let l = link.clone();
    refresh.start(TimerMode::Repeated, Duration::from_secs(30), move || {
        l.lock().unwrap().send(Command::Refresh);
    });

    let (l, weak) = (link.clone(), ui.as_weak());
    let send = move |device: SharedString, control: SharedString, value: Value| {
        if let Some(ui) = weak.upgrade() {
            let action = matches!(value, Value::Trigger).then(|| format!("{device}/{control}"));
            let backend = ui.global::<Backend>();
            backend.set_pressed(action.unwrap_or_default().into());
        }
        l.lock().unwrap().set(&device, &control, value)
    };
    let s = send.clone();
    backend.on_set_color(move |d, c, v| s(d, c, Value::Color(rgb(v))));
    let s = send.clone();
    backend.on_set_value(move |d, c, v| s(d, c, Value::Number(v)));
    let s = send.clone();
    backend.on_set_toggle(move |d, c, v| s(d, c, Value::Bool(v)));
    let s = send.clone();
    backend.on_set_choice(move |d, c, i| s(d, c, Value::Index(index(i))));
    let s = send.clone();
    let (l, weak) = (link.clone(), ui.as_weak());
    backend.on_trigger(move |d, c| {
        s(d, c, Value::Trigger);
        if let Some(ui) = weak.upgrade() {
            let backend = ui.global::<Backend>();
            backend.set_applied("".into()); // or the same result again would stay silent
            mark_pending(&backend.get_devices(), &l.lock().unwrap());
        }
    });
    scenes_page(ui, &link, &tray_state);
    backend.on_color_hex(|c| hex(c).into());
    backend.set_version(env!("CARGO_PKG_VERSION").into());
    backend.on_ink(|c| ink(rgb(c)));
    backend.on_color_of(|text, or| {
        parse_hex(&text).map_or(or, |[r, g, b]| Color::from_rgb_u8(r, g, b))
    });
    let brushes = Rc::new(RefCell::new(HashMap::new()));
    let kept = brushes.clone();
    backend.on_strip_brush(move |strip| {
        let red = Color::from_rgb_u8(0xFF, 0, 0);
        kept.borrow().get(&strip).copied().unwrap_or(red)
    });
    backend.on_keep_strip_brush(move |strip, c| {
        brushes.borrow_mut().insert(strip, c);
    });
    let usages = keymap::usages();
    backend.set_usage_names(model(usages.iter().map(|u| u.name.clone())));
    let page = |p: i32| usages.iter().filter(move |u| u.code >> 16 == p);
    backend.set_keyboard_names(model(page(0x07).map(|u| u.name.clone())));
    backend.set_consumer_names(model(page(0x0C).map(|u| u.name.clone())));
    let (keyboard, consumer): (Vec<i32>, Vec<i32>) = (
        page(0x07).map(|u| u.code).collect(),
        page(0x0C).map(|u| u.code).collect(),
    );
    backend.set_keyboard_codes(model(keyboard.clone()));
    backend.set_consumer_codes(model(consumer.clone()));
    backend.set_usages(model(usages));
    backend
        .on_filter(|items, query| model(keymap::filter(&items.iter().collect::<Vec<_>>(), &query)));
    backend.on_chord_text(|chord| {
        keymap::chord_text(&chord.iter().map(|u| u as u32).collect::<Vec<_>>()).into()
    });
    backend.on_chord_add(|chord, usage, max| {
        model(keymap::chord_add(
            &chord.iter().collect::<Vec<_>>(),
            usage,
            max,
        ))
    });
    backend.on_chord_pop(|chord| model(keymap::chord_pop(&chord.iter().collect::<Vec<_>>())));
    let position =
        |list: &[i32], v: i32| list.iter().position(|c| *c == v).map_or(-1, |i| i as i32);
    backend.on_usage_index(move |code| {
        position(
            if code >> 16 == 0x0C {
                &consumer
            } else {
                &keyboard
            },
            code,
        )
    });
    backend.on_position(move |list, v| position(&list.iter().collect::<Vec<_>>(), v));
    backend.on_kind_names(|kinds| {
        model(
            kinds
                .iter()
                .map(|k| SharedString::from(macros::kind_name(k))),
        )
    });
    macro_callbacks(ui, &link, &macro_state);
    record_callbacks(ui, &macro_state);
    backend.on_selected_count(|keys| {
        let selected = |i: &usize| keys.row_data_tracked(*i).is_some_and(|k| k.selected);
        (0..keys.row_count()).filter(selected).count() as i32
    });
    let weak = ui.as_weak();
    let pause = Timer::default(); // one for all: a text put there meanwhile takes this one's place
    backend.on_say(move |text| {
        let Some(ui) = weak.upgrade() else { return };
        // empty for a moment, or the same words again would stay silent
        ui.global::<Backend>().set_applied("".into());
        let weak = weak.clone();
        pause.start(
            TimerMode::SingleShot,
            Duration::from_millis(50),
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<Backend>().set_applied(text.clone());
                }
            },
        );
    });
    backend.on_neighbour(|keys, i, dx, dy| neighbour(&keys.iter().collect::<Vec<_>>(), i, dx, dy));

    // The callbacks below act on what the UI currently shows, so they look the control up.
    let found = {
        let weak = ui.as_weak();
        move |d: &str, c: &str| {
            weak.upgrade()
                .and_then(|ui| find(&ui.global::<Backend>().get_devices(), d, c))
        }
    };
    picture_callbacks(ui, &link, &pictures, found.clone());
    animation_callbacks(ui, &link, &animations, found.clone());
    grid_callbacks(ui, &link, &grid, found.clone());
    // LED writes: a strip's are dropped past its count as the device will have it when they
    // run (see `Link::led_fits`).
    let s = send.clone();
    let (l, weak) = (link.clone(), ui.as_weak());
    backend.on_set_led_count(move |d, c, n| {
        s(d, c, Value::LedCount(index(n)));
        if let Some(ui) = weak.upgrade() {
            mark_pending(&ui.global::<Backend>().get_devices(), &l.lock().unwrap());
        }
    });
    let (f, l) = (found.clone(), link.clone());
    backend.on_set_led_color(move |d, c, i, v| {
        if let Some(control) = f(&d, &c) {
            l.lock()
                .unwrap()
                .led(&d, &c, index(i), rgb(v), shown_leds(&control));
        }
    });
    let (f, l, weak) = (found.clone(), link.clone(), ui.as_weak());
    backend.on_fill_leds(move |d, c, v| {
        if let (Some(control), Some(ui)) = (f(&d, &c), weak.upgrade()) {
            ui.global::<Backend>().set_applied("".into()); // see on_set_selected_keys
            l.lock().unwrap().fill(&d, &control, rgb(v));
        }
    });
    let (l, f, weak) = (link.clone(), found.clone(), ui.as_weak());
    backend.on_set_selected_keys(move |d, c, v| {
        let (Some(control), Some(ui)) = (f(&d, &c), weak.upgrade()) else {
            return;
        };
        let backend = ui.global::<Backend>();
        backend.set_applied("".into()); // or the same words a second time would stay silent
        let mut link = l.lock().unwrap();
        link.apply(&d, &control, |key| Value::KeyValue(key, v));
        mark_pending(&backend.get_devices(), &link);
    });
    let (l, weak) = (link.clone(), ui.as_weak());
    backend.on_apply_action(move |d, c, named, chord| {
        let Some(ui) = weak.upgrade() else { return };
        let backend = ui.global::<Backend>();
        let devices = backend.get_devices();
        let Some(control) = find(&devices, &d, &c).filter(|c| !c.disabled) else {
            return;
        };
        backend.set_applied("".into());
        let action = match usize::try_from(named) {
            Ok(i) => model::Action::Named(i),
            Err(_) => model::Action::Keys(chord.iter().map(|u| u as u32).collect()),
        };
        let mut link = l.lock().unwrap();
        link.apply(&d, &control, |key| Value::Action(key, action.clone()));
        mark_pending(&devices, &link);
    });
    let f = found.clone();
    backend.on_select_all_keys(move |d, c, on| {
        if let Some(c) = f(&d, &c) {
            for i in 0..c.keys.row_count() {
                let mut k = c.keys.row_data(i).unwrap();
                k.selected = on;
                c.keys.set_row_data(i, k);
            }
        }
    });
    let (l, weak) = (link.clone(), ui.as_weak());
    backend.on_set_text(move |d, c, i, text| {
        // A control the driver disabled takes no writes, from assistive tech either.
        let value = found(&d, &c).filter(|c| !c.disabled);
        let Some(control) = value else { return };
        let mut link = l.lock().unwrap();
        match from_text(&control, index(i), &text) {
            Some(Value::LedColor(led, rgb)) => link.led(&d, &c, led, rgb, shown_leds(&control)),
            Some(value) => link.set(&d, &c, value),
            None => return,
        }
        // a key-map key set this way shows as pending too
        if let Some(ui) = weak.upgrade() {
            mark_pending(&ui.global::<Backend>().get_devices(), &link);
        }
    });
    Connection {
        link,
        _refresh: refresh,
        worker: Arc::new(Mutex::new(Some(worker))),
        tray: tray_state,
        #[cfg(test)]
        macros: macro_state,
    }
}

/// Once the close barrier (see `on_close`) is answered, asks to close again at each reply, which
/// quits when no write is left; unless a show request cancelled the close meanwhile.
fn close_when_drained(ui: &AppWindow, link: &Arc<Mutex<Link>>) {
    let close = {
        let mut link = link.lock().unwrap();
        let finishing = ui.global::<Backend>().get_finishing();
        if link.drained() && !finishing {
            link.closing = None;
        }
        link.drained() && finishing
    };
    if close {
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::CloseRequested);
    }
}

/// The device on the page.
fn shown_device(ui: &AppWindow) -> Option<Device> {
    let backend = ui.global::<Backend>();
    let selected = index(backend.get_selected());
    let d = backend.get_devices().row_data(selected)?;
    (!backend.get_scenes_page()).then_some(d)
}

/// The device on the page and its banner's state and message.
fn message_shown(ui: &AppWindow) -> Option<(SharedString, DeviceState, SharedString)> {
    shown_device(ui).map(|d| (d.id, d.state, d.message))
}

/// The device, if the user may be waiting for it: its id, and whether it's unplugged. The other
/// kind has a "Status" line, which the headset has only while it's off.
fn away(d: &Device) -> Option<(SharedString, bool)> {
    let unplugged = d.state == DeviceState::Disconnected && !d.reading;
    (unplugged || has_status(d)).then(|| (d.id.clone(), unplugged))
}

fn has_status(d: &Device) -> bool {
    d.controls.iter().any(|c| c.id == "status")
}

/// What a screen reader hears once a device that was `away` can be used again. Nothing while only
/// its receiver is back and the device itself is still off: then nothing of its own can be set.
fn back((id, unplugged): (SharedString, bool), now: &Device) -> Option<SharedString> {
    let own = |c: &Control| c.kind != ControlKind::Readout && c.id != rgbgui::restore::TOGGLE;
    (now.id == id
        && now.state == DeviceState::Ok
        && !now.reading
        && (unplugged || !has_status(now))
        && now.controls.iter().any(|c| own(&c) && !c.disabled))
    .then(|| format!("{}: ready again", now.name).into())
}

/// Shows why a scene wasn't saved or deleted. The text is spoken when it changes; the same one once
/// more is said here.
fn scene_refused(backend: &Backend, why: SharedString) {
    if backend.get_scene_save_error() == why {
        backend.invoke_say(why);
    } else {
        backend.set_scene_save_error(why);
    }
}

/// The device whose action this reply answers, and what a screen reader hears if the reply shows
/// no other result: nothing after a refusal, which the banner says. An action's reply comes when
/// it has ended; uploads, whose reply only says that they started, aren't of this kind.
fn action_done(target: Option<&str>, update: &Update) -> Option<(String, SharedString)> {
    let Update::Device(d) = update else {
        return None;
    };
    let mut controls = d.controls.iter();
    let c = controls.find(|c| Some(c.id.as_str()) == target && c.kind == Kind::Action)?;
    (d.status == Status::Ok).then(|| (d.id.clone(), format!("{}: done", c.label).into()))
}

/// What a screen reader hears once the device has a saved macro: nothing after a refusal, which
/// the banner says.
fn macro_saved(
    before: &crate::MacroEdit,
    after: &crate::MacroEdit,
    update: &Update,
) -> Option<SharedString> {
    let Update::Device(d) = update else {
        return None;
    };
    let taken = before.saving && !after.saving && !after.dirty;
    (taken && before.device == d.id.as_str()).then(|| format!("{}: saved", before.name).into())
}

/// What a screen reader hears when a restore has ended: its result, also the same one as before,
/// and also where the row with it is out of sight, below the button at the page's end. Nothing
/// when it was refused before it began: the banner says why, and the row still has the result of
/// the one before. Call it before the update reaches `shown`.
/// A factory reset that worked is said here too: it takes a minute, so another page may be open,
/// and the line that changes with it, "Reset is off", sounds as if it hadn't.
fn restore_ended(
    shown: &ModelRc<Device>,
    target: Option<&str>,
    update: &Update,
) -> Option<SharedString> {
    let Update::Device(d) = update else {
        return None;
    };
    if target == Some("factory_reset") {
        return action_done(target, update).map(|(_, said)| said);
    }
    let line = |id: &str| {
        let c = d.controls.iter().find(|c| c.id == id)?;
        match &c.kind {
            Kind::Readout(text) => Some((&c.label, text)),
            _ => None,
        }
    };
    let (label, note) = line("restore_note").filter(|_| target == Some("factory_restore"))?;
    let old = find(shown, &d.id, "restore_note");
    if d.status != Status::Ok && old.is_some_and(|old| old.text == note.as_str()) {
        return None;
    }
    let left = line("restore_left").map_or(String::new(), |(l, text)| format!(". {l}: {text}"));
    Some(format!("{label}: {note}{left}").into())
}

/// The device on the page and its lines that a screen reader hears when they change (see
/// `announced`).
fn outcomes(ui: &AppWindow) -> Option<(SharedString, Vec<String>)> {
    let backend = ui.global::<Backend>();
    if backend.get_scenes_page() {
        return None;
    }
    let devices = backend.get_devices();
    outcome_lines(devices.row_data(index(backend.get_selected()))?)
}

/// `None` before the device's first values, which are no news. While it's gone it keeps its last
/// lines, so one that comes back changed is (#1099).
fn outcome_lines(d: Device) -> Option<(SharedString, Vec<String>)> {
    if d.reading || d.controls.row_count() == 0 {
        return None;
    }
    let lines = d.controls.iter().filter(|c| announced(&c.id));
    let lines = lines.map(|c| format!("{}: {}", c.spoken, c.text)).collect();
    Some((d.id, lines))
}

/// What to say once an update is on the page: its new or changed `outcomes`. They are spoken
/// from here because Slint is silent about a line that is scrolled out of sight (#1091).
fn new_outcomes(
    before: (SharedString, Vec<String>),
    after: (SharedString, Vec<String>),
) -> Option<SharedString> {
    let (device, mut lines) = after;
    lines.retain(|l| !before.1.contains(l));
    (device == before.0 && !lines.is_empty()).then(|| lines.join(". ").into())
}

/// Shows the macro editor's state, writing its step rows into the model already shown, so a
/// row being edited (a number being typed) isn't rebuilt and keeps its focus.
fn publish_macro(ui: &AppWindow, mut view: crate::MacroEdit) {
    let backend = ui.global::<Backend>();
    let old = backend.get_macro_edit().steps;
    if let Some(rows) = old.as_any().downcast_ref::<VecModel<crate::MacroStep>>() {
        // Rows come and go at the end only: a new model would rebuild every row, at each key
        // while recording, and take the focus out of the editor.
        let count = view.steps.row_count();
        while rows.row_count() > count {
            rows.remove(rows.row_count() - 1);
        }
        for (i, step) in view.steps.iter().enumerate() {
            match rows.row_data(i) {
                None => rows.push(step),
                Some(shown) if shown != step => rows.set_row_data(i, step),
                Some(_) => {}
            }
        }
        view.steps = old.clone();
    }
    backend.set_macro_edit(view);
}

/// The macro editor's callbacks: each edits the staged macro and shows the result.
fn macro_callbacks(ui: &AppWindow, link: &Arc<Mutex<Link>>, state: &Arc<Mutex<MacroState>>) {
    let backend = ui.global::<Backend>();
    let edit = |f: fn(&mut macros::Editor, i32, i32)| {
        let (weak, state) = (ui.as_weak(), state.clone());
        move |a: i32, b: i32| {
            let mut s = state.lock().unwrap();
            s.edit(|e| f(e, a, b));
            if let Some(ui) = weak.upgrade() {
                publish_macro(&ui, s.view());
            }
        }
    };
    let insert = edit(|e, i, kind| {
        let kind = macros::KINDS.get(kind as usize).copied();
        if let Some(kind) = kind {
            e.insert(index(i), macros::new_step(kind));
        }
    });
    backend.on_macro_insert(insert);
    backend.on_macro_set_kind(edit(|e, i, kind| {
        if let Some(kind) = macros::KINDS.get(kind as usize) {
            e.set(index(i), macros::new_step(*kind));
        }
    }));
    let remove = edit(|e, i, _| e.remove(index(i)));
    backend.on_macro_remove(move |i| remove(i, 0));
    backend.on_macro_move(edit(|e, i, delta| e.shift(index(i), delta)));
    let repeat = edit(|e, n, _| e.set_repeat(n));
    backend.on_macro_repeat(move |n| repeat(n, 0));
    let (weak, s) = (ui.as_weak(), state.clone());
    backend.on_macro_set_step(move |i, step| {
        let mut s = s.lock().unwrap();
        s.edit(|e| e.set(index(i), macros::from_ui(&step)));
        if let Some(ui) = weak.upgrade() {
            publish_macro(&ui, s.view());
        }
    });
    let (weak, s) = (ui.as_weak(), state.clone());
    backend.on_macro_open(move |d, c, slot| {
        let mut s = s.lock().unwrap();
        s.open(&d, &c, index(slot));
        if let Some(ui) = weak.upgrade() {
            publish_macro(&ui, s.view());
        }
    });
    let (weak, s) = (ui.as_weak(), state.clone());
    backend.on_macro_discard(move || {
        let mut s = s.lock().unwrap();
        s.discard();
        if let Some(ui) = weak.upgrade() {
            publish_macro(&ui, s.view());
        }
    });
    let (weak, s, l) = (ui.as_weak(), state.clone(), link.clone());
    backend.on_macro_save(move || {
        let mut s = s.lock().unwrap();
        if let Some((d, c, value)) = s.save_value() {
            let mut link = l.lock().unwrap();
            link.set(&d, &c, value);
            let seq = link.sent;
            if let Some(e) = s.editor.as_mut() {
                e.saving = Some(seq);
            }
            if let Some(ui) = weak.upgrade() {
                // or the same words a second time would stay silent
                ui.global::<Backend>().set_applied("".into());
            }
        }
        if let Some(ui) = weak.upgrade() {
            publish_macro(&ui, s.view());
        }
    });
}

/// Maximizes a window that a small or scaled screen has no room for (#987). `None` while the
/// window doesn't know its screen. Call it once, when it's known whether the window is maximized
/// already: later the size is the user's.
fn fit_screen(ui: &AppWindow) -> Option<()> {
    const TITLE_AND_PANEL: f32 = 90.0;
    // not its size now: a tiling compositor makes it as high as the screen
    let (width, height) = (
        ui.get_usual_width(),
        ui.get_usual_height() + TITLE_AND_PANEL,
    );
    let scale = ui.window().scale_factor().into();
    ui.window().with_winit_window(|w| {
        let screen = w.current_monitor()?.size().to_logical::<f32>(scale);
        if (screen.width < width || screen.height < height) && !w.is_maximized() {
            w.set_maximized(true);
        }
        Some(())
    })?
}

/// Recording a macro (#550). The window's own events have a key's place on the keyboard, which
/// Slint's leave out, and come before Slint reacts to them.
fn record_callbacks(ui: &AppWindow, state: &Arc<Mutex<MacroState>>) {
    let (weak, s) = (ui.as_weak(), state.clone());
    ui.global::<Backend>().on_macro_record(move |on, pauses| {
        let mut s = s.lock().unwrap();
        if on {
            s.record(pauses);
        } else {
            s.stop("");
        }
        if let Some(ui) = weak.upgrade() {
            publish_macro(&ui, s.view());
        }
    });
    let (weak, s) = (ui.as_weak(), state.clone());
    let (mut fitted, mut focused) = (false, false);
    ui.window().on_winit_window_event(move |_, event| {
        match event {
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                let down = event.state.is_pressed();
                if record_key(&weak, &s, event.physical_key, down, event.repeat)
                    || event.repeat && presses(&event.logical_key)
                {
                    return EventResult::PreventDefault;
                }
            }
            WindowEvent::Focused(false) | WindowEvent::CloseRequested => {
                let mut s = s.lock().unwrap();
                if s.unfocused()
                    && let Some(ui) = weak.upgrade()
                {
                    publish_macro(&ui, s.view());
                }
            }
            WindowEvent::Focused(true) => {
                focused = false;
                if let Some(ui) = weak.upgrade() {
                    ui.window().with_winit_window(|w| w.request_redraw());
                }
            }
            // this comes before Slint sees it; the first of several has the place. A new scale comes
            // first: at the resize after it Slint has the new scale, but the old size in pixels.
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(ui) = weak.upgrade() {
                    let place = match event {
                        WindowEvent::Resized(size) => before_resize(&ui, size.width, size.height),
                        _ => {
                            // a maximized window gets smaller by that without a new size in pixels
                            close_popups(&ui);
                            place(&ui)
                        }
                    };
                    PLACE.set(waiting(&ui).or(place.map(|p| (p, 1))));
                }
            }
            WindowEvent::RedrawRequested => {
                if let Some(ui) = weak.upgrade() {
                    if let Some((was, times)) = PLACE.take() {
                        keep_place(&ui, was);
                        if times > 1 {
                            PLACE.set(Some((was, times - 1)));
                            ui.window().with_winit_window(|w| w.request_redraw());
                        }
                    }
                    let known = ui.window().with_winit_window(|w| {
                        // Hyprland says that it's maximized only just after giving the focus:
                        // surely known once it has shown a frame drawn with the focus
                        // (and on X11 a hidden window may still get frames)
                        let known = focused && w.has_focus() && ui.window().is_visible();
                        focused = w.has_focus();
                        if known && MAXIMIZE.take() {
                            // on X11 it may have been forgotten only after `present` (#1037)
                            if w.is_visible().is_some()
                                && !w.is_maximized()
                                && let Some(size) = SIZE.get()
                            {
                                // the page keeps its place over both steps, as in `present`
                                let place = place(&ui).map(|p| Place {
                                    whole: [false; 2],
                                    ..p
                                });
                                PLACE.set(place.map(|p| (p, 3)));
                                let size = size.to_physical(ui.window().scale_factor());
                                let size = winit::dpi::PhysicalSize::new(size.width, size.height);
                                let _ = w.request_inner_size(size);
                                focused = false; // no size counts before that is done
                            }
                            w.set_maximized(true);
                        } else if known && !w.is_maximized() && w.fullscreen().is_none() {
                            let size = w.inner_size().to_logical(ui.window().scale_factor().into());
                            SIZE.set(Some(slint::LogicalSize::new(size.width, size.height)));
                        }
                        if focused && !known || FRAMES.get() > 0 {
                            FRAMES.set(FRAMES.get().saturating_sub(1));
                            w.request_redraw();
                        }
                        known
                    });
                    if known == Some(true) && !fitted {
                        fitted = fit_screen(&ui).is_some();
                    }
                }
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

/// Whether a key presses the button that has the focus. Held down, it does so once: Slint's Button
/// takes every repeat as a press, and each may write to a device (#942). Kept from the whole
/// window, as pop-ups don't pass their keys through the page. The price: a held Space types one
/// space in a text field.
fn presses(key: &winit::keyboard::Key) -> bool {
    matches!(key.to_text(), Some("\r" | " "))
}

/// A key event of the window's: whether to keep it from Slint.
fn record_key(
    weak: &slint::Weak<AppWindow>,
    state: &Arc<Mutex<MacroState>>,
    key: PhysicalKey,
    down: bool,
    repeat: bool,
) -> bool {
    let at = Instant::now();
    let mut s = state.lock().unwrap();
    if !s.key(key, down, repeat, at) {
        return false;
    }
    if !repeat && let Some(ui) = weak.upgrade() {
        publish_macro(&ui, s.view());
    }
    if key == PhysicalKey::Code(KeyCode::Escape) && down && !repeat {
        let (weak, state) = (weak.clone(), state.clone());
        Timer::single_shot(record::STOP_HOLD, move || {
            let mut s = state.lock().unwrap();
            s.held_escape(at);
            if let Some(ui) = weak.upgrade() {
                publish_macro(&ui, s.view());
            }
        });
    }
    true
}

fn find(devices: &ModelRc<Device>, device: &str, control: &str) -> Option<Control> {
    devices
        .iter()
        .find(|d| d.id == device)
        .and_then(|d| d.controls.iter().find(|c| c.id == control))
}

/// The glue's end of the command channel. It numbers the commands it sends the way the worker
/// numbers what it receives (`worker::DeviceState::seq`; one FIFO channel, one sender), so a
/// reply tells which commands have run. With that it keeps, for each strip, every LED count it
/// has sent that the worker hasn't run yet: LED writes queued meanwhile run after them, and the
/// device ends at one of them (the last, or an earlier one if a later count is refused), so
/// they must stay below the smallest. Comparing counts instead would mistake an older reply for this one.
#[derive(Default)]
struct Link {
    tx: Option<Sender<Command>>,
    /// Commands sent so far: the number of the last one.
    sent: u64,
    /// device → the `DeviceState::version` its page has: each change goes with it, so the worker
    /// can refuse one made before the page showed what it would replace (#411).
    seen: HashMap<String, u64>,
    /// device → what quitting would lose there, by its last state (`Device::unsaved`). Not in its
    /// row, which is only written when something on the page changes.
    unsaved: HashMap<String, String>,
    /// (device, control) → the LedCounts sent and not run yet: (number, count)
    counts: HashMap<(String, String), Vec<(u64, usize)>>,
    /// (device, control) → the last value sent to a slider, a switch, a drop-down or a colour,
    /// with its number, until it has run: see `keep_open_values`.
    values: HashMap<(String, String), (u64, Value)>,
    /// A change's number → its device and control, until it has run: see `refused`.
    targets: BTreeMap<u64, (String, String)>,
    /// (device, control, key) → the number of the last action or value sent to that key (its
    /// position in a key map, its LED index otherwise), until it has run: the key shows as
    /// pending meanwhile.
    actions: HashMap<(String, String, usize), u64>,
    /// (device, control) → the number of the last press of an action button, until it has run.
    triggers: HashMap<(String, String), u64>,
    /// device → the per-key batch last applied to it: its last command's number, and the
    /// first refusal among its replies, which the banner keeps (see `Batch`).
    batches: HashMap<String, Batch>,
    /// What to say about a batch that has just run without an error (see `Batch::applied`).
    applied: String,
    /// The highest command number a reply has answered: below `written`, writes are queued.
    answered: u64,
    /// The number of the last write sent (any command but a Refresh or a Restore).
    written: u64,
    /// The last scene sent, with its number, until its report comes: each device it writes
    /// answers with that number before (#529).
    scene: Option<(u64, Scene)>,
    /// While closing: the number of the Refresh sent as a barrier. Its list means every
    /// earlier command has run, including writes to a device that never replies.
    closing: Option<u64>,
    /// The tray's Quit asked for the close, so keep-running doesn't hold it back.
    quitting: bool,
    /// "Quit anyway" was the answer about unsaved edits: `quitting` doesn't ask again.
    drop_edits: bool,
    /// "Close anyway": `finish` then stops at the next command boundary instead of draining.
    abandon: bool,
}

/// Said after a "Fill all" of the keys while its colours are only on the page.
const NOT_SENT: &str = "; Apply key colours sends them";

/// One "Apply to selected keys": a run of per-key writes to one device (key-map actions, or
/// one value for several keys). A refusal in it stays on the banner while the rest of the batch
/// runs, so the next key's success doesn't hide it, and after that until a later command
/// replies, the device is lost, or a refresh finds it older than `worker::READABLE` (#525).
#[derive(Default)]
struct Batch {
    /// The batch's first and last command numbers: a refusal from before it isn't its own.
    first: u64,
    last: u64,
    /// With when it came, or when the batch ended.
    error: Option<(DeviceState, String, Instant)>,
    /// Its writes' command numbers, and how many of them the device took.
    writes: Vec<u64>,
    done: usize,
    /// What a screen reader hears if all of it was taken: "Layer 1: applied to 3 keys".
    applied: String,
}

impl Batch {
    /// Whether a refresh after the batch leaves its error, as the worker does with one
    /// command's: `now` is the device's status in that refresh.
    fn stays(&self, now: Option<&Status>) -> bool {
        let Some((state, _, at)) = &self.error else {
            return false;
        };
        *state != DeviceState::Disconnected
            && now.is_some_and(|s| *s != Status::Disconnected)
            && at.elapsed() < worker::READABLE
    }
}

impl Link {
    fn send(&mut self, command: Command) -> Option<u64> {
        // a Restore gets no reply when no device can restore, so nothing may wait on it
        let write = !matches!(command, Command::Refresh | Command::Restore);
        let scene = match command {
            Command::Scene(scene) => Some(scene),
            _ => None,
        };
        self.tx.as_ref()?.send(command).ok()?;
        self.sent += 1;
        if let Some(scene) = scene {
            self.scene = Some((self.sent, scene));
        }
        if write {
            self.written = self.sent;
        }
        Some(self.sent)
    }

    fn set(&mut self, device: &str, control: &str, value: Value) {
        let count = match value {
            Value::LedCount(n) => Some(n),
            _ => None,
        };
        let action_key = match value {
            Value::Action(i, _) | Value::KeyGrid(i, _) | Value::KeyValue(i, _) => Some(i),
            _ => None,
        };
        let trigger = value == Value::Trigger;
        use Value::{Bool, Color, Index, Number};
        let open =
            matches!(value, Number(_) | Bool(_) | Index(_) | Color(_)).then(|| value.clone());
        let command = Command::Set {
            device: device.into(),
            control: control.into(),
            value,
            seen: self.seen.get(device).copied().unwrap_or(0),
        };
        let Some(seq) = self.send(command) else {
            return;
        };
        self.targets.insert(seq, (device.into(), control.into()));
        if let Some(n) = count {
            let key = (device.into(), control.into());
            self.counts.entry(key).or_default().push((seq, n));
        }
        if let Some(i) = action_key {
            self.actions.insert((device.into(), control.into(), i), seq);
        }
        if trigger {
            self.triggers.insert((device.into(), control.into()), seq);
        }
        if let Some(value) = open {
            let key = (device.into(), control.into());
            self.values.insert(key, (seq, value));
        }
    }

    /// The control whose change this reply answers, where that's known: not a scene's or a
    /// restore's writes. Writes merge only into a later one to the same control, whose number the
    /// reply has. Call it before `replied`.
    fn target(&self, update: &Update) -> Option<String> {
        let Update::Device(d) = update else {
            return None;
        };
        let target = self.targets.get(&d.seq).filter(|(id, _)| *id == d.id);
        target.map(|(_, control)| control.clone())
    }

    /// The control whose change this reply refuses, or "" where that isn't known (see `target`),
    /// as for a read that failed. `None` when it refuses nothing.
    fn refused(&self, update: &Update) -> Option<String> {
        let refused = matches!(update, Update::Device(d) if d.status != Status::Ok);
        refused.then(|| self.target(update).unwrap_or_default())
    }

    /// An update from before the last value sent to a control still has the old one. On the
    /// page it would put the widget back, and the next step from there would send a wrong value
    /// (#501). So the control keeps what was sent, until that has run. Call it after `replied`.
    fn keep_open_values(&self, update: &mut Update) {
        let states = match update {
            Update::Devices(all) => &mut all[..],
            Update::Device(d) | Update::Pushed(d) => std::slice::from_mut(d),
            Update::Scene { .. } => return,
        };
        for ((device, control), (_, value)) in &self.values {
            if let Some(d) = states.iter_mut().find(|d| d.id == *device) {
                // the control may be gone meanwhile, or have other options
                let _ = model::apply(&mut d.controls, control, value);
            }
        }
    }

    /// Starts a batch on `device`, ending at the last command sent so far.
    /// The commands `first..=sent` to `device` are one batch.
    /// A second batch on a device whose first is still running extends it, so the first
    /// one's refusal stays until both have run.
    fn batch(&mut self, device: &str, first: u64) {
        // a batch whose replies have all come is over: a new one starts clean
        let old = self
            .batches
            .remove(device)
            .filter(|b| b.last > self.answered);
        let mut batch = old.unwrap_or(Batch {
            first,
            ..Default::default()
        });
        batch.last = self.sent;
        batch.writes.extend(first..=self.sent);
        self.batches.insert(device.into(), batch);
    }

    /// Writes a value to every selected key, as one batch: a key's refusal stays on the banner
    /// past the next key's success.
    fn apply(&mut self, device: &str, control: &Control, value: impl Fn(usize) -> Value) {
        let first = self.sent + 1;
        for k in control.keys.iter().filter(|k| k.selected) {
            self.set(device, &control.id, value(index(k.led)));
        }
        self.batch(device, first);
        let n = self.sent + 1 - first;
        let noun = if control.of_buttons { "button" } else { "key" };
        let plural = if n == 1 { "" } else { "s" };
        let text = format!("{}: applied to {n} {noun}{plural}", control.spoken);
        self.batch_says(device, text);
    }

    /// What is said once the batch just started on `device` has run (see `Batch::applied`).
    fn batch_says(&mut self, device: &str, text: String) {
        let said = &mut self.batches.get_mut(device).unwrap().applied;
        if !said.is_empty() {
            said.push_str(". "); // the batch before, still running
        }
        *said += &text;
    }

    /// Writes every LED of a strip or of the keys, as one batch: one LED's error stays on the
    /// banner past the next one's success (#825).
    fn fill(&mut self, device: &str, control: &Control, rgb: Rgb) {
        let first = self.sent + 1;
        for led in leds(control) {
            self.led(device, &control.id, led, rgb, shown_leds(control));
        }
        self.batch(device, first);
        let n = self.sent + 1 - first;
        if n == 0 {
            return; // no LED left once the count on its way has run
        }
        let noun = if shown_leds(control).is_some() {
            "LED"
        } else {
            "key"
        };
        let plural = if n == 1 { "" } else { "s" };
        // the AK820, the one real device with such keys, has none of it until then
        let then = match control.kind {
            ControlKind::PerKey => NOT_SENT,
            _ => "",
        };
        self.batch_says(
            device,
            format!("{}: filled {n} {noun}{plural}{then}", control.spoken),
        );
    }

    fn action_pending(&self, device: &str, control: &str, key: usize) -> bool {
        self.actions
            .contains_key(&(device.into(), control.into(), key))
    }

    /// Writes one LED, unless it lies past the strip's count as the device will have it when
    /// the write runs. `shown` is the count the UI shows for a strip, `None` for per-key LEDs.
    fn led(&mut self, device: &str, control: &str, led: usize, rgb: Rgb, shown: Option<usize>) {
        if self.led_fits(device, control, led, shown) {
            self.set(device, control, Value::LedColor(led, rgb));
        }
    }

    fn led_fits(&self, device: &str, control: &str, led: usize, shown: Option<usize>) -> bool {
        let Some(shown) = shown else { return true };
        let key = (device.to_string(), control.to_string());
        let in_flight = self.counts.get(&key).into_iter().flatten();
        led < in_flight.fold(shown, |limit, &(_, n)| limit.min(n))
    }

    /// No write waits for its reply, nor a scene for its report (a periodic refresh doesn't
    /// count).
    fn idle(&self) -> bool {
        self.written <= self.answered && self.scene.is_none()
    }

    /// The close guard's barrier has been answered: every earlier command has run. A write sent
    /// since may still be queued: see `idle`.
    fn drained(&self) -> bool {
        self.closing.is_some_and(|barrier| self.answered >= barrier)
    }

    /// A reply to command n means commands 1..=n have run, whether it reports success or an
    /// error, so every count sent up to n is settled. A Refresh's list is not taken as one: the
    /// count's own reply follows anyway. A scene's reply, and each device update it sends
    /// (numbered like it), settles the same way, but the scene itself has run only with its
    /// reply.
    fn replied(&mut self, update: &Update) {
        let states = match update {
            Update::Devices(all) => &all[..],
            Update::Device(d) | Update::Pushed(d) => std::slice::from_ref(d),
            Update::Scene { .. } => &[],
        };
        for d in states {
            self.seen.insert(d.id.clone(), d.version);
            match &d.unsaved {
                Some(what) => self.unsaved.insert(d.id.clone(), what.clone()),
                None => self.unsaved.remove(&d.id),
            };
        }
        let seq = match update {
            // shortcut: an empty list carries no number; with no devices nothing can be
            // waiting on one, so take it as answering all sent. A number on the list would do.
            Update::Devices(all) => all.first().map_or(self.sent, |d| d.seq),
            Update::Device(d) => d.seq,
            Update::Scene { seq, .. } => *seq,
            // answers no command: its number is one already answered
            Update::Pushed(d) => {
                let over = |b: &Batch| b.last <= self.answered;
                if d.status == Status::Disconnected && self.batches.get(&d.id).is_some_and(over) {
                    self.batches.remove(&d.id);
                }
                return;
            }
        };
        self.answered = self.answered.max(seq);
        let part = matches!(update, Update::Device(_));
        self.scene = self.scene.filter(|&(n, _)| n > seq || part && n == seq);
        // a batch's refusal holds until something after the batch has replied
        let after = |b: &Batch, seq: u64| seq > b.last;
        match update {
            Update::Devices(all) => {
                let seq = all.first().map_or(0, |d| d.seq);
                let now = |id: &str| all.iter().find(|d| d.id == id).map(|d| &d.status);
                self.batches
                    .retain(|id, b| !after(b, seq) || b.stays(now(id)));
            }
            Update::Scene { seq, .. } => self.batches.retain(|_, b| !after(b, *seq)),
            Update::Device(d) => {
                if let Some(b) = self.batches.get_mut(&d.id) {
                    let (state, message) = status(&d.status, d.kind);
                    if after(b, d.seq) {
                        self.batches.remove(&d.id);
                    } else if state == DeviceState::Ok {
                        b.done += usize::from(b.writes.contains(&d.seq));
                    } else if d.seq >= b.first {
                        // the first one, but a device error outranks a refusal
                        let first = match b.error {
                            None => true,
                            Some((DeviceState::Refused, ..)) => !fine(state),
                            _ => false,
                        };
                        if first {
                            b.error = Some((state, message, Instant::now()));
                        }
                    }
                }
                // the count joins the message only now, so the time to read it starts here
                if let Some(b) = self.batches.get_mut(&d.id).filter(|b| d.seq == b.last) {
                    match &mut b.error {
                        Some((_, _, at)) => *at = Instant::now(),
                        None => {
                            self.applied = std::mem::take(&mut b.applied);
                            let save = |c: &model::Control| {
                                c.enabled && c.id.split('@').next() == Some("save")
                            };
                            // until then the mouse has none of it
                            if !self.applied.is_empty()
                                && d.kind == model::DeviceKind::Mouse
                                && d.controls.iter().any(save)
                            {
                                self.applied.push_str("; Save to mouse stores it");
                            }
                            // The colours the keys had already leave nothing to apply. Not asked
                            // of Apply: it's also off for 10 s after an upload.
                            let discard = |c: &model::Control| {
                                c.enabled && c.id.split('@').next() == Some("keys_discard")
                            };
                            if !d.controls.iter().any(discard) {
                                self.applied = self.applied.replace(NOT_SENT, "");
                            }
                        }
                    }
                }
            }
            Update::Pushed(_) => {}
        }
        let ran = match update {
            Update::Device(d) => d.seq,
            Update::Scene { seq, .. } => *seq,
            Update::Devices(_) | Update::Pushed(_) => return,
        };
        for pending in self.counts.values_mut() {
            pending.retain(|&(seq, _)| seq > ran);
        }
        self.counts.retain(|_, pending| !pending.is_empty());
        self.actions.retain(|_, &mut seq| seq > ran);
        self.triggers.retain(|_, &mut seq| seq > ran);
        self.values.retain(|_, (seq, _)| *seq > ran);
        self.targets.retain(|&seq, _| seq > ran);
    }
}

/// The grid editor follows what the device now holds for its key: staged cells stay, unknown
/// ones fill in (`GridState::follow`).
fn follow_grid(ui: &AppWindow, state: &mut GridState) {
    let backend = ui.global::<Backend>();
    let view = state.view();
    if let Some(control) = find(&backend.get_devices(), &view.device, &view.control) {
        state.follow(&control);
    }
    publish_grid(ui, state);
}

/// Shows the key-grid editor's state. Cells that stay as they are keep their model: a new one
/// at each reply would lay the page out anew, and rebuild a screen reader's tree of it (#928).
fn publish_grid(ui: &AppWindow, state: &GridState) {
    let backend = ui.global::<Backend>();
    let mut view = state.view();
    let shown = backend.get_grid_edit().cells;
    if shown.iter().eq(view.cells.iter()) {
        view.cells = shown;
    }
    backend.set_grid_edit(view);
}

/// The key-grid editor's callbacks. A disabled control (outside the AK820's Custom preset)
/// takes no pick and no write.
fn grid_callbacks(
    ui: &AppWindow,
    link: &Arc<Mutex<Link>>,
    state: &Arc<Mutex<GridState>>,
    found: impl Fn(&str, &str) -> Option<Control> + Clone + 'static,
) {
    let backend = ui.global::<Backend>();
    let publish = {
        let weak = ui.as_weak();
        move |s: &GridState| {
            if let Some(ui) = weak.upgrade() {
                publish_grid(&ui, s);
            }
        }
    };
    let (s, f, p) = (state.clone(), found.clone(), publish.clone());
    backend.on_grid_pick(move |d, c, key| {
        let Some(control) = f(&d, &c).filter(|c| !c.disabled) else {
            return;
        };
        let mut s = s.lock().unwrap();
        s.pick(&d, &control, index(key));
        p(&s);
    });
    let (s, f, p) = (state.clone(), found.clone(), publish.clone());
    backend.on_grid_set(move |cell, option| {
        let mut s = s.lock().unwrap();
        let view = s.view();
        if let Some(control) = f(&view.device, &view.control) {
            s.set(&control, index(cell), option);
        }
        p(&s);
    });
    let (s, l, f, p, weak) = (
        state.clone(),
        link.clone(),
        found.clone(),
        publish.clone(),
        ui.as_weak(),
    );
    backend.on_grid_apply(move || {
        let mut s = s.lock().unwrap();
        let view = s.view();
        let Some(control) = f(&view.device, &view.control).filter(|c| !c.disabled) else {
            return;
        };
        if let (Some((d, c, value)), Some(ui)) = (s.apply(&control), weak.upgrade()) {
            let backend = ui.global::<Backend>();
            backend.set_applied("".into()); // see on_set_selected_keys
            let mut link = l.lock().unwrap();
            link.set(&d, &c, value);
            let seq = link.sent;
            link.batch(&d, seq);
            link.batch_says(&d, format!("{}: applied to 1 key", control.spoken));
            s.sending(seq);
            mark_pending(&backend.get_devices(), &link);
        }
        p(&s);
    });
    let (s, p, weak) = (state.clone(), publish, ui.as_weak());
    backend.on_grid_discard(move || {
        let mut s = s.lock().unwrap();
        let view = s.view();
        if let Some(control) = found(&view.device, &view.control) {
            s.discard(&control);
        }
        p(&s);
        // not while an Apply runs: then nothing was dropped
        if let (true, false, Some(ui)) = (view.dirty, s.view().dirty, weak.upgrade()) {
            ui.global::<Backend>()
                .invoke_say("Changes discarded".into());
        }
    });
    backend.on_grid_names(|options, indices| {
        model(
            indices
                .iter()
                .map(|i| options.row_data(index(i)).unwrap_or_default()),
        )
    });
}

/// `load`'s result, or an error if it panicked: the picker waits for a result, and without
/// one it would stay on "Loading…" and refuse every later load.
fn reported<T>(path: &str, load: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(load))
        .unwrap_or_else(|_| Err(format!("Couldn't read {path}: the decoder failed.")))
}

/// Shows the staged picture and asks the UI to fetch sent previews again.
fn publish_picture(ui: &AppWindow, state: &PictureState) {
    let backend = ui.global::<Backend>();
    let mut view = state.view();
    // The same pixels keep their image: a new one at each reply would lay the page out anew, and
    // rebuild a screen reader's tree of it (#1017).
    let shown = backend.get_picture().preview;
    let both = shown.to_rgb8().zip(view.preview.to_rgb8());
    if both.is_some_and(|(a, b)| a.size() == b.size() && a.as_bytes() == b.as_bytes()) {
        view.preview = shown;
    }
    let said = picture_news(&backend.get_picture(), &view, |slot| {
        find(&backend.get_devices(), &view.device, &view.control)
            .and_then(|c| c.options.row_data(slot))
            .unwrap_or_default()
    });
    backend.set_picture(view);
    backend.set_picture_generation(state.generation);
    if !said.is_empty() {
        backend.invoke_say(said.into());
    }
}

/// What a screen reader hears as the picture picker goes from `old` to `new`: a line on the page
/// would be silent out of sight, and speak each time it's scrolled to (#1106).
fn picture_news(
    old: &crate::PictureEdit,
    new: &crate::PictureEdit,
    slot: impl Fn(usize) -> SharedString,
) -> String {
    let loaded = old.loading && !new.loading;
    let starts = new.loading && !old.loading; // its own error gives way to the slot's warning
    // the same one is the warning about a slot's broken picture: a load starts without its own error
    if !new.error.is_empty() && new.error != old.error && !starts {
        new.error.to_string()
    } else if loaded {
        "Picture loaded".into()
    } else if new.uploading && !old.uploading {
        format!("Uploading to {}…", slot(index(new.slot)))
    } else if old.uploading && !new.uploading && new.done {
        format!("Sent to {}.", slot(index(new.slot)))
    } else {
        String::new()
    }
}

/// The picture picker's callbacks: loading scales to the control's size; an upload is one
/// `Value::Picture`, refused by the model if the slot or size is wrong. A disabled control
/// (a screen cooling down after an upload) takes no upload; a load stays on this PC (#1120).
fn picture_callbacks(
    ui: &AppWindow,
    link: &Arc<Mutex<Link>>,
    state: &Arc<Mutex<PictureState>>,
    found: impl Fn(&str, &str) -> Option<Control> + Clone + 'static,
) {
    let backend = ui.global::<Backend>();
    let (weak, s, f) = (ui.as_weak(), state.clone(), found.clone());
    backend.on_picture_load(move |d, c, path| {
        let Some(control) = f(&d, &c) else { return };
        let Some(load) = s.lock().unwrap().begin_load(&d, &c, &path) else {
            return;
        };
        if let Some(ui) = weak.upgrade() {
            publish_picture(&ui, &s.lock().unwrap());
        }
        // decoding can take a while: off the UI thread, then back to it with the result
        let (w, h) = (control.cols as usize, control.rows as usize);
        let (weak, s) = (weak.clone(), s.clone());
        thread::spawn(move || {
            let result = reported(&path, || picture::load(&path, w, h));
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let mut s = s.lock().unwrap();
                s.loaded(load, result, w, h);
                publish_picture(&ui, &s);
            });
        });
    });
    let (weak, s, l, f) = (ui.as_weak(), state.clone(), link.clone(), found.clone());
    backend.on_picture_upload(move |d, c| {
        if f(&d, &c).is_none_or(|c| c.disabled) {
            return;
        }
        let mut s = s.lock().unwrap();
        if let Some((d, c, value)) = s.upload(&d, &c) {
            let mut link = l.lock().unwrap();
            link.set(&d, &c, value);
            let seq = link.sent;
            s.sending(seq);
        }
        if let Some(ui) = weak.upgrade() {
            publish_picture(&ui, &s);
        }
    });
    let (weak, s) = (ui.as_weak(), state.clone());
    backend.on_picture_choose(move |d, c, slot| {
        let mut s = s.lock().unwrap();
        s.choose(&d, &c, index(slot));
        if let Some(ui) = weak.upgrade() {
            publish_picture(&ui, &s);
        }
    });
    let s = state.clone();
    backend.on_picture_slot(move |d, c, _| s.lock().unwrap().chosen(&d, &c) as i32);
    let s = state.clone();
    backend.on_picture_sent(move |d, c, slot, _| s.lock().unwrap().sent(&d, &c, index(slot)));
}

/// The animation picker's callbacks, like the picture picker's. Cancelling is a plain trigger.
fn animation_callbacks(
    ui: &AppWindow,
    link: &Arc<Mutex<Link>>,
    state: &Arc<Mutex<AnimationState>>,
    found: impl Fn(&str, &str) -> Option<Control> + Clone + 'static,
) {
    let backend = ui.global::<Backend>();
    let idle = move |d: &str, c: &str| found(d, c).filter(|c| !c.on);
    let (weak, s, f) = (ui.as_weak(), state.clone(), idle.clone());
    backend.on_animation_load(move |d, c, path| {
        let Some(control) = f(&d, &c) else { return };
        let Some(load) = s.lock().unwrap().begin_load(&d, &c, &path) else {
            return;
        };
        if let Some(ui) = weak.upgrade() {
            ui.global::<Backend>()
                .set_animation(s.lock().unwrap().view());
        }
        let size = (control.cols as usize, control.rows as usize);
        let (max, frame_time) = (
            control.max as usize,
            Duration::from_secs_f32(control.step.max(0.0)),
        );
        let (weak, s) = (weak.clone(), s.clone());
        thread::spawn(move || {
            let result = reported(&path, || animation::load(&path, size, max));
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let mut s = s.lock().unwrap();
                s.loaded(load, result, frame_time);
                let view = s.view();
                let said = match view.error.as_str() {
                    "" => format!("Animation loaded. {}", view.facts),
                    error => error.into(),
                };
                let backend = ui.global::<Backend>();
                let ended = backend.get_animation().loading && !view.loading;
                backend.set_animation(view);
                if ended {
                    backend.invoke_say(said.into());
                }
            });
        });
    });
    let (weak, s, l) = (ui.as_weak(), state.clone(), link.clone());
    backend.on_animation_upload(move |d, c| {
        if idle(&d, &c).is_none_or(|c| c.disabled) {
            return;
        }
        let mut s = s.lock().unwrap();
        let Some(value) = s.upload(&d, &c) else {
            return;
        };
        let mut link = l.lock().unwrap();
        link.set(&d, &c, value);
        s.sending(link.sent);
        if let Some(ui) = weak.upgrade() {
            ui.global::<Backend>().set_animation(s.view());
        }
    });
}

/// Shows a batch's first refusal on its device's banner (see `Batch`). Only the status
/// and message change, so nothing is rebuilt.
fn hold_batch_errors(devices: &VecModel<Device>, link: &Link) {
    for (row, mut d) in devices.iter().enumerate() {
        let held = link.batches.get(d.id.as_str()).and_then(|b| {
            let (state, mut message, _) = b.error.clone()?;
            // at once: a long batch runs for minutes, and "Not changed" would be untrue (#933)
            let partial = b.done > 0;
            // once it has run, not at each reply: a screen reader reads the banner at each change
            if b.last <= link.answered && b.writes.len() > 1 {
                let all = b.writes.len();
                message += &format!(" ({} of {all} changes made)", b.done);
            }
            Some((state, message, partial))
        });
        // a refusal doesn't hide what a read found meanwhile
        if let Some((state, message, partial)) = held
            && (state != DeviceState::Refused || fine(d.state))
            && (d.state != state || d.message != message.as_str() || d.partial != partial)
        {
            (d.state, d.message, d.partial) = (state, message.into(), partial);
            devices.set_row_data(row, d);
        }
    }
}

/// Marks each key whose action or value the worker hasn't run yet (see `Link::actions`) and each
/// button that asks first and is still at work: those can take a minute (#766). Gives each strip
/// the LED count sent last, which its buttons count from (#508).
fn mark_pending(devices: &ModelRc<Device>, link: &Link) {
    for d in devices.iter() {
        for (row, mut c) in d.controls.iter().enumerate() {
            if c.kind == ControlKind::Strip {
                let key = (d.id.to_string(), c.id.to_string());
                let sent = link.counts.get(&key).and_then(|counts| counts.last());
                let count = sent.map_or(c.value as i32, |&(_, n)| n as i32);
                if c.sent_count != count {
                    c.sent_count = count;
                    d.controls.set_row_data(row, c);
                }
            }
        }
        for (row, mut c) in d.controls.iter().enumerate() {
            let key = (d.id.to_string(), c.id.to_string());
            let asks = c.kind == ControlKind::Action && !c.confirm.is_empty();
            let running = asks && link.triggers.contains_key(&key);
            if c.running != running {
                c.running = running;
                d.controls.set_row_data(row, c);
            }
        }
        use ControlKind::{KeyGrid, KeyMap, PerKeyValue};
        let per_key = |c: &Control| matches!(c.kind, KeyMap | KeyGrid | PerKeyValue);
        for c in d.controls.iter().filter(per_key) {
            for row in 0..c.keys.row_count() {
                let mut k = c.keys.row_data(row).unwrap();
                let pending = link.action_pending(&d.id, &c.id, index(k.led));
                if k.pending != pending {
                    k.pending = pending;
                    c.keys.set_row_data(row, k);
                }
            }
        }
    }
}

/// The LED indices of a per-key or strip control.
fn leds(c: &Control) -> Vec<usize> {
    match c.kind {
        ControlKind::PerKey | ControlKind::PerKeyValue => {
            c.keys.iter().map(|k| index(k.led)).collect()
        }
        _ => (0..index(c.value as i32)).collect(),
    }
}

/// The LED count the page shows for a strip; keys have none.
fn shown_leds(c: &Control) -> Option<usize> {
    (c.kind == ControlKind::Strip).then_some(c.value as usize)
}

/// A value from text, as accessibility (and e2e) set-value sends it: "#rrggbb" for colours,
/// an option or action name for choices, a number for per-key values. `i` is the LED or button index.
fn from_text(c: &Control, i: usize, text: &str) -> Option<Value> {
    let option = |names: &ModelRc<SharedString>| names.iter().position(|n| n == text.trim());
    Some(match c.kind {
        ControlKind::Color => Value::Color(parse_hex(text)?),
        ControlKind::Choice => Value::Index(option(&c.options)?),
        ControlKind::PerKey | ControlKind::Strip => Value::LedColor(i, parse_hex(text)?),
        ControlKind::PerKeyValue if c.options.row_count() > 0 => {
            Value::KeyValue(i, option(&c.options)? as f32)
        }
        ControlKind::PerKeyValue => Value::KeyValue(i, text.trim().parse().ok()?),
        ControlKind::KeyMap => {
            let options: Vec<String> = c.options.iter().map(|o| o.to_string()).collect();
            Value::Action(i, keymap::parse_action(text, &options, c.max as usize)?)
        }
        _ => return None,
    })
}

/// WCAG relative luminance of an sRGB colour, 0 (black) to 1 (white).
fn luminance(c: Rgb) -> f32 {
    let lin = |v: u8| {
        let v = v as f32 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
}

/// Black or white text, whichever contrasts more with `c`. They are equal at a luminance of
/// about 0.179, and the better one always reaches at least 4.58:1.
fn ink(c: Rgb) -> Color {
    if luminance(c) > 0.179 {
        Color::from_rgb_u8(0, 0, 0)
    } else {
        Color::from_rgb_u8(255, 255, 255)
    }
}

/// An action button's caption: its label without the note in brackets. Buttons neither wrap
/// nor elide, so a long caption ran past the page at a large font (#201); the label column
/// beside the button shows the whole label.
fn caption(label: &str) -> &str {
    label.split_once(" (").map_or(label, |(name, _)| name)
}

/// Accessible text for a colour; transparent is how the UI marks a colour the device can't report.
fn hex(c: Color) -> String {
    if c.alpha() == 0 {
        return "unknown".into();
    }
    format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue())
}

/// The key nearest to `keys[i]` in direction (dx, dy), by key centres: distance along the
/// direction counts most, so Down goes to the next row before it goes sideways.
fn neighbour(keys: &[Key], i: i32, dx: i32, dy: i32) -> i32 {
    let Some(from) = usize::try_from(i).ok().and_then(|i| keys.get(i)) else {
        return 0;
    };
    let centre = |k: &Key| (k.x + k.w / 2.0, k.y + k.h / 2.0);
    let (fx, fy) = centre(from);
    keys.iter()
        .enumerate()
        .filter_map(|(j, k)| {
            let (x, y) = centre(k);
            let (along, across) = if dx != 0 {
                ((x - fx) * dx as f32, (y - fy).abs())
            } else {
                ((y - fy) * dy as f32, (x - fx).abs())
            };
            // ahead, and not a key half a row to the side when moving along a row
            (along > 0.1 && (dx == 0 || across < 0.5)).then_some((j, along * 4.0 + across))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map_or(i, |(j, _)| j as i32)
}

fn parse_hex(text: &str) -> Option<Rgb> {
    let hex = text.trim().strip_prefix('#')?;
    // from_str_radix would accept a leading '+'
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(hex, 16).ok()?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

// Slint hands over ints; a negative one would be a UI bug, so it maps to an index no control accepts.
fn index(i: i32) -> usize {
    usize::try_from(i).unwrap_or(usize::MAX)
}

fn rgb(c: Color) -> Rgb {
    [c.red(), c.green(), c.blue()]
}

fn color([r, g, b]: Rgb) -> Color {
    Color::from_rgb_u8(r, g, b)
}

/// An unknown colour becomes transparent, which the UI shows as "—".
fn maybe(c: Option<Rgb>) -> Color {
    c.map(color).unwrap_or_default()
}

fn model<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from_iter(items))
}

/// Updates rows in place when the same devices come back, so open popups, scroll positions
/// and widget state survive a refresh; replaces the list only when devices come or go.
/// False when other devices came or went: every row is new then.
fn sync_devices(devices: &VecModel<Device>, new: Vec<Device>) -> bool {
    let same =
        devices.row_count() == new.len() && devices.iter().zip(&new).all(|(a, b)| a.id == b.id);
    if !same {
        devices.set_vec(new);
        return false;
    }
    for (i, d) in new.into_iter().enumerate() {
        sync_device(devices, i, d, None);
    }
    true
}

pub fn sync_all(ui: &AppWindow, devices: &VecModel<Device>, new: Vec<Device>) {
    for d in &new {
        hand_over_focus(ui, d, None);
    }
    if !sync_devices(devices, new) {
        // nothing on the new page has the focus (#1107)
        ui.global::<Backend>().invoke_forget_focus();
    }
}

pub fn sync_one(ui: &AppWindow, devices: &VecModel<Device>, new: Device, refused: Option<&str>) {
    hand_over_focus(ui, &new, refused);
    if let Some(i) = devices.iter().position(|d| d.id == new.id) {
        sync_device(devices, i, new, refused);
    }
}

/// Whether `a` can become `b` in place, as one row: the same control, and nothing a widget
/// would need a fresh instance for. A choice whose option list changed counts as a new control:
/// a ComboBox keeps its index across a model change, so only a fresh one shows the device's
/// selection. A key grid's shape is kept in place, so a change makes a new control too. A key map's
/// actions may change their names, not their number: a macro is empty or not (#1059).
fn compatible(a: &Control, b: &Control) -> bool {
    a.id == b.id
        && a.kind == b.kind
        && (a.options.iter().eq(b.options.iter())
            || a.kind == ControlKind::KeyMap && a.options.row_count() == b.options.row_count())
        && a.grid_rows.iter().eq(b.grid_rows.iter())
        && a.grid_cols.iter().eq(b.grid_cols.iter())
        && a.grid_allowed
            .iter()
            .map(|c| c.iter().collect::<Vec<_>>())
            .eq(b.grid_allowed.iter().map(|c| c.iter().collect::<Vec<_>>()))
}

/// `c`, keeping `old`'s nested models where they still hold, so repeaters don't rebuild: a
/// rebuilt row loses keyboard focus and closes its popup. A ComboBox given a new model would
/// also reset an unknown (-1) selection to the first option. The options, a key grid's shape
/// and its cells and keys are kept (the last two updated in place); step kinds and
/// slot names are kept only while unchanged, and a change gets a new model (#245, #276).
fn merged(old: Control, mut c: Control) -> Control {
    c.options = update_rows(&old.options, c.options, |_, _| {});
    c.running = old.running; // until mark_pending
    // A macro's step kinds feed every step row's kind drop-down: a new list made a ComboBox
    // reassign its index, which broke the row's binding, so after a move it showed the old
    // step's kind (#245).
    if old.step_kinds.iter().eq(c.step_kinds.iter()) {
        c.step_kinds = old.step_kinds;
    }
    // Slot names (a macro's "4 steps") only change after a write: a new model then, as the
    // closed drop-down shows the text it copied when picked, and an in-place row update left it
    // stale (#276).
    if old.slots.iter().eq(c.slots.iter()) {
        c.slots = old.slots;
    }
    // a key grid's names and rules don't change; its cells update in place
    (c.grid_rows, c.grid_cols, c.grid_allowed) =
        (old.grid_rows, old.grid_cols, old.grid_allowed.clone());
    c.cells = update_rows(&old.cells, c.cells, |_, _| {});
    // Selection and the pending mark live only in the UI; mark_pending recalculates the latter
    // after the sync.
    c.keys = update_rows(&old.keys, c.keys, |o, n| {
        n.selected = o.selected;
        n.pending = o.pending;
    });
    c
}

/// Whether `a` keeps its row as it becomes `b`. The control whose change was refused (`refused`,
/// see `Link::refused`; any control for "") gets a new one, as its widget shows the refused value,
/// and the others keep what the user is doing in them (#964). Not one that stages what it writes,
/// for the keys selected in it: it shows no refused value, and the selection and what was picked
/// serve the next try (#941). Nor a strip or a key picture: they paint into the model, which gets
/// the device's colours back, and a refused "Fill all" is one refusal for each LED (#1106). Nor the
/// macros: their editor is in macros.rs, and a new row is too short for the page's place until it
/// has the steps (#1131).
fn stays(a: &Control, b: &Control, refused: Option<&str>) -> bool {
    use ControlKind::{KeyMap, Macros, PerKey, PerKeyValue, Strip};
    let keeps = matches!(a.kind, KeyMap | PerKeyValue | Strip | PerKey | Macros);
    let stale = refused.is_some_and(|c| c.is_empty() || a.id == c);
    compatible(a, b) && (!stale || keeps)
}

/// Whether the controls that stay keep their order; if not, every row is built anew.
fn in_order(old: &[Control], fresh: &[Control], refused: Option<&str>) -> bool {
    let kept = |list: &[Control], other: &[Control]| -> Vec<SharedString> {
        list.iter()
            .filter(|c| other.iter().any(|o| stays(c, o, refused)))
            .map(|c| c.id.clone())
            .collect()
    };
    kept(old, fresh) == kept(fresh, old)
}

/// Turns `controls` into `fresh` in place (#272): a control that stays keeps its row, updated
/// through `merged`, so a focused one keeps the focus when others appear or go (a choice that
/// shows other controls); the rest are removed or inserted. False, with nothing changed, when
/// the controls that stay changed their order: the caller then replaces the whole list.
fn reshape(controls: &VecModel<Control>, fresh: Vec<Control>, refused: Option<&str>) -> bool {
    let old: Vec<Control> = controls.iter().collect();
    if !in_order(&old, &fresh, refused) {
        return false;
    }
    for i in (0..controls.row_count()).rev() {
        if !fresh.iter().any(|o| stays(&old[i], o, refused)) {
            controls.remove(i);
        }
    }
    for (i, c) in fresh.into_iter().enumerate() {
        match controls.row_data(i) {
            Some(old) if stays(&old, &c, refused) => controls.set_row_data(i, merged(old, c)),
            _ => controls.insert(i, c),
        }
    }
    true
}

/// Before a reply that may build rows of a device's page anew (`sync_device`): the control that
/// has the focus now gets it back in its new row (#655). Not one that the reply no longer has, or
/// that is off now: it would take the focus from elsewhere when it comes back, so it's forgotten.
/// Without a refusal too, or its name would wait for the next one (#1107). One whose row stays
/// keeps the focus by itself: a request for it would wait, and take the focus whenever its row is
/// new one day (#954).
fn hand_over_focus(ui: &AppWindow, new: &Device, refused: Option<&str>) {
    let backend = ui.global::<Backend>();
    let focused = backend.get_focused();
    let here = focused.starts_with(&format!("{}/", new.id));
    let gone = |c: &Control| {
        let shown = backend.get_devices().iter().find(|d| d.id == new.id);
        let old: Vec<_> = shown.iter().flat_map(|d| d.controls.iter()).collect();
        let fresh: Vec<_> = new.controls.iter().collect();
        !old.iter().any(|o| stays(o, c, refused)) || !in_order(&old, &fresh, refused)
    };
    let mut all = new.controls.iter();
    let control = all.find(|c| in_control(&focused, &new.id, &c.id));
    if refused.is_none() && (!here || control.as_ref().is_some_and(|c| !gone(c))) {
        return;
    }
    let control = control.filter(|c| !c.disabled);
    if control.is_none() && here {
        backend.set_focused("".into());
    }
    // A refusal just before may have asked already, also another device's (#991): its new row
    // doesn't exist until the next frame.
    let waits = backend.get_refocus() == focused;
    let new_row = match control {
        Some(c) => waits || gone(&c),
        None => waits && !here,
    };
    backend.set_refocus(if new_row { focused } else { "".into() });
    backend.set_pressed("".into()); // its new row stands where the page was kept
}

/// Whether the accessible id `focused` ("device/control" or "device/control/part") belongs to the
/// device's `control`.
fn in_control(focused: &str, device: &str, control: &str) -> bool {
    let id = focused
        .strip_prefix(device)
        .and_then(|f| f.strip_prefix('/'));
    id.and_then(|id| id.strip_prefix(control))
        .is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

/// `refused`: this is the worker's reply to a change that failed (`Link::refused`), not a
/// periodic refresh.
fn sync_device(devices: &VecModel<Device>, row: usize, mut new: Device, refused: Option<&str>) {
    let Some(old) = devices.row_data(row) else {
        return;
    };
    // A failed write rebuilds the row, so the widget drops the value the device refused. A refresh
    // doesn't: that would close popups on a device in error every 30 s.
    if let Some(controls) = old.controls.as_any().downcast_ref::<VecModel<Control>>()
        && reshape(controls, new.controls.iter().collect(), refused)
    {
        new.controls = old.controls.clone();
    }
    if new.controls != old.controls
        || new.name != old.name
        || new.state != old.state
        || new.message != old.message
        || new.reading != old.reading
    {
        devices.set_row_data(row, new);
    }
}

/// Writes `new`'s rows into `old` and returns `old`, when both have the same length;
/// otherwise returns `new`. `keep` copies UI-only state from each old row to the new one.
fn update_rows<T: Clone + PartialEq + 'static>(
    old: &ModelRc<T>,
    new: ModelRc<T>,
    keep: impl Fn(&T, &mut T),
) -> ModelRc<T> {
    if old.row_count() != new.row_count() {
        return new;
    }
    for (i, mut n) in new.iter().enumerate() {
        let o = old.row_data(i).unwrap();
        keep(&o, &mut n);
        if n != o {
            old.set_row_data(i, n);
        }
    }
    old.clone()
}

/// What to do about a device this user may not open (README, "Device permissions").
const NO_PERMISSION: &str = "If you have just installed RGB GUI, reboot, or log out and back in. \
     If that doesn't help, the device rules are missing: see \"Device permissions\" in the README \
     (\"Open repository\" under About RGB GUI).";

const NOT_FOUND: &str = "RGB GUI looks for it again every 30 seconds, on the same USB port. \
     If you plugged it into another port, restart RGB GUI.";

/// Of a part that nobody plugs into another port.
const PART_NOT_FOUND: &str = "RGB GUI looks for it again every 30 seconds.";

const TRY_AGAIN: &str = "If you just changed something, check it and try again.";

/// The banner's state and message. Drivers write messages in lowercase ("set the key's mode
/// to DKS first"), and the banner shows them as a sentence.
fn status(s: &Status, kind: model::DeviceKind) -> (DeviceState, String) {
    let sentence = |m: &str| {
        let mut c = m.chars();
        c.next()
            .map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
    };
    match s {
        Status::Ok => (DeviceState::Ok, String::new()),
        Status::Refused(m) => (DeviceState::Refused, sentence(m)),
        // the system's own words, from a write or a read, name no next step; a driver's own
        // advice comes after them
        Status::Error(m) if m.contains("(os error") && m.ends_with(')') => {
            (DeviceState::Error, format!("{}.\n{TRY_AGAIN}", sentence(m)))
        }
        Status::Error(m) => (DeviceState::Error, sentence(m)),
        // only the system's own error: a driver's guard may refuse with the same kind
        Status::PermissionDenied(m) if m.contains("(os error") => (
            DeviceState::Permission,
            format!("{}.\n{NO_PERMISSION}", sentence(m)),
        ),
        Status::PermissionDenied(m) => (DeviceState::Permission, sentence(m)),
        Status::Disconnected => {
            use model::DeviceKind::{Gpu, Motherboard, Ram};
            let part = matches!(kind, Gpu | Motherboard | Ram);
            let message = if part { PART_NOT_FOUND } else { NOT_FOUND };
            (DeviceState::Disconnected, message.into())
        }
    }
}

/// A device list's rows. The worker's first list comes before any device is read (#226), so
/// its rows are marked reading; each device's own update then brings its controls and clears it.
fn rows(list: Vec<worker::DeviceState>, first: bool) -> Vec<Device> {
    let row = |d| Device {
        reading: first,
        ..device(d)
    };
    list.into_iter().map(row).collect()
}

fn device(mut d: worker::DeviceState) -> Device {
    let (state, message) = status(&d.status, d.kind);
    mark_empty_macros(&mut d.controls);
    let mut controls: Vec<Control> = d.controls.into_iter().map(control).collect();
    note_unavailable(&mut controls);
    name_repeats(&mut controls);
    let of_buttons = d.kind == model::DeviceKind::Mouse;
    controls.iter_mut().for_each(|c| c.of_buttons = of_buttons);
    Device {
        detail: d.id.clone().into(),
        id: d.id.into(),
        name: d.name.into(),
        state,
        message: message.into(),
        partial: false,
        controls: model(controls),
        reading: false,
    }
}

/// Says in the lists of actions which macros are empty, as the macros' own slots do (#1059). A
/// macro is there under its name, alone or with how it plays: "Macro 4 (repeat)".
fn mark_empty_macros(controls: &mut [model::Control]) {
    let empty: Vec<String> = controls
        .iter()
        .filter_map(|c| match &c.kind {
            Kind::Macros { macros, .. } => Some(macros),
            _ => None,
        })
        .flatten()
        .filter(|m| m.steps.as_ref().is_some_and(Vec::is_empty))
        .map(|m| m.name.clone())
        .collect();
    for c in controls {
        if let Kind::KeyMap { options, .. } = &mut c.kind {
            for o in options {
                if empty.iter().any(|m| m == o.split(" (").next().unwrap()) {
                    o.push_str(" — empty");
                }
            }
        }
    }
}

/// Puts why a group's controls are off on the first one that is, each reason once: the page shows
/// it above that row, so it never moves a switch before it that turns them on (#782). A key map
/// and a key grid say it under their own keys, where there's always a line: a note that comes and
/// goes while the layers load would move the page (#469). For values per key only a screen reader
/// hears it, at each key.
fn note_unavailable(controls: &mut [Control]) {
    for group in controls.chunk_by_mut(|a, b| a.group == b.group) {
        let mut notes: Vec<String> = Vec::new();
        let own_line = |c: &Control| {
            use ControlKind::{KeyGrid, KeyMap, PerKeyValue};
            matches!(c.kind, KeyMap | KeyGrid | PerKeyValue)
        };
        let noted = |c: &&Control| !c.unavailable.is_empty() && !own_line(c);
        for c in group.iter().filter(noted) {
            let note = format!("Unavailable: {}", c.unavailable);
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
        if let Some(first) = group.iter_mut().find(|c| noted(&&**c)) {
            first.group_note = notes.join("\n").into();
        }
    }
}

/// Puts the group in front of the spoken labels of groups that share one, such as "Effect" of
/// each zone: with Tab, nobody hears the headings between them (#642). All of such a group's
/// labels, or a zone's "Colour" would have no zone while the others show none (#914).
fn name_repeats(controls: &mut [Control]) {
    let labels: Vec<_> = controls
        .iter()
        .map(|c| (c.group.clone(), c.label.clone()))
        .collect();
    let repeats = |l: &SharedString| labels.iter().filter(|(_, o)| o == l).count() > 1;
    let shares = |g: &SharedString| labels.iter().any(|(o, l)| o == g && repeats(l));
    for c in controls
        .iter_mut()
        .filter(|c| !c.group.is_empty() && shares(&c.group))
    {
        c.spoken = format!("{}, {}", c.group, c.label).into();
    }
}

/// Whether a screen reader speaks the changes of the readout `id`: those that say how something
/// ended or what went wrong. Not the values a refresh changes (temperatures, speeds, batteries),
/// nor how a restore ended: `restore_ended` says that.
fn announced(id: &str) -> bool {
    matches!(
        id,
        "status"
            | "steam"
            | "connection"
            | "macro_note"
            | "fand:failsafe"
            | "keys_state"
            | "reset_unrestored"
    ) || id.ends_with(".state")
}

fn control(c: model::Control) -> Control {
    let mut out = Control {
        id: c.id.into(),
        spoken: c.label.clone().into(),
        label: c.label.into(),
        group: c.group.unwrap_or_default().into(),
        disabled: !c.enabled,
        unavailable: c.unavailable.unwrap_or_default().into(),
        help: c.help.unwrap_or_default().into(),
        confirm: c.confirm.unwrap_or_default().into(),
        ..Default::default()
    };
    match c.kind {
        Kind::Color(v) => {
            out.kind = ControlKind::Color;
            out.color = maybe(v);
        }
        Kind::Choice { options, index } => {
            out.kind = ControlKind::Choice;
            out.options = model(options.into_iter().map(SharedString::from));
            out.index = index.map_or(-1, |i| i as i32);
        }
        Kind::Slider {
            value,
            min,
            max,
            step,
            unit,
        } => {
            out.kind = ControlKind::Slider;
            out.unknown = value.is_nan();
            out.value = if value.is_nan() { min } else { value };
            (out.min, out.max, out.step) = (min, max, step);
            out.unit = unit.into();
        }
        Kind::Toggle(on) => {
            out.kind = ControlKind::Toggle;
            out.on = on.unwrap_or(false);
            out.unknown = on.is_none();
        }
        Kind::Action => {
            out.kind = ControlKind::Action;
            out.text = caption(&out.label).into();
        }
        Kind::Readout(text) => {
            out.kind = ControlKind::Readout;
            out.copyable = text.contains("sudo ");
            out.text = text.into();
        }
        Kind::PerKey { keys, colors } => {
            out.kind = ControlKind::PerKey;
            (out.cols, out.rows) = extent(&keys);
            out.keys = named(keys.into_iter().map(|k| Key {
                color: maybe(colors.get(k.led_index).copied().flatten()),
                ..key(k)
            }));
        }
        Kind::PerKeyValue {
            keys,
            values,
            min,
            max,
            step,
            unit,
            options,
        } => {
            out.kind = ControlKind::PerKeyValue;
            (out.cols, out.rows) = extent(&keys);
            (out.min, out.max, out.step) = (min, max, step);
            out.unit = unit.into();
            out.options = model(options.into_iter().map(SharedString::from));
            out.keys = named(keys.into_iter().map(|k| {
                // NaN (or no entry) means the device can't report this key's value.
                let value = values.get(k.led_index).copied().unwrap_or(f32::NAN);
                Key {
                    value: if value.is_nan() { 0.0 } else { value },
                    known: !value.is_nan(),
                    ..key(k)
                }
            }));
        }
        Kind::Strip {
            led_count,
            max_leds,
            colors,
        } => {
            out.kind = ControlKind::Strip;
            out.value = led_count as f32;
            out.sent_count = led_count as i32; // until mark_pending
            out.max = max_leds as f32;
            out.colors = model(colors.into_iter().map(maybe));
        }
        Kind::KeyMap {
            keys,
            actions,
            options,
            max_keys,
        } => {
            out.kind = ControlKind::KeyMap;
            (out.cols, out.rows) = extent(&keys);
            out.max = max_keys as f32;
            out.keys = named(keys.into_iter().enumerate().map(|(i, k)| Key {
                text: keymap::action_text(actions.get(i).and_then(Option::as_ref), &options).into(),
                // key maps are indexed by position; led_index may repeat (the knob)
                led: i as i32,
                ..key(k)
            }));
            out.options = model(options.into_iter().map(SharedString::from));
        }
        Kind::Macros {
            macros,
            steps,
            buttons,
            max_bytes,
            max_total,
            size,
            ..
        } => {
            out.kind = ControlKind::Macros;
            out.slots = model(macros::summaries(&macros));
            out.move_limit = macros::move_limit(&size, &steps);
            out.step_kinds = model(steps.into_iter().map(macros::kind_index));
            out.buttons = buttons.into();
            out.max = max_bytes as f32;
            // 0 there: not shown
            out.max_total = if max_total == usize::MAX {
                0.0
            } else {
                max_total as f32
            };
        }
        Kind::Picture {
            width,
            height,
            slots,
        } => {
            out.kind = ControlKind::Picture;
            out.options = model(slots.into_iter().map(SharedString::from));
            (out.cols, out.rows) = (width.into(), height.into());
        }
        Kind::Animation {
            width,
            height,
            max_frames,
            frame_time,
            progress,
            note,
        } => {
            out.kind = ControlKind::Animation;
            (out.cols, out.rows) = (width.into(), height.into());
            (out.max, out.step) = (max_frames as f32, frame_time.as_secs_f32());
            out.on = progress.is_some();
            out.text = note.into();
            if let Some((sent, all, frames)) = progress {
                out.value = sent as f32 / all.max(1) as f32;
                out.text = animation::progress(sent, all, frame_time, frames).into();
            }
        }
        Kind::KeyGrid {
            keys,
            rows,
            cols,
            options,
            allowed,
            values,
        } => {
            out.kind = ControlKind::KeyGrid;
            (out.cols, out.rows) = extent(&keys);
            let n = rows.len() * cols.len();
            out.keys = named(keys.into_iter().enumerate().map(|(i, k)| {
                Key {
                    text: match values.get(i) {
                        Some(Some(_)) => "set",
                        _ => "—",
                    }
                    .into(),
                    // indexed by position, as key maps are
                    led: i as i32,
                    ..key(k)
                }
            }));
            out.cells = model(values.iter().flat_map(|v| match v {
                Some(cells) => cells.iter().map(|&c| i32::from(c)).collect::<Vec<_>>(),
                None => vec![-1; n],
            }));
            // an empty list allows every option: spell it out for the widget
            let all: Vec<i32> = (0..options.len() as i32).collect();
            out.grid_allowed = model((0..cols.len()).map(|c| match allowed.get(c) {
                Some(a) if !a.is_empty() => model(a.iter().map(|&o| o as i32)),
                _ => model(all.clone()),
            }));
            out.grid_rows = model(rows.into_iter().map(SharedString::from));
            out.grid_cols = model(cols.into_iter().map(SharedString::from));
            out.options = model(options.into_iter().map(SharedString::from));
        }
    }
    out
}

/// The keys with their names: the label, with the side where two keys share one (Shift, Ctrl).
fn named(keys: impl Iterator<Item = Key>) -> ModelRc<Key> {
    let mut keys: Vec<Key> = keys.collect();
    let places: Vec<_> = keys.iter().map(|k| (k.label.clone(), k.x)).collect();
    for k in &mut keys {
        let twins: Vec<f32> = (places.iter().filter(|p| p.0 == k.label))
            .map(|p| p.1)
            .collect();
        k.name = match twins[..] {
            [a, b] if a != b && k.x == a.min(b) => format!("Left {}", k.label).into(),
            [a, b] if a != b => format!("Right {}", k.label).into(),
            _ => k.label.clone(),
        };
    }
    model(keys)
}

fn key(k: model::Key) -> Key {
    Key {
        label: k.label.into(),
        led: k.led_index as i32,
        x: k.x,
        y: k.y,
        w: k.w,
        h: k.h,
        ..Default::default()
    }
}

/// Layout width and height in key units, which the keyboard widget sizes itself by.
fn extent(keys: &[model::Key]) -> (f32, f32) {
    keys.iter().fold((0.0, 0.0), |(w, h), k| {
        (f32::max(w, k.x + k.w), f32::max(h, k.y + k.h))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ids stand in the drivers' own code: one that is renamed there fails here.
    #[test]
    fn outcomes_are_announced_and_values_are_not() {
        let fans = include_str!("devices/fans.rs");
        let g733 = include_str!("devices/g733.rs");
        let sound = include_str!("devices/g733_sound.rs");
        let g502 = include_str!("devices/g502.rs");
        let steam = include_str!("devices/steam_controller.rs");
        let card = include_str!("devices/gigabyte_rtx4060ti.rs");
        let ak820 = include_str!("devices/ajazz_ak820_max.rs");
        for (driver, id, spoken) in [
            (fans, "{FAN}{id}.state", true),
            (fans, "fand:failsafe", true),
            (g733, "status", true),
            (sound, "status", true),
            (g502, "status", true),
            (g502, "macro_note", true),
            (card, "status", true),
            (ak820, "keys_state", true),
            (ak820, "reset_unrestored", true),
            (ak820, "restore_note", false), // see `restore_ended`
            (ak820, "restore_left", false),
            (ak820, "reset_backup", false),
            (ak820, "screen_state", false), // the upload's own lines are spoken
            (ak820, "keymap_state", false), // counts while the keymap loads
            (fans, "{FAN}{id}.duty", false),
            (fans, "{FAN}{id}.custom", false),
            (g733, "battery", false),
            (g502, "battery", false),
            (steam, "battery", false),
            (steam, "steam", true),
            (steam, "connection", true),
        ] {
            let code: String = driver.split_whitespace().collect();
            let made = [
                format!("Control::new(\"{id}\","),
                format!("Control::new(&format!(\"{id}\"),"),
                format!("letid=format!(\"{id}\");"),
                format!("readout(\"{id}\","),
            ];
            assert!(made.iter().any(|m| code.contains(m)), "{id}: renamed?");
            assert_eq!(announced(id), spoken, "{id}");
        }
    }

    #[test]
    fn a_macro_is_said_to_be_saved_once_the_device_has_it() {
        let shown = |saving, dirty| crate::MacroEdit {
            device: "d".into(),
            name: "Macro 2".into(),
            saving,
            dirty,
            ..Default::default()
        };
        let reply = |id: &str, kind| {
            Update::Device(worker::DeviceState {
                id: id.into(),
                name: "D".into(),
                kind,
                status: worker::Status::Ok,
                unsent: false,
                unsaved: None,
                controls: vec![],
                seq: 1,
                version: 0,
            })
        };
        use model::DeviceKind::{Keyboard, Mouse};
        let (sent, done) = (shown(true, true), shown(false, false));
        let said = |before, after, update| macro_saved(before, after, &update);
        let saved = said(&sent, &done, reply("d", Keyboard));
        assert_eq!(saved.as_deref(), Some("Macro 2: saved"));
        // still on its way; refused, where the banner speaks; nothing was sent
        assert_eq!(said(&sent, &sent, reply("d", Keyboard)), None);
        let refused = shown(false, true);
        assert_eq!(said(&sent, &refused, reply("d", Keyboard)), None);
        assert_eq!(said(&done, &done, reply("d", Keyboard)), None);
        // the mouse has it at once, and its Status line says nothing about it (#1104)
        let saved = said(&sent, &done, reply("d", Mouse));
        assert_eq!(saved.as_deref(), Some("Macro 2: saved"));
        assert_eq!(said(&sent, &done, reply("other", Keyboard)), None);
    }

    #[test]
    fn a_status_that_changed_while_the_device_was_gone_is_said() {
        let state = |state, reading, text: &str| Device {
            id: "d".into(),
            state,
            reading,
            controls: super::model([control(model::Control::new(
                "status",
                "Status",
                Kind::Readout(text.into()),
            ))]),
            ..Default::default()
        };
        let said = |before, after| {
            new_outcomes(outcome_lines(before)?, outcome_lines(after)?).map(String::from)
        };
        use DeviceState::{Disconnected, Ok};
        let gone = |reading| state(Disconnected, reading, "Unsaved changes");
        let lights = "Unsaved changes; the lights may not show them until you save";
        assert_eq!(
            said(gone(false), state(Ok, false, lights)),
            Some(format!("Status: {lights}"))
        );
        assert_eq!(said(gone(false), state(Ok, false, "Unsaved changes")), None);
        assert_eq!(said(gone(true), state(Ok, false, lights)), None, "first");
    }

    #[test]
    fn a_device_that_is_back_is_said() {
        let state = |state, reading, ids: &[&str]| Device {
            id: "d".into(),
            name: "D".into(),
            state,
            reading,
            controls: super::model(
                (ids.iter())
                    .map(|&id| {
                        let kind = match id {
                            "status" => Kind::Readout("Headset off".into()),
                            _ => Kind::Toggle(None),
                        };
                        let c = model::Control::new(id, id, kind);
                        control(if id == "greyed" {
                            c.unavailable(Some("off"))
                        } else {
                            c
                        })
                    })
                    .collect::<Vec<_>>(),
            ),
            ..Default::default()
        };
        let said = |before: Device, after: Device| back(away(&before)?, &after).map(String::from);
        use DeviceState::{Disconnected, Error, Ok, Refused};
        let ready = Some("D: ready again".to_string());
        let on = || state(Ok, false, &["light"]);
        let off = || state(Ok, false, &["status", rgbgui::restore::TOGGLE]);
        let unplugged = |reading| state(Disconnected, reading, &["light"]);
        assert_eq!(said(unplugged(false), on()), ready);
        assert_eq!(said(off(), on()), ready, "the headset is on again");
        assert_eq!(said(unplugged(false), off()), None, "its receiver alone");
        assert_eq!(said(unplugged(false), state(Ok, false, &["greyed"])), None);
        assert_eq!(said(unplugged(true), on()), None, "the app's start");
        assert_eq!(said(unplugged(false), unplugged(false)), None);
        assert_eq!(said(on(), on()), None);
        for ended in [Refused, Error] {
            assert_eq!(said(state(ended, false, &["light"]), on()), None);
        }
        let saved = || state(Ok, false, &["status", "light"]);
        assert_eq!(said(saved(), saved()), None, "a mouse always has one");
        let other = Device {
            id: "e".into(),
            ..on()
        };
        assert_eq!(said(unplugged(false), other), None, "another page");
    }

    #[test]
    fn each_restore_that_ends_is_said() {
        let reply = |id: &str, status, rows: &[(&str, &str, &str)]| worker::DeviceState {
            id: id.into(),
            name: "D".into(),
            kind: model::DeviceKind::Keyboard,
            status,
            unsent: false,
            unsaved: None,
            controls: (rows.iter())
                .map(|&(id, label, text)| {
                    model::Control::new(id, label, Kind::Readout(text.into()))
                })
                .collect(),
            seq: 1,
            version: 0,
        };
        let ok = || Status::Ok;
        let same = [("restore_note", "Restore", "Changes restored: 0")];
        let left = ("restore_left", "Not restored", "macro 4");
        let shown = super::model([
            device(reply("d", ok(), &same)),
            device(reply("new", ok(), &[])),
        ]);
        let said = |target, state| {
            let said = restore_ended(&shown, target, &Update::Device(state));
            said.map(String::from)
        };
        let restore = Some("factory_restore");
        let line = Some("Restore: Changes restored: 0".to_string());
        assert_eq!(said(restore, reply("new", ok(), &same)), line, "the first");
        assert_eq!(
            said(restore, reply("d", ok(), &same)),
            line,
            "the same again"
        );
        assert_eq!(
            said(restore, reply("d", ok(), &[same[0], left])).unwrap(),
            "Restore: Changes restored: 0. Not restored: macro 4"
        );
        // refused before it began, with the old result and with none; stopped on the way
        let error = || Status::Error("no answer".into());
        assert_eq!(said(restore, reply("d", error(), &same)), None);
        assert_eq!(said(restore, reply("d", error(), &[])), None);
        let stopped = [("restore_note", "Restore", "Stopped; changes restored: 3")];
        assert!(said(restore, reply("d", error(), &stopped)).is_some());
        let ak820 = include_str!("devices/ajazz_ak820_max.rs");
        assert!(ak820.contains("\"factory_restore\""), "renamed?");
        // a factory reset, on any page and before the line that changes with it (#1210)
        let reset = |status| {
            let mut state = reply(
                "elsewhere",
                status,
                &[("reset_unrestored", "Reset is off", "x")],
            );
            let action = model::Control::new("factory_reset", "Factory reset", Kind::Action);
            state.controls.push(action);
            said(Some("factory_reset"), state)
        };
        assert_eq!(reset(ok()).unwrap(), "Factory reset: done");
        assert_eq!(reset(error()), None);
        assert!(ak820.contains("\"factory_reset\""), "renamed?");
        // the reply to another control, or to none that's known
        assert_eq!(said(Some("effect"), reply("d", ok(), &same)), None);
        assert_eq!(said(None, reply("d", ok(), &same)), None);
    }

    #[test]
    fn an_action_that_ended_is_said_unless_it_was_refused() {
        let reply = |status| worker::DeviceState {
            id: "d".into(),
            name: "D".into(),
            kind: model::DeviceKind::Ram,
            status,
            unsent: false,
            unsaved: None,
            controls: vec![
                model::Control::new("reset", "Reset", Kind::Action),
                model::Control::new("on", "On", Kind::Toggle(None)),
            ],
            seq: 1,
            version: 0,
        };
        let said = |target, status| action_done(target, &Update::Device(reply(status)));
        let done = Some(("d".to_string(), "Reset: done".into()));
        assert_eq!(said(Some("reset"), Status::Ok), done);
        assert_eq!(said(Some("on"), Status::Ok), None, "no action");
        assert_eq!(said(None, Status::Ok), None, "a refresh");
        assert_eq!(said(Some("reset"), Status::Refused("no".into())), None);
        assert_eq!(said(Some("reset"), Status::Disconnected), None);
    }

    #[test]
    fn action_captions_drop_the_note_in_brackets() {
        assert_eq!(caption("Test buzz (right pad)"), "Test buzz");
        assert_eq!(caption("Save to card"), "Save to card");
    }

    #[test]
    fn the_scenes_page_kinds_map_to_scenes() {
        let (a, b) = ([1, 2, 3], [4, 5, 6]);
        assert_eq!(scene_from(0, a, b), Some(Scene::Off));
        assert_eq!(scene_from(1, a, b), Some(Scene::Static(a)));
        assert_eq!(scene_from(2, a, b), Some(Scene::Rainbow));
        assert_eq!(scene_from(3, a, b), Some(Scene::TwoColour(a, b)));
        assert_eq!(scene_from(4, a, b), None);
        assert_eq!(SCENE_KINDS.len(), 4);
        let row = saved_row("party", &Scene::TwoColour([255, 0, 0], [0, 0, 255]));
        assert_eq!(
            (row.kind, row.text.as_str()),
            (3, "Two colours #ff0000, #0000ff")
        );
        assert_eq!(saved_row("dark", &Scene::Off).text, "Off");
    }

    #[test]
    fn result_rows_say_what_each_device_did() {
        let r = |fit: Fit, error: Option<&str>| SceneResult {
            device: "d".into(),
            fit,
            error: error.map(String::from),
        };
        assert_eq!(
            result_row(&r(Fit::Exact, None)),
            (DeviceState::Ok, "Shown".into())
        );
        assert_eq!(
            result_row(&r(Fit::Close("zones".into()), None)),
            (DeviceState::Permission, "Shown, but zones".into())
        );
        assert_eq!(
            result_row(&r(Fit::Unsupported("no plan".into()), None)),
            (DeviceState::Disconnected, "Not shown: no plan".into())
        );
        assert_eq!(
            result_row(&r(Fit::Exact, Some("gone"))),
            (DeviceState::Error, "Failed: gone".into())
        );
    }

    #[test]
    fn the_results_summary_counts_shown_devices() {
        let r = |fit: Fit, error: Option<&str>| SceneResult {
            device: "d".into(),
            fit,
            error: error.map(String::from),
        };
        let all = [
            r(Fit::Exact, None),
            r(Fit::Close("zones".into()), None),
            r(Fit::Unsupported("no plan".into()), None),
            r(Fit::Exact, Some("gone")),
        ];
        let two = Scene::TwoColour([16, 32, 48], [64, 80, 96]);
        assert_eq!(
            results_summary(&two, &all),
            "Two colours #102030, #405060: shown on 2 of 4 devices"
        );
        assert_eq!(
            results_summary(&Scene::Off, &all[..1]),
            "Off: shown on 1 of 1 device"
        );
    }

    #[test]
    fn the_keep_running_choice_holds_across_launches_and_defaults_to_on() {
        // another value in the app section stays when the choice is saved
        let other = config::Settings::from([("x".to_string(), "1".to_string())]);
        config::save_in(config::SETTINGS, APP_SECTION, &config::Settings::new()).unwrap();
        assert!(keep_running(), "absent: on");
        config::save_in(config::SETTINGS, APP_SECTION, &other).unwrap();
        save_keep_running(false).unwrap();
        assert!(
            !keep_running(),
            "switched off: stays off at the next launch"
        );
        let app = config::load_in(config::SETTINGS, APP_SECTION);
        assert_eq!(app.get("x").map(String::as_str), Some("1"));
        save_keep_running(true).unwrap();
        assert!(keep_running());
        config::save_in(config::SETTINGS, APP_SECTION, &config::Settings::new()).unwrap();
    }

    #[test]
    fn the_tray_lists_only_the_first_saved_scenes() {
        let saved: Vec<(String, Scene)> =
            (0..15).map(|i| (format!("s{i:02}"), Scene::Off)).collect();
        let names = tray_names(&saved);
        assert_eq!(names.len(), rgbgui::scene::TRAY_SAVED);
        assert_eq!(names[0], "s00");
    }

    #[test]
    fn quick_scenes_by_menu_index() {
        assert_eq!(quick_scene(0), Some(Scene::Rainbow));
        assert_eq!(quick_scene(1), Some(Scene::Static([255, 255, 255])));
        assert_eq!(quick_scene(2), Some(Scene::Off));
        assert_eq!(quick_scene(3), None);
        assert_eq!(quick_scene(-1), None);
    }

    #[test]
    fn the_trays_sender_numbers_its_commands_through_the_link() {
        let (tx, rx) = std::sync::mpsc::channel();
        let link = Arc::new(Mutex::new(Link {
            tx: Some(tx),
            ..Default::default()
        }));
        link.lock().unwrap().send(Command::Refresh); // #1
        let connection = Connection {
            link: link.clone(),
            _refresh: Timer::default(),
            worker: Default::default(),
            tray: Default::default(),
            macros: Default::default(),
        };
        let send = connection.sender();
        assert!(send(Command::Scene(Scene::Off)), "queued");
        assert_eq!(link.lock().unwrap().sent, 2);
        let got: Vec<Command> = rx.try_iter().collect();
        assert_eq!(got, [Command::Refresh, Command::Scene(Scene::Off)]);
        // once `finish` has closed the channel: not queued, not numbered (#143 acks on this)
        connection.finish(Duration::from_secs(1));
        assert!(!send(Command::Scene(Scene::Off)), "queued after finish");
        assert_eq!(link.lock().unwrap().sent, 2);
    }

    #[test]
    fn a_scene_summary_names_what_changed_and_what_did_not() {
        let r = |device: &str, fit: Fit, error: Option<&str>| SceneResult {
            device: device.into(),
            fit,
            error: error.map(String::from),
        };
        let results = [
            r("kb", Fit::Exact, None),
            r("hs", Fit::Close("cycles together".into()), None),
            r("ram", Fit::Unsupported("no scene support yet".into()), None),
            r("mouse", Fit::Exact, Some("disconnected")),
        ];
        let name = |id: &str| id.to_uppercase();
        assert_eq!(
            scene_summary(&results, name),
            "Last scene: shown on 2 of 4 devices (details on the Scenes page for HS). \
             Not shown: RAM (no scene support yet); MOUSE (disconnected)"
        );
        assert_eq!(
            scene_summary(&[r("kb", Fit::Exact, None)], name),
            "Last scene: shown on 1 of 1 device"
        );
    }

    #[test]
    fn the_tray_status_counts_devices_needing_attention() {
        let d = |n: &str, s: DeviceState| (SharedString::from(n), s);
        let all = [
            d("kb", DeviceState::Ok),
            d("ram", DeviceState::Permission),
            d("mouse", DeviceState::Disconnected),
            d("fans", DeviceState::Refused), // the device is fine
        ];
        assert_eq!(
            tray_status(&all, 0, None),
            "RGB GUI · 4 devices · 2 need attention"
        );
        assert_eq!(
            tray_status(&all[..2], 0, None),
            "RGB GUI · 2 devices · 1 needs attention"
        );
        assert_eq!(
            tray_status(&all, 1, None),
            "RGB GUI · 4 devices · 1 being read · 2 need attention"
        );
        assert_eq!(
            tray_status(&all[..1], 0, Some("Last scene: shown on 1 of 1 device")),
            "RGB GUI · 1 device\nLast scene: shown on 1 of 1 device"
        );
    }

    #[test]
    fn colours_round_trip() {
        assert_eq!(rgb(color([1, 128, 255])), [1, 128, 255]);
    }

    #[test]
    fn per_key_takes_colour_by_led_index() {
        let key = |label: &str, led| model::Key {
            label: label.into(),
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            led_index: led,
        };
        let c = control(model::Control::new(
            "k",
            "Keys",
            Kind::PerKey {
                keys: vec![key("A", 1), key("B", 0)],
                colors: vec![Some([255, 0, 0]), Some([0, 255, 0])],
            },
        ));
        let keys: Vec<Key> = c.keys.iter().collect();
        assert_eq!((keys[0].led, rgb(keys[0].color)), (1, [0, 255, 0]));
        assert_eq!((keys[1].led, rgb(keys[1].color)), (0, [255, 0, 0]));
    }

    #[test]
    fn two_keys_with_one_label_are_named_by_their_side() {
        let key = |label: &str, x| Key {
            label: label.into(),
            x,
            ..Default::default()
        };
        let keys = [("Shift", 12.0), ("Z", 2.0), ("Shift", 0.0), ("Fn", 1.0)];
        let named = named(keys.iter().map(|&(label, x)| key(label, x)));
        let names: Vec<_> = named.iter().map(|k| k.name).collect();
        assert_eq!(names, ["Right Shift", "Z", "Left Shift", "Fn"]);
        assert_eq!(named.row_data(0).unwrap().label, "Shift", "the cap");
    }

    #[test]
    fn sync_keeps_the_controls_model_when_the_same_controls_return() {
        let dev = |v: f32| Device {
            id: "mock:a".into(),
            controls: model([control(model::Control::new(
                "s",
                "S",
                Kind::Slider {
                    value: v,
                    min: 0.0,
                    max: 10.0,
                    step: 1.0,
                    unit: String::new(),
                },
            ))]),
            ..Default::default()
        };
        let devices = VecModel::from(vec![dev(1.0)]);
        let before = devices.row_data(0).unwrap().controls;
        sync_devices(&devices, vec![dev(5.0)]);
        let after = devices.row_data(0).unwrap().controls;
        assert!(before == after, "controls model was replaced");
        assert_eq!(after.row_data(0).unwrap().value, 5.0);
    }

    #[test]
    fn a_failed_write_makes_new_rows() {
        let dev = |state| Device {
            id: "mock:a".into(),
            state,
            controls: model([control(model::Control::new(
                "t",
                "T",
                Kind::Choice {
                    options: vec!["a".into()],
                    index: Some(0),
                },
            ))]),
            ..Default::default()
        };
        let devices = VecModel::from(vec![dev(DeviceState::Ok)]);
        // a row that stays keeps its option list, a new one brings its own
        let options = || {
            let d = devices.row_data(0).unwrap();
            d.controls.row_data(0).unwrap().options
        };
        let before = options();
        sync_devices(&devices, vec![dev(DeviceState::Error)]);
        assert!(before == options(), "a refresh rebuilt the rows");
        assert_eq!(devices.row_data(0).unwrap().state, DeviceState::Error);
        sync_device(&devices, 0, dev(DeviceState::Error), Some("other"));
        assert!(before == options(), "another control was refused");
        for refused in ["t", ""] {
            let before = options();
            sync_device(&devices, 0, dev(DeviceState::Error), Some(refused));
            assert!(before != options(), "{refused:?}");
        }
    }

    #[test]
    fn fill_covers_every_led_of_a_strip() {
        let strip = control(model::Control::new(
            "s",
            "S",
            Kind::Strip {
                led_count: 3,
                max_leds: 8,
                colors: vec![None; 3],
            },
        ));
        let devices = model([Device {
            id: "d".into(),
            controls: model([strip]),
            ..Default::default()
        }]);
        assert_eq!(leds(&find(&devices, "d", "s").unwrap()), vec![0, 1, 2]);
    }

    fn mk(label: &str, led: usize) -> model::Key {
        model::Key {
            label: label.into(),
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            led_index: led,
        }
    }

    #[test]
    fn per_key_value_marks_unknown_values() {
        let kind = Kind::PerKeyValue {
            keys: vec![mk("A", 0), mk("B", 1)],
            values: vec![2.0, f32::NAN],
            min: 0.1,
            max: 4.0,
            step: 0.1,
            unit: "mm".into(),
            options: vec![],
        };
        let keys: Vec<Key> = control(model::Control::new("a", "A", kind))
            .keys
            .iter()
            .collect();
        assert!(keys[0].known && keys[0].value == 2.0);
        assert!(!keys[1].known);
    }

    #[test]
    fn text_values_follow_the_control_kind() {
        let colour = control(model::Control::new("c", "C", Kind::Color(Some([0; 3]))));
        assert_eq!(
            from_text(&colour, 0, "#0a0B0c"),
            Some(Value::Color([10, 11, 12]))
        );
        assert_eq!(from_text(&colour, 0, "red"), None);
        let choice = control(model::Control::new(
            "m",
            "M",
            Kind::Choice {
                options: vec!["Static".into(), "Wave".into()],
                index: Some(0),
            },
        ));
        assert_eq!(from_text(&choice, 0, "Wave"), Some(Value::Index(1)));
        assert_eq!(from_text(&choice, 0, "Nope"), None);
        let modes = control(model::Control::new(
            "k",
            "K",
            Kind::PerKeyValue {
                keys: vec![mk("A", 3)],
                values: vec![f32::NAN; 4],
                min: 0.0,
                max: 0.0,
                step: 0.0,
                unit: String::new(),
                options: vec!["Normal".into(), "Rapid trigger".into()],
            },
        ));
        assert_eq!(
            from_text(&modes, 3, "Rapid trigger"),
            Some(Value::KeyValue(3, 1.0))
        );
    }

    #[test]
    fn selection_survives_an_update() {
        let keys = |selected| {
            model([Key {
                led: 0,
                selected,
                ..Default::default()
            }])
        };
        let (old, new) = (keys(true), keys(false));
        let kept = update_rows(&old, new, |o, n| n.selected = o.selected);
        assert!(kept == old, "keys model was replaced");
        assert!(kept.row_data(0).unwrap().selected);
    }

    #[test]
    fn reshape_keeps_the_rows_that_stay_and_refuses_a_new_order() {
        let c = |id: &str| control(model::Control::new(id, id, Kind::Toggle(Some(true))));
        let ids = |m: &VecModel<Control>| m.iter().map(|c| c.id.to_string()).collect::<Vec<_>>();
        let rows = VecModel::from(vec![c("mode"), c("color"), c("speed")]);
        // Colour goes, then Speed goes and Colour comes back
        assert!(reshape(&rows, vec![c("mode"), c("speed")], None));
        assert_eq!(ids(&rows), ["mode", "speed"]);
        assert!(reshape(&rows, vec![c("mode"), c("color")], None));
        assert_eq!(ids(&rows), ["mode", "color"]);
        // the ones that stay swapped places: left for a full rebuild, untouched
        assert!(!reshape(&rows, vec![c("color"), c("mode")], None));
        assert_eq!(ids(&rows), ["mode", "color"]);
        // a choice whose options changed is a new row, not an update
        let choice = |opts: &[&str]| {
            let options = opts.iter().map(|o| o.to_string()).collect();
            control(model::Control::new(
                "m",
                "M",
                Kind::Choice {
                    options,
                    index: Some(0),
                },
            ))
        };
        let rows = VecModel::from(vec![choice(&["a", "b"])]);
        assert!(reshape(&rows, vec![choice(&["a", "b", "c"])], None));
        assert_eq!(rows.row_data(0).unwrap().options.row_count(), 3);
        // a staying row is kept, not rebuilt: its nested model is the same one after another
        // control was inserted before it
        let kept = rows.row_data(0).unwrap().options;
        assert!(reshape(
            &rows,
            vec![c("speed"), choice(&["a", "b", "c"])],
            None
        ));
        assert!(
            rows.row_data(1).unwrap().options == kept,
            "the staying row kept its model"
        );
    }

    /// #942: with the numpad's Enter; what is held to move or to delete goes on.
    #[test]
    fn only_enter_and_space_press_once_when_held() {
        use winit::keyboard::{Key, NamedKey::*};
        for key in [Enter, Space] {
            assert!(presses(&Key::Named(key)), "{key:?}");
        }
        assert!(presses(&Key::Character(" ".into())));
        for key in [ArrowDown, ArrowRight, Backspace, Delete, PageDown, Tab] {
            assert!(!presses(&Key::Named(key)), "{key:?}");
        }
        assert!(!presses(&Key::Character("a".into())));
    }

    #[test]
    fn only_the_first_lists_rows_are_marked_reading() {
        let state = |id: &str| worker::DeviceState {
            id: id.into(),
            name: id.into(),
            kind: model::DeviceKind::Other,
            status: worker::Status::Ok,
            unsent: false,
            unsaved: None,
            controls: Vec::new(),
            seq: 0,
            version: 0,
        };
        let list = || vec![state("a"), state("b")];
        assert!(rows(list(), true).iter().all(|d| d.reading));
        assert!(rows(list(), false).iter().all(|d| !d.reading));
        assert!(rows(Vec::new(), true).is_empty());
    }

    #[test]
    fn a_devices_own_update_clears_its_reading_mark() {
        // as the worker sends them: listed (no controls), then read, here also with none
        let state = |status| worker::DeviceState {
            id: "d".into(),
            name: "D".into(),
            kind: model::DeviceKind::Other,
            status,
            unsent: false,
            unsaved: None,
            controls: Vec::new(),
            seq: 0,
            version: 0,
        };
        for read in [worker::Status::Ok, worker::Status::Error("gone".into())] {
            let listed = Device {
                reading: true,
                ..device(state(worker::Status::Ok))
            };
            let devices = VecModel::from(vec![listed]);
            sync_device(&devices, 0, device(state(read.clone())), Some(""));
            assert!(!devices.row_data(0).unwrap().reading, "{read:?}");
        }
    }

    /// Groups that share a label are spoken with every label, the others as they are.
    #[test]
    fn repeated_labels_are_spoken_with_their_group() {
        let c = |label: &str, group: &str| {
            model::Control::new(&format!("{group}{label}"), label, Kind::Action).group(group)
        };
        let shown = device(worker::DeviceState {
            controls: vec![
                c("Curve", "GPU fan 1"),
                c("Curve", "GPU fan 2"),
                c("Speed", "GPU fan 2"),
                c("Driver", "Card"),
                model::Control::new("e", "Curve", Kind::Action),
            ],
            id: "fans".into(),
            name: "Fans".into(),
            kind: model::DeviceKind::Other,
            status: worker::Status::Ok,
            unsent: false,
            unsaved: None,
            seq: 0,
            version: 0,
        });
        let rows: Vec<_> = shown.controls.iter().collect();
        let spoken: Vec<_> = rows.iter().map(|c| c.spoken.as_str()).collect();
        let want = [
            "GPU fan 1, Curve",
            "GPU fan 2, Curve",
            "GPU fan 2, Speed",
            "Driver",
            "Curve",
        ];
        assert_eq!(spoken, want);
        assert_eq!(rows[1].label, "Curve", "what is shown stays");
    }

    /// Why controls are off shows once per group, on its first row, whichever controls they are.
    #[test]
    fn a_group_shows_each_reason_once_on_its_first_row_that_is_off() {
        let c = |id: &str, group: &str, why| {
            control(
                model::Control::new(id, id, Kind::Action)
                    .group(group)
                    .unavailable(why),
            )
        };
        let mut rows = [
            c("a", "one", None),
            c("b", "one", Some("x")),
            c("c", "one", Some("x")),
            c("d", "one", Some("y")),
            c("e", "two", Some("x")),
            c("f", "three", None),
        ];
        note_unavailable(&mut rows);
        let notes: Vec<_> = rows.iter().map(|r| r.group_note.as_str()).collect();
        let both = "Unavailable: x\nUnavailable: y";
        assert_eq!(notes, ["", both, "", "", "Unavailable: x", ""]);
        // a key map and a key grid say it under their own keys (#469)
        for kind in [ControlKind::KeyMap, ControlKind::KeyGrid] {
            rows[4].kind = kind;
            rows[4].group_note = "".into();
            note_unavailable(&mut rows);
            assert_eq!(rows[4].group_note, "");
        }
        let off: Vec<_> = rows.iter().map(|r| r.disabled).collect();
        assert_eq!(off, [false, true, true, true, true, false]);
    }

    #[test]
    fn a_readout_with_a_command_can_be_copied() {
        let copyable = |text: &str| {
            let c = model::Control::new("a", "A", Kind::Readout(text.into()));
            control(c).copyable
        };
        assert!(copyable("Now:\necho N | sudo tee /sys/x"));
        assert!(!copyable("1.0.4"));
    }

    #[test]
    fn a_changed_option_list_makes_a_new_row() {
        let dev = |options: &[&str]| Device {
            id: "d".into(),
            controls: model([control(model::Control::new(
                "m",
                "M",
                Kind::Choice {
                    options: options.iter().map(|s| s.to_string()).collect(),
                    index: Some(1),
                },
            ))]),
            ..Default::default()
        };
        let devices = VecModel::from(vec![dev(&["A", "B", "C"])]);
        let options = |d: &VecModel<Device>| {
            let controls = d.row_data(0).unwrap().controls;
            controls.row_data(0).unwrap().options
        };
        let before = options(&devices);
        sync_devices(&devices, vec![dev(&["A", "C"])]);
        // a fresh row with its own options, not the old row's model updated (#272: the other
        // rows stay in place)
        assert!(before != options(&devices));
        assert_eq!(options(&devices).row_count(), 2);
    }

    #[test]
    fn unknown_values_map_to_the_ui_markers() {
        let c = |kind| control(model::Control::new("x", "X", kind));
        assert_eq!(c(Kind::Color(None)).color, Color::default());
        assert_eq!(hex(c(Kind::Color(None)).color), "unknown");
        let choice = Kind::Choice {
            options: vec!["A".into()],
            index: None,
        };
        assert_eq!(c(choice).index, -1);
        let toggle = c(Kind::Toggle(None));
        assert!(toggle.unknown && !toggle.on);
        let slider = Kind::Slider {
            value: f32::NAN,
            min: 1.0,
            max: 5.0,
            step: 1.0,
            unit: String::new(),
        };
        let slider = c(slider);
        assert!(slider.unknown && slider.value == 1.0);
    }

    #[test]
    fn unchanged_options_keep_their_model() {
        let choice = |i| Kind::Choice {
            options: vec!["A".into(), "B".into()],
            index: i,
        };
        let dev = |i| Device {
            id: "d".into(),
            controls: model([control(model::Control::new("m", "M", choice(i)))]),
            ..Default::default()
        };
        let devices = VecModel::from(vec![dev(None)]);
        let before = devices
            .row_data(0)
            .unwrap()
            .controls
            .row_data(0)
            .unwrap()
            .options;
        sync_devices(&devices, vec![dev(Some(1))]);
        let after = devices.row_data(0).unwrap().controls.row_data(0).unwrap();
        assert!(before == after.options, "options model was replaced");
        assert_eq!(after.index, 1);
    }

    /// The key maps' lists say which macros are empty, and a macro that gets its first step
    /// changes its name there without a new row: the selected keys stay (#1059).
    #[test]
    fn empty_macros_are_marked_in_the_action_lists_in_place() {
        let dev = |steps: Option<Vec<model::Step>>| {
            let slot = |n: u8, steps| model::Macro {
                name: format!("Macro {n}"),
                repeat: None,
                steps,
                bound: false,
            };
            let names = ["Off", "Macro 1 (repeat)", "Macro 10 (repeat)", "Macro 2"];
            let map = Kind::KeyMap {
                keys: vec![model::Key {
                    label: "A".into(),
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0,
                    led_index: 0,
                }],
                actions: vec![Some(model::Action::Named(1))],
                options: names.map(String::from).to_vec(),
                max_keys: 3,
            };
            let macros = Kind::Macros {
                macros: vec![slot(1, steps), slot(2, None)],
                steps: vec![],
                buttons: 0,
                max_bytes: 9,
                max_total: 9,
                size: model::MacroSize(|_| 0),
                keeps_bound: false,
                keeps_unread: false,
            };
            device(worker::DeviceState {
                controls: vec![
                    model::Control::new("keys", "Keys", map),
                    model::Control::new("macros", "Macros", macros),
                ],
                id: "d".into(),
                name: "D".into(),
                kind: model::DeviceKind::Keyboard,
                status: worker::Status::Ok,
                unsent: false,
                unsaved: None,
                seq: 1,
                version: 0,
            })
        };
        let devices = VecModel::from(vec![dev(Some(vec![]))]);
        let map = || {
            let controls = devices.row_data(0).unwrap().controls;
            controls.row_data(0).unwrap()
        };
        let names = || map().options.iter().map(String::from).collect::<Vec<_>>();
        let marked = "Macro 1 (repeat) — empty";
        assert_eq!(names(), ["Off", marked, "Macro 10 (repeat)", "Macro 2"]);
        let before = map();
        let mut key = before.keys.row_data(0).unwrap();
        assert_eq!(key.text, marked);
        key.selected = true;
        before.keys.set_row_data(0, key);
        sync_devices(&devices, vec![dev(Some(vec![model::Step::Delay(5)]))]);
        assert_eq!(names()[1], "Macro 1 (repeat)");
        assert!(before.options == map().options, "a new row");
        let key = map().keys.row_data(0).unwrap();
        assert_eq!(
            (key.text.as_str(), key.selected),
            ("Macro 1 (repeat)", true)
        );
    }

    /// Slot names keep their model while unchanged, and get a new one when a save changes them,
    /// so the closed Slot drop-down shows the new summary (#276).
    #[test]
    fn slot_names_get_a_new_model_only_when_they_change() {
        let macros = |steps: usize| model::Kind::Macros {
            macros: vec![model::Macro {
                name: "Macro 1".into(),
                repeat: None,
                steps: Some(vec![model::Step::Delay(1); steps]),
                bound: false,
            }],
            steps: vec![model::StepKind::Delay],
            buttons: 5,
            max_bytes: 64,
            max_total: 64,
            keeps_unread: false,
            keeps_bound: false,
            size: model::MacroSize(|s| s.len()),
        };
        let dev = |steps| Device {
            id: "d".into(),
            controls: model([control(model::Control::new(
                "macros",
                "Macros",
                macros(steps),
            ))]),
            ..Default::default()
        };
        let slots =
            |d: &VecModel<Device>| d.row_data(0).unwrap().controls.row_data(0).unwrap().slots;
        let devices = VecModel::from(vec![dev(3)]);
        let before = slots(&devices);
        sync_devices(&devices, vec![dev(3)]);
        assert!(
            before == slots(&devices),
            "unchanged names keep their model"
        );
        sync_devices(&devices, vec![dev(4)]);
        let after = slots(&devices);
        assert!(before != after, "new names, new model");
        assert!(
            after.row_data(0).unwrap().contains("4 steps"),
            "{:?}",
            after.row_data(0)
        );
    }

    #[test]
    fn unchanged_step_kinds_keep_their_model() {
        let macros = |kinds: Vec<model::StepKind>| model::Kind::Macros {
            macros: vec![model::Macro {
                name: "Macro 1".into(),
                repeat: None,
                steps: Some(vec![]),
                bound: false,
            }],
            steps: kinds,
            buttons: 5,
            max_bytes: 64,
            max_total: 64,
            keeps_unread: false,
            keeps_bound: false,
            size: model::MacroSize(|s| s.len()),
        };
        let dev = |kinds| Device {
            id: "d".into(),
            controls: model([control(model::Control::new(
                "macros",
                "Macros",
                macros(kinds),
            ))]),
            ..Default::default()
        };
        let kinds = || vec![model::StepKind::Key, model::StepKind::Delay];
        let devices = VecModel::from(vec![dev(kinds())]);
        let kinds_model = |d: &VecModel<Device>| {
            d.row_data(0)
                .unwrap()
                .controls
                .row_data(0)
                .unwrap()
                .step_kinds
        };
        let before = kinds_model(&devices);
        sync_devices(&devices, vec![dev(kinds())]);
        // a new model made each step row's kind ComboBox reassign its index (#245)
        assert!(
            before == kinds_model(&devices),
            "step-kind model was replaced"
        );
        sync_devices(&devices, vec![dev(vec![model::StepKind::Key])]);
        assert!(before != kinds_model(&devices), "a changed list is new");
    }

    /// A stand-in worker that runs `work` for each of `queued` commands, given the stop flag,
    /// and honours `stop` between commands, like worker::run_until. Returns the Connection,
    /// (commands started, commands finished), and when the worker ended.
    type Counts = std::sync::Arc<(
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicUsize,
    )>;

    fn stand_in(
        queued: usize,
        work: impl Fn(&std::sync::atomic::AtomicBool) + Send + 'static,
    ) -> (
        Connection,
        Arc<Mutex<Link>>,
        Counts,
        std::sync::mpsc::Receiver<Instant>,
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        let (tx, rx) = std::sync::mpsc::channel::<Command>();
        let (ended_tx, ended) = std::sync::mpsc::channel();
        let counts = std::sync::Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let (c, flag) = (counts.clone(), stop.clone());
        let handle = thread::spawn(move || {
            for _ in rx {
                if flag.load(Ordering::Acquire) {
                    break;
                }
                c.0.fetch_add(1, Ordering::SeqCst);
                work(&flag);
                c.1.fetch_add(1, Ordering::SeqCst);
            }
            let _ = ended_tx.send(Instant::now());
        });
        let link = Arc::new(Mutex::new(Link {
            tx: Some(tx),
            ..Default::default()
        }));
        for _ in 0..queued {
            link.lock().unwrap().send(Command::Refresh).unwrap();
        }
        let connection = Connection {
            link: link.clone(),
            _refresh: Timer::default(),
            worker: Arc::new(Mutex::new(Some(worker::Worker { handle, stop }))),
            tray: Default::default(),
            macros: Default::default(),
        };
        (connection, link, counts, ended)
    }

    /// How long a command of the stand-in worker takes in the tests that time nothing.
    fn quick(_: &std::sync::atomic::AtomicBool) {
        thread::sleep(Duration::from_millis(5));
    }

    #[test]
    fn finish_drains_the_queue_and_returns_without_waiting_for_the_deadline() {
        let (connection, slot, counts, ended) = stand_in(20, quick);
        // A callback still holding the slot must not keep the channel open.
        let _callback = slot;
        connection.finish(Duration::from_secs(60));
        let returned = Instant::now();
        assert_eq!(counts.1.load(Ordering::SeqCst), 20, "queue not drained");
        // timed from the worker's end, so a slow drain under load doesn't count: finish polls
        // every 20 ms, so it returns soon after, nowhere near the 60 s deadline
        let ended = ended.try_recv().expect("the worker ended");
        assert!(
            returned - ended < Duration::from_secs(20),
            "waited for the deadline"
        );
    }

    /// The app's side of the test below: does nothing in a normal run.
    #[test]
    fn exiting_app() {
        if std::env::var_os("RGBGUI_TEST_EXITING").is_none() {
            return;
        }
        let (connection, ..) = stand_in(20, |_| {
            quick(&Default::default());
            println!("\nwritten");
        });
        connection.finish_at_exit(None);
        // SAFETY: what Xlib does when the X server is gone.
        unsafe { libc::exit(3) }
    }

    #[test]
    fn a_lost_x_server_still_drains_the_queue() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "glue::tests::exiting_app", "--nocapture"])
            .env("RGBGUI_TEST_EXITING", "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            text.matches("\nwritten").count(),
            20,
            "queue cut off: {text}"
        );
        assert_eq!(out.status.code(), Some(3));
    }

    /// #487. The only test that calls `finish_at_exit` in this process: it counts once.
    #[test]
    fn a_panic_keeps_the_instance_lock_until_the_worker_has_ended() {
        use rgbgui::instance::{Start, start, try_start};
        let dir = std::env::temp_dir().join(format!("rgbgui-panic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let at = dir.clone();
        let main = thread::spawn(move || {
            // main's locals, in main's order
            let Start::First(_guard) = start(&at, "panic").unwrap() else {
                unreachable!()
            };
            let (connection, link, counts, ended) = stand_in(20, quick);
            connection.finish_at_exit(None);
            tx.send((counts, ended)).unwrap();
            let _held = link.lock().unwrap(); // the worst moment: it's poisoned
            panic!("expected: a panic in the event loop");
        });
        assert!(main.join().is_err());
        // what a relaunch does first
        let free = try_start(&dir, "panic").unwrap().is_some();
        let (counts, ended) = rx.recv().unwrap();
        assert!(
            free && ended.try_recv().is_ok(),
            "the lock is free, the worker runs"
        );
        assert_eq!(counts.1.load(Ordering::SeqCst), 20, "queue cut off");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_signal_drops_the_queue_but_not_the_command_in_progress() {
        let (began, first) = std::sync::mpsc::channel();
        let (connection, _slot, counts, _) = stand_in(20, move |stop| {
            let _ = began.send(());
            let until = Instant::now() + Duration::from_secs(30);
            while !stop.load(Ordering::Acquire) && Instant::now() < until {
                thread::sleep(Duration::from_millis(1));
            }
        });
        first.recv_timeout(Duration::from_secs(30)).unwrap();
        connection.hurry()();
        connection.finish(Duration::from_secs(60));
        let ran = (
            counts.0.load(Ordering::SeqCst),
            counts.1.load(Ordering::SeqCst),
        );
        assert_eq!(ran, (1, 1));
    }

    #[test]
    fn a_lost_display_still_drains_the_queue() {
        let (connection, _slot, counts, _) = stand_in(20, quick);
        let lost = Err(slint::PlatformError::Other("the compositor is gone".into()));
        let ended = crate::end(lost, connection, None);
        assert_eq!(counts.1.load(Ordering::SeqCst), 20, "queue cut off");
        assert!(ended.unwrap_err().to_string().contains("compositor"));
    }

    /// #733: a copy started now would talk to the devices during the last writes.
    #[test]
    fn the_end_keeps_the_instance_lock_until_the_queue_is_done() {
        use rgbgui::instance::{Start, start, try_start};
        use std::sync::atomic::AtomicBool;
        let dir = std::env::temp_dir().join(format!("rgbgui-end-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let Start::First(guard) = start(&dir, "end").unwrap() else {
            unreachable!()
        };
        let free = Arc::new(AtomicBool::new(false));
        let (seen, at) = (free.clone(), dir.clone());
        // noted, not asserted here: `finish` ignores a worker that panics
        let work = move |stop: &AtomicBool| {
            quick(stop);
            if !matches!(try_start(&at, "end"), Ok(None)) {
                seen.store(true, Ordering::SeqCst);
            }
        };
        let (connection, _slot, counts, _) = stand_in(20, work);
        crate::end(Ok(()), connection, Some(guard)).unwrap();
        assert_eq!(counts.1.load(Ordering::SeqCst), 20, "queue cut off");
        assert!(!free.load(Ordering::SeqCst), "the lock was released early");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finish_at_the_deadline_completes_the_command_in_flight_and_drops_the_rest() {
        use std::sync::atomic::AtomicBool;
        let (began, first_began) = std::sync::mpsc::channel();
        let first = AtomicBool::new(true);
        // The first command is in flight until finish gives up and sets stop (30 s at most, if
        // it never does); the others are quick, so any that run show.
        let work = move |stop: &AtomicBool| {
            if first.swap(false, Ordering::SeqCst) {
                let _ = began.send(());
                let until = Instant::now() + Duration::from_secs(30);
                while !stop.load(Ordering::Acquire) && Instant::now() < until {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        };
        let (connection, _slot, counts, _) = stand_in(20, work);
        first_began
            .recv_timeout(Duration::from_secs(30))
            .expect("the first command began");
        connection.finish(Duration::from_millis(100));
        let (started, finished) = (
            counts.0.load(Ordering::SeqCst),
            counts.1.load(Ordering::SeqCst),
        );
        assert_eq!(started, finished, "a command was cut off");
        assert_eq!(
            finished, 1,
            "{finished} of 20 ran, not only the one in flight"
        );
    }

    /// #504: the app ends while a scene is at its first device, with the keyboard, the slowest,
    /// still to come. `writes` lists the device of each write, in order.
    #[test]
    fn ending_during_a_scene_skips_the_devices_not_started_but_a_normal_quit_waits() {
        use std::sync::atomic::AtomicBool;
        const KEYBOARD: &str = "mock:keyboard";
        struct Slow {
            inner: Box<dyn model::Device>,
            writes: Arc<Mutex<Vec<String>>>,
            began: std::sync::mpsc::Sender<()>,
            /// Set: a write takes until this is true (30 s at most).
            until: Option<Arc<AtomicBool>>,
        }
        impl model::Device for Slow {
            fn id(&self) -> String {
                self.inner.id()
            }
            fn name(&self) -> String {
                self.inner.name()
            }
            fn kind(&self) -> model::DeviceKind {
                self.inner.kind()
            }
            fn controls(&mut self) -> std::io::Result<Vec<model::Control>> {
                self.inner.controls()
            }
            fn set(&mut self, control: &str, value: &Value) -> std::io::Result<()> {
                self.writes.lock().unwrap().push(self.id());
                let _ = self.began.send(());
                let limit = Instant::now() + Duration::from_secs(30);
                while (self.until.as_ref()).is_some_and(|u| !u.load(Ordering::Acquire))
                    && Instant::now() < limit
                {
                    thread::sleep(Duration::from_millis(1));
                }
                self.inner.set(control, value)
            }
            fn has_lighting(&self) -> bool {
                self.inner.has_lighting()
            }
            fn scene(&self, scene: &Scene) -> model::ScenePlan {
                let mut plan = self.inner.scene(scene);
                plan.cost = Duration::from_secs(if self.id() == KEYBOARD { 10 } else { 0 });
                plan
            }
        }
        let scene = Scene::Static([1, 2, 3]);
        // the writes once `end` returns, called while the first one runs
        let ran = |stops: bool, end: fn(Connection)| {
            let stop = Arc::new(AtomicBool::new(false));
            let writes = Arc::<Mutex<Vec<String>>>::default();
            let (began, first) = std::sync::mpsc::channel();
            let devices = (rgbgui::devices::mock::probe().unwrap().into_iter())
                .map(|inner| {
                    Box::new(Slow {
                        inner,
                        writes: writes.clone(),
                        began: began.clone(),
                        until: stops.then(|| stop.clone()),
                    }) as Box<dyn model::Device>
                })
                .collect();
            let (tx, rx) = std::sync::mpsc::channel();
            let flag = stop.clone();
            let handle = thread::spawn(move || worker::run_until(devices, rx, |_| {}, &flag));
            let link = Arc::new(Mutex::new(Link {
                tx: Some(tx),
                ..Default::default()
            }));
            link.lock().unwrap().send(Command::Scene(scene)).unwrap();
            let connection = Connection {
                link,
                _refresh: Timer::default(),
                worker: Arc::new(Mutex::new(Some(worker::Worker { handle, stop }))),
                tray: Default::default(),
                macros: Default::default(),
            };
            first.recv_timeout(Duration::from_secs(30)).unwrap();
            end(connection);
            let writes = writes.lock().unwrap();
            writes.clone()
        };
        let all = ran(false, |c| c.finish(Duration::from_secs(60)));
        let first: Vec<_> = all.iter().filter(|id| **id == all[0]).cloned().collect();
        assert_eq!(all.last().unwrap(), KEYBOARD, "{all:?}");
        assert!(first.len() < all.len(), "{all:?}");
        let close_anyway = |c: Connection| {
            c.link.lock().unwrap().abandon = true;
            c.finish(DRAIN);
        };
        let signal = |c: Connection| {
            c.hurry()();
            c.finish(Duration::from_secs(60));
        };
        // what `end` does, without its 15 s
        let lost_display = |c: Connection| c.finish(Duration::from_millis(100));
        assert_eq!(ran(true, close_anyway), first, "Close anyway");
        assert_eq!(ran(true, signal), first, "a signal");
        assert_eq!(ran(true, lost_display), first, "a lost display");
    }

    #[test]
    fn arrows_move_to_the_nearest_key_in_that_direction() {
        let k = |x: f32, y: f32, w: f32| Key {
            x,
            y,
            w,
            h: 1.0,
            ..Default::default()
        };
        // Tab (1.5 wide), Q, W on row 1; Caps (1.75), A on row 2
        let keys = [
            k(0.0, 1.0, 1.5),
            k(1.5, 1.0, 1.0),
            k(2.5, 1.0, 1.0),
            k(0.0, 2.0, 1.75),
            k(1.75, 2.0, 1.0),
        ];
        assert_eq!(neighbour(&keys, 1, 1, 0), 2, "Q right is W");
        assert_eq!(neighbour(&keys, 1, -1, 0), 0, "Q left is Tab");
        assert_eq!(neighbour(&keys, 0, -1, 0), 0, "nothing left of Tab");
        assert_eq!(neighbour(&keys, 1, 0, 1), 4, "Q down is A");
        assert_eq!(neighbour(&keys, 4, 0, -1), 1, "A up is Q");
    }

    #[test]
    fn hex_refuses_a_sign() {
        assert_eq!(parse_hex("#+12345"), None);
        assert_eq!(parse_hex("#0a0b0c"), Some([10, 11, 12]));
    }

    #[test]
    fn key_labels_reach_wcag_aa_on_every_colour() {
        let contrast = |a: f32, b: f32| (a.max(b) + 0.05) / (a.min(b) + 0.05);
        let mut worst = f32::MAX;
        for r in (0..=255).step_by(5) {
            for g in (0..=255).step_by(5) {
                for b in (0..=255).step_by(5) {
                    let c = [r as u8, g as u8, b as u8];
                    let text = if ink(c) == Color::from_rgb_u8(0, 0, 0) {
                        0.0
                    } else {
                        1.0
                    };
                    worst = worst.min(contrast(luminance(c), text));
                }
            }
        }
        assert!(worst >= 4.5, "worst label contrast {worst}");
        // the review's example: black gave 3.81:1 here
        assert_eq!(ink([0x9a, 0x00, 0xfe]), Color::from_rgb_u8(255, 255, 255));
    }

    /// Wraps the mock motherboard so the test decides when each write runs: `set` reports
    /// that it started, then waits for a token (or for the token sender to go away).
    struct Gated {
        inner: Box<dyn model::Device>,
        entered: std::sync::mpsc::Sender<()>,
        gate: std::sync::mpsc::Receiver<()>,
    }

    impl model::Device for Gated {
        fn id(&self) -> String {
            self.inner.id()
        }
        fn name(&self) -> String {
            self.inner.name()
        }
        fn kind(&self) -> model::DeviceKind {
            self.inner.kind()
        }
        fn controls(&mut self) -> std::io::Result<Vec<model::Control>> {
            self.inner.controls()
        }
        fn set(&mut self, control: &str, value: &Value) -> std::io::Result<()> {
            let _ = self.entered.send(());
            let _ = self.gate.recv();
            self.inner.set(control, value)
        }
        fn scene(&self, scene: &model::Scene) -> model::ScenePlan {
            self.inner.scene(scene)
        }
    }

    /// The real worker and mock behind a slow motherboard, driven through the same `Link` the
    /// callbacks use, with `shown` standing in for the strip count the UI shows.
    struct Harness {
        link: Link,
        updates: std::sync::mpsc::Receiver<Update>,
        entered: std::sync::mpsc::Receiver<()>,
        gate: Option<std::sync::mpsc::Sender<()>>,
        worker: thread::JoinHandle<()>,
        shown: usize,
        errors: usize,
    }

    const MB: &str = "mock:motherboard";

    impl Harness {
        fn new() -> Self {
            Self::gating(MB)
        }

        /// The mock devices, with `id`'s writes gated.
        fn gating(id: &str) -> Self {
            let mut devices = rgbgui::devices::mock::probe().unwrap();
            let at = devices.iter().position(|d| d.id() == id).unwrap();
            let (etx, entered) = std::sync::mpsc::channel();
            let (gtx, gate) = std::sync::mpsc::channel();
            let inner = devices.remove(at);
            devices.push(Box::new(Gated {
                inner,
                entered: etx,
                gate,
            }));
            let listed = devices.len();
            let (tx, rx) = std::sync::mpsc::channel();
            let (utx, updates) = std::sync::mpsc::channel();
            let worker = thread::spawn(move || worker::run(devices, rx, |u| utx.send(u).unwrap()));
            let mut h = Harness {
                link: Link {
                    tx: Some(tx),
                    ..Default::default()
                },
                updates,
                entered,
                gate: Some(gtx),
                worker,
                shown: 30,
                errors: 0,
            };
            // the device list at detection, then each device as it's read (#226)
            for _ in 0..=listed {
                h.reply();
            }
            h
        }

        fn count(&mut self, n: usize) {
            self.link.set(MB, "dled1", Value::LedCount(n));
        }

        fn paint(&mut self, led: usize) {
            self.link.led(MB, "dled1", led, [1, 2, 3], Some(self.shown));
        }

        fn fill(&mut self) {
            for led in 0..self.shown {
                self.paint(led);
            }
        }

        /// Waits until the motherboard is inside a write (so later commands queue behind it).
        fn busy(&self) {
            // a wrong step order fails here instead of hanging the test run
            (self.entered.recv_timeout(Duration::from_secs(10)))
                .expect("the device never started a write");
        }

        /// Lets one write finish and handles its reply as the UI would.
        fn step(&mut self) -> Vec<worker::DeviceState> {
            self.gate.as_ref().unwrap().send(()).unwrap();
            self.reply()
        }

        /// The states as they go to the page.
        fn reply(&mut self) -> Vec<worker::DeviceState> {
            let mut update = (self.updates.recv_timeout(Duration::from_secs(10)))
                .expect("no reply within 10 s: is the write still gated?");
            self.link.replied(&update);
            self.link.keep_open_values(&mut update);
            let states = match update {
                Update::Devices(all) => all,
                Update::Device(d) | Update::Pushed(d) => vec![d],
                Update::Scene { .. } => vec![],
            };
            for d in states.iter().filter(|d| d.id == MB) {
                if matches!(d.status, Status::Error(_) | Status::Refused(_)) {
                    self.errors += 1;
                }
                for c in &d.controls {
                    if let Kind::Strip { led_count, .. } = c.kind {
                        self.shown = led_count;
                    }
                }
            }
            states
        }

        /// Opens the gate, lets everything queued run, and returns the motherboard errors.
        fn finish(mut self) -> usize {
            self.gate = None;
            self.link.tx = None;
            self.worker.join().unwrap();
            while let Ok(update) = self.updates.try_recv() {
                if let Update::Device(d) = update {
                    self.errors += (d.id == MB && d.status != Status::Ok) as usize;
                }
            }
            self.errors
        }
    }

    /// From the #56 review: a reply reporting the same count as the last one sent, but older,
    /// must not release the bound. 20; 30 (in flight); 40, a paint, 30; then a Fill once 40
    /// shows. Releasing by matching the count would let the Fill write LEDs 30..39, which the
    /// final 30 then makes the device refuse.
    #[test]
    fn an_older_reply_with_the_same_count_does_not_release_the_bound() {
        let mut h = Harness::new();
        h.count(20);
        h.busy();
        h.step(); // 20 runs
        h.count(30);
        h.busy(); // 30 in flight
        h.count(40);
        h.paint(5);
        h.count(30);
        h.step(); // the first 30 runs: an older reply reporting 30
        h.busy();
        h.step(); // 40 runs and shows
        assert_eq!(h.shown, 40);
        h.fill();
        assert_eq!(
            h.finish(),
            0,
            "LED writes past the final count were refused"
        );
    }

    /// From the #56 review: an error from an older command must not release the bound of a
    /// count sent after it. A refused count (500 over 120), then 10 in flight; a Fill after the
    /// error reply must stay below 10, though the UI still shows 30.
    #[test]
    fn an_older_error_does_not_release_a_newer_count() {
        let mut h = Harness::new();
        h.count(500);
        h.busy();
        h.count(10);
        h.step(); // 500 is refused
        assert_eq!(h.errors, 1);
        assert_eq!(h.shown, 30);
        h.fill();
        assert_eq!(h.finish(), 1, "only the refused count may fail");
    }

    /// The count's own reply settles it: afterwards the strip's full new count is writable.
    #[test]
    fn the_counts_own_reply_releases_the_bound() {
        let mut h = Harness::new();
        h.count(40);
        h.busy();
        h.step();
        assert_eq!(h.shown, 40);
        assert!(h.link.counts.is_empty());
        h.fill(); // all 40
        assert_eq!(h.finish(), 0);
    }

    /// A Refresh sent before a count answers before the count has run: its list must not
    /// release the bound.
    #[test]
    fn a_refresh_before_the_count_keeps_the_bound() {
        let mut h = Harness::new();
        h.count(20);
        h.busy(); // #1 in flight
        h.link.send(Command::Refresh); // #2
        h.count(10); // #3
        h.step(); // reply #1 (shows 20)
        h.reply(); // the Refresh's list (#2)
        assert_eq!(h.shown, 20);
        h.fill(); // must stop at 10
        assert_eq!(h.finish(), 0);
    }

    /// #964: a refusal names the control that was changed, also after merged writes and with the
    /// next change on its way; a scene's names none.
    #[test]
    fn a_refusal_names_its_control() {
        let mut h = Harness::new();
        h.paint(5); // #1
        h.busy();
        h.count(400); // #2, merged into #3
        h.count(500); // #3, refused (over 120)
        h.link.set(MB, "effect", Value::Bool(true)); // #4, refused (wrong kind)
        h.link.set(MB, "dled1", Value::LedColor(1, [1, 1, 1])); // #5
        h.link.set("mock:mouse", "dpi", Value::Bool(true)); // #6, refused, on another device
        h.gate = None;
        h.link.tx = None;
        h.worker.join().unwrap();
        let mut refused = Vec::new();
        for u in h.updates.try_iter() {
            if let (Some(c), Update::Device(d)) = (h.link.refused(&u), &u) {
                refused.push((d.seq, c));
                let scene = Update::Device(worker::DeviceState {
                    seq: 99,
                    ..d.clone()
                });
                assert_eq!(h.link.refused(&scene).as_deref(), Some(""));
            }
            h.link.replied(&u);
        }
        let of = |n, c: &str| (n, c.to_string());
        assert_eq!(refused, [of(3, "dled1"), of(4, "effect"), of(6, "dpi")]);
        assert!(h.link.targets.is_empty());
    }

    /// Merged writes, Refreshes, failing writes and a command for no device, over two batches:
    /// replies carry exactly the numbers the Link counted, and the last is the Link's own count.
    #[test]
    fn the_worker_and_the_link_count_commands_alike() {
        let mut h = Harness::new();
        h.count(20);
        h.busy(); // #1 in flight; the rest is the second batch
        h.paint(5); // #2, merged away
        h.paint(5); // #3
        h.link.send(Command::Refresh); // #4
        h.link.set(MB, "dled1", Value::LedColor(200, [1, 1, 1])); // #5, refused by the device
        h.link.set("mock:mouse", "dpi", Value::Bool(true)); // #6, refused (wrong kind)
        h.link.send(Command::Refresh); // #7, merged into #8
        h.link.send(Command::Refresh); // #8
        h.link.set("no:such", "x", Value::Bool(true)); // #9: no device, no reply
        h.link.set(MB, "dled1", Value::LedColor(1, [1, 1, 1])); // #10
        let sent = h.link.sent;
        h.gate = None;
        h.link.tx = None;
        h.worker.join().unwrap();
        let seqs: Vec<u64> = h
            .updates
            .try_iter()
            .map(|u| match u {
                Update::Devices(all) => all[0].seq,
                Update::Device(d) | Update::Pushed(d) => d.seq,
                Update::Scene { seq, .. } => seq,
            })
            .collect();
        assert_eq!(seqs, vec![1, 3, 4, 5, 6, 8, 10]);
        assert_eq!(seqs.last(), Some(&sent));
    }

    /// `rgbgui --apply` or a resume asks for a restore (#82); with nothing to restore it gets
    /// no reply, so the close guard mustn't wait for one.
    #[test]
    fn a_restore_command_is_not_a_write_to_wait_for() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut link = Link {
            tx: Some(tx),
            ..Default::default()
        };
        assert_eq!(link.send(Command::Restore), Some(1));
        assert!(link.idle());
        assert_eq!(rx.try_recv(), Ok(Command::Restore));
    }

    /// A restore (#82) isn't a command: its device update repeats the number of the last
    /// command that finished, so it settles what ran up to there and nothing sent after.
    #[test]
    fn a_restore_reply_settles_only_what_already_ran() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut link = Link {
            tx: Some(tx),
            ..Default::default()
        };
        link.set(MB, "dled1", Value::LedCount(20)); // #1
        link.set(MB, "dled1", Value::LedCount(30)); // #2
        let restored = worker::DeviceState {
            id: "test:restored".into(),
            name: "Restored".into(),
            kind: model::DeviceKind::Headset,
            status: Status::Ok,
            unsent: false,
            unsaved: None,
            controls: Vec::new(),
            seq: 1,
            version: 0,
        };
        link.replied(&Update::Device(restored));
        let pending: Vec<u64> = link.counts.values().flatten().map(|p| p.0).collect();
        assert_eq!(pending, [2]);
    }

    /// A scene runs in order like any command (#76): its replies settle a count sent before
    /// it, but not one sent after it, which waits for its own reply. The earlier count goes to
    /// a device that doesn't exist, so it gets no reply of its own and only the scene's settles
    /// it.
    #[test]
    fn a_scene_settles_earlier_counts_but_not_later_ones() {
        let mut h = Harness::new();
        h.gate = None; // every write runs ungated
        h.link.set("no:such", "dled1", Value::LedCount(20)); // #1: no device, no reply
        let scene = h.link.send(Command::Scene(model::Scene::Static([9, 9, 9]))); // #2
        h.count(10); // #3
        let pending = |h: &Harness| -> Vec<u64> {
            let mut v: Vec<u64> = h.link.counts.values().flatten().map(|p| p.0).collect();
            v.sort();
            v
        };
        assert_eq!(pending(&h), [1, 3]);
        let mut device_replies = 0;
        loop {
            let update = h.updates.recv().unwrap();
            h.link.replied(&update);
            match &update {
                Update::Device(d) => {
                    assert_eq!(Some(d.seq), scene, "{}", d.id);
                    device_replies += 1;
                    // #1 ran before the scene: settled; #3 runs after it: still pending
                    assert_eq!(pending(&h), [3]);
                }
                Update::Scene { seq, results, .. } => {
                    assert_eq!(Some(*seq), scene);
                    assert_eq!(results.len(), 4);
                    break;
                }
                Update::Devices(_) | Update::Pushed(_) => panic!("no refresh was sent"),
            }
        }
        assert_eq!(device_replies, 3); // keyboard, mouse, motherboard; the RAM has no plan
        assert_eq!(pending(&h), [3]);
        h.reply(); // #3 runs
        assert!(h.link.counts.is_empty());
        assert_eq!(h.finish(), 0);
    }

    /// #501: until the last value sent to a control has run, no other update puts it back.
    #[test]
    fn a_late_reply_doesnt_put_a_control_back() {
        let mut h = Harness::new();
        let shown = |all: Vec<worker::DeviceState>| {
            let d = all.into_iter().find(|d| d.id == MB).unwrap();
            let kind = |id: &str| d.controls.iter().find(|c| c.id == id).unwrap().kind.clone();
            match (
                kind("speed"),
                kind("effect"),
                kind("enabled"),
                kind("chipset"),
            ) {
                (
                    Kind::Slider { value, .. },
                    Kind::Choice { index, .. },
                    Kind::Toggle(on),
                    Kind::Color(c),
                ) => (value, index, on, c),
                other => panic!("{other:?}"),
            }
        };
        let (red, blue) = ([255, 0, 0], [0, 0, 255]);
        let sets = |h: &mut Harness, speed, effect, on, colour| {
            h.link.set(MB, "speed", Value::Number(speed));
            h.link.set(MB, "effect", Value::Index(effect));
            h.link.set(MB, "enabled", Value::Bool(on));
            h.link.set(MB, "chipset", Value::Color(colour));
        };
        sets(&mut h, 3.0, 1, true, red);
        h.busy();
        h.link.send(Command::Refresh).unwrap();
        sets(&mut h, 7.0, 2, false, blue);
        // the first four replies, and the list the Refresh brings, which has all the old values
        let last = (7.0, Some(2), Some(false), Some(blue));
        for _ in 0..4 {
            assert_eq!(shown(h.step()), last);
        }
        assert_eq!(shown(h.reply()), last);
        // then it's the device's word again, also for a value that it doesn't take as sent
        h.link.set(MB, "speed", Value::Number(100.0));
        for _ in 0..4 {
            assert_eq!(shown(h.step()), last);
        }
        assert_eq!(shown(h.step()), last);
        assert!(h.link.values.is_empty());
        assert_eq!(h.finish(), 1, "the speed of 100 is refused");
    }

    /// A scene sent after a change shows its own values, and one sent before it the change's.
    #[test]
    fn a_scene_and_a_kept_value_each_show_when_they_come_last() {
        for scene_last in [true, false] {
            let mut h = Harness::new();
            h.link.set(MB, "speed", Value::Number(3.0));
            h.busy();
            let pulse = |h: &mut Harness| h.link.set(MB, "effect", Value::Index(1));
            if scene_last {
                pulse(&mut h);
            }
            let scene = h.link.send(Command::Scene(model::Scene::Rainbow)).unwrap();
            if !scene_last {
                pulse(&mut h);
            }
            h.gate = None; // everything runs
            let mut seen = Vec::new();
            while seen.last().is_none_or(|&(seq, _)| seq < 3) {
                for d in h.reply().into_iter().filter(|d| d.id == MB) {
                    let c = d.controls.iter().find(|c| c.id == "effect").unwrap();
                    let Kind::Choice { index, .. } = c.kind else {
                        panic!()
                    };
                    seen.push((d.seq, index));
                }
            }
            let (pulse, cycle) = (Some(1), Some(2));
            let want = match scene_last {
                true => [(1, pulse), (2, pulse), (scene, cycle)],
                false => [(1, pulse), (scene, pulse), (3, pulse)],
            };
            assert_eq!(seen, want, "scene last: {scene_last}");
        }
    }

    /// #454: whichever kind of update brought the page its state.
    #[test]
    fn a_change_carries_the_version_its_page_shows() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut link = Link {
            tx: Some(tx),
            ..Default::default()
        };
        let state = |id: &str, version| worker::DeviceState {
            id: id.into(),
            name: String::new(),
            kind: rgbgui::model::DeviceKind::Mouse,
            status: Status::Ok,
            unsent: false,
            unsaved: None,
            controls: vec![],
            seq: 0,
            version,
        };
        let mut seen = |update: Option<Update>| {
            update.iter().for_each(|u| link.replied(u));
            link.set("b", "save", Value::Trigger);
            match rx.try_recv().unwrap() {
                Command::Set { seen, .. } => seen,
                c => panic!("{c:?}"),
            }
        };
        assert_eq!(seen(None), 0);
        assert_eq!(seen(Some(Update::Device(state("b", 1)))), 1);
        assert_eq!(seen(Some(Update::Device(state("a", 7)))), 1, "another's");
        assert_eq!(seen(Some(Update::Pushed(state("b", 2)))), 2);
        let all = vec![state("a", 8), state("b", 3)];
        assert_eq!(seen(Some(Update::Devices(all))), 3);
    }

    /// A scene that writes no device still answers, with its number: that settles the counts,
    /// the key-map actions and the batches (#115) up to it, and none after it.
    #[test]
    fn a_scene_reply_alone_settles_everything_before_it() {
        let mut link = Link::default();
        link.counts
            .insert((MB.into(), "dled1".into()), vec![(1, 20), (3, 10)]);
        link.actions.insert(("kb".into(), "layer1".into(), 4), 1);
        link.actions.insert(("kb".into(), "layer1".into(), 5), 3);
        link.batches.insert(
            "kb".into(),
            Batch {
                first: 1,
                last: 1,
                ..Default::default()
            },
        );
        link.batches.insert(
            "mouse".into(),
            Batch {
                first: 3,
                last: 3,
                ..Default::default()
            },
        );
        link.replied(&Update::Scene {
            seq: 2,
            scene: model::Scene::Off,
            results: vec![],
        });
        assert_eq!(
            link.counts[&(MB.to_string(), "dled1".to_string())],
            [(3, 10)]
        );
        assert!(!link.action_pending("kb", "layer1", 4));
        assert!(link.action_pending("kb", "layer1", 5));
        // the batch that ended before the scene is over; the later one still holds its refusal
        assert!(!link.batches.contains_key("kb"));
        assert!(link.batches.contains_key("mouse"));
    }

    /// A smaller count in flight, then one the device refuses: the device stays at the smaller
    /// one, so a Fill must stop there, not at the refused count or the 30 the UI shows.
    #[test]
    fn a_refused_later_count_does_not_lift_a_smaller_one_in_flight() {
        let mut h = Harness::new();
        h.count(10);
        h.busy(); // #1 in flight
        h.count(500); // #2, refused (over 120)
        h.fill();
        assert_eq!(h.finish(), 1, "only the refused count may fail");
    }

    /// An older reply from another device doesn't release a strip's newer count.
    #[test]
    fn another_devices_older_reply_keeps_the_bound() {
        let mut h = Harness::new();
        h.count(20);
        h.busy(); // #1
        h.link.set("mock:mouse", "dpi", Value::Number(800.0)); // #2, not gated
        h.count(10); // #3
        h.step(); // reply #1 (shows 20)
        h.reply(); // the mouse's reply #2
        h.fill(); // must stop at 10
        assert_eq!(h.finish(), 0);
    }

    /// A Connection dropped without `finish` (as tests do) closes the channel, so the worker
    /// drains and ends, though another holder of the Link (the worker's reply closure) remains.
    #[test]
    fn dropping_a_connection_lets_the_worker_end() {
        let (connection, link, counts, _) = stand_in(3, quick);
        let handle = connection.worker.lock().unwrap().take().unwrap().handle;
        drop(connection);
        // headroom for a loaded machine: it ends in milliseconds, and only a hang uses this
        let deadline = Instant::now() + Duration::from_secs(30);
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.is_finished(), "the worker kept waiting for commands");
        assert_eq!(
            counts.1.load(Ordering::SeqCst),
            3,
            "queued commands not drained"
        );
        drop(link);
    }

    fn key_map() -> Control {
        let key = |label: &str, x: f32, led| model::Key {
            label: label.into(),
            x,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            led_index: led,
        };
        control(model::Control::new(
            "layer1",
            "Layer 1",
            Kind::KeyMap {
                // the knob's led_index repeats another key's; key maps index by position
                keys: vec![key("A", 0.0, 7), key("Knob", 1.0, 7), key("C", 2.0, 3)],
                actions: vec![
                    Some(model::Action::Named(1)),
                    None,
                    Some(model::Action::Keys(vec![0x0007_00E0, 0x0007_0006])),
                ],
                options: vec!["Default".into(), "Vol +".into()],
                max_keys: 3,
            },
        ))
    }

    #[test]
    fn key_maps_number_keys_by_position_and_show_their_actions() {
        let c = key_map();
        assert_eq!(c.kind, ControlKind::KeyMap);
        let keys: Vec<Key> = c.keys.iter().collect();
        assert_eq!(
            keys.iter().map(|k| k.led).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        let texts: Vec<String> = keys.iter().map(|k| k.text.to_string()).collect();
        assert_eq!(texts, vec!["Vol +", "—", "L Ctrl + C"]);
        assert_eq!(c.max, 3.0);
    }

    #[test]
    fn key_map_text_input_names_an_option_or_a_chord() {
        let c = key_map();
        assert_eq!(
            from_text(&c, 1, "Vol +"),
            Some(Value::Action(1, model::Action::Named(1)))
        );
        assert_eq!(
            from_text(&c, 2, "L Shift + F13"),
            Some(Value::Action(
                2,
                model::Action::Keys(vec![0x0007_00E1, 0x0007_0068])
            ))
        );
        assert_eq!(from_text(&c, 0, "Nonsense"), None);
    }

    /// A key-map key is pending from the moment its action is sent until the worker has run
    /// it: an older reply (here another device's) doesn't settle it, its own reply does, and
    /// the marking pass reflects that on the UI's keys.
    #[test]
    fn a_key_map_key_is_pending_until_its_action_has_run() {
        const KB: &str = "mock:keyboard";
        let mut h = Harness::gating(KB);
        h.link.set(KB, "nkro", Value::Bool(false)); // #1, held in the gate
        h.busy();
        h.link.set("mock:mouse", "dpi", Value::Number(800.0)); // #2, not gated
        h.link
            .set(KB, "layer1", Value::Action(3, model::Action::Named(4))); // #3
        assert!(h.link.action_pending(KB, "layer1", 3));
        h.step(); // #1 runs: an older reply
        h.reply(); // #2, another device's, older still than #3
        assert!(
            h.link.action_pending(KB, "layer1", 3),
            "settled by an older reply"
        );

        // the UI's keys follow the Link
        let keys = model(vec![
            Key {
                led: 3,
                ..Default::default()
            },
            Key {
                led: 4,
                ..Default::default()
            },
        ]);
        let controls = model([Control {
            id: "layer1".into(),
            kind: ControlKind::KeyMap,
            keys: keys.clone(),
            ..Default::default()
        }]);
        let devices = model([Device {
            id: KB.into(),
            controls,
            ..Default::default()
        }]);
        mark_pending(&devices, &h.link);
        assert!(keys.row_data(0).unwrap().pending && !keys.row_data(1).unwrap().pending);

        h.gate = None; // let #3 run
        h.reply(); // #3
        assert!(!h.link.action_pending(KB, "layer1", 3));
        mark_pending(&devices, &h.link);
        assert!(!keys.row_data(0).unwrap().pending);

        // so does a key's value, and an action button that asks first (#766)
        let control = |id: &str, kind, confirm: &str| Control {
            id: id.into(),
            kind,
            confirm: confirm.into(),
            keys: keys.clone(),
            ..Default::default()
        };
        let controls = model([
            control("key-mode", ControlKind::PerKeyValue, ""),
            control("reset", ControlKind::Action, "It can't be undone."),
            control("save", ControlKind::Action, ""),
        ]);
        let mut device = devices.row_data(0).unwrap();
        device.controls = controls.clone();
        devices.set_row_data(0, device);
        let seen = |link: &Link| {
            mark_pending(&devices, link);
            let running: Vec<bool> = controls.iter().map(|c| c.running).collect();
            (keys.row_data(1).unwrap().pending, running)
        };
        h.link.set(KB, "key-mode", Value::KeyValue(4, 1.0)); // #4
        h.link.set(KB, "reset", Value::Trigger); // #5
        h.link.set(KB, "save", Value::Trigger); // #6
        assert_eq!(seen(&h.link), (true, vec![false, true, false]));
        h.reply(); // #4
        assert_eq!(seen(&h.link), (false, vec![false, true, false]));
        h.reply(); // #5
        assert_eq!(seen(&h.link), (false, vec![false; 3]));
        h.reply(); // #6
        h.link.tx = None;
        h.worker.join().unwrap();
    }

    #[test]
    fn a_picture_says_each_result_once() {
        use crate::PictureEdit;
        let idle = PictureEdit::default();
        let loading = PictureEdit {
            loading: true,
            ..idle.clone()
        };
        let failed = PictureEdit {
            error: "Couldn't open x".into(),
            ..idle.clone()
        };
        let uploading = PictureEdit {
            uploading: true,
            slot: 1,
            ..idle.clone()
        };
        let done = PictureEdit {
            done: true,
            slot: 1,
            ..idle.clone()
        };
        let says = |old, new| picture_news(old, new, |i| format!("Picture {}", i + 1).into());
        assert_eq!(says(&idle, &loading), "");
        assert_eq!(says(&loading, &idle), "Picture loaded");
        assert_eq!(says(&loading, &failed), "Couldn't open x");
        assert_eq!(says(&uploading, &failed), "Couldn't open x", "broken off");
        assert_eq!(says(&idle, &uploading), "Uploading to Picture 2…");
        assert_eq!(says(&uploading, &done), "Sent to Picture 2.");
        assert_eq!(says(&uploading, &idle), "", "refused: the banner says it");
        for same in [&idle, &loading, &failed, &uploading, &done] {
            assert_eq!(says(same, same), "", "at every reply");
        }
        // the warning about a slot's broken picture stands there also while a file loads (#1147)
        let warned = |p: &PictureEdit| PictureEdit {
            error: "The upload to Picture 2 broke off".into(),
            ..p.clone()
        };
        let (loading, loaded) = (warned(&loading), warned(&idle));
        assert_eq!(says(&failed, &loading), "", "it isn't the answer to Load");
        assert_eq!(says(&loading, &loaded), "Picture loaded");
        assert_eq!(says(&loading, &failed), "Couldn't open x");
    }

    #[test]
    fn a_fill_is_one_batch() {
        let strip = Control {
            id: "dled1".into(),
            spoken: "D_LED1".into(),
            kind: ControlKind::Strip,
            value: 3.0,
            ..Default::default()
        };
        let (tx, _worker) = std::sync::mpsc::channel();
        let mut link = Link {
            tx: Some(tx),
            ..Default::default()
        };
        link.fill("board", &strip, rgb(Color::from_rgb_u8(0, 0, 255)));
        let batch = &link.batches["board"];
        assert_eq!((batch.first, batch.last, batch.writes.len()), (1, 3, 3));
        assert_eq!(batch.applied, "D_LED1: filled 3 LEDs");
        let keys = control(model::Control::new(
            "keys",
            "Key colours",
            Kind::PerKey {
                keys: vec![mk("A", 0), mk("B", 1)],
                colors: vec![None; 2],
            },
        ));
        link.fill("keyboard", &keys, rgb(Color::from_rgb_u8(0, 0, 255)));
        assert_eq!(
            link.batches["keyboard"].applied,
            "Key colours: filled 2 keys; Apply key colours sends them"
        );
        // what is said once it has run: nothing to apply if the keys had that colour already
        for (id, enabled, said) in [
            ("keys_discard", false, "Key colours: filled 2 keys"),
            (
                "keys_discard@2",
                true,
                "Key colours: filled 2 keys; Apply key colours sends them",
            ),
        ] {
            link.batches.clear();
            link.fill("keyboard", &keys, rgb(Color::from_rgb_u8(0, 0, 255)));
            let discard = model::Control {
                enabled,
                ..model::Control::new(id, "Discard key colours", Kind::Action)
            };
            link.replied(&Update::Device(worker::DeviceState {
                id: "keyboard".into(),
                name: String::new(),
                kind: model::DeviceKind::Keyboard,
                status: Status::Ok,
                unsent: false,
                unsaved: None,
                controls: vec![discard],
                seq: link.sent,
                version: 0,
            }));
            assert_eq!(std::mem::take(&mut link.applied), said);
        }
    }

    /// From rgbgui-92: a refusal in the middle of an "Apply to selected keys" stays on the
    /// banner after the next key's success, until something after the batch replies.
    #[test]
    fn a_batch_keeps_its_first_refusal_on_the_banner_until_it_has_run() {
        const KB: &str = "mock:keyboard";
        let mut h = Harness::gating("mock:mouse"); // the keyboard runs freely
        let action = |n| Value::Action(0, model::Action::Named(n));
        h.link.set(KB, "layer1", action(1)); // #1 ok
        h.link
            .set(KB, "layer1", Value::Action(1, model::Action::Named(99))); // #2 refused
        h.link
            .set(KB, "layer1", Value::Action(2, model::Action::Named(1))); // #3 ok
        let fn_key = 58; // the mock refuses to remap Fn, with its own message
        h.link.set(KB, "layer1", action(1)); // #4 ok
        h.link
            .set(KB, "layer1", Value::Action(fn_key, model::Action::Named(1))); // #5 refused
        h.link.batch(KB, 1);
        let devices = VecModel::from(vec![Device {
            id: KB.into(),
            ..Default::default()
        }]);
        let banner = |link: &Link| {
            hold_batch_errors(&devices, link);
            devices.row_data(0).unwrap()
        };
        for _ in 0..4 {
            h.reply();
        }
        let running = banner(&h.link);
        assert_eq!(running.state, DeviceState::Refused);
        assert!(!running.message.contains("changes made"), "{running:?}");
        assert!(running.partial, "some of it is on the keyboard already");
        h.reply();
        let held = h.link.batches.get(KB).and_then(|b| b.error.clone());
        let Some((DeviceState::Refused, first, _)) = held else {
            panic!("the refusal wasn't kept")
        };
        assert!(
            !first.contains("Fn"),
            "a later refusal replaced the first: {first}"
        );

        // refused first: "Not changed" is true until the next one is made
        let mut link = Link::default();
        let batch = Batch {
            first: 1,
            last: 3,
            writes: [1, 2, 3].into(),
            error: Some((DeviceState::Refused, first.clone(), Instant::now())),
            ..Default::default()
        };
        link.batches.insert(KB.into(), batch);
        assert!(!banner(&link).partial);
        link.batches.get_mut(KB).unwrap().done = 1;
        assert!(banner(&link).partial, "only the title changes");

        // the banner shows it, though most replies were Ok, and now says how much was changed
        let mut row = banner(&h.link);
        assert_eq!(row.state, DeviceState::Refused);
        assert_eq!(row.message, format!("{first} (3 of 5 changes made)"));
        assert!(row.partial);
        row.state = DeviceState::Disconnected;
        devices.set_row_data(0, row);
        assert_eq!(banner(&h.link).state, DeviceState::Disconnected);

        // a device error later in the batch isn't hidden by it, and then stays (#511)
        let mut link = Link::default();
        let error = Some((DeviceState::Refused, first, Instant::now()));
        link.batches.insert(
            KB.into(),
            Batch {
                first: 1,
                last: 5,
                error,
                ..Default::default()
            },
        );
        for status in ["gone", "gone again"].map(|e| Status::Error(e.into())) {
            let update = Update::Device(worker::DeviceState {
                id: KB.into(),
                name: KB.into(),
                kind: model::DeviceKind::Keyboard,
                status,
                unsent: false,
                controls: vec![],
                unsaved: None,
                seq: 5,
                version: 0,
            });
            link.replied(&update);
        }
        let held = link.batches[KB].error.clone();
        assert!(matches!(&held, Some((DeviceState::Error, m, _)) if m == "Gone"));
        // also at a refresh right after the batch that finds the device fine (#525)
        let read = worker::DeviceState {
            id: KB.into(),
            name: KB.into(),
            kind: model::DeviceKind::Keyboard,
            status: Status::Ok,
            unsent: false,
            controls: vec![],
            unsaved: None,
            seq: 6,
            version: 0,
        };
        link.replied(&Update::Devices(vec![read]));
        assert_eq!(link.batches[KB].error, held);

        // a later command's reply ends the batch
        h.link.set(KB, "nkro", Value::Bool(false));
        h.reply();
        assert!(h.link.batches.is_empty());
        h.gate = None;
        h.link.tx = None;
        h.worker.join().unwrap();
    }

    /// The close guard: not idle while a write is queued; a Refresh sent as a barrier is
    /// answered only after every earlier command has run, even one for a device that never
    /// replies.
    #[test]
    fn the_close_guard_waits_for_its_barrier() {
        let mut h = Harness::new();
        assert!(h.link.idle());
        h.count(40); // #1, held in the gate
        h.busy();
        h.link.set("no:such", "x", Value::Bool(true)); // #2: never answered
        assert!(!h.link.idle());
        h.link.closing = h.link.send(Command::Refresh); // #3, the barrier
        h.step(); // #1's reply
        assert!(!h.link.drained(), "drained before the barrier ran");
        h.reply(); // the barrier's list
        assert!(h.link.drained());
        assert!(h.link.idle());
        h.gate = None;
        h.link.tx = None;
        h.worker.join().unwrap();
    }

    /// #529: the first device's reply isn't the end of the scene, only its report is.
    #[test]
    fn a_scene_is_waited_for_until_its_report() {
        let mut h = Harness::new();
        h.gate = None; // every write runs ungated
        let scene = || Command::Scene(model::Scene::Static([9, 9, 9]));
        h.link.send(scene());
        let mut devices = 0;
        loop {
            let update = h.updates.recv_timeout(Duration::from_secs(10)).unwrap();
            h.link.replied(&update);
            let report = matches!(update, Update::Scene { .. });
            assert_eq!(h.link.idle(), report, "{update:?}");
            if report {
                break;
            }
            devices += 1;
        }
        assert!(devices > 1);
        // a later refresh settles one whose report never came, so the window can't stay for ever
        h.link.send(scene());
        h.link.send(Command::Refresh);
        h.link.replied(&Update::Devices(vec![]));
        assert!(h.link.idle());
        assert_eq!(h.finish(), 0);
    }

    /// From the orchestrator: a refusal still in flight from before a batch (a scene's, say)
    /// isn't the batch's, so the banner doesn't hold it.
    #[test]
    fn a_refusal_from_before_the_batch_isnt_held() {
        const KB: &str = "mock:keyboard";
        let mut h = Harness::gating("mock:mouse");
        let fn_key = 58; // the mock refuses to remap Fn
        h.link
            .set(KB, "layer1", Value::Action(fn_key, model::Action::Named(1))); // #1 refused
        h.link
            .set(KB, "layer1", Value::Action(0, model::Action::Named(1))); // #2, the batch
        h.link.batch(KB, 2);
        h.reply();
        h.reply();
        assert!(h.link.batches.get(KB).is_some_and(|b| b.error.is_none()));
        h.gate = None;
        h.link.tx = None;
        h.worker.join().unwrap();
    }

    /// With no devices, a Refresh's list is empty; it still answers what was sent, or the
    /// close guard would wait for ever.
    #[test]
    fn an_empty_device_list_answers_everything_sent() {
        let mut h = Harness::new();
        h.link.closing = h.link.send(Command::Refresh);
        h.link.replied(&Update::Devices(vec![]));
        assert!(h.link.idle() && h.link.drained());
        h.gate = None;
        h.link.tx = None;
        h.worker.join().unwrap();
    }

    /// From the #141 review: a second Apply on the same device while the first batch runs
    /// keeps the first batch's refusal until both have run.
    #[test]
    fn a_second_batch_keeps_the_first_ones_refusal() {
        const KB: &str = "mock:keyboard";
        let mut h = Harness::gating(KB);
        let fn_key = 58; // the mock refuses to remap Fn
        h.link
            .set(KB, "layer1", Value::Action(fn_key, model::Action::Named(1))); // #1, held
        h.busy();
        h.link.batch(KB, 1);
        // a second Apply while the first still runs
        h.link
            .set(KB, "layer1", Value::Action(0, model::Action::Named(1))); // #2
        h.link.batch(KB, 2);
        h.step(); // #1's refusal
        h.gate = None;
        h.reply(); // #2's success
        let held = h.link.batches.get(KB).and_then(|b| b.error.clone());
        assert!(
            matches!(held, Some((DeviceState::Refused, ..))),
            "the first refusal was dropped"
        );
        // once both have run, a new batch starts clean
        h.link
            .set(KB, "layer1", Value::Action(1, model::Action::Named(1))); // #3
        h.link.batch(KB, 3);
        assert!(
            h.link.batches.get(KB).is_some_and(|b| b.error.is_none()),
            "an old refusal stuck"
        );
        h.reply();
        h.link.tx = None;
        h.worker.join().unwrap();
    }

    /// #897: an "Apply to selected keys" is spoken when its last key has been taken, not before,
    /// and never when one was refused. One that joins a running one doesn't silence it.
    #[test]
    fn a_whole_batch_is_said_once_it_has_run() {
        const KB: &str = "mock:keyboard";
        let mut h = Harness::gating("mock:mouse"); // the keyboard runs freely
        let control = |label: &str, leds: &[i32]| {
            let key = |&led| Key {
                led,
                selected: true,
                ..Default::default()
            };
            Control {
                id: "layer1".into(),
                spoken: label.into(),
                keys: model(leds.iter().map(key)),
                ..Default::default()
            }
        };
        let action = |key| Value::Action(key, model::Action::Named(1));
        h.link.apply(KB, &control("Layer 1", &[0, 1]), action);
        h.reply();
        assert_eq!(h.link.applied, "", "said before the last key");
        h.link.apply(KB, &control("Taps", &[2]), action);
        h.reply();
        h.reply();
        let said = std::mem::take(&mut h.link.applied);
        assert_eq!(said, "Layer 1: applied to 2 keys. Taps: applied to 1 key");
        let fn_key = 58; // the mock refuses to remap Fn
        h.link.apply(KB, &control("Layer 1", &[fn_key, 0]), action);
        h.reply();
        h.reply();
        assert_eq!(h.link.applied, "", "a refused key is the banner's");
        h.gate = None;
        h.link.tx = None;
        h.worker.join().unwrap();
    }

    /// The words about Save to mouse are true only while it can be pressed (#933).
    #[test]
    fn save_to_mouse_is_named_only_while_it_can_be_pressed() {
        let buttons = |label: &str| Control {
            id: "buttons".into(),
            spoken: label.into(),
            of_buttons: true,
            keys: model([Key {
                selected: true,
                ..Default::default()
            }]),
            ..Default::default()
        };
        let said = |off: Option<&str>| {
            let (tx, _commands) = std::sync::mpsc::channel();
            let mut link = Link {
                tx: Some(tx),
                ..Default::default()
            };
            // two at once: the words come once, at the end
            for label in ["Buttons", "G-Shift buttons"] {
                let action = |key| Value::Action(key, model::Action::Named(1));
                link.apply("m", &buttons(label), action);
            }
            for seq in [1, 2] {
                link.replied(&Update::Device(worker::DeviceState {
                    id: "m".into(),
                    name: "M".into(),
                    kind: model::DeviceKind::Mouse,
                    status: worker::Status::Ok,
                    unsent: false,
                    unsaved: None,
                    controls: vec![
                        model::Control::new("save@1", "Save to mouse", Kind::Action)
                            .unavailable(off),
                    ],
                    seq,
                    version: 0,
                }));
            }
            link.applied
        };
        let applied = "Buttons: applied to 1 button. G-Shift buttons: applied to 1 button";
        assert_eq!(said(Some("read-only")), applied);
        assert_eq!(said(None), format!("{applied}; Save to mouse stores it"));
    }

    /// #525: "Apply to selected keys" with a refused key before one that's taken. The worker's
    /// last word is Ok, so only the batch knows the reason, and a refresh can come right after.
    #[test]
    fn a_refresh_leaves_a_batchs_refusal_until_there_was_time_to_read_it() {
        const KB: &str = "mock:keyboard";
        let refused = |h: &Harness| h.link.batches.get(KB).is_some_and(|b| b.error.is_some());
        let mut h = Harness::gating("mock:mouse"); // the keyboard runs freely
        let batch = |h: &mut Harness| {
            let fn_key = 58; // the mock refuses to remap Fn
            for key in [fn_key, 0] {
                let action = model::Action::Named(1);
                h.link.set(KB, "layer1", Value::Action(key, action));
            }
            h.link.batch(KB, h.link.sent - 1);
            h.reply();
            h.reply();
            assert!(refused(h));
        };
        let refresh = |h: &mut Harness| {
            h.link.send(Command::Refresh);
            h.reply();
            refused(h)
        };
        let age = |h: &mut Harness, by: Duration| {
            let error = h.link.batches.get_mut(KB).unwrap().error.as_mut();
            error.unwrap().2 -= by;
        };
        batch(&mut h);
        assert!(refresh(&mut h), "gone at the next refresh");
        assert!(refresh(&mut h));
        // refreshes in between don't make it stay longer
        age(&mut h, worker::READABLE);
        assert!(!refresh(&mut h), "it never ends");

        // a series that ran for longer than that: its count came with the last reply
        for key in [58, 0] {
            let action = model::Action::Named(1);
            h.link.set(KB, "layer1", Value::Action(key, action));
        }
        h.link.batch(KB, h.link.sent - 1);
        h.reply();
        age(&mut h, worker::READABLE);
        h.reply();
        assert!(refresh(&mut h), "the count is gone before it can be read");
        age(&mut h, worker::READABLE);
        assert!(!refresh(&mut h), "it never ends");

        // the device's next command ends it at once
        batch(&mut h);
        h.link.set(KB, "nkro", Value::Bool(false));
        h.reply();
        assert!(!refused(&h));

        // and so does its loss, however the app hears of it
        let lost = |seq| worker::DeviceState {
            id: KB.into(),
            name: KB.into(),
            kind: model::DeviceKind::Keyboard,
            status: Status::Disconnected,
            unsent: false,
            controls: vec![],
            unsaved: None,
            seq,
            version: 0,
        };
        batch(&mut h);
        h.link.replied(&Update::Pushed(lost(h.link.answered)));
        assert!(!refused(&h), "a pushed loss");
        batch(&mut h);
        let seq = h.link.send(Command::Refresh).unwrap();
        h.link.replied(&Update::Devices(vec![lost(seq)]));
        assert!(!refused(&h), "a loss in a refresh");
        h.gate = None;
        h.link.tx = None;
        h.worker.join().unwrap();
    }

    #[test]
    fn a_decoder_panic_still_reports_back() {
        let r: Result<(), String> = reported("x.png", || panic!("decoder bug"));
        assert_eq!(r.unwrap_err(), "Couldn't read x.png: the decoder failed.");
        assert_eq!(reported("x.png", || Ok::<_, String>(1)), Ok(1));
    }

    /// A key grid reaches the UI with every column's allowed options spelled out and each
    /// key's cells flattened, -1 where the device can't tell.
    #[test]
    fn key_grids_spell_out_allowed_options_and_flatten_cells() {
        let key = |label: &str, x: f32| model::Key {
            label: label.into(),
            x,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            led_index: 0,
        };
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let c = control(model::Control::new(
            "dks",
            "DKS",
            Kind::KeyGrid {
                keys: vec![key("A", 0.0), key("B", 1.0)],
                rows: names(&["Row 1"]),
                cols: names(&["Press", "Release"]),
                options: names(&["None", "Tap", "Hold"]),
                allowed: vec![vec![], vec![0, 1]],
                values: vec![None, Some(vec![2, 1])],
            },
        ));
        assert_eq!(c.kind, ControlKind::KeyGrid);
        let allowed: Vec<Vec<i32>> = c.grid_allowed.iter().map(|a| a.iter().collect()).collect();
        assert_eq!(allowed, [vec![0, 1, 2], vec![0, 1]]);
        assert_eq!(c.cells.iter().collect::<Vec<_>>(), [-1, -1, 2, 1]);
        let texts: Vec<String> = c.keys.iter().map(|k| k.text.to_string()).collect();
        assert_eq!(texts, ["—", "set"]);
        assert_eq!(c.keys.row_data(1).unwrap().led, 1, "indexed by position");
    }

    #[test]
    fn the_focus_is_kept_only_for_a_control_that_is_still_there() {
        let kept = |id: &str| {
            let mut controls = ["mode", "key-mode"].into_iter();
            controls.any(|c| in_control(id, "mock:kb", c))
        };
        assert!(kept("mock:kb/mode") && kept("mock:kb/key-mode/apply"));
        assert!(!kept("mock:kb/speed") && !kept("mock:kb/mode2"));
        assert!(!kept("mock:kb2/mode") && !kept("mock:kb") && !kept(""));
    }

    /// The rest get new rows, and `hand_over_focus` asks for the focus only for those (#954).
    #[test]
    fn after_a_refusal_only_controls_without_a_value_of_their_own_stay() {
        let c = |kind, option: &str| Control {
            id: "c".into(),
            kind,
            options: model([option.into()]),
            ..Default::default()
        };
        use ControlKind::{Choice, KeyMap, Macros, PerKey, PerKeyValue, Slider, Strip};
        for kind in [KeyMap, PerKeyValue, Strip, PerKey, Macros, Choice, Slider] {
            let keeps = !matches!(kind, Choice | Slider);
            for refused in ["c", ""] {
                assert_eq!(stays(&c(kind, "a"), &c(kind, "a"), Some(refused)), keeps);
            }
            // a key map's actions may get other names (#1059), but not another number
            let renamed = stays(&c(kind, "a"), &c(kind, "b"), Some("other"));
            assert_eq!(renamed, kind == KeyMap);
            let more = Control {
                options: model(["a".into(), "b".into()]),
                ..c(kind, "a")
            };
            assert!(!stays(&c(kind, "a"), &more, Some("other")));
            assert!(stays(&c(kind, "a"), &c(kind, "a"), Some("other")));
            assert!(stays(&c(kind, "a"), &c(kind, "a"), None));
        }
    }

    #[test]
    fn banner_messages_read_as_sentences() {
        let of_part = |kind| status(&Status::Disconnected, kind).1;
        let status = |s: &Status| status(s, model::DeviceKind::Other);
        let (_, m) = status(&Status::Error("set the key's mode to DKS first".into()));
        assert_eq!(m, "Set the key's mode to DKS first");
        assert_eq!(status(&Status::Error(String::new())).1, "");
        let failed = Status::Error("Input/output error (os error 5)".into());
        let said = format!("Input/output error (os error 5).\n{TRY_AGAIN}");
        assert_eq!(status(&failed), (DeviceState::Error, said));
        let advice = "Repairing failed: broken pipe (os error 32); save again to retry";
        assert_eq!(status(&Status::Error(advice.into())).1, advice);
        let (_, m) = status(&Status::Disconnected);
        assert!(m.contains("restart RGB GUI"), "{m}");
        {
            use model::DeviceKind::{Gpu, Motherboard, Ram};
            for kind in [Gpu, Motherboard, Ram] {
                assert!(
                    !of_part(kind).contains("USB"),
                    "{kind:?}: nobody plugs it in"
                );
            }
        }
        let denied = Status::PermissionDenied("Permission denied (os error 13)".into());
        let (state, m) = status(&denied);
        assert_eq!(state, DeviceState::Permission);
        assert!(m.starts_with("Permission denied (os error 13).\nIf you have just"));
        // a driver's own guard: rebooting wouldn't help
        let guard = "opcode 0x1b is not allowed on this keyboard";
        let (_, m) = status(&Status::PermissionDenied(guard.into()));
        assert_eq!(m, "Opcode 0x1b is not allowed on this keyboard");
    }

    #[test]
    fn only_a_mouses_keys_are_called_buttons() {
        for kind in [model::DeviceKind::Mouse, model::DeviceKind::Keyboard] {
            let d = device(worker::DeviceState {
                id: "d".into(),
                name: "D".into(),
                kind,
                status: Status::Ok,
                unsent: false,
                controls: vec![model::Control::new("map", "Map", Kind::Action)],
                unsaved: None,
                seq: 0,
                version: 0,
            });
            let buttons = d.controls.row_data(0).unwrap().of_buttons;
            assert_eq!(buttons, kind == model::DeviceKind::Mouse);
        }
    }
}

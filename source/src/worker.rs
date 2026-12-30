//! Device I/O on its own thread. The UI sends `Command`s and gets `Update`s back on the
//! Slint event loop.

use crate::devices;
use crate::model::{
    self, Changed, Control, Device, DeviceKind, Fit, Kind, Reconnect, Scene, ScenePlan, Value,
    Watcher,
};
use crate::restore::{self, Restore};
use crate::scene::{self, SceneResult};
use std::collections::VecDeque;
use std::io;
use std::mem::discriminant;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long the queue stays empty before changed settings are saved, so a colour drag ends
/// in one save.
const SAVE_AFTER: Duration = Duration::from_millis(500);

/// What one call of `Device::background` may take (#239). The queue must also have been quiet
/// for `SAVE_AFTER` before the first call, so idle work never mixes into a colour drag.
const IDLE_SLICE: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Re-read every device, for example to update battery levels.
    Refresh,
    Set {
        device: String,
        control: String,
        value: Value,
        /// The `DeviceState::version` the page had when the user made the change.
        seen: u64,
    },
    /// Shows a lighting scene on every device (#76).
    Scene(Scene),
    /// Restores the saved settings of every device whose restore switch is on, as
    /// after a power-on (#82): `rgbgui --apply`. Each device that can restore replies with a
    /// fresh read, toggle on or off, numbered like the command; with no such device nothing
    /// replies.
    Restore,
    /// The machine woke from a suspend: `Restore`, but a device that can't be read back may have
    /// lost its lighting, so its driver forgets what it shows, whatever is saved, and a restore
    /// that just ran doesn't hold this one back (#287).
    Woke,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Ok,
    /// The last change was refused before anything was written (`model::refusal`); the device
    /// itself is fine.
    Refused(String),
    Error(String),
    PermissionDenied(String),
    Disconnected,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceState {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
    pub status: Status,
    /// The last list read from the device: kept when a read fails.
    pub controls: Vec<Control>,
    /// See `Device::unsaved`.
    pub unsaved: Option<String>,
    /// The command this answers, numbered 1, 2, … in the order the worker received them
    /// (merged-away writes included), so a sender counting its sends the same way can tell
    /// which of its commands have run. For a Refresh's list, that Refresh; 0 at detection.
    pub seq: u64,
    /// Goes up when a read finds that something else changed the device, or another one is
    /// there (`Device::take_changed`), and belongs to `controls`: a failed read keeps both.
    pub version: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Update {
    /// After detection, unread (no controls yet, #226), and after each `Refresh`, read.
    Devices(Vec<DeviceState>),
    /// After each `Set`, whether it worked or not, after a scene for each device it wrote, and
    /// at startup for each device as it's read, after the detection list (seq 0).
    Device(DeviceState),
    /// After a `Scene`, once every device's own update is out: what each device could show,
    /// in the order they were written. `seq` numbers the scene like `DeviceState::seq`.
    Scene { seq: u64, results: Vec<SceneResult> },
    /// A device's state after it pushed an event (`Device::watcher`) or did idle work
    /// (`Device::background`, #239). It answers no command:
    /// `seq` is the last one finished, and an error in it is the last command's, still shown, or
    /// the read's own.
    Pushed(DeviceState),
}

/// What the worker waits for: commands, and, while any device has a watcher, its events.
enum In {
    Command(Command),
    /// The slot whose watcher returned, and its flag that a wake is queued: the worker clears
    /// it before the read, so each device has at most one wake waiting, however fast it pushes.
    Pushed(usize, Arc<AtomicBool>),
    /// Every command Sender is gone.
    Closed,
}

/// The commands alone, or merged with the watchers' events by a forwarding thread. Only a
/// device with a watcher costs a thread, and without one commands batch exactly as before.
enum Inbox {
    Commands(Receiver<Command>),
    Merged(Receiver<In>),
}

impl Inbox {
    /// The next item; None when `wait` passed first. With no `wait`, it waits as long as it takes.
    fn next(&self, wait: Option<Duration>) -> Option<In> {
        let next = match self {
            Inbox::Commands(rx) => receive(rx, wait).map(In::Command),
            Inbox::Merged(rx) => receive(rx, wait),
        };
        match next {
            Ok(item) => Some(item),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(In::Closed),
        }
    }

    /// An item that is already waiting.
    fn queued(&self) -> Option<In> {
        match self {
            Inbox::Commands(rx) => rx.try_recv().ok().map(In::Command),
            Inbox::Merged(rx) => rx.try_recv().ok(),
        }
    }
}

fn receive<T>(rx: &Receiver<T>, wait: Option<Duration>) -> Result<T, RecvTimeoutError> {
    match wait {
        Some(wait) => rx.recv_timeout(wait),
        None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
    }
}

/// Starts each watcher on a thread of its own, and a thread that forwards the commands, all
/// into one channel. None of them is joined: a watcher blocked in a read must never hold up
/// the exit, and once the worker is gone its next send fails and it ends. Returns each
/// watcher's queued flag too, for the worker to clear when it ends (`unblock`).
fn merge(
    commands: Receiver<Command>,
    watchers: Vec<(usize, String, Watcher)>,
) -> (Inbox, Vec<Arc<AtomicBool>>) {
    if watchers.is_empty() {
        return (Inbox::Commands(commands), Vec::new());
    }
    let (tx, rx) = mpsc::channel();
    let mut flags = Vec::new();
    for (slot, id, mut watch) in watchers {
        let tx = tx.clone();
        let queued = Arc::new(AtomicBool::new(false));
        flags.push(queued.clone());
        let watching = move || loop {
            match watch() {
                // the wake already waiting reads this event too
                Ok(()) if queued.swap(true, Ordering::AcqRel) => {}
                Ok(()) if tx.send(In::Pushed(slot, queued.clone())).is_ok() => {}
                Ok(()) => return,
                // the timed refresh still reads the device
                Err(e) => return eprintln!("{id}: no longer watching for events: {e}"),
            }
        };
        if let Err(e) = thread::Builder::new()
            .name("watcher".into())
            .spawn(watching)
        {
            eprintln!("worker: no watcher thread: {e}");
        }
    }
    thread::spawn(move || {
        for command in commands {
            if tx.send(In::Command(command)).is_err() {
                return;
            }
        }
        let _ = tx.send(In::Closed);
    });
    (Inbox::Merged(rx), flags)
}

/// When the worker ends: a wake still queued (dropped at a stop, or after `Closed`) would keep
/// its watcher from ever sending again, and so from finding the worker gone. Dropping the
/// channel first, then clearing the flags, makes each watcher's next send fail, and it ends.
fn unblock(inbox: Inbox, queued: &[Arc<AtomicBool>]) {
    drop(inbox);
    queued
        .iter()
        .for_each(|q| q.store(false, Ordering::Release));
}

/// The worker thread. It ends once every Sender is dropped and the queued commands are done,
/// or, after `stop` is set, once the command in flight is done (of a scene, only the device in
/// progress).
pub struct Worker {
    pub handle: JoinHandle<()>,
    pub stop: Arc<AtomicBool>,
}

/// Detects devices on a new thread and serves commands there. `apply` runs on the Slint
/// event loop, so it can build models and touch the window. Call it after the window exists:
/// an update that arrives before the event loop runs is dropped.
pub fn spawn(apply: impl Fn(Update) + Send + Clone + 'static) -> (Sender<Command>, Worker) {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let handle = thread::spawn(move || {
        let send = |update: Update| {
            let apply = apply.clone();
            // Fails only once the window has closed, while queued writes drain: nothing to show.
            let _ = slint::invoke_from_event_loop(move || apply(update));
        };
        // Low-battery checks; `show` sends each notification from a thread of its own.
        let send = with_battery_watch(send, crate::notify::show, std::time::Instant::now);
        let start = Instant::now();
        let devices = devices::detect();
        if timing() {
            eprintln!(
                "rgbgui: startup timing: detected {} devices in {:.1?}",
                devices.len(),
                start.elapsed()
            );
        }
        run_until(devices, rx, send, &flag)
    });
    (tx, Worker { handle, stop })
}

/// Wraps `send` so every device-list update is checked for low batteries first; `show` gets
/// each notification that is due at `clock()`.
pub fn with_battery_watch(
    send: impl Fn(Update),
    show: impl Fn(&crate::notify::Notification),
    clock: impl Fn() -> std::time::Instant,
) -> impl Fn(Update) {
    let watch = std::cell::RefCell::new(crate::notify::BatteryWatch::default());
    move |update| {
        if let Update::Devices(list) = &update {
            watch
                .borrow_mut()
                .check(list, clock())
                .iter()
                .for_each(&show);
        }
        send(update)
    }
}

/// How long a refresh leaves the message about a refused or failed change on its page: it says
/// why the change is gone.
pub const READABLE: Duration = Duration::from_secs(10);

/// The worker loop, separate from Slint so tests can drive it.
pub fn run(devices: Vec<Box<dyn Device>>, commands: Receiver<Command>, send: impl Fn(Update)) {
    run_until(devices, commands, send, &AtomicBool::new(false));
}

/// Restores the saved settings of every device whose restore switch is on, with no
/// window (`rgbgui --apply`, #82), and returns once done: the worker loop over one `Restore`.
/// A device its first read finds back on is restored by that read, and the `Restore` then
/// meets the 10 s gap, so nothing is written twice.
/// Once `stop` is set, the devices not restored yet are left out.
pub fn apply(mut devices: Vec<Box<dyn Device>>, stop: &AtomicBool) {
    let ids: Vec<String> = devices.iter().map(|d| d.id()).collect();
    for id in crate::config::ids_with(crate::config::SETTINGS, restore::TOGGLE, "on") {
        if !ids.contains(&id) {
            eprintln!("{id}: not restored: device not found");
        }
    }
    // the others have nothing to restore, and reading them can start things (#311)
    devices.retain(|d| !d.volatile_controls().is_empty());
    let (tx, rx) = mpsc::channel();
    let _ = tx.send(Command::Restore);
    drop(tx);
    // shortcut: the loop ends with its one command, so the 3 s retry of a restore that didn't
    // stick never runs here; wait for it if a device needs that at login.
    run_until(devices, rx, |_| {}, stop);
}

/// `run`, but once `stop` is set it returns before the next command: the command in flight
/// finishes, so a device is never left with half a write, and the rest are dropped. A scene
/// ends after the device it's at.
pub fn run_until(
    devices: Vec<Box<dyn Device>>,
    commands: Receiver<Command>,
    send: impl Fn(Update),
    stop: &AtomicBool,
) {
    serve(
        devices,
        commands,
        send,
        stop,
        // counting the time asleep, so a restore just before a suspend can't hold back the
        // one after it by the 10 s gap
        || Instant::now() + crate::resume::asleep(),
        devices::live_test_running,
    );
}

/// Whether to print where startup (#226) and each scene (#198) spend their time, and when a
/// pushed event's read is done (#294), on stderr:
/// `RGBGUI_SCENE_TIMING` is set.
pub(crate) fn timing() -> bool {
    std::env::var_os("RGBGUI_SCENE_TIMING").is_some()
}

/// `run_until` with the clock the restore's 10 s gap is measured on, so tests can step it,
/// and the check for a live hardware test, so another session's test can't decide one here.
pub(crate) fn serve(
    devices: Vec<Box<dyn Device>>,
    commands: Receiver<Command>,
    send: impl Fn(Update),
    stop: &AtomicBool,
    clock: impl Fn() -> Instant,
    live_test: impl Fn() -> bool,
) {
    let mut slots: Vec<_> = devices
        .into_iter()
        .map(|device| {
            let id = device.id();
            let volatile = device.volatile_controls();
            debug_assert!(!volatile.contains(&restore::TOGGLE), "{id}: reserved id");
            Slot {
                restore: match volatile.is_empty() {
                    true => Restore::default(),
                    false => Restore::load(&id),
                },
                id,
                name: device.name(),
                kind: device.kind(),
                lighting: device.has_lighting(),
                slow_read: device.slow_read(),
                tells_changes: device.tells_changes(),
                volatile,
                write_only: device.write_only(),
                device,
                cache: Vec::new(),
                panicked: None,
                idle: true,
                unsent: false,
                reconnected: None,
                refused: None,
                version: 0,
                shown: 0,
                contents: 0,
                other: 0,
            }
        })
        .collect();
    let refresh = |slots: &mut Vec<Slot>, seq| {
        let read = |s: &mut Slot| {
            let state = match &s.refused {
                Some((_, at)) if clock().saturating_duration_since(*at) < READABLE => {
                    s.unasked(Ok(()))
                }
                _ => s.state(Ok(()), &clock),
            };
            DeviceState { seq, ..state }
        };
        Update::Devices(slots.iter_mut().map(read).collect())
    };
    let watchers = slots
        .iter_mut()
        .enumerate()
        .filter_map(|(i, s)| Some((i, s.id.clone(), s.call(|d| Ok(d.watcher())).ok()??)))
        .collect();
    let (inbox, queued) = merge(commands, watchers);
    // #226: every device is listed before any is read, then each arrives as it's read, the
    // slow readers (the AK820, about 1 s) last, so none waits behind them
    let start = Instant::now();
    send(Update::Devices(slots.iter().map(Slot::listed).collect()));
    let mut order: Vec<usize> = (0..slots.len()).collect();
    order.sort_by_key(|&i| slots[i].slow_read);
    let mut reads = Vec::new();
    for i in order {
        let slot = &mut slots[i];
        let t = Instant::now();
        send(Update::Device(slot.state(Ok(()), &clock)));
        reads.push(format!("{} read in {:.1?}", slot.id, t.elapsed()));
    }
    if timing() {
        eprintln!(
            "rgbgui: startup timing: {}; all read at +{:.1?}",
            reads.join("; "),
            start.elapsed()
        );
    }
    let restore = |slots: &mut [Slot], done| {
        restore_reconnected(slots, done, &send, clock(), &live_test, stop);
    };
    restore(&mut slots, 0);
    let mut received = 0;
    // #239: an item that arrived during idle work, taken before the queue is read again
    let stash = std::cell::RefCell::new(None);
    let (mut quiet_since, mut turn) = (Instant::now(), 0);
    'run: loop {
        let save = slots.iter().any(|s| s.restore.wants_save());
        // nothing is restored any more once the worker stops, so nothing to wake for
        let stopping = stop.load(Ordering::Acquire);
        let retry = slots.iter().filter_map(|s| s.restore.next_check()).min();
        let retry = retry
            .filter(|_| !stopping)
            .map(|t| t.saturating_duration_since(clock()));
        let idle = !stopping && slots.iter().any(|s| s.idle || s.unsent);
        let idle =
            idle.then(|| (quiet_since + SAVE_AFTER).saturating_duration_since(Instant::now()));
        let wait = [save.then_some(SAVE_AFTER), retry, idle]
            .into_iter()
            .flatten()
            .min();
        let Some(first) = stash.borrow_mut().take().or_else(|| inbox.next(wait)) else {
            // only a due save: a failed one waits for the next command, not each idle slice
            for s in slots.iter_mut().filter(|s| s.restore.wants_save()) {
                let shown = (s.restore.on, crate::config::notices());
                s.restore.save(&s.id);
                // a failed save can put the toggle back and has a notice (#356)
                if shown != (s.restore.on, crate::config::notices()) {
                    let state = s.unasked(Ok(()));
                    send(Update::Pushed(DeviceState {
                        seq: received,
                        ..state
                    }));
                }
            }
            // a restore that came due; numbered like the last command, as after it
            restore(&mut slots, received);
            if idle.is_some_and(|w| w.is_zero()) {
                turn = idle_slice(
                    &mut slots, turn, &inbox, &stash, stop, received, &send, &restore,
                );
            }
            continue;
        };
        let (mut pushed, mut closed) = (Vec::new(), false);
        // `batch` and everything waiting by now
        let mut fill = |mut batch: Vec<_>, first: Option<In>| {
            let queued = std::iter::from_fn(|| inbox.queued());
            for item in first.into_iter().chain(queued) {
                match item {
                    In::Command(c) => {
                        received += 1;
                        batch.push((received, c));
                    }
                    In::Pushed(slot, queued) => pushed.push((slot, queued)),
                    In::Closed => {
                        closed = true;
                        break;
                    }
                }
            }
            VecDeque::from(coalesce_by(batch, |(_, c)| c))
        };
        let mut batch = fill(Vec::new(), Some(first));
        // button presses refused in this batch, each with the last command waiting by then
        let mut refused: Vec<((String, String), u64, io::Error)> = Vec::new();
        slots.iter_mut().for_each(|s| s.restore.retry());
        while let Some((seq, command)) = batch.pop_front() {
            if stop.load(Ordering::Acquire) {
                break 'run;
            }
            // the same press again, made before the refusal was shown, is no "do it anyway": it
            // gets the same answer (#379)
            let press = match &command {
                Command::Set {
                    device,
                    control,
                    value: Value::Trigger,
                    ..
                } => Some((device.clone(), control.clone())),
                _ => None,
            };
            let again = refused
                .iter()
                .find(|(p, waiting, _)| Some(p) == press.as_ref() && seq <= *waiting)
                .map(|(.., e)| same_error(e));
            let press = press.filter(|_| again.is_none());
            match command {
                Command::Refresh => send(refresh(&mut slots, seq)),
                Command::Set {
                    device,
                    control,
                    value,
                    seen,
                } => {
                    let Some(slot) = slots.iter_mut().find(|s| s.id == device) else {
                        eprintln!("worker: no device {device}");
                        continue;
                    };
                    let mut again = again;
                    if (at_once(&value) || slot.tells_changes) && slot.gone() {
                        let state = slot.state(Ok(()), &clock);
                        // not back: `set` must not open what comes back meanwhile
                        if slot.tells_changes && slot.gone() {
                            again = again.or(Some(unread(&state.status)));
                        }
                    }
                    let no = again.or_else(|| slot.stale(&control, &value, seen));
                    let before = slot.cache.clone();
                    let (written, accepted) = if control == restore::TOGGLE
                        && !slot.volatile.is_empty()
                    {
                        match value {
                            Value::Bool(on) => {
                                slot.restore.set_on(on);
                                (Ok(()), false)
                            }
                            _ => {
                                let e = io::Error::new(io::ErrorKind::InvalidInput, "not a toggle");
                                (Err(e), false)
                            }
                        }
                    } else {
                        let written = match no {
                            Some(e) => Err(e),
                            None => slot.call(|d| d.set(&control, &value)),
                        };
                        let accepted = written.is_ok();
                        (written, accepted)
                    };
                    let why = written.as_ref().err().map(same_error);
                    let state = slot.state(written, &clock);
                    if let Some((press, why)) = press.zip(why) {
                        batch = fill(batch.into(), None);
                        let waiting = batch.back().map_or(seq, |(n, _)| *n);
                        refused.push((press, waiting, why));
                    }
                    let change = [(control, value)];
                    slot.record_all(&change[..usize::from(accepted)], accepted, &before);
                    send(Update::Device(DeviceState { seq, ..state }));
                }
                Command::Scene(scene) => {
                    let results = show_scene(&mut slots, &scene, seq, &send, stop, &clock);
                    send(Update::Scene { seq, results });
                }
                Command::Restore | Command::Woke => {
                    // read first: the list may date from before a suspend, and a device that is
                    // off now can't take the writes
                    for slot in slots.iter_mut().filter(|s| !s.volatile.is_empty()) {
                        if command == Command::Woke && slot.write_only {
                            // a panic in it shows in the read below
                            let _ = slot.forget_shown();
                            slot.restore.slept();
                        }
                        let state = slot.state(Ok(()), &clock);
                        let volatile = slot.volatile;
                        let shown = state.controls.iter().any(|c| volatile.contains(&&*c.id));
                        if state.status == Status::Ok && shown {
                            slot.restore.ask();
                        } else if state.status != Status::Ok && slot.restore.on {
                            eprintln!("{}: not restored: {:?}", slot.id, state.status);
                            if command == Command::Woke && slot.write_only {
                                slot.restore.missed();
                            }
                        }
                        send(Update::Device(DeviceState { seq, ..state }));
                    }
                }
            }
            // after the command, so a reconnect its read saw replays what it just wrote
            restore(&mut slots, seq);
        }
        // after the batch, so `received` is the last command finished (#56)
        for (i, queued) in pushed {
            if stop.load(Ordering::Acquire) {
                break 'run;
            }
            // before the read, so an event during it wakes the worker again
            queued.store(false, Ordering::Release);
            let t = Instant::now();
            send(Update::Pushed(DeviceState {
                seq: received,
                ..slots[i].unasked(Ok(()))
            }));
            if timing() {
                // Unix time, to compare with the kernel's log (`journalctl -k -o short-unix`)
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                eprintln!(
                    "rgbgui: event timing: {} read in {:.1?}, sent at {:.3}",
                    slots[i].id,
                    t.elapsed(),
                    now.unwrap_or_default().as_secs_f64()
                );
            }
            restore(&mut slots, received);
        }
        if closed {
            break;
        }
        // whatever the commands changed may give a device idle work again
        quiet_since = Instant::now();
        slots.iter_mut().for_each(|s| s.idle = s.panicked.is_none());
    }
    unblock(inbox, &queued);
    // shortcut: when the window's "Close anyway" stops waiting for the worker, the process can
    // exit before this save ends; the file stays whole (temp + rename) but the last changes are
    // lost. Fine while closing mid-write is rare; save from the UI thread if it isn't.
    slots.iter_mut().for_each(|s| s.restore.save(&s.id));
}

/// Gives the next device with idle work, from `turn` on, one `Device::background` call, and
/// returns the turn after it. Its `stop()` is true once an item waits (kept in `stash` for the
/// loop) or the worker is stopping; the read after the work then waits for a later slice, so
/// the item is served first.
#[allow(clippy::too_many_arguments)]
fn idle_slice(
    slots: &mut [Slot],
    turn: usize,
    inbox: &Inbox,
    stash: &std::cell::RefCell<Option<In>>,
    stop: &AtomicBool,
    done: u64,
    send: &impl Fn(Update),
    restore: &impl Fn(&mut [Slot], u64),
) -> usize {
    let n = slots.len();
    let Some(i) = (turn..turn + n)
        .map(|i| i % n)
        .find(|&i| slots[i].idle || slots[i].unsent)
    else {
        return turn;
    };
    let waiting = || {
        if stop.load(Ordering::Acquire) || stash.borrow().is_some() {
            return true;
        }
        // a zero wait, not `queued()`, so a closed channel shows as `Closed` too
        let next = inbox.next(Some(Duration::ZERO));
        let found = next.is_some();
        *stash.borrow_mut() = next;
        found
    };
    let slot = &mut slots[i];
    let worked = slot.call(|d| d.background(IDLE_SLICE, &waiting));
    let worked = worked.unwrap_or_else(|e| {
        eprintln!("{}: idle work: {e}", slot.id);
        false
    });
    slot.idle = worked;
    slot.unsent |= worked;
    if slot.unsent && !waiting() {
        slot.unsent = false;
        send(Update::Pushed(DeviceState {
            seq: done,
            ..slot.unasked(Ok(()))
        }));
        // #258's restore: it skips while a live hardware test runs
        restore(slots, done);
    }
    i + 1
}

/// Restores the saved settings of each device that reported a reconnect since the last read
/// (#82), and sends its new state. `done` is the last command that finished: a restore isn't
/// a command and takes no number of its own. While `live_test` says a live hardware test
/// runs, a due restore is skipped and counts as one that didn't stick: tried once more later.
fn restore_reconnected(
    slots: &mut [Slot],
    done: u64,
    send: &impl Fn(Update),
    now: Instant,
    live_test: &impl Fn() -> bool,
    stop: &AtomicBool,
) {
    for slot in slots.iter_mut().filter(|s| !s.volatile.is_empty()) {
        // between two devices nothing is half written
        if stop.load(Ordering::Acquire) {
            break;
        }
        // a second try comes from a timer: read first, or a restart since the last read, which the
        // driver finds before its first write, would count as this try not sticking (#672)
        if slot.reconnected.is_none() && slot.restore.second_try().is_some_and(|t| now >= t) {
            let state = slot.unasked(Ok(()));
            send(Update::Pushed(DeviceState { seq: done, ..state }));
            // this try writes everything anyway, and a power-on would earn it a third
            slot.reconnected = None;
        }
        // none now may still find a reconnect held back by the 10 s gap
        let why = slot.reconnected.take();
        if !slot.restore.due(why, now) {
            continue;
        }
        if live_test() {
            eprintln!("{}: not restored: a live hardware test runs", slot.id);
            slot.restore.restored(Some(Reconnect::Diverged), now);
            continue;
        }
        let mut skipped = Vec::new();
        let changes = slot.saved_changes(&slot.cache, &mut skipped);
        let mut written = slot.forget_shown().and_then(|()| slot.replay(&changes));
        // a choice is saved by its label, and the Z790 shows a zone's speeds only once its mode
        // is set; a device that reads back shows its choices from the start
        if slot.write_only
            && let Ok(sent) = written
        {
            written = slot.call(|d| d.controls()).and_then(|shown| {
                let mut late = slot.saved_changes(&shown, &mut skipped);
                late.retain(|(id, _)| !changes.iter().any(|(done, _)| done == id));
                Ok(slot.replay(&late)? | sent)
            });
        }
        // stopped by the device (a timeout from a headset not yet awake, say): didn't stick
        let stopped = written.is_err().then_some(Reconnect::Diverged);
        // a line per restore, as `rgbgui --apply` has no window; failures are told above
        if matches!(written, Ok(true)) {
            eprintln!("{}: saved settings restored", slot.id);
        }
        send(Update::Device(DeviceState {
            seq: done,
            ..slot.unasked(written.map(drop))
        }));
        if slot.write_only {
            slot.restore.settle(slot.volatile, &slot.cache);
        }
        // what the read after it saw: whether the restore stuck
        let after = slot.reconnected.take();
        slot.restore.restored(after.or(stopped), now);
    }
}

/// Plans `scene` on every device, applies the plans cheapest first by `cost`, and sends each written
/// device's new state, numbered `seq` like the scene. One device failing, or its driver
/// panicking while planning or writing, doesn't stop the others: it reports the error and,
/// like a failed write, sends its error state. Once `stop` is set, the devices not written yet
/// are left out, of the report too (#504).
fn show_scene(
    slots: &mut [Slot],
    scene: &Scene,
    seq: u64,
    send: &impl Fn(Update),
    stop: &AtomicBool,
    clock: &impl Fn() -> Instant,
) -> Vec<SceneResult> {
    let start = Instant::now();
    // a driver that already panicked (in an earlier call) isn't called again
    let stopped: Vec<bool> = slots.iter().map(|s| s.panicked.is_some()).collect();
    // devices without lights aren't part of a scene at all, nor asked for a plan
    let lit: Vec<bool> = slots.iter().map(|s| s.lighting).collect();
    // before planning: a plan depends on what the device shows. Sent, as one that isn't back
    // may get an empty plan, and then nothing below would tell its page
    for slot in slots.iter_mut().filter(|s| s.lighting) {
        if slot.gone() {
            let state = slot.state(Ok(()), clock);
            send(Update::Device(DeviceState { seq, ..state }));
        }
    }
    let plans: Vec<io::Result<ScenePlan>> = slots
        .iter_mut()
        .map(|s| match s.lighting {
            true => s.call(|d| Ok(d.scene(scene))),
            false => Ok(ScenePlan::unsupported("no lights")),
        })
        .collect();
    let cost: Vec<Duration> = plans
        .iter()
        .map(|p| p.as_ref().map_or(Duration::ZERO, |p| p.cost))
        .collect();
    let mut lines = vec![format!("planned in {:?}", start.elapsed())];
    let mut results = Vec::new();
    for i in scene::order(&cost).into_iter().filter(|&i| lit[i]) {
        // only here, between two devices: each gets its whole plan or none of it
        if stop.load(Ordering::Acquire) {
            break;
        }
        let slot = &mut slots[i];
        let (at, mut wrote, mut read) = (start.elapsed(), Duration::ZERO, Duration::ZERO);
        // the list the plan was made from, and the changes that reached the device
        let (mut before, mut accepted) = (Vec::new(), Vec::new());
        // (fit, what reached the device and the report's error), None when nothing was sent
        let (fit, outcome) = match &plans[i] {
            Err(e) => {
                let why = if stopped[i] {
                    "the driver stopped after an earlier failure"
                } else {
                    "the driver failed while planning"
                };
                let fit = Fit::Unsupported(why.into());
                (
                    fit,
                    Some((Err(io::Error::other(e.to_string())), Some(e.to_string()))),
                )
            }
            Ok(plan) if plan.changes.is_empty() => (plan.fit.clone(), None),
            Ok(plan) => {
                before = slot.cache.clone();
                let t = Instant::now();
                let ran = slot.call(|d| Ok(scene::run(d, plan)));
                wrote = t.elapsed();
                // the changes before the one that failed reached the device; none when the
                // plan was refused for a press
                let press = plan.changes.iter().any(|(_, v)| *v == Value::Trigger);
                let applied = match &ran {
                    _ if press => 0,
                    Ok(Ok(())) => plan.changes.len(),
                    Ok(Err((i, _))) => *i,
                    Err(_) => 0,
                };
                accepted = plan.changes[..applied].to_vec();
                let outcome = match ran {
                    Ok(Ok(())) => (Ok(()), None),
                    // the state gets the device's own error, so it reads right (Disconnected)
                    // the report names the control as the app shows it, not by its id
                    Ok(Err((i, e))) => {
                        let id = &plan.changes[i].0;
                        let label = planned(&before, id).map(|c| &c.label);
                        let error = match label {
                            Some(l) => format!("{l} failed: {e}"),
                            None => e.to_string(),
                        };
                        // the changes before this one reached the device
                        let e = if i > 0 { model::after_write(e) } else { e };
                        (Err(e), Some(error))
                    }
                    Err(e) => {
                        let error = e.to_string();
                        (Err(e), Some(error))
                    }
                };
                (plan.fit.clone(), Some(outcome))
            }
        };
        let mut error = None;
        if let Some((written, e)) = outcome {
            error = e;
            let t = Instant::now();
            let state = slot.state(written, clock);
            read = t.elapsed();
            slot.record_all(&accepted, error.is_none(), &before);
            send(Update::Device(DeviceState { seq, ..state }));
        }
        lines.push(format!(
            "{} at +{at:.1?}: wrote {wrote:.1?}, read {read:.1?}",
            slot.id
        ));
        results.push(SceneResult {
            device: slot.id.clone(),
            fit,
            error,
        });
    }
    // #198: where a scene's time goes, per device
    if timing() {
        lines.push(format!("done at +{:.1?}", start.elapsed()));
        eprintln!("rgbgui: scene {seq} timing: {}", lines.join("; "));
    }
    results
}

/// The control a scene's change is for. A plan leaves out what a page's id may add after an
/// "@": the G502's profile, as in "led0_effect@1".
fn planned<'a>(list: &'a [Control], id: &str) -> Option<&'a Control> {
    let named = |c: &&Control| c.id == id || c.id.split_once('@').is_some_and(|(n, _)| n == id);
    list.iter().find(named)
}

/// Shown when a change met a dead handle, or the device went away during it, and it's back.
const BACK: &str = "the device was disconnected and is back, so this change may not have been made: check what the page shows, then try again";

/// The answers to a command sent before the page showed what a read found (`Slot::stale`).
const CONTENTS: &str = "something stored on the device had changed before this was sent, so nothing was done: check what the page shows, then try again";
const OTHER_DEVICE: &str = "another device may be connected now, so nothing was done: check what the page shows, then try again";

/// Whether `value` may be sent right behind a read that the user hasn't seen (#367): only a
/// setting that takes effect at once. Anything else can replace something stored on the device,
/// which another program may have changed while it was away, and the drivers count what they
/// read as shown.
fn at_once(value: &Value) -> bool {
    use Value::*;
    matches!(
        value,
        Color(_) | Index(_) | Number(_) | Bool(_) | LedColor(..) | LedCount(_)
    )
}

/// One device and what the worker knows about it.
struct Slot {
    device: Box<dyn Device>,
    // kept, so a driver that panicked is never called again, not even for these
    id: String,
    /// Taken again after each read that worked: the AK820 learns it from the board (#554).
    name: String,
    kind: DeviceKind,
    /// `Device::has_lighting`: a scene leaves the device out when false.
    lighting: bool,
    /// `Device::slow_read`: read after the others at startup.
    slow_read: bool,
    /// The last controls read from the device: kept when a read fails.
    cache: Vec<Control>,
    /// Set once the driver panicked. Its state may be torn mid-call, so it is never called
    /// again and the device reports this error until the app restarts.
    panicked: Option<String>,
    /// `Device::volatile_controls`: empty for a device that doesn't restore.
    volatile: &'static [&'static str],
    /// `Device::write_only`: what it shows is what gets saved.
    write_only: bool,
    restore: Restore,
    /// Whether to call `Device::background` (#239): until it says it has nothing to do.
    idle: bool,
    /// Idle work done whose state wasn't sent yet, because a command came first.
    unsent: bool,
    /// What the last read said about a reconnect, until `restore_reconnected` takes it.
    reconnected: Option<Reconnect>,
    /// The error of a change this device answered but didn't take. What the app does by itself
    /// (idle work, a restore) must not hide it (#396): see `unasked`. With when it came: a
    /// refresh leaves it `READABLE` (#525).
    refused: Option<(Status, Instant)>,
    /// `Device::tells_changes`.
    tells_changes: bool,
    /// Counts what `Device::take_changed` told; `shown` is the count at the last read that
    /// worked, so the one the page has or is about to get.
    version: u64,
    shown: u64,
    /// `version` at the last change of any kind, and at the last other device.
    contents: u64,
    other: u64,
}

impl Slot {
    fn call<T>(&mut self, call: impl FnOnce(&mut dyn Device) -> io::Result<T>) -> io::Result<T> {
        if let Some(message) = &self.panicked {
            return Err(io::Error::other(message.clone()));
        }
        let device = self.device.as_mut();
        catch(|| call(device)).unwrap_or_else(|panic| {
            let message = format!("driver panicked: {panic}");
            self.panicked = Some(message.clone());
            Err(io::Error::other(message))
        })
    }

    fn forget_shown(&mut self) -> io::Result<()> {
        self.call(|d| {
            d.forget_shown();
            Ok(())
        })
    }

    /// The saved changes as `set` takes them, checked against `controls`. What can't be read is
    /// told once and added to `skipped`. On a write-only device its whole scope is left out: the
    /// rest would go out with a default in its place, a white nobody chose.
    fn saved_changes(
        &self,
        controls: &[Control],
        skipped: &mut Vec<&'static str>,
    ) -> Vec<(String, Value)> {
        // a write-only page may show another mode than the saved one, whose ranges don't apply:
        // only its choices are looked up, and the driver refuses what is out of range
        let usable = |c: &&Control| !self.write_only || matches!(c.kind, Kind::Choice { .. });
        let controls: Vec<Control> = controls.iter().filter(usable).cloned().collect();
        let mut bad = self.restore.unreadable(self.volatile, &controls);
        bad.retain(|id| !skipped.contains(id));
        if !bad.is_empty() {
            let bad = bad.join(", ");
            eprintln!(
                "{}: not restored, the saved value can't be read: {bad}",
                self.id
            );
        }
        skipped.extend(bad);
        let mut changes = self.restore.changes(self.volatile, &controls);
        changes.retain(|(id, _)| {
            let skip = |bad: &&str| restore::scope(bad) == restore::scope(id);
            !(self.write_only && skipped.iter().any(skip))
        });
        changes
    }

    /// Sends a restore's `changes`, telling each failure on stderr. The error is the device's
    /// own when it stopped the restore, so a lost one reads as such. Ok says whether anything
    /// was sent: a write-only device is sent nothing before its mode.
    fn replay(&mut self, changes: &[(String, Value)]) -> io::Result<bool> {
        let r = self.call(|d| Ok(scene::replay(d, changes, restore::keep_going)))?;
        for (i, e) in &r.failed {
            eprintln!("{}: not restored: {}: {e}", self.id, changes[*i].0);
        }
        match r.failed.into_iter().last() {
            Some((_, e)) if !restore::keep_going(&e) => Err(model::after_write(e)),
            _ => Ok(r.applied.iter().any(|&i| {
                let id = &changes[i].0;
                !self.write_only || id == "mode" || id.ends_with(".mode")
            })),
        }
    }

    /// Remembers what a write (a `Set` or a scene) changed, for restoring it later: `accepted`
    /// reached the device, all of the write when `complete`.
    fn record_all(&mut self, accepted: &[(String, Value)], complete: bool, before: &[Control]) {
        if !self.write_only {
            // backwards: a colour records the effect shown before the scene, then the scene's
            // own effect, which comes first in a plan, replaces it (#551)
            for (control, value) in accepted.iter().rev() {
                self.record(control, value, before);
            }
            return;
        }
        // both such drivers' "reset" is the whole look, also of controls they don't show yet
        if accepted.iter().any(|(id, _)| id == "reset") {
            self.restore.clear();
        }
        let accepted: Vec<&str> = accepted.iter().map(|(id, _)| &**id).collect();
        self.restore
            .record_shown(self.volatile, &self.cache, &accepted, complete);
    }

    /// Why `value`, sent by a page that had version `seen`, isn't carried out: it could replace
    /// what that page never showed, or reach another device (#411).
    fn stale(&self, control: &str, value: &Value, seen: u64) -> Option<io::Error> {
        let why = match () {
            _ if seen < self.other => OTHER_DEVICE,
            // replaces nothing on the device, and shows what it holds
            _ if control == "discard" => return None,
            _ if seen < self.contents && !at_once(value) => CONTENTS,
            _ => return None,
        };
        Some(model::refusal(io::ErrorKind::Other, why))
    }

    /// Remembers a value the device accepted, for restoring it later. Call it after the read
    /// that follows the write: a control the list before the write (`before`) didn't show,
    /// such as a G733 effect read while the headset was off, is found in the new one, so a
    /// restore that read raised replays this value, not an older one.
    fn record(&mut self, control: &str, value: &Value, before: &[Control]) {
        let shown: &[Control] = match before.iter().any(|c| c.id == control) {
            true => before,
            false => &self.cache,
        };
        self.restore.record(self.volatile, control, value, shown);
    }

    /// The device as listed before its first read: no controls yet (the page says it's reading).
    fn listed(&self) -> DeviceState {
        DeviceState {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind,
            status: Status::Ok,
            controls: Vec::new(),
            unsaved: None,
            seq: 0,
            version: 0,
        }
    }

    /// `Device::gone`: a change would fail on the dead handle although the device may be back
    /// (#367). A read (`state`) finds it again, so read before sending the change.
    fn gone(&mut self) -> bool {
        self.call(|d| Ok(d.gone())).unwrap_or(false)
    }

    /// The device's state after a command: `written` is how that went.
    fn state(&mut self, written: io::Result<()>, clock: &impl Fn() -> Instant) -> DeviceState {
        let failed = written.is_err();
        let (state, answers) = self.read(written);
        self.refused = (failed && answers).then(|| (state.status.clone(), clock()));
        state
    }

    /// The state after something no command asked for: an event, idle work, a restore. The last
    /// command's error stays, unless the device was lost or switched on since.
    fn unasked(&mut self, written: io::Result<()>) -> DeviceState {
        let (mut state, _) = self.read(written);
        if state.status == Status::Disconnected || self.reconnected == Some(Reconnect::PoweredOn) {
            self.refused = None;
        }
        if let (Status::Ok, Some((refused, _))) = (&state.status, &self.refused) {
            state.status = refused.clone();
        }
        state
    }

    /// Reads the device: its state, and whether it answered.
    fn read(&mut self, written: io::Result<()>) -> (DeviceState, bool) {
        let mut read = self.call(|d| d.controls());
        // the handle died with an unplug, and the driver closed it: the device may be back
        // already, under another number (#341). Only a read is ever repeated, never a write
        if matches!(&read, Err(e) if e.raw_os_error() == Some(libc::ENODEV)) {
            read = self.call(|d| d.controls());
        }
        let read = read.map(|c| self.cache = c);
        let back = read.is_ok();
        // also when the read failed: another device can answer some of it
        if let Some(changed) = self.call(|d| Ok(d.take_changed())).ok().flatten() {
            self.version += 1;
            self.contents = self.version;
            if changed == Changed::OtherDevice {
                self.other = self.version;
            }
        }
        if back {
            self.shown = self.version;
            self.restore.readable();
            if let Ok(name) = self.call(|d| Ok(d.name())) {
                self.name = name;
            }
        }
        if !self.volatile.is_empty() {
            let seen = self.call(|d| Ok(d.take_reconnected())).ok().flatten();
            // a power-on isn't forgotten for what a second read says
            if self.reconnected != Some(Reconnect::PoweredOn) {
                self.reconnected = seen.or(self.reconnected);
            }
        }
        let lost = |e: &io::Error| e.raw_os_error() == Some(libc::ENODEV);
        // a read that fails tells more about the device than a refused change
        let refused = back && matches!(&written, Err(e) if model::is_refusal(e));
        let result = match &written {
            Err(e) if model::is_refusal(e) => read.and(written),
            _ => written.and(read),
        };
        let status = match result {
            // a panic outranks any other error: the device stays dead from now on
            _ if self.panicked.is_some() => {
                Status::Error(self.panicked.clone().unwrap_or_default())
            }
            Ok(()) => Status::Ok,
            Err(e) if refused => Status::Refused(e.to_string()),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                Status::PermissionDenied(e.to_string())
            }
            // the write failed, yet the device answers now: not disconnected (#367)
            Err(e) if back && lost(&e) => Status::Error(BACK.into()),
            Err(e) if !back && (lost(&e) || e.kind() == io::ErrorKind::NotFound) => {
                Status::Disconnected
            }
            Err(e) => Status::Error(e.to_string()),
        };
        let mut controls = self.cache.clone();
        debug_assert!(
            !controls.iter().any(|c| c.id == restore::TOGGLE),
            "{}: reserved control id",
            self.id
        );
        if !self.volatile.is_empty() {
            // a write-only device never reconnects as far as the app can tell
            let (label, when) = if self.write_only {
                (
                    "Restore at start and after sleep",
                    "RGB GUI starts and after sleep",
                )
            } else {
                ("Restore on reconnect", "the device comes back on")
            };
            let toggle = Control::new(restore::TOGGLE, label, Kind::Toggle(Some(self.restore.on)));
            let help = format!(
                "Writes your settings back when {when}. Only what you set while this is on, or \
                 since RGB GUI started, is kept."
            );
            controls.push(toggle.group("Restore").help(&help));
        }
        let state = DeviceState {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind,
            status,
            controls,
            unsaved: self.call(|d| Ok(d.unsaved())).ok().flatten(),
            seq: 0,
            version: self.shown,
        };
        (state, back)
    }
}

/// The error of a read that failed, for the command that waited for it.
fn unread(status: &Status) -> io::Error {
    match status {
        Status::PermissionDenied(e) => io::Error::new(io::ErrorKind::PermissionDenied, e.clone()),
        Status::Refused(e) | Status::Error(e) => io::Error::other(e.clone()),
        Status::Ok | Status::Disconnected => io::Error::from_raw_os_error(libc::ENODEV),
    }
}

/// A copy of `e` that `Slot::state` shows the same way.
fn same_error(e: &io::Error) -> io::Error {
    match e.raw_os_error() {
        Some(n) => io::Error::from_raw_os_error(n),
        None if model::is_refusal(e) => model::refusal(e.kind(), e.to_string()),
        None => io::Error::new(e.kind(), e.to_string()),
    }
}

/// Drops a queued write when the very next command writes the same target, so dragging a
/// colour picker or slider doesn't queue a write per mouse move. Only adjacent writes merge:
/// anything in between (an LED count, a mode, a press) may change what the earlier one means.
#[cfg(test)]
fn coalesce(first: Command, rest: impl Iterator<Item = Command>) -> Vec<Command> {
    coalesce_by(std::iter::once(first).chain(rest).collect(), |c| c)
}

/// `coalesce` over items that carry a command, such as (number, command).
fn coalesce_by<T>(queued: Vec<T>, command: impl Fn(&T) -> &Command) -> Vec<T> {
    let key = |c: &Command| match c {
        // a press is not idempotent: two presses stay two
        Command::Set {
            value: Value::Trigger,
            ..
        } => None,
        Command::Refresh => Some(Default::default()),
        // a scene writes many targets; it never merges with a neighbour
        Command::Scene(_) => None,
        // a second `--apply` just meets the 10 s gap, and each wake restores
        Command::Restore | Command::Woke => None,
        Command::Set {
            device,
            control,
            value,
            ..
        } => {
            let slot = match value {
                Value::LedColor(i, _)
                | Value::Binding(i, _)
                | Value::KeyValue(i, _)
                | Value::Action(i, _)
                | Value::Macro(i, _)
                | Value::Picture(i, _)
                | Value::KeyGrid(i, _) => Some(*i),
                _ => None,
            };
            Some((
                device.clone(),
                control.clone(),
                Some(discriminant(value)),
                slot,
            ))
        }
    };
    let keys: Vec<_> = queued.iter().map(|t| key(command(t))).collect();
    queued
        .into_iter()
        .enumerate()
        .filter(|(i, _)| keys[*i].is_none() || keys.get(i + 1) != Some(&keys[*i]))
        .map(|(_, c)| c)
        .collect()
}

#[cfg(panic = "abort")]
compile_error!("worker::guarded needs panic = \"unwind\"");

/// Runs `call`, returning the panic message instead of unwinding when it panics.
fn catch<T>(call: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(call)).map_err(|panic| {
        panic
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown cause".into())
    })
}

/// Runs one driver call, turning a panic into an error, so a bug in one driver doesn't stop
/// I/O for every device.
pub(crate) fn guarded<T>(call: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    catch(call).unwrap_or_else(|panic| Err(io::Error::other(format!("driver panicked: {panic}"))))
}

/// For the drivers' tests: `device`, whose reads numbered in `away` find no node.
#[cfg(test)]
pub(crate) struct Away {
    pub device: Box<dyn Device>,
    pub away: std::ops::Range<usize>,
    pub reads: usize,
}

#[cfg(test)]
impl Device for Away {
    fn id(&self) -> String {
        self.device.id()
    }
    fn name(&self) -> String {
        self.device.name()
    }
    fn kind(&self) -> DeviceKind {
        self.device.kind()
    }
    fn controls(&mut self) -> io::Result<Vec<Control>> {
        self.reads += 1;
        match self.away.contains(&self.reads) {
            true => Err(io::ErrorKind::NotFound.into()),
            false => self.device.controls(),
        }
    }
    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        self.device.set(control, value)
    }
    fn apply_scene(&mut self, c: &[(String, Value)]) -> Result<(), (usize, io::Error)> {
        self.device.apply_scene(c)
    }
    fn volatile_controls(&self) -> &'static [&'static str] {
        self.device.volatile_controls()
    }
    fn write_only(&self) -> bool {
        self.device.write_only()
    }
    fn forget_shown(&mut self) {
        self.device.forget_shown()
    }
    fn take_reconnected(&mut self) -> Option<crate::model::Reconnect> {
        self.device.take_reconnected()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Fit, Kind};

    /// A headset whose battery readout follows a script, one entry per read.
    struct Draining(std::collections::VecDeque<&'static str>);

    impl Device for Draining {
        fn id(&self) -> String {
            "test:headset".into()
        }
        fn name(&self) -> String {
            "Test Headset".into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Headset
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            let text = self.0.pop_front().unwrap_or("50%");
            Ok(vec![Control::new(
                "battery",
                "Battery",
                Kind::Readout(text.into()),
            )])
        }
        fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn poll_noise_gives_one_notification_through_the_worker() {
        // 30 s refreshes of a voltage estimate wobbling around 15 %, then a charge, then low
        // again: two episodes, so exactly two low notifications, and "charging" between them.
        let script = [
            "16%",
            "14%",
            "15%",
            "14%",
            "13%",
            "14%",
            "16%",
            "12%",
            "13%", // first episode
            "13% (estimate), charging",
            "14%",
            "14%",
            "13%", // charged, then low again
        ];
        let reads = script.len();
        let device = Draining(script.into_iter().collect());
        let (tx, rx) = mpsc::channel();
        for _ in 1..reads {
            tx.send(Command::Refresh).unwrap();
            // keeps the refreshes from being coalesced into one
            tx.send(Command::Set {
                device: "none".into(),
                control: "x".into(),
                value: Value::Trigger,
                seen: 0,
            })
            .unwrap();
        }
        drop(tx);
        let start = std::time::Instant::now();
        let tick = std::cell::Cell::new(0u64);
        let clock = || {
            let t = tick.get();
            tick.set(t + 1);
            start + std::time::Duration::from_secs(30 * t)
        };
        let shown = std::cell::RefCell::new(Vec::new());
        let show = |n: &crate::notify::Notification| shown.borrow_mut().push(n.summary.clone());
        run(
            vec![Box::new(device)],
            rx,
            with_battery_watch(|_| {}, show, clock),
        );
        assert_eq!(tick.get(), reads as u64, "one check per refresh");
        assert_eq!(
            *shown.borrow(),
            [
                "Test Headset: battery low",
                "Test Headset: charging",
                "Test Headset: battery low"
            ]
        );
    }

    fn set(control: &str, value: Value) -> Command {
        Command::Set {
            device: "mock:mouse".into(),
            control: control.into(),
            value,
            seen: 0,
        }
    }

    #[test]
    fn coalesce_merges_only_adjacent_writes_to_the_same_target() {
        let out = coalesce(
            set("dpi", Value::Number(800.0)),
            [
                set("dpi", Value::Number(850.0)),
                set("dpi", Value::Number(900.0)),
                set("strip", Value::LedColor(5, [1, 1, 1])),
                set("strip", Value::LedCount(3)),
                set("strip", Value::LedColor(5, [2, 2, 2])),
                Command::Refresh,
                Command::Refresh,
                set("save", Value::Trigger),
                set("save", Value::Trigger),
            ]
            .into_iter(),
        );
        assert_eq!(
            out,
            vec![
                set("dpi", Value::Number(900.0)),
                // the LED count in between may change what LED 5 is: both writes stay
                set("strip", Value::LedColor(5, [1, 1, 1])),
                set("strip", Value::LedCount(3)),
                set("strip", Value::LedColor(5, [2, 2, 2])),
                Command::Refresh,
                set("save", Value::Trigger),
                set("save", Value::Trigger),
            ]
        );
    }

    #[test]
    fn coalesce_keeps_every_scene_in_place() {
        let scene = || Command::Scene(Scene::Rainbow);
        for queued in [
            vec![
                set("dpi", Value::Number(800.0)),
                scene(),
                set("dpi", Value::Number(900.0)),
            ],
            vec![scene(), Command::Refresh],
            vec![Command::Refresh, scene()],
            vec![scene(), scene()],
        ] {
            let mut rest = queued.clone().into_iter();
            let first = rest.next().unwrap();
            assert_eq!(coalesce(first, rest), queued);
        }
    }

    /// A device for scene tests: plans `plan` (or panics while planning) and fails every write
    /// with `fail`, if set.
    struct Scripted {
        id: &'static str,
        plan: ScenePlan,
        panic_planning: bool,
        fail: Option<fn() -> io::Error>,
        /// A write found it gone: reads fail from then on too.
        lost: bool,
    }

    impl Scripted {
        fn boxed(id: &'static str, plan: ScenePlan) -> Box<dyn Device> {
            Box::new(Self {
                id,
                plan,
                panic_planning: false,
                fail: None,
                lost: false,
            })
        }
    }

    impl Device for Scripted {
        fn id(&self) -> String {
            self.id.into()
        }
        fn name(&self) -> String {
            self.id.into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Other
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            match self.lost {
                true => Err(io::Error::from_raw_os_error(libc::ENODEV)),
                false => Ok(vec![Control::new("c", "Colour", Kind::Color(None))]),
            }
        }
        fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
            let failed = self.fail.map_or(Ok(()), |f| Err(f()));
            self.lost = matches!(&failed, Err(e) if e.raw_os_error() == Some(libc::ENODEV));
            failed
        }
        fn scene(&self, _: &Scene) -> ScenePlan {
            assert!(!self.panic_planning, "planning bug");
            self.plan.clone()
        }
    }

    /// Each write, and whether it got through.
    type Writes = Vec<(Value, bool)>;

    /// A control and its value; two controls, so the writes don't merge into one.
    type Write = (&'static str, Value);
    const SWITCHES: [Write; 2] = [("c", Value::Bool(true)), ("d", Value::Bool(false))];

    /// Replugged just before its call number `dies_at`: that one finds the handle dead and closes
    /// it, as the drivers do, and the next one opens the device again.
    struct Replugged {
        dies_at: usize,
        /// `Device::gone` works, as with a hidraw handle.
        tells: bool,
        calls: usize,
        log: std::sync::Arc<std::sync::Mutex<Writes>>,
    }

    impl Replugged {
        fn open(&mut self) -> io::Result<()> {
            self.calls += 1;
            match self.calls == self.dies_at {
                true => Err(io::Error::from_raw_os_error(libc::ENODEV)),
                false => Ok(()),
            }
        }
    }

    impl Device for Replugged {
        fn id(&self) -> String {
            "test:replugged".into()
        }
        fn name(&self) -> String {
            self.id()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Other
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.open()?;
            Ok(vec![Control::new("c", "C", Kind::Toggle(None))])
        }
        fn gone(&self) -> bool {
            self.tells && self.calls + 1 == self.dies_at
        }
        fn scene(&self, _: &Scene) -> ScenePlan {
            one_change()
        }
        fn set(&mut self, _: &str, value: &Value) -> io::Result<()> {
            let open = self.open();
            self.log.lock().unwrap().push((value.clone(), open.is_ok()));
            open
        }
    }

    /// Every state and write of a device replugged before its call `dies_at`, given two writes.
    fn replugged(dies_at: usize, tells: bool, writes: [Write; 2]) -> (Vec<(u64, Status)>, Writes) {
        let log = std::sync::Arc::default();
        let device = Replugged {
            dies_at,
            tells,
            calls: 0,
            log: std::sync::Arc::clone(&log),
        };
        let (tx, rx) = mpsc::channel();
        for (control, value) in writes {
            tx.send(Command::Set {
                device: device.id(),
                control: control.into(),
                value,
                seen: 0,
            })
            .unwrap();
        }
        drop(tx);
        let states = std::cell::RefCell::new(Vec::new());
        run(vec![Box::new(device)], rx, |u| {
            if let Update::Device(d) = u {
                states.borrow_mut().push((d.seq, d.status));
            }
        });
        let log = log.lock().unwrap().clone();
        (states.into_inner(), log)
    }

    /// #341
    #[test]
    fn a_read_finds_a_replugged_device_at_once() {
        let (states, log) = replugged(1, false, SWITCHES); // the first read
        assert!(states.iter().all(|s| s.1 == Status::Ok), "{states:?}");
        assert_eq!(log, [(Value::Bool(true), true), (Value::Bool(false), true)]);
    }

    /// #367: what can replace something stored isn't sent behind a read the page didn't show.
    /// It fails on the dead handle, and the page says why: not "Disconnected", as it's back.
    #[test]
    fn a_save_after_a_replug_waits_until_the_page_showed_the_device() {
        use crate::model::{Action, Macro};
        let back = || Status::Error(BACK.into());
        let macro_ = Macro {
            name: "M".into(),
            repeat: None,
            steps: None,
            bound: false,
        };
        let stored = [
            Value::Trigger,
            Value::Macro(0, macro_),
            Value::Binding(0, 0),
            Value::Action(0, Action::Named(0)),
            Value::KeyValue(0, 1.0),
            Value::KeyGrid(0, vec![]),
            Value::Picture(0, vec![]),
        ];
        // whether or not the driver can tell that its handle is dead
        for (value, tells) in stored
            .into_iter()
            .flat_map(|v| [(v.clone(), true), (v, false)])
        {
            let (states, log) = replugged(2, tells, [("c", value.clone()), ("d", value.clone())]);
            assert_eq!(log, [(value.clone(), false), (value, true)]);
            assert_eq!(states, [(0, Status::Ok), (1, back()), (2, Status::Ok)]);
        }
        // a second click on the same button, already waiting, isn't sent either (#379)
        let click = || ("c", Value::Trigger);
        let (states, log) = replugged(2, true, [click(), click()]);
        assert_eq!(log, [(Value::Trigger, false)]);
        assert_eq!(states, [(0, Status::Ok), (1, back()), (2, back())]);
    }

    /// #367: call 2 is the first write, or the scene's.
    #[test]
    fn the_first_change_after_a_replug_reaches_the_device() {
        let (states, log) = replugged(2, true, SWITCHES);
        assert!(states.iter().all(|s| s.1 == Status::Ok), "{states:?}");
        assert_eq!(log, SWITCHES.map(|(_, w)| (w, true)), "each sent once");

        let log: std::sync::Arc<std::sync::Mutex<Writes>> = Default::default();
        let updates = scene_updates(vec![Box::new(Replugged {
            dies_at: 2,
            tells: true,
            calls: 0,
            log: std::sync::Arc::clone(&log),
        })]);
        let shown = report(&updates)
            .iter()
            .find(|r| r.device == "test:replugged");
        assert_eq!(shown.unwrap().error, None);
        assert_eq!(
            log.lock().unwrap().iter().map(|w| w.1).collect::<Vec<_>>(),
            [true]
        );
    }

    /// #341: the lost write is told and never repeated, and the one queued behind it goes on.
    #[test]
    fn a_queued_write_that_meets_a_replug_fails_alone_and_isnt_repeated() {
        let (states, log) = replugged(2, false, SWITCHES); // the first write
        let told = [Status::Ok, Status::Error(BACK.into()), Status::Ok];
        assert_eq!(states, (0..).zip(told).collect::<Vec<_>>());
        assert_eq!(
            log,
            [(Value::Bool(true), false), (Value::Bool(false), true)]
        );
    }

    fn one_change() -> ScenePlan {
        ScenePlan::exact(vec![("c".into(), Value::Color([1, 2, 3]))])
    }

    /// Runs one scene over `devices` plus the mocks and returns every update after detection.
    fn scene_updates(mut devices: Vec<Box<dyn Device>>) -> Vec<Update> {
        devices.extend(devices::mock::probe().unwrap());
        let (tx, rx) = mpsc::channel();
        let (utx, urx) = mpsc::channel();
        tx.send(Command::Scene(Scene::Static([1, 2, 3]))).unwrap();
        drop(tx);
        run(devices, rx, |u| utx.send(u).unwrap());
        folded(&urx).into_iter().skip(1).collect()
    }

    /// The updates, with startup's list and the read of each device that follows it (#226)
    /// folded into one read list, as the worker sent it before, so tests can index the rest.
    fn folded(urx: &Receiver<Update>) -> Vec<Update> {
        let mut all: Vec<Update> = urx.try_iter().collect();
        let Some(Update::Devices(list)) = all.first() else {
            return all;
        };
        let reads = all
            .drain(1..=list.len())
            .map(|u| match u {
                Update::Device(d) => d,
                u => panic!("not a startup read: {u:?}"),
            })
            .collect();
        all[0] = Update::Devices(reads);
        all
    }

    fn device_update<'a>(updates: &'a [Update], id: &str) -> (usize, &'a DeviceState) {
        updates
            .iter()
            .enumerate()
            .find_map(|(i, u)| match u {
                Update::Device(d) if d.id == id => Some((i, d)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no update for {id}"))
    }

    fn report(updates: &[Update]) -> &[SceneResult] {
        match updates.last() {
            Some(Update::Scene { results, .. }) => results,
            u => panic!("{u:?}"),
        }
    }

    #[test]
    fn a_lost_device_in_a_scene_shows_disconnected() {
        let gone = Scripted {
            id: "test:gone",
            plan: one_change(),
            panic_planning: false,
            fail: Some(|| io::Error::from_raw_os_error(libc::ENODEV)),
            lost: false,
        };
        let updates = scene_updates(vec![Box::new(gone)]);
        let (_, d) = device_update(&updates, "test:gone");
        assert_eq!((d.status.clone(), d.seq), (Status::Disconnected, 1));
        let r = report(&updates)
            .iter()
            .find(|r| r.device == "test:gone")
            .unwrap();
        assert!(
            r.error
                .as_deref()
                .is_some_and(|e| e.starts_with("Colour failed: ")),
            "{r:?}"
        );
    }

    #[test]
    fn a_planned_change_finds_its_control_on_a_page_of_a_profile() {
        let control = |id: &str| Control::new(id, id, Kind::Action);
        let list = ["led0", "led0_effect@1", "colour"].map(control);
        let found = |id| planned(&list, id).map(|c| c.id.as_str());
        assert_eq!(found("led0_effect"), Some("led0_effect@1"));
        assert_eq!(found("colour"), Some("colour"));
        assert_eq!(found("led1_effect"), None);
    }

    #[test]
    fn a_panic_while_planning_reports_an_error_and_the_rest_still_runs() {
        let bad = Scripted {
            id: "test:bad",
            plan: one_change(),
            panic_planning: true,
            fail: None,
            lost: false,
        };
        let updates = scene_updates(vec![Box::new(bad)]);
        let (_, d) = device_update(&updates, "test:bad");
        assert_eq!(d.seq, 1);
        assert!(
            matches!(&d.status, Status::Error(m) if m.contains("planning bug")),
            "{:?}",
            d.status
        );
        let r = report(&updates)
            .iter()
            .find(|r| r.device == "test:bad")
            .unwrap();
        assert_eq!(
            r.fit,
            Fit::Unsupported("the driver failed while planning".into())
        );
        assert!(r.error.is_some(), "{r:?}");
        for id in ["mock:keyboard", "mock:mouse", "mock:motherboard"] {
            assert_eq!(device_update(&updates, id).1.status, Status::Ok, "{id}");
        }
    }

    #[test]
    fn a_driver_that_panicked_earlier_reports_that_in_a_scene() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let devices: Vec<Box<dyn Device>> = vec![Box::new(Panicky {
            set_calls: calls.clone(),
        })];
        let (tx, rx) = mpsc::channel();
        let (utx, urx) = mpsc::channel();
        tx.send(Command::Set {
            device: "test:panicky".into(),
            control: "c".into(),
            value: Value::Color([1, 1, 1]),
            seen: 0,
        })
        .unwrap();
        tx.send(Command::Scene(Scene::Rainbow)).unwrap();
        drop(tx);
        run(devices, rx, |u| utx.send(u).unwrap());
        let updates: Vec<Update> = folded(&urx);
        let r = &report(&updates)[0];
        assert_eq!(
            r.fit,
            Fit::Unsupported("the driver stopped after an earlier failure".into())
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1); // not called again
    }

    /// Named after its number of reads, of which only the second works.
    struct Renamed(usize);

    impl Device for Renamed {
        fn id(&self) -> String {
            "test:renamed".into()
        }
        fn name(&self) -> String {
            format!("name {}", self.0)
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Keyboard
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.0 += 1;
            match self.0 {
                2 => Ok(Vec::new()),
                _ => Err(io::Error::other("no answer")),
            }
        }
        fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_name_learned_by_a_read_that_worked_is_shown() {
        let (tx, rx) = mpsc::channel();
        let (utx, urx) = mpsc::channel();
        // each reads once, and they don't merge
        tx.send(Command::Refresh).unwrap();
        tx.send(set_on("test:renamed", "c", Value::Bool(true)))
            .unwrap();
        drop(tx);
        run(vec![Box::new(Renamed(0))], rx, |u| utx.send(u).unwrap());
        let names: Vec<_> = urx
            .try_iter()
            .map(|u| match u {
                Update::Devices(mut all) => all.remove(0).name,
                Update::Device(d) => d.name,
                u => panic!("not asked for: {u:?}"),
            })
            .collect();
        // listed, a read that failed, one that worked, another that failed
        assert_eq!(names, ["name 0", "name 0", "name 2", "name 2"]);
    }

    /// A device with no lights, for the scene tests.
    struct Dark;

    impl Device for Dark {
        fn id(&self) -> String {
            "test:dark".into()
        }
        fn name(&self) -> String {
            "Sensors".into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Other
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            Ok(Vec::new())
        }
        fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
            panic!("a scene must not write to a device without lights")
        }
        fn has_lighting(&self) -> bool {
            false
        }
        // a plan that would write, so only the lighting filter keeps set() from running
        fn scene(&self, _: &Scene) -> ScenePlan {
            ScenePlan::exact(vec![("c".into(), Value::Color([1, 2, 3]))])
        }
    }

    #[test]
    fn a_device_without_lights_is_left_out_of_a_scene() {
        let updates = scene_updates(vec![Box::new(Dark)]);
        assert!(
            !updates
                .iter()
                .any(|u| matches!(u, Update::Device(d) if d.id == "test:dark"))
        );
        assert!(report(&updates).iter().all(|r| r.device != "test:dark"));
        assert_eq!(report(&updates).len(), 4); // the four mocks
    }

    #[test]
    fn a_failing_device_listed_first_does_not_stop_the_others() {
        let failing = Scripted {
            id: "test:failing",
            plan: one_change(),
            panic_planning: false,
            fail: Some(|| io::Error::new(io::ErrorKind::InvalidInput, "refused")),
            lost: false,
        };
        let updates = scene_updates(vec![Box::new(failing)]);
        assert!(matches!(
            device_update(&updates, "test:failing").1.status,
            Status::Error(_)
        ));
        for id in ["mock:keyboard", "mock:mouse", "mock:motherboard"] {
            assert_eq!(device_update(&updates, id).1.status, Status::Ok, "{id}");
        }
        assert_eq!(report(&updates).len(), 5);
    }

    #[test]
    fn a_slow_device_listed_first_is_written_last() {
        let mut plan = one_change();
        plan.cost = Duration::from_secs(1);
        let updates = scene_updates(vec![Scripted::boxed("test:slow", plan)]);
        let (slow_at, _) = device_update(&updates, "test:slow");
        for id in ["mock:keyboard", "mock:mouse", "mock:motherboard"] {
            assert!(
                device_update(&updates, id).0 < slow_at,
                "{id} after the slow device"
            );
        }
        let ids: Vec<&str> = report(&updates).iter().map(|r| &*r.device).collect();
        assert_eq!(ids.last(), Some(&"test:slow"));
    }

    #[test]
    fn coalesce_does_not_merge_across_a_press() {
        let queued = vec![
            set("color", Value::Color([1, 0, 0])),
            set("save", Value::Trigger),
            set("color", Value::Color([2, 0, 0])),
        ];
        assert_eq!(
            coalesce(queued[0].clone(), queued[1..].iter().cloned()),
            queued
        );
    }

    #[test]
    fn a_scene_writes_each_planned_device_and_reports_all() {
        let (tx, rx) = mpsc::channel();
        let (utx, urx) = mpsc::channel();
        tx.send(Command::Scene(Scene::Static([1, 2, 3]))).unwrap();
        drop(tx);
        run(devices::mock::probe().unwrap(), rx, |u| {
            utx.send(u).unwrap()
        });
        let updates: Vec<_> = folded(&urx);
        // Devices, then one Device per written device (keyboard, mouse, motherboard), then Scene.
        let written: Vec<&str> = updates[1..4]
            .iter()
            .map(|u| match u {
                Update::Device(d) => {
                    assert_eq!(d.status, Status::Ok, "{}", d.id);
                    &*d.id
                }
                u => panic!("{u:?}"),
            })
            .collect();
        assert_eq!(written, ["mock:keyboard", "mock:mouse", "mock:motherboard"]);
        let Update::Scene {
            seq: 1,
            results: report,
        } = &updates[4]
        else {
            panic!("{:?}", updates[4])
        };
        assert_eq!(report.len(), 4);
        assert!(report.iter().all(|r| r.error.is_none()));
        assert!(matches!(report[3].fit, Fit::Unsupported(_))); // the RAM mock has no lighting
        let Update::Device(keyboard) = &updates[1] else {
            panic!()
        };
        assert!(
            keyboard
                .controls
                .iter()
                .any(|c| c.id == "color" && c.kind == Kind::Color(Some([1, 2, 3])))
        );
    }

    #[test]
    fn run_on_mock_reports_devices_writes_and_errors() {
        let (tx, rx) = mpsc::channel();
        let (utx, urx) = mpsc::channel();
        tx.send(set("dpi", Value::Number(3200.0))).unwrap();
        tx.send(set("dpi", Value::Bool(true))).unwrap();
        drop(tx);
        run(devices::mock::probe().unwrap(), rx, |u| {
            utx.send(u).unwrap()
        });
        let updates: Vec<_> = folded(&urx);

        let Update::Devices(list) = &updates[0] else {
            panic!()
        };
        assert!(
            list.iter()
                .any(|d| d.id == "mock:mouse" && d.status == Status::Ok && !d.controls.is_empty())
        );
        assert!(
            list.iter()
                .any(|d| matches!(d.status, Status::PermissionDenied(_)))
        );

        let Update::Device(mouse) = &updates[1] else {
            panic!()
        };
        assert_eq!(mouse.status, Status::Ok);
        assert!(matches!(
            mouse.controls[0].kind,
            Kind::Slider { value: 3200.0, .. }
        ));

        let Update::Device(mouse) = &updates[2] else {
            panic!()
        };
        assert!(matches!(mouse.status, Status::Refused(_)));
        assert!(matches!(
            mouse.controls[0].kind,
            Kind::Slider { value: 3200.0, .. }
        ));
    }

    /// #511: only a marked error is shown as refused, whatever its kind.
    #[test]
    fn a_refusal_is_told_by_its_mark_not_by_its_kind() {
        use io::ErrorKind::*;
        /// Answers a write with `.0`, and with `.1` the read after it.
        struct Answers(Option<io::Error>, Option<io::Error>);
        impl Device for Answers {
            fn id(&self) -> String {
                "test:answers".into()
            }
            fn name(&self) -> String {
                self.id()
            }
            fn kind(&self) -> DeviceKind {
                DeviceKind::Other
            }
            fn controls(&mut self) -> io::Result<Vec<Control>> {
                match self.0 {
                    None => self.1.take().map_or(Ok(vec![]), Err),
                    Some(_) => Ok(vec![]),
                }
            }
            fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
                Err(self.0.take().unwrap())
            }
        }
        // two presses: the second gets a copy of the first one's answer (#379)
        let told = |write: io::Error, read: Option<io::Error>| {
            let (tx, rx) = mpsc::channel();
            for _ in 0..2 {
                tx.send(Command::Set {
                    device: "test:answers".into(),
                    control: "c".into(),
                    value: Value::Trigger,
                    seen: 0,
                })
                .unwrap();
            }
            drop(tx);
            let updates = std::sync::Mutex::new(Vec::new());
            let device = Box::new(Answers(Some(write), read));
            run(vec![device], rx, |u| updates.lock().unwrap().push(u));
            let all = updates.into_inner().unwrap().into_iter();
            all.filter_map(|u| match u {
                Update::Device(d) if d.seq > 0 => Some(d.status),
                _ => None,
            })
            .collect::<Vec<_>>()
        };
        for kind in [
            InvalidInput,
            Unsupported,
            WouldBlock,
            PermissionDenied,
            Other,
        ] {
            let refused = Status::Refused("no".into());
            let marked = told(model::refusal(kind, "no"), None);
            assert_eq!(marked, [refused.clone(), refused.clone()], "{kind:?}");
            let plain = told(io::Error::new(kind, "no"), None);
            assert!(!plain.contains(&refused), "{kind:?}: {plain:?}");
            // a read that fails after it wins, also one with a mark
            for e in [io::Error::other("gone"), model::refusal(kind, "gone")] {
                let read = told(model::refusal(kind, "no"), Some(e));
                assert!(
                    matches!(&read[0], Status::Error(m) | Status::PermissionDenied(m) if m == "gone"),
                    "{kind:?}: {read:?}"
                );
            }
        }
        let read = told(
            model::refusal(Other, "no"),
            Some(io::Error::from_raw_os_error(libc::ENOENT)),
        );
        assert_eq!(read[0], Status::Disconnected);
    }

    /// #511: a scene's first change can be refused; after one that was written, it's an error.
    #[test]
    fn a_scene_stopped_after_a_write_is_no_refusal() {
        /// Refuses everything but "ok".
        struct Picky(Vec<(String, Value)>);
        impl Device for Picky {
            fn id(&self) -> String {
                "test:picky".into()
            }
            fn name(&self) -> String {
                self.id()
            }
            fn kind(&self) -> DeviceKind {
                DeviceKind::Other
            }
            fn controls(&mut self) -> io::Result<Vec<Control>> {
                Ok(vec![])
            }
            fn set(&mut self, control: &str, _: &Value) -> io::Result<()> {
                match control {
                    "ok" => Ok(()),
                    _ => Err(model::refusal(io::ErrorKind::InvalidInput, "no")),
                }
            }
            fn scene(&self, _: &Scene) -> ScenePlan {
                ScenePlan::exact(self.0.clone())
            }
        }
        let status = |controls: &[&str]| {
            let plan = controls.iter().map(|c| (c.to_string(), Value::Bool(true)));
            let updates = scene_updates(vec![Box::new(Picky(plan.collect()))]);
            let status = updates.into_iter().find_map(|u| match u {
                Update::Device(d) if d.id == "test:picky" && d.seq > 0 => Some(d.status),
                _ => None,
            });
            status.unwrap()
        };
        assert_eq!(status(&["bad"]), Status::Refused("no".into()));
        assert_eq!(status(&["ok", "bad"]), Status::Error("no".into()));
    }

    /// Panics in `set`. Its `controls` keep working and change after the panic, so a test can
    /// tell whether the worker kept calling it.
    struct Panicky {
        set_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Device for Panicky {
        fn id(&self) -> String {
            "test:panicky".into()
        }
        fn name(&self) -> String {
            "Panicky".into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Other
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            let mut list = vec![Control::new("c", "Colour", Kind::Color(None))];
            if self.set_calls.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                list.push(Control::new("torn", "Torn state", Kind::Toggle(None)));
            }
            Ok(list)
        }
        fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
            self.set_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let leds: Vec<u8> = Vec::new();
            let _ = leds[3]; // the kind of index bug the review found
            Ok(())
        }
    }

    #[test]
    fn a_panicking_driver_fails_alone_and_stays_failed() {
        let (tx, rx) = mpsc::channel();
        let (utx, urx) = mpsc::channel();
        let panicky = || Command::Set {
            device: "test:panicky".into(),
            control: "c".into(),
            value: Value::Color([1, 2, 3]),
            seen: 0,
        };
        tx.send(panicky()).unwrap();
        tx.send(set("dpi", Value::Number(3200.0))).unwrap();
        tx.send(Command::Refresh).unwrap();
        tx.send(panicky()).unwrap();
        drop(tx);
        let set_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut devices = devices::mock::probe().unwrap();
        devices.push(Box::new(Panicky {
            set_calls: set_calls.clone(),
        }));
        run(devices, rx, |u| utx.send(u).unwrap());
        let updates: Vec<_> = folded(&urx);
        let panicky_state = |u: &Update| match u {
            Update::Device(d) | Update::Pushed(d) => d.clone(),
            Update::Devices(all) => all.iter().find(|d| d.id == "test:panicky").unwrap().clone(),
            Update::Scene { .. } => panic!("no scene was sent"),
        };
        let error = |d: &DeviceState| match &d.status {
            Status::Error(m) => m.clone(),
            other => panic!("{other:?}"),
        };

        // the panic in set: an Error, and the controls from before the panic
        let p = panicky_state(&updates[1]);
        let message = error(&p);
        assert!(
            message.starts_with("driver panicked: index out of bounds"),
            "{message}"
        );
        assert_eq!(p.controls.len(), 1);
        // the worker lives on: the next device's write still works
        let Update::Device(mouse) = &updates[2] else {
            panic!("{:?}", updates[2])
        };
        assert_eq!(
            (mouse.id.as_str(), &mouse.status),
            ("mock:mouse", &Status::Ok)
        );
        // latched: a Refresh and a later write report the same error, never call the driver
        // (its controls would now list "torn"), and keep the pre-panic controls
        for update in &updates[3..5] {
            let p = panicky_state(update);
            assert_eq!(error(&p), message);
            assert_eq!(p.controls.len(), 1);
        }
        let Update::Devices(all) = &updates[3] else {
            panic!("{:?}", updates[3])
        };
        assert!(
            all.iter()
                .any(|d| d.id == "mock:mouse" && d.status == Status::Ok)
        );
        assert_eq!(set_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(updates.len(), 5);
    }

    #[test]
    fn guarded_reports_the_panic_message() {
        let literal = guarded::<()>(|| panic!("x")).unwrap_err();
        assert_eq!(literal.to_string(), "driver panicked: x");
        let formatted = guarded::<()>(|| panic!("led {}", 3)).unwrap_err();
        assert_eq!(formatted.to_string(), "driver panicked: led 3");
        assert_eq!(literal.kind(), io::ErrorKind::Other);
    }

    /// `controls` works at detection; then `set` fails normally and the `controls` read
    /// after it panics: the panic is what the user sees.
    struct FailsThenPanics {
        reads: usize,
    }

    impl Device for FailsThenPanics {
        fn id(&self) -> String {
            "test:fails".into()
        }
        fn name(&self) -> String {
            "Fails".into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Other
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.reads += 1;
            if self.reads > 1 {
                panic!("controls exploded");
            }
            Ok(Vec::new())
        }
        fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
            Err(io::Error::other("write failed"))
        }
    }

    #[test]
    fn a_panic_outranks_the_write_error() {
        let (tx, rx) = mpsc::channel();
        let (utx, urx) = mpsc::channel();
        tx.send(Command::Set {
            device: "test:fails".into(),
            control: "c".into(),
            value: Value::Trigger,
            seen: 0,
        })
        .unwrap();
        drop(tx);
        run(vec![Box::new(FailsThenPanics { reads: 0 })], rx, |u| {
            utx.send(u).unwrap()
        });
        let updates: Vec<_> = folded(&urx);
        let Update::Device(d) = &updates[1] else {
            panic!("{:?}", updates[1])
        };
        assert_eq!(
            d.status,
            Status::Error("driver panicked: controls exploded".into())
        );
    }

    /// Reads fine only once `listed` is set (the list went out), after waiting on `gate`.
    struct Reader {
        id: &'static str,
        slow: bool,
        listed: Arc<AtomicBool>,
        gate: Option<Receiver<()>>,
    }

    impl Device for Reader {
        fn id(&self) -> String {
            self.id.into()
        }
        fn name(&self) -> String {
            self.id.into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Other
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            if let Some(gate) = &self.gate {
                let _ = gate.recv_timeout(Duration::from_secs(5));
            }
            if !self.listed.load(Ordering::Acquire) {
                return Err(io::Error::other("read before the list went out"));
            }
            Ok(vec![Control::new("x", "X", Kind::Readout("1".into()))])
        }
        fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
            Ok(())
        }
        fn slow_read(&self) -> bool {
            self.slow
        }
    }

    #[test]
    fn startup_reads_after_listing_and_a_slow_reader_last() {
        let listed = Arc::new(AtomicBool::new(false));
        let (open, gate) = mpsc::channel();
        let reader = |id, slow, gate| -> Box<dyn Device> {
            Box::new(Reader {
                id,
                slow,
                listed: listed.clone(),
                gate,
            })
        };
        // the slow one is listed first, as the AK820 is
        let devices = vec![
            reader("test:slow", true, Some(gate)),
            reader("test:quick", false, None),
        ];
        let (tx, rx) = mpsc::channel::<Command>();
        let (utx, updates) = mpsc::channel();
        let seen = listed.clone();
        let worker = thread::spawn(move || {
            run(devices, rx, |u| {
                if matches!(u, Update::Devices(_)) {
                    seen.store(true, Ordering::Release);
                }
                utx.send(u).unwrap()
            })
        });
        let next = || updates.recv_timeout(Duration::from_secs(5)).unwrap();
        let Update::Devices(list) = next() else {
            panic!("the list first")
        };
        let ids: Vec<&str> = list.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["test:slow", "test:quick"], "the list keeps its order");
        // the quick one is read while the slow one still waits on its gate
        let Update::Device(quick) = next() else {
            panic!("a read")
        };
        assert_eq!(
            (quick.id.as_str(), &quick.status),
            ("test:quick", &Status::Ok)
        );
        open.send(()).unwrap();
        let Update::Device(slow) = next() else {
            panic!("a read")
        };
        assert_eq!((slow.id.as_str(), &slow.status), ("test:slow", &Status::Ok));
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn startup_lists_every_device_before_reading_any() {
        let (tx, rx) = mpsc::channel::<Command>();
        drop(tx);
        let (utx, urx) = mpsc::channel();
        run(devices::mock::probe().unwrap(), rx, |u| {
            utx.send(u).unwrap()
        });
        let updates: Vec<_> = urx.try_iter().collect();
        let Update::Devices(listed) = &updates[0] else {
            panic!("{:?}", updates[0])
        };
        // listed unread, so a slow read can't keep the window empty (#226)
        assert!(listed.len() > 1 && listed.iter().all(|d| d.controls.is_empty()));
        // then each device, in order, as it's read
        let read: Vec<&DeviceState> = updates[1..=listed.len()]
            .iter()
            .map(|u| match u {
                Update::Device(d) => d,
                u => panic!("{u:?}"),
            })
            .collect();
        for (l, r) in listed.iter().zip(&read) {
            assert_eq!(l.id, r.id);
            // read fine: its controls; not (mock:ram, no access): an error state instead
            assert!(!r.controls.is_empty() || r.status != Status::Ok, "{}", r.id);
        }
    }

    #[test]
    fn stop_finishes_the_command_in_flight_and_drops_the_rest() {
        let (tx, rx) = mpsc::channel();
        // three writes that don't coalesce (the middle one fails)
        tx.send(set("dpi", Value::Number(3200.0))).unwrap();
        tx.send(set("dpi", Value::Bool(true))).unwrap();
        tx.send(set("dpi", Value::Number(800.0))).unwrap();
        drop(tx);
        let stop = AtomicBool::new(false);
        let updates = std::cell::RefCell::new(Vec::new());
        run_until(
            devices::mock::probe().unwrap(),
            rx,
            |u| {
                // stop arrives while the first write is in flight (startup's reads are seq 0)
                if matches!(&u, Update::Device(d) if d.seq > 0) {
                    stop.store(true, Ordering::Release);
                }
                updates.borrow_mut().push(u);
            },
            &stop,
        );
        let updates = updates.into_inner();
        let Update::Devices(listed) = &updates[0] else {
            panic!()
        };
        // the list, a read of each device, then the first write only
        assert_eq!(updates.len(), 1 + listed.len() + 1);
        let Update::Device(mouse) = updates.last().unwrap() else {
            panic!()
        };
        assert!(matches!(
            mouse.controls[0].kind,
            Kind::Slider { value: 3200.0, .. }
        ));
    }

    #[test]
    fn coalesce_keeps_writes_to_different_keys_and_macros() {
        use crate::model::{Action, Macro};
        let action = |i, n| set("layer1", Value::Action(i, Action::Named(n)));
        let mac = |i| {
            set(
                "macros",
                Value::Macro(
                    i,
                    Macro {
                        name: String::new(),
                        repeat: None,
                        steps: Some(vec![]),
                        bound: false,
                    },
                ),
            )
        };
        let out = coalesce(
            action(3, 0),
            [action(4, 0), action(4, 1), mac(0), mac(1)].into_iter(),
        );
        assert_eq!(out, vec![action(3, 0), action(4, 1), mac(0), mac(1)]);
    }

    #[test]
    fn replies_carry_the_number_of_the_command_they_answer() {
        let (tx, rx) = mpsc::channel();
        let (utx, urx) = mpsc::channel();
        // 1 and 2 merge into 2; then a Refresh (3) and a failing write (4)
        tx.send(set("dpi", Value::Number(800.0))).unwrap();
        tx.send(set("dpi", Value::Number(1600.0))).unwrap();
        tx.send(Command::Refresh).unwrap();
        tx.send(set("dpi", Value::Bool(true))).unwrap();
        drop(tx);
        run(devices::mock::probe().unwrap(), rx, |u| {
            utx.send(u).unwrap()
        });
        let seqs: Vec<_> = folded(&urx)
            .into_iter()
            .map(|u| match u {
                Update::Devices(all) => all[0].seq,
                Update::Device(d) | Update::Pushed(d) => d.seq,
                Update::Scene { seq, .. } => seq,
            })
            .collect();
        assert_eq!(seqs, vec![0, 2, 3, 4]);
    }

    /// A device that pushes an event whenever `events` gets one, and whose writes can be held
    /// at a gate. Its readout counts the reads.
    struct Pushing {
        reads: usize,
        events: Option<Receiver<()>>,
        /// (entered, gate): a write says it started, then waits for the gate.
        gate: Option<(Sender<()>, Receiver<()>)>,
    }

    impl Device for Pushing {
        fn id(&self) -> String {
            "test:pushing".into()
        }
        fn name(&self) -> String {
            "Pushing".into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Headset
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.reads += 1;
            let reads = Kind::Readout(self.reads.to_string());
            Ok(vec![Control::new("reads", "Reads", reads)])
        }
        fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
            if let Some((entered, gate)) = &self.gate {
                entered.send(()).unwrap();
                gate.recv().unwrap();
            }
            Ok(())
        }
        fn watcher(&mut self) -> Option<Watcher> {
            let events = self.events.take()?;
            Some(Box::new(move || events.recv().map_err(io::Error::other)))
        }
    }

    #[test]
    fn a_pushed_event_is_read_once_and_takes_no_command_number() {
        let (push, events) = mpsc::channel();
        let ((entered, started), (open, gate)) = (mpsc::channel(), mpsc::channel());
        let device = Pushing {
            reads: 0,
            events: Some(events),
            gate: Some((entered, gate)),
        };
        let (tx, rx) = mpsc::channel();
        let (utx, updates) = mpsc::channel();
        let worker =
            thread::spawn(move || run(vec![Box::new(device)], rx, |u| utx.send(u).unwrap()));
        let next = || updates.recv_timeout(Duration::from_secs(5)).unwrap();
        let reads = |d: &DeviceState| d.controls[0].kind.clone();
        assert!(matches!(next(), Update::Devices(_)), "detection first");
        // then the device as it's read (#226)
        let Update::Device(d) = next() else {
            panic!("the startup read")
        };
        assert_eq!(reads(&d), Kind::Readout("1".into()));
        let quiet = || updates.recv_timeout(Duration::from_millis(100)).is_err();
        assert!(quiet(), "nothing pushed, nothing read");

        push.send(()).unwrap();
        let Update::Pushed(d) = next() else {
            panic!("a pushed read")
        };
        assert_eq!((d.seq, reads(&d)), (0, Kind::Readout("2".into())));

        // two events while a write runs: one read once it's done, numbered after it
        tx.send(Command::Set {
            device: "test:pushing".into(),
            control: "x".into(),
            value: Value::Bool(true),
            seen: 0,
        })
        .unwrap(); // #1
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        push.send(()).unwrap();
        push.send(()).unwrap();
        thread::sleep(Duration::from_millis(100));
        open.send(()).unwrap();
        let Update::Device(d) = next() else {
            panic!("the write's reply")
        };
        assert_eq!((d.seq, reads(&d)), (1, Kind::Readout("3".into())));
        let Update::Pushed(d) = next() else {
            panic!("a pushed read")
        };
        assert_eq!(
            d.seq, 1,
            "the last command finished, not a number of its own"
        );
        assert_eq!(reads(&d), Kind::Readout("4".into()));
        assert!(quiet(), "one read for both events");

        // a watcher that fails ends alone: commands are still served
        drop(push);
        assert!(quiet(), "a watcher that ends wakes nothing");
        tx.send(Command::Refresh).unwrap(); // #2
        let Update::Devices(all) = next() else {
            panic!("the refresh")
        };
        assert_eq!(all[0].seq, 2);
        drop(tx);
        worker.join().unwrap();
    }

    /// A device whose watcher returns at once, every time: a broken driver, or a flood. Its
    /// flag is set once the watcher (and with it its thread) is gone.
    struct Spinning(Arc<AtomicBool>);

    /// Sets its flag when dropped.
    struct Dropped(Arc<AtomicBool>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    impl Device for Spinning {
        fn id(&self) -> String {
            "test:spinning".into()
        }
        fn name(&self) -> String {
            "Spinning".into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Headset
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            Ok(Vec::new())
        }
        fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
            Ok(())
        }
        fn watcher(&mut self) -> Option<Watcher> {
            let dropped = Dropped(self.0.clone());
            Some(Box::new(move || {
                let _alive = &dropped;
                Ok(())
            }))
        }
    }

    #[test]
    fn a_watcher_that_never_blocks_does_not_starve_the_commands() {
        let (tx, rx) = mpsc::channel();
        let (utx, updates) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let gone = Arc::new(AtomicBool::new(false));
        let device = Spinning(gone.clone());
        thread::spawn(move || {
            run(vec![Box::new(device)], rx, |u| utx.send(u).unwrap());
            done.send(()).unwrap();
        });
        let replied = |seq| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Ok(Update::Device(d)) = updates.recv_timeout(Duration::from_millis(100))
                    && d.seq == seq
                {
                    return true;
                }
            }
            false
        };
        for seq in 1..=3 {
            tx.send(Command::Set {
                device: "test:spinning".into(),
                control: "x".into(),
                value: Value::Bool(true),
                seen: 0,
            })
            .unwrap();
            assert!(replied(seq), "command #{seq} answered");
        }
        drop(tx);
        assert!(
            finished.recv_timeout(Duration::from_secs(5)).is_ok(),
            "and it ends"
        );
        // and its watcher's thread with it, though a wake was likely still queued
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gone.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(gone.load(Ordering::Acquire), "the watcher's thread ended");
    }

    #[test]
    fn a_watcher_blocked_in_a_read_does_not_hold_up_the_exit() {
        let (_never, events) = mpsc::channel();
        let device = Pushing {
            reads: 0,
            events: Some(events),
            gate: None,
        };
        let (tx, rx) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            run(vec![Box::new(device)], rx, |_| {});
            done.send(()).unwrap();
        });
        drop(tx);
        assert!(finished.recv_timeout(Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn coalesce_keeps_the_last_upload_per_picture_slot() {
        let pic = |slot, v| set("screen", Value::Picture(slot, vec![[v; 3]; 4]));
        let out = coalesce(pic(0, 1), [pic(1, 2), pic(1, 3)].into_iter());
        assert_eq!(out, vec![pic(0, 1), pic(1, 3)]);
    }

    #[test]
    fn coalesce_keeps_the_last_grid_per_key() {
        let grid = |key, v| set("dks", Value::KeyGrid(key, vec![v; 16]));
        let out = coalesce(grid(0, 1), [grid(1, 2), grid(1, 3), grid(0, 0)].into_iter());
        assert_eq!(out, vec![grid(0, 1), grid(1, 3), grid(0, 0)]);
    }

    /// A device that forgets `fx` and `color` on power-off. Each read takes the next entry of
    /// `reads` as what it reports to `take_reconnected`; every write goes into `writes`.
    struct Forgetful {
        id: &'static str,
        reads: std::collections::VecDeque<Option<crate::model::Reconnect>>,
        reconnected: Option<crate::model::Reconnect>,
        writes: Arc<std::sync::Mutex<Vec<(String, Value)>>>,
        /// Refuses every write to this control with this error.
        refuse: Option<(&'static str, io::ErrorKind)>,
        /// Reads that show nothing, like a headset that is off.
        off_reads: usize,
        /// Reads that work: every one after them times out.
        ok_reads: usize,
    }

    impl Device for Forgetful {
        fn id(&self) -> String {
            self.id.into()
        }
        fn name(&self) -> String {
            "Forgetful".into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Headset
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.reconnected = self.reads.pop_front().flatten();
            if self.ok_reads == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.ok_reads -= 1;
            if self.off_reads > 0 {
                self.off_reads -= 1;
                return Ok(Vec::new());
            }
            let options = vec!["Off".into(), "Static".into()];
            Ok(vec![
                Control::new(
                    "fx",
                    "Effect",
                    Kind::Choice {
                        options,
                        index: None,
                    },
                ),
                Control::new("color", "Colour", Kind::Color(None)),
            ])
        }
        fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
            self.writes
                .lock()
                .unwrap()
                .push((control.into(), value.clone()));
            match self.refuse {
                Some((c, kind)) if c == control => Err(model::refusal(kind, "refused")),
                _ => Ok(()),
            }
        }
        fn volatile_controls(&self) -> &'static [&'static str] {
            &["fx", "color"]
        }
        fn take_reconnected(&mut self) -> Option<crate::model::Reconnect> {
            self.reconnected.take()
        }
        fn unsaved(&self) -> Option<String> {
            Some("an edit".into())
        }
        fn scene(&self, _: &Scene) -> ScenePlan {
            ScenePlan::exact(vec![
                ("fx".into(), Value::Index(1)),
                ("color".into(), Value::Color([9, 9, 9])),
            ])
        }
    }

    /// Runs `commands` on a `Forgetful` with id `id` and read script `reads`: its writes and
    /// the updates.
    fn run_forgetful(
        id: &'static str,
        reads: &[Option<crate::model::Reconnect>],
        commands: Vec<Command>,
    ) -> (Vec<(String, Value)>, Vec<Update>) {
        run_refusing(id, reads, commands, None)
    }

    fn run_refusing(
        id: &'static str,
        reads: &[Option<crate::model::Reconnect>],
        commands: Vec<Command>,
        refuse: Option<(&'static str, io::ErrorKind)>,
    ) -> (Vec<(String, Value)>, Vec<Update>) {
        run_device(id, reads, commands, refuse, 0, false)
    }

    /// Runs the worker on a `Forgetful` whose first `off_reads` reads show nothing, while a
    /// live hardware test runs if `live_test`. Its clock steps 30 s per restore check, as the
    /// refresh does, so the 10 s gap never decides a test.
    fn run_device(
        id: &'static str,
        reads: &[Option<crate::model::Reconnect>],
        commands: Vec<Command>,
        refuse: Option<(&'static str, io::ErrorKind)>,
        off_reads: usize,
        live_test: bool,
    ) -> (Vec<(String, Value)>, Vec<Update>) {
        let writes = Arc::default();
        let device = Forgetful {
            id,
            reads: reads.iter().copied().collect(),
            reconnected: None,
            writes: Arc::clone(&writes),
            refuse,
            off_reads,
            ok_reads: usize::MAX,
        };
        let (tx, rx) = mpsc::channel();
        commands.into_iter().for_each(|c| tx.send(c).unwrap());
        drop(tx);
        let updates = std::cell::RefCell::new(Vec::new());
        let start = Instant::now();
        let checks = std::cell::Cell::new(0);
        let clock = || {
            checks.set(checks.get() + 1);
            start + Duration::from_secs(30 * checks.get())
        };
        let stop = AtomicBool::new(false);
        serve(
            vec![Box::new(device)],
            rx,
            |u| updates.borrow_mut().push(u),
            &stop,
            clock,
            || live_test,
        );
        let writes = std::mem::take(&mut *writes.lock().unwrap());
        (writes, updates.into_inner())
    }

    fn set_on(id: &str, control: &str, value: Value) -> Command {
        Command::Set {
            device: id.into(),
            control: control.into(),
            value,
            seen: 0,
        }
    }

    #[test]
    fn a_reconnect_restores_the_saved_values_in_order_without_a_number_of_its_own() {
        use crate::model::Reconnect::PoweredOn;
        let id = "test:restore-order";
        let blue = Value::Color([0, 0, 255]);
        let (writes, updates) = run_forgetful(
            id,
            // detection, after each of the three sets, the Refresh: it came back on
            &[None, None, None, None, Some(PoweredOn)],
            vec![
                set_on(id, "color", blue.clone()),
                set_on(id, "fx", Value::Index(1)),
                set_on(id, restore::TOGGLE, Value::Bool(true)),
                Command::Refresh,
            ],
        );
        let restored = [
            ("fx".into(), Value::Index(1)),
            ("color".into(), blue.clone()),
        ];
        assert_eq!(
            writes[2..],
            restored,
            "in volatile_controls order: {writes:?}"
        );
        let Some(Update::Device(last)) = updates.last() else {
            panic!("{updates:?}")
        };
        assert_eq!(last.seq, 4, "the Refresh's number, the last command done");
        let toggle = last
            .controls
            .iter()
            .find(|c| c.id == restore::TOGGLE)
            .unwrap();
        assert_eq!(toggle.kind, Kind::Toggle(Some(true)));
        // saved when the queue ran dry
        let saved = crate::config::load_in(crate::config::SETTINGS, id);
        assert_eq!(saved["fx"], "choice:Static");
        assert_eq!(saved["color"], "color:0000ff");
        assert_eq!(saved[restore::TOGGLE], "on");
        crate::config::save_in(crate::config::SETTINGS, id, &Default::default()).unwrap();
    }

    #[test]
    fn a_reconnect_seen_right_after_a_write_restores_that_write() {
        use crate::model::Reconnect::PoweredOn;
        let id = "test:restore-latest";
        let (writes, _) = run_forgetful(
            id,
            &[None, None, None, None, Some(PoweredOn)],
            vec![
                set_on(id, restore::TOGGLE, Value::Bool(true)),
                set_on(id, "fx", Value::Index(0)),
                set_on(id, "color", Value::Color([1, 2, 3])),
                set_on(id, "fx", Value::Index(1)),
            ],
        );
        assert_eq!(writes[3], ("fx".into(), Value::Index(1)), "{writes:?}");
        crate::config::save_in(crate::config::SETTINGS, id, &Default::default()).unwrap();
    }

    #[test]
    fn a_toggle_that_cant_be_saved_goes_back_with_a_notice() {
        // config refuses this id, so no save of it works and the shared file stays whole
        let id = "test:unsaved]";
        let d = Forgetful {
            id,
            reads: Default::default(),
            reconnected: None,
            writes: Arc::default(),
            refuse: None,
            off_reads: 0,
            ok_reads: usize::MAX,
        };
        let (tx, rx) = mpsc::channel();
        let (utx, urx) = mpsc::channel();
        let worker =
            std::thread::spawn(move || run(vec![Box::new(d)], rx, move |u| utx.send(u).unwrap()));
        let told = || {
            let notices = crate::config::notices();
            let mut lines = notices.lines();
            lines.any(|l| l.contains("The restore switch") && l.contains("test:unsaved]"))
        };
        // the toggle in the first pushed update, or None if there is none in time
        let pushed = || {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                let left = end.saturating_duration_since(Instant::now());
                if let Update::Pushed(d) = urx.recv_timeout(left).ok()? {
                    assert_eq!(d.status, Status::Ok, "no device error");
                    let mut controls = d.controls.into_iter();
                    break controls.find(|c| c.id == restore::TOGGLE).map(|c| c.kind);
                }
            }
        };
        tx.send(set_on(id, restore::TOGGLE, Value::Bool(true)))
            .unwrap();
        assert_eq!(pushed(), Some(Kind::Toggle(Some(false))));
        assert!(told(), "{}", crate::config::notices());
        // the same again: the notice is there already, the toggle still goes back
        tx.send(set_on(id, restore::TOGGLE, Value::Bool(true)))
            .unwrap();
        assert_eq!(pushed(), Some(Kind::Toggle(Some(false))));
        drop(tx);
        worker.join().unwrap();
        crate::config::dismiss_unsaved(id);
    }

    #[test]
    fn nothing_is_restored_or_saved_while_the_toggle_is_off() {
        use crate::model::Reconnect::PoweredOn;
        let id = "test:restore-off";
        let (writes, _) = run_forgetful(
            id,
            &[None, Some(PoweredOn)],
            vec![set_on(id, "fx", Value::Index(1)), Command::Refresh],
        );
        assert_eq!(writes, [("fx".into(), Value::Index(1))]);
        assert!(crate::config::load_in(crate::config::SETTINGS, id).is_empty());
    }

    /// Saved settings for a `Forgetful` with id `id`: fx Static, colour blue, toggle on.
    fn save_forgetful(id: &str) {
        let section = [
            ("fx", "choice:Static"),
            ("color", "color:0000ff"),
            (restore::TOGGLE, "on"),
        ];
        let section = section.map(|(k, v)| (k.to_string(), v.to_string())).into();
        crate::config::save_in(crate::config::SETTINGS, id, &section).unwrap();
    }

    #[test]
    fn a_restore_goes_past_a_refused_value_but_stops_at_a_lost_device() {
        use crate::model::Reconnect::PoweredOn;
        let refused = "test:restore-refused";
        save_forgetful(refused);
        let (writes, updates) = run_refusing(
            refused,
            &[Some(PoweredOn)],
            vec![],
            Some(("fx", io::ErrorKind::InvalidInput)),
        );
        assert_eq!(writes.len(), 2, "colour still written: {writes:?}");
        let Some(Update::Device(d)) = updates.last() else {
            panic!()
        };
        assert_eq!(d.status, Status::Ok);

        let gone = "test:restore-gone";
        save_forgetful(gone);
        let (writes, updates) = run_refusing(
            gone,
            &[Some(PoweredOn)],
            vec![],
            Some(("fx", io::ErrorKind::NotFound)),
        );
        assert_eq!(writes.len(), 1, "stopped: {writes:?}");
        let Some(Update::Device(d)) = updates.last() else {
            panic!()
        };
        assert_eq!(
            d.status,
            Status::Error("refused".into()),
            "it answers again"
        );
        for id in [refused, gone] {
            crate::config::save_in(crate::config::SETTINGS, id, &Default::default()).unwrap();
        }
    }

    #[test]
    fn a_restore_the_device_stopped_is_retried_once() {
        use crate::model::Reconnect::PoweredOn;
        let id = "test:restore-timed-out";
        save_forgetful(id);
        let refresh = || [Command::Refresh, set_on("none", "x", Value::Trigger)];
        let commands = [refresh(), refresh(), refresh()].concat();
        let timed_out = Some(("fx", io::ErrorKind::TimedOut));
        let (writes, _) = run_refusing(id, &[Some(PoweredOn)], commands.clone(), timed_out);
        assert_eq!(writes.len(), 2, "the restore and its retry: {writes:?}");
        // a link that breaks at each write: the read before the retry, the one after the first
        // refresh's, reports a power-on (#672)
        save_forgetful(id);
        let reads = [Some(PoweredOn), None, None, Some(PoweredOn)];
        let (writes, _) = run_refusing(id, &reads, commands, timed_out);
        assert_eq!(writes.len(), 2, "never a third try: {writes:?}");
        saved_keys(id);
    }

    /// #676: nothing else wakes the worker once the 10 s are over.
    #[test]
    fn a_power_on_within_the_gap_is_restored_when_it_ends() {
        use crate::model::Reconnect::PoweredOn;
        let id = "test:restore-after-the-gap";
        save_forgetful(id);
        let writes = Arc::default();
        let device = Forgetful {
            id,
            reads: [Some(PoweredOn), None, Some(PoweredOn)].into(),
            reconnected: None,
            writes: Arc::clone(&writes),
            refuse: None,
            off_reads: 0,
            ok_reads: usize::MAX,
        };
        let (tx, rx) = mpsc::channel();
        // the refresh comes 8 s after the first restore, so 2 s stay: more than the idle check
        // after a command takes
        let ahead = Arc::new(std::sync::Mutex::new(Duration::ZERO));
        let (clock, (utx, updates)) = (Arc::clone(&ahead), mpsc::channel());
        let worker = thread::spawn(move || {
            serve(
                vec![Box::new(device)],
                rx,
                |u| utx.send(u).unwrap(),
                &AtomicBool::new(false),
                || Instant::now() + *clock.lock().unwrap(),
                || false,
            )
        });
        let written = || writes.lock().unwrap().len();
        let until = |n| {
            let start = Instant::now();
            while written() < n && start.elapsed() < Duration::from_secs(6) {
                thread::sleep(Duration::from_millis(10));
            }
            written()
        };
        assert_eq!(until(2), 2, "restored at the start");
        // its own read is done, so the next one is the refresh's
        let read = |n| (0..n).for_each(|_| drop(updates.recv_timeout(Duration::from_secs(5))));
        read(3);
        *ahead.lock().unwrap() = Duration::from_secs(8);
        tx.send(Command::Refresh).unwrap();
        assert_eq!(until(4), 4, "and again without another command");
        drop(tx);
        worker.join().unwrap();
        saved_keys(id);
    }

    /// #676: a restore that is due but not carried out any more mustn't keep the worker busy.
    #[test]
    fn a_held_restore_doesnt_keep_a_stopping_worker_busy() {
        use crate::model::Reconnect::PoweredOn;
        let id = "test:restore-held-at-the-stop";
        save_forgetful(id);
        let device = Forgetful {
            id,
            reads: [Some(PoweredOn), Some(PoweredOn)].into(),
            reconnected: None,
            writes: Arc::default(),
            refuse: None,
            off_reads: 0,
            ok_reads: usize::MAX,
        };
        let (tx, rx) = mpsc::channel();
        let (stop, looks) = (
            AtomicBool::new(false),
            std::sync::atomic::AtomicUsize::new(0),
        );
        thread::scope(|scope| {
            scope.spawn(|| {
                let start = Instant::now();
                let ahead = || match stop.load(Ordering::Acquire) {
                    true => Duration::from_secs(60),
                    false => Duration::ZERO,
                };
                let clock = || {
                    looks.fetch_add(1, Ordering::Relaxed);
                    start + start.elapsed() + ahead()
                };
                serve(vec![Box::new(device)], rx, |_| {}, &stop, clock, || false);
            });
            thread::sleep(Duration::from_millis(300));
            stop.store(true, Ordering::Release);
            thread::sleep(Duration::from_millis(1500));
            drop(tx);
        });
        let looks = looks.into_inner();
        assert!(looks < 100, "{looks} looks at the clock");
        saved_keys(id);
    }

    #[test]
    fn a_device_that_never_reads_back_what_was_written_is_restored_once_and_retried_once() {
        use crate::model::Reconnect::Diverged;
        let id = "test:restore-never-matches";
        save_forgetful(id);
        // diverged on every read: no restore until a write arms it, then one and its retry
        let mut commands = vec![Command::Refresh, set_on(id, "fx", Value::Index(1))];
        for _ in 0..4 {
            commands.push(Command::Refresh);
            // keeps the refreshes from being merged into one
            commands.push(set_on("none", "x", Value::Trigger));
        }
        let (writes, _) = run_forgetful(id, &[Some(Diverged); 12], commands);
        assert_eq!(
            writes.len(),
            5,
            "the write, then fx and colour, once more for the retry, never again: {writes:?}"
        );
        crate::config::save_in(crate::config::SETTINGS, id, &Default::default()).unwrap();
    }

    /// The keys `id`'s saved section holds, then removes it.
    fn saved_keys(id: &str) -> Vec<String> {
        let saved = crate::config::load_in(crate::config::SETTINGS, id);
        crate::config::save_in(crate::config::SETTINGS, id, &Default::default()).unwrap();
        saved.into_keys().collect()
    }

    #[test]
    fn only_what_reached_the_device_is_recorded() {
        let on = |id| set_on(id, restore::TOGGLE, Value::Bool(true));
        let refused = Some(("fx", io::ErrorKind::InvalidInput));
        // a refused Set
        let id = "test:record-refused-set";
        let commands = vec![
            set_on(id, "fx", Value::Index(1)),
            set_on(id, "color", Value::Color([1, 1, 1])),
            on(id),
        ];
        run_refusing(id, &[], commands, refused);
        assert_eq!(saved_keys(id), ["color", restore::TOGGLE]);
        // a scene whose first change fails: the second was never sent
        let id = "test:record-scene-unsent";
        run_refusing(
            id,
            &[],
            vec![Command::Scene(Scene::Rainbow), on(id)],
            refused,
        );
        assert_eq!(saved_keys(id), [restore::TOGGLE]);
        // a scene whose second change fails: only the first is kept
        let id = "test:record-scene-failed";
        let lost = Some(("color", io::ErrorKind::NotFound));
        run_refusing(id, &[], vec![Command::Scene(Scene::Rainbow), on(id)], lost);
        assert_eq!(saved_keys(id), ["fx", restore::TOGGLE]);
    }

    /// Saves `pairs` with the switch on as `id`'s section.
    fn save_section(id: &str, pairs: &[(&str, &str)]) {
        let mut section: crate::config::Settings = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        section.insert(restore::TOGGLE.into(), "on".into());
        crate::config::save_in(crate::config::SETTINGS, id, &section).unwrap();
    }

    #[test]
    fn a_scene_on_a_device_first_read_off_is_what_its_own_power_on_restores() {
        use crate::model::Reconnect::PoweredOn;
        let id = "test:restore-scene-after-off";
        save_section(id, &[("fx", "choice:Off"), ("color", "color:000000")]);
        // read off at detection; the scene's own read finds it on
        let reads = [None, Some(PoweredOn)];
        let (writes, _) = run_device(
            id,
            &reads,
            vec![Command::Scene(Scene::Rainbow)],
            None,
            1,
            false,
        );
        let scene = [
            ("fx".into(), Value::Index(1)),
            ("color".into(), Value::Color([9, 9, 9])),
        ];
        assert_eq!(writes[..2], scene);
        assert_eq!(writes[2..], scene, "the scene, not the older saved effect");
        saved_keys(id);
    }

    #[test]
    fn a_restore_that_stuck_rearms_and_one_that_did_not_stays_disarmed() {
        use crate::model::Reconnect::{Diverged, PoweredOn};
        let refresh = || {
            vec![
                Command::Refresh,
                set_on("none", "x", Value::Trigger),
                Command::Refresh,
            ]
        };
        // power-on restore; the read after it diverges (didn't stick); two more divergences
        let id = "test:restore-did-not-stick";
        save_forgetful(id);
        let reads = [
            Some(PoweredOn),
            Some(Diverged),
            Some(Diverged),
            Some(Diverged),
        ];
        let (writes, _) = run_device(id, &reads, refresh(), None, 0, false);
        assert_eq!(writes.len(), 4, "one restore and its one retry: {writes:?}");
        saved_keys(id);
        // the read after it is clean (stuck): a later unseen reboot is restored again
        let id = "test:restore-stuck";
        save_forgetful(id);
        let reads = [Some(PoweredOn), None, Some(Diverged), None];
        let (writes, _) = run_device(id, &reads, refresh(), None, 0, false);
        assert_eq!(writes.len(), 4, "two restores: {writes:?}");
        saved_keys(id);
    }

    #[test]
    fn a_restore_command_restores_each_device_whose_toggle_is_on_under_its_own_number() {
        let id = "test:restore-asked";
        save_forgetful(id);
        let (writes, updates) = run_forgetful(id, &[], vec![Command::Refresh, Command::Restore]);
        assert_eq!(writes.len(), 2, "one restore: {writes:?}");
        let Some(Update::Device(last)) = updates.last() else {
            panic!("{updates:?}")
        };
        assert_eq!(last.seq, 2, "the Restore's own number");
        saved_keys(id);
        // values saved, but the toggle off: no write
        let id = "test:restore-asked-off";
        let section = [("fx", "choice:Static"), ("color", "color:0000ff")];
        let section = section.map(|(k, v)| (k.to_string(), v.to_string())).into();
        crate::config::save_in(crate::config::SETTINGS, id, &section).unwrap();
        let (writes, _) = run_forgetful(id, &[], vec![Command::Restore]);
        assert_eq!(writes, []);
        saved_keys(id);
        // on, but the device is off when asked (read off at startup and by the Restore): no
        // write, and its row shows the fresh read
        let id = "test:restore-asked-device-off";
        save_forgetful(id);
        let (writes, updates) = run_device(id, &[], vec![Command::Restore], None, 2, false);
        assert_eq!(writes, []);
        let Some(Update::Device(last)) = updates.last() else {
            panic!("{updates:?}")
        };
        assert_eq!((last.seq, last.controls.len()), (1, 1), "only the toggle");
        saved_keys(id);
    }

    #[test]
    fn a_restore_while_a_live_test_runs_is_skipped() {
        let id = "test:restore-live-test";
        save_forgetful(id);
        let commands = vec![
            Command::Restore,
            Command::Refresh,
            Command::Refresh,
            Command::Refresh,
        ];
        let (writes, _) = run_device(id, &[], commands, None, 0, true);
        assert_eq!(writes, [], "nothing written while the test runs");
        // the same, but the test ended: the asked restore runs
        let (writes, _) = run_device(id, &[], vec![Command::Restore], None, 0, false);
        assert_eq!(writes.len(), 2, "{writes:?}");
        saved_keys(id);
    }

    /// #447: also when the read fails, as edits outlive the connection.
    #[test]
    fn every_read_says_what_quitting_would_lose() {
        for ok_reads in [0, 1] {
            let device = Forgetful {
                id: "test:unsaved-edit",
                reads: Default::default(),
                reconnected: None,
                writes: Default::default(),
                refuse: None,
                off_reads: 0,
                ok_reads,
            };
            let (utx, urx) = mpsc::channel();
            let (_, commands) = mpsc::channel();
            run(vec![Box::new(device)], commands, |u| utx.send(u).unwrap());
            let read = urx.try_iter().find_map(|u| match u {
                Update::Device(d) => Some(d.unsaved),
                _ => None,
            });
            assert_eq!(read.unwrap().as_deref(), Some("an edit"));
        }
    }

    #[test]
    fn apply_restores_once_and_returns() {
        let id = "test:restore-apply";
        save_forgetful(id);
        let writes = Arc::default();
        let device = Forgetful {
            id,
            reads: Default::default(),
            reconnected: None,
            writes: Arc::clone(&writes),
            refuse: None,
            off_reads: 0,
            ok_reads: usize::MAX,
        };
        apply(vec![Box::new(device)], &AtomicBool::new(false));
        let writes = std::mem::take(&mut *writes.lock().unwrap());
        let restored = [
            ("fx".into(), Value::Index(1)),
            ("color".into(), Value::Color([0, 0, 255])),
        ];
        assert_eq!(writes, restored);
        saved_keys(id);
    }

    /// A `Forgetful` whose first write sets the worker's `stop`.
    struct Stopping(Forgetful, Arc<AtomicBool>);

    impl Device for Stopping {
        fn id(&self) -> String {
            self.0.id()
        }
        fn name(&self) -> String {
            self.0.name()
        }
        fn kind(&self) -> DeviceKind {
            self.0.kind()
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.0.controls()
        }
        fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
            self.1.store(true, Ordering::Release);
            self.0.set(control, value)
        }
        fn volatile_controls(&self) -> &'static [&'static str] {
            self.0.volatile_controls()
        }
        fn scene(&self, scene: &Scene) -> ScenePlan {
            self.0.scene(scene)
        }
    }

    type Written = Arc<std::sync::Mutex<Vec<(String, Value)>>>;

    /// Two `Stopping` devices with saved settings, what each gets written, and their `stop`.
    fn stopping(ids: [&'static str; 2]) -> (Vec<Box<dyn Device>>, [Written; 2], Arc<AtomicBool>) {
        let stop = Arc::new(AtomicBool::new(false));
        let writes = ids.map(|_| Written::default());
        let devices = [0, 1].map(|i| {
            save_forgetful(ids[i]);
            let device = Forgetful {
                id: ids[i],
                reads: Default::default(),
                reconnected: None,
                writes: Arc::clone(&writes[i]),
                refuse: None,
                off_reads: 0,
                ok_reads: usize::MAX,
            };
            Box::new(Stopping(device, stop.clone())) as Box<dyn Device>
        });
        (devices.into(), writes, stop)
    }

    /// #427: a signal comes during the first device's restore.
    #[test]
    fn a_stopped_apply_finishes_the_device_it_is_at_and_leaves_out_the_next() {
        let ids = ["test:restore-stop-1", "test:restore-stop-2"];
        let (devices, writes, stop) = stopping(ids);
        apply(devices, &stop);
        assert_eq!(writes.map(|w| w.lock().unwrap().len()), [2, 0]);
        for id in ids {
            saved_keys(id);
        }
    }

    /// #504: the app ends during the first of the first device's two changes. That device gets
    /// both, and each keeps for a restore what it was last sent.
    #[test]
    fn a_stopped_scene_finishes_the_device_it_is_at_and_leaves_out_the_next() {
        let ids = ["test:scene-stop-1", "test:scene-stop-2"];
        let (devices, writes, stop) = stopping(ids);
        let (tx, rx) = mpsc::channel();
        tx.send(Command::Scene(Scene::Rainbow)).unwrap();
        drop(tx);
        let updates = std::cell::RefCell::new(Vec::new());
        run_until(devices, rx, |u| updates.borrow_mut().push(u), &stop);
        assert_eq!(writes.map(|w| w.lock().unwrap().len()), [2, 0]);
        let updates = updates.into_inner();
        let reported: Vec<_> = report(&updates).iter().map(|r| &r.device).collect();
        assert_eq!(reported, [ids[0]]);
        let colour = |id| crate::config::load_in(crate::config::SETTINGS, id)["color"].clone();
        assert_eq!(ids.map(colour), ["color:090909", "color:0000ff"]);
        for id in ids {
            saved_keys(id);
        }
    }

    #[test]
    fn apply_never_reads_a_device_with_nothing_to_restore() {
        struct Untouched(Arc<AtomicBool>);
        impl Device for Untouched {
            fn id(&self) -> String {
                "test:restore-untouched".into()
            }
            fn name(&self) -> String {
                self.id()
            }
            fn kind(&self) -> DeviceKind {
                DeviceKind::Other
            }
            fn controls(&mut self) -> io::Result<Vec<Control>> {
                self.0.store(true, Ordering::Relaxed);
                Ok(Vec::new())
            }
            fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
                unreachable!()
            }
        }
        let read = Arc::new(AtomicBool::new(false));
        apply(
            vec![Box::new(Untouched(read.clone()))],
            &AtomicBool::new(false),
        );
        assert!(!read.load(Ordering::Relaxed));
    }

    #[test]
    fn a_restore_asked_of_a_device_that_no_longer_answers_writes_nothing() {
        // read at startup, then gone by the time it is asked: its list from before is stale
        let id = "test:restore-asked-stale";
        save_forgetful(id);
        let writes = Arc::default();
        let device = Forgetful {
            id,
            reads: Default::default(),
            reconnected: None,
            writes: Arc::clone(&writes),
            refuse: None,
            off_reads: 0,
            ok_reads: 1,
        };
        apply(vec![Box::new(device)], &AtomicBool::new(false));
        assert_eq!(*writes.lock().unwrap(), []);
        saved_keys(id);
    }

    /// A device with `left` slices of idle work (#239) that logs each call to `log`. `spin`:
    /// a slice that does nothing but last until `stop()`; `hold`: one that does its slice, then
    /// lasts until `stop()`; `gate`: while closed, those slices don't look at `stop()` yet;
    /// `panic`: idle work that panics.
    struct Idler {
        id: &'static str,
        left: usize,
        spin: bool,
        hold: bool,
        gate: Arc<AtomicBool>,
        panic: bool,
        log: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Idler {
        fn boxed(
            id: &'static str,
            left: usize,
            log: &Arc<std::sync::Mutex<Vec<String>>>,
        ) -> Box<Self> {
            Box::new(Idler {
                id,
                left,
                spin: false,
                hold: false,
                gate: Arc::new(AtomicBool::new(true)),
                panic: false,
                log: log.clone(),
            })
        }
        fn note(&self, what: &str) {
            self.log.lock().unwrap().push(format!("{what} {}", self.id));
        }
    }

    impl Device for Idler {
        fn id(&self) -> String {
            self.id.into()
        }
        fn name(&self) -> String {
            self.id.into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Other
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.note("read");
            Ok(vec![Control::new(
                "left",
                "Left",
                Kind::Readout(self.left.to_string()),
            )])
        }
        fn set(&mut self, control: &str, _: &Value) -> io::Result<()> {
            self.note(&format!("set:{control}"));
            Ok(())
        }
        fn scene(&self, _: &Scene) -> ScenePlan {
            one_change()
        }
        fn background(&mut self, budget: Duration, stop: &dyn Fn() -> bool) -> io::Result<bool> {
            assert_eq!(budget, IDLE_SLICE);
            self.note("bg");
            if self.panic {
                panic!("idle work exploded");
            }
            let worked = !self.spin && self.left > 0;
            if worked {
                self.left -= 1;
            }
            if self.spin || self.hold && worked {
                while !(self.gate.load(Ordering::SeqCst) && stop()) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(self.spin || worked)
        }
    }

    type Log = Arc<std::sync::Mutex<Vec<String>>>;

    /// Starts a worker over `devices`; returns its command sender, updates and thread.
    fn idle_worker(
        devices: Vec<Box<dyn Device>>,
    ) -> (Sender<Command>, Receiver<Update>, JoinHandle<()>) {
        let (tx, rx) = mpsc::channel();
        let (utx, urx) = mpsc::channel();
        let worker = thread::spawn(move || run(devices, rx, move |u| utx.send(u).unwrap()));
        (tx, urx, worker)
    }

    /// Waits (10 s at most) until `log` has `n` entries starting with `what`.
    fn wait_for(log: &Log, what: &str, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while entries(log, what).len() < n && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(entries(log, what).len() >= n, "no {what} ×{n}: {log:?}");
    }

    fn entries(log: &Log, what: &str) -> Vec<String> {
        let log = log.lock().unwrap();
        log.iter()
            .filter(|e| e.starts_with(what))
            .cloned()
            .collect()
    }

    #[test]
    fn idle_work_takes_turns_and_each_slice_is_sent() {
        let log = Log::default();
        let (tx, updates, worker) =
            idle_worker(vec![Idler::boxed("a", 2, &log), Idler::boxed("b", 2, &log)]);
        let pushed: Vec<(String, String)> = (0..4)
            .map(|_| {
                loop {
                    match updates.recv_timeout(Duration::from_secs(5)).unwrap() {
                        Update::Pushed(d) => break (d.id, d.controls[0].kind.clone()),
                        _ => continue,
                    }
                }
            })
            .map(|(id, kind)| match kind {
                Kind::Readout(left) => (id, left),
                k => panic!("{k:?}"),
            })
            .collect();
        let want = [("a", "1"), ("b", "1"), ("a", "0"), ("b", "0")];
        assert_eq!(pushed, want.map(|(i, l)| (i.to_string(), l.to_string())));
        // each says once that it's done; then nothing until a command
        let deadline = Instant::now() + Duration::from_secs(5);
        while entries(&log, "bg").len() < 6 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        drop(tx);
        worker.join().unwrap();
        assert_eq!(
            entries(&log, "bg"),
            ["bg a", "bg b", "bg a", "bg b", "bg a", "bg b"]
        );
        assert!(
            updates.try_iter().all(|u| !matches!(u, Update::Pushed(_))),
            "nothing after the no-op calls"
        );
    }

    #[test]
    fn a_command_stops_idle_work_at_once_and_goes_first() {
        let log = Log::default();
        let mut spinner = Idler::boxed("spin", 0, &log);
        spinner.spin = true;
        let (tx, updates, worker) = idle_worker(vec![spinner]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while entries(&log, "bg").is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        tx.send(set_on("spin", "x", Value::Trigger)).unwrap();
        // the slice only ends through stop(), so this update proves it stopped mid-call
        let reply = loop {
            match updates.recv_timeout(Duration::from_secs(5)).unwrap() {
                Update::Pushed(d) => panic!("idle work was read before the command: {d:?}"),
                Update::Device(d) if d.seq == 1 => break d,
                _ => continue,
            }
        };
        assert_eq!(reply.status, Status::Ok);
        // re-armed by the command, but idle work waits for the queue to be quiet first
        thread::sleep(SAVE_AFTER / 2);
        assert_eq!(
            entries(&log, "bg").len(),
            1,
            "idle work right after a command"
        );
        let log_now = log.lock().unwrap().clone();
        assert_eq!(
            log_now[..4],
            ["read spin", "bg spin", "set:x spin", "read spin"]
        );
        // a closed queue stops a slice too: dropped in the middle of the next one, the worker
        // still ends (in milliseconds; 10 s is headroom for a loaded machine)
        wait_for(&log, "bg", 2);
        drop(tx);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !worker.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(worker.is_finished(), "a closed queue didn't stop the slice");
        worker.join().unwrap();
    }

    #[test]
    fn a_cut_slice_that_did_work_is_read_after_the_command() {
        let log = Log::default();
        let mut cut = Idler::boxed("cut", 1, &log);
        cut.hold = true;
        let (tx, updates, worker) = idle_worker(vec![cut, Idler::boxed("other", 0, &log)]);
        wait_for(&log, "bg cut", 1);
        // the command to the other device cuts the slice, which did its work and says so
        tx.send(set_on("other", "x", Value::Trigger)).unwrap();
        let mut order = Vec::new();
        while order.len() < 2 {
            match updates.recv_timeout(Duration::from_secs(10)).unwrap() {
                Update::Device(d) if d.seq == 1 => order.push(format!("reply {}", d.id)),
                Update::Pushed(d) => {
                    let Kind::Readout(left) = &d.controls[0].kind else {
                        panic!("{d:?}")
                    };
                    order.push(format!("pushed {} left {left}", d.id));
                }
                _ => {}
            }
        }
        assert_eq!(order, ["reply other", "pushed cut left 0"]);
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn the_command_that_cut_a_slice_keeps_its_place_in_the_queue() {
        let log = Log::default();
        let gate = Arc::new(AtomicBool::new(false));
        let mut spinner = Idler::boxed("spin", 0, &log);
        spinner.spin = true;
        spinner.gate = gate.clone();
        let (tx, updates, worker) = idle_worker(vec![spinner]);
        wait_for(&log, "bg spin", 1);
        // all five are queued before the slice looks: the first is the one stop() takes
        for c in [
            set_on("spin", "dpi", Value::Number(1.0)),
            set_on("spin", "dpi", Value::Number(2.0)),
            set_on("spin", "press", Value::Trigger),
            set_on("spin", "press", Value::Trigger),
            Command::Refresh,
        ] {
            tx.send(c).unwrap();
        }
        gate.store(true, Ordering::SeqCst);
        drop(tx);
        worker.join().unwrap();
        let refresh = updates.try_iter().find_map(|u| match u {
            Update::Devices(list) if list[0].seq > 0 => Some(list[0].seq),
            _ => None,
        });
        assert_eq!(refresh, Some(5), "the taken command ran first, as number 1");
    }

    #[test]
    fn idle_work_never_runs_inside_a_scene() {
        let log = Log::default();
        let (tx, updates, worker) = idle_worker(vec![
            Idler::boxed("a", 1000, &log),
            Idler::boxed("b", 1000, &log),
        ]);
        // let idle work start, so the scene arrives in the middle of it
        loop {
            if let Update::Pushed(_) = updates.recv_timeout(Duration::from_secs(5)).unwrap() {
                break;
            }
        }
        tx.send(Command::Scene(Scene::Rainbow)).unwrap();
        loop {
            if let Update::Scene { .. } = updates.recv_timeout(Duration::from_secs(5)).unwrap() {
                break;
            }
        }
        drop(tx);
        worker.join().unwrap();
        let log = log.lock().unwrap();
        let first = log.iter().position(|e| e.starts_with("set")).unwrap();
        let last = log.iter().rposition(|e| e.starts_with("set")).unwrap();
        // each device's write, then its read: nothing else in between
        assert_eq!(
            log[first..=last + 1],
            ["set:c a", "read a", "set:c b", "read b"]
        );
    }

    #[test]
    fn idle_work_that_panics_or_has_nothing_to_do_costs_nothing_later() {
        let log = Log::default();
        let mut bad = Idler::boxed("bad", 5, &log);
        bad.panic = true;
        let (tx, updates, worker) = idle_worker(vec![bad, Idler::boxed("none", 0, &log)]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while entries(&log, "bg").len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        tx.send(Command::Refresh).unwrap();
        loop {
            if let Update::Devices(_) = updates.recv_timeout(Duration::from_secs(5)).unwrap() {
                break;
            }
        }
        // past the quiet time after the refresh, so a re-armed device would have been called
        thread::sleep(SAVE_AFTER * 2);
        drop(tx);
        worker.join().unwrap();
        // the panicked driver is never called again; the idle one only asked, never read for it
        assert_eq!(
            entries(&log, "bg"),
            ["bg bad", "bg none", "bg none"].map(String::from)
        );
        assert_eq!(
            entries(&log, "read none").len(),
            2,
            "startup and the refresh only"
        );
    }

    /// A `Forgetful` with one slice of idle work (#239), the second field.
    struct IdleForgetful(Forgetful, bool);

    impl Device for IdleForgetful {
        fn id(&self) -> String {
            self.0.id()
        }
        fn name(&self) -> String {
            self.0.name()
        }
        fn kind(&self) -> DeviceKind {
            self.0.kind()
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.0.controls()
        }
        fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
            self.0.set(control, value)
        }
        fn volatile_controls(&self) -> &'static [&'static str] {
            self.0.volatile_controls()
        }
        fn take_reconnected(&mut self) -> Option<crate::model::Reconnect> {
            self.0.take_reconnected()
        }
        fn background(&mut self, _: Duration, _: &dyn Fn() -> bool) -> io::Result<bool> {
            Ok(std::mem::take(&mut self.1))
        }
    }

    #[test]
    fn a_restore_after_idle_work_skips_while_a_live_test_runs() {
        use crate::model::Reconnect::PoweredOn;
        for (live_test, want) in [(true, 0), (false, 2)] {
            let id = "test:restore-after-idle";
            save_forgetful(id);
            let writes = Arc::default();
            // the startup read is clean; the read after the idle slice sees it power on
            let device = Forgetful {
                id,
                reads: [None, Some(PoweredOn)].into(),
                reconnected: None,
                writes: Arc::clone(&writes),
                refuse: None,
                off_reads: 0,
                ok_reads: usize::MAX,
            };
            let devices: Vec<Box<dyn Device>> = vec![Box::new(IdleForgetful(device, true))];
            let (tx, rx) = mpsc::channel::<Command>();
            let (utx, updates) = mpsc::channel();
            let worker = thread::spawn(move || {
                let stop = AtomicBool::new(false);
                let send = |u| utx.send(u).unwrap();
                serve(devices, rx, send, &stop, Instant::now, || live_test);
            });
            // the restore runs right after the slice's read, before the worker looks at the queue
            loop {
                match updates.recv_timeout(Duration::from_secs(10)).unwrap() {
                    Update::Pushed(_) => break,
                    _ => continue,
                }
            }
            drop(tx);
            worker.join().unwrap();
            let writes = writes.lock().unwrap().len();
            assert_eq!(writes, want, "live test {live_test}");
            saved_keys(id);
        }
    }

    /// A device the test changes while the worker runs, and whose events it sends.
    struct Shifting {
        id: &'static str,
        now: Arc<std::sync::Mutex<Shift>>,
        events: Option<Receiver<()>>,
    }

    #[derive(Default)]
    struct Shift {
        /// Writes refused from here on.
        refuse: usize,
        gone: bool,
        /// What the next reads say.
        reconnected: VecDeque<Reconnect>,
        /// The open handle is dead, until a read.
        stale: bool,
        /// Idle slices left.
        idle: usize,
        writes: usize,
    }

    impl Device for Shifting {
        fn id(&self) -> String {
            self.id.into()
        }
        fn name(&self) -> String {
            self.id.into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Headset
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            match self.now.lock().unwrap().gone {
                true => Err(io::Error::from_raw_os_error(libc::ENODEV)),
                false => Ok(vec![Control::new("c", "Colour", Kind::Color(None))]),
            }
        }
        fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
            let mut now = self.now.lock().unwrap();
            if now.gone {
                return Err(io::Error::from_raw_os_error(libc::ENODEV));
            }
            now.writes += 1;
            if now.refuse > 0 {
                now.refuse -= 1;
                return Err(io::Error::other("refused"));
            }
            Ok(())
        }
        fn scene(&self, _: &Scene) -> ScenePlan {
            one_change()
        }
        fn volatile_controls(&self) -> &'static [&'static str] {
            &["c"]
        }
        fn take_reconnected(&mut self) -> Option<Reconnect> {
            self.now.lock().unwrap().reconnected.pop_front()
        }
        fn gone(&self) -> bool {
            std::mem::take(&mut self.now.lock().unwrap().stale)
        }
        fn watcher(&mut self) -> Option<Watcher> {
            let events = self.events.take()?;
            Some(Box::new(move || events.recv().map_err(io::Error::other)))
        }
        fn background(&mut self, _: Duration, _: &dyn Fn() -> bool) -> io::Result<bool> {
            let mut now = self.now.lock().unwrap();
            let worked = now.idle > 0;
            now.idle -= usize::from(worked);
            Ok(worked)
        }
    }

    /// A worker over one `Shifting` for each of `ids`.
    struct Shifts {
        ids: Vec<&'static str>,
        now: Vec<Arc<std::sync::Mutex<Shift>>>,
        events: Vec<Sender<()>>,
        commands: Sender<Command>,
        updates: Receiver<Update>,
        /// Seconds the restore's clock is ahead.
        ahead: Arc<std::sync::atomic::AtomicU64>,
        worker: JoinHandle<()>,
    }

    impl Shifts {
        /// With each device read, and nothing sent yet that the test hasn't seen.
        fn start(ids: &[&'static str], restore: bool) -> Self {
            let (mut now, mut events, mut devices) = (vec![], vec![], vec![]);
            for &id in ids {
                if restore {
                    save_section(id, &[("c", "color:0000ff")]);
                }
                let shift = Arc::<std::sync::Mutex<Shift>>::default();
                let (push, rx) = mpsc::channel();
                let device = Shifting {
                    id,
                    now: shift.clone(),
                    events: Some(rx),
                };
                devices.push(Box::new(device) as Box<dyn Device>);
                now.push(shift);
                events.push(push);
            }
            let (commands, rx) = mpsc::channel();
            let (tx, updates) = mpsc::channel();
            let ahead = Arc::<std::sync::atomic::AtomicU64>::default();
            let (start, offset) = (Instant::now(), ahead.clone());
            let clock = move || start + Duration::from_secs(offset.load(Ordering::SeqCst));
            let worker = thread::spawn(move || {
                let stop = AtomicBool::new(false);
                serve(devices, rx, |u| tx.send(u).unwrap(), &stop, clock, || false);
            });
            let ids = ids.to_vec();
            let all = Self {
                ids,
                now,
                events,
                commands,
                updates,
                ahead,
                worker,
            };
            assert!(matches!(all.update(), Update::Devices(_)));
            for id in &all.ids {
                assert_eq!(all.next(), (*id, false, Status::Ok));
            }
            all
        }

        fn update(&self) -> Update {
            self.updates.recv_timeout(Duration::from_secs(10)).unwrap()
        }

        /// The next device update: which device, whether it was pushed, and its status.
        fn next(&self) -> (&'static str, bool, Status) {
            loop {
                let (pushed, d) = match self.update() {
                    Update::Device(d) => (false, d),
                    Update::Pushed(d) => (true, d),
                    _ => continue,
                };
                let id = self.ids.iter().find(|id| **id == d.id).unwrap();
                return (id, pushed, d.status);
            }
        }

        /// A colour set on device `i`, and what the page then shows.
        fn set(&self, i: usize) -> Status {
            let colour = Value::Color([1, 2, 3]);
            self.commands
                .send(set_on(self.ids[i], "c", colour))
                .unwrap();
            let (id, pushed, status) = self.next();
            assert_eq!((id, pushed), (self.ids[i], false));
            status
        }

        /// An event from device `i`, and what the page then shows.
        fn push(&self, i: usize) -> Status {
            self.events[i].send(()).unwrap();
            let (id, pushed, status) = self.next();
            assert_eq!((id, pushed), (self.ids[i], true));
            status
        }

        fn end(self) {
            drop(self.commands);
            self.worker.join().unwrap();
            assert!(self.updates.try_iter().next().is_none(), "nothing left");
            for id in self.ids {
                crate::config::save_in(crate::config::SETTINGS, id, &Default::default()).unwrap();
            }
        }
    }

    fn refused() -> Status {
        Status::Error("refused".into())
    }

    /// #396
    #[test]
    fn a_failed_changes_error_outlives_what_the_app_does_by_itself() {
        let id = "test:error-stays";
        let s = Shifts::start(&[id], true);
        // the device came back during the change: the restore works, and the error stays
        {
            let mut now = s.now[0].lock().unwrap();
            (now.refuse, now.idle) = (1, 1);
            now.reconnected = [Reconnect::PoweredOn].into();
        }
        assert_eq!(s.set(0), refused());
        assert_eq!(s.next(), (id, false, refused()), "after the restore");
        assert_eq!(s.now[0].lock().unwrap().writes, 2, "it restored");
        assert_eq!(s.next(), (id, true, refused()), "after idle work");
        assert_eq!(s.push(0), refused(), "after an event");
        // a restore that comes later
        s.now[0].lock().unwrap().reconnected = [Reconnect::Diverged].into();
        s.ahead.store(20, Ordering::SeqCst);
        assert_eq!(s.push(0), refused());
        assert_eq!(s.next(), (id, false, refused()), "after a late restore");
        assert_eq!(s.now[0].lock().unwrap().writes, 3, "it restored");
        s.end();
    }

    #[test]
    fn an_error_ends_with_the_next_command_for_its_device_only() {
        let ids = ["test:error-ends", "test:error-other"];
        let s = Shifts::start(&ids, false);
        s.now[0].lock().unwrap().refuse = 1;
        assert_eq!(s.set(0), refused());
        assert_eq!(s.push(1), Status::Ok, "not on another device's page");
        assert_eq!(s.set(1), Status::Ok);
        assert_eq!(
            s.push(0),
            refused(),
            "another device's success ends nothing"
        );
        assert_eq!(s.set(0), Status::Ok);
        assert_eq!(s.push(0), Status::Ok, "over");
        // a scene that was waiting behind the failed change ends it too
        s.now[0].lock().unwrap().refuse = 1;
        let colour = Value::Color([1, 2, 3]);
        s.commands.send(set_on(ids[0], "c", colour)).unwrap();
        s.commands.send(Command::Scene(Scene::Off)).unwrap();
        assert_eq!(s.next(), (ids[0], false, refused()));
        assert_eq!(s.next(), (ids[0], false, Status::Ok));
        assert_eq!(s.next(), (ids[1], false, Status::Ok));
        assert!(matches!(s.update(), Update::Scene { .. }));
        assert_eq!(s.push(0), Status::Ok, "after a scene");
        s.end();
    }

    /// #525: refreshes can come every second, and none makes the message stay longer.
    #[test]
    fn a_refresh_ends_an_error_only_once_there_was_time_to_read_it() {
        let ids = ["test:error-refresh", "test:error-refresh-other"];
        let s = Shifts::start(&ids, false);
        let refresh = || {
            s.commands.send(Command::Refresh).unwrap();
            let Update::Devices(list) = s.update() else {
                panic!()
            };
            [0, 1].map(|i| list[i].status.clone())
        };
        s.now[0].lock().unwrap().refuse = 1;
        assert_eq!(s.set(0), refused());
        for seconds in [0, 5, 9] {
            s.ahead.store(seconds, Ordering::SeqCst);
            assert_eq!(refresh(), [refused(), Status::Ok], "after {seconds} s");
        }
        s.ahead.store(10, Ordering::SeqCst);
        assert_eq!(refresh(), [Status::Ok, Status::Ok]);
        assert_eq!(s.push(0), Status::Ok, "over");
        // a lost device shows as lost at once, and what came before is over
        s.now[0].lock().unwrap().refuse = 1;
        assert_eq!(s.set(0), refused());
        s.now[0].lock().unwrap().gone = true;
        assert_eq!(refresh(), [Status::Disconnected, Status::Ok]);
        s.now[0].lock().unwrap().gone = false;
        assert_eq!(refresh(), [Status::Ok, Status::Ok]);
        s.end();
    }

    #[test]
    fn an_error_ends_when_the_device_is_lost_or_switched_on() {
        let id = "test:error-lost";
        for restore in [true, false] {
            let s = Shifts::start(&[id], restore);
            s.now[0].lock().unwrap().refuse = 1;
            assert_eq!(s.set(0), refused());
            // off, and on again
            s.now[0].lock().unwrap().reconnected = [Reconnect::PoweredOn].into();
            assert_eq!(s.push(0), Status::Ok);
            if restore {
                assert_eq!(s.next(), (id, false, Status::Ok), "restored");
            }
            s.now[0].lock().unwrap().refuse = 1;
            assert_eq!(s.set(0), refused());
            // "Disconnected" wins, and once it's back neither is shown
            s.now[0].lock().unwrap().gone = true;
            assert_eq!(s.push(0), Status::Disconnected);
            s.now[0].lock().unwrap().gone = false;
            assert_eq!(s.push(0), Status::Ok);
            s.now[0].lock().unwrap().gone = true;
            assert_eq!(s.set(0), Status::Disconnected, "the change found it gone");
            s.now[0].lock().unwrap().gone = false;
            assert_eq!(s.push(0), Status::Ok);
            s.end();
        }
    }

    /// The read before a change (#367) sees the power-on, and the one after it something less.
    #[test]
    fn a_power_on_seen_before_a_failed_change_still_restores() {
        let id = "test:error-power-on";
        let s = Shifts::start(&[id], true);
        {
            let mut now = s.now[0].lock().unwrap();
            (now.refuse, now.stale) = (1, true);
            now.reconnected = [Reconnect::PoweredOn, Reconnect::Diverged].into();
        }
        assert_eq!(s.set(0), refused());
        assert_eq!(s.next(), (id, false, refused()));
        assert_eq!(s.now[0].lock().unwrap().writes, 2, "it restored");
        s.end();
    }

    /// Refuses its first `refuse` writes. In call `at` (0 the read at startup, 1 the first write,
    /// 2 the read after it, …) `clicks` are sent, as by a user who clicks meanwhile.
    struct Doubtful {
        refuse: usize,
        at: usize,
        clicks: Vec<Command>,
        calls: usize,
        /// The only Sender, so the worker ends after the clicks.
        tx: Option<mpsc::Sender<Command>>,
        writes: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Doubtful {
        fn called(&mut self) {
            if self.calls == self.at {
                let tx = self.tx.take().unwrap();
                self.clicks.drain(..).for_each(|c| tx.send(c).unwrap());
            }
            self.calls += 1;
        }
    }

    impl Device for Doubtful {
        fn id(&self) -> String {
            "doubtful".into()
        }
        fn name(&self) -> String {
            "Doubtful".into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Keyboard
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.called();
            Ok(vec![Control::new("apply", "Apply", Kind::Action)])
        }
        fn set(&mut self, control: &str, _: &Value) -> io::Result<()> {
            self.called();
            let mut writes = self.writes.lock().unwrap();
            writes.push(control.into());
            match writes.len() <= self.refuse {
                true => Err(io::Error::other(format!("refusal {}", writes.len()))),
                false => Ok(()),
            }
        }
    }

    /// Sends `first`, then `clicks` during call `at`: the writes that reached a device that
    /// refuses the first `refuse`, and each reply's number and refusal ("" when it worked).
    fn click(
        refuse: usize,
        first: Command,
        at: usize,
        clicks: Vec<Command>,
    ) -> (Vec<String>, Vec<(u64, String)>) {
        let (tx, rx) = mpsc::channel();
        tx.send(first).unwrap();
        let writes = Arc::default();
        let device = Doubtful {
            refuse,
            at,
            clicks,
            calls: 0,
            tx: Some(tx),
            writes: Arc::clone(&writes),
        };
        let replies = std::cell::RefCell::new(Vec::new());
        run(vec![Box::new(device)], rx, |u| match u {
            Update::Device(d) if d.seq > 0 => replies.borrow_mut().push((
                d.seq,
                match d.status {
                    Status::Ok => String::new(),
                    Status::Error(e) => e,
                    s => panic!("{s:?}"),
                },
            )),
            _ => {}
        });
        (writes.lock().unwrap().clone(), replies.into_inner())
    }

    fn replies(all: &[(u64, &str)]) -> Vec<(u64, String)> {
        all.iter().map(|(n, e)| (*n, e.to_string())).collect()
    }

    /// Its reads report what `finds` says, by number from 1; `away` are the reads without the
    /// device, the ones after its handle died with read `dies`.
    #[derive(Default)]
    struct Changing {
        reads: usize,
        finds: Vec<(usize, Changed)>,
        dies: usize,
        away: std::ops::Range<usize>,
        found: Option<Changed>,
        sent: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Device for Changing {
        fn id(&self) -> String {
            "changing".into()
        }
        fn name(&self) -> String {
            self.id()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Mouse
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.reads += 1;
            let found = self.finds.iter().find(|f| f.0 == self.reads);
            self.found = found.map(|f| f.1).or(self.found);
            match self.away.contains(&self.reads) {
                true => Err(io::ErrorKind::NotFound.into()),
                false => Ok(vec![Control::new("c", "C", Kind::Toggle(None))]),
            }
        }
        fn gone(&self) -> bool {
            self.reads == self.dies || self.away.contains(&self.reads)
        }
        fn tells_changes(&self) -> bool {
            true
        }
        fn take_changed(&mut self) -> Option<Changed> {
            self.found.take()
        }
        fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
            let what = match value {
                Value::KeyValue(i, _) => i.to_string(),
                _ => control.into(),
            };
            self.sent.lock().unwrap().push(what);
            Ok(())
        }
        fn scene(&self, _: &Scene) -> ScenePlan {
            one_change()
        }
    }

    /// What reached `device`, and each answer: its number, its error and its version.
    fn changing(
        device: Changing,
        commands: Vec<Command>,
    ) -> (Vec<String>, Vec<(u64, String, u64)>) {
        let sent = Arc::clone(&device.sent);
        let (tx, rx) = mpsc::channel();
        commands.into_iter().for_each(|c| tx.send(c).unwrap());
        drop(tx);
        let answers = std::cell::RefCell::new(Vec::new());
        run(vec![Box::new(device)], rx, |u| {
            let d = match u {
                Update::Device(d) if d.seq > 0 => d,
                Update::Devices(mut all) if all[0].seq > 0 => all.remove(0),
                _ => return,
            };
            let error = match d.status {
                Status::Ok => String::new(),
                Status::Refused(e) | Status::Error(e) => e,
                s => format!("{s:?}"),
            };
            answers.borrow_mut().push((d.seq, error, d.version));
        });
        let sent = sent.lock().unwrap().clone();
        (sent, answers.into_inner())
    }

    fn sent_at(seen: u64, control: &str, value: Value) -> Command {
        Command::Set {
            device: "changing".into(),
            control: control.into(),
            value,
            seen,
        }
    }

    /// #454: read 1 is the start's, read 2 the Refresh's.
    #[test]
    fn what_waited_behind_a_change_its_page_never_showed_is_refused() {
        let press = |seen, c| sent_at(seen, c, Value::Trigger);
        let commands = || {
            vec![
                Command::Refresh,
                press(0, "save"),
                sent_at(0, "slider", Value::Number(1.0)),
                press(0, "discard"),
                Command::Scene(Scene::Off),
                // made on the new page, but before the refusal was shown (#379)
                press(1, "save"),
                press(1, "apply"),
            ]
        };
        let run = |found| {
            let finds = vec![(2, found)];
            changing(
                Changing {
                    finds,
                    ..Default::default()
                },
                commands(),
            )
        };
        let answers = |errors: [&str; 7]| -> Vec<_> {
            let numbered = (1..).zip(errors);
            numbered.map(|(n, e)| (n, e.to_string(), 1)).collect()
        };
        // Discard replaces nothing on the device, and a scene is for whatever is connected
        let (sent, got) = run(Changed::Contents);
        assert_eq!(sent, ["slider", "discard", "c", "apply"]);
        let no = CONTENTS;
        assert_eq!(got, answers(["", no, "", "", "", no, ""]));
        let (sent, got) = run(Changed::OtherDevice);
        assert_eq!(sent, ["c", "apply"]);
        let no = OTHER_DEVICE;
        assert_eq!(got, answers(["", no, no, no, "", no, ""]));
    }

    /// "Apply to selected keys" sends one command per key, all from the same page.
    #[test]
    fn a_batch_runs_until_something_else_changes_the_device() {
        let batch = || (0..81).map(|i| sent_at(0, "keys", Value::KeyValue(i, 1.0)));
        let (sent, _) = changing(Changing::default(), batch().collect());
        assert_eq!(sent.len(), 81);
        // found by the read after the 5th
        let finds = vec![(6, Changed::Contents)];
        let device = Changing {
            finds,
            ..Default::default()
        };
        let (sent, answers) = changing(device, batch().collect());
        assert_eq!(sent, ["0", "1", "2", "3", "4"]);
        assert_eq!(answers.iter().filter(|a| a.1 == CONTENTS).count(), 76);
    }

    #[test]
    fn a_command_after_a_replug_waits_for_the_read_that_says_what_is_there() {
        let save = || sent_at(0, "save", Value::Trigger);
        let run = |finds: Vec<_>, away| {
            let device = Changing {
                finds,
                dies: 1,
                away,
                ..Default::default()
            };
            changing(device, vec![save()])
        };
        // the same device, unchanged: a Save works at once
        assert_eq!(
            run(vec![], 0..0),
            (vec!["save".into()], vec![(1, "".into(), 0)])
        );
        let (sent, answers) = run(vec![(2, Changed::OtherDevice)], 0..0);
        assert_eq!((sent.len(), &*answers[0].1), (0, OTHER_DEVICE));
        // not back, or back only for the read after it: nothing is sent
        let (sent, answers) = run(vec![], 2..9);
        assert_eq!((sent.len(), &*answers[0].1), (0, "Disconnected"));
        let (sent, answers) = run(vec![(3, Changed::OtherDevice)], 2..3);
        assert_eq!((sent.len(), &*answers[0].1), (0, BACK));
    }

    /// The page keeps the old controls then, and with them the old version.
    #[test]
    fn a_failed_read_doesnt_count_as_shown() {
        let device = Changing {
            finds: vec![(2, Changed::OtherDevice)],
            away: 2..3,
            ..Default::default()
        };
        let press = |seen, c| sent_at(seen, c, Value::Trigger);
        let commands = vec![Command::Refresh, press(0, "save"), press(1, "apply")];
        let (sent, answers) = changing(device, commands);
        assert_eq!(sent, ["apply"]);
        let versions: Vec<_> = answers.iter().map(|a| a.2).collect();
        assert_eq!(versions, [0, 1, 1]);
        assert_eq!(answers[1].1, OTHER_DEVICE);
    }

    /// #379: in the first write, in the read after it, and already waiting before it.
    #[test]
    fn a_second_click_made_before_the_refusal_gets_the_same_answer() {
        let apply = || set_on("doubtful", "apply", Value::Trigger);
        for at in [0, 1, 2] {
            let (writes, answers) = click(1, apply(), at, vec![apply(), apply()]);
            assert_eq!(writes, ["apply"], "clicked in call {at}");
            let same = [(1, "refusal 1"), (2, "refusal 1"), (3, "refusal 1")];
            assert_eq!(answers, replies(&same), "each click is answered");
        }
        // other commands run, in their order, and don't make the click a new one
        let edit = set_on("doubtful", "key", Value::LedColor(1, [1; 3]));
        let other = set_on("doubtful", "discard", Value::Trigger);
        let (writes, answers) = click(1, apply(), 1, vec![edit, other, apply()]);
        assert_eq!(writes, ["apply", "key", "discard"]);
        let want = [(1, "refusal 1"), (2, ""), (3, ""), (4, "refusal 1")];
        assert_eq!(answers, replies(&want));
    }

    #[test]
    fn a_click_after_the_refusal_or_after_a_success_runs() {
        let apply = || set_on("doubtful", "apply", Value::Trigger);
        let edit = || set_on("doubtful", "key", Value::LedColor(1, [1; 3]));
        let discard = || set_on("doubtful", "discard", Value::Trigger);
        // clicked during the second command, so after the first one's refusal was sent; when
        // that one is a refused press, the click joins the same batch
        for (second, name, refuse) in [(edit(), "key", 1), (discard(), "discard", 2)] {
            let (tx, rx) = mpsc::channel();
            let writes = Arc::default();
            let device = Doubtful {
                refuse,
                at: 3,
                clicks: vec![apply()],
                calls: 0,
                tx: Some(tx.clone()),
                writes: Arc::clone(&writes),
            };
            for c in [apply(), second] {
                tx.send(c).unwrap();
            }
            drop(tx);
            run(vec![Box::new(device)], rx, |_| {});
            assert_eq!(*writes.lock().unwrap(), ["apply", name, "apply"]);
        }
        // nothing was refused: two presses stay two
        let (writes, _) = click(0, apply(), 1, vec![apply()]);
        assert_eq!(writes, ["apply", "apply"]);
    }

    /// A slider's or a switch's later value is what the user wants now, refused before or not.
    #[test]
    fn a_value_sent_after_a_refused_one_still_runs() {
        let value = |v| set_on("doubtful", "dpi", Value::Number(v));
        let (writes, answers) = click(1, value(1.0), 1, vec![value(1.0)]);
        assert_eq!(writes, ["dpi", "dpi"]);
        assert_eq!(answers, replies(&[(1, "refusal 1"), (2, "")]));
    }
}

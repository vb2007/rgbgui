//! End-to-end: the real UI and worker on the mock backend, headless through Slint's testing
//! backend. Tests find elements by `accessible-id` and drive them through accessibility actions:
//! `device:<device>` (sidebar), `status:<device>` (banner), `reading:<device>` (the page's
//! reading status), `no-devices` (the empty window's text), `<device>/<control>` (control),
//! `<device>/<control>/<index|count|fill>` (key, LED, button row, LED count, "Fill all").
//!
//! The platform can only be set once per process, so each part of the test is a process of its
//! own: they run side by side, each with its own mock devices and settings folder. A part starts
//! from a new window and relies on no other part.

use crate::{AppWindow, Backend, Control, ControlKind, Device};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use slint::platform::PointerEventButton;
use slint::{Color, ComponentHandle, Model, ModelRc, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

#[test]
fn controls_and_macros() {
    part("controls_and_macros", controls_and_macros_steps());
}

#[test]
fn recording_and_refusals() {
    part("recording_and_refusals", recording_and_refusals_steps());
}

#[test]
fn popups_mouse_and_closing() {
    part("popups_mouse_and_closing", popups_mouse_and_closing_steps());
}

#[test]
fn uploads_and_large_font() {
    part("uploads_and_large_font", uploads_and_large_font_steps());
}

#[test]
fn scenes_and_scrolling() {
    part("scenes_and_scrolling", scenes_and_scrolling_steps());
}

#[test]
fn cursor_and_sliders() {
    part("cursor_and_sliders", cursor_and_sliders_steps());
}

/// Runs the steps of the test `name` in a new process of this test program.
fn part(name: &str, steps: impl Future<Output = ()> + 'static) {
    const CHILD: &str = "RGBGUI_E2E_PART";
    const RAN: &str = "every step of this part ran";
    if std::env::var_os(CHILD).is_none() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([&format!("e2e::{name}"), "--exact", "--nocapture"])
            .env(CHILD, name)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        // a name that no test has would run nothing, and succeed
        assert!(
            child.status.success() && said.contains(RAN),
            "{}\n{said}\n{}",
            child.status,
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    i_slint_backend_testing::init_integration_test_with_system_time();
    let done = Rc::new(Cell::new(false));
    let end = done.clone();
    slint::spawn_local(async move {
        steps.await;
        end.set(true);
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop().unwrap();
    // The testing backend stops a scenario that hides its last window at the next await and
    // still returns: only this says every step ran.
    assert!(done.get(), "the scenario stopped before its end");
    println!("{RAN}");
}

/// The window with its worker, before the worker's first list.
fn open() -> (AppWindow, crate::glue::Connection) {
    let ui = AppWindow::new().unwrap();
    // Kept for the whole scenario: dropping it closes the command channel.
    let connection = crate::glue::connect(&ui);
    // no 30 s refresh: it would also bring back what some waits below check comes back by
    // itself (the screen after its cooldown), and such a wait must pass only through that path
    connection.stop_refresh();
    ui.show().unwrap();
    // Tall enough that every control row is laid out and instantiated.
    ui.window()
        .set_size(slint::LogicalSize::new(1400.0, 6000.0));
    (ui, connection)
}

/// The window with everything read, and settings other than the mocks' own: a step that waits for
/// a value has to change it first, and the page has more on it.
async fn open_changed() -> (AppWindow, crate::glue::Connection) {
    let (ui, connection) = open();
    all_read(&ui).await;
    for (device, changes) in [
        (
            "mock:mouse",
            &[
                ("dpi", "3200"),
                ("rate", "500 Hz"),
                ("buttons/5", "Disabled"),
            ][..],
        ),
        (
            "mock:keyboard",
            &[
                ("keys/0", "#010203"),
                ("actuation/0", "1.2"),
                ("key-mode/0", "Rapid trigger"),
                ("layer1/2", "Vol -"),
                ("layer1/4", "Vol -"),
                ("layer1/5", "L Ctrl + C"),
                ("layer1/6", "Vol +"),
                ("layer1/7", "L Shift + Z"),
                ("mode", "Wave"),
            ],
        ),
    ] {
        select(&ui, device).await;
        for (id, to) in changes {
            set(&ui, &format!("{device}/{id}"), to);
        }
        barrier(&ui).await;
        for (id, to) in changes {
            assert_eq!(value(&ui, &format!("{device}/{id}")), *to, "{device}/{id}");
        }
    }
    // a fourth step in Macro 1
    ui.global::<Backend>()
        .invoke_macro_open("mock:keyboard".into(), "macros".into(), 0);
    press(&ui, "mock:keyboard/macros/add");
    by_label(&ui, "Save Macro 1 to the device").invoke_accessible_default_action();
    barrier(&ui).await;
    assert!(!ui.global::<Backend>().get_macro_edit().dirty);
    (ui, connection)
}

async fn all_read(ui: &AppWindow) {
    until("mock devices, read", || {
        let all = devices(ui);
        all.len() == 5 && all.iter().all(|d| !d.reading)
    })
    .await;
}

async fn controls_and_macros_steps() {
    let (ui, connection) = open();
    // Until the worker's first list arrives the window is looking, not empty (#226): its
    // updates only land once this test awaits.
    let empty = find(&ui, "no-devices").expect("the empty window's text");
    assert_eq!(
        empty.accessible_label().as_deref(),
        Some("Looking for devices…")
    );
    // Every mock device appears in the sidebar, read (not only listed), and the one without
    // access shows its banner.
    all_read(&ui).await;
    for id in [
        "mock:keyboard",
        "mock:mouse",
        "mock:motherboard",
        "mock:ram",
        "mock:sound",
    ] {
        assert!(
            find(&ui, &format!("device:{id}")).is_some(),
            "sidebar entry for {id}"
        );
    }
    // A damaged settings file is told, readable whole and to a screen reader, until dismissed
    // (#357). Its element is there before, so the change is announced.
    assert_eq!(element(&ui, "file-notice").size().height, 0.0);
    let one = rgbgui::config::Settings::from([("a".to_string(), "1".to_string())]);
    let damaged = rgbgui::config::file_path("damaged.conf").unwrap();
    // before the first write: every file below is in the same directory, never the user's
    assert!(damaged.starts_with(std::env::temp_dir()));
    rgbgui::config::save_in("damaged.conf", "test", &one).unwrap();
    std::fs::write(&damaged, "[test]\na").unwrap();
    rgbgui::config::load_in("damaged.conf", "test");
    connection.sender()(rgbgui::worker::Command::Refresh);
    until("the notice", || find(&ui, "file-notice/dismiss").is_some()).await;
    let told = element(&ui, "file-notice").accessible_label().unwrap();
    assert!(
        told.contains("damaged.conf is damaged") && told.ends_with(damaged.to_str().unwrap()),
        "{told}"
    );
    // many files scroll, so Dismiss stays inside a 440 px window
    let short = element(&ui, "file-notice").size().height;
    let backend = ui.global::<Backend>();
    backend.set_file_notice([told.as_str(); 40].join("\n\n").into());
    let dismiss = element(&ui, "file-notice/dismiss");
    let end = dismiss.absolute_position().y + dismiss.size().height;
    let tall = element(&ui, "file-notice").size().height;
    assert!(short < tall && end < 300.0, "{short} {tall} {end}");
    sleep(PAUSE).await; // the window has shown it, and the pause for its coming is over
    press(&ui, "file-notice/dismiss");
    // the page moves up: a second click there presses nothing for half a second (#436)
    let nkro = || control(&ui, "mock:keyboard", "nkro").on;
    let on = nkro();
    until("no notice", || find(&ui, "file-notice/dismiss").is_none()).await;
    let at = middle(&element(&ui, "mock:keyboard/nkro"));
    mouse(&ui, at, true);
    mouse(&ui, at, false);
    sleep(PAUSE).await; // the device's reply would be here by now
    assert_eq!(nkro(), on, "a click right after Dismiss switched it");
    mouse(&ui, at, true);
    mouse(&ui, at, false);
    until("a click after the pause", || nkro() != on).await;
    sleep(PAUSE).await; // the switch follows the reply
    barrier(&ui).await;
    assert_eq!(element(&ui, "file-notice").accessible_label().unwrap(), "");
    select(&ui, "mock:ram").await;
    // read: its page no longer says it's reading
    let status = find(&ui, "reading:mock:ram").expect("the page's reading status");
    assert_eq!(status.accessible_label().unwrap_or_default(), "");
    let banner = find(&ui, "status:mock:ram").expect("permission banner");
    let text = banner
        .accessible_value()
        .or(banner.accessible_label())
        .unwrap_or_default();
    // the banner capitalises the driver's message
    assert!(text.contains("Permission denied"), "banner says {text}");
    // it says what to do, whether the rules are missing or not active yet (#502)
    assert!(
        text.contains("reboot") && text.contains("Device permissions"),
        "banner says {text}"
    );
    let empty = "This device has no controls to show.";
    assert_eq!(
        ElementHandle::find_by_accessible_label(&ui, empty).count(),
        0
    );

    // A drop-down shows every option (#232): the mock keyboard's Effect has 11, past the 6
    // Fluent's own list showed. (Its Effect also shows or hides Colour and Speed: Static hides
    // Speed, Wave hides Colour, Off hides both, the rest show both.)
    select(&ui, "mock:keyboard").await;
    a_value_moves_no_other_row(&ui);
    let effects = [
        "Static",
        "Breathing",
        "Wave",
        "Off",
        "Ripple",
        "Reactive",
        "Spectrum",
        "Rain",
        "Starlight",
        "Snake",
        "Flash",
    ];
    let mode = || element(&ui, "mock:keyboard/mode");
    let mode_is = |i: i32| {
        controls(&ui, "mock:keyboard")
            .iter()
            .any(|c| c.id == "mode" && c.index == i)
    };
    let name = mode().accessible_label().unwrap_or_default();
    let open_list = || {
        ElementHandle::find_by_accessible_label(&ui, &name)
            .find(|e| e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::List))
    };
    let inside = |e: &ElementHandle, list: &ElementHandle| {
        let (p, s) = (e.absolute_position(), e.size());
        let (lp, ls) = (list.absolute_position(), list.size());
        p.y >= lp.y - 0.5 && p.y + s.height <= lp.y + ls.height + 0.5
    };
    let keys = |k: slint::platform::Key| char::from(k).to_string();
    let opened = || mode().accessible_expanded() == Some(true);
    let closed = || mode().accessible_expanded() == Some(false);
    set(&ui, "mock:keyboard/mode", "Ripple");
    until("Ripple", || mode_is(4)).await;
    // whole pixels (#278), so what follows it in a row stays on the pixel grid
    assert_eq!(mode().size().width.fract(), 0.0, "{:?}", mode().size());
    // a click opens the whole list: every row lies inside it
    mode().single_click(PointerEventButton::Left).await;
    until("opened by a click", opened).await;
    let list = open_list().expect("the list a click opened");
    for o in effects {
        assert!(
            inside(&list_item(&ui, o), &list),
            "{o} shows without scrolling"
        );
    }
    // screen readers get which row is highlighted: selectable, and selected
    let ripple = list_item(&ui, "Ripple");
    assert_eq!(ripple.accessible_item_selectable(), Some(true));
    assert_eq!(ripple.accessible_item_selected(), Some(true));
    assert_eq!(
        list_item(&ui, "Flash").accessible_item_selected(),
        Some(false)
    );
    // Escape closes it and the focus is back on the box
    key(&ui, "\u{1b}");
    until("closed by Escape", closed).await;
    // a click on the box closes an open list, and it stays closed
    mode().single_click(PointerEventButton::Left).await;
    until("opened again", opened).await;
    mode().single_click(PointerEventButton::Left).await;
    until("closed by a click", closed).await;
    sleep(std::time::Duration::from_millis(100)).await;
    assert!(closed(), "and stays closed");
    // Enter, Space, Up and Down open our list from the box and change nothing (#419): a step
    // would be stored in the device. Escape closes it
    let (up, down) = (
        keys(slint::platform::Key::UpArrow),
        keys(slint::platform::Key::DownArrow),
    );
    for open_key in ["\n", " ", &up, &down] {
        key(&ui, open_key);
        until("opened by a key", opened).await;
        assert!(open_list().is_some(), "our list, not Fluent's");
        key(&ui, "\u{1b}");
        until("closed by Escape", closed).await;
        assert!(mode_is(4), "changed by {open_key:?}");
    }
    // the accessible expand action opens it too; picked by keyboard (End, Up, Enter), the box
    // shows it, the list closes, and the focus is back on the box
    mode().invoke_accessible_expand_action();
    until("opened by the expand action", opened).await;
    key(&ui, &keys(slint::platform::Key::End));
    key(&ui, &keys(slint::platform::Key::UpArrow));
    key(&ui, "\n");
    until("Snake picked", || {
        mode().accessible_value().as_deref() == Some("Snake") && closed()
    })
    .await;
    until("the device has it", || mode_is(9)).await;
    key(&ui, &keys(slint::platform::Key::DownArrow));
    until("Down after a pick", opened).await;
    key(&ui, "\u{1b}");
    until("closed by Escape", closed).await;
    // A pick that shows other controls keeps the focus on Effect (#272): Static to Snake by
    // keyboard adds Speed, and Down then still opens Effect
    set(&ui, "mock:keyboard/mode", "Static");
    until("Static", || mode_is(0)).await;
    mode().single_click(PointerEventButton::Left).await;
    until("open on Static", opened).await;
    key(&ui, &keys(slint::platform::Key::End));
    key(&ui, &keys(slint::platform::Key::UpArrow));
    key(&ui, "\n");
    until("Snake, with Speed shown", || {
        mode_is(9)
            && controls(&ui, "mock:keyboard")
                .iter()
                .any(|c| c.id == "speed")
    })
    .await;
    key(&ui, &keys(slint::platform::Key::DownArrow));
    until("Down still on Effect", opened).await;
    key(&ui, "\u{1b}");
    until("closed by Escape", closed).await;
    // a change of the controls shown while the list is open keeps the box and its list,
    // which still picks: Flash brings Colour back
    mode().single_click(PointerEventButton::Left).await;
    until("open before the change", opened).await;
    set(&ui, "mock:keyboard/mode", "Wave");
    until("Wave, Colour gone", || {
        mode_is(2)
            && !controls(&ui, "mock:keyboard")
                .iter()
                .any(|c| c.id == "color")
    })
    .await;
    assert!(opened(), "the box and its list stay");
    key(&ui, &keys(slint::platform::Key::End));
    key(&ui, "\n");
    until("Flash picked from the kept list", || {
        mode_is(10) && closed()
    })
    .await;
    // a box that goes while its list is open (another device's page) leaves no list behind
    mode().single_click(PointerEventButton::Left).await;
    until("open before leaving", opened).await;
    press(&ui, "device:mock:mouse");
    until("no list left over", || open_list().is_none()).await;
    select(&ui, "mock:keyboard").await;
    set(&ui, "mock:keyboard/mode", "Snake");
    until("back on Snake", || mode_is(9)).await;
    // near the window's bottom it opens above the box: a press just above the box lands on a
    // list row and picks it (window coordinates; a popup's elements measure from the popup).
    // With Static, the first option, the list shows from the top, so that row isn't Static.
    set(&ui, "mock:keyboard/mode", "Static");
    until("Static", || mode_is(0)).await;
    let (pos, height) = (mode().absolute_position(), mode().size().height);
    let low = pos.y + height + 40.0;
    ui.window().set_size(slint::LogicalSize::new(1400.0, low));
    until("the drop-downs know the low window", || {
        ui.global::<crate::DropDowns>().get_window_height() == low
    })
    .await;
    mode().invoke_accessible_expand_action();
    until("open above", opened).await;
    let above = slint::LogicalPosition::new(pos.x + 20.0, pos.y - 6.0);
    for event in [
        slint::platform::WindowEvent::PointerPressed {
            position: above,
            button: PointerEventButton::Left,
        },
        slint::platform::WindowEvent::PointerReleased {
            position: above,
            button: PointerEventButton::Left,
        },
    ] {
        ui.window().dispatch_event(event);
    }
    until("a row above the box picked", || {
        closed() && mode().accessible_value().is_some_and(|v| v != "Static")
    })
    .await;
    set(&ui, "mock:keyboard/mode", "Snake");
    until("back on Snake", || mode_is(9)).await;
    // in a short window the list fits the room and scrolls, the pick in view; Home scrolls to
    // the top, and Escape closes it without a change
    ui.window().set_size(slint::LogicalSize::new(1400.0, 300.0));
    until("the drop-downs know the short window", || {
        ui.global::<crate::DropDowns>().get_window_height() == 300.0
    })
    .await;
    mode().invoke_accessible_expand_action();
    until("open in the short window", opened).await;
    let list = open_list().expect("the open list");
    // a list view makes only the rows in view, so measure one that is
    let row = list_item(&ui, "Snake").size().height;
    let full = row * effects.len() as f32;
    // the room on the side it opened, at least 3 rows, as FitComboBox works it out
    let (pos, height) = (mode().absolute_position(), mode().size().height);
    let room = (300.0 - pos.y - height - 8.0)
        .max(pos.y - 8.0)
        .max(3.0 * row + 2.0);
    assert!(list.size().height < full, "it scrolls: {:?}", list.size());
    assert!(
        list.size().height <= room + 0.5,
        "it fits the room {room}: {:?}",
        list.size()
    );
    assert!(
        inside(&list_item(&ui, "Snake"), &list),
        "the pick is in view"
    );
    key(&ui, &keys(slint::platform::Key::Home));
    until("scrolled to the top", || {
        ElementHandle::find_by_accessible_label(&ui, "Static")
            .filter(|e| {
                e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::ListItem)
            })
            .any(|e| inside(&e, &list))
    })
    .await;
    key(&ui, "\u{1b}");
    until("closed", closed).await;
    assert_eq!(mode().accessible_value().as_deref(), Some("Snake"));
    ui.window()
        .set_size(slint::LogicalSize::new(1400.0, 6000.0));
    set(&ui, "mock:keyboard/mode", "Static");
    until("back to Static", || mode_is(0)).await;

    // The mouse wheel over a drop-down scrolls the page and never changes it, focused or not
    // (#296). Another page and back takes the focus off it first.
    select(&ui, "mock:mouse").await;
    select(&ui, "mock:keyboard").await;
    ui.window().set_size(slint::LogicalSize::new(1400.0, 700.0));
    until("the drop-downs know the scrolling window", || {
        ui.global::<crate::DropDowns>().get_window_height() == 700.0
    })
    .await;
    wheel_over(&ui, "mock:keyboard/mode").await;
    // a pick leaves the focus on it
    mode().single_click(PointerEventButton::Left).await;
    until("open for a pick", opened).await;
    key(&ui, &keys(slint::platform::Key::DownArrow));
    key(&ui, "\n");
    until("Breathing picked", || closed() && mode_is(1)).await;
    wheel_over(&ui, "mock:keyboard/mode").await;
    // still focused: Down opens it
    key(&ui, &keys(slint::platform::Key::DownArrow));
    until("Down opens it", opened).await;
    key(&ui, "\u{1b}");
    until("closed by Escape", closed).await;
    assert!(mode_is(1));
    ui.window()
        .set_size(slint::LogicalSize::new(1400.0, 6000.0));
    set(&ui, "mock:keyboard/mode", "Static");
    until("Static again", || mode_is(0)).await;

    // Every control of every device renders, whatever its kind.
    let mut kinds = Vec::new();
    for id in ["mock:keyboard", "mock:mouse", "mock:motherboard"] {
        select(&ui, id).await;
        for c in controls(&ui, id) {
            assert!(
                renders(&ui, &format!("{id}/{}", c.id)),
                "{id}/{} ({:?}) renders",
                c.id,
                c.kind
            );
            kinds.push(c.kind);
        }
    }
    for kind in [
        ControlKind::Color,
        ControlKind::Choice,
        ControlKind::Slider,
        ControlKind::Toggle,
        ControlKind::Action,
        ControlKind::Readout,
        ControlKind::PerKey,
        ControlKind::Strip,
        ControlKind::PerKeyValue,
        ControlKind::KeyMap,
        ControlKind::Picture,
        ControlKind::Animation,
        ControlKind::Macros,
        ControlKind::KeyGrid,
    ] {
        assert!(kinds.contains(&kind), "mock covers {kind:?}");
    }

    // Each change goes UI → worker → mock device and comes back as the device's new state.
    select(&ui, "mock:mouse").await;
    // A readout is named by its label, not only by the value it shows.
    let battery = element(&ui, "mock:mouse/battery");
    assert_eq!(
        battery.accessible_label().unwrap_or_default(),
        "Battery: 85 %"
    );
    set(&ui, "mock:mouse/dpi", "3200");
    until("dpi 3200", || {
        control(&ui, "mock:mouse", "dpi").value == 3200.0
    })
    .await;
    set(&ui, "mock:mouse/rate", "500 Hz");
    until("rate 500 Hz", || {
        control(&ui, "mock:mouse", "rate").index == 2
    })
    .await;
    set(&ui, "mock:mouse/color", "#ff8000");
    until("logo colour", || {
        control(&ui, "mock:mouse", "color").color == Color::from_rgb_u8(255, 128, 0)
    })
    .await;
    // The restore switch (#82): turning it on saves that colour once the queue is idle.
    press(&ui, "mock:mouse/rgbgui:restore");
    until("restore on", || {
        control(&ui, "mock:mouse", "rgbgui:restore").on
    })
    .await;
    // demo mode keeps its settings in a private directory, never the user's
    let settings = rgbgui::config::file_path(rgbgui::config::SETTINGS).unwrap();
    until("settings saved", || {
        std::fs::read_to_string(&settings)
            .is_ok_and(|s| s.contains("[mock:mouse]\ncolor=color:ff8000\nrgbgui:restore=on\n"))
    })
    .await;
    set(&ui, "mock:mouse/buttons/5", "Disabled");
    until("button set", || {
        value(&ui, "mock:mouse/buttons/5") == "Disabled"
    })
    .await;

    // A control's help and why it's off reach screen readers on the control itself, whatever
    // its kind, and the page shows the help under the row (#295).
    for (device, id) in [
        ("mock:mouse", "dpi"),
        ("mock:mouse", "rate"),
        ("mock:mouse", "color"),
        ("mock:mouse", "rgbgui:restore"),
        ("mock:mouse", "battery"),
        ("mock:keyboard", "save"),
        ("mock:motherboard", "enabled"), // a switch that reads unknown
    ] {
        select(&ui, device).await;
        let rows = devices(&ui)
            .into_iter()
            .find(|d| d.id == device)
            .unwrap()
            .controls;
        let i = rows.iter().position(|c| c.id == id).unwrap();
        let before = rows.row_data(i).unwrap();
        rows.set_row_data(
            i,
            Control {
                disabled: true,
                unavailable: "the test says so".into(),
                help: format!("Help for {id}.").into(),
                ..before.clone()
            },
        );
        let e = element(&ui, &format!("{device}/{id}"));
        let name = e.accessible_label().unwrap_or_default();
        // a readout can't be off: it's named by its label and value
        assert!(
            name.contains("(unavailable: the test says so)") || before.kind == ControlKind::Readout,
            "{id} is named {name}"
        );
        let help = format!("Help for {id}.");
        let described = e.accessible_description().unwrap_or_default();
        assert!(described.ends_with(&help), "{id}: {described}");
        assert_eq!(
            ElementHandle::find_by_accessible_label(&ui, &help).count(),
            1,
            "{id}: the page shows its help once"
        );
        rows.set_row_data(i, before);
    }

    select(&ui, "mock:keyboard").await;
    press(&ui, "mock:keyboard/nkro");
    until("nkro off", || !control(&ui, "mock:keyboard", "nkro").on).await;
    // Per-key colours are write-only: unknown until set.
    assert_eq!(value(&ui, "mock:keyboard/keys/0"), "unknown");
    set(&ui, "mock:keyboard/keys/0", "#010203");
    until("key colour", || {
        control(&ui, "mock:keyboard", "keys")
            .keys
            .row_data(0)
            .unwrap()
            .color
            == Color::from_rgb_u8(1, 2, 3)
    })
    .await;
    // Per-key values: a number snapped to the step by the device model, and a per-key mode
    // by option text.
    // The per-key slider sends a bare number, since AT-SPI drops non-numeric values; the unit
    // is its description.
    let slider = by_label(&ui, "Actuation point for selected keys");
    let shown = slider.accessible_value().unwrap_or_default();
    assert!(
        shown.parse::<f32>().is_ok(),
        "per-key slider value {shown:?}"
    );
    assert_eq!(slider.accessible_description().unwrap_or_default(), "mm");
    // reached with Tab from the control before it, it takes the arrow keys
    slider.single_click(PointerEventButton::Left).await;
    let clicked = slider.accessible_value();
    for k in [
        slint::platform::Key::Backtab,
        slint::platform::Key::Tab,
        slint::platform::Key::RightArrow,
    ] {
        key(&ui, &slint::SharedString::from(k));
    }
    assert_ne!(slider.accessible_value(), clicked);
    set(&ui, "mock:keyboard/actuation/0", "1.24");
    until("actuation 1.2 mm", || {
        let key = control(&ui, "mock:keyboard", "actuation")
            .keys
            .row_data(0)
            .unwrap();
        key.known
            && (key.value - 1.2).abs() < 1e-4
            && value(&ui, "mock:keyboard/actuation/0") == "1.2"
    })
    .await;
    assert_eq!(value(&ui, "mock:keyboard/key-mode/0"), "unknown");
    set(&ui, "mock:keyboard/key-mode/0", "Rapid trigger");
    until("key mode", || {
        element(&ui, "mock:keyboard/key-mode/0")
            .accessible_value()
            .is_some_and(|v| v == "Rapid trigger")
    })
    .await;
    // A mode change brings that mode's parameters: Wave has a speed and no colour.
    set(&ui, "mock:keyboard/mode", "Wave");
    until("wave parameters", || {
        find(&ui, "mock:keyboard/speed").is_some()
    })
    .await;
    assert!(find(&ui, "mock:keyboard/color").is_none());
    // Presses are never merged: the first save is slow, so the next two queue up together.
    for _ in 0..3 {
        press(&ui, "mock:keyboard/save");
    }
    until("three saves", || {
        control(&ui, "mock:keyboard", "presses").text == "3"
    })
    .await;
    // An action that can't be undone asks first (#190). A click on Cancel, Return (Cancel has
    // the focus) and Escape each close it and send nothing; Confirm sends exactly one trigger.
    // Presses are never merged, and the barrier waits out anything sent before it, so the
    // counts are exact.
    let asking = || find(&ui, "mock:keyboard/reset/confirm").is_some();
    let presses = || control(&ui, "mock:keyboard", "presses").text.to_string();
    for close in [None, Some("\n"), Some("\u{1b}")] {
        press(&ui, "mock:keyboard/reset");
        assert!(asking(), "no confirmation");
        assert_eq!(
            find(&ui, "mock:keyboard/reset/cancel")
                .and_then(|e| e.accessible_description())
                .as_deref(),
            Some(
                "Factory reset? Every setting on the keyboard goes back to its default. \
                 This can't be undone."
            ),
        );
        match close {
            None => press(&ui, "mock:keyboard/reset/cancel"),
            Some(k) => key(&ui, k),
        }
        assert!(!asking(), "{close:?} left it open");
    }
    barrier(&ui).await;
    assert_eq!(presses(), "3", "a cancelled reset was sent");
    // Keys and assistive tech confirm at once, with no wait.
    press(&ui, "mock:keyboard/reset");
    press(&ui, "mock:keyboard/reset/confirm");
    assert!(!asking(), "an immediate confirm left it open");
    // until it has run the button says so, and doesn't ask again (#766)
    let says = || element(&ui, "mock:keyboard/reset").accessible_description();
    assert_eq!(says().as_deref(), Some("Working…"));
    press(&ui, "mock:keyboard/reset");
    assert!(!asking(), "it asks again while it works");
    barrier(&ui).await;
    assert_ne!(says().as_deref(), Some("Working…"));
    assert_eq!(presses(), "4", "an immediate confirm sent no reset");
    sleep(PAUSE).await; // the question has just been answered (#1118)
    // The popup opens over its button, so a quick second click (of a double-click) may land
    // on Confirm: the pointer does nothing there until 500 ms have passed.
    element(&ui, "mock:keyboard/reset")
        .single_click(PointerEventButton::Left)
        .await;
    assert!(asking(), "no confirmation from a click");
    element(&ui, "mock:keyboard/reset/confirm")
        .single_click(PointerEventButton::Left)
        .await;
    assert!(asking(), "a click right after opening closed it");
    barrier(&ui).await;
    assert_eq!(presses(), "4", "a click right after opening confirmed");
    sleep(Duration::from_millis(500)).await;
    element(&ui, "mock:keyboard/reset/confirm")
        .single_click(PointerEventButton::Left)
        .await;
    assert!(!asking(), "confirm left it open");
    barrier(&ui).await;
    assert_eq!(presses(), "5", "one confirm, one reset");
    // It opens unarmed every time, not only the first (#237).
    element(&ui, "mock:keyboard/reset")
        .single_click(PointerEventButton::Left)
        .await;
    element(&ui, "mock:keyboard/reset/confirm")
        .single_click(PointerEventButton::Left)
        .await;
    assert!(asking(), "a reopened popup took a click at once");
    key(&ui, "\u{1b}");
    assert!(!asking(), "Escape left the reopened popup open");
    barrier(&ui).await;
    assert_eq!(presses(), "5", "a click right after reopening confirmed");

    // Key map: select two keys, pick an action, Apply; exactly those keys change. A save in
    // front (100 ms on the mock) keeps the writes queued, so the keys show as pending first.
    let action = |pos: usize| {
        control(&ui, "mock:keyboard", "layer1")
            .keys
            .row_data(pos)
            .unwrap()
            .text
            .to_string()
    };
    let pending = |pos: usize| {
        element(&ui, &format!("mock:keyboard/layer1/{pos}"))
            .accessible_description()
            .is_some_and(|d| d.ends_with(", change being written"))
    };
    let before: Vec<String> = (0..6).map(action).collect();
    press(&ui, "mock:keyboard/layer1/2");
    press(&ui, "mock:keyboard/layer1/4");
    by_label(&ui, "Vol -").invoke_accessible_default_action();
    press(&ui, "mock:keyboard/save");
    by_label(
        &ui,
        "Apply the picked action to the keys selected in Layer 1",
    )
    .invoke_accessible_default_action();
    assert!(
        pending(2) && pending(4),
        "the applied keys show as pending at once"
    );
    assert!(!pending(3), "a key not applied isn't pending");
    until("two keys set and settled", || {
        action(2) == "Vol -" && action(4) == "Vol -" && !pending(2) && !pending(4)
    })
    .await;
    let applied = || ui.global::<Backend>().get_applied();
    assert_eq!(applied(), "Layer 1: applied to 2 keys");
    for pos in [0, 1, 3, 5] {
        assert_eq!(action(pos), before[pos], "key {pos} changed");
    }
    // A key set by text: a chord.
    set(&ui, "mock:keyboard/layer1/5", "L Ctrl + C");
    until("chord on key 5", || {
        value(&ui, "mock:keyboard/layer1/5") == "L Ctrl + C"
    })
    .await;
    // A key set by text shows as pending while it waits behind a save.
    press(&ui, "mock:keyboard/save");
    set(&ui, "mock:keyboard/layer1/6", "Vol +");
    assert!(pending(6), "a set-value write shows as pending at once");
    until("key 6 set and settled", || {
        action(6) == "Vol +" && !pending(6)
    })
    .await;
    // A chord built in the picker: search, Add key up to the mock's limit of 3, Remove last,
    // Apply. Only the selected key changes.
    let pick_key = |query: &str, name: &str| {
        set_by_label(&ui, "Search Layer 1 keys", query);
        list_item(&ui, name).invoke_accessible_default_action();
        by_label(&ui, "Add the picked key to the Layer 1 key combination")
            .invoke_accessible_default_action();
    };
    let before: Vec<String> = (0..9).map(action).collect();
    by_label(&ui, "Clear the key selection for Layer 1").invoke_accessible_default_action();
    press(&ui, "mock:keyboard/layer1/7");
    by_label(&ui, "A key combination").invoke_accessible_default_action();
    by_label(&ui, "1 key selected, the combination is empty"); // there's no action to pick (#1057)
    // the line above the list may be out of sight, so what it says is spoken from elsewhere (#1091)
    let heard = |line: &'static str| {
        let backend = ui.global::<Backend>();
        until(line, move || backend.get_applied() == line)
    };
    heard("No keys yet: pick a key and add it (up to 3).").await;
    pick_key("l shift", "L Shift");
    heard("L Shift").await;
    // a key that's in it can't be added again, nor any key once it's full (#906)
    let add_off = |why: &str| {
        let add = by_label(&ui, "Add the picked key to the Layer 1 key combination");
        assert_eq!(add.accessible_enabled(), Some(false), "{why}");
        assert_eq!(add.accessible_description().as_deref(), Some(why));
    };
    add_off("L Shift is in the combination already");
    // the focus stays in the search field, so its description says the pick (#632)
    let said = || {
        let field = by_label(&ui, "Search Layer 1 keys");
        field.accessible_description().unwrap_or_default()
    };
    assert_eq!(said(), "L Shift");
    set_by_label(&ui, "Search Layer 1 keys", "no such key");
    until("No match said", || said() == "No match").await;
    pick_key("z", "Z");
    pick_key("x", "X");
    add_off("The combination is full");
    by_label(&ui, "L Shift + Z + X (full)");
    by_label(&ui, "Remove the last key from the Layer 1 key combination")
        .invoke_accessible_default_action();
    heard("L Shift + Z").await;
    by_label(
        &ui,
        "Apply the picked action to the keys selected in Layer 1",
    )
    .invoke_accessible_default_action();
    until("chord on key 7", || {
        value(&ui, "mock:keyboard/layer1/7") == "L Shift + Z" && !pending(7)
    })
    .await;
    for pos in (0..9).filter(|&p| p != 7) {
        assert_eq!(action(pos), before[pos], "key {pos} changed");
    }
    // a new search and a switch of the kind drop the pick, so it can't be added or applied
    // unseen: the list can still have it, but further down (#418, #438)
    let add = || by_label(&ui, "Add the picked key to the Layer 1 key combination");
    assert_eq!(add().accessible_enabled(), Some(true), "X is picked");
    set_by_label(&ui, "Search Layer 1 keys", "l shift");
    until("X dropped", || add().accessible_enabled() == Some(false)).await;
    by_label(&ui, "An action").invoke_accessible_default_action();
    let apply = || {
        by_label(
            &ui,
            "Apply the picked action to the keys selected in Layer 1",
        )
    };
    for query in ["vol", ""] {
        list_item(&ui, "Vol -").invoke_accessible_default_action();
        assert_eq!(apply().accessible_enabled(), Some(true), "picked");
        set_by_label(&ui, "Search Layer 1 actions", query);
        until("Vol - dropped by a search", || {
            apply().accessible_enabled() == Some(false)
        })
        .await;
    }
    // a key isn't an action: the list says where keys are (#781)
    let hint = "No match. Keys and media keys are under \"A key combination\".";
    set_by_label(&ui, "Search Layer 1 actions", "f13");
    until("the hint", || {
        let search = by_label(&ui, "Search Layer 1 actions");
        search.accessible_description().as_deref() == Some(hint)
    })
    .await;
    assert!(
        ElementHandle::find_by_accessible_label(&ui, hint)
            .next()
            .is_some()
    );
    set_by_label(&ui, "Search Layer 1 actions", "");
    until("the whole list", || {
        ElementHandle::find_by_accessible_label(&ui, hint)
            .next()
            .is_none()
    })
    .await;
    let search = by_label(&ui, "Search Layer 1 actions");
    search.single_click(PointerEventButton::Left).await;
    // Enter takes the first match of a search, and nothing before one: an action without a name,
    // which isn't listed, or a space is none (#1081)
    let nameless = control(&ui, "mock:keyboard", "layer1").options;
    assert!(nameless.iter().any(|o| o.is_empty()));
    for (typed, picks) in [("", false), (" ", false), ("v", true)] {
        set_by_label(&ui, "Search Layer 1 actions", "");
        for text in [typed, "\n"].into_iter().filter(|t| !t.is_empty()) {
            key(&ui, text);
        }
        sleep(Duration::from_millis(50)).await;
        assert_eq!(apply().accessible_enabled(), Some(picks), "{typed:?}");
    }
    set_by_label(&ui, "Search Layer 1 actions", "");
    // in a low window the list comes into view with the keys that change it (#875)
    let tall = ui.window().size();
    for typed in ["v", "\u{f701}"] {
        ui.window().set_size(slint::LogicalSize::new(1400.0, 440.0));
        sleep(PAUSE).await;
        let search = by_label(&ui, "Search Layer 1 actions");
        let place = search.absolute_position().y + search.size().height;
        assert!(
            place > 380.0,
            "at the lower edge, or this shows nothing: {place}"
        );
        key(&ui, typed);
        sleep(Duration::from_millis(50)).await;
        let list = by_label(&ui, "Layer 1 actions");
        let end = list.absolute_position().y + list.size().height;
        assert!(end <= 440.0, "after {typed:?} the list ends at {end}");
        ui.window().set_size(tall);
        sleep(PAUSE).await;
    }
    set_by_label(&ui, "Search Layer 1 actions", "");
    list_item(&ui, "Vol -").invoke_accessible_default_action();
    by_label(&ui, "A key combination").invoke_accessible_default_action();
    by_label(&ui, "An action").invoke_accessible_default_action();
    until("Vol - dropped by the switch", || {
        apply().accessible_enabled() == Some(false)
    })
    .await;

    // The mock refuses to remap Fn. In a batch of Fn and Menu after it, Menu's success
    // doesn't hide Fn's refusal: the banner keeps it while the batch runs.
    let keys = control(&ui, "mock:keyboard", "layer1").keys.row_count();
    let (fn_key, menu) = (keys - 3, keys - 2);
    let fn_before = action(fn_key);
    by_label(&ui, "Clear the key selection for Layer 1").invoke_accessible_default_action();
    press(&ui, &format!("mock:keyboard/layer1/{fn_key}"));
    press(&ui, &format!("mock:keyboard/layer1/{menu}"));
    by_label(&ui, "Vol -").invoke_accessible_default_action();
    by_label(
        &ui,
        "Apply the picked action to the keys selected in Layer 1",
    )
    .invoke_accessible_default_action();
    until("Menu set", || action(menu) == "Vol -" && !pending(menu)).await;
    let kb = devices(&ui)
        .into_iter()
        .find(|d| d.id == "mock:keyboard")
        .unwrap();
    assert_eq!(
        kb.state,
        crate::DeviceState::Refused,
        "Fn's refusal left the banner"
    );
    assert!(kb.message.contains("Fn"), "banner says {}", kb.message);
    // The banner says so to screen readers too; the sidebar's item stays as it was (#511).
    let label = |id| element(&ui, id).accessible_label().unwrap();
    let banner = label("status:mock:keyboard");
    assert_eq!(banner, format!("Partly changed: {}", kb.message));
    let item = element(&ui, "device:mock:keyboard").accessible_description();
    assert_eq!(item.unwrap(), "Ready, mock:keyboard");
    assert_eq!(action(fn_key), fn_before);
    // Fn alone, refused again: the banner stays as it is, so it's said (#1147)
    press(&ui, &format!("mock:keyboard/layer1/{menu}"));
    let message = || {
        let all = devices(&ui);
        let keyboard = all.iter().find(|d| d.id == "mock:keyboard").unwrap();
        keyboard.message.clone()
    };
    apply().invoke_accessible_default_action();
    until("Fn's own refusal", || {
        message().contains("Fn") && !message().contains("changes made")
    })
    .await;
    apply().invoke_accessible_default_action();
    until("the refusal again, said", || {
        ui.global::<Backend>().get_applied() == format!("Not changed: {}", message())
    })
    .await;

    // A layer that isn't loaded can't be changed, also not with keys selected before (#469).
    // They stay selected, and the page and screen readers say why.
    let selected = || {
        let keys = control(&ui, "mock:keyboard", "layer1").keys;
        keys.iter().map(|k| k.selected).collect::<Vec<_>>()
    };
    press(&ui, "mock:keyboard/layer1/3");
    let (chosen, before) = (selected(), (0..keys).map(action).collect::<Vec<_>>());
    assert!(chosen[3]);
    layer_off(&ui, true);
    press(&ui, "mock:keyboard/layer1/2");
    ui.global::<Backend>().invoke_apply_action(
        "mock:keyboard".into(),
        "layer1".into(),
        4,
        slint::ModelRc::default(),
    );
    set(&ui, "mock:keyboard/layer1/2", "Vol +");
    let why = "Unavailable: key layers are still loading";
    let described = element(&ui, "mock:keyboard/layer1/2").accessible_description();
    assert!(described.unwrap().ends_with(why));
    let list = ElementHandle::find_by_accessible_label(&ui, "Layer 1")
        .find(|e| e.accessible_role() == Some(AccessibleRole::List));
    assert_eq!(list.unwrap().accessible_description().as_deref(), Some(why));
    let shown = ElementHandle::find_by_accessible_label(&ui, why).count();
    assert_eq!(shown, 1, "the page says it once, under the keys");
    let all = by_label(&ui, "Select all keys for Layer 1");
    assert_eq!(all.accessible_enabled(), Some(false));
    barrier(&ui).await;
    assert_eq!((0..keys).map(action).collect::<Vec<_>>(), before);
    layer_off(&ui, false);
    assert_eq!(selected(), chosen);

    // Macros: open slot 1, add a step (the default kind, a key press), save; the device's
    // reply brings the new summary and the editor starts again from what the device holds.
    let summary = || {
        control(&ui, "mock:keyboard", "macros")
            .slots
            .row_data(0)
            .unwrap()
            .to_string()
    };
    assert!(summary().contains("3 steps"), "{}", summary());
    // #749: the list of slots changes, as when the macros load: still none is picked
    let slot_box = || by_label(&ui, "Macros slot").accessible_description();
    assert_eq!(slot_box().as_deref(), Some("none picked"));
    let read = control(&ui, "mock:keyboard", "macros");
    let loading = Control {
        slots: slint::ModelRc::from(["Macro 1 — not read", "Macro 2 — empty"].map(Into::into)),
        ..read.clone()
    };
    for c in [loading, read] {
        replace(&ui, "mock:keyboard", c);
        sleep(Duration::from_millis(100)).await;
        assert_eq!(slot_box().as_deref(), Some("none picked"));
    }
    ui.global::<Backend>()
        .invoke_macro_open("mock:keyboard".into(), "macros".into(), 0);
    by_label(&ui, "Add a step to Macro 1").invoke_accessible_default_action();
    assert!(ui.global::<Backend>().get_macro_edit().dirty);
    by_label(&ui, "Save Macro 1 to the device").invoke_accessible_default_action();
    until("macro saved", || {
        let e = ui.global::<Backend>().get_macro_edit();
        summary().contains("4 steps") && !e.dirty && !e.saving
    })
    .await;
    // #276: the closed Slot box shows the saved summary too, not the one from before the save
    until("the Slot box showing the saved summary", || {
        by_label(&ui, "Macros slot")
            .accessible_value()
            .is_some_and(|v| v == summary())
    })
    .await;
    sleep(PAUSE).await; // the reply took the message box away, and the page moved
    // A click on a key in a step's list takes that key, though the popup closes at once.
    by_label(&ui, "Macro 1 step 1 key").invoke_accessible_default_action();
    // the list item, not the "B" keycap's text
    ElementHandle::find_by_accessible_label(&ui, "B")
        .find(|e| e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::ListItem))
        .expect("no list item B")
        .single_click(PointerEventButton::Left)
        .await;
    let steps = ui.global::<Backend>().get_macro_edit().steps;
    assert_eq!(
        steps.row_data(0).unwrap().usage,
        0x0007_0005,
        "the click lost the pick"
    );
    by_label(&ui, "Discard the changes to Macro 1").invoke_accessible_default_action();
    let e = ui.global::<Backend>().get_macro_edit();
    assert!(!e.dirty, "Discard kept the edits");
    assert_eq!(
        e.steps.row_data(0).unwrap().usage,
        0x0007_0004,
        "Discard kept the pick"
    );
    // Emptying a macro a key is bound to asks first, and Keep, which has the focus, says
    // why (#237).
    for _ in 0..e.steps.row_count() {
        by_label(&ui, "Delete Macro 1 step 1").invoke_accessible_default_action();
    }
    assert_eq!(ui.global::<Backend>().get_macro_edit().steps.row_count(), 0);
    press(&ui, "mock:keyboard/macros/save");
    assert_eq!(
        find(&ui, "mock:keyboard/macros/keep")
            .and_then(|e| e.accessible_description())
            .as_deref(),
        Some("Macro 1 is bound to a key or button. Saving it empty leaves that key doing nothing."),
    );
    press(&ui, "mock:keyboard/macros/keep");
    assert!(
        find(&ui, "mock:keyboard/macros/keep").is_none(),
        "Keep left it open"
    );
    // it opens over Save, so the second click of a double click neither closes nor answers it
    let save = middle(&element(&ui, "mock:keyboard/macros/save"));
    for down in [true, false, true, false] {
        mouse(&ui, save, down);
    }
    sleep(Duration::from_millis(50)).await;
    assert!(
        find(&ui, "mock:keyboard/macros/keep").is_some(),
        "a double click on Save closed the question"
    );
    assert_eq!(ui.global::<Backend>().get_macro_edit().steps.row_count(), 0);
    assert!(ui.global::<Backend>().get_macro_edit().dirty, "saved");
    key(&ui, "\u{1b}");
    assert!(
        find(&ui, "mock:keyboard/macros/keep").is_none(),
        "Escape left it open"
    );
    by_label(&ui, "Discard the changes to Macro 1").invoke_accessible_default_action();
    assert!(!ui.global::<Backend>().get_macro_edit().dirty);

    // #245: a step's kind drop-down shows that step's kind after a move and the periodic
    // refresh, which used to hand every row a new step-kind list.
    ui.global::<Backend>()
        .invoke_macro_open("mock:keyboard".into(), "macros".into(), 0);
    let kind_of = |n: usize| {
        by_label(&ui, &format!("Macro 1 step {n} kind"))
            .accessible_value()
            .unwrap_or_default()
            .to_string()
    };
    assert_eq!((kind_of(1), kind_of(2)), ("Key".into(), "Delay".into()));
    by_label(&ui, "Move Macro 1 step 2 up").invoke_accessible_default_action();
    assert_eq!((kind_of(1), kind_of(2)), ("Delay".into(), "Key".into()));
    connection.sender()(rgbgui::worker::Command::Refresh);
    barrier(&ui).await; // the refresh's reply has landed
    by_label(&ui, "Move Macro 1 step 2 up").invoke_accessible_default_action();
    // the rows follow once the event loop has run their change handlers
    until("each kind drop-down showing its own step's kind", || {
        (kind_of(1), kind_of(2)) == ("Key".into(), "Delay".into())
    })
    .await;
    by_label(&ui, "Discard the changes to Macro 1").invoke_accessible_default_action();

    // The Press/Release box follows its step after a pick too (#251 review): a pick replaced
    // its binding, so a move or Discard left it showing the other step's direction, and a
    // save could store a key-up before its key-down.
    let dir_of = |n: usize| {
        by_label(&ui, &format!("Macro 1 step {n} press or release"))
            .accessible_value()
            .unwrap_or_default()
            .to_string()
    };
    let pick = |n: usize, item: &'static str| {
        let ui = &ui;
        async move {
            by_label(ui, &format!("Macro 1 step {n} press or release"))
                .single_click(PointerEventButton::Left)
                .await;
            ElementHandle::find_by_accessible_label(ui, item)
                .find(|e| {
                    e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::ListItem)
                })
                .expect("no list item")
                .single_click(PointerEventButton::Left)
                .await;
        }
    };
    // Macro 1 is a down, delay, a up, and the key added above (a press).
    assert_eq!((dir_of(3), dir_of(4)), ("Release".into(), "Press".into()));
    pick(3, "Press").await;
    pick(4, "Release").await;
    assert_eq!((dir_of(3), dir_of(4)), ("Press".into(), "Release".into()));
    by_label(&ui, "Move Macro 1 step 4 up").invoke_accessible_default_action();
    let steps = ui.global::<Backend>().get_macro_edit().steps;
    assert_eq!(
        (
            steps.row_data(2).unwrap().down,
            steps.row_data(3).unwrap().down
        ),
        (false, true)
    );
    until(
        "each Press/Release box showing its own step after a move",
        || (dir_of(3), dir_of(4)) == ("Release".into(), "Press".into()),
    )
    .await;
    pick(3, "Press").await;
    by_label(&ui, "Discard the changes to Macro 1").invoke_accessible_default_action();
    until(
        "each Press/Release box showing the device's step after Discard",
        || (dir_of(3), dir_of(4)) == ("Release".into(), "Press".into()),
    )
    .await;

    number_boxes(&ui).await;
    // only the click meant for the pause after a move fell into it: the one after Dismiss
    assert_eq!(ui.get_ignored_presses(), 1, "presses lost in the pause");
}

async fn recording_and_refusals_steps() {
    let (ui, connection) = open_changed().await;
    recording(&ui, &connection).await;
    macro_keyboard(&ui).await;

    // A write-only controller: everything reads "unknown" until the user sets it, and one
    // write never makes up values for the others.
    select(&ui, "mock:motherboard").await;
    let unknown = [
        "mock:motherboard/chipset",
        "mock:motherboard/effect",
        "mock:motherboard/speed",
        "mock:motherboard/enabled",
        "mock:motherboard/fan",
        "mock:motherboard/dled1/0",
    ];
    for id in unknown {
        assert!(reads_unknown(&ui, id), "{id} at start");
    }
    // The element that takes focus carries the name: the ComboBox itself, and the unknown
    // Switch as a button (a role-none wrapper would be announced as an unnamed object).
    for (id, widget, role, label) in [
        (
            "mock:motherboard/effect",
            "ComboBox",
            AccessibleRole::Combobox,
            "Effect",
        ),
        (
            "mock:motherboard/enabled",
            "Switch",
            AccessibleRole::Button,
            "Lighting on",
        ),
    ] {
        let e = element(&ui, id);
        // the widget itself, not a wrapper around it, so it is what takes focus
        assert_eq!(e.type_name().as_deref(), Some(widget), "{id}");
        assert_eq!(e.accessible_role(), Some(role), "{id}");
        assert_eq!(e.accessible_label().unwrap_or_default(), label, "{id}");
    }
    // Activating an unknown switch always turns it on, never toggles: twice while the write
    // waits behind a slow save still ends on (two writes coalesce to the last).
    assert!(reads_unknown(&ui, "mock:motherboard/aux"));
    press(&ui, "mock:motherboard/save");
    press(&ui, "mock:motherboard/aux");
    press(&ui, "mock:motherboard/aux");
    until("aux known", || {
        value(&ui, "mock:motherboard/aux") != "unknown"
    })
    .await;
    assert!(
        control(&ui, "mock:motherboard", "aux").on,
        "the second activate turned it off"
    );
    set(&ui, "mock:motherboard/chipset", "#123456");
    until("chipset known", || {
        value(&ui, "mock:motherboard/chipset") == "#123456"
    })
    .await;
    for id in &unknown[1..] {
        assert!(reads_unknown(&ui, id), "{id} after another write");
    }
    set(&ui, "mock:motherboard/effect", "Pulse");
    until("effect known", || {
        value(&ui, "mock:motherboard/effect") == "Pulse"
    })
    .await;
    // AT-SPI drops string values, so a choice also says itself in the description.
    assert_eq!(
        element(&ui, "mock:motherboard/effect")
            .accessible_description()
            .unwrap_or_default(),
        "Pulse"
    );
    // The mock's long fourth Effect option makes the drop-down (FitComboBox) wider than its
    // 200 px floor.
    let width = element(&ui, "mock:motherboard/effect").size().width;
    assert!(
        width > 200.0,
        "the drop-down is {width} px, no wider than its floor"
    );
    set(&ui, "mock:motherboard/speed", "5");
    // the device's reply, not the slider's own state: known and 5 in the model
    until("speed known", || {
        let c = control(&ui, "mock:motherboard", "speed");
        !c.unknown && c.value == 5.0 && value(&ui, "mock:motherboard/speed") == "5"
    })
    .await;
    // Focus after turning on an unknown switch by keyboard. Clicking the LED count field
    // focuses it; Shift+Tab steps back to the switches above it (fan, then lighting).
    let back: slint::SharedString = slint::platform::Key::Backtab.into();
    let tab: slint::SharedString = slint::platform::Key::Tab.into();
    let count = element(&ui, "mock:motherboard/dled1/count");
    // Positive case: Space turns the unknown fan switch on, and the known switch that replaces
    // it takes focus, so the next Space flips it back off.
    count.single_click(PointerEventButton::Left).await;
    key(&ui, &back);
    key(&ui, " ");
    until("fan on", || control(&ui, "mock:motherboard", "fan").on).await;
    assert_ne!(value(&ui, "mock:motherboard/fan"), "unknown");
    key(&ui, " ");
    until("fan off again", || {
        !control(&ui, "mock:motherboard", "fan").on
    })
    .await;
    // Negative case: the user tabs away before the reply arrives (two slow saves are queued
    // ahead of it). The known switch must not take focus back, so a later Space can't flip it.
    press(&ui, "mock:motherboard/save");
    press(&ui, "mock:motherboard/save");
    count.single_click(PointerEventButton::Left).await;
    key(&ui, &back);
    key(&ui, &back);
    key(&ui, " ");
    key(&ui, &tab);
    assert_eq!(
        value(&ui, "mock:motherboard/enabled"),
        "unknown",
        "the reply must still be pending"
    );
    until("lighting on", || {
        control(&ui, "mock:motherboard", "enabled").on
    })
    .await;
    key(&ui, " ");
    // a round-trip barrier: the worker answers in order, so a stray flip would land first
    set(&ui, "mock:motherboard/dled1/count", "40");
    until("barrier", || {
        control(&ui, "mock:motherboard", "dled1").colors.row_count() == 40
    })
    .await;
    // an action without a Status line, and two quick steps of the count, are said once (#1104)
    let heard = || ui.global::<Backend>().get_applied();
    press(&ui, "mock:motherboard/save");
    until("the action's end, said", || {
        heard() == "Save to device: done"
    })
    .await;
    for _ in 0..2 {
        by_label(&ui, "D_LED1: increase LED count by 1").invoke_accessible_default_action();
        assert_eq!(heard(), "Save to device: done", "not for each step");
    }
    until("the count, said", || heard() == "LED count: 42").await;
    set(&ui, "mock:motherboard/dled1/count", "40");
    until("40 again, said", || heard() == "LED count: 40").await;
    assert!(
        control(&ui, "mock:motherboard", "enabled").on,
        "Space after Tab flipped the switch"
    );
    set(&ui, "mock:motherboard/dled1/39", "#00ff00");
    until("last LED green", || {
        control(&ui, "mock:motherboard", "dled1")
            .colors
            .row_data(39)
            == Some(Color::from_rgb_u8(0, 255, 0))
    })
    .await;
    // LEDs added by a longer strip start unknown.
    assert_eq!(value(&ui, "mock:motherboard/dled1/38"), "unknown");

    // The real pointer and keyboard paths, not accessibility set-value: each one runs its own
    // glue handler, checked on the device-reported model.
    // fill-leds: "Fill all" paints every LED with the strip's brush (red by default)
    press(&ui, "mock:motherboard/dled1/fill");
    until("strip filled", || {
        let colors = control(&ui, "mock:motherboard", "dled1").colors;
        colors.row_count() == 40 && colors.iter().all(|c| c == rgb(255, 0, 0))
    })
    .await;
    let heard = || ui.global::<Backend>().get_applied();
    assert_eq!(heard(), "D_LED1: filled 40 LEDs");
    // each strip keeps its own brush, also over a page change (#740); this page has only one
    // strip, so a second one is shown until the device's next update
    let all = devices(&ui);
    let board = all.iter().find(|d| d.id == "mock:motherboard").unwrap();
    let rows = board.controls.as_any().downcast_ref::<VecModel<Control>>();
    rows.unwrap().push(Control {
        id: "dled2".into(),
        spoken: "D_LED2".into(),
        ..control(&ui, "mock:motherboard", "dled1")
    });
    let brush = |strip: &str| by_label(&ui, &format!("{strip} brush colour"));
    for (strip, preset) in [("D_LED1", "Preset blue"), ("D_LED2", "Preset green")] {
        brush(strip).invoke_accessible_default_action();
        by_label(&ui, preset).invoke_accessible_default_action();
        crate::glue::close_popups(&ui);
        let name = preset.trim_start_matches("Preset ");
        until("the preset said", || heard() == format!("{name} picked")).await;
    }
    let shown = |strip: &str| brush(strip).accessible_value().unwrap();
    assert_eq!([shown("D_LED1"), shown("D_LED2")], ["#0000ff", "#00ff00"]);
    // a screen reader can set it too, and a text that is no colour changes nothing
    for text in ["#123456", "red"] {
        brush("D_LED2").set_accessible_value(text);
        assert_eq!(shown("D_LED2"), "#123456");
    }
    select(&ui, "mock:keyboard").await;
    select(&ui, "mock:motherboard").await;
    assert_eq!(shown("D_LED1"), "#0000ff", "after another page");
    by_label(&ui, "Fill all D_LED1");
    press(&ui, "mock:motherboard/dled1/fill");
    until("filled with the strip's own brush", || {
        let colors = control(&ui, "mock:motherboard", "dled1").colors;
        colors.iter().all(|c| c == rgb(0, 0, 255))
    })
    .await;
    select(&ui, "mock:keyboard").await;
    // the brush outlasts its page (#652)
    let backend = ui.global::<Backend>();
    let brush = backend.get_key_brush();
    let label = control(&ui, "mock:keyboard", "keys").spoken + " brush colour";
    by_label(&ui, &label).set_accessible_value("#ff00ff");
    // a value picked for selected keys doesn't, so the selection goes with it
    let picked = || {
        let keys = control(&ui, "mock:keyboard", "actuation").keys;
        keys.iter().any(|k| k.selected)
    };
    press(&ui, "mock:keyboard/actuation/2");
    assert!(picked());
    select(&ui, "mock:motherboard").await;
    select(&ui, "mock:keyboard").await;
    assert!(!picked(), "selected keys without the value picked for them");
    press(&ui, "mock:keyboard/keys/1");
    until("key painted with the brush from before", || {
        control(&ui, "mock:keyboard", "keys")
            .keys
            .row_data(1)
            .unwrap()
            .color
            == rgb(255, 0, 255)
    })
    .await;
    backend.set_key_brush(brush);
    // set-led-color: a key's default action paints it with the keyboard's brush (#00c8ff)
    press(&ui, "mock:keyboard/keys/1");
    until("key painted", || {
        control(&ui, "mock:keyboard", "keys")
            .keys
            .row_data(1)
            .unwrap()
            .color
            == rgb(0, 0xc8, 0xff)
    })
    .await;
    // the key also changes locally at once; a later reply from the device replaces every row
    // with what the device reports, so only a real write keeps the colour
    roundtrip(&ui, "mock:keyboard", "brightness", "40").await;
    assert_eq!(
        control(&ui, "mock:keyboard", "keys")
            .keys
            .row_data(1)
            .unwrap()
            .color,
        rgb(0, 0xc8, 0xff)
    );
    // both buttons tell a screen reader what they did (#997)
    let modes = control(&ui, "mock:keyboard", "key-mode").keys.row_count();
    for (button, line) in [
        (
            "Select all keys for Key mode",
            format!("{modes} keys selected"),
        ),
        (
            "Clear the key selection for Key mode",
            "No keys selected".into(),
        ),
    ] {
        by_label(&ui, button).invoke_accessible_default_action();
        let heard = || ui.global::<Backend>().get_applied();
        until(button, || heard() == line.as_str()).await;
    }
    // nothing to apply to: the button is off, and the line under it says why (#502)
    let apply = || by_label(&ui, "Apply Key mode to selected keys").accessible_enabled();
    let says = |line: &str| ElementHandle::find_by_accessible_label(&ui, line).count();
    let none = says("No keys selected");
    assert_eq!((apply(), says("1 key selected")), (Some(false), 0));
    // set-selected-keys: select a key-mode key, then "Apply" writes the staged option (Normal)
    press(&ui, "mock:keyboard/key-mode/2");
    assert_eq!((apply(), says("1 key selected")), (Some(true), 1));
    assert_eq!(says("No keys selected"), none - 1);
    press(&ui, "mock:keyboard/save"); // slow, so the key waits behind it
    by_label(&ui, "Apply Key mode to selected keys").invoke_accessible_default_action();
    let waits = element(&ui, "mock:keyboard/key-mode/2").accessible_description();
    assert!(waits.is_some_and(|d| d.ends_with(", change being written")));
    until("key mode applied", || {
        let key = control(&ui, "mock:keyboard", "key-mode")
            .keys
            .row_data(2)
            .unwrap();
        key.known && key.value == 0.0 && value(&ui, "mock:keyboard/key-mode/2") == "Normal"
    })
    .await;
    // one value for several keys is one batch: the mock refuses Fn's key mode, and the next
    // key's success doesn't hide that refusal from the banner
    let modes = control(&ui, "mock:keyboard", "key-mode").keys;
    let fn_led = fn_key(&ui);
    let after = modes
        .iter()
        .map(|k| k.led)
        .filter(|l| *l > fn_led)
        .min()
        .unwrap();
    press(&ui, &format!("mock:keyboard/key-mode/{fn_led}"));
    press(&ui, &format!("mock:keyboard/key-mode/{after}"));
    by_label(&ui, "Apply Key mode to selected keys").invoke_accessible_default_action();
    until("the key after Fn applied", || {
        value(&ui, &format!("mock:keyboard/key-mode/{after}")) == "Normal"
    })
    .await;
    let title = || find(&ui, "status:mock:keyboard").and_then(|e| e.accessible_label());
    until("Partly changed", || {
        title().is_some_and(|t| t.starts_with("Partly changed: "))
    })
    .await;
    let kb = devices(&ui)
        .into_iter()
        .find(|d| d.id == "mock:keyboard")
        .unwrap();
    assert_eq!(
        kb.state,
        crate::DeviceState::Refused,
        "Fn's refusal left the banner"
    );
    assert!(
        kb.message.contains("Fn's key mode"),
        "banner says {}",
        kb.message
    );
    refusal_keeps_focus(&ui, fn_led).await;
    // only the second click on a key's row, meant for it
    assert_eq!(ui.get_ignored_presses(), 1, "presses lost in the pause");
}

async fn popups_mouse_and_closing_steps() {
    let (ui, connection) = open_changed().await;
    let fn_led = fn_key(&ui);
    let says = |line: &str| ElementHandle::find_by_accessible_label(&ui, line).count();
    // A scene that fails rebuilds all rows of the page. A popup open meanwhile closes with its row,
    // and the focus it gives back must not be in another row: Slint would read the list of rows
    // while changing it, and panic (#435). So each takes the focus before it opens.
    ui.global::<Backend>()
        .invoke_macro_open("mock:keyboard".into(), "macros".into(), 0);
    const FIELD: &str = "Animation file path";
    let popups = [
        ("mock:keyboard/reset", "Confirm: Factory reset"),
        ("mock:keyboard/color", "Preset red"),
        (
            "mock:keyboard/macros/step/0/key",
            "Search Macro 1 step 1 keys",
        ),
        ("mock:keyboard/macros/save", "Keep the macro"),
        (
            "mock:keyboard/animation/upload",
            "Upload and replace the animation",
        ),
        // a Slint text field's own menu
        (FIELD, "Select All"),
    ];
    let keyboard_state = || {
        let all = devices(&ui);
        all.iter().find(|d| d.id == "mock:keyboard").unwrap().state
    };
    // the colour shows in Static, among others
    let effect = value(&ui, "mock:keyboard/mode");
    set(&ui, "mock:keyboard/mode", "Static");
    until("a colour", || find(&ui, "mock:keyboard/color").is_some()).await;
    // Updates the rows as a frame would, before a search does: a search alone still holds the old
    // ones, and they'd go too late to show the crash.
    let frame = || {
        let position = slint::LogicalPosition::new(1.0, 1.0);
        let moved = slint::platform::WindowEvent::PointerMoved { position };
        ui.window().dispatch_event(moved);
    };
    // as if a GIF were loaded, so its Upload can ask
    let none = ui.global::<Backend>().get_animation();
    ui.global::<Backend>().set_animation(crate::AnimationEdit {
        device: "mock:keyboard".into(),
        control: "animation".into(),
        count: 2,
        ..none.clone()
    });
    a_list_stays_with_a_screen_keyboard(&ui).await;
    a_resize_closes_popups(&ui).await;
    a_list_gives_the_focus_back(&ui).await;
    let send = connection.sender();
    for (opener, inside) in popups {
        if opener.ends_with("/save") {
            // emptied, so saving it asks
            while ui.global::<Backend>().get_macro_edit().steps.row_count() > 0 {
                by_label(&ui, "Delete Macro 1 step 1").invoke_accessible_default_action();
            }
        }
        let open = || {
            ElementHandle::find_by_accessible_label(&ui, inside)
                .next()
                .is_some()
        };
        // the crash needs the banner to appear, so from a device without an error
        barrier(&ui).await; // a change it takes ends the last one's refusal
        until("no error", || keyboard_state() == crate::DeviceState::Ok).await;
        // the banner that went moves the page at the next frame; the pause after it: see below
        frame();
        sleep(PAUSE).await;
        // the focus is in the first row: the rows go from the last on, so it's still there then
        ui.global::<Backend>().set_page_y(0.0);
        frame();
        let mode = "mock:keyboard/mode";
        let box_ = find(&ui, mode).unwrap();
        box_.single_click(PointerEventButton::Left).await;
        key(&ui, "\u{1b}"); // its list goes, the focus stays
        sleep(Duration::from_millis(50)).await; // `changed has-focus` runs on the next turn
        assert_eq!(ui.global::<Backend>().get_focused(), mode);
        if opener == FIELD {
            by_label(&ui, opener)
                .single_click(PointerEventButton::Right)
                .await;
        } else {
            press(&ui, opener);
        }
        assert!(open(), "{opener} opened nothing");
        // not through the page, so the reply names no control and all rows go, as after a scene that
        // failed. Rows below the popup's go first: only a page to be laid out again reads the list.
        send(rgbgui::worker::Command::Set {
            device: "mock:keyboard".into(),
            control: "nkro".into(),
            value: rgbgui::model::Value::Trigger,
            seen: 0,
        });
        if opener.contains("/macros/") {
            // its row stays, and the pop-up with it (#1131)
            until("refused", || {
                keyboard_state() == crate::DeviceState::Refused
            })
            .await;
            frame();
            sleep(PAUSE).await;
            assert!(open(), "{opener} closed with a refusal");
            key(&ui, "\u{1b}");
        }
        until("closed with its row", || {
            frame();
            !open()
        })
        .await;
    }
    ui.global::<Backend>().set_animation(none);
    set(&ui, "mock:keyboard/mode", &effect);
    by_label(&ui, "Discard the changes to Macro 1").invoke_accessible_default_action();

    // A banner that comes or goes moves the controls, so for half a second the mouse presses
    // nothing there (#436). Refused, then a change that's taken; each time a click where
    // a key is now, and a last one after the pause, which paints.
    let led = |i: usize| {
        control(&ui, "mock:keyboard", "keys")
            .keys
            .row_data(i)
            .unwrap()
    };
    let refuse = || {
        ui.global::<Backend>().invoke_set_text(
            "mock:keyboard".into(),
            "key-mode".into(),
            fn_led,
            "Normal".into(),
        )
    };
    let red = Color::from_rgb_u8(0xff, 0, 0);
    let key_id = |i: usize| format!("mock:keyboard/keys/{}", led(i).led);
    let at = |i: usize| middle(&element(&ui, &key_id(i)));
    barrier(&ui).await;
    until("no error", || keyboard_state() == crate::DeviceState::Ok).await;
    set(&ui, &key_id(20), "#ff0000");
    barrier(&ui).await;
    sleep(PAUSE).await;
    for (state, change) in [
        (crate::DeviceState::Refused, &refuse as &dyn Fn()),
        (crate::DeviceState::Ok, &|| press(&ui, "mock:keyboard/nkro")),
    ] {
        // a press from before the move isn't a click on what moved under it either
        let before = at(20);
        let painted: Vec<Color> = (0..40).map(|i| led(i).color).collect();
        mouse(&ui, before, true);
        change();
        until("the banner came or went", || keyboard_state() == state).await;
        assert_ne!(at(20), before, "the page didn't move");
        mouse(&ui, before, false);
        // and a click right after it, where the key is now
        mouse(&ui, at(20), true);
        mouse(&ui, at(20), false);
        let now: Vec<Color> = (0..40).map(|i| led(i).color).collect();
        assert_eq!(now, painted, "a click painted while the page moved");
        sleep(PAUSE).await;
    }
    mouse(&ui, at(20), true);
    mouse(&ui, at(20), false);
    assert_ne!(led(20).color, red, "the pause doesn't end");
    barrier(&ui).await;

    // set-choice: click the ComboBox, Down, Enter (500 Hz → 1000 Hz)
    select(&ui, "mock:mouse").await;
    let down: slint::SharedString = slint::platform::Key::DownArrow.into();
    let enter: slint::SharedString = slint::platform::Key::Return.into();
    element(&ui, "mock:mouse/rate")
        .single_click(PointerEventButton::Left)
        .await;
    key(&ui, &down);
    key(&ui, &enter);
    until("rate 1000 Hz", || {
        control(&ui, "mock:mouse", "rate").index == 3
    })
    .await;
    // apply-action on a mouse's page, where the keys are called buttons (#502)
    element(&ui, "mock:mouse/buttons/0")
        .single_click(PointerEventButton::Left)
        .await;
    assert_eq!(says("1 button selected, no action picked"), 1);
    by_label(&ui, "Right click").invoke_accessible_default_action();
    by_label(
        &ui,
        "Apply the picked action to the buttons selected in Buttons",
    )
    .invoke_accessible_default_action();
    let left = || value(&ui, "mock:mouse/buttons/0");
    until("left button set", || left() == "Right click").await;
    assert_eq!(
        ui.global::<Backend>().get_applied(),
        "Buttons: applied to 1 button; Save to mouse stores it"
    );
    // a screen reader hears what the two buttons did, also the same words again (#997)
    let heard = || ui.global::<Backend>().get_applied();
    let all = control(&ui, "mock:mouse", "buttons").keys.row_count();
    by_label(&ui, "Select all buttons for Buttons").invoke_accessible_default_action();
    let selected = format!("{all} buttons selected");
    until("all selected, said", || heard() == selected.as_str()).await;
    for _ in 0..2 {
        by_label(&ui, "Clear the button selection for Buttons").invoke_accessible_default_action();
        assert_eq!(heard(), "", "or it stays silent the second time");
        until("none selected, said", || heard() == "No buttons selected").await;
    }
    // it also hears how something ended, wherever that line is, but not of a page that isn't
    // shown, nor the line of a page that opens (#1091)
    let trigger = |id: &str| {
        let backend = ui.global::<Backend>();
        backend.invoke_trigger("mock:mouse".into(), id.into());
    };
    let status = || control(&ui, "mock:mouse", "status").text;
    trigger("save");
    until("saved, said", || heard() == "Status: Saved").await;
    roundtrip(&ui, "mock:mouse", "dpi", "900").await;
    until("unsaved, said", || heard() == "Status: Unsaved changes").await;
    select(&ui, "mock:keyboard").await;
    trigger("save");
    until("saved unseen", || status() == "Saved").await;
    select(&ui, "mock:mouse").await;
    assert_eq!(heard(), "");
    // the key also changes locally at once; check it survives the device's next reply
    roundtrip(&ui, "mock:mouse", "dpi", "800").await;
    assert_eq!(left(), "Right click");
    gone(&ui, &connection).await;
    // last: the picker popup stays open after a pick
    // set-color: open the swatch's picker and press a preset
    press(&ui, "mock:mouse/color");
    by_label(&ui, "Preset cyan").invoke_accessible_default_action();
    until("logo cyan", || {
        control(&ui, "mock:mouse", "color").color == rgb(0, 255, 255)
    })
    .await;
    // only the left button moves the picker's fields, and a control switched off while its picker
    // is open takes no colour (#441)
    let logo = || control(&ui, "mock:mouse", "color").color;
    by_label(&ui, "Preset red").invoke_accessible_default_action();
    until("logo red", || logo() == rgb(255, 0, 0)).await;
    // white has no hue of its own: the one before stays (#648)
    for preset in ["Preset blue", "Preset white"] {
        by_label(&ui, preset).invoke_accessible_default_action();
        assert_eq!(by_label(&ui, "Hue").accessible_value().unwrap(), "240");
    }
    by_label(&ui, "Preset red").invoke_accessible_default_action();
    until("logo red again", || logo() == rgb(255, 0, 0)).await;
    for (field, dpi) in [("Hue", "850"), ("Saturation and brightness", "900")] {
        by_label(&ui, field)
            .single_click(PointerEventButton::Middle)
            .await;
        roundtrip(&ui, "mock:mouse", "dpi", dpi).await;
        assert_eq!(logo(), rgb(255, 0, 0), "{field}: middle button");
    }
    let all = devices(&ui);
    let mouse_controls = &all.iter().find(|d| d.id == "mock:mouse").unwrap().controls;
    let at = mouse_controls.iter().position(|c| c.id == "color").unwrap();
    let mut off = mouse_controls.row_data(at).unwrap();
    off.disabled = true;
    mouse_controls.set_row_data(at, off);
    by_label(&ui, "Preset cyan").invoke_accessible_default_action();
    roundtrip(&ui, "mock:mouse", "dpi", "800").await;
    assert_eq!(logo(), rgb(255, 0, 0), "sent for a control that is off");
    select(&ui, "mock:keyboard").await;
    load_gif(&ui, 25).await; // its preview plays below
    closing(ui, connection).await;
}

async fn uploads_and_large_font_steps() {
    let (ui, connection) = open_changed().await;
    // Screen picture. Loading decodes off the UI thread.
    let backend = ui.global::<Backend>();
    backend.set_selected(0); // the mock keyboard
    until("screen picker", || {
        find(&ui, "mock:keyboard/screen").is_some()
    })
    .await;
    // an error of two lines has its room: too little, and the rows above and below give way (#935)
    let slot = || element(&ui, "mock:keyboard/screen").absolute_position().y;
    let place = slot();
    let missing = format!("/no/such/folder{}.png", "/and/another".repeat(4));
    backend.invoke_picture_load(
        "mock:keyboard".into(),
        "screen".into(),
        missing.as_str().into(),
    );
    until("picture error", || !backend.get_picture().error.is_empty()).await;
    assert_eq!(slot(), place, "the error moved the row above it");
    let heard = || backend.get_applied();
    until("the error said", || heard() == backend.get_picture().error).await;
    // a name without a place to break doesn't widen the page (#1120)
    let long = format!("/no/{}.gif", "holiday_photo".repeat(15));
    let end = |label: &str| {
        let e = by_label(&ui, label);
        e.absolute_position().x + e.size().width
    };
    let loads = [
        "Load the file for Screen picture",
        "Load the file for Animation",
    ];
    let ends = loads.map(end);
    backend.invoke_picture_load("mock:keyboard".into(), "screen".into(), (&*long).into());
    backend.invoke_animation_load("mock:keyboard".into(), "animation".into(), (&*long).into());
    until("both errors", || {
        let (picture, animation) = (backend.get_picture().error, backend.get_animation().error);
        picture.contains(&long) && animation.contains(&long)
    })
    .await;
    assert_eq!(loads.map(end), ends, "the error moved the buttons");
    let png = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/screenshots/about.png");
    backend.invoke_picture_load("mock:keyboard".into(), "screen".into(), png.into());
    until("picture loaded", || backend.get_picture().loaded).await;
    until("the load said", || heard() == "Picture loaded").await;
    // Another control's reply leaves the image alone: a new one lays the whole page out anew,
    // which took seconds at "Fill all" with a screen reader on (#1017).
    let loaded = backend.get_picture().preview;
    roundtrip(&ui, "mock:keyboard", "brightness", "35").await;
    assert!(
        backend.get_picture().preview == loaded,
        "a reply gave the page a new image"
    );
    let shown = |label: &str| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .is_some()
    };
    // no upload while the box names another file than the one loaded (#621)
    let can_upload = || by_label(&ui, "Upload the picture to Picture 1").accessible_enabled();
    assert_eq!(can_upload(), Some(true));
    let file = by_label(&ui, "Screen picture file path");
    file.set_accessible_value("/another.png");
    assert_eq!(can_upload(), Some(false), "it would send {png}");
    // Enter in an empty field loads nothing, as the greyed Load button (#1106)
    file.set_accessible_value("");
    file.single_click(PointerEventButton::Left).await;
    key(&ui, "\n");
    assert!(backend.get_picture().loaded, "it dropped the picture");
    file.set_accessible_value(png);
    assert_eq!(can_upload(), Some(true));
    // "Upload…" only asks; Return there presses Cancel, which has the focus, and Escape
    // closes it too. Nothing is sent.
    for close in ["\n", "\u{1b}"] {
        by_label(&ui, "Upload the picture to Picture 1").invoke_accessible_default_action();
        assert!(shown("Upload and replace Picture 1"), "no confirmation");
        assert!(!backend.get_picture().uploading, "sent without confirming");
        assert_eq!(
            find(&ui, "mock:keyboard/screen/cancel")
                .and_then(|e| e.accessible_description())
                .as_deref(),
            Some(
                "Replace Picture 1 on the device? The picture stored in Picture 1 is \
                 overwritten, and it can't be read back from the device."
            ),
        );
        key(&ui, close);
        assert!(
            !shown("Upload and replace Picture 1"),
            "{close:?} left it open"
        );
        assert!(!backend.get_picture().uploading, "{close:?} sent it");
    }
    // A pointer click on Upload right after the confirm opens does nothing (#237).
    by_label(&ui, "Upload the picture to Picture 1").invoke_accessible_default_action();
    by_label(&ui, "Upload and replace Picture 1")
        .single_click(PointerEventButton::Left)
        .await;
    assert!(
        shown("Upload and replace Picture 1"),
        "a click right after opening closed it"
    );
    assert!(
        !backend.get_picture().uploading,
        "a click right after opening sent it"
    );
    key(&ui, "\u{1b}");
    assert!(
        !shown("Upload and replace Picture 1"),
        "Escape left it open"
    );
    let upload = by_label(&ui, "Upload the picture to Picture 1");
    double_click_asks(&ui, &upload, "Upload and replace Picture 1").await;
    assert!(!backend.get_picture().uploading, "a double-click sent it");
    // The slot is kept by the glue: the page rebuilt (another device and back) still shows
    // Picture 3, and that's where the upload goes.
    backend.invoke_picture_choose("mock:keyboard".into(), "screen".into(), 2);
    backend.set_selected(1);
    until("mouse page", || find(&ui, "mock:keyboard/screen").is_none()).await;
    backend.set_selected(0);
    until("screen picker again", || {
        find(&ui, "mock:keyboard/screen").is_some()
    })
    .await;
    assert!(
        shown("Upload the picture to Picture 3"),
        "the slot choice was lost"
    );
    by_label(&ui, "Upload the picture to Picture 3").invoke_accessible_default_action();
    // The wait after an earlier upload begins while the question is open: its button is off
    // until the wait is over, and the question stays (#1120).
    let confirm = || by_label(&ui, "Upload and replace Picture 3");
    backend.invoke_picture_upload("mock:keyboard".into(), "screen".into());
    until("the question's button off", || {
        confirm().accessible_enabled() == Some(false)
    })
    .await;
    confirm().invoke_accessible_default_action();
    assert!(!backend.get_picture().uploading, "sent in the wait");
    until("the question's button on", || {
        confirm().accessible_enabled() == Some(true)
    })
    .await;
    for leave in ["\u{1b}", "\n"] {
        let (button, send) = (
            "Upload the picture to Picture 3",
            "Upload and replace Picture 3",
        );
        left_in_the_wait(&ui, button, send, leave).await;
    }
    confirm().invoke_accessible_default_action();
    until("picture sent", || {
        let p = backend.get_picture();
        p.done && !p.uploading
    })
    .await;
    let sent = |slot| backend.invoke_picture_sent("mock:keyboard".into(), "screen".into(), slot, 0);
    assert_eq!((sent(2).size().width, sent(0).size().width), (128, 0));
    // Cooling down, the screen's control is disabled: no upload goes through, from assistive
    // tech either.
    assert!(control(&ui, "mock:keyboard", "screen").disabled);
    // the button still has the focus, and Slint passes it the key all the same (#1106)
    key(&ui, "\n");
    assert!(!shown("Upload and replace Picture 3"), "it asked");
    backend.invoke_picture_upload("mock:keyboard".into(), "screen".into());
    let p = backend.get_picture();
    assert!(!p.uploading && p.done, "a disabled screen took a write");
    let upload = by_label(&ui, "Upload the picture to Picture 3");
    assert_eq!(upload.accessible_enabled(), Some(false));
    // what stays on this PC works meanwhile: a path being typed kept only its end (#1120)
    assert!(control(&ui, "mock:keyboard", "animation").disabled);
    for e in [
        by_label(&ui, "Screen picture file path"),
        by_label(&ui, "Load the file for Screen picture"),
        by_label(&ui, "Screen picture slot"),
        element(&ui, "mock:keyboard/animation/path"),
    ] {
        assert_eq!(
            e.accessible_enabled(),
            Some(true),
            "{:?}",
            e.accessible_label()
        );
    }
    until("the picture upload said", || {
        heard() == "Sent to Picture 3."
    })
    .await;
    backend.invoke_picture_load("mock:keyboard".into(), "screen".into(), png.into());
    assert!(backend.get_picture().loading, "a load has to wait");
    until("loaded in the wait", || backend.get_picture().loaded).await;
    // and it comes back on its own once the cooldown (1 s) is over: the refresh is stopped
    // here, so only the cooldown's own poll can bring it back
    until("screen usable again", || {
        !control(&ui, "mock:keyboard", "screen").disabled
    })
    .await;

    animation(&ui).await;

    // Key grid (DKS): pick a key, stage cells, Apply; the key shows as pending behind a slow
    // save, then the device's reply carries the cells. A cell left unknown is written as its
    // column's first choice, and the last column offers only None and Tap.
    let backend = ui.global::<Backend>();
    backend.set_selected(0); // the mock keyboard
    until("dks grid", || find(&ui, "mock:keyboard/dks/15").is_some()).await;
    press(&ui, "mock:keyboard/dks/15"); // Q (Tab is 14)
    assert_eq!(backend.get_grid_edit().key, 15);
    let dks = || control(&ui, "mock:keyboard", "dks");
    assert_eq!(
        dks()
            .grid_allowed
            .row_data(3)
            .unwrap()
            .iter()
            .collect::<Vec<_>>(),
        [0, 1]
    );
    backend.invoke_grid_set(0, 1); // Row 1, Press: Tap
    backend.invoke_grid_set(5, 2); // Row 2, Bottom out: Hold to next
    assert!(backend.get_grid_edit().dirty);
    press(&ui, "mock:keyboard/save"); // 100 ms, so the write waits behind it
    by_label(&ui, "Apply DKS actions to key Q").invoke_accessible_default_action();
    let q = || dks().keys.row_data(15).unwrap();
    assert!(q().pending, "the applied key isn't pending");
    let shows = |t: &str| {
        ElementHandle::find_by_accessible_label(&ui, t)
            .next()
            .is_some()
    };
    assert!(shows("Applying…") && !shows("Apply or discard the changes to pick another key."));
    until("dks cells on the device", || {
        let cells: Vec<i32> = dks().cells.iter().skip(15 * 16).take(16).collect();
        !q().pending && cells[0] == 1 && cells[5] == 2 && cells[1] == 0
    })
    .await;
    assert_eq!(q().text, "set");
    assert_eq!(backend.get_applied(), "DKS actions: applied to 1 key");
    let shown = backend.get_grid_edit();
    assert!(!shown.dirty);
    // Another control's reply leaves the cells' model alone: a new one lays the whole page out
    // anew, which took seconds at "Fill all" with a screen reader on (#928).
    roundtrip(&ui, "mock:keyboard", "brightness", "45").await;
    assert!(
        backend.get_grid_edit().cells == shown.cells,
        "a reply gave the DKS cells a new model"
    );
    // Discard drops staged cells
    backend.invoke_grid_set(0, 2);
    by_label(&ui, "Discard the DKS actions changes to key Q").invoke_accessible_default_action();
    let e = backend.get_grid_edit();
    assert!(
        !e.dirty && e.cells.row_data(0) == Some(1),
        "Discard kept the edit"
    );
    until("Discard, said", || {
        backend.get_applied() == "Changes discarded"
    })
    .await;
    // The last column offers only None and Tap: three Downs through its list stop at Tap
    // (through all four options they'd reach Keep holding).
    element(&ui, "mock:keyboard/dks/15/0/3")
        .single_click(PointerEventButton::Left)
        .await;
    for _ in 0..3 {
        key(&ui, "\u{f701}");
    }
    key(&ui, "\n");
    let e = backend.get_grid_edit();
    assert_eq!(
        e.cells.row_data(3),
        Some(1),
        "the last column offered more than None and Tap"
    );
    by_label(&ui, "Discard the DKS actions changes to key Q").invoke_accessible_default_action();

    // The tray's quick scenes go through the Link, numbered like every command (#81): a scene
    // sent that way reaches the mock devices.
    let send = connection.sender();
    send(rgbgui::worker::Command::Scene(
        rgbgui::model::Scene::Static([1, 2, 3]),
    ));
    // the colour control shows only once the scene has switched the keyboard to Static
    until("tray scene on the keyboard", || {
        controls(&ui, "mock:keyboard")
            .iter()
            .any(|c| c.id == "color" && c.color == rgb(1, 2, 3))
    })
    .await;

    // `rgbgui --scene` (#143): requests over a private instance socket, answered by the app's
    // own handler. A scene goes through the same Link and reaches the mock devices.
    let base = std::env::temp_dir().join(format!("rgbgui-e2e-{}", std::process::id()));
    let (dir, other) = (base.join("serving"), base.join("other"));
    let first = |dir: &std::path::Path| {
        std::fs::create_dir_all(dir).unwrap();
        match rgbgui::instance::start(dir, "e2e").unwrap() {
            rgbgui::instance::Start::First(guard) => guard,
            rgbgui::instance::Start::Shown => panic!("a private socket has no other instance"),
        }
    };
    let guard = first(&dir);
    // the handler's closer comes from a second guard, so setting it reaches the handler while
    // the serving guard's accept loop still hands requests over
    let closer = first(&other).closer();
    // a second launch asked whether the window may be hidden; showing it sets it in sight again
    let asked = std::sync::Arc::new(std::sync::OnceLock::new());
    let (asks, weak) = (asked.clone(), ui.as_weak());
    guard
        .on_request(crate::request_handler(
            ui.as_weak(),
            closer.clone(),
            connection.sender(),
            move || {
                let ui = weak.unwrap();
                ui.global::<Backend>().set_out_of_sight(true);
                let _ = asks.set(());
                true
            },
        ))
        .unwrap();
    // `send` blocks until answered, and a show is answered from this event loop
    let request = |line: &'static str| {
        let dir = dir.clone();
        std::thread::spawn(move || rgbgui::instance::send(&dir, "e2e", line))
    };
    let client = request("scene static:040506\n");
    until("socket scene on the keyboard", || {
        controls(&ui, "mock:keyboard")
            .iter()
            .any(|c| c.id == "color" && c.color == rgb(4, 5, 6))
    })
    .await;
    assert_eq!(client.join().unwrap(), Ok(()));
    // a launch is shown (`send` takes the show answer as an instance too old for its line).
    // The show is answered from this event loop; under heavy load that can come after the
    // client's 2 s wait, which it reports as "didn't answer": ask again then, for up to 10 s.
    let launch = async || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let shown = loop {
            let client = request("");
            until("show answered", || client.is_finished()).await;
            match client.join().unwrap() {
                Err(e) if e.contains("didn't answer") && Instant::now() < deadline => continue,
                answer => break answer,
            }
        };
        assert!(shown.as_ref().unwrap_err().contains("too old"), "{shown:?}");
    };
    // one that was hidden comes by itself. The second window keeps the loop alive meanwhile.
    let keepalive = AppWindow::new().unwrap();
    keepalive.show().unwrap();
    ui.hide().unwrap();
    let client = request("");
    until("the window", || ui.window().is_visible()).await;
    sleep(Duration::from_millis(400)).await;
    assert!(ui.window().is_visible() && asked.get().is_none());
    until("show answered", || client.is_finished()).await;
    // one that was open, without the focus and out of sight as far as anyone can tell here, is
    // hidden and shown, once the tray's icon is known to be there (#1016)
    launch().await;
    until("the question about the tray", || asked.get().is_some()).await;
    assert!(ui.window().is_visible() && !ui.global::<Backend>().get_out_of_sight());
    drop(keepalive);
    // a saved scene by name (#172), looked up when the request arrives; this mock run's
    // settings live in a private demo directory, never the user's. Its own colour, so the
    // closing check below can't mistake it.
    rgbgui::scene::store_saved(
        &[],
        "e2e-evening",
        Some(rgbgui::model::Scene::Static([7, 8, 10])),
    )
    .unwrap();
    let client = request("scene e2e-evening\n");
    until("saved scene on the keyboard", || {
        controls(&ui, "mock:keyboard")
            .iter()
            .any(|c| c.id == "color" && c.color == rgb(7, 8, 10))
    })
    .await;
    assert_eq!(client.join().unwrap(), Ok(()));
    let unknown = request("scene nosuch\n");
    until("unknown answered", || unknown.is_finished()).await;
    assert_eq!(
        unknown.join().unwrap(),
        Err("rgbgui has no saved scene \"nosuch\"".into())
    );
    rgbgui::config::save_in(rgbgui::config::SCENES, "scenes", &Default::default()).unwrap();
    // quitting: a show and a scene both hear that rgbgui is closing, and the scene isn't sent
    closer.close();
    for line in ["", "scene static:070809\n"] {
        let client = request(line);
        until("closing answered", || client.is_finished()).await;
        let e = client.join().unwrap().unwrap_err();
        assert!(e.contains("closing"), "{line:?}: {e}");
    }
    barrier(&ui).await;
    assert!(
        !controls(&ui, "mock:keyboard")
            .iter()
            .any(|c| c.id == "color" && c.color == rgb(7, 8, 9)),
        "a scene was queued while closing"
    );
    drop(guard);
    std::fs::remove_dir_all(&base).unwrap();

    large_font(&ui).await;
    assert_eq!(ui.get_ignored_presses(), 0, "presses lost in the pause");
}

async fn scenes_and_scrolling_steps() {
    let (ui, connection) = open();
    all_read(&ui).await;
    // The Scenes page (#172): pick a scene and a colour, show it, read each device's result;
    // save it by name, refuse a bad name, then delete it after the confirm. This mock run's
    // settings live in a private demo directory.
    press(&ui, "scenes");
    until("scenes page", || find(&ui, "scenes/kind").is_some()).await;
    set(&ui, "scenes/kind", "One colour");
    until("one colour", || find(&ui, "scenes/color/0").is_some()).await;
    set(&ui, "scenes/color/0", "#0a0b0c");
    until("colour set", || value(&ui, "scenes/color/0") == "#0a0b0c").await;
    let summary = || ui.global::<Backend>().get_scene_summary();
    press(&ui, "scenes/apply");
    until("the first result", || summary().contains("shown on")).await;
    let first = summary();
    // the same scene again: the page says that it's under way, not the last result (#666)
    press(&ui, "scenes/apply");
    assert!(
        summary().ends_with(": sent to the devices…"),
        "{}",
        summary()
    );
    until("the same result", || summary() == first).await;
    // another scene, and this one while that runs: the other's result isn't shown (#844), and the
    // page names this one, also when it comes from the tray or `--scene` (#891). The slow saves
    // (100 ms each) keep the two results apart.
    set(&ui, "scenes/kind", "Off");
    press(&ui, "scenes/apply");
    for _ in 0..3 {
        ui.global::<Backend>()
            .invoke_trigger("mock:keyboard".into(), "save".into());
    }
    assert_eq!(summary(), "Off: sent to the devices…");
    let next = rgbgui::model::Scene::Static([10, 11, 12]);
    assert!(connection.sender()(rgbgui::worker::Command::Scene(next)));
    until("the next one's name", || {
        summary() == "One colour #0a0b0c: sent to the devices…"
    })
    .await;
    set(&ui, "scenes/kind", "One colour");
    until("a result", || summary().contains("shown on")).await;
    assert_eq!(summary(), first);
    // the same from the tray or `--scene` while nothing runs: named too, so that its result, which
    // reads the same, is announced (#915)
    for _ in 0..3 {
        ui.global::<Backend>()
            .invoke_trigger("mock:keyboard".into(), "save".into());
    }
    assert!(connection.sender()(rgbgui::worker::Command::Scene(next)));
    until("its name", || {
        summary() == "One colour #0a0b0c: sent to the devices…"
    })
    .await;
    until("its result", || summary() == first).await;
    let description = |id: &str| {
        find(&ui, id)
            .and_then(|e| e.accessible_description())
            .map(|d| d.to_string())
    };
    until("result rows", || {
        description("scenes/result/mock:keyboard").as_deref() == Some("Shown")
    })
    .await;
    assert!(
        description("scenes/result/mock:ram").is_some_and(|d| d.starts_with("Not shown")),
        "{:?}",
        description("scenes/result/mock:ram")
    );
    // at twice the font, a name still breaks between words: two lines, not three (#502)
    let font = |px: Option<f32>| {
        let size = px.map(i_slint_core::lengths::LogicalLength::new);
        i_slint_core::with_existing_context(|c| c.set_platform_default_font_size(size)).unwrap();
    };
    font(Some(29.33));
    sleep(Duration::from_millis(50)).await;
    let names = ElementHandle::find_by_element_id(&ui, "ScenesPage::result-name");
    let tall: Vec<_> = names.map(|n| n.size().height).collect();
    assert!(
        !tall.is_empty() && tall.iter().all(|h| *h < 80.0),
        "{tall:?}"
    );
    font(None);
    // the rule is heard before a name is typed, and once when the name breaks it (#1091)
    let rule = rgbgui::scene::NAME_SHAPE;
    set(&ui, "scenes/save-name", "");
    until("the rule", || {
        description("scenes/save-name").as_deref() == Some(rule)
    })
    .await;
    for name in ["Bad", "Bad Name"] {
        set(&ui, "scenes/save-name", name);
        until("name refused", || {
            description("scenes/save-name") == Some(format!("This isn't a scene name: {rule}"))
        })
        .await;
    }
    set(&ui, "scenes/save-name", "e2e-dark");
    until("name accepted", || {
        description("scenes/save-name").as_deref() == Some("")
    })
    .await;
    press(&ui, "scenes/save");
    until("saved row", || find(&ui, "scenes/saved/0/apply").is_some()).await;
    // the command stays when it's of use (#1060)
    by_label(
        &ui,
        "The first 10 also show in the tray menu. For a keyboard shortcut, let your desktop run this \
         command:\nrgbgui --scene <name>",
    );
    assert_eq!(
        rgbgui::scene::load_saved(),
        [(
            "e2e-dark".to_string(),
            rgbgui::model::Scene::Static([10, 11, 12])
        )]
    );
    // saved again as it is, as by a double click, it doesn't ask; with another colour it does (#1128)
    let asks = || find(&ui, "scenes/confirm").is_some();
    // beside the button it says that it's saved, while that's true of what is picked (#1164)
    let says_saved = || (ElementHandle::find_by_accessible_label(&ui, "Saved").next()).is_some();
    until("Saved", says_saved).await;
    press(&ui, "scenes/save");
    assert!(!asks(), "asks to replace a scene by itself");
    let picked = ui.global::<Backend>().get_scene_a();
    let other = slint::Color::from_rgb_u8(12, 11, 10);
    ui.global::<Backend>().set_scene_a(other);
    until("another colour", || !says_saved()).await;
    press(&ui, "scenes/save");
    until("asked", asks).await;
    press(&ui, "scenes/confirm");
    until("replaced", says_saved).await;
    ui.global::<Backend>().set_scene_a(picked);
    until("the first colour", || !says_saved()).await;
    press(&ui, "scenes/save");
    until("asked", asks).await;
    press(&ui, "scenes/confirm");
    until("replaced again", says_saved).await;
    // "Saved" doesn't stand beside a refusal (#1186)
    let conf = rgbgui::config::file_path(rgbgui::config::SCENES).unwrap();
    let as_saved = std::fs::read_to_string(&conf).unwrap();
    let by_hand = as_saved.replace("0a0b0c", "0a0b0d");
    assert_ne!(by_hand, as_saved);
    std::fs::write(&conf, by_hand).unwrap();
    press(&ui, "scenes/save");
    let refusal = || ui.global::<Backend>().get_scene_save_error();
    until("refused", || !refusal().is_empty()).await;
    until("no Saved", || !says_saved()).await;
    // the same refusal once more is said again (#1210)
    let said = || ui.global::<Backend>().get_applied();
    assert_ne!(said(), refusal());
    press(&ui, "scenes/save");
    until("refused again, said", || said() == refusal()).await;
    std::fs::write(&conf, as_saved).unwrap();
    press(&ui, "scenes/save");
    until("saved after all", says_saved).await;
    set(&ui, "scenes/save-name", "e2e-dar");
    until("another name", || !says_saved()).await;
    // a save under the name of a scene the app can't read is refused, and changes nothing (#405)
    let conf = rgbgui::config::file_path(rgbgui::config::SCENES).unwrap();
    let by_hand = std::fs::read_to_string(&conf).unwrap() + "later=pulse:ff0000\n";
    std::fs::write(&conf, &by_hand).unwrap();
    set(&ui, "scenes/save-name", "later");
    until("name accepted", || {
        description("scenes/save-name").as_deref() == Some("")
    })
    .await;
    press(&ui, "scenes/save");
    let backend = ui.global::<Backend>();
    until("refused", || {
        backend.get_scene_save_error().contains("\"later\"")
    })
    .await;
    assert_eq!(backend.get_saved_scenes().row_count(), 1);
    assert_eq!(std::fs::read_to_string(&conf).unwrap(), by_hand);
    // the refusal goes with the next edit; the name stays over a look at another page (#628)
    set(&ui, "scenes/save-name", "another");
    until("the refusal gone", || {
        backend.get_scene_save_error().is_empty()
    })
    .await;
    press(&ui, "device:mock:mouse");
    until("the mouse", || find(&ui, "scenes/save-name").is_none()).await;
    press(&ui, "scenes");
    until("the name again", || {
        find(&ui, "scenes/save-name").is_some() && value(&ui, "scenes/save-name") == "another"
    })
    .await;
    std::fs::write(&conf, by_hand.replace("later=pulse:ff0000\n", "")).unwrap();
    press(&ui, "scenes/saved/0/delete");
    until("confirm", || find(&ui, "scenes/confirm").is_some()).await;
    // Cancel has the focus and says the question again; a pointer click on Delete right after
    // the confirm opens does nothing (#237).
    assert_eq!(
        description("scenes/cancel").as_deref(),
        Some("Delete the scene \"e2e-dark\"?")
    );
    element(&ui, "scenes/confirm")
        .single_click(PointerEventButton::Left)
        .await;
    assert!(
        find(&ui, "scenes/confirm").is_some(),
        "a click right after opening closed it"
    );
    assert_eq!(
        rgbgui::scene::load_saved().len(),
        1,
        "a click right after opening deleted it"
    );
    key(&ui, "\u{1b}");
    assert!(find(&ui, "scenes/confirm").is_none(), "Escape left it open");
    // opened with the mouse, too, it gives the focus back to its button
    sleep(PAUSE).await; // the rows may just have moved
    single_click(&ui, "scenes/saved/0/delete").await;
    until("confirm", || find(&ui, "scenes/confirm").is_some()).await;
    key(&ui, "\u{1b}");
    assert!(find(&ui, "scenes/confirm").is_none(), "Escape left it open");
    key(&ui, "\n");
    until("confirm", || find(&ui, "scenes/confirm").is_some()).await;
    press(&ui, "scenes/confirm");
    until("deleted", || find(&ui, "scenes/saved/0/apply").is_none()).await;
    assert!(rgbgui::scene::load_saved().is_empty());
    // the name field above the list has the focus (#1128)
    key(&ui, "x");
    let typed = value(&ui, "scenes/save-name");
    assert!(typed.contains('x') && typed != "x", "typed {typed:?}");
    let heard = || ui.global::<Backend>().get_applied();
    until("deleted, said", || heard() == "e2e-dark: deleted").await;
    // at the cap a new name is refused; a delete frees a place, and the message goes away
    for i in 0..rgbgui::scene::MAX_SAVED {
        set(&ui, "scenes/save-name", &format!("s{i:02}"));
        until("name ok", || {
            description("scenes/save-name").as_deref() == Some("")
        })
        .await;
        press(&ui, "scenes/save");
        until("saved", || {
            find(&ui, &format!("scenes/saved/{i}/apply")).is_some()
        })
        .await;
    }
    let last = format!("s{:02}: saved", rgbgui::scene::MAX_SAVED - 1);
    until("saved, said", || heard() == last.as_str()).await;
    set(&ui, "scenes/save-name", "one-more");
    until("cap refused", || {
        description("scenes/save-name").is_some_and(|d| d.contains("saved already"))
    })
    .await;
    press(&ui, "scenes/saved/0/delete");
    until("confirm", || find(&ui, "scenes/confirm").is_some()).await;
    press(&ui, "scenes/confirm");
    until("cap freed", || {
        description("scenes/save-name").as_deref() == Some("")
    })
    .await;
    scenes_page_stays(&ui).await;
    scenes_page_clicks(&ui).await;
    results_keep_focus_in_sight(&ui).await;
    show_under_a_name_error(&ui).await;
    scenes_page_tells(&ui).await;
    rgbgui::config::save_in(rgbgui::config::SCENES, "scenes", &Default::default()).unwrap();
    press(&ui, "device:mock:keyboard");
    until("device page", || find(&ui, "scenes/kind").is_none()).await;
    assert_eq!(ui.get_ignored_presses(), 0, "presses lost in the pause");
    scrolling(ui, connection).await;
}

async fn closing(ui: AppWindow, connection: crate::glue::Connection) {
    // Closing hides the window only once the icon has been shown (#750). This one never is: it's
    // hidden before the event loop's next turn, and so never registers on the real session bus.
    let tray = crate::Tray::new().unwrap();
    tray.hide().unwrap();
    assert!(!crate::glue::hides_to_tray(&tray, || true));
    tray.set_shown(true);
    assert!(crate::glue::hides_to_tray(&tray, || true));
    assert!(!crate::glue::hides_to_tray(&tray, || false));
    tray.set_close_to_tray(false);
    assert!(!crate::glue::hides_to_tray(&tray, || true));
    drop(tray);

    // Closing (#81, #68). The app's tray isn't created here: it would register on the real
    // session bus. With keep-running on, the window hides and nothing quits; otherwise it
    // quits, but only once queued device writes have run ("Finishing device writes…"), and a
    // show request meanwhile cancels the close.
    let backend = ui.global::<Backend>();
    let (quits, keep) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(true)));
    let (q, k) = (quits.clone(), keep.clone());
    crate::glue::on_close(
        &ui,
        &connection,
        move || k.get(),
        move || q.set(q.get() + 1),
    );
    let close = || {
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::CloseRequested)
    };
    let saves = || {
        control(&ui, "mock:keyboard", "presses")
            .text
            .parse::<u32>()
            .unwrap()
    };
    let save = || backend.invoke_trigger("mock:keyboard".into(), "save".into());
    // A second window keeps the loop alive while the first hides.
    let keepalive = AppWindow::new().unwrap();
    keepalive.show().unwrap();
    keep.set(false);
    // the mouse's changes from before; what's unsaved comes further down
    let save_mouse = || backend.invoke_trigger("mock:mouse".into(), "save".into());
    save_mouse();
    // a write queued: the window waits ("Finishing…"), then quits once it has run
    let before = saves();
    by_label(&ui, "About RGB GUI").invoke_accessible_default_action();
    until("About", || about(&ui).is_some()).await;
    save(); // slow (100 ms)
    close();
    assert!(
        ui.window().is_visible() && backend.get_finishing(),
        "closed with a write queued"
    );
    // the page behind is out of use: pop-ups are closed, and Tab stays on the button (#631)
    assert!(about(&ui).is_none(), "About is open over the cover");
    let page = || (backend.get_scenes_page(), backend.get_selected());
    let shown = page();
    key(&ui, "\t");
    key(
        &ui,
        &slint::SharedString::from(slint::platform::Key::UpArrow),
    );
    assert_eq!(page(), shown, "a key reached the page behind the cover");
    // a resize closes pop-ups only (#1039)
    let size = ui.window().size();
    resize(&ui, size.width, size.height - 40);
    let button = by_label(&ui, "Close anyway, dropping the device writes still queued");
    resize(&ui, size.width, size.height);
    let says = button.accessible_description().unwrap();
    assert!(says.contains("RGB GUI closes when"), "{says}");
    assert_eq!(quits.get(), 0);
    until("quit after the writes", || quits.get() == 1).await;
    assert_eq!(saves(), before + 1, "quit before the save ran");
    // a show request while finishing cancels the close
    crate::glue::bring_forward(&ui).unwrap();
    save();
    close();
    assert!(backend.get_finishing());
    crate::glue::bring_forward(&ui).unwrap();
    assert!(!backend.get_finishing());
    until("save ran", || saves() == before + 2).await;
    barrier(&ui).await; // the close barrier's reply has come by now
    assert_eq!(quits.get(), 1, "quit after a show request");
    // closing again later waits for writes sent since (a fresh barrier)
    save();
    close();
    assert!(backend.get_finishing() && quits.get() == 1);
    until("quit after the later write", || quits.get() == 2).await;
    assert_eq!(saves(), before + 3);
    // close, show, write, close again before the first barrier is answered: the second close
    // sends a fresh barrier, so it quits only once the later write has run
    crate::glue::bring_forward(&ui).unwrap();
    save(); // A, with the first barrier behind it
    close();
    crate::glue::bring_forward(&ui).unwrap();
    save(); // B, after that barrier
    close();
    until("quit after both writes", || quits.get() == 3).await;
    assert_eq!(saves(), before + 5, "quit before the later write ran");
    // keep-running switched on while "Finishing…" shows, then off while hidden: the hidden
    // window's close is off, so the writes' replies don't quit the app
    crate::glue::bring_forward(&ui).unwrap();
    save();
    close();
    assert!(backend.get_finishing());
    keep.set(true);
    close();
    assert!(!ui.window().is_visible() && !backend.get_finishing());
    keep.set(false);
    until("save ran", || saves() == before + 6).await;
    barrier(&ui).await; // the close barrier's reply has come by now
    assert_eq!(quits.get(), 3, "a reply quit the app hidden to the tray");
    // nothing queued: quits at once
    crate::glue::bring_forward(&ui).unwrap();
    close();
    assert_eq!(quits.get(), 4);
    crate::glue::bring_forward(&ui).unwrap();
    // that GIF's preview (200 ms a frame) plays only in sight: in the tray and minimised, its
    // timer would wake the app for nobody (#568)
    select(&ui, "mock:keyboard").await;
    let next = i_slint_core::platform::duration_until_next_timer_update;
    let plays = || next().is_some_and(|t| t <= Duration::from_millis(200));
    let playing = async || {
        by_label(
            &ui,
            "The animation to upload, cropped and scaled to 128 × 128",
        );
        sleep(Duration::from_millis(300)).await; // other short timers are over
        until("the preview plays", plays).await;
    };
    playing().await;
    keep.set(true);
    close();
    until("the preview rests in the tray", || !plays()).await;
    keep.set(false);
    crate::glue::bring_forward(&ui).unwrap();
    playing().await;
    ui.window().set_minimized(true);
    until("the preview rests, minimised", || !plays()).await;
    ui.window().set_minimized(false);
    playing().await;
    // an animation upload (#319): quitting asks first. A long one, as on a busy PC the steps up to
    // its cancelling take longer than the 3 s of the GIF loaded earlier.
    load_gif(&ui, 25).await;
    let uploading = || control(&ui, "mock:keyboard", "animation").on;
    let upload = || backend.invoke_animation_upload("mock:keyboard".into(), "animation".into());
    let cut_short = || {
        backend
            .get_unsaved()
            .contains("the animation still uploading")
    };
    let keep_open = || by_label(&ui, "Keep open").invoke_accessible_default_action();
    upload();
    close(); // before the device has answered: waits for that, then asks
    until("the question", cut_short).await;
    assert!(ui.window().is_visible() && uploading() && quits.get() == 4);
    keep_open();
    assert!(backend.get_unsaved().is_empty() && uploading());
    close();
    assert!(cut_short(), "asked once only");
    // the tray may hide and show the window to bring it forward (#986): the question stays, with
    // the keys, and so does the upload
    crate::glue::show_again(&ui);
    assert!(ui.window().is_visible() && cut_short() && uploading() && !backend.get_finishing());
    assert!(!backend.get_out_of_sight() && quits.get() == 4);
    key(&ui, "\u{1b}");
    assert!(
        backend.get_unsaved().is_empty() && quits.get() == 4,
        "Escape stays"
    );
    // Tab and Shift+Tab reach both buttons and nothing behind them
    for tabs in [&["\t"][..], &["\u{19}"], &["\t", "\t", "\u{19}"]] {
        let before = quits.get();
        close();
        tabs.iter().for_each(|t| key(&ui, t));
        key(&ui, "\n");
        assert_eq!(quits.get(), before + 1, "{tabs:?} then Return");
        crate::glue::bring_forward(&ui).unwrap();
    }
    close();
    ["\t", "\t", "\n"].iter().for_each(|k| key(&ui, k));
    assert!(
        backend.get_unsaved().is_empty() && quits.get() == 7,
        "back to keep open"
    );
    // The tray's Quit, with keep-running on. An upload that breaks off takes its question
    // along, and the app stays to say why (Cancel stands in for a fault).
    let quit = crate::glue::ask_to_quit(&ui, &connection, false);
    let ended = || control(&ui, "mock:keyboard", "animation").text;
    keep.set(true);
    quit();
    assert!(cut_short());
    backend.invoke_trigger("mock:keyboard".into(), "animation".into());
    until("the upload to stop", || !uploading()).await;
    barrier(&ui).await;
    assert!(ended().starts_with("Upload stopped"), "{}", ended());
    assert!(backend.get_unsaved().is_empty() && ui.window().is_visible());
    assert_eq!(quits.get(), 7, "quit over a failed upload");
    // sent whole, with something else unsaved: the question stays, with that alone
    load_gif(&ui, 3).await;
    backend.invoke_set_value("mock:mouse".into(), "dpi".into(), 1200.0);
    barrier(&ui).await;
    upload();
    until("an upload", uploading).await;
    quit(); // with no wait in between: the upload is short
    assert!(cut_short() && backend.get_unsaved().contains("Mock Mouse"));
    until("the upload to finish", || !uploading()).await;
    barrier(&ui).await;
    assert!(ended().starts_with("Sent "), "{}", ended());
    resize(&ui, size.width, size.height - 40);
    assert!(!cut_short() && backend.get_unsaved().contains("Mock Mouse"));
    resize(&ui, size.width, size.height);
    assert_eq!(quits.get(), 7, "quit over an unsaved change");
    keep_open();
    save_mouse();
    barrier(&ui).await;
    // sent whole, and nothing else: the Quit goes on by itself
    upload();
    until("an upload", uploading).await;
    quit();
    assert!(cut_short() && quits.get() == 7);
    until("the upload to finish", || !uploading()).await;
    assert!(backend.get_unsaved().is_empty());
    assert_eq!(quits.replace(7), 8, "the upload's end didn't quit");
    crate::glue::bring_forward(&ui).unwrap();
    keep.set(false);
    upload();
    until("another upload", uploading).await;
    close();
    by_label(&ui, "Quit anyway").invoke_accessible_default_action();
    assert_eq!(quits.get(), 8);
    // hidden to the tray, the upload goes on and nothing asks
    crate::glue::bring_forward(&ui).unwrap();
    keep.set(true);
    close();
    assert!(!ui.window().is_visible() && backend.get_unsaved().is_empty() && uploading());
    until("the upload to finish", || !uploading()).await;
    // keep-running: hides, quits nothing, writes or not
    crate::glue::bring_forward(&ui).unwrap();
    keep.set(true);
    save();
    close();
    assert!(
        !ui.window().is_visible() && quits.get() == 8,
        "keep-running quit"
    );
    until("save ran", || saves() == before + 7).await;
    barrier(&ui).await;
    // the tray's Quit (#427), with keep-running on and the window hidden: it comes forward,
    // waits for the write and one sent meanwhile (#529), then quits
    let quit = crate::glue::ask_to_quit(&ui, &connection, false);
    save();
    quit();
    assert!(ui.window().is_visible() && backend.get_finishing());
    save();
    assert_eq!(quits.get(), 8, "quit with a write queued");
    until("quit after the writes", || quits.get() == 9).await;
    assert_eq!(saves(), before + 9, "quit before the later write ran");
    // a show request cancels it: the write's reply doesn't quit, and a close hides again
    crate::glue::bring_forward(&ui).unwrap();
    save();
    quit();
    crate::glue::bring_forward(&ui).unwrap();
    until("save ran", || saves() == before + 10).await;
    barrier(&ui).await;
    close();
    assert!(!ui.window().is_visible() && quits.get() == 9);
    // "Close anyway" doesn't wait
    save();
    quit();
    assert_eq!(quits.get(), 9);
    // a click beside the button leaves the keyboard on it (#772)
    let beside = middle(&by_label(&ui, "Finishing device writes…"));
    mouse(&ui, beside, true);
    mouse(&ui, beside, false);
    key(&ui, " ");
    assert_eq!(quits.get(), 10);
    // (the app would be gone now) nothing queued: at once, without showing the window
    crate::glue::bring_forward(&ui).unwrap();
    until("save ran", || saves() == before + 11).await;
    barrier(&ui).await;
    close();
    assert!(!ui.window().is_visible());
    quit();
    assert!(!ui.window().is_visible() && quits.get() == 11);
    // a recording ends first (#769): nothing was added, so there is nothing to ask
    backend.invoke_macro_open("mock:keyboard".into(), "macros".into(), 0);
    backend.invoke_macro_record(true, true);
    assert!(backend.get_macro_edit().recording);
    quit();
    assert!(!backend.get_macro_edit().recording && quits.get() == 12);
    quits.set(11);
    // unsaved changes (#447): the tray's Quit brings the hidden window forward and asks
    let macro_name = "changes to Macro 1";
    backend.invoke_macro_open("mock:keyboard".into(), "macros".into(), 0);
    backend.invoke_macro_insert(0, 0);
    assert!(backend.get_macro_edit().dirty);
    // together with an upload in one question, and without it once the upload is over
    upload();
    until("a third upload", uploading).await;
    quit();
    assert!(ui.window().is_visible() && !backend.get_finishing());
    assert!(cut_short() && backend.get_unsaved().contains(macro_name));
    until("the upload to finish", || !uploading()).await;
    assert!(!cut_short() && backend.get_unsaved().contains(macro_name));
    close();
    assert!(!ui.window().is_visible() && backend.get_unsaved().is_empty());
    quit();
    assert_eq!(quits.get(), 11, "quit with an unsaved macro");
    assert!(ui.window().is_visible() && !backend.get_finishing());
    assert!(backend.get_unsaved().contains(macro_name));
    // "Keep open" has the focus and says what would be lost; Escape does the same
    let keep_open = by_label(&ui, "Keep open").accessible_description().unwrap();
    assert!(keep_open.contains(macro_name), "{keep_open}");
    key(
        &ui,
        &slint::SharedString::from(slint::platform::Key::Escape),
    );
    assert!(backend.get_unsaved().is_empty() && ui.window().is_visible());
    // asked again before anything is drawn: that question has the focus too
    quit();
    by_label(&ui, "Keep open").invoke_accessible_default_action();
    quit();
    assert!(!backend.get_unsaved().is_empty());
    key(&ui, "\u{1b}");
    assert!(backend.get_unsaved().is_empty(), "Escape, asked again");
    // a show request cancels it, and so does closing the window with keep-running on
    quit();
    assert!(!backend.get_unsaved().is_empty());
    crate::glue::bring_forward(&ui).unwrap();
    assert!(backend.get_unsaved().is_empty());
    quit();
    close();
    assert!(!ui.window().is_visible() && backend.get_unsaved().is_empty());
    // without keep-running, closing the window asks too
    crate::glue::bring_forward(&ui).unwrap();
    keep.set(false);
    close();
    assert!(ui.window().is_visible() && backend.get_unsaved().contains(macro_name));
    by_label(&ui, "Keep open").invoke_accessible_default_action();
    assert!(backend.get_unsaved().is_empty() && quits.get() == 11);
    // a save still queued isn't lost: no question, and it quits once that has run
    save();
    backend.invoke_macro_save();
    close();
    assert!(backend.get_finishing() && backend.get_unsaved().is_empty());
    until("quit after the macro's save", || quits.get() == 12).await;
    assert!(!backend.get_macro_edit().dirty && backend.get_unsaved().is_empty());
    // what a driver reports, from the widget to the question: an edit, then its Save
    crate::glue::bring_forward(&ui).unwrap();
    let on_mouse = "• Mock Mouse: changes not saved to the mouse";
    let asked = || !backend.get_unsaved().is_empty();
    let keep_open = || by_label(&ui, "Keep open").invoke_accessible_default_action();
    select(&ui, "mock:mouse").await;
    set(&ui, "mock:mouse/dpi", "1600");
    close();
    until("asked about the mouse", asked).await;
    assert_eq!((&*backend.get_unsaved(), quits.get()), (on_mouse, 12));
    keep_open();
    press(&ui, "mock:mouse/save");
    close();
    until("quit after the mouse's save", || {
        quits.get() == 13 || asked()
    })
    .await;
    assert!(!asked(), "asked about saved changes");
    // the same with a refused write in between
    crate::glue::bring_forward(&ui).unwrap();
    select(&ui, "mock:keyboard").await;
    let red = slint::Color::from_rgb_u8(255, 0, 0);
    backend.invoke_set_led_color("mock:keyboard".into(), "keys".into(), 0, red);
    send_wrong(&ui, "keys");
    until("the refusal", || {
        devices(&ui)[0].state == crate::DeviceState::Refused
    })
    .await;
    close();
    until("asked about the key colours", asked).await;
    assert_eq!(
        backend.get_unsaved(),
        "• Mock Keyboard: key colours not applied"
    );
    keep_open();
    save();
    close();
    until("quit after the keyboard's save", || {
        quits.get() == 14 || asked()
    })
    .await;
    assert!(!asked(), "asked about saved colours");
    // a key of a grid, and what a driver reports, in one question
    crate::glue::bring_forward(&ui).unwrap();
    backend.invoke_grid_pick("mock:keyboard".into(), "dks".into(), 15);
    let cell = backend.get_grid_edit().cells.row_data(0).unwrap();
    backend.invoke_grid_set(0, if cell == 2 { 1 } else { 2 });
    assert!(backend.get_grid_edit().dirty);
    backend.invoke_set_value("mock:mouse".into(), "dpi".into(), 3200.0);
    close();
    until("asked about both", asked).await;
    assert_eq!(
        backend.get_unsaved(),
        format!("{on_mouse}\n• Mock Keyboard: changes to DKS actions, key Q")
    );
    assert_eq!(quits.get(), 14);
    // the answer drops the edits, not a write sent since (a scene from the tray); called off by
    // a show request, the next Quit asks again
    let quit_anyway = || by_label(&ui, "Quit anyway").invoke_accessible_default_action();
    let before = saves();
    save();
    quit_anyway();
    assert!(backend.get_finishing() && backend.get_unsaved().is_empty());
    crate::glue::bring_forward(&ui).unwrap();
    until("save ran", || saves() == before + 1).await;
    barrier(&ui).await;
    // an open pop-up closes first, so the question has the focus and takes the first click
    by_label(&ui, "About RGB GUI").invoke_accessible_default_action();
    until("About", || about(&ui).is_some()).await;
    quit();
    assert!(quits.get() == 14 && !backend.get_unsaved().is_empty());
    assert!(about(&ui).is_none());
    sleep(Duration::from_millis(50)).await;
    key(
        &ui,
        &slint::SharedString::from(slint::platform::Key::Escape),
    );
    assert!(backend.get_unsaved().is_empty(), "Escape after About");
    press(&ui, "mock:keyboard/reset");
    let confirm = || ElementHandle::find_by_accessible_label(&ui, "Confirm: Factory reset").next();
    until("the reset's question", || confirm().is_some()).await;
    quit();
    let at = middle(&by_label(&ui, "Quit anyway"));
    // the pointer's first move there starts the guard against a double-click (ConfirmBody)
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::PointerMoved { position: at });
    sleep(PAUSE).await;
    save();
    mouse(&ui, at, true);
    mouse(&ui, at, false);
    assert!(backend.get_unsaved().is_empty(), "the first click");
    assert_eq!(quits.get(), 14, "quit with a write queued");
    until("quit after the write", || quits.get() == 15).await;
    assert_eq!(saves(), before + 2);
    // Only the clicks meant for the pause after a move fell into it: one each after the banner
    // came and went. Any other would have tested nothing.
    assert_eq!(ui.get_ignored_presses(), 2, "presses lost in the pause");
}

async fn scrolling(ui: AppWindow, connection: crate::glue::Connection) {
    crate::glue::bring_forward(&ui).unwrap();
    let send = connection.sender();
    page_starts_at_top(&ui, || assert!(send(rgbgui::worker::Command::Refresh))).await;
    page_keeps_its_end(&ui).await;
    page_keys(&ui).await;
    device_list_follows(&ui).await;
    page_follows_the_cursor(&ui).await;
    click_keeps_the_page(&ui).await;
    popups_keep_the_page(&ui).await;
    glide_ends(&ui).await;
}

async fn cursor_and_sliders_steps() {
    let (ui, connection) = open();
    all_read(&ui).await;
    // A second window keeps the loop alive while the first hides.
    let keepalive = AppWindow::new().unwrap();
    keepalive.show().unwrap();
    refusal_keeps_cursor(&ui).await;
    long_banner_scrolls(&ui).await;
    pressed_button_stays(&ui).await;
    message_keeps_focus_in_sight(&ui).await;
    sliders(&ui).await;
    crate::glue::bring_forward(&ui).unwrap();
    select(&ui, "mock:motherboard").await;
    // a strip whose LED count is fixed (RAM) has no count to edit; one at its maximum has (#498)
    let strip = control(&ui, "mock:motherboard", "dled1");
    for (max, editable) in [(0.0, false), (strip.value, true), (strip.max, true)] {
        let strip = Control {
            max,
            ..strip.clone()
        };
        replace(&ui, "mock:motherboard", strip);
        assert!(find(&ui, "mock:motherboard/dled1/fill").is_some());
        let count = find(&ui, "mock:motherboard/dled1/count");
        assert_eq!(count.is_some(), editable, "of at most {max}");
    }
    // "Fill all" is off with no LEDs to fill
    for (value, on) in [(0.0, false), (strip.value, true)] {
        let strip = Control {
            value,
            ..strip.clone()
        };
        replace(&ui, "mock:motherboard", strip);
        let fill = element(&ui, "mock:motherboard/dled1/fill");
        assert_eq!(fill.accessible_enabled(), Some(on), "{value} LEDs");
    }
    // a press counts from the number sent last: before its reply, and after an earlier one's
    // (#508). The slow saves hold the replies back.
    let field = || {
        let e = element(&ui, "mock:motherboard/dled1/count");
        // the description is the hint "Press Enter to apply"
        let hint = e.accessible_description().unwrap_or_default();
        (e.accessible_value().unwrap().to_string(), hint.to_string())
    };
    let on_device = || control(&ui, "mock:motherboard", "dled1").value;
    let more = || {
        let label = format!("{}: increase LED count by 1", strip.label);
        let mut found = ElementHandle::find_by_accessible_label(&ui, &label);
        found.next().unwrap().invoke_accessible_default_action();
    };
    let first = on_device();
    let shows = |n: f32| ((first + n).to_string(), String::new());
    press(&ui, "mock:motherboard/save");
    more();
    assert_eq!(field(), shows(1.0));
    for _ in 0..5 {
        press(&ui, "mock:motherboard/save");
    }
    more();
    assert_eq!((field(), on_device()), (shows(2.0), first));
    until("the first press's reply", || on_device() == first + 1.0).await;
    assert_eq!(field(), shows(2.0));
    more();
    assert_eq!(field(), shows(3.0));
    until("the last press's reply", || on_device() == first + 3.0).await;
    assert_eq!(field(), shows(3.0));
    // a count the device refuses goes back to the device's
    let far = Control {
        max: 500.0,
        ..control(&ui, "mock:motherboard", "dled1")
    };
    replace(&ui, "mock:motherboard", far);
    set(&ui, "mock:motherboard/dled1/count", "300");
    assert_eq!(field().0, "300");
    until("the refusal", || field() == shows(3.0)).await;
    second_click_does_nothing(&ui).await;
    double_click_on_a_colour(&ui).await;
    lines_go_silently(&ui).await;
    open_list_waits(&ui).await;
    // the end of the app with About open over a text field: no panic (#470). About gives the focus
    // back when it goes with the window. To a field in the page, which goes later, Slint 1.19
    // panics over the size in rem; so About takes it to its button first (app-window.slint).
    press(&ui, "scenes");
    until("Scenes", || find(&ui, "scenes/save-name").is_some()).await;
    single_click(&ui, "scenes/save-name").await;
    let button = by_label(&ui, "About RGB GUI");
    button.single_click(PointerEventButton::Left).await;
    until("About", || about(&ui).is_some()).await;
    ui.hide().unwrap();
    let window = ui.as_weak();
    drop(ui);
    assert!(
        window.upgrade().is_none(),
        "something still holds the window"
    );
    connection.finish(Duration::from_secs(5));
    drop(keepalive);
}

/// The page follows the keyboard cursor in a key picture or LED strip that is taller than the
/// visible part of the page (#657).
async fn page_follows_the_cursor(ui: &AppWindow) {
    use slint::platform::Key;
    let size = ui.window().size();
    let small = |on: bool| {
        let px = on.then_some(i_slint_core::lengths::LogicalLength::new(29.33));
        i_slint_core::with_existing_context(|c| c.set_platform_default_font_size(px)).unwrap();
        let (w, h) = if on { (960.0, 440.0) } else { (1400.0, 6000.0) };
        ui.window().set_size(slint::LogicalSize::new(w, h));
    };
    let go = |k: Key, times: usize| {
        (0..times).for_each(|_| key(ui, &slint::SharedString::from(k)));
    };
    let shows = async |id: &str, at: &str| {
        let span = |e: &ElementHandle| {
            let y = e.absolute_position().y;
            (y, y + e.size().height)
        };
        until(at, || {
            // the list's pane is left of the page's
            let panes = ElementHandle::find_by_element_type_name(ui, "ScrollPane");
            let right = |e: &ElementHandle| e.absolute_position().x;
            let page = panes.max_by(|a, b| right(a).total_cmp(&right(b))).unwrap();
            let (top, bottom) = span(&page);
            find(ui, id).is_some_and(|e| {
                let (from, to) = span(&e);
                from >= top - 0.5 && to <= bottom + 0.5
            })
        })
        .await;
    };

    small(false);
    select(ui, "mock:motherboard").await;
    let count = control(ui, "mock:motherboard", "dled1").value;
    let leds = async |n: f32| {
        set(ui, "mock:motherboard/dled1/count", &n.to_string());
        until("the LED count", || {
            control(ui, "mock:motherboard", "dled1").value == n
        })
        .await;
    };
    leds(120.0).await;
    let first = element(ui, "mock:motherboard/dled1/0");
    sleep(PAUSE).await;
    first.single_click(PointerEventButton::Left).await;
    small(true);
    go(Key::RightArrow, 119);
    shows("mock:motherboard/dled1/119", "the last LED").await;
    go(Key::LeftArrow, 119);
    shows("mock:motherboard/dled1/0", "the first LED").await;
    go(Key::Tab, 1);
    sleep(Duration::from_millis(500)).await; // Slint scrolls smoothly to what gains the focus
    go(Key::Backtab, 1);
    shows("mock:motherboard/dled1/0", "back with Shift+Tab").await;
    small(false);
    leds(count).await;

    select(ui, "mock:keyboard").await;
    let keys: Vec<_> = control(ui, "mock:keyboard", "keys").keys.iter().collect();
    let id = |i: usize| format!("mock:keyboard/keys/{}", keys[i].led);
    let bottom = keys.iter().map(|k| k.y).fold(0.0, f32::max);
    let last = keys.iter().position(|k| k.y == bottom).unwrap();
    let first = element(ui, &id(0));
    sleep(PAUSE).await;
    first.single_click(PointerEventButton::Left).await;
    small(true);
    go(Key::DownArrow, 6);
    go(Key::LeftArrow, 20);
    shows(&id(last), "the last row").await;
    go(Key::UpArrow, 6);
    go(Key::LeftArrow, 20);
    shows(&id(0), "the first key").await;
    small(false);
    ui.window().set_size(size);
}

/// A click on a key or an LED gives the picture the focus. With the picture's last row below the
/// window's edge, the page stays where it is, so that a second click hits the same one.
async fn click_keeps_the_page(ui: &AppWindow) {
    let size = ui.window().size();
    let count = control(ui, "mock:motherboard", "dled1").value;
    let keys = control(ui, "mock:keyboard", "keys").keys;
    let lowest = keys.iter().max_by(|a, b| a.y.total_cmp(&b.y)).unwrap().led;
    let first = keys.iter().next().unwrap().led;
    for (device, picture, first, last) in [
        ("mock:motherboard", "dled1", 0, 119),
        ("mock:keyboard", "keys", first, lowest),
    ] {
        (ui.window()).set_size(slint::LogicalSize::new(1400.0, 6000.0));
        select(ui, device).await;
        if device == "mock:motherboard" {
            set(ui, "mock:motherboard/dled1/count", "120");
            until("120 LEDs", || control(ui, device, picture).value == 120.0).await;
        }
        (ui.window()).set_size(slint::LogicalSize::new(960.0, 460.0));
        let y = |led: i32| {
            find(ui, &format!("{device}/{picture}/{led}")).map(|e| e.absolute_position().y)
        };
        let scroll = |delta_y| {
            let position = slint::LogicalPosition::new(700.0, 400.0);
            let event = slint::platform::WindowEvent::PointerScrolled {
                position,
                delta_x: 0.0,
                delta_y,
            };
            ui.window().dispatch_event(event);
        };
        // only what is in view is found; the page ends at 436
        until("the last row", || {
            y(last).is_some() || {
                scroll(-20.0);
                false
            }
        })
        .await;
        scroll(430.0 - y(last).unwrap());
        until("the last row cut", || {
            y(last).is_some_and(|y| (y - 430.0).abs() < 0.5)
        })
        .await;
        let at = y(first).expect("the first row in view");
        assert!(at > 150.0, "{device}: the first row is cut at {at}");
        sleep(PAUSE).await;
        element(ui, &format!("{device}/{picture}/{first}"))
            .single_click(PointerEventButton::Left)
            .await;
        sleep(Duration::from_millis(500)).await; // Slint scrolls smoothly to what gains the focus
        assert_eq!(y(first), Some(at), "{device}: the click scrolled the page");
    }
    ui.window()
        .set_size(slint::LogicalSize::new(1400.0, 6000.0));
    select(ui, "mock:motherboard").await;
    set(ui, "mock:motherboard/dled1/count", &count.to_string());
    until("the LED count", || {
        control(ui, "mock:motherboard", "dled1").value == count
    })
    .await;
    ui.window().set_size(size);
}

/// A pop-up that closes gives the focus back to the control that opened it, and the page stays:
/// also when a key opened it out of sight, and for About, opened with the mouse (#907).
async fn popups_keep_the_page(ui: &AppWindow) {
    const MODE: &str = "mock:keyboard/mode";
    let size = ui.window().size();
    let page_y = || ui.global::<Backend>().get_page_y();
    select(ui, "mock:keyboard").await;
    (ui.window()).set_size(slint::LogicalSize::new(1100.0, 600.0));
    let away = async || {
        let position = slint::LogicalPosition::new(700.0, 400.0);
        let event = slint::platform::WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y: -500.0,
        };
        ui.window().dispatch_event(event);
        until("the drop-down out of sight", || find(ui, MODE).is_none()).await;
        sleep(PAUSE).await;
        page_y()
    };
    let list = || {
        let mut found = ElementHandle::find_by_element_type_name(ui, "OptionList");
        found.next()
    };
    single_click(ui, MODE).await;
    until("the list", || list().is_some()).await;
    key(ui, "\u{1b}");
    until("no list", || list().is_none()).await;

    // the key brings the drop-down back, and closing its list moves nothing more
    away().await;
    key(
        ui,
        &slint::SharedString::from(slint::platform::Key::DownArrow),
    );
    let at = page_y();
    until("the list", || list().is_some()).await;
    assert!(find(ui, MODE).is_some(), "the list opened out of sight");
    key(ui, "\u{1b}");
    until("no list", || list().is_none()).await;
    sleep(PAUSE).await;
    assert_eq!(page_y(), at, "the closed list scrolled the page");

    let at = away().await;
    let button = by_label(ui, "About RGB GUI");
    button.single_click(PointerEventButton::Left).await;
    until("About", || about(ui).is_some()).await;
    key(ui, "\u{1b}");
    until("no About", || about(ui).is_none()).await;
    sleep(PAUSE).await;
    assert_eq!(page_y(), at, "closing About scrolled the page");
    key(ui, "\n");
    until("About from its button again", || about(ui).is_some()).await;
    key(ui, "\u{1b}");
    until("no About", || about(ui).is_none()).await;

    // a resize brings back only a control that was in sight (#1022)
    ui.global::<Backend>().set_page_y(0.0);
    single_click(ui, MODE).await;
    until("the list", || list().is_some()).await;
    key(ui, "\u{1b}");
    until("no list", || list().is_none()).await;
    let resize = |width: f32, height: f32| {
        let was = crate::glue::place(ui).unwrap();
        ui.window().set_size(slint::LogicalSize::new(width, height));
        let slints = page_y();
        crate::glue::keep_place(ui, was);
        slints
    };
    let e = element(ui, MODE);
    let low = e.absolute_position().y + e.size().height - 10.0;
    let slints = resize(1100.0, low);
    assert!(slints < 0.0, "Slint didn't scroll to the drop-down");
    assert_eq!(page_y(), -10.0, "it isn't wholly in sight");
    resize(1100.0, 600.0);
    let at = away().await;
    for (width, height) in [(1100.0, 500.0), (960.0, 500.0), (1100.0, 600.0)] {
        assert_ne!(resize(width, height), at, "Slint left the page alone");
        assert_eq!(page_y(), at, "{width}x{height} scrolled the page");
    }
    // a slider has its focus in a corner without a size: the whole of it stays in sight (#1052),
    // also where the lines above it wrap anew, but not in a window lower than itself
    ui.global::<Backend>().set_page_y(0.0);
    resize(1100.0, 900.0);
    let brightness = "mock:keyboard/brightness";
    single_click(ui, brightness).await;
    let end = || {
        let e = element(ui, brightness);
        e.absolute_position().y + e.size().height
    };
    let pane = 24.0 + 2.0; // under the page, and the ring around the slider
    let from = end() + pane + 2.0;
    resize(1100.0, from);
    assert_eq!(page_y(), 0.0, "in sight, it scrolled the page");
    // at once, and in small steps as an edge is dragged
    for step in [40.0, 3.0] {
        resize(1100.0, from);
        ui.global::<Backend>().set_page_y(0.0);
        for n in 1..=(40.0 / step) as i32 {
            resize(1100.0, from - n as f32 * step);
            let low = ui.window().size().height as f32;
            assert!(end() <= low - pane + 1.0, "{} of {low}: cut off", end());
        }
        assert!(page_y() > -45.0, "{} is further than it needs", page_y());
    }
    // narrower, the lines above it take more room (#1209)
    let shown = ui.global::<Backend>().get_devices();
    let rows = (shown.iter().find(|d| d.id == "mock:keyboard").unwrap()).controls;
    let mode = rows.iter().position(|c| c.id == "mode").unwrap();
    let usual = rows.row_data(mode).unwrap();
    let help = "Many words that wrap in a narrow window. ".repeat(6).into();
    let long = Control {
        help,
        ..usual.clone()
    };
    rows.set_row_data(mode, long);
    resize(1600.0, 900.0);
    ui.global::<Backend>().set_page_y(0.0);
    let low = end() + pane + 2.0;
    resize(1600.0, low);
    assert_eq!(page_y(), 0.0, "in sight, it scrolled the page");
    resize(960.0, low);
    assert!(page_y() < -10.0, "the lines above it didn't wrap");
    assert!(end() <= low - pane + 1.0, "{} of {low}: cut off", end());
    rows.set_row_data(mode, usual);
    // in a window without room for all of it, its top
    resize(1100.0, from);
    let e = element(ui, brightness);
    let top = e.absolute_position().y;
    ui.global::<Backend>().set_page_y(0.0);
    let first = element(ui, MODE).absolute_position().y;
    resize(1100.0, first + pane + e.size().height / 2.0);
    let now = element(ui, brightness).absolute_position().y;
    assert!(now < top && now >= first - pane, "its top is at {now}");
    resize(1100.0, 600.0);
    ui.global::<Backend>().set_page_y(0.0);
    single_click(ui, MODE).await;
    until("the list", || list().is_some()).await;
    key(ui, "\u{1b}");
    until("no list", || list().is_none()).await;
    let at = away().await;
    // nor does showing the window, also when a second click comes before the first frame
    let shown = || {
        let (was, _) = crate::glue::PLACE.take().unwrap();
        crate::glue::keep_place(ui, was);
        page_y()
    };
    crate::glue::PLACE.take(); // an earlier step's: no redraw uses it up here
    crate::glue::bring_forward(ui).unwrap();
    crate::glue::bring_forward(ui).unwrap();
    assert_eq!(shown(), at, "a double click on the tray scrolled the page");
    // nor sideways, in a tile that is narrower than the page
    let page_x = || ui.global::<Backend>().get_page_x();
    resize(646.0, 600.0);
    assert_eq!((page_x(), page_y()), (0.0, at), "out of sight, it moved");
    resize(1100.0, 600.0);
    ui.global::<Backend>().set_page_y(0.0);
    resize(646.0, 600.0);
    assert!(page_x() < 0.0, "in sight, the drop-down was cut off");
    sleep(PAUSE).await; // the pane sees its new width
    resize(1100.0, 600.0);
    until("the page back at the left", || page_x() == 0.0).await;
    // maximized, it is shown in its usual size first: a control in sight only later stays there
    let usual = slint::LogicalSize::new(1100.0, low);
    crate::glue::SIZE.set(Some(usual));
    ui.window().set_maximized(true);
    crate::glue::bring_forward(ui).unwrap();
    let window = ui.window().size().to_logical(ui.window().scale_factor());
    assert_eq!(window.height, usual.height.round());
    assert_eq!(shown(), 0.0, "the usual size scrolled the page");
    resize(1100.0, 600.0);
    assert_eq!(page_y(), 0.0, "maximized again, the page moved");
    ui.window().set_maximized(false);
    crate::glue::SIZE.set(None);
    ui.global::<Backend>().set_page_y(0.0);
    // a text field clips its text: out of the page's sight, that isn't where the page ends
    resize(1100.0, 6000.0);
    sleep(PAUSE).await;
    let field = || by_label(ui, "Search Layer 1 actions");
    field().single_click(PointerEventButton::Left).await;
    let low = field().absolute_position().y - 10.0;
    resize(1100.0, low);
    let (top, height) = (field().absolute_position().y, field().size().height);
    assert!(page_y() < 0.0, "the field is out of sight");
    assert!(
        top > low - 100.0 && top + height <= low - 23.0,
        "{top} of {low}"
    );
    // too low for any of the page: it waits in the page's pane, under the window's edge
    resize(1100.0, 60.0);
    let (top, height) = (field().absolute_position().y, field().size().height);
    assert!(
        top > 80.0 && top + height <= 136.0,
        "{top} isn't in the pane"
    );
    resize(1100.0, 700.0);
    // narrower than the page (#1082): the start of a field that's too wide stays where it is, and
    // what's cut off at a side still stays in sight from top to bottom
    let clear = || by_label(ui, "Clear the key selection for Layer 1");
    let window = i_slint_core::window::WindowInner::from_pub(ui.window());
    let has_focus = |e: ElementHandle| {
        let item = window.focus_item.borrow().upgrade().unwrap();
        let (at, e) = (
            item.map_to_window(item.geometry().origin),
            e.absolute_position(),
        );
        (e.x..e.x + 20.0).contains(&at.x) && (e.y..e.y + 20.0).contains(&at.y)
    };
    for (what, control) in [("field", &field as &dyn Fn() -> _), ("button", &clear)] {
        resize(1100.0, 6000.0);
        ui.global::<Backend>().set_page_y(0.0);
        field().single_click(PointerEventButton::Left).await;
        for _ in 0..9 {
            if !has_focus(control()) {
                key(ui, "\t"); // a click doesn't give a button the focus
            }
        }
        assert!(has_focus(control()), "the {what} hasn't the focus");
        let y = control().absolute_position().y;
        ui.global::<Backend>().set_page_y(500.0 - y);
        resize(1100.0, 700.0);
        resize(646.0, 700.0);
        let x = ui.global::<Backend>().get_page_x();
        assert_eq!(x < 0.0, what == "button", "{what}: the page is at {x}");
        // as after Tab, which doesn't scroll sideways
        ui.global::<Backend>().set_page_x(0.0);
        let right = control().absolute_position().x + control().size().width;
        assert!(right > 646.0 - 24.0, "the {what} isn't cut off: {right}");
        let low = control().absolute_position().y + control().size().height - 10.0;
        resize(646.0, low);
        let end = control().absolute_position().y + control().size().height;
        // above the bar, which is 14 px high (#1094)
        assert!(end <= low - 37.0, "the {what} ends at {end} of {low}");
        assert_eq!(ui.global::<Backend>().get_page_x(), 0.0, "{what}: sideways");
    }
    // the bar under the page still scrolls it
    use slint::platform::WindowEvent::{PointerMoved, PointerPressed, PointerReleased};
    resize(646.0, 500.0);
    let [from, to] = [330.0, 400.0].map(|x| slint::LogicalPosition::new(x, 500.0 - 24.0 - 7.0));
    let button = PointerEventButton::Left;
    for event in [
        PointerMoved { position: from },
        PointerPressed {
            position: from,
            button,
        },
        PointerMoved { position: to },
        PointerReleased {
            position: to,
            button,
        },
    ] {
        ui.window().dispatch_event(event);
    }
    let x = ui.global::<Backend>().get_page_x();
    assert!(x < -70.0, "the bar moved the page to {x}");
    resize(646.0, 480.0);
    assert_eq!(ui.global::<Backend>().get_page_x(), x, "it didn't stay");
    ui.global::<Backend>().set_page_x(0.0);
    resize(1100.0, 700.0);
    ui.global::<Backend>().set_page_y(0.0);
    ui.window().set_size(size);
}

/// A page that glides on after a quick scroll by touch doesn't take the next one along (#907).
async fn glide_ends(ui: &AppWindow) {
    use i_slint_core::input::TouchPhase::{self, Ended, Moved, Started};
    let size = ui.window().size();
    let page_y = || ui.global::<Backend>().get_page_y();
    select(ui, "mock:keyboard").await;
    (ui.window()).set_size(slint::LogicalSize::new(1100.0, 600.0));
    let finger = |y: f32, phase: TouchPhase| {
        let touch = i_slint_core::platform::InternalEvent::Touch {
            id: 0,
            position: i_slint_core::lengths::LogicalPoint::new(300.0, y),
            phase,
            event_time: None,
            history: Default::default(),
        };
        (ui.window()).dispatch_event(slint::platform::WindowEvent::internal(touch));
    };
    let flick = async || {
        finger(500.0, Started);
        for step in 1..=10 {
            sleep(Duration::from_millis(8)).await;
            finger(500.0 - 25.0 * step as f32, Moved);
        }
        finger(250.0, Ended);
        page_y()
    };
    let from = flick().await;
    sleep(Duration::from_secs(2)).await;
    let glided = from - page_y();
    assert!(glided > 100.0, "the page glides on by {glided} only");
    ui.global::<Backend>().set_page_y(0.0);
    flick().await;
    select(ui, "mock:mouse").await;
    sleep(Duration::from_secs(2)).await;
    assert_eq!(page_y(), 0.0, "the glide moved the next page");
    ui.window().set_size(size);
}

/// After a refused change the LED strip and the key picture have the focus again, on the same LED
/// or key, and so do "Fill all" and the key grid's Apply (#921).
async fn refusal_keeps_cursor(ui: &AppWindow) {
    use slint::platform::Key;
    let backend = ui.global::<Backend>();
    let press_key = |k: Key| key(ui, &slint::SharedString::from(k));
    let turn = || sleep(Duration::from_millis(50)); // `changed` handlers run on the next turn
    let size = ui.window().size();
    (ui.window()).set_size(slint::LogicalSize::new(1400.0, 6000.0));
    let red = slint::Color::from_rgb_u8(201, 2, 3);

    let count = control(ui, "mock:motherboard", "dled1").value;
    let far = Control {
        max: 500.0,
        ..control(ui, "mock:motherboard", "dled1")
    };
    let board = || {
        let all = devices(ui);
        let board = all.iter().find(|d| d.id == "mock:motherboard").unwrap();
        board.state == crate::DeviceState::Refused
    };
    for fill in [false, true] {
        select(ui, "mock:motherboard").await;
        let swatch = || by_label(ui, "D_LED1 brush colour");
        let brush = swatch().accessible_value().unwrap();
        set(ui, "mock:motherboard/dled1/count", &count.to_string());
        until("no refusal", || !board()).await;
        frame(ui);
        sleep(PAUSE).await; // the page moved as the banner went
        single_click(ui, "mock:motherboard/dled1/3").await;
        if fill {
            press_key(Key::Backtab);
        }
        turn().await;
        swatch().set_accessible_value("#c90203");
        replace(ui, "mock:motherboard", far.clone());
        set(ui, "mock:motherboard/dled1/count", "300");
        until("refused", board).await;
        frame(ui);
        turn().await;
        key(ui, " ");
        let painted = || -> Vec<usize> {
            let colors = control(ui, "mock:motherboard", "dled1").colors;
            (0..colors.row_count())
                .filter(|i| colors.row_data(*i) == Some(red))
                .collect()
        };
        match fill {
            false => assert_eq!(painted(), [3], "the strip lost its cursor"),
            true => until("Fill all", || painted().len() == count as usize).await,
        }
        swatch().set_accessible_value(brush);
    }
    // the count itself, typed (#964)
    set(ui, "mock:motherboard/dled1/count", &count.to_string());
    until("no refusal", || !board()).await;
    frame(ui);
    sleep(PAUSE).await;
    let field = || element(ui, "mock:motherboard/dled1/count");
    field().single_click(PointerEventButton::Left).await;
    let again = far.clone();
    replace(ui, "mock:motherboard", far);
    key(ui, &slint::SharedString::from(Key::End));
    key(ui, "0"); // ten times as many
    key(ui, "\n");
    until("refused", board).await;
    frame(ui);
    turn().await;
    let shown = || field().accessible_value().unwrap().to_string();
    assert_eq!(shown(), count.to_string());
    key(ui, "7");
    assert!(shown().contains('7'), "the LED count lost the focus");
    // sent with Tab, the button after it has the focus
    set(ui, "mock:motherboard/dled1/count", &count.to_string());
    until("no refusal", || !board()).await;
    frame(ui);
    sleep(PAUSE).await;
    field().single_click(PointerEventButton::Left).await;
    replace(ui, "mock:motherboard", again);
    press_key(Key::End);
    key(ui, "0");
    press_key(Key::Tab);
    until("refused", board).await;
    frame(ui);
    turn().await;
    let focused = backend.get_focused();
    assert_eq!(focused, "mock:motherboard/dled1/count/-10");
    press_key(Key::Return);
    until("ten fewer", || {
        control(ui, "mock:motherboard", "dled1").value == count - 10.0
    })
    .await;
    set(ui, "mock:motherboard/dled1/count", &count.to_string());
    until("no refusal", || !board()).await;

    select(ui, "mock:keyboard").await;
    let brush = backend.get_key_brush();
    let q = control(ui, "mock:keyboard", "keys").keys;
    let q = q.iter().find(|k| k.label == "Q").unwrap().led;
    for fill in [false, true] {
        accepted(ui).await;
        single_click(ui, &format!("mock:keyboard/keys/{q}")).await;
        if fill {
            press_key(Key::Backtab);
        }
        turn().await;
        refuse_own(ui, "keys").await;
        backend.set_key_brush(red);
        key(ui, " ");
        let keys = || control(ui, "mock:keyboard", "keys").keys;
        let painted = || -> Vec<i32> {
            let red = |k: &crate::Key| k.color == red;
            keys().iter().filter(red).map(|k| k.led).collect()
        };
        match fill {
            false => assert_eq!(painted(), [q], "the keys lost their cursor"),
            true => until("Fill all", || painted().len() == keys().row_count()).await,
        }
        backend.set_key_brush(brush);
    }

    // the keys selected in a key map and the action picked for them serve the next try
    accepted(ui).await;
    let action = || {
        let keys = control(ui, "mock:keyboard", "layer1").keys;
        keys.row_data(7).unwrap().text
    };
    by_label(ui, "Clear the key selection for Layer 1").invoke_accessible_default_action();
    press(ui, "mock:keyboard/layer1/7");
    set_by_label(ui, "Search Layer 1 actions", "vol -");
    list_item(ui, "Vol -").invoke_accessible_default_action();
    refuse_own(ui, "layer1").await;
    assert_ne!(action(), "Vol -");
    let apply = by_label(
        ui,
        "Apply the picked action to the keys selected in Layer 1",
    );
    assert_eq!(apply.accessible_enabled(), Some(true), "the picks are gone");
    apply.invoke_accessible_default_action();
    until("the picked action", || action() == "Vol -").await;

    // a click on a key of the map whose "Apply" has the focus
    accepted(ui).await;
    let modes = || control(ui, "mock:keyboard", "key-mode").keys;
    let q = modes().iter().find(|k| k.label == "Q").unwrap().led;
    single_click(ui, &format!("mock:keyboard/key-mode/{q}")).await;
    let value_box = by_label(ui, "Key mode for selected keys");
    value_box.single_click(PointerEventButton::Left).await;
    press_key(Key::Escape);
    press_key(Key::Tab);
    turn().await;
    let w = modes().iter().find(|k| k.label == "W").unwrap().led;
    single_click(ui, &format!("mock:keyboard/key-mode/{w}")).await;
    turn().await;
    refuse(ui).await;
    key(ui, " ");
    let marked: Vec<_> = modes()
        .iter()
        .filter(|k| k.selected)
        .map(|k| k.led)
        .collect();
    // both were selected, and Space took the clicked one out again
    assert_eq!(marked, [q], "the clicked key lost the focus");
    by_label(ui, "Clear the key selection for Key mode").invoke_accessible_default_action();

    // Apply in the key grid, with a hold that never ends: with Return, and with a click while a
    // cell has the focus
    for click in [false, true] {
        accepted(ui).await;
        press(ui, "mock:keyboard/dks/15");
        backend.invoke_grid_set(5, 3);
        turn().await;
        single_click(ui, "mock:keyboard/dks/15/3/3").await; // its list opens
        press_key(Key::Escape);
        // 100 ms first, so the cells and the button go off while it applies
        backend.invoke_trigger("mock:keyboard".into(), "save".into());
        if click {
            single_click(ui, "mock:keyboard/dks/apply").await;
        } else {
            press_key(Key::Tab);
            turn().await;
            press_key(Key::Return);
        }
        until("refused", || keyboard_refused(ui)).await;
        frame(ui);
        turn().await;
        assert!(backend.get_grid_edit().dirty);
        press_key(Key::Tab);
        press_key(Key::Return); // Discard is next
        assert!(
            !backend.get_grid_edit().dirty,
            "Apply lost the focus, clicked: {click}"
        );
    }
    accepted(ui).await;
    ui.window().set_size(size);
}

/// A state message too long for its banner is a Tab stop, for Page Up and Page Down (#921).
async fn long_banner_scrolls(ui: &AppWindow) {
    use slint::platform::Key;
    const STOP: &str = "status:mock:keyboard/message";
    let press_key = |k: Key| key(ui, &slint::SharedString::from(k));
    let size = ui.window().size();
    select(ui, "mock:keyboard").await;
    ui.global::<Backend>().set_page_y(0.0);
    (ui.window()).set_size(slint::LogicalSize::new(960.0, 440.0));
    barrier(ui).await;
    let list = ui.global::<Backend>().get_devices();
    let row = devices(ui)
        .iter()
        .position(|d| d.id == "mock:keyboard")
        .unwrap();
    let device = list.row_data(row).unwrap();
    let say = |message: &str| {
        list.set_row_data(
            row,
            crate::Device {
                state: crate::DeviceState::Error,
                message: message.into(),
                ..device.clone()
            },
        );
    };
    let long = "A long message that says what to do. ".repeat(40);
    // only the banner's: nothing else on the page has the focus here
    let ring = || {
        let mut found = ElementHandle::find_by_element_type_name(ui, "FocusRing");
        found.any(|e| e.size().width > 400.0)
    };
    say("Short.");
    frame(ui);
    sleep(PAUSE).await;
    assert!(find(ui, STOP).is_none(), "a stop for a short message");
    say(&long);
    frame(ui);
    sleep(PAUSE).await;
    press(ui, "device:mock:keyboard");
    let text = || {
        let mut found = ElementHandle::find_by_element_id(ui, "StateBanner::message");
        found.next().unwrap().absolute_position().y
    };
    let top = text();
    let page_y = ui.global::<Backend>().get_page_y();
    press_key(Key::Tab); // About
    press_key(Key::Tab);
    sleep(PAUSE).await;
    assert!(ring(), "Tab doesn't stop at the message");
    assert_eq!(text(), top, "the focus scrolled the message");
    press_key(Key::PageDown);
    until("the message scrolled", || text() < top).await;
    press_key(Key::PageUp);
    until("the message at its top", || text() == top).await;
    assert_eq!(ui.global::<Backend>().get_page_y(), page_y);
    // the ring goes with the stop, and doesn't come back with the next long message
    for message in ["Short.", &long] {
        say(message);
        frame(ui);
        sleep(PAUSE).await;
        assert!(
            !ring(),
            "a ring without the focus: {} letters",
            message.len()
        );
    }
    list.set_row_data(row, device);
    ui.window().set_size(size);
}

/// Another device's page starts at its top, however far the one before was scrolled; a refresh of
/// the same device moves nothing (#622).
async fn page_starts_at_top(ui: &AppWindow, refresh: impl Fn()) {
    const FIRST: &str = "mock:mouse/dpi";
    let size = ui.window().size();
    (ui.window()).set_size(slint::LogicalSize::new(1100.0, 440.0));
    let y = |id: &str| find(ui, id).map(|e| e.absolute_position().y);
    let scroll = |delta_y| {
        let position = slint::LogicalPosition::new(700.0, 400.0);
        let event = slint::platform::WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y,
        };
        ui.window().dispatch_event(event);
    };
    select(ui, "mock:mouse").await;
    let top = y(FIRST);
    select(ui, "mock:keyboard").await;
    let keyboard = y("mock:keyboard/mode");
    scroll(-300.0);
    until("the page scrolled", || y("mock:keyboard/mode") != keyboard).await;
    press(ui, "device:mock:mouse");
    until("the mouse's page at its top", || y(FIRST) == top).await;
    scroll(-20.0);
    until("the page scrolled", || y(FIRST) != top).await;
    let scrolled = y(FIRST);
    refresh();
    let nkro = || control(ui, "mock:keyboard", "nkro").on;
    let on = nkro();
    ui.global::<Backend>()
        .invoke_set_toggle("mock:keyboard".into(), "nkro".into(), !on);
    until("the refresh before it", || nkro() != on).await;
    sleep(Duration::from_millis(50)).await; // `changed` handlers run on the next turn
    assert_eq!(y(FIRST), scrolled, "a refresh scrolled the page");
    // and with the Scenes page between them, which makes the device page anew
    for device in ["mock:keyboard", "mock:mouse"] {
        select(ui, "mock:keyboard").await;
        scroll(-300.0);
        until("the page scrolled", || y("mock:keyboard/mode") != keyboard).await;
        press(ui, "scenes");
        until("Scenes", || find(ui, "scenes/kind").is_some()).await;
        press(ui, &format!("device:{device}"));
        let (id, at) = match device {
            "mock:mouse" => (FIRST, top),
            _ => ("mock:keyboard/mode", keyboard),
        };
        until("the page at its top after Scenes", || y(id) == at).await;
    }
    // nor moved to the left, in a tile that both pages are too wide for (#1054)
    (ui.window()).set_size(slint::LogicalSize::new(560.0, 440.0));
    let page_x = || ui.global::<Backend>().get_page_x();
    for (device, other) in [("mouse", "keyboard"), ("keyboard", "mouse")] {
        select(ui, &format!("mock:{device}")).await;
        ui.global::<Backend>().set_page_x(-1000.0);
        until("the page at its right end", || page_x() > -1000.0).await;
        assert!(page_x() < -10.0, "the {device}'s page fits: {}", page_x());
        press(ui, &format!("device:mock:{other}"));
        until(&format!("the {other}'s page at its left"), || {
            page_x() == 0.0
        })
        .await;
    }
    select(ui, "mock:mouse").await;
    // the label and the value leave a slider some room there (#1115)
    let width = element(ui, "mock:mouse/dpi").size().width;
    assert!(width > 40.0, "the slider is {width} px wide");
    ui.window().set_size(size);
}

/// #1076: a row above an open list goes, and its box with it out of sight: it still has the focus
/// once the list closes.
async fn a_list_gives_the_focus_back(ui: &AppWindow) {
    let backend = ui.global::<Backend>();
    let size = ui.window().size();
    select(ui, "mock:keyboard").await;
    barrier(ui).await; // no reply of the worker's comes later
    ui.window().set_size(slint::LogicalSize::new(1100.0, 600.0));
    sleep(PAUSE).await;
    let rows = devices(ui).into_iter().find(|d| d.id == "mock:keyboard");
    let rows = rows.unwrap().controls;
    let rows = rows.as_any().downcast_ref::<VecModel<Control>>().unwrap();
    let above = rows.iter().position(|c| c.id == "keys").unwrap();
    let keys = rows.row_data(above).unwrap();
    let id = "mock:keyboard/mode@2";
    let list = Control {
        id: "mode@2".into(),
        ..control(ui, "mock:keyboard", "mode")
    };
    rows.insert(above + 1, list);
    frame(ui);
    for outside in [false, true] {
        let top = element(ui, id).absolute_position().y;
        backend.set_page_y(backend.get_page_y() + 150.0 - top);
        sleep(PAUSE).await;
        single_click(ui, id).await;
        let open = || {
            let mut options = ElementHandle::find_by_accessible_label(ui, "Static");
            options.next().is_some()
        };
        assert!(open(), "the list didn't open");
        rows.remove(above); // the box went out of sight then, and wasn't focused again
        frame(ui);
        sleep(PAUSE).await;
        if outside {
            let at = slint::LogicalPosition::new(1090.0, 5.0);
            mouse(ui, at, true);
            mouse(ui, at, false);
        } else {
            crate::glue::close_popups(ui);
        }
        assert!(!open());
        sleep(Duration::from_millis(50)).await; // `changed has-focus` runs on the next turn
        assert_eq!(backend.get_focused(), id, "outside: {outside}");
        rows.insert(above, keys.clone());
        frame(ui);
    }
    rows.remove(above + 1);
    backend.set_page_y(0.0);
    ui.window().set_size(size);
    sleep(PAUSE).await;
}

/// The page never stands beyond its end when the window grows or rows go, but rows that are
/// exchanged for others, as with another picture of the keys, leave it where it is.
async fn page_keeps_its_end(ui: &AppWindow) {
    let backend = ui.global::<Backend>();
    let size = ui.window().size();
    let tall = |h: f32| {
        ui.window().set_size(slint::LogicalSize::new(1100.0, h));
        frame(ui);
    };
    select(ui, "mock:keyboard").await;
    tall(600.0);
    barrier(ui).await; // no reply of the worker's comes later
    let rows = devices(ui).into_iter().find(|d| d.id == "mock:keyboard");
    let rows = rows.unwrap().controls;
    let rows = rows.as_any().downcast_ref::<VecModel<Control>>().unwrap();
    let settled = async || {
        frame(ui);
        sleep(Duration::from_millis(600)).await;
        backend.get_page_y()
    };
    let to_end = async || {
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(1050.0, 400.0),
                delta_x: 0.0,
                delta_y: -99999.0,
            });
        settled().await
    };
    let end = to_end().await;
    assert!(end < -1000.0, "the page ends at {end}");

    let i = rows.iter().position(|c| c.id == "keys").unwrap();
    let keys = rows.row_data(i).unwrap();
    rows.remove(i);
    let other = Control {
        id: "keys@2".into(),
        ..keys.clone()
    };
    rows.insert(i, other);
    sleep(Duration::from_millis(1)).await; // `changed` handlers run before the next frame
    assert_eq!(settled().await, end, "exchanged rows moved the page");

    rows.remove(i);
    let shorter = settled().await;
    assert!(shorter > end + 50.0, "the page stands beyond its end");
    assert_eq!(to_end().await, shorter);
    rows.insert(i, keys);
    settled().await;

    let end = to_end().await;
    key(ui, &slint::SharedString::from(slint::platform::Key::Tab)); // a control has the focus
    assert_eq!(to_end().await, end);
    let was = crate::glue::place(ui).unwrap();
    tall(800.0);
    let taller = settled().await;
    assert!((taller - end - 200.0).abs() < 1.0, "from {end} to {taller}");
    // also when the app puts it back only then, as the first frame came late
    crate::glue::keep_place(ui, was);
    assert_eq!(backend.get_page_y(), end);
    assert_eq!(settled().await, taller, "an empty strip under the page");
    backend.set_page_y(0.0);
    ui.window().set_size(size);
}

/// The message of a refusal takes its height from the page: a focused control that was wholly in
/// sight stays so (#1126), with its row kept or built anew, and the page stays for any other.
async fn message_keeps_focus_in_sight(ui: &AppWindow) {
    use slint::platform::Key;
    const LOW: f32 = 670.0;
    let backend = ui.global::<Backend>();
    let size = ui.window().size();
    let height = |h: f32| ui.window().set_size(slint::LogicalSize::new(1100.0, h));
    backend.invoke_macro_open("mock:keyboard".into(), "macros".into(), 0);
    backend.invoke_macro_insert(0, 3);
    for (id, control) in [("macros/save", "macros"), ("save", "save"), ("save", "")] {
        let id = format!("mock:keyboard/{id}");
        let end = || {
            let e = element(ui, &id);
            e.absolute_position().y + e.size().height
        };
        height(6000.0);
        backend.set_page_y(0.0);
        frame(ui);
        // the button takes the focus from a click, "Save macro" from Tab
        let clicked = if control == "macros" {
            "mock:keyboard/macros/add-kind"
        } else {
            &id
        };
        single_click(ui, clicked).await;
        key(ui, &slint::SharedString::from(Key::Escape));
        if control == "macros" {
            for _ in 0..3 {
                key(ui, &slint::SharedString::from(Key::Tab)); // Add step, Repeat, Save
            }
        }
        sleep(PAUSE).await;
        assert_eq!(backend.get_focused(), id);
        for (low, in_sight) in [(LOW - 30.0, true), (LOW + 200.0, false)] {
            height(6000.0);
            backend.set_page_y(0.0);
            frame(ui);
            let page = low - end();
            height(LOW);
            sleep(PAUSE).await;
            backend.set_page_y(page);
            frame(ui);
            // an earlier step's; for the last, a resize's with one redraw to come
            let waiting = crate::glue::place(ui).filter(|_| control.is_empty());
            crate::glue::PLACE.set(waiting.map(|p| (p, 1)));
            match control {
                "" => refuse(ui).await, // another control's: this row stays
                own => refuse_own(ui, own).await,
            }
            // as the redraws do
            let (was, times) = crate::glue::PLACE.take().expect("no redraw was asked for");
            assert_eq!(times, 2, "{id}");
            for _ in 0..times {
                crate::glue::keep_place(ui, was);
                frame(ui);
                sleep(PAUSE).await;
            }
            assert_eq!(backend.get_focused(), id);
            let now = backend.get_page_y();
            if in_sight {
                assert!(end() <= LOW, "{id} ends at {}", end());
                assert!(
                    now < page && now > page - 200.0,
                    "{id}: from {page} to {now}"
                );
            } else {
                assert_eq!(now, page, "{id}: out of sight, it moved the page");
            }
            accepted(ui).await;
        }
    }
    crate::glue::PLACE.take();
    backend.invoke_macro_discard();
    backend.set_page_y(0.0);
    ui.window().set_size(size);
}

/// The button pressed last stays in its place while rows above it come and go (#955), and nothing
/// else moves the page then.
async fn pressed_button_stays(ui: &AppWindow) {
    const SAVE: &str = "mock:keyboard/save";
    let backend = ui.global::<Backend>();
    let size = ui.window().size();
    select(ui, "mock:keyboard").await;
    ui.window().set_size(slint::LogicalSize::new(1100.0, 720.0));
    accepted(ui).await;
    let y = || find(ui, SAVE).map(|e| e.absolute_position().y);
    until("Save in the middle", || {
        frame(ui);
        y().is_some_and(|y| y < 450.0) || {
            backend.set_page_y(backend.get_page_y() - 50.0);
            false
        }
    })
    .await;
    let rows = || {
        let keyboard = devices(ui).into_iter().find(|d| d.id == "mock:keyboard");
        keyboard.unwrap().controls
    };
    // two more rows above it, or gone again
    let more = |on: bool| {
        let rows = rows();
        let rows = rows.as_any().downcast_ref::<VecModel<Control>>().unwrap();
        let place = |id: &str| rows.iter().position(|c| c.id == id).unwrap();
        for n in ["nkro@2", "nkro@3"] {
            if on {
                let (i, id) = (place("nkro"), n.into());
                rows.insert(
                    i,
                    Control {
                        id,
                        ..rows.row_data(i).unwrap()
                    },
                );
            } else {
                rows.remove(place(n));
            }
        }
        frame(ui);
    };
    let pressed = async || {
        sleep(PAUSE).await;
        single_click(ui, SAVE).await;
        // its reply comes before this one's, so none takes the rows away later; not `barrier`,
        // which is another change
        let q = || {
            let keys = control(ui, "mock:keyboard", "key-mode").keys;
            keys.iter().find(|k| k.label == "Q").unwrap()
        };
        let mode = q().value;
        let to = if mode == 0.0 { "DKS" } else { "Normal" };
        backend.invoke_set_text(
            "mock:keyboard".into(),
            "key-mode".into(),
            q().led,
            to.into(),
        );
        until("the reply", || q().value != mode).await;
        frame(ui);
        assert_eq!(backend.get_pressed(), SAVE);
    };
    pressed().await;
    let (at, page) = (y().unwrap(), backend.get_page_y());
    more(true);
    assert_eq!(y(), Some(at), "rows that came moved the pressed button");
    let height = page - backend.get_page_y();
    assert!(height > 40.0, "the rows are {height} high");
    more(false);
    assert_eq!(y(), Some(at), "rows that went moved the pressed button");
    assert_eq!(backend.get_page_y(), page);

    // the same with a device's replies (#1107)
    let model = backend.get_devices();
    let list = model.as_any().downcast_ref::<VecModel<Device>>().unwrap();
    let reply = |change: &dyn Fn(&mut Vec<Control>)| {
        let mut new = list.iter().find(|d| d.id == "mock:keyboard").unwrap();
        let mut controls = new.controls.iter().collect();
        change(&mut controls);
        new.controls = ModelRc::new(VecModel::from(controls));
        crate::glue::sync_one(ui, list, new, None);
        frame(ui);
    };
    let nkro = rows().iter().position(|c| c.id == "nkro").unwrap();
    reply(&|c| {
        let id = "nkro@2".into();
        c.insert(
            nkro,
            Control {
                id,
                ..c[nkro].clone()
            },
        );
    });
    assert_eq!(y(), Some(at), "a reply's new row moved the pressed button");
    reply(&|c| drop(c.remove(nkro)));
    assert_eq!((y(), backend.get_page_y()), (Some(at), page));

    // out of sight
    backend.set_page_y(page - 1500.0);
    frame(ui);
    assert_eq!(y(), None);
    for on in [true, false] {
        more(on);
        assert_eq!(backend.get_page_y(), page - 1500.0, "held out of sight");
    }
    backend.set_page_y(page);
    frame(ui);

    // the macro being edited: its buttons don't take the focus from a click
    let edit = |dirty| {
        let macro_edit = backend.get_macro_edit();
        backend.set_macro_edit(crate::MacroEdit {
            dirty,
            ..macro_edit
        });
        frame(ui);
    };
    edit(true);
    more(true);
    assert_eq!(backend.get_page_y(), page, "held while a macro is edited");
    more(false);
    edit(false);
    more(true);
    assert_eq!(y(), Some(at), "not held after the edit");
    more(false);

    // at the top the page can't go on: it isn't tried again later
    let tall = at - page + 300.0; // Save is in sight there
    ui.window().set_size(slint::LogicalSize::new(1100.0, tall));
    backend.set_page_y(height / -2.0);
    frame(ui);
    more(true);
    assert_eq!(backend.get_page_y(), height * -1.5);
    backend.set_page_y(height / -2.0);
    frame(ui);
    more(false);
    assert_eq!(backend.get_page_y(), 0.0);
    sleep(Duration::from_millis(100)).await;
    frame(ui);
    assert_eq!(backend.get_page_y(), 0.0);
    ui.window().set_size(slint::LogicalSize::new(1100.0, 720.0));
    backend.set_page_y(page);
    frame(ui);

    // clicks that take no focus and change only the page end it, or what was clicked would move
    // away from the pointer (#973)
    ui.window()
        .set_size(slint::LogicalSize::new(1100.0, 6000.0));
    backend.set_page_y(0.0);
    frame(ui);
    for path in ["Screen picture file path", "Animation file path"] {
        set_by_label(ui, path, "/none.gif");
    }
    let clicked = [
        "A key combination",
        "An action",
        "Load the file for Screen picture",
        "Load the file for Animation",
    ];
    for label in clicked {
        pressed().await;
        by_label(ui, label)
            .single_click(PointerEventButton::Left)
            .await;
        assert_eq!(backend.get_pressed(), "", "held after a click on {label}");
    }
    ui.window().set_size(slint::LogicalSize::new(1100.0, 720.0));
    backend.set_page_y(page);
    frame(ui);
    pressed().await;

    // another change, and a refusal, end it
    backend.invoke_set_toggle("mock:keyboard".into(), "nkro".into(), true);
    accepted(ui).await;
    more(true);
    assert_eq!(backend.get_page_y(), page, "held after another change");
    more(false);
    pressed().await;
    refuse(ui).await;
    assert_eq!(backend.get_pressed(), "");
    accepted(ui).await;
    let page = backend.get_page_y();
    more(true);
    assert_eq!(backend.get_page_y(), page, "held after a refusal");
    more(false);
    // and the next press starts it again
    pressed().await;
    let at = y();
    more(true);
    assert_eq!(y(), at, "not held after a refusal and a new press");
    more(false);
    // no longer once the focus is elsewhere; Slint also scrolls to it when the window gets smaller
    press(ui, "device:mock:keyboard");
    sleep(Duration::from_millis(50)).await; // `changed has-focus` runs on the next turn
    assert_eq!(backend.get_pressed(), SAVE);
    let page = backend.get_page_y();
    more(true);
    assert_eq!(backend.get_page_y(), page, "held without the focus");
    more(false);
    backend.set_page_y(0.0);
    ui.window().set_size(size);
}

/// Page Up and Page Down scroll the page from the device list and from a control on it, the About
/// box from its Close button and a long notice from Dismiss (#635).
async fn page_keys(ui: &AppWindow) {
    use slint::platform::Key;
    let size = ui.window().size();
    (ui.window()).set_size(slint::LogicalSize::new(960.0, 440.0));
    let press_key = |k: Key| key(ui, &slint::SharedString::from(k));
    let font = |px: Option<f32>| {
        let size = px.map(i_slint_core::lengths::LogicalLength::new);
        i_slint_core::with_existing_context(|c| c.set_platform_default_font_size(size)).unwrap();
    };
    let y = |id: &str| {
        let mut found = ElementHandle::find_by_element_id(ui, id);
        found.next().map(|e| e.absolute_position().y)
    };
    let turns = async |id: &str, at: &str| {
        sleep(Duration::from_millis(50)).await; // laid out
        let top = y(id);
        assert!(top.is_some(), "{at}: no {id}");
        press_key(Key::PageDown);
        until(&format!("{at}: a page down"), || y(id) != top).await;
        press_key(Key::PageUp);
        // near enough: the way down and up again can leave a rounding error
        let back = || y(id).zip(top).is_some_and(|(y, top)| (y - top).abs() < 0.5);
        until(&format!("{at}: a page up"), back).await;
    };
    const PAGE: &str = "DevicePage::list";
    select(ui, "mock:keyboard").await; // so that the mouse's page starts at its top
    sleep(Duration::from_millis(50)).await; // `changed` handlers run on the next turn
    press(ui, "device:mock:mouse"); // takes the focus to the list
    until("the mouse", || find(ui, "mock:mouse/dpi").is_some()).await;
    turns(PAGE, "from the device list").await;
    press_key(Key::Tab);
    press_key(Key::Tab); // past About
    turns(PAGE, "from the first control").await;
    // the last text of the page comes into sight, and further presses stop there
    (0..20).for_each(|_| press_key(Key::PageDown));
    sleep(Duration::from_millis(50)).await;
    let list = ElementHandle::find_by_element_id(ui, PAGE).next().unwrap();
    let end = list.absolute_position().y + list.size().height;
    assert!((320.0..=440.0).contains(&end), "the page ends at {end}");
    (0..20).for_each(|_| press_key(Key::PageUp));

    font(Some(29.33));
    by_label(ui, "About RGB GUI").invoke_accessible_default_action();
    until("About", || about(ui).is_some()).await;
    turns("AboutPanel::content", "About").await;
    by_label(ui, "Close").invoke_accessible_default_action();
    font(None);

    let notice = "One more scene that can't be used\n".repeat(20);
    ui.global::<Backend>().set_file_notice(notice.into());
    until("the notice", || find(ui, "file-notice/dismiss").is_some()).await;
    press(ui, "device:mock:mouse");
    press_key(Key::Tab);
    press_key(Key::Tab); // past About, to Dismiss
    turns("AppWindow::notice-text", "the notice").await;
    ui.global::<Backend>().set_file_notice("".into());
    ui.window().set_size(size);
}

/// A refused change gives the focus back to the control that had it, though its row is new; not
/// when the user has gone on to something else (#655).
async fn refusal_keeps_focus(ui: &AppWindow, fn_led: i32) {
    use slint::platform::Key;
    let press_key = |k: Key| key(ui, &slint::SharedString::from(k));
    accepted(ui).await;
    let box_ = element(ui, "mock:keyboard/mode");
    box_.single_click(PointerEventButton::Left).await;
    press_key(Key::Escape); // the list goes, the focus stays on the box
    sleep(Duration::from_millis(50)).await;
    refuse_own(ui, "mode").await;
    let listed = || ElementHandle::find_by_accessible_label(ui, "Starlight").count() > 0;
    assert!(!listed());
    press_key(Key::Return);
    assert!(listed(), "the box doesn't have the focus after a refusal");
    // with its list open too, whether the mouse or a key opened it (#1176)
    for by_key in [false, true] {
        press_key(Key::Escape);
        accepted(ui).await;
        let box_ = element(ui, "mock:keyboard/mode");
        box_.single_click(PointerEventButton::Left).await;
        if by_key {
            press_key(Key::Escape);
            press_key(Key::Return);
        }
        assert!(listed());
        sleep(Duration::from_millis(50)).await;
        refuse_own(ui, "mode").await;
        assert!(!listed(), "the old list still stands");
        press_key(Key::Return);
        assert!(
            listed(),
            "the focus went with the open list, by key: {by_key}"
        );
    }
    press_key(Key::Escape);
    // and it's forgotten as the focus goes on
    press_key(Key::Tab);
    sleep(Duration::from_millis(50)).await;
    assert_ne!(ui.global::<Backend>().get_focused(), "mock:keyboard/mode");
    press_key(Key::Backtab);
    // and after another control's refusal before the next frame
    accepted(ui).await;
    send_wrong(ui, "mode");
    send_wrong(ui, "speed");
    barrier(ui).await;
    frame(ui);
    press_key(Key::Return);
    assert!(listed(), "the second refusal dropped the box's focus");
    press_key(Key::Escape);
    // also when another device refuses the second one (#991)
    accepted(ui).await;
    send_wrong(ui, "mode");
    ui.global::<Backend>()
        .invoke_set_toggle("mock:mouse".into(), "dpi".into(), true);
    barrier(ui).await;
    frame(ui);
    press_key(Key::Return);
    assert!(listed(), "another device's refusal dropped the box's focus");
    press_key(Key::Escape);
    // a refusal while the focus is in the device list leaves it there
    accepted(ui).await;
    press(ui, "device:mock:keyboard");
    sleep(Duration::from_millis(50)).await;
    refuse_own(ui, "mode").await;
    press_key(Key::Return);
    assert!(!listed(), "the box took the focus from the device list");
    let selected = || ui.global::<Backend>().get_selected();
    let keyboard = selected();
    press_key(Key::DownArrow);
    assert_eq!(selected(), keyboard + 1);
    press_key(Key::UpArrow);
    // nor does a control whose row went without a refusal, when it's refused later (#1107)
    let mode = value(ui, "mock:keyboard/mode");
    set(ui, "mock:keyboard/mode", "Wave");
    until("the speed", || find(ui, "mock:keyboard/speed").is_some()).await;
    accepted(ui).await;
    element(ui, "mock:keyboard/speed")
        .single_click(PointerEventButton::Left)
        .await;
    sleep(Duration::from_millis(50)).await;
    let focused = || ui.global::<Backend>().get_focused();
    assert_eq!(focused(), "mock:keyboard/speed");
    set(ui, "mock:keyboard/mode", "Static");
    until("no speed", || find(ui, "mock:keyboard/speed").is_none()).await;
    press(ui, "device:mock:keyboard");
    set(ui, "mock:keyboard/mode", "Wave");
    until("the speed again", || {
        find(ui, "mock:keyboard/speed").is_some()
    })
    .await;
    accepted(ui).await;
    refuse_own(ui, "speed").await;
    press_key(Key::DownArrow);
    assert_eq!(selected(), keyboard + 1, "the speed took the focus");
    press_key(Key::UpArrow);
    set(ui, "mock:keyboard/mode", &mode);
    // a row built anew without a refusal, as its options changed, keeps the focus
    accepted(ui).await;
    element(ui, "mock:keyboard/mode")
        .single_click(PointerEventButton::Left)
        .await;
    let model = ui.global::<Backend>().get_devices();
    let devices = model.as_any().downcast_ref::<VecModel<Device>>().unwrap();
    // with its list closed and open (#1176)
    for open in [false, true] {
        if !open {
            press_key(Key::Escape);
        }
        sleep(Duration::from_millis(50)).await;
        assert_eq!(listed(), open);
        let mut new = devices.iter().find(|d| d.id == "mock:keyboard").unwrap();
        let mut controls: Vec<_> = new.controls.iter().collect();
        let c = controls.iter_mut().find(|c| c.id == "mode").unwrap();
        let options: Vec<_> = c.options.iter().chain(["Another".into()]).collect();
        c.options = ModelRc::new(VecModel::from(options));
        new.controls = ModelRc::new(VecModel::from(controls));
        crate::glue::sync_one(ui, devices, new, None);
        frame(ui);
        sleep(Duration::from_millis(50)).await;
        assert!(!listed(), "the old list still stands");
        press_key(Key::Return);
        assert!(
            listed(),
            "the box lost the focus with its old options, open: {open}"
        );
    }
    // also when all rows are new, as the controls' order changed
    for open in [false, true] {
        if !open {
            press_key(Key::Escape);
        }
        sleep(Duration::from_millis(50)).await;
        assert_eq!(listed(), open);
        let mut new = devices.iter().find(|d| d.id == "mock:keyboard").unwrap();
        let mut controls: Vec<_> = new.controls.iter().collect();
        let last = controls.pop().unwrap();
        controls.insert(0, last);
        new.controls = ModelRc::new(VecModel::from(controls));
        crate::glue::sync_one(ui, devices, new, None);
        frame(ui);
        sleep(Duration::from_millis(50)).await;
        assert!(!listed(), "the old list still stands");
        press_key(Key::Return);
        assert!(
            listed(),
            "the box lost the focus with the old order, open: {open}"
        );
    }
    press_key(Key::Escape);
    // another device in the list: every page is new, and no old name waits
    let list: Vec<Device> = devices.iter().collect();
    let more = Device {
        id: "mock:more".into(),
        ..list[0].clone()
    };
    let longer = list.iter().cloned().chain([more]).collect();
    crate::glue::sync_all(ui, devices, longer);
    assert_eq!(focused(), "");
    crate::glue::sync_all(ui, devices, list);
    // "Apply" keeps the focus, and the keys stay selected for the next try
    accepted(ui).await;
    let marked = || {
        let keys = control(ui, "mock:keyboard", "key-mode").keys;
        keys.iter().filter(|k| k.selected).count()
    };
    press(ui, &format!("mock:keyboard/key-mode/{fn_led}"));
    // reached with Tab from the box before it: a click doesn't give a button the focus
    let value_box = by_label(ui, "Key mode for selected keys");
    value_box.single_click(PointerEventButton::Left).await;
    press_key(Key::Escape);
    press_key(Key::Tab);
    sleep(Duration::from_millis(50)).await; // `changed` handlers run on the next turn
    press_key(Key::Return);
    until("refused", || keyboard_refused(ui)).await;
    frame(ui);
    sleep(Duration::from_millis(50)).await;
    assert_eq!(marked(), 1);
    accepted(ui).await;
    press_key(Key::Return);
    until("refused again", || keyboard_refused(ui)).await;
    // the keys keep it over a refusal too, but don't take it back from elsewhere
    accepted(ui).await;
    single_click(ui, &format!("mock:keyboard/key-mode/{fn_led}")).await;
    assert_eq!(marked(), 0);
    refuse(ui).await;
    key(ui, " ");
    assert_eq!(marked(), 1, "the keys lost the focus to a refusal");
    // a request left behind would take the focus from elsewhere one day (#954)
    assert_eq!(ui.global::<Backend>().get_refocus(), "");
    press(ui, "device:mock:keyboard");
    accepted(ui).await;
    refuse(ui).await;
    press_key(Key::DownArrow);
    assert_eq!(selected(), keyboard + 1, "the keys took the focus back");
    press_key(Key::UpArrow);
    by_label(ui, "Clear the key selection for Key mode").invoke_accessible_default_action();

    // the page stays where it is, with rows below the box and with the box scrolled out of sight
    let backend = ui.global::<Backend>();
    let size = ui.window().size();
    (ui.window()).set_size(slint::LogicalSize::new(1100.0, 720.0));
    let scroll = async |by: f32| {
        sleep(Duration::from_millis(900)).await; // for 0.8 s after a scroll the page has the wheel
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(700.0, 500.0),
                delta_x: 0.0,
                delta_y: by,
            });
        sleep(Duration::from_millis(600)).await; // Slint scrolls smoothly
    };
    for by in [-100.0, -1500.0] {
        accepted(ui).await;
        backend.set_page_y(0.0);
        frame(ui);
        element(ui, "mock:keyboard/mode")
            .single_click(PointerEventButton::Left)
            .await;
        press_key(Key::Escape);
        scroll(by).await;
        let at = backend.get_page_y();
        assert!(at < -50.0, "the page is at {at}");
        refuse_own(ui, "mode").await;
        sleep(Duration::from_millis(600)).await;
        assert_eq!(backend.get_page_y(), at, "scrolled by {by}");
        // the next control notes its focus; lost, it would start at the device list
        press_key(Key::Tab);
        sleep(Duration::from_millis(50)).await;
        let next = backend.get_focused();
        assert!(
            next.starts_with("mock:keyboard/") && next != "mock:keyboard/mode",
            "scrolled by {by}, Tab went to {next:?}"
        );
    }
    backend.set_page_y(0.0);
    ui.window().set_size(size);

    // a button without a question takes the focus on a click, as the others do
    accepted(ui).await;
    let save = "mock:keyboard/save";
    element(ui, save).invoke_accessible_default_action();
    sleep(Duration::from_millis(50)).await;
    assert_eq!(backend.get_focused(), save);

    // a colour's picker goes with its row, and the new swatch has the focus
    accepted(ui).await;
    let mode = value(ui, "mock:keyboard/mode");
    set(ui, "mock:keyboard/mode", "Static");
    until("the colour", || find(ui, "mock:keyboard/color").is_some()).await;
    barrier(ui).await;
    press(ui, "mock:keyboard/color");
    let picker = || ElementHandle::find_by_accessible_label(ui, "Preset red").count() > 0;
    until("the picker", picker).await;
    sleep(Duration::from_millis(50)).await;
    refuse_own(ui, "color").await;
    assert!(!picker());
    key(ui, " ");
    assert!(picker(), "the swatch lost the focus");
    // another control's refusal leaves the picker open, and a typed path with the focus (#964)
    accepted(ui).await;
    refuse_own(ui, "mode").await;
    assert!(picker(), "the picker closed with another control's row");
    let waits = backend.get_refocus();
    assert_eq!(waits, "", "it would take the focus some day (#954)");
    press_key(Key::Escape);
    accepted(ui).await;
    let path = by_label(ui, "Animation file path");
    path.single_click(PointerEventButton::Left).await;
    key(ui, "a");
    refuse_own(ui, "mode").await;
    key(ui, "b");
    let typed = by_label(ui, "Animation file path").accessible_value();
    assert_eq!(typed.as_deref(), Some("ab"), "another control's refusal");
    key(ui, &slint::SharedString::from(Key::Backspace));
    key(ui, &slint::SharedString::from(Key::Backspace));
    set(ui, "mock:keyboard/mode", &mode);
    barrier(ui).await;
}

/// A new window size, with what the glue does around Slint's part at a real one.
fn resize(ui: &AppWindow, width: u32, height: u32) {
    let was = crate::glue::before_resize(ui, width, height).unwrap();
    (ui.window()).set_size(slint::PhysicalSize::new(width, height));
    crate::glue::keep_place(ui, was);
}

fn desktop_font(px: Option<f32>) {
    let size = px.map(i_slint_core::lengths::LogicalLength::new);
    i_slint_core::with_existing_context(|c| c.set_platform_default_font_size(size)).unwrap();
}

/// A resize closes whatever pop-up is open (#1039): Slint leaves most where they were, so below the
/// window's new edge one would still have the keyboard. The focus goes back to what opened it, which
/// stays in sight, and the page moves only for that. With the macro editor open and a GIF loaded.
/// The questions and the list of keys also fit a narrow tile with a large font (#1048).
async fn a_resize_closes_popups(ui: &AppWindow) {
    let backend = ui.global::<Backend>();
    let tall = ui.window().size();
    let window = i_slint_core::window::WindowInner::from_pub(ui.window());
    let open = || !window.active_popups().is_empty();
    let resize = |width: u32, height: u32| resize(ui, width, height);
    let none = backend.get_picture();
    backend.set_picture(crate::PictureEdit {
        device: "mock:keyboard".into(),
        control: "screen".into(),
        path: "/a.png".into(),
        loaded: true,
        ..none.clone()
    });
    let saved = crate::SavedScene {
        name: "a".into(),
        ..Default::default()
    };
    let scenes = backend.get_saved_scenes();
    backend.set_saved_scenes(ModelRc::new(VecModel::from(vec![saved])));
    // as long as the AK820's factory reset
    let was = control(ui, "mock:keyboard", "reset");
    let mut reset = was.clone();
    let long = "It can't be undone, and it takes about a minute. ".repeat(10);
    reset.confirm = long.as_str().into();
    replace(ui, "mock:keyboard", reset);
    let mut asked = 0;
    for opener in [
        "mock:keyboard/color",
        "mock:keyboard/mode",
        "mock:keyboard/reset",
        "mock:keyboard/macros/step/0/key",
        "mock:keyboard/macros/save",
        "mock:keyboard/animation/upload",
        "Upload the picture to Picture 1",
        "scenes/saved/0/delete",
        "About RGB GUI",
    ] {
        if opener.ends_with("/save") {
            // emptied, so saving it asks
            while backend.get_macro_edit().steps.row_count() > 0 {
                by_label(ui, "Delete Macro 1 step 1").invoke_accessible_default_action();
            }
        }
        if opener.starts_with("scenes") {
            press(ui, "scenes");
        }
        let button = || {
            find(ui, opener).or_else(|| ElementHandle::find_by_accessible_label(ui, opener).next())
        };
        until(opener, || button().is_some()).await;
        // the opener low in the window, unless it's near the page's top
        resize(1100, 6000);
        settled(ui).await;
        let y = button().unwrap().absolute_position().y;
        resize(1100, 700);
        settled(ui).await;
        backend.set_page_y((520.0 - y).min(0.0));
        settled(ui).await;
        let left = slint::platform::PointerEventButton::Left;
        button().unwrap().single_click(left).await;
        until(opener, open).await;
        resize(1100, 700);
        sleep(Duration::from_millis(100)).await;
        assert!(open(), "{opener}: the same size closed it");
        // lower with the opener still in sight, narrower, and so low that it wouldn't be
        let end = || {
            let button = button().expect("the opener is out of sight");
            button.absolute_position().y + button.size().height
        };
        for (width, height) in [(1100, 640), (1000, 640), (1000, 440)] {
            let (page, before, low) = (backend.get_page_y(), end(), height as f32);
            resize(width, height);
            // only lower, the list with a search field stays (#1047)
            let stays = opener.ends_with("/key") && (width, height) != (1000, 640);
            assert_eq!(open(), stays, "{opener}: at {width}x{height}");
            crate::glue::close_popups(ui);
            settled(ui).await;
            assert!(end() <= low, "{opener} ends at {} of {low}", end());
            if before <= low {
                assert_eq!(backend.get_page_y(), page, "{opener}: the page moved");
            }
            key(ui, "\n");
            assert!(
                open(),
                "{opener}: the focus isn't on it at {width}x{height}"
            );
        }
        // from the tray, a maximized window first gets its usual, lower size
        resize(1100, 700);
        backend.set_page_y((520.0 - y).min(0.0));
        settled(ui).await;
        key(ui, "\n");
        assert!(open(), "{opener}: not open before the tray");
        crate::glue::SIZE.set(Some(slint::LogicalSize::new(1100.0, 440.0)));
        ui.window().set_maximized(true);
        crate::glue::bring_forward(ui).unwrap();
        assert!(!open(), "{opener}: open in the usual size");
        ui.window().set_maximized(false);
        crate::glue::SIZE.set(None);
        crate::glue::PLACE.take(); // no redraw uses it up here
        resize(1100, 700);
        key(ui, "\n");
        assert!(open(), "{opener}: the focus isn't on it after the tray");
        key(ui, "\u{1b}");
        until("no pop-up", || !open()).await;
        // a narrow tile with a large font: nothing is past the window's edge (#1048)
        desktop_font(Some(30.0));
        resize(600, 440);
        settled(ui).await;
        key(ui, "\n");
        assert!(open(), "{opener}: the focus isn't on it in a tile");
        // a pop-up's elements measure from the pop-up, which Slint keeps in the window if it fits
        let end = |e: &ElementHandle| {
            let (at, size) = (e.absolute_position(), e.size());
            (at.x + size.width, at.y + size.height)
        };
        let find_all = |inherits: &str| {
            ElementQuery::from_root(ui)
                .match_descendants()
                .match_inherits(inherits)
                .find_all()
        };
        if let Some(body) = find_all("ConfirmBody").first() {
            asked += 1;
            let room = end(body);
            assert!(room.0 <= 560.0 && room.1 <= 440.0, "{opener}: {room:?}");
            let inside = body.query_descendants().match_descendants();
            let buttons = inside.match_inherits("Button").find_all();
            assert!(buttons.len() >= 2, "{opener}: {} buttons", buttons.len());
            for button in buttons {
                let (x, y) = end(&button);
                let name = button.accessible_label().unwrap_or_default();
                assert!(
                    x < room.0 && y < room.1,
                    "{opener}: {name} ends at {x}, {y}"
                );
            }
        }
        if opener.ends_with("/reset") {
            let text = || by_label(ui, &long);
            let top = text().absolute_position().y;
            assert!(text().size().height > 440.0, "the text needn't scroll");
            key(
                ui,
                &slint::SharedString::from(slint::platform::Key::PageDown),
            );
            assert!(text().absolute_position().y < top, "it doesn't scroll");
        }
        if opener.ends_with("/key") {
            let list = find_all("SearchList");
            assert!(list.iter().any(|l| end(l).0 <= 560.0), "{opener}: too wide");
        }
        key(ui, "\u{1b}");
        until("no pop-up in the tile", || !open()).await;
        desktop_font(None);
        ui.window().set_size(tall);
        sleep(PAUSE).await;
    }
    assert_eq!(asked, 5, "questions seen in the tile");
    backend.set_picture(none);
    backend.set_saved_scenes(scenes);
    replace(ui, "mock:keyboard", was);
    select(ui, "mock:keyboard").await;
    by_label(ui, "Discard the changes to Macro 1").invoke_accessible_default_action();
}

/// A touch screen's keyboard comes up for a search field and makes the window lower: the list of
/// keys stays open, whole and at its button, with what was typed, and the button stays in sight.
/// The same as the keyboard goes again (#1047). With the macro editor open.
async fn a_list_stays_with_a_screen_keyboard(ui: &AppWindow) {
    let backend = ui.global::<Backend>();
    let tall = ui.window().size();
    let window = i_slint_core::window::WindowInner::from_pub(ui.window());
    let opener = || find(ui, "mock:keyboard/macros/step/0/key");
    // the list's top and lower end in the window; its own elements measure from it
    let list = || {
        let popups = window.active_popups();
        let i_slint_core::window::PopupWindowLocation::ChildWindow(at) = popups.last()?.location
        else {
            panic!("a window of its own");
        };
        let component = i_slint_core::item_tree::ItemTreeRc::borrow_pin(&popups.last()?.component);
        Some((at.y, at.y + component.as_ref().item_geometry(0).size.height))
    };
    let search = || by_label(ui, "Search Macro 1 step 1 keys").accessible_value();
    resize(ui, 1100, 6000);
    settled(ui).await;
    let y = opener().unwrap().absolute_position().y;
    // the button at the window's middle, at its lower edge and near its top
    for at in [350.0, 640.0, 130.0] {
        resize(ui, 1100, 700);
        settled(ui).await;
        backend.set_page_y(at - y);
        settled(ui).await;
        let page = backend.get_page_y();
        let left = slint::platform::PointerEventButton::Left;
        opener().unwrap().single_click(left).await;
        until("the list of keys", || list().is_some()).await;
        key(ui, "e");
        for height in [600, 440, 700] {
            // as in the app: the page goes to its place only at the next redraw
            let was = crate::glue::before_resize(ui, 1100, height).unwrap();
            (ui.window()).set_size(slint::PhysicalSize::new(1100, height));
            settled(ui).await;
            crate::glue::keep_place(ui, was);
            settled(ui).await;
            let low = height as f32;
            let (top, end) = list().unwrap_or_else(|| panic!("{at}: closed at {height}"));
            assert!(top >= 0.0 && end <= low, "{at}: {top} to {end} of {low}");
            assert_eq!(search().as_deref(), Some("e"), "{at}: at {height}");
            let button = opener().expect("the button is out of sight");
            let from = button.absolute_position().y;
            let to = from + button.size().height;
            assert!(to <= low, "{at}: the button ends at {to} of {low}");
            assert!(
                (top - to - 4.0).abs() < 1.5 || (end - from + 4.0).abs() < 1.5 || height == 440,
                "{at}: the list, {top} to {end}, isn't at its button, {from} to {to}"
            );
        }
        if at < 400.0 {
            assert_eq!(backend.get_page_y(), page, "{at}: the page moved");
        }
        key(ui, "\u{1b}");
        until("no list", || list().is_none()).await;
        key(ui, " ");
        assert!(list().is_some(), "{at}: the focus isn't on the button");
        // another width closes it, as every pop-up
        resize(ui, 1000, 700);
        assert!(list().is_none(), "{at}: open in a narrower window");
    }
    ui.window().set_size(tall);
    settled(ui).await;
}

/// The arrow keys keep the selected device in sight in a list longer than the window (#632).
async fn device_list_follows(ui: &AppWindow) {
    let size = ui.window().size();
    (ui.window()).set_size(slint::LogicalSize::new(960.0, 440.0));
    let all = ui.global::<Backend>().get_devices();
    let mut rows: Vec<Device> = all.iter().collect();
    let real = rows.len();
    let one = rows[0].clone();
    rows.extend((0..8).map(|i| Device {
        id: format!("more:{i}").into(),
        ..one.clone()
    }));
    // mapped, so it isn't the glue's own model and a refresh meanwhile leaves it alone
    let long = slint::MapModel::new(VecModel::from(rows), |d: Device| d);
    ui.global::<Backend>().set_devices(ModelRc::new(long));
    // between the list's heading and the button below it
    let end = || by_label(ui, "About RGB GUI").absolute_position().y;
    let whole = |id: &str| {
        find(ui, id).is_some_and(|e| {
            let y = e.absolute_position().y;
            y >= 0.0 && y + e.size().height <= end()
        })
    };
    press(ui, "scenes"); // takes the focus to the list
    until("Scenes", || whole("scenes")).await;
    assert!(
        !whole("device:more:7"),
        "the list isn't longer than the window"
    );
    let down: slint::SharedString = slint::platform::Key::DownArrow.into();
    let up: slint::SharedString = slint::platform::Key::UpArrow.into();
    (0..real + 8).for_each(|_| key(ui, &down));
    until("the last device in sight", || whole("device:more:7")).await;
    assert!(!whole("scenes"));
    (0..real + 8).for_each(|_| key(ui, &up));
    until("Scenes in sight again", || whole("scenes")).await;
    key(ui, &slint::SharedString::from(slint::platform::Key::End));
    until("the last device again", || whole("device:more:7")).await;
    key(ui, &slint::SharedString::from(slint::platform::Key::Home));
    until("Scenes again", || whole("scenes")).await;
    // the same with the pointer resting where Scenes was clicked (#772)
    let at = middle(&element(ui, "scenes"));
    mouse(ui, at, true);
    mouse(ui, at, false);
    key(ui, &slint::SharedString::from(slint::platform::Key::End));
    until("the last device, clicked", || whole("device:more:7")).await;
    key(ui, &slint::SharedString::from(slint::platform::Key::Home));
    until("Scenes, clicked", || whole("scenes")).await;
    // scrolled elsewhere, the list stays there when the window is left and comes back
    use slint::platform::WindowEvent;
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: at,
        delta_x: 0.0,
        delta_y: -2000.0,
    });
    until("scrolled by the wheel", || whole("device:more:7")).await;
    for active in [false, true] {
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(active));
        sleep(Duration::from_millis(100)).await;
    }
    assert!(whole("device:more:7"), "the list jumped back");
    key(ui, &slint::SharedString::from(slint::platform::Key::Home));
    until("Scenes for the next step", || whole("scenes")).await;
    ui.global::<Backend>().set_devices(all);
    select(ui, "mock:keyboard").await;
    ui.window().set_size(size);
}

/// What a slider sends, and when (#485, #486). Near the end, as it takes the worker's place: it
/// notes each value sent, and changes the page as a device's reply would.
async fn sliders(ui: &AppWindow) {
    use slint::platform::{Key, WindowEvent};
    select(ui, "mock:keyboard").await;
    set(ui, "mock:keyboard/mode", "Wave");
    until("speed", || find(ui, "mock:keyboard/speed").is_some()).await;
    barrier(ui).await; // no reply of the worker's comes later
    let sent = Rc::new(RefCell::new(Vec::new()));
    let log = sent.clone();
    ui.global::<Backend>()
        .on_set_value(move |_, control, v| log.borrow_mut().push((control.to_string(), v)));
    let sent = async || {
        sleep(Duration::from_millis(50)).await; // `changed` handlers run on the next turn
        sent.take()
    };
    let speed = |v: f32| vec![("speed".to_string(), v)];
    // the device's value, NaN for unknown, and whether the control is on
    let reply_with = async |v: f32, on: bool| {
        let rows = devices(ui).into_iter().find(|d| d.id == "mock:keyboard");
        let rows = rows.unwrap().controls;
        let i = rows.iter().position(|c| c.id == "speed").unwrap();
        let mut c = rows.row_data(i).unwrap();
        c.unknown = v.is_nan();
        c.value = if v.is_nan() { c.min } else { v };
        c.disabled = !on;
        rows.set_row_data(i, c);
        sleep(Duration::from_millis(50)).await;
    };
    let reply = async |v: f32| reply_with(v, true).await;
    let send = |k: Key, down: bool| {
        let text: slint::SharedString = k.into();
        ui.window().dispatch_event(match down {
            true => WindowEvent::KeyPressed { text },
            false => WindowEvent::KeyReleased { text },
        });
    };
    let id = "mock:keyboard/speed";
    let shown = || value(ui, id);
    let slider = || {
        let e = element(ui, id);
        let (at, size) = (e.absolute_position(), e.size());
        let y = at.y + size.height / 2.0;
        // where the thumb's middle is for `v` of 1 to 5; the thumb is 20 px wide
        move |v: f32| {
            slint::LogicalPosition::new(at.x + 10.0 + (size.width - 20.0) * (v - 1.0) / 4.0, y)
        }
    };
    let click = |v: f32| {
        mouse(ui, slider()(v), true);
        mouse(ui, slider()(v), false);
    };
    // set by another program, beyond what the page offers: shown as it is, and left alone (#1095)
    for v in [0.0, 9.0] {
        reply(v).await;
        assert_eq!((sent().await, shown()), (vec![], v.to_string()));
    }
    reply(3.0).await;
    sleep(PAUSE).await;

    // a click on the thumb moves nothing, so it sends nothing; it gives the slider the focus
    click(3.0);
    assert_eq!((sent().await, shown()), (vec![], "3".into()));
    // a held key sends once, when it's let go
    send(Key::RightArrow, true);
    send(Key::RightArrow, true);
    assert_eq!((sent().await, shown()), (vec![], "5".into()));
    send(Key::RightArrow, false);
    assert_eq!(sent().await, speed(5.0));
    for (k, v) in [(Key::Home, 1.0), (Key::End, 5.0), (Key::LeftArrow, 4.0)] {
        send(k, true);
        send(k, false);
        assert_eq!(sent().await, speed(v));
    }
    // a screen reader's set value and its steps
    set(ui, id, "2");
    assert_eq!(sent().await, speed(2.0));
    element(ui, id).invoke_accessible_increment_action();
    assert_eq!(sent().await, speed(3.0));
    // a drag sends once, at its end
    reply(4.0).await;
    reply(3.0).await;
    mouse(ui, slider()(3.0), true);
    let to = |v: f32| {
        let position = slider()(v);
        ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
    };
    to(4.0);
    to(5.0);
    assert_eq!((sent().await, shown()), (vec![], "5".into()));
    mouse(ui, slider()(5.0), false);
    assert_eq!(sent().await, speed(5.0));

    // the window loses the focus during a drag: it still sends once, at its end
    let active = |on: bool| {
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(on));
    };
    mouse(ui, slider()(5.0), true);
    to(4.0);
    active(false);
    assert_eq!((sent().await, shown()), (vec![], "4".into()));
    mouse(ui, slider()(4.0), false);
    assert_eq!((sent().await, shown()), (speed(4.0), "4".into()));
    active(true);
    set(ui, id, "5");
    assert_eq!(sent().await, speed(5.0));

    // a pointer beside the slider: a drag goes on and sends at its end, and a held key too
    let beside = || slint::LogicalPosition::new(slider()(2.0).x, slider()(2.0).y + 200.0);
    let away = || {
        let position = beside();
        ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
    };
    mouse(ui, slider()(5.0), true);
    away();
    assert_eq!((sent().await, shown()), (vec![], "2".into()));
    mouse(ui, beside(), false);
    assert_eq!((sent().await, shown()), (speed(2.0), "2".into()));
    to(2.0);
    send(Key::RightArrow, true);
    assert_eq!(sent().await, vec![]);
    away();
    assert_eq!((sent().await, shown()), (vec![], "3".into()));
    send(Key::RightArrow, false);
    assert_eq!(sent().await, speed(3.0));
    set(ui, id, "5");
    assert_eq!(sent().await, speed(5.0));

    // Tab before the arrow key is let go: the value still goes out, and the release sends
    // nothing from the next slider, which gets it
    click(5.0);
    assert_eq!(sent().await, vec![]);
    send(Key::LeftArrow, true);
    send(Key::Tab, true);
    send(Key::LeftArrow, false);
    send(Key::Tab, false);
    assert_eq!((sent().await, shown()), (speed(4.0), "4".into()));
    // the window loses the focus while the key is down, and nobody sees its release
    click(4.0);
    send(Key::LeftArrow, true);
    active(false);
    assert_eq!((sent().await, shown()), (speed(3.0), "3".into()));
    active(true);
    assert_eq!(sent().await, vec![]);

    // the reply to one tap comes while the next key is down: that step isn't lost
    send(Key::RightArrow, true);
    reply(2.0).await;
    send(Key::RightArrow, false);
    assert_eq!((sent().await, shown()), (speed(4.0), "4".into()));
    // with nothing unsent, the slider follows the device
    reply(5.0).await;
    assert_eq!(shown(), "5");

    // switched off during a move: that move is dropped, and the slider follows the device
    for drag in [false, true] {
        reply(3.0).await;
        click(3.0);
        if drag {
            mouse(ui, slider()(3.0), true);
            to(4.0);
        } else {
            send(Key::RightArrow, true);
        }
        assert_eq!(shown(), "4", "drag: {drag}");
        reply_with(3.0, false).await;
        assert_eq!(shown(), "3", "drag: {drag}");
        if drag {
            mouse(ui, slider()(4.0), false);
        } else {
            send(Key::RightArrow, false);
        }
        reply_with(2.0, false).await;
        assert_eq!(shown(), "2", "drag: {drag}");
        reply(4.0).await;
        send(Key::Tab, true);
        send(Key::Tab, false);
        assert_eq!(
            (sent().await, shown()),
            (vec![], "4".into()),
            "drag: {drag}"
        );
    }

    // A finger rests on the slider's track and then scrolls the page: the scroll view takes the
    // touch over, so the slider goes back and nothing is sent, also when the focus leaves
    let finger = |at: slint::LogicalPosition, phase| {
        let touch = i_slint_core::platform::InternalEvent::Touch {
            id: 0,
            position: i_slint_core::lengths::LogicalPoint::new(at.x, at.y),
            phase,
            event_time: None,
            history: Default::default(),
        };
        ui.window().dispatch_event(WindowEvent::internal(touch));
    };
    use i_slint_core::input::TouchPhase::{Ended, Moved, Started};
    reply(2.0).await;
    let tall = ui.window().size().to_logical(ui.window().scale_factor());
    ui.window()
        .set_size(slint::LogicalSize::new(tall.width, 400.0));
    sleep(PAUSE).await;
    // a little down, so that the finger can pull the page back with the slider in sight
    let wheel = |delta_y: f32| {
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: slider()(1.0),
            delta_x: 0.0,
            delta_y,
        });
    };
    let rest = async || {
        finger(slider()(4.0), Started);
        until("the touch", || shown() == "4").await; // the scroll view holds it back for 100 ms
    };
    // Slint lets a page scroll only within 0.5 s of the touch: later the slider keeps it, which
    // happens here on a busy machine
    let mut tries = 0..20;
    loop {
        assert!(tries.next().is_some(), "the page never scrolled");
        wheel(-50.0);
        rest().await;
        let mut at = slider()(4.0);
        let y = at.y;
        for _ in 0..4 {
            at.y += 10.0;
            finger(at, Moved);
        }
        let scrolled = slider()(4.0).y > y + 5.0;
        finger(at, Ended);
        if scrolled {
            break;
        }
        assert_eq!(sent().await, speed(4.0));
        wheel(50.0); // back, or many tries push the slider out of the window
        reply(4.0).await;
        reply(2.0).await;
    }
    assert_eq!((sent().await, shown()), (vec![], "2".into()));
    send(Key::Tab, true);
    send(Key::Tab, false);
    assert_eq!((sent().await, shown()), (vec![], "2".into()));
    reply(3.0).await;
    assert_eq!(shown(), "3");
    // one that stays on the slider sets it
    sleep(Duration::from_secs(1)).await; // the page comes to rest
    rest().await;
    finger(slider()(5.0), Moved);
    finger(slider()(5.0), Ended);
    assert_eq!((sent().await, shown()), (speed(5.0), "5".into()));
    ui.window().set_size(tall);
    sleep(PAUSE).await;

    // An unknown value shows as unknown, and a click that moves nothing doesn't send the
    // lowest one, also when it was known and moved before (a G502 DPI level after Discard)
    reply(f32::NAN).await;
    assert!(reads_unknown(ui, id));
    click(1.0);
    assert_eq!(sent().await, vec![]);
    assert!(reads_unknown(ui, id));
    send(Key::RightArrow, true);
    send(Key::RightArrow, false);
    assert_eq!((sent().await, shown()), (speed(2.0), "2".into()));
    reply(2.0).await;
    reply(f32::NAN).await;
    assert!(reads_unknown(ui, id));
    click(1.0);
    assert_eq!(sent().await, vec![]);
    // the keys and a screen reader can set the lowest value there (#664)
    for k in [Key::Home, Key::LeftArrow] {
        send(k, true);
        send(k, false);
        assert_eq!((sent().await, shown()), (speed(1.0), "1".into()));
        reply(1.0).await;
        reply(f32::NAN).await;
        assert!(reads_unknown(ui, id));
    }
    set(ui, id, "1");
    assert_eq!((sent().await, shown()), (speed(1.0), "1".into()));
    set(ui, id, "1");
    assert_eq!(sent().await, vec![]);
    reply(2.0).await;

    // reached with Tab, the whole slider is in sight (#664)
    click(2.0);
    let e = element(ui, id);
    // the window's edge cuts it in half while the page is at its top
    let edge = e.absolute_position().y + e.size().height / 2.0;
    let small = slint::LogicalSize::new(tall.width, edge);
    ui.window().set_size(small);
    let away = slint::LogicalPosition::new(1.0, 1.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: away });
    let tab = |back: bool| {
        let k = if back { Key::Backtab } else { Key::Tab };
        send(k, true);
        send(k, false);
    };
    for back in [false, true] {
        tab(!back); // off the slider, and the page to its top
        (0..9).for_each(|_| key(ui, &slint::SharedString::from(Key::PageUp)));
        sleep(PAUSE).await;
        let below = |e: ElementHandle| e.absolute_position().y + e.size().height > small.height;
        assert!(find(ui, id).is_none_or(below), "the slider is in sight");
        tab(back);
        sleep(PAUSE).await;
        let e = element(ui, id);
        let (y, h) = (e.absolute_position().y, e.size().height);
        assert!(
            y >= 0.0 && y + h <= small.height,
            "the slider is at {y}, {h} high"
        );
    }
    // a click leaves the pointer where the slider was: Tab still brings all of it into sight
    let e = element(ui, id);
    let (at, size) = (e.absolute_position(), e.size());
    let position = slint::LogicalPosition::new(at.x + 20.0, at.y + size.height / 2.0);
    mouse(ui, position, true);
    mouse(ui, position, false);
    tab(false);
    (0..9).for_each(|_| key(ui, &slint::SharedString::from(Key::PageUp)));
    sleep(PAUSE).await;
    tab(true);
    sleep(PAUSE).await;
    let e = element(ui, id);
    let end = e.absolute_position().y + e.size().height;
    assert!(end <= small.height, "hovered, the slider ends at {end}");
    // scrolled away from it, the page stays when the window is left and comes back (#772)
    let page = ui.global::<Backend>();
    page.set_page_y(-600.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: away });
    sleep(Duration::from_millis(50)).await;
    let there = page.get_page_y();
    for on in [false, true] {
        active(on);
        sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(page.get_page_y(), there, "the page jumped to the slider");
    page.set_page_y(0.0);
    sent().await;
    ui.window().set_size(tall);
    sleep(PAUSE).await;
}

/// New rows and what follows from them come before a frame is drawn, or an event handled.
async fn settled(ui: &AppWindow) {
    let position = slint::LogicalPosition::new(1.0, 1.0);
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
    sleep(Duration::from_millis(100)).await;
}

/// #1209: a row's new value doesn't lay out the page again, which would tell a screen reader of
/// every control on it. A row that grows still moves the ones below it.
fn a_value_moves_no_other_row(ui: &AppWindow) {
    let list = ui.global::<Backend>().get_devices();
    let device = list.iter().find(|d| d.id == "mock:keyboard").unwrap();
    let rows = device.controls;
    let at = rows.iter().position(|c| c.id == "mode").unwrap();
    let before = rows.row_data(at).unwrap();
    let below = element(ui, "mock:keyboard/brightness");
    let place = Box::pin(i_slint_core::properties::PropertyTracker::<false, ()>::default());
    let look = || place.as_ref().evaluate(|| below.absolute_position().y);
    frame(ui);
    let y = look();
    let mut row = before.clone();
    row.spoken = "Another name".into();
    rows.set_row_data(at, row.clone());
    frame(ui);
    assert!(!place.is_dirty(), "one value laid out the whole page");
    assert_eq!(look(), y);
    row.help = "One line more.".into();
    rows.set_row_data(at, row);
    frame(ui);
    assert!(place.is_dirty() && look() > y + 10.0, "{y} to {}", look());
    rows.set_row_data(at, before);
    frame(ui);
    assert_eq!(look(), y);
}

/// With an error under the name and the focus in its field, the results that Show brings in above
/// the list leave it where it is (#959).
async fn show_under_a_name_error(ui: &AppWindow) {
    let backend = ui.global::<Backend>();
    let size = ui.window().size();
    (ui.window()).set_size(slint::LogicalSize::new(1100.0, 720.0));
    backend.set_scene_results(Default::default());
    backend.set_scene_summary("".into());
    backend.set_page_y(0.0);
    settled(ui).await;
    sleep(PAUSE).await;
    single_click(ui, "scenes/save-name").await;
    key(ui, "E");
    settled(ui).await;
    let why = element(ui, "scenes/save-name").accessible_description();
    assert!(why.is_some_and(|w| !w.is_empty()), "no error");
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(1000.0, 400.0),
            delta_x: 0.0,
            delta_y: -5000.0,
        });
    let last = backend.get_saved_scenes().row_count() - 1;
    let id = format!("scenes/saved/{last}/apply");
    let place = || find(ui, &id).map(|e| e.absolute_position().y);
    until("the end of the list", || place().is_some()).await;
    settled(ui).await;
    let before = place();
    press(ui, &id);
    until("the results", || {
        backend.get_scene_results().row_count() > 0
    })
    .await;
    settled(ui).await;
    assert_eq!(place(), before, "Show moved the list");
    backend.set_page_y(0.0);
    settled(ui).await;
    set(ui, "scenes/save-name", "");
    ui.window().set_size(size);
}

/// #1186: a double click on a button that asks leaves its question open, also at the window's lower
/// edge, and a click on "Show" gives it the focus.
async fn scenes_page_clicks(ui: &AppWindow) {
    let backend = ui.global::<Backend>();
    let size = ui.window().size();
    let height = |h: f32| ui.window().set_size(slint::LogicalSize::new(1100.0, h));
    let saved = rgbgui::scene::load_saved();
    let name = backend.get_saved_scenes().row_data(0).unwrap().name;
    backend.set_scene_kind(1);
    backend.set_scene_a(slint::Color::from_rgb_u8(1, 2, 3)); // or there's nothing to replace
    for id in ["scenes/save", "scenes/saved/0/delete"] {
        for low in [false, true] {
            height(6000.0);
            backend.set_page_y(0.0);
            set(ui, "scenes/save-name", &name);
            sleep(PAUSE).await;
            if low {
                let e = element(ui, id);
                height(e.absolute_position().y + e.size().height + 2.0);
                sleep(PAUSE).await;
            }
            let at = middle(&element(ui, id));
            for _ in 0..2 {
                mouse(ui, at, true);
                mouse(ui, at, false);
            }
            settled(ui).await;
            assert!(find(ui, "scenes/confirm").is_some(), "{id}, {low}: closed");
            key(ui, "\u{1b}");
            assert!(find(ui, "scenes/confirm").is_none());
        }
    }
    assert_eq!(rgbgui::scene::load_saved(), saved);
    height(6000.0);
    for id in ["scenes/apply", "scenes/saved/0/apply"] {
        sleep(PAUSE).await;
        single_click(ui, "scenes/save-name").await;
        sleep(PAUSE).await;
        single_click(ui, id).await;
        let shown = || backend.get_scene_summary().contains("shown on");
        until("shown", shown).await;
        backend.set_scene_summary("".into());
        key(ui, "\n");
        until("shown again", shown).await;
        assert!(find(ui, "scenes/confirm").is_none(), "{id}: Enter asks");
    }
    set(ui, "scenes/save-name", "");
    ui.window().set_size(size);
}

/// #1204: why a scene couldn't be deleted or saved is in sight, and the results stay in sight for
/// who scrolled up to read them.
async fn scenes_page_tells(ui: &AppWindow) {
    use rgbgui::config::{SCENES, save_in, try_load_in};
    let backend = ui.global::<Backend>();
    let size = ui.window().size();
    let height = |h: f32| ui.window().set_size(slint::LogicalSize::new(1100.0, h));
    let top = |e: ElementHandle| e.absolute_position().y;
    let bottom = |e: ElementHandle| e.absolute_position().y + e.size().height;
    let last = backend.get_saved_scenes().row_count() - 1;
    let name = |i| backend.get_saved_scenes().row_data(i).unwrap().name;
    let to_the_end = || {
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(1000.0, 400.0),
                delta_x: 0.0,
                delta_y: -5000.0,
            })
    };
    // edited by hand meanwhile: these are refused
    let file = try_load_in(SCENES, "scenes").unwrap();
    let mut edited = file.clone();
    for name in [name(0).as_str(), name(last).as_str(), "fresh"] {
        edited.insert(name.into(), "by hand".into());
    }
    save_in(SCENES, "scenes", &edited).unwrap();
    let in_sight = |what: &str, low: f32| {
        let error = backend.get_scene_save_error();
        assert!(!error.is_empty(), "{what}: not refused");
        let (field, why) = (
            find(ui, "scenes/save-name"),
            ElementHandle::find_by_accessible_label(ui, &error).next(),
        );
        let field = top(field.unwrap_or_else(|| panic!("{what}: no field in sight")));
        let why = bottom(why.unwrap_or_else(|| panic!("{what}: no reason in sight")));
        assert!(
            field >= 0.0 && why <= low,
            "{what}: {field} to {why} of {low}"
        );
    };
    height(670.0);
    settled(ui).await;
    to_the_end();
    let id = format!("scenes/saved/{last}/delete");
    until("the end of the list", || find(ui, &id).is_some()).await;
    sleep(PAUSE).await;
    press(ui, &id);
    press(ui, "scenes/confirm");
    settled(ui).await;
    sleep(Duration::from_millis(600)).await; // Slint scrolls smoothly
    in_sight("Delete", 670.0);

    backend.set_scene_kind(1);
    backend.set_scene_a(slint::Color::from_rgb_u8(3, 2, 1)); // or there's nothing to replace
    for new in [false, true] {
        backend.set_scene_save_error("".into());
        height(6000.0);
        backend.set_page_y(0.0);
        settled(ui).await;
        let name = if new { "fresh".into() } else { name(0) };
        set(ui, "scenes/save-name", &name);
        settled(ui).await;
        let low = bottom(element(ui, "scenes/save-name")) + 2.0;
        height(low);
        settled(ui).await;
        sleep(PAUSE).await;
        single_click(ui, "scenes/save-name").await;
        if new {
            key(ui, "\t");
            key(ui, " ");
        } else {
            press(ui, "scenes/save");
            press(ui, "scenes/confirm");
        }
        settled(ui).await;
        in_sight(if new { "Save" } else { "Replace" }, low);
    }
    save_in(SCENES, "scenes", &file).unwrap();
    backend.set_scene_save_error("".into());
    set(ui, "scenes/save-name", "");

    height(670.0);
    let id = format!("scenes/saved/{last}/apply");
    for read in [false, true] {
        backend.set_scene_results(Default::default());
        backend.set_scene_summary("".into());
        settled(ui).await;
        to_the_end();
        settled(ui).await;
        sleep(PAUSE).await;
        press(ui, &id);
        frame(ui); // "sent to the devices…"
        let up = if read {
            0.0
        } else {
            backend.get_page_y() + 20.0
        };
        backend.set_page_y(up);
        let place = || find(ui, &id).map(top);
        let before = place();
        until("the results", || {
            backend.get_scene_results().row_count() > 0
        })
        .await;
        settled(ui).await;
        if read {
            assert_eq!(backend.get_page_y(), 0.0, "the page left the results");
        } else {
            assert!(before.is_some());
            assert_eq!(place(), before, "a step up let go of the list");
        }
    }
    backend.set_page_y(0.0);
    ui.window().set_size(size);
}

/// #1186: the results of a scene come in above a control that has the focus: it stays in sight, and
/// after a saved scene's own "Show" the list stays where it is.
async fn results_keep_focus_in_sight(ui: &AppWindow) {
    let backend = ui.global::<Backend>();
    let size = ui.window().size();
    for id in ["scenes/save-name", "scenes/saved/1/apply"] {
        ui.window()
            .set_size(slint::LogicalSize::new(1100.0, 6000.0));
        backend.set_page_y(0.0);
        backend.set_scene_results(Default::default());
        backend.set_scene_summary("".into());
        settled(ui).await;
        sleep(PAUSE).await;
        let end = || {
            let e = element(ui, id);
            e.absolute_position().y + e.size().height
        };
        let low = end() + 40.0; // room for "sent to the devices…"
        ui.window().set_size(slint::LogicalSize::new(1100.0, low));
        settled(ui).await;
        crate::glue::PLACE.take(); // an earlier step's
        let before = end();
        single_click(ui, id).await;
        if id == "scenes/save-name" {
            backend.invoke_apply_scene();
        }
        until("the results", || {
            backend.get_scene_results().row_count() > 0
        })
        .await;
        // as the redraws do
        let (was, times) = crate::glue::PLACE.take().expect("no redraw was asked for");
        for _ in 0..times {
            crate::glue::keep_place(ui, was);
            frame(ui);
            sleep(PAUSE).await;
        }
        assert!(end() <= low, "{id} ends at {}, below {low}", end());
        if id != "scenes/save-name" {
            assert_eq!(end(), before, "Show moved the list");
        }
    }
    crate::glue::PLACE.take();
    backend.set_page_y(0.0);
    ui.window().set_size(size);
}

/// The Scenes page with a long list of saved scenes (#626): Show and Delete leave the list where it
/// is, and its rows fit the narrowest window at twice the usual font.
async fn scenes_page_stays(ui: &AppWindow) {
    let backend = ui.global::<Backend>();
    let size = ui.window().size();
    (ui.window()).set_size(slint::LogicalSize::new(1100.0, 750.0));
    let row = |i: usize, button: &str| find(ui, &format!("scenes/saved/{i}/{button}"));
    let y = |i, button| row(i, button).map(|e| e.absolute_position().y);
    let settled = || settled(ui);
    // the first results come in above the list
    backend.set_scene_results(Default::default());
    backend.set_scene_summary("".into());
    settled().await;
    // wholly in sight with any font, or the click would bring it there
    let shown = row(8, "apply").expect("row 8");
    let end = shown.absolute_position().y + shown.size().height;
    (ui.window()).set_size(slint::LogicalSize::new(1100.0, end + 10.0));
    settled().await;
    let before = y(8, "apply");
    assert!(before.is_some());
    press(ui, "scenes/saved/8/apply");
    until("the results", || {
        backend.get_scene_results().row_count() > 0
    })
    .await;
    settled().await;
    assert_eq!(y(8, "apply"), before, "Show moved the list");
    // one in the middle goes: the next one is in its place, and stays there
    let before = y(5, "delete");
    press(ui, "scenes/saved/5/delete");
    press(ui, "scenes/confirm");
    settled().await;
    sleep(Duration::from_millis(600)).await; // Slint scrolls smoothly
    assert_eq!(y(5, "delete"), before, "Delete moved the list");
    // the last scene goes: the one above it stays in sight and has the focus
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(1000.0, 400.0),
            delta_x: 0.0,
            delta_y: -5000.0,
        });
    let last = backend.get_saved_scenes().row_count() - 1;
    until("the end of the list", || row(last, "delete").is_some()).await;
    // the results are out of sight now: what a screen reader announces isn't (#874)
    backend.set_scene_summary("".into());
    press(ui, &format!("scenes/saved/{last}/apply"));
    until("the result", || {
        backend.get_scene_summary().contains("shown on")
    })
    .await;
    settled().await;
    assert!(
        find(ui, "scenes/kind").is_none(),
        "the top of the page shows"
    );
    let announced = find(ui, "scenes/summary").and_then(|e| e.accessible_label());
    assert_eq!(announced, Some(backend.get_scene_summary()));
    // at the end of the page, too, the list stays when the results above it become shorter
    let summary = backend.get_scene_summary();
    let place = || y(last, "apply");
    backend.set_scene_summary(format!("{summary}\n{summary}").into());
    settled().await;
    let before = place();
    backend.set_scene_summary(summary);
    settled().await;
    assert_eq!(place(), before, "shorter results moved the list");
    press(ui, &format!("scenes/saved/{last}/delete"));
    press(ui, "scenes/confirm");
    until("deleted", || row(last, "delete").is_none()).await;
    settled().await;
    assert!(row(last - 1, "delete").is_some(), "Delete moved the list");
    key(ui, "\n");
    let asks = find(ui, "scenes/cancel").and_then(|e| e.accessible_description());
    let name = backend.get_saved_scenes().row_data(last - 1).unwrap().name;
    assert_eq!(asks, Some(format!("Delete the scene \"{name}\"?").into()));
    key(ui, "\u{1b}");
    // the name field has the focus after its own right-click menu, and gets what is typed (#933)
    let name = || element(ui, "scenes/save-name");
    backend.set_page_y(0.0);
    settled().await;
    set(ui, "scenes/save-name", "");
    sleep(PAUSE).await;
    single_click(ui, "scenes/kind").await;
    sleep(PAUSE).await;
    key(ui, "\u{1b}");
    sleep(PAUSE).await;
    name().single_click(PointerEventButton::Right).await;
    let menu = || (ElementHandle::find_by_accessible_label(ui, "Select All").next()).is_some();
    until("the field's menu", menu).await;
    key(ui, "\u{1b}");
    until("no menu", || !menu()).await;
    key(ui, "q");
    assert_eq!(backend.get_scene_name(), "q", "typed after the menu");
    // Enter there, scrolled out of sight, brings the field back before it asks
    let saved = backend.get_saved_scenes().row_data(0).unwrap().name;
    backend.set_scene_a(slint::Color::from_rgb_u8(12, 11, 10)); // or there's nothing to replace
    for button in ["", "scenes/cancel", "scenes/confirm"] {
        set(ui, "scenes/save-name", &saved);
        sleep(PAUSE).await;
        name().single_click(PointerEventButton::Left).await;
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(1000.0, 400.0),
                delta_x: 0.0,
                delta_y: -5000.0,
            });
        until("the field out of sight", || {
            find(ui, "scenes/save-name").is_none()
        })
        .await;
        sleep(PAUSE).await;
        key(ui, "\n");
        until("the question", || find(ui, "scenes/cancel").is_some()).await;
        name(); // in sight
        let at = backend.get_page_y();
        if button.is_empty() {
            key(ui, "\u{1b}");
        } else {
            press(ui, button);
        }
        settled().await;
        sleep(Duration::from_millis(600)).await; // Slint scrolls smoothly
        assert_eq!(backend.get_page_y(), at, "the page moved after {button:?}");
        if button.is_empty() {
            key(ui, "\u{8}");
            assert_ne!(backend.get_scene_name(), saved, "the field lost the focus");
        }
    }
    // why a name can't be saved comes into sight under a field at the window's lower edge
    set(ui, "scenes/save-name", "");
    settled().await;
    let bottom = |e: ElementHandle| e.absolute_position().y + e.size().height;
    backend.set_page_y(0.0);
    settled().await;
    let edge = bottom(name()) + 2.0;
    (ui.window()).set_size(slint::LogicalSize::new(1100.0, edge));
    settled().await;
    sleep(PAUSE).await;
    name().single_click(PointerEventButton::Left).await;
    assert_eq!(backend.get_page_y(), 0.0);
    key(ui, "E");
    settled().await;
    let why = backend.invoke_scene_name_check("E".into(), 0);
    let reason = bottom(by_label(ui, &why));
    assert!(reason <= edge, "the reason ends at {reason}, below {edge}");
    name(); // in sight, too
    set(ui, "scenes/save-name", "");
    // the longest description, in the narrowest window at twice the font
    let rows = backend.get_saved_scenes();
    let mut two = rows.row_data(0).unwrap();
    (two.kind, two.text) = (3, "Two colours #102030, #405060".into());
    rows.set_row_data(0, two);
    let font = |px: Option<f32>| {
        let size = px.map(i_slint_core::lengths::LogicalLength::new);
        i_slint_core::with_existing_context(|c| c.set_platform_default_font_size(size)).unwrap();
    };
    font(Some(29.33));
    (ui.window()).set_size(slint::LogicalSize::new(960.0, 6000.0));
    // and a refused name or a file's path with nothing to break at (#874)
    let long = "M".repeat(60);
    for (name, error) in [("", ""), (&long, ""), ("ok", &long)] {
        set(ui, "scenes/save-name", name);
        backend.set_scene_save_error(error.into());
        settled().await;
        let delete = row(0, "delete").unwrap();
        let right = delete.absolute_position().x + delete.size().width;
        assert!(
            right <= 960.0 - 24.0,
            "{name:?}, {error:?}: Delete ends at {right}, past the margin"
        );
    }
    set(ui, "scenes/save-name", "");
    font(None);
    ui.window().set_size(size);
}

/// Every page fits the narrowest window at twice the usual desktop font (#376): nothing runs
/// past the page's right edge, or out of its own row, but the keys of a keyboard picture,
/// which scrolls in a box of its own.
async fn large_font(ui: &AppWindow) {
    use slint::platform::WindowEvent;
    let resize = |w: f32, h: f32| ui.window().set_size(slint::LogicalSize::new(w, h));
    for device in ["mock:keyboard", "mock:mouse", "mock:motherboard"] {
        // from the second device on, the page is built at the last of these sizes
        select(ui, device).await;
        // as long as the real devices' longest labels
        for (id, label) in [
            ("layer1", "Layer 1 taps (mod-tap), DKS action 2"),
            ("save", "Use this order for hardware effects too"),
            ("key-mode", "Key mode"),
        ] {
            relabel(ui, device, id, label);
        }
        if device == "mock:keyboard" {
            by_label(ui, "A key combination").invoke_accessible_default_action();
            press(ui, "mock:keyboard/dks/0");
            ui.global::<Backend>()
                .invoke_macro_open("mock:keyboard".into(), "macros".into(), 0);
            until("the macro and the key", || {
                find(ui, "mock:keyboard/macros/add").is_some()
                    && find(ui, "mock:keyboard/dks/apply").is_some()
            })
            .await;
        }
        for (font, width) in [
            (29.33, 960.0),
            (14.67, 960.0),
            (29.33, 1400.0),
            (29.33, 1100.0),
            (29.33, 960.0),
        ] {
            desktop_font(Some(font));
            resize(width, 40000.0);
            sleep(Duration::from_millis(50)).await;
            fits(ui, &format!("{device} at {font} px, {width} wide"));
            if device == "mock:keyboard" {
                let below = || {
                    element(ui, "mock:keyboard/macros/add")
                        .absolute_position()
                        .y
                };
                let ready = below();
                layer_off(ui, true);
                assert_eq!(
                    below(),
                    ready,
                    "loading moves the page: {font} px, {width} wide"
                );
                fits(
                    ui,
                    &format!("a layer still loading at {font} px, {width} wide"),
                );
                layer_off(ui, false);
                // nor does the first change of a DKS key, whose line above gets shorter (#1125)
                let backend = ui.global::<Backend>();
                backend.invoke_grid_set(0, 1);
                assert!(backend.get_grid_edit().dirty);
                sleep(Duration::from_millis(50)).await;
                assert_eq!(below(), ready, "a DKS change: {font} px, {width} wide");
                backend.invoke_grid_discard();
            }
        }
    }
    // built at the last size, and again after a device's reply
    select(ui, "mock:keyboard").await;
    fits(ui, "mock:keyboard, built anew");
    barrier(ui).await;
    fits(ui, "mock:keyboard, after a reply");
    macro_steps_apart(ui).await;
    desktop_font(Some(29.33));
    resize(960.0, 40000.0);
    sleep(PAUSE).await; // the page takes no click right after it moved
    // every key of a picture wider than its box can be reached: the arrow keys, a sideways
    // wheel and a drag on its bar scroll it, and the wheel over it still scrolls the page
    let first = || {
        ElementHandle::find_by_element_id(ui, "KeyboardEditor::box")
            .next()
            .unwrap()
    };
    // a key scrolled out of its box isn't found at all
    let whole = |id: &str| {
        find(ui, id).is_some_and(|key| {
            let (x, left) = (key.absolute_position().x, first().absolute_position().x);
            x >= left && x + key.size().width <= left + first().size().width
        })
    };
    assert!(whole("mock:keyboard/keys/0") && !whole("mock:keyboard/keys/13"));
    element(ui, "mock:keyboard/keys/0").mock_single_click(PointerEventButton::Left);
    let right: slint::SharedString = slint::platform::Key::RightArrow.into();
    let left: slint::SharedString = slint::platform::Key::LeftArrow.into();
    (0..13).for_each(|_| key(ui, &right));
    until("Backspace scrolled in", || whole("mock:keyboard/keys/13")).await;
    // in a wider window it all fits again
    resize(1400.0, 40000.0);
    until("the whole row", || {
        whole("mock:keyboard/keys/0") && whole("mock:keyboard/keys/13")
    })
    .await;
    resize(960.0, 40000.0);
    (0..13).for_each(|_| key(ui, &left));
    until("Escape scrolled back", || whole("mock:keyboard/keys/0")).await;
    first().scroll(-2000.0, 0.0);
    until("the wheel to the right", || whole("mock:keyboard/keys/13")).await;
    set(ui, "mock:keyboard/keys/13", "#010203");
    let painted = || value(ui, "mock:keyboard/keys/13");
    until("a colour", || painted() == "#010203").await;
    element(ui, "mock:keyboard/keys/13").mock_single_click(PointerEventButton::Left);
    until("painted by the click", || painted() == "#00c8ff").await;
    first().scroll(2000.0, 0.0);
    until("the wheel to the left", || whole("mock:keyboard/keys/0")).await;
    // its bar is the box's last 14 px
    let (at, size) = (first().absolute_position(), first().size());
    let bar = |x: f32| slint::LogicalPosition::new(at.x + x, at.y + size.height - 6.0);
    let button = PointerEventButton::Left;
    for event in [
        WindowEvent::PointerPressed {
            position: bar(60.0),
            button,
        },
        WindowEvent::PointerMoved {
            position: bar(size.width),
        },
        WindowEvent::PointerReleased {
            position: bar(size.width),
            button,
        },
    ] {
        ui.window().dispatch_event(event);
    }
    until("the bar to the right", || whole("mock:keyboard/keys/13")).await;
    // a page that scrolls: 6 px down over the picture
    resize(960.0, 700.0);
    let y = || first().absolute_position().y;
    let (top, at) = (y(), first().size());
    first().scroll(0.0, -6.0);
    until("the page scrolled", || (y() - top + 6.0).abs() < 0.5).await;
    assert_eq!(at.width, first().size().width);
    // About fits the smallest window: what it can't show at once scrolls, Close stays in view
    resize(960.0, 440.0);
    sleep(PAUSE).await; // the room for pop-ups follows the window a turn later
    by_label(ui, "About RGB GUI").invoke_accessible_default_action();
    let end = |label: &str| {
        let e = by_label(ui, label);
        e.absolute_position().y + e.size().height
    };
    until("About", || about(ui).is_some()).await;
    assert!(end("Close") < 440.0, "Close ends at {}", end("Close"));
    let page_down = slint::SharedString::from(slint::platform::Key::PageDown);
    until("Open repository in sight", || {
        key(ui, &page_down);
        ElementHandle::find_by_accessible_label(ui, "Open repository").count() > 0
    })
    .await;
    assert!(end("Open repository") < end("Close"));
    by_label(ui, "Close").invoke_accessible_default_action();
    // the question of an action too, one as long as the AK820's factory reset (#1007)
    select(ui, "mock:keyboard").await;
    let mut reset = control(ui, "mock:keyboard", "reset");
    let reset_text = "It can't be undone, and it takes about a minute. ".repeat(10);
    reset.confirm = reset_text.as_str().into();
    replace(ui, "mock:keyboard", reset);
    let backend = ui.global::<Backend>();
    until("Factory reset in sight", || {
        let y = find(ui, "mock:keyboard/reset").map(|e| e.absolute_position().y);
        y.is_some_and(|y| y < 340.0) || {
            backend.set_page_y(backend.get_page_y() - 100.0);
            false
        }
    })
    .await;
    press(ui, "mock:keyboard/reset");
    // a popup's elements measure from the popup, which Slint keeps inside the window if it fits
    for button in ["Cancel", "Confirm: Factory reset"] {
        assert!(end(button) <= 420.0, "{button} ends at {}", end(button));
    }
    let text = || by_label(ui, &reset_text).absolute_position().y;
    let top = text();
    key(ui, &page_down);
    assert!(text() < top, "Page Down on Cancel doesn't scroll the text");
    key(ui, &slint::SharedString::from(slint::platform::Key::PageUp));
    assert_eq!(text(), top, "Page Up on Cancel doesn't scroll it back");
    key(ui, "\u{1b}");
    // a long message in the banner scrolls there, with its last line above the window's edge (#665)
    resize(960.0, 2000.0); // so that the list shows the device's row, whatever the font
    select(ui, "mock:ram").await;
    resize(960.0, 440.0);
    sleep(PAUSE).await;
    let banner = || {
        let e = element(ui, "status:mock:ram");
        (e.absolute_position().y + e.size().height, e.size().height)
    };
    let (small_end, small) = banner();
    assert!(small_end <= 440.0, "the banner ends at {small_end}");
    resize(960.0, 2000.0);
    sleep(PAUSE).await;
    let (_, whole) = banner();
    assert!(whole > small, "all of it shows in {small} px already");
    assert!(whole < 500.0, "the banner fills the page: {whole} px");
    // scrolled, it leaves the next device's message at its first line (#1128)
    let by_id = |id: &str| ElementHandle::find_by_element_id(ui, id).next().unwrap();
    let model = ui.global::<Backend>().get_devices();
    let list = model.as_any().downcast_ref::<VecModel<Device>>().unwrap();
    let row = list.iter().position(|d| d.id == "mock:mouse").unwrap();
    let was = list.row_data(row).unwrap();
    let mut failed = was.clone();
    failed.state = crate::DeviceState::Error;
    failed.message = list.iter().find(|d| d.id == "mock:ram").unwrap().message;
    list.set_row_data(row, failed);
    resize(960.0, 440.0);
    sleep(PAUSE).await;
    let line = || {
        by_id("StateBanner::message").absolute_position().y
            - by_id("StateBanner::pane").absolute_position().y
    };
    by_id("StateBanner::pane").scroll(0.0, -30.0);
    until("the message scrolled", || line() < -20.0).await;
    ui.global::<Backend>().set_selected(row as i32);
    until("the first line", || line() == 0.0).await;
    list.set_row_data(row, was);
    // the question before quitting: its text scrolls, title and buttons stay in sight (#1128)
    let lost = "• A device with a long name: its key colours not applied\n".repeat(5);
    backend.set_unsaved(lost.trim_end().into());
    until("the question", || {
        ElementHandle::find_by_accessible_label(ui, "Quit anyway").count() > 0
    })
    .await;
    sleep(Duration::from_millis(50)).await;
    let title = by_id("QuitQuestion::title").absolute_position().y;
    let low = end("Quit anyway");
    assert!(title >= 10.0 && low <= 430.0, "from {title} to {low}");
    let text = || by_id("QuitQuestion::consequence").absolute_position().y;
    let top = text();
    key(ui, &page_down);
    assert!(text() < top, "Page Down doesn't scroll what would be lost");
    backend.set_unsaved("".into());
    desktop_font(None);
    resize(1400.0, 6000.0);
}

/// The parts of a macro step never lie on each other or outside the step (#1053): every kind with
/// its longest contents, also in a tile narrower than the page. With Macro 1 open.
async fn macro_steps_apart(ui: &AppWindow) {
    let backend = ui.global::<Backend>();
    let was = backend.get_macro_edit();
    let longest = |names: ModelRc<slint::SharedString>, codes: ModelRc<i32>| {
        let all = names.iter().zip(codes.iter());
        all.max_by_key(|(name, _)| name.chars().count()).unwrap().1
    };
    let key = longest(backend.get_keyboard_names(), backend.get_keyboard_codes());
    let media = longest(backend.get_consumer_names(), backend.get_consumer_codes());
    let step = |kind: i32, usage: i32| crate::MacroStep {
        kind,
        usage,
        button: 5,
        ms: 65535,
        dx: -32768,
        dy: -32768,
        ..Default::default()
    };
    let steps: Vec<_> = [(0, 4), (0, key), (1, media), (2, 0), (3, 0), (4, 0), (5, 0)]
        .map(|(kind, usage)| step(kind, usage))
        .into();
    let count = steps.len();
    backend.set_macro_edit(crate::MacroEdit {
        steps: ModelRc::new(VecModel::from(steps)),
        ..was.clone()
    });
    // left, top, right, bottom
    let place = |e: &ElementHandle| {
        let (at, size) = (e.absolute_position(), e.size());
        [at.x, at.y, at.x + size.width, at.y + size.height]
    };
    // each step's place, and its controls' by their names
    let rows = || {
        let mut rows = BTreeMap::new();
        let found = ElementQuery::from_root(ui)
            .match_descendants()
            .match_inherits("StepRow")
            .find_all();
        for row in found {
            // the search finds a row more than once
            rows.entry(place(&row)[1] as i32).or_insert(row);
        }
        rows.into_values().map(|row| {
            let mut parts = BTreeMap::new();
            for e in row.query_descendants().match_descendants().find_all() {
                let name = e.accessible_label().filter(|name| name.contains(" step "));
                if let Some(name) = name {
                    parts.entry(name.to_string()).or_insert_with(|| place(&e));
                }
            }
            (place(&row), parts)
        })
    };
    for (font, widths) in [
        (30.0, &[600.0, 700.0, 800.0, 900.0, 960.0][..]),
        (14.67, &[600.0, 960.0]),
    ] {
        desktop_font(Some(font));
        for &width in widths {
            ui.window()
                .set_size(slint::LogicalSize::new(width, 40000.0));
            backend.set_page_x(0.0);
            settled(ui).await;
            let right = rows().next().unwrap().0[2];
            let mut seen = BTreeSet::new();
            // what is past the page's edge isn't found: the page's left end, then its right one
            for end in [0.0, (width - 24.0 - right).min(0.0)] {
                backend.set_page_x(end);
                settled(ui).await;
                let at = format!("{font} px, {width} wide, page at {end}");
                let mut above = 0.0;
                let rows: Vec<_> = rows().collect();
                assert_eq!(rows.len(), count, "{at}");
                for (row, parts) in rows {
                    assert!(row[1] >= above, "{at}: a step on the one above");
                    above = row[3];
                    for (i, (a, p)) in parts.iter().enumerate() {
                        assert!(
                            p[1] >= row[1] && p[3] <= row[3],
                            "{at}: {a} not in its step"
                        );
                        for (b, q) in parts.iter().skip(i + 1) {
                            let apart =
                                p[2] <= q[0] || q[2] <= p[0] || p[3] <= q[1] || q[3] <= p[1];
                            assert!(apart, "{at}: {a} {p:?} on {b} {q:?}");
                        }
                    }
                    seen.extend(parts.into_keys());
                }
            }
            // kind, ↑ ↓ ✕ of each; the fields of two keys, a media key, a button, a delay, a move
            // and a wheel step
            let all = 4 * count + 3 * 2 + 2 + 1 + 2 * 2;
            assert_eq!(seen.len(), all, "{font} px, {width} wide: {seen:?}");
        }
    }
    desktop_font(None);
    backend.set_page_x(0.0);
    backend.set_macro_edit(was);
}

/// Turns the mock's key layer off as the AK820 does with one that isn't loaded yet, or on again.
fn layer_off(ui: &AppWindow, off: bool) {
    let rows = devices(ui).into_iter().find(|d| d.id == "mock:keyboard");
    let rows = rows.unwrap().controls;
    let i = rows.iter().position(|c| c.id == "layer1").unwrap();
    let mut c = rows.row_data(i).unwrap();
    c.disabled = off;
    c.unavailable = if off {
        "key layers are still loading"
    } else {
        ""
    }
    .into();
    rows.set_row_data(i, c);
}

/// Puts `c` in place of the device's control of that id, until the device's next update.
fn replace(ui: &AppWindow, device: &str, c: Control) {
    let device = devices(ui).into_iter().find(|d| d.id == device).unwrap();
    let i = device.controls.iter().position(|x| x.id == c.id).unwrap();
    device.controls.set_row_data(i, c);
}

/// Gives a control another label (and an action its caption, the key modes the AK820's longest),
/// until its device's next update.
fn relabel(ui: &AppWindow, device: &str, id: &str, label: &str) {
    let device = devices(ui).into_iter().find(|d| d.id == device).unwrap();
    for (i, mut c) in device.controls.iter().enumerate() {
        if c.id == id {
            c.label = label.into();
            if c.kind == ControlKind::Action {
                c.text = label.into();
            }
            if id == "key-mode" {
                let modes = ["Normal", "Toggle (connect the dots)", "DKS"];
                c.options = slint::ModelRc::from(modes.map(slint::SharedString::from));
            }
            device.controls.set_row_data(i, c);
        }
    }
}

/// Fails with everything on the page that runs past its right edge or doesn't fit its row.
fn fits(ui: &AppWindow, at: &str) {
    let find_all = |inherits: &str| {
        ElementQuery::from_root(ui)
            .match_descendants()
            .match_inherits(inherits)
            .find_all()
    };
    let y = |e: &ElementHandle| e.absolute_position().y;
    let right = |e: &ElementHandle| e.absolute_position().x + e.size().width;
    let bottom = |e: &ElementHandle| y(e) + e.size().height;
    // the sidebar scrolls too; 16 px: the page's own margin
    let page = find_all("ScrollPane").iter().map(right).fold(0.0, f32::max) - 16.0;
    // a keyboard picture's keys may be past its box's right edge
    let boxes: Vec<_> = ElementHandle::find_by_element_id(ui, "KeyboardEditor::box").collect();
    let scrolled = |e: &ElementHandle| {
        boxes
            .iter()
            .any(|b| e.id() != b.id() && y(e) >= y(b) && bottom(e) <= bottom(b))
    };
    let mut out = Vec::new();
    // stretched by a row that is too tall: their own text never wraps
    let line = by_label(ui, "About RGB GUI").size().height;
    for e in ["FitComboBox", "Button"].into_iter().flat_map(find_all) {
        if e.size().height > 1.5 * line {
            let (name, tall) = (e.accessible_label().unwrap_or_default(), e.size().height);
            out.push(format!("{tall} px tall: {name:?}"));
        }
    }
    let mut rows = find_all("ControlRow");
    assert!(!rows.is_empty());
    rows.sort_by(|a, b| y(a).total_cmp(&y(b)));
    rows.dedup_by(|a, b| y(a) == y(b)); // the search finds a row more than once
    let mut above = 0.0;
    for row in rows {
        let parts = row.query_descendants().match_descendants().find_all();
        for e in &parts {
            // a text field scrolls its text
            let field = e.type_name().as_deref() == Some("TextInput");
            if right(e) > page + 0.5 && !field && !scrolled(e) {
                out.push(format!(
                    "{} px past the page: {} {} {:?}",
                    right(e) - page,
                    e.type_name().unwrap_or_default(),
                    e.id().unwrap_or_default(),
                    e.accessible_label().unwrap_or_default(),
                ));
            }
        }
        // laid out too short, a row runs into the next; too tall, it leaves a gap (#201)
        let end = parts.iter().map(bottom).fold(0.0, f32::max);
        if y(&row) < above || (bottom(&row) - end).abs() > 9.0 {
            out.push(format!(
                "a row from {} to {}: it ends at {end}, the one above at {above}",
                y(&row),
                bottom(&row)
            ));
        }
        above = bottom(&row);
    }
    assert!(out.is_empty(), "{at}:\n{}", out.join("\n"));
}

/// Writes a slider and waits for the device's reply, which carries every control of the device.
async fn roundtrip(ui: &AppWindow, device: &str, control_id: &str, number: &str) {
    set(ui, &format!("{device}/{control_id}"), number);
    let want: f32 = number.parse().unwrap();
    until(&format!("{device}/{control_id} = {number}"), || {
        control(ui, device, control_id).value == want
    })
    .await;
}

fn by_label(ui: &AppWindow, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, label)
        .next()
        .unwrap_or_else(|| panic!("no element labelled {label}"))
}

/// The open About's Close button.
fn about(ui: &AppWindow) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(ui, "Close").next()
}

/// A search list's row; key caps show the same names, so match the role too.
fn list_item(ui: &AppWindow, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, label)
        .find(|e| e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::ListItem))
        .unwrap_or_else(|| panic!("no list item {label}"))
}

fn set_by_label(ui: &AppWindow, label: &str, value: &str) {
    by_label(ui, label).set_accessible_value(value);
}

/// "unknown" in the form each widget uses. A choice can't put it in its value (std ComboBox
/// ties that to the shown text), so it says so in the description. Switches and sliders say
/// it in both, because AT-SPI drops string values; everything else says it in the value.
fn reads_unknown(ui: &AppWindow, id: &str) -> bool {
    let e = element(ui, id);
    let value = e.accessible_value().unwrap_or_default();
    let described = e.accessible_description().is_some_and(|d| d == "unknown");
    match e.type_name().as_deref() {
        Some("ComboBox") => value.is_empty() && described,
        Some("Switch" | "Slider") => value == "unknown" && described,
        _ => value == "unknown",
    }
}

fn value(ui: &AppWindow, id: &str) -> String {
    element(ui, id)
        .accessible_value()
        .unwrap_or_default()
        .to_string()
}

fn devices(ui: &AppWindow) -> Vec<crate::Device> {
    ui.global::<Backend>().get_devices().iter().collect()
}

fn controls(ui: &AppWindow, device: &str) -> Vec<Control> {
    let d = devices(ui)
        .into_iter()
        .find(|d| d.id == device)
        .unwrap_or_else(|| panic!("no {device}"));
    d.controls.iter().collect()
}

fn control(ui: &AppWindow, device: &str, id: &str) -> Control {
    controls(ui, device)
        .into_iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("no {device}/{id}"))
}

fn find(ui: &AppWindow, id: &str) -> Option<ElementHandle> {
    let id = id.to_string();
    ElementQuery::from_root(ui)
        .match_descendants()
        .match_predicate(move |e| e.accessible_id().is_some_and(|a| a == id.as_str()))
        .find_first()
}

/// A control renders as an element with its id, or, for composite widgets (keyboard,
/// strip, button map), as elements whose ids start with `<id>/`.
fn renders(ui: &AppWindow, id: &str) -> bool {
    let prefix = format!("{id}/");
    let id = id.to_string();
    ElementQuery::from_root(ui)
        .match_descendants()
        .match_predicate(move |e| {
            e.accessible_id()
                .is_some_and(|a| a == id.as_str() || a.starts_with(&prefix))
        })
        .find_first()
        .is_some()
}

/// Presses and releases one key on the window's focused element.
fn key(ui: &AppWindow, text: &str) {
    use slint::platform::WindowEvent;
    let text: slint::SharedString = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

/// Turns the mouse wheel over a drop-down, a little down and back up, then with a button held:
/// the page scrolls, and the drop-down keeps its value and never reads as disabled.
async fn wheel_over(ui: &AppWindow, id: &str) {
    use slint::platform::WindowEvent;
    let combo = || element(ui, id);
    let middle = || {
        let (p, s) = (combo().absolute_position(), combo().size());
        slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0)
    };
    let value = combo().accessible_value();
    let turn = |delta_y: f32| {
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: middle(),
            delta_x: 0.0,
            delta_y,
        });
        // at once: a screen reader's update comes later, from the event loop
        assert_eq!(combo().accessible_enabled(), Some(true), "enabled: {id}");
        assert_eq!(combo().accessible_value(), value, "the wheel changed {id}");
    };
    let top = combo().absolute_position().y;
    // each after a pause: for 0.8 s after a scroll the page takes the wheel before the box
    for (delta, y) in [(-20.0, top - 20.0), (20.0, top)] {
        sleep(Duration::from_millis(900)).await;
        turn(delta);
        until("the page scrolled", || {
            (combo().absolute_position().y - y).abs() < 0.5
        })
        .await;
    }
    // the right button, which doesn't open the list
    sleep(Duration::from_millis(900)).await;
    let (position, button) = (middle(), PointerEventButton::Right);
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    turn(-20.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    assert_eq!(combo().accessible_enabled(), Some(true), "enabled: {id}");
}

/// #1184: the second click of a double-click on `button`, which is in view, leaves its question
/// open. Escape closes it.
async fn double_click_asks(ui: &AppWindow, button: &ElementHandle, question: &str) {
    let asks = || ElementHandle::find_by_accessible_label(ui, question).count() > 0;
    sleep(PAUSE).await;
    let at = middle(button);
    for click in ["first", "second"] {
        mouse(ui, at, true);
        mouse(ui, at, false);
        assert!(asks(), "{question}: not open after the {click} click");
    }
    key(ui, "\u{1b}");
    assert!(!asks(), "{question}: Escape left it open");
}

/// #1184: a double-click on a colour picks none, also where its picker opens over it, as a low
/// window has room neither below nor above it.
async fn double_click_on_a_colour(ui: &AppWindow) {
    const SWATCH: &str = "mock:mouse/color";
    // where the picker, pushed up into the window, has its colours over the button's middle
    const PLACE: f32 = 235.0;
    select(ui, "mock:mouse").await;
    let backend = ui.global::<Backend>();
    let tall = ui.window().size();
    (ui.window()).set_size(slint::LogicalSize::new(1400.0, 440.0));
    sleep(PAUSE).await;
    let up = middle(&element(ui, SWATCH)).y - PLACE;
    backend.set_page_y(backend.get_page_y() - up);
    sleep(PAUSE).await;
    let at = middle(&element(ui, SWATCH));
    assert!((at.y - PLACE).abs() < 2.0, "the colour is at {at:?}");
    let before = value(ui, SWATCH);
    let open = || ElementHandle::find_by_accessible_label(ui, "Preset red").count() > 0;
    for _ in 0..2 {
        mouse(ui, at, true);
        mouse(ui, at, false);
        assert!(open(), "the picker isn't open");
    }
    assert_eq!(value(ui, SWATCH), before, "the second click picked it");
    // after the pause the picker takes the mouse
    sleep(PAUSE).await;
    mouse(ui, at, true);
    mouse(ui, at, false);
    assert_ne!(value(ui, SWATCH), before, "still deaf, or not over it");
    crate::glue::close_popups(ui);
    ui.window().set_size(tall);
    sleep(PAUSE).await;
    select(ui, "mock:keyboard").await;
}

/// #1203: a line that a screen reader is told of is no live region while it has nothing to say, nor
/// as it goes. Its last change would be announced, and Orca drops what comes right after that.
async fn lines_go_silently(ui: &AppWindow) {
    use i_slint_core::items::AccessibleLiveness::{Off, Polite};
    let backend = ui.global::<Backend>();
    let live = |e: &ElementHandle| e.accessible_live_region();

    // straight in the window, where `find` doesn't look
    let is_applied = |e: &ElementHandle| e.accessible_id().as_deref() == Some("applied");
    let query = ElementQuery::from_root(ui).match_predicate(is_applied);
    let applied = query.find_first().expect("the line");
    backend.set_applied("".into());
    assert_eq!(live(&applied), Some(Off));
    backend.set_applied("LED count: 3".into());
    assert_eq!(live(&applied), Some(Polite));

    let notice = element(ui, "file-notice");
    assert_eq!(live(&notice), Some(Off));
    backend.set_file_notice("damaged".into());
    assert_eq!(live(&notice), Some(Polite));
    backend.set_file_notice("".into());

    // the banner and the line that says the device is being read
    let all = backend.get_devices();
    let row = backend.get_selected() as usize;
    let before = all.row_data(row).unwrap();
    let show = |state, reading| {
        let mut d = before.clone();
        (d.state, d.reading) = (state, reading);
        all.set_row_data(row, d);
    };
    use crate::DeviceState::{Disconnected, Error, Ok, Refused};
    let reading = element(ui, &format!("reading:{}", before.id));
    show(Ok, true);
    assert_eq!(live(&reading), Some(Polite));
    for state in [Refused, Error, Disconnected] {
        show(state, false);
        assert_eq!(live(&reading), Some(Off));
        let banner = element(ui, &format!("status:{}", before.id));
        assert_eq!(live(&banner), Some(Polite), "{state:?}");
        show(Ok, false);
        // it is still there until the next frame
        assert_eq!(live(&banner), Some(Off), "it says its last text");
    }
    all.set_row_data(row, before);

    press(ui, "scenes");
    until("Scenes", || find(ui, "scenes/save-name").is_some()).await;
    backend.set_scene_save_error("Couldn't save".into());
    let error = by_label(ui, "Couldn't save");
    assert_eq!(live(&error), Some(Polite));
    backend.set_scene_save_error("".into());
    assert_eq!(live(&error), Some(Off));
    let summary = element(ui, "scenes/summary");
    let before = backend.get_scene_summary();
    backend.set_scene_summary("".into());
    assert_eq!(live(&summary), Some(Off));
    backend.set_scene_summary("shown".into());
    assert_eq!(live(&summary), Some(Polite));
    backend.set_scene_summary(before);
    select(ui, "mock:keyboard").await;
}

/// #1118: the second click of a double click on a list's entry, or on a question's button, comes
/// when that is gone. It mustn't press what lay underneath; a click elsewhere works at once.
async fn second_click_does_nothing(ui: &AppWindow) {
    use slint::platform::WindowEvent;
    const MODE: &str = "mock:keyboard/mode";
    const SLIDER: &str = "mock:keyboard/brightness";
    select(ui, "mock:keyboard").await;
    (ui.window()).set_size(slint::LogicalSize::new(1400.0, 6000.0));
    ui.global::<Backend>().set_page_y(0.0);
    sleep(PAUSE).await;
    let click = |at| {
        mouse(ui, at, true);
        mouse(ui, at, false);
    };
    let first = ui.get_ignored_presses();
    let ignored = || ui.get_ignored_presses() - first;
    let rows = || {
        let found = ElementHandle::find_by_element_type_name(ui, "OptionList").next();
        found.map(|list| {
            let is_row = |e: &ElementHandle| e.accessible_role() == Some(AccessibleRole::ListItem);
            let all = list.query_descendants().match_predicate(is_row).find_all();
            // their places count from the list's corner, which is right under the box
            let combo = element(ui, MODE);
            let (at, height) = (combo.absolute_position(), combo.size().height);
            let place = |e: &ElementHandle| {
                let p = middle(e);
                slint::LogicalPosition::new(at.x + p.x, at.y + height + 2.0 + p.y)
            };
            all.iter().map(place).collect::<Vec<_>>()
        })
    };
    let (slider, bright) = (element(ui, SLIDER), value(ui, SLIDER));
    let (at, size) = (slider.absolute_position(), slider.size());
    click(middle(&element(ui, MODE)));
    let over = rows().expect("no list").into_iter().find(|p| {
        (at.x..at.x + size.width).contains(&p.x) && (at.y..at.y + size.height).contains(&p.y)
    });
    let over = over.expect("no entry above the slider");
    click(over);
    assert!(rows().is_none(), "the first click picked nothing");
    click(over);
    assert_eq!(value(ui, SLIDER), bright, "it moved the slider underneath");
    assert_eq!(ignored(), 1);
    // the same place once more after the pause, as a click of its own
    sleep(PAUSE).await;
    click(over);
    assert_ne!(value(ui, SLIDER), bright, "still deaf");

    // a hand that shakes a little is still there; one that went elsewhere isn't
    let to = |x: f32, y: f32| {
        let position = slint::LogicalPosition::new(x, y);
        ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
    };
    click(middle(&element(ui, MODE)));
    let entry = rows().expect("no list")[0];
    click(entry);
    to(entry.x, entry.y);
    let near = slint::LogicalPosition::new(entry.x + 3.0, entry.y - 3.0);
    click(near);
    assert_eq!(ignored(), 2, "three pixels away");
    let box_ = middle(&element(ui, MODE));
    to(box_.x, box_.y);
    click(box_);
    assert!(rows().is_some(), "deaf elsewhere");
    // the keyboard makes no second click
    key(ui, "\n");
    assert!(rows().is_none());
    click(box_);
    assert!(rows().is_some(), "deaf after a key");
    key(ui, "\u{1b}");

    // a finger's taps come without a move: elsewhere they work at once too (#1170)
    sleep(PAUSE).await;
    let tap = |at: slint::LogicalPosition| {
        use i_slint_core::input::TouchPhase::{Ended, Started};
        for phase in [Started, Ended] {
            let touch = i_slint_core::platform::InternalEvent::Touch {
                id: 0,
                position: i_slint_core::lengths::LogicalPoint::new(at.x, at.y),
                phase,
                event_time: None,
                history: Default::default(),
            };
            ui.window().dispatch_event(WindowEvent::internal(touch));
        }
    };
    set(ui, SLIDER, &bright);
    barrier(ui).await;
    let before = ignored();
    click(box_);
    tap(over);
    assert!(rows().is_none(), "the tap picked nothing");
    let beside = slint::LogicalPosition::new(over.x + 20.0, over.y);
    tap(beside);
    assert_eq!(value(ui, SLIDER), bright, "the second tap moved the slider");
    assert_eq!(ignored(), before + 1);
    sleep(PAUSE).await;
    click(box_);
    tap(over);
    assert!(rows().is_none(), "the tap picked nothing");
    let far = slint::LogicalPosition::new(at.x + size.width * 0.6, over.y);
    assert!(far.x - over.x > 40.0);
    tap(far);
    until("the slider under the tap", || value(ui, SLIDER) != bright).await;
    assert_eq!(ignored(), before + 1, "deaf to a tap elsewhere");

    // a question's buttons, and About's
    sleep(PAUSE).await;
    for (opener, button) in [
        (element(ui, "mock:keyboard/reset"), "Cancel"),
        (by_label(ui, "About RGB GUI"), "Close"),
    ] {
        let before = ignored();
        click(middle(&opener));
        sleep(PAUSE).await; // the question is deaf at first itself
        let e = by_label(ui, button);
        let (position, left) = (in_popup(ui, &e), PointerEventButton::Left);
        e.single_click(left).await;
        let gone = ElementHandle::find_by_accessible_label(ui, button).next();
        assert!(gone.is_none(), "{button}");
        // where the pointer is, so without a move
        for event in [
            WindowEvent::PointerPressed {
                position,
                button: left,
            },
            WindowEvent::PointerReleased {
                position,
                button: left,
            },
        ] {
            ui.window().dispatch_event(event);
        }
        assert_eq!(ignored(), before + 1, "{button}");
        sleep(PAUSE).await;
    }
    set(ui, SLIDER, &bright);
    barrier(ui).await;
}

/// Where the middle of an element of the open pop-up is in the window: its own place counts from
/// the pop-up's corner.
fn in_popup(ui: &AppWindow, e: &ElementHandle) -> slint::LogicalPosition {
    use i_slint_core::window::{PopupWindowLocation, WindowInner};
    let mut at = middle(e);
    let popups = WindowInner::from_pub(ui.window()).active_popups();
    if let Some(PopupWindowLocation::ChildWindow(corner)) = popups.last().map(|p| &p.location) {
        at.x += corner.x;
        at.y += corner.y;
    }
    at
}

/// #1175: the message box goes while a list is open, and the list moves with its button. For half a
/// second a click in it does nothing, as on the page.
async fn open_list_waits(ui: &AppWindow) {
    let click = |at| {
        mouse(ui, at, true);
        mouse(ui, at, false);
    };
    let backend = ui.global::<Backend>();
    backend.invoke_macro_open("mock:keyboard".into(), "macros".into(), 0);
    let usage = || backend.get_macro_edit().steps.row_data(0).unwrap().usage;
    let mode = || value(ui, "mock:keyboard/mode");
    let was = mode();
    let other = if was == "Wave" { "Static" } else { "Wave" };
    for (opener, entry) in [("macros/step/0/key", "B"), ("mode", other)] {
        accepted(ui).await;
        refuse(ui).await;
        sleep(PAUSE).await;
        let before = (usage(), mode());
        click(middle(&element(ui, &format!("mock:keyboard/{opener}"))));
        let old = in_popup(ui, &list_item(ui, entry));
        barrier(ui).await;
        until("no refusal", || !keyboard_refused(ui)).await;
        frame(ui);
        sleep(Duration::from_millis(50)).await; // `changed` handlers run on the next turn
        let new = in_popup(ui, &list_item(ui, entry));
        assert!(new.y < old.y - 20.0, "{opener}: from {old:?} to {new:?}");
        click(new);
        assert_eq!((usage(), mode()), before, "{opener}: a click as it moved");
        list_item(ui, entry); // still open
        sleep(PAUSE).await;
        click(new);
        until("picked", || (usage(), mode()) != before).await;
    }
    press(ui, "mock:keyboard/macros/discard");
    set(ui, "mock:keyboard/mode", &was);
    accepted(ui).await;
}

/// Longer than the mouse's pause after the page moved (app-window.slint, `pause`).
const PAUSE: Duration = Duration::from_millis(700);

fn middle(e: &ElementHandle) -> slint::LogicalPosition {
    let (at, size) = (e.absolute_position(), e.size());
    slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0)
}

/// Moves the pointer to `position` and presses or releases the left button there, at once.
fn mouse(ui: &AppWindow, position: slint::LogicalPosition, down: bool) {
    use slint::platform::WindowEvent::{PointerMoved, PointerPressed, PointerReleased};
    let button = PointerEventButton::Left;
    ui.window().dispatch_event(PointerMoved { position });
    ui.window().dispatch_event(match down {
        true => PointerPressed { position, button },
        false => PointerReleased { position, button },
    });
}

fn element(ui: &AppWindow, id: &str) -> ElementHandle {
    find(ui, id).unwrap_or_else(|| panic!("no element {id}"))
}

fn set(ui: &AppWindow, id: &str, value: &str) {
    element(ui, id).set_accessible_value(value);
}

async fn single_click(ui: &AppWindow, id: &str) {
    let button = PointerEventButton::Left;
    element(ui, id).single_click(button).await;
}

fn press(ui: &AppWindow, id: &str) {
    element(ui, id).invoke_accessible_default_action();
}

/// #550: the keys pressed while recording become steps of the open macro.
async fn recording(ui: &AppWindow, connection: &crate::glue::Connection) {
    use slint::winit_030::winit::keyboard::KeyCode::{Escape, KeyA, Tab};
    let edit = || ui.global::<Backend>().get_macro_edit();
    let key = |key, down| connection.key(ui, key, down, false);
    let id = |part: &str| format!("mock:keyboard/macros/{part}");
    let note = || element(ui, &id("record-note")).accessible_label().unwrap();
    ui.global::<Backend>()
        .invoke_macro_open("mock:keyboard".into(), "macros".into(), 0);
    let before = edit().steps.row_count();
    assert!(!key(KeyA, true), "taken with no recording");
    press(ui, &id("pauses")); // off
    press(ui, &id("record"));
    assert!(edit().recording);
    assert!(note().contains("hold Escape for 2 seconds"), "{}", note());
    let heard = || ui.global::<Backend>().get_applied();
    until("how to stop, said (#1104)", || heard() == note().as_str()).await;
    // the steps stay where they are, but nothing edits them
    let delete = || element(ui, &id("step/0/delete")).accessible_enabled();
    assert_eq!(delete(), Some(false));
    let shown = edit().steps;
    assert!(!key(KeyA, false), "the app saw its press");
    assert!(key(Tab, true) && key(Tab, false));
    press(ui, &id("record")); // stop
    assert!(!edit().recording && edit().dirty);
    let steps = edit().steps;
    assert!(steps == shown, "a new model: every row was rebuilt");
    let added: Vec<_> = steps
        .iter()
        .skip(before)
        .map(|s| (s.usage, s.down))
        .collect();
    assert_eq!(added, [(0x0007_002B, true), (0x0007_002B, false)]);
    assert!(note().contains("2 steps were added"), "{}", note());
    until("the end, said", || heard() == note().as_str()).await;
    let key_of = element(ui, &id(&format!("step/{before}/key")));
    assert_eq!(key_of.accessible_description().as_deref(), Some("Tab"));
    assert_eq!(delete(), Some(true));
    // held Escape stops it and isn't recorded
    press(ui, &id("record"));
    assert!(key(Escape, true));
    until("a held Escape to stop it", || !edit().recording).await;
    assert_eq!(edit().steps.row_count(), before + 2);
    assert!(key(Escape, false), "its press was kept from the app");
    // another page does, too
    press(ui, &id("record"));
    select(ui, "mock:mouse").await;
    until("another page to stop it", || !edit().recording).await;
    select(ui, "mock:keyboard").await;
    let pauses = element(ui, &id("pauses")).accessible_checked();
    assert_eq!(pauses, Some(false), "on again after another page (#769)");
    by_label(ui, "Discard the changes to Macro 1").invoke_accessible_default_action();
    assert!(!edit().dirty && edit().record_note.is_empty());
    until("discarded, said", || heard() == "Changes discarded").await;
    // About does, too, and gets the keys (#769)
    sleep(Duration::from_millis(100)).await; // the page change above also ends one, a turn later
    press(ui, &id("record"));
    sleep(Duration::from_millis(100)).await; // the button's focus is noticed in the next turn
    assert!(edit().recording);
    // and also after a refused change (#829); the page stays (#872)
    let backend = ui.global::<Backend>();
    let size = ui.window().size();
    (ui.window()).set_size(slint::LogicalSize::new(1100.0, 720.0));
    backend.set_page_y(200.0 - element(ui, &id("record")).absolute_position().y);
    sleep(Duration::from_millis(100)).await;
    let at = backend.get_page_y();
    refuse_own(ui, "macros").await;
    sleep(Duration::from_millis(600)).await; // Slint scrolls smoothly
    assert_eq!(backend.get_page_y(), at);
    backend.set_page_y(0.0);
    ui.window().set_size(size);
    assert!(edit().recording);
    // the same refusal once more leaves the banner as it is, so it's said from here (#1104)
    let message = || {
        let all = devices(ui);
        let keyboard = all.iter().find(|d| d.id == "mock:keyboard").unwrap();
        keyboard.message.clone()
    };
    assert_ne!(heard(), message(), "the banner says the first one");
    for _ in 0..2 {
        backend.set_applied("".into());
        send_wrong(ui, "macros");
        let whole = || heard() == format!("Not changed: {}", message());
        until("the refusal again, said", whole).await;
    }
    by_label(ui, "About RGB GUI").invoke_accessible_default_action();
    until("About to stop it", || !edit().recording).await;
    assert!(!key(Escape, true) && !key(Escape, false));
    assert!(!edit().dirty, "nothing was added");
    crate::glue::close_popups(ui);
    accepted(ui).await;
}

/// Builds the new rows, as a frame would.
fn frame(ui: &AppWindow) {
    let position = slint::LogicalPosition::new(1.0, 1.0);
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
}

/// The mock keyboard's Fn, whose key mode it refuses to change.
fn fn_key(ui: &AppWindow) -> i32 {
    let modes = control(ui, "mock:keyboard", "key-mode").keys;
    modes.iter().find(|k| k.label == "Fn").unwrap().led
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::from_rgb_u8(r, g, b)
}

fn keyboard_refused(ui: &AppWindow) -> bool {
    let all = devices(ui);
    let keyboard = all.iter().find(|d| d.id == "mock:keyboard").unwrap();
    keyboard.state == crate::DeviceState::Refused
}

/// What a screen reader hears of a mouse that is unplugged, besides its banner (#1183).
async fn gone(ui: &AppWindow, connection: &crate::glue::Connection) {
    use std::sync::atomic::Ordering::Relaxed;
    let unplugged = &rgbgui::devices::mock::MOUSE_GONE;
    let refresh = || connection.sender()(rgbgui::worker::Command::Refresh);
    let mouse = || devices(ui).into_iter().find(|d| d.id == "mock:mouse");
    let backend = ui.global::<Backend>();
    unplugged.store(true, Relaxed);
    refresh();
    until("unplugged", || {
        mouse().unwrap().state == crate::DeviceState::Disconnected
    })
    .await;
    // the banner stays the same, so it's said from here: all of it, also at the first change
    for _ in 0..2 {
        backend.set_applied("".into());
        backend.invoke_set_value("mock:mouse".into(), "dpi".into(), 900.0);
        let whole = format!("Disconnected: {}", mouse().unwrap().message);
        until("still unplugged, said", || {
            backend.get_applied() == whole.as_str()
        })
        .await;
    }
    // back again: said once
    unplugged.store(false, Relaxed);
    refresh();
    let heard = || backend.get_applied();
    until("back, said", || heard() == "Mock Mouse: ready again").await;
    backend.set_applied("".into());
    refresh();
    barrier(ui).await;
    assert_eq!(heard(), "");
}

/// A value of another kind for this control of the mock keyboard, which refuses it.
fn send_wrong(ui: &AppWindow, control: &str) {
    ui.global::<Backend>()
        .invoke_set_toggle("mock:keyboard".into(), control.into(), true);
}

/// A refused change of this control: its row is built anew, the others stay (#964).
async fn refuse_own(ui: &AppWindow, control: &str) {
    send_wrong(ui, control);
    until("refused", || keyboard_refused(ui)).await;
    frame(ui);
    sleep(Duration::from_millis(50)).await; // `changed` handlers run on the next turn
}

/// A change the mock keyboard refuses, a key mode for Fn: every row stays.
async fn refuse(ui: &AppWindow) {
    let fn_led = fn_key(ui);
    let (keyboard, mode) = ("mock:keyboard".into(), "key-mode".into());
    ui.global::<Backend>()
        .invoke_set_text(keyboard, mode, fn_led, "Normal".into());
    until("refused", || keyboard_refused(ui)).await;
    frame(ui);
    sleep(Duration::from_millis(50)).await; // `changed` handlers run on the next turn
}

/// A change it takes, which ends the last one's refusal.
async fn accepted(ui: &AppWindow) {
    barrier(ui).await;
    until("no refusal", || !keyboard_refused(ui)).await;
    frame(ui);
    sleep(PAUSE).await; // the page moved as the banner went
}

/// The macro editor without a mouse (#702): the focus stays in it, and looking changes nothing.
async fn macro_keyboard(ui: &AppWindow) {
    use slint::platform::Key;
    let backend = ui.global::<Backend>();
    let id = |part: &str| format!("mock:keyboard/macros/{part}");
    let down = slint::SharedString::from(Key::DownArrow);
    let steps = || backend.get_macro_edit().steps;
    // whether the box of this id has the focus: Down opens its list
    let focused = async |part: &str| {
        let open = || element(ui, &id(part)).accessible_expanded() == Some(true);
        key(ui, &down);
        until(&format!("the focus on {part}"), open).await;
        key(ui, "\u{1b}");
        until("closed by Escape", || !open()).await;
    };
    let click = async |part: &str| {
        let e = element(ui, &id(part));
        e.single_click(PointerEventButton::Left).await;
    };
    let discard = || press(ui, &id("discard"));
    backend.invoke_macro_open("mock:keyboard".into(), "macros".into(), 0);
    let shown = steps();
    let kinds = || steps().iter().map(|s| s.kind).collect::<Vec<_>>();
    let was = kinds();
    let count = was.len();
    assert!(count >= 3 && was[..3] == [0, 3, 0], "{was:?}");

    // another kind: the focus stays on the box
    click("step/2/kind").await;
    key(ui, &down);
    key(ui, "\n");
    until("another kind", || kinds()[2] != 0).await;
    focused("step/2/kind").await;
    discard();
    until("discarded", || kinds() == was).await;

    // up twice: the same step both times
    let tabs = |n: usize| (0..n).for_each(|_| key(ui, "\t"));
    focused("step/2/kind").await;
    tabs(3); // the key, Press/Release, ↑
    key(ui, " ");
    until("moved", || kinds()[..3] == [0, 0, 3]).await;
    sleep(Duration::from_millis(50)).await; // the focus follows with the next frame
    key(ui, " ");
    let down_of = || steps().iter().take(2).map(|s| s.down).collect::<Vec<_>>();
    until("moved again", || down_of() == [false, true]).await;
    assert_eq!(kinds()[..3], [0, 0, 3]);
    discard();
    until("discarded", || kinds() == was).await;

    // delete a step in the middle: the focus stays in its place, so Space deletes the next one
    click("step/1/kind").await;
    key(ui, "\u{1b}");
    focused("step/1/kind").await;
    tabs(4); // the delay, ↑, ↓, ✕
    for left in (1..count).rev() {
        key(ui, " ");
        until("one less", || kinds().len() == left).await;
        sleep(Duration::from_millis(50)).await;
    }
    // the last one gave it to "Add step"'s box
    focused("add-kind").await;
    discard();
    until("discarded", || kinds() == was).await;
    assert!(steps() == shown, "a new model: every row was rebuilt");

    // the key list opens at the step's key, and only Enter takes another
    let search = "Search Macro 1 step 1 keys";
    let list = || {
        ElementHandle::find_by_accessible_label(ui, search)
            .next()
            .is_some()
    };
    let usage = || steps().row_data(0).unwrap().usage;
    let a = usage();
    press(ui, &id("step/0/key"));
    key(ui, &down);
    assert_eq!(
        list_item(ui, "B").accessible_item_selected(),
        Some(true),
        "Down didn't start at A"
    );
    key(ui, "\u{1b}");
    until("the list closed", || !list()).await;
    assert!(usage() == a && !backend.get_macro_edit().dirty);
    press(ui, &id("step/0/key"));
    key(ui, &down);
    key(ui, "\n");
    until("B", || usage() == a + 1 && !list()).await;
    // a key further down is in view, and marked, as soon as the list opens
    let mut pause = steps().row_data(0).unwrap();
    pause.usage = 0x0007_0048;
    backend.invoke_macro_set_step(0, pause);
    press(ui, &id("step/0/key"));
    let said = || element(ui, &id("step/0/key")).accessible_description();
    assert_eq!(said().as_deref(), Some("Pause"));
    let marked = list_item(ui, "Pause").accessible_item_selected();
    assert_eq!(marked, Some(true));
    key(ui, "\u{1b}");
    until("the list closed", || !list()).await;

    // a key without a name, from another program, is told by its number
    let mut other = steps().row_data(0).unwrap();
    other.usage = 0x0007_0087;
    backend.invoke_macro_set_step(0, other);
    until("the number", || said().as_deref() == Some("0x00070087")).await;

    // Enter after a search takes the first match
    press(ui, &id("step/0/key"));
    set_by_label(ui, search, "f5");
    list_item(ui, "F5");
    key(ui, "\n");
    until("F5", || said().as_deref() == Some("F5") && !list()).await;
    let what = element(ui, &id("step/0/delete")).accessible_description();
    assert_eq!(what.as_deref(), Some("Key F5, Press"));

    // the list opened at F5: a search starts at its top, where the row that Enter takes is (#888)
    press(ui, &id("step/0/key"));
    list_item(ui, "F5");
    set_by_label(ui, search, "1");
    frame(ui);
    let field = ElementHandle::find_by_accessible_label(ui, search)
        .next()
        .unwrap();
    let bottom = field.absolute_position().y + field.size().height;
    let first = list_item(ui, "1").absolute_position().y;
    assert!(first >= bottom && first < bottom + 20.0, "{first} {bottom}");
    // a search that leaves nothing out picks nothing
    set_by_label(ui, search, " ");
    key(ui, "\n");
    sleep(Duration::from_millis(50)).await;
    assert!(list() && said().as_deref() == Some("F5"), "{:?}", said());
    key(ui, "\u{1b}");
    until("the list closed", || !list()).await;

    // the page follows "Add step", whose button moves down with each step
    let add = || element(ui, &id("add"));
    click("add-kind").await;
    key(ui, "\u{1b}");
    let tall = ui.window().size();
    (ui.window()).set_size(slint::LogicalSize::new(1400.0, 720.0));
    sleep(PAUSE).await;
    tabs(1);
    for _ in 0..12 {
        key(ui, "\n");
        sleep(Duration::from_millis(50)).await;
    }
    let (top, height) = (add().absolute_position().y, add().size().height);
    assert_eq!(steps().row_count(), count + 12);
    assert!(top > 0.0 && top + height <= 720.0, "at {top}");
    // but not a step deleted with the mouse, while the button still has the focus (#888)
    let followed = backend.get_page_y();
    backend.set_page_y(followed + 200.0);
    frame(ui);
    let at = backend.get_page_y();
    let delete = middle(&element(ui, &id("step/6/delete")));
    mouse(ui, delete, true);
    mouse(ui, delete, false);
    until("a step less", || steps().row_count() == count + 11).await;
    sleep(Duration::from_millis(50)).await;
    assert_eq!(backend.get_page_y(), at, "the page went to Add step");
    key(ui, "\n"); // it has the focus: the step is back, and the page follows again
    until("a step more", || steps().row_count() == count + 12).await;
    sleep(Duration::from_millis(50)).await;
    assert_ne!(backend.get_page_y(), at);

    // a double-click on the last step's key button picks nothing (#875): the list opens above it,
    // or over it and deaf for a moment where neither side has room
    let last = count + 11;
    let key_id = id(&format!("step/{last}/key"));
    let once = |up: f32| {
        let mut at = middle(&element(ui, &key_id));
        at.y -= up;
        mouse(ui, at, true);
        mouse(ui, at, false);
    };
    let field = format!("Search Macro 1 step {} keys", last + 1);
    let open = || {
        ElementHandle::find_by_accessible_label(ui, &field)
            .next()
            .is_some()
    };
    let used = || steps().row_data(last).unwrap().usage;
    for height in [720.0, 260.0] {
        (ui.window()).set_size(slint::LogicalSize::new(1400.0, height));
        sleep(PAUSE).await;
        let before = used();
        once(0.0);
        assert!(open(), "the list didn't open at {height}");
        once(0.0);
        sleep(Duration::from_millis(50)).await;
        assert_eq!(used(), before, "picked by a double-click at {height}");
        crate::glue::close_popups(ui);
        sleep(PAUSE).await;
        if height == 720.0 {
            once(0.0);
            once(60.0);
            // the second click of a double click on that row does nothing (#1118)
            let ignored = ui.get_ignored_presses();
            once(60.0);
            assert_eq!(ui.get_ignored_presses(), ignored + 1);
            until("a row above the button", || used() != before && !open()).await;
        }
    }
    ui.window().set_size(tall);
    sleep(PAUSE).await;
    // the reason it can't be saved says nothing as it goes (#1203)
    use i_slint_core::items::AccessibleLiveness::{Off, Polite};
    let edit = backend.get_macro_edit();
    let show = |problem: &str| {
        let (problem, edit) = (problem.into(), edit.clone());
        backend.set_macro_edit(crate::MacroEdit { problem, ..edit });
    };
    assert!(edit.dirty);
    show("too long");
    let why = by_label(ui, "Can't save: too long");
    assert_eq!(why.accessible_live_region(), Some(Polite));
    show("");
    assert_eq!(why.accessible_live_region(), Some(Off));
    backend.set_macro_edit(edit);
    discard();

    // after a refused change the editor stays as it is, and Save keeps the focus (#872), also with
    // so many steps that the page can't stand there without them (#1131)
    for _ in 0..10 {
        backend.invoke_macro_insert(0, 3);
    }
    let kind = || element(ui, &id("add-kind")).accessible_value();
    let usual = kind();
    click("add-kind").await;
    key(ui, &down);
    key(ui, "\n");
    let picked = kind();
    assert_ne!(picked, usual);
    tabs(3); // Add step, Repeat, Save
    for saving in [true, false] {
        // it's off meanwhile
        let edit = backend.get_macro_edit();
        backend.set_macro_edit(crate::MacroEdit { saving, ..edit });
        sleep(PAUSE).await;
        assert_eq!(element(ui, &id("save")).accessible_enabled(), Some(!saving));
    }
    (ui.window()).set_size(slint::LogicalSize::new(1400.0, 720.0));
    backend.set_page_y(200.0 - element(ui, &id("save")).absolute_position().y);
    sleep(Duration::from_millis(100)).await;
    let at = backend.get_page_y();
    refuse_own(ui, "macros").await;
    sleep(Duration::from_millis(600)).await; // Slint scrolls smoothly
    assert_eq!(backend.get_page_y(), at);
    backend.set_page_y(0.0);
    ui.window().set_size(tall);
    sleep(PAUSE).await;
    assert_eq!(kind(), picked);
    assert_eq!(backend.get_focused(), id("save"));
    for _ in 1..10 {
        backend.invoke_macro_remove(0);
    }
    key(ui, "\n");
    until("saved", || {
        !backend.get_macro_edit().dirty && !backend.get_macro_edit().saving
    })
    .await;
    assert_eq!(backend.get_applied(), "Macro 1: saved");
    backend.invoke_macro_remove(0);
    press(ui, &id("save"));
    let said = backend.get_applied();
    assert_eq!(said, "", "the same words again would stay silent");
    until("saved again", || {
        !backend.get_macro_edit().dirty && kinds() == was
    })
    .await;
    assert_eq!(backend.get_applied(), "Macro 1: saved");
    accepted(ui).await;
    backend.invoke_macro_insert(0, 3);

    // the device takes no changes now, as during an upload: Discard still works
    backend.invoke_macro_insert(0, 3);
    let control = control(ui, "mock:keyboard", "macros");
    let off = Control {
        disabled: true,
        ..control.clone()
    };
    replace(ui, "mock:keyboard", off);
    let on = |part: &str| element(ui, &id(part)).accessible_enabled();
    until("the editor is off", || on("save") == Some(false)).await;
    assert_eq!(on("discard"), Some(true));
    discard();
    assert!(!backend.get_macro_edit().dirty && usage() == a);
    replace(ui, "mock:keyboard", control);
}

async fn select(ui: &AppWindow, device: &str) {
    press(ui, &format!("device:{device}"));
    let first = controls(ui, device)
        .first()
        .map(|c| format!("{device}/{}", c.id));
    match first {
        Some(id) => until(&format!("{device} page"), || find(ui, &id).is_some()).await,
        None => sleep(Duration::from_millis(50)).await,
    }
}

/// Loads a GIF with that many frames for the keyboard. Its upload takes a second a frame.
async fn load_gif(ui: &AppWindow, frames: i32) {
    use image::{Delay, Frame, Rgba, RgbaImage, codecs::gif::GifEncoder};
    let gif = std::env::temp_dir().join(format!("rgbgui-e2e-{}.gif", std::process::id()));
    let mut encoder = GifEncoder::new(std::fs::File::create(&gif).unwrap());
    let colours = [[255, 0, 0, 255], [0, 0, 255, 255], [0, 255, 0, 255]];
    for c in colours.into_iter().cycle().take(frames as usize) {
        let picture = RgbaImage::from_pixel(8, 8, Rgba(c));
        let delay = Delay::from_numer_denom_ms(200, 1);
        let frame = Frame::from_parts(picture, 0, 0, delay);
        encoder.encode_frame(frame).unwrap();
    }
    drop(encoder); // writes the file's end
    let backend = ui.global::<Backend>();
    let path = gif.to_str().unwrap().into();
    backend.invoke_animation_load("mock:keyboard".into(), "animation".into(), path);
    until("animation loaded", || {
        backend.get_animation().count == frames
    })
    .await;
    std::fs::remove_file(&gif).unwrap();
}

/// Leaves the open question of an upload's `button` while the screen's wait begins, which turns the
/// button off: it keeps the focus all the same, so Enter does nothing until the wait is over, and
/// then asks again (#1177).
async fn left_in_the_wait(ui: &AppWindow, button: &str, question: &str, leave: &str) {
    let shown = |label| ElementHandle::find_by_accessible_label(ui, label).count() > 0;
    let on = |label| by_label(ui, label).accessible_enabled() == Some(true);
    let backend = ui.global::<Backend>();
    backend.invoke_picture_upload("mock:keyboard".into(), "screen".into());
    until("the question's button off", || !on(question)).await;
    key(ui, leave);
    assert!(!shown(question), "{leave:?} left it open");
    assert!(!on(button), "the wait is over already");
    key(ui, "\n");
    assert!(!shown(question), "{button}: it asked in the wait");
    until("the wait to end", || on(button)).await;
    key(ui, "\n");
    until("the question again", || shown(question)).await;
}

/// The animation picker (#319): nothing is sent unasked, an upload shows its progress and can be
/// cancelled, and other devices take changes meanwhile.
async fn animation(ui: &AppWindow) {
    const ID: &str = "mock:keyboard/animation";
    let backend = ui.global::<Backend>();
    let now = || control(ui, "mock:keyboard", "animation");
    backend.invoke_animation_load(
        "mock:keyboard".into(),
        "animation".into(),
        "/no/such.gif".into(),
    );
    until("a load error", || !backend.get_animation().error.is_empty()).await;
    assert!(
        !element(ui, &format!("{ID}/upload"))
            .accessible_enabled()
            .unwrap()
    );
    load_gif(ui, 3).await;
    let edit = backend.get_animation();
    assert_eq!(
        (&*edit.facts, &*edit.time),
        ("All 3 frames are used.", "about 3 seconds")
    );
    until("the load said", || {
        backend.get_applied() == "Animation loaded. All 3 frames are used."
    })
    .await;
    // The preview plays (200 ms a frame): a new frame only repaints. If it touches the page's
    // layout, every frame costs a new one. A refresh does that rightly, hence three tries.
    let below = element(ui, &format!("{ID}/upload"));
    let mut untouched = false;
    for _ in 0..3 {
        let layout = Box::pin(i_slint_core::properties::PropertyTracker::<false>::default());
        layout.as_ref().evaluate(|| below.absolute_position());
        sleep(Duration::from_millis(300)).await;
        untouched |= !layout.is_dirty();
    }
    assert!(
        untouched,
        "a new frame of the preview touches the page's layout"
    );

    // no upload while the box names another file than the one loaded (#621)
    let can_upload = || element(ui, &format!("{ID}/upload")).accessible_enabled();
    assert_eq!(can_upload(), Some(true));
    let file = element(ui, &format!("{ID}/path"));
    file.set_accessible_value("/another.gif");
    assert_eq!(
        can_upload(),
        Some(false),
        "it would send the GIF loaded before"
    );
    file.set_accessible_value(edit.path.clone());
    assert_eq!(can_upload(), Some(true));

    // the time and what it costs are named before anything is sent; Return cancels
    let ask = || press(ui, &format!("{ID}/upload"));
    ask();
    let cost = element(ui, &format!("{ID}/cancel"))
        .accessible_description()
        .unwrap();
    for part in ["about 3 seconds", "can't be read back", "cable plugged in"] {
        assert!(cost.contains(part), "{cost:?} lacks {part:?}");
    }
    key(ui, "\n");
    assert!(
        !backend.get_animation().starting && !now().on,
        "sent unasked"
    );
    let (button, question) = ("Upload the animation", "Upload and replace the animation");
    double_click_asks(ui, &by_label(ui, button), question).await;
    ask();
    left_in_the_wait(ui, button, question, "\u{1b}").await;
    key(ui, "\n");
    let asked = ElementHandle::find_by_accessible_label(ui, question).count();
    assert_eq!(asked, 0, "Return on Cancel left it open");

    let send =
        || by_label(ui, "Upload and replace the animation").invoke_accessible_default_action();
    ask();
    send();
    until("an upload", || now().on).await;
    // its end is said on every page (#1147)
    select(ui, "mock:mouse").await;
    until("the upload to finish", || !now().on).await;
    assert_eq!(now().text, "Sent 3 frames in the last upload.");
    until("the animation upload said", || {
        backend.get_applied() == now().text
    })
    .await;
    select(ui, "mock:keyboard").await;

    // the rest needs an upload that still runs on a slow machine (#770); which frame is shown
    // depends on how old the first progress is
    load_gif(ui, 25).await;
    ask();
    send();
    until("progress", || now().on && now().value > 0.05).await;
    let text = now().text;
    assert!(
        text.starts_with("Frame ") && text.contains(" of 25, about "),
        "{text}"
    );
    // another device takes a change while it runs (not 1600: the quit question sets that later)
    backend.invoke_set_value("mock:mouse".into(), "dpi".into(), 2400.0);
    until("a change on the mouse", || {
        control(ui, "mock:mouse", "dpi").value == 2400.0
    })
    .await;
    assert!(now().on, "the change ended the upload");

    // the same button cancels, and says what is left on the keyboard
    ask();
    until("the cancel", || !now().on).await;
    assert_eq!(
        now().text,
        "Upload stopped. The animation on the keyboard is incomplete. Upload again to replace it."
    );
    // on its own page too, and only once (#1147)
    let said = || backend.get_applied() == now().text;
    until("the end said", said).await;
    backend.set_applied("".into());
    barrier(ui).await;
    sleep(Duration::from_millis(200)).await;
    assert!(!said(), "said twice");
}

/// The macro editor's number boxes (#300), with Macro 1 open and unedited: the mouse wheel
/// scrolls the page and never changes one, focused or not; typing, the arrow keys, the arrow
/// buttons and a screen reader's actions do, within the limits.
async fn number_boxes(ui: &AppWindow) {
    use slint::platform::{Key, WindowEvent};
    let backend = ui.global::<Backend>();
    backend.invoke_macro_insert(0, 2);
    backend.invoke_macro_insert(0, 4);
    let id = |field: &str| format!("mock:keyboard/macros/{field}");
    let boxes = [
        ("step/0/dx", -32768.0, 32767.0, 1.0),
        ("step/0/dy", -32768.0, 32767.0, 1.0),
        ("step/1/button", 1.0, 5.0, 1.0),
        ("step/3/delay", 0.0, 65535.0, 10.0),
        ("repeat", 1.0, 65535.0, 1.0),
    ]
    .map(|(field, min, max, step)| (id(field), min, max, step));
    until("the new steps' boxes", || {
        boxes.iter().all(|(id, ..)| find(ui, id).is_some())
    })
    .await;
    for (id, min, max, step) in &boxes {
        let e = element(ui, id);
        assert_eq!(e.accessible_role(), Some(AccessibleRole::Spinbox), "{id}");
        assert!(e.accessible_label().is_some_and(|l| !l.is_empty()), "{id}");
        assert_eq!(e.accessible_value_minimum(), Some(*min), "{id}");
        assert_eq!(e.accessible_value_maximum(), Some(*max), "{id}");
        assert_eq!(e.accessible_value_step(), Some(*step), "{id}");
    }
    let value = |id: &str| element(ui, id).accessible_value().unwrap_or_default();
    // a point in the box: from its left edge, or from its right one when negative
    let at = |id: &str, x: f32| {
        let (p, s) = (element(ui, id).absolute_position(), element(ui, id).size());
        let x = if x < 0.0 { s.width + x } else { x };
        slint::LogicalPosition::new(p.x + x, p.y + s.height / 2.0)
    };
    let click = |position| {
        let button = PointerEventButton::Left;
        for event in [
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            ui.window().dispatch_event(event);
        }
    };
    let turn = |position, delta_y| {
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y,
        });
    };

    // a window the page doesn't fit in, scrolled to the boxes (only what's in view is found)
    let y = |id: &str| element(ui, id).absolute_position().y;
    let first = &boxes[0].0;
    let top = y(first);
    ui.window().set_size(slint::LogicalSize::new(1400.0, 700.0));
    // from the top: the smaller window scrolled to the box that has the focus
    let middle = slint::LogicalPosition::new(1300.0, 400.0);
    turn(middle, 6000.0);
    turn(middle, 250.0 - top);
    until("the boxes scrolled into view", || {
        find(ui, first).is_some_and(|e| (e.absolute_position().y - 250.0).abs() < 0.5)
    })
    .await;
    for focused in [false, true] {
        for (id, ..) in &boxes {
            if focused {
                click(at(id, 14.0));
            }
            // over the number and over an arrow button; each at another spot than the last:
            // just after a scroll, the page would take a wheel at the same spot before the
            // box sees it
            for (x, delta) in [(14.0, 20.0), (14.0, -20.0), (-17.0, 20.0), (-17.0, -20.0)] {
                let (from, before) = (y(id), value(id));
                turn(at(id, x), delta);
                assert_eq!(value(id), before, "the wheel changed {id}");
                until("the page scrolled", || (y(id) - from - delta).abs() < 0.5).await;
                assert_eq!(value(id), before, "the wheel changed {id}");
            }
        }
    }

    // typing: every number within the limits counts at once, others change nothing
    let press_key = |k: Key| key(ui, &char::from(k).to_string());
    let delay = &boxes[3].0;
    assert_eq!(value(delay), "50");
    click(at(delay, 40.0)); // after the last digit
    press_key(Key::Backspace);
    assert_eq!(value(delay), "5");
    press_key(Key::Backspace);
    assert_eq!(value(delay), "5", "an empty box keeps its number");
    for (typed, holds) in [("7", "7"), ("0", "70"), ("0", "700"), ("0", "7000")] {
        key(ui, typed);
        assert_eq!(value(delay), holds);
    }
    // 70000 is past the limit: the last digit isn't taken, so a digit less than what's shown
    // is 700
    key(ui, "0");
    assert_eq!(value(delay), "7000");
    press_key(Key::Backspace);
    assert_eq!(value(delay), "700");
    press_key(Key::UpArrow);
    assert_eq!(value(delay), "710");
    press_key(Key::DownArrow);
    press_key(Key::DownArrow);
    assert_eq!(value(delay), "690");
    // leaving it does as Enter does
    press_key(Key::Backspace);
    press_key(Key::Backspace);
    press_key(Key::Backspace);
    assert_eq!(value(delay), "6");
    let dy = &boxes[1].0;
    click(at(dy, 40.0));
    sleep(Duration::from_millis(50)).await;
    click(at(delay, 40.0));
    key(ui, "1");
    assert_eq!(value(delay), "61", "the 6 came back when the focus left");
    // a minus sign, where the limits allow one
    click(at(dy, 40.0));
    press_key(Key::Backspace);
    key(ui, "-");
    assert_eq!(value(dy), "0");
    key(ui, "5");
    assert_eq!(value(dy), "-5");
    // but only in front: "-5-" isn't a number, so one digit less is "-"
    key(ui, "-");
    press_key(Key::Backspace);
    key(ui, "7");
    assert_eq!(value(dy), "-7");

    // the arrow buttons, stopping at the limits
    let button = &boxes[2].0;
    for holds in ["2", "3", "4", "5", "5"] {
        click(at(button, -45.0));
        assert_eq!(value(button), holds, "the up button");
    }
    click(at(button, -17.0));
    assert_eq!(value(button), "4", "the down button");
    // a screen reader's actions
    let repeat = &boxes[4].0;
    element(ui, repeat).invoke_accessible_decrement_action();
    assert_eq!(value(repeat), "1");
    element(ui, repeat).invoke_accessible_increment_action();
    assert_eq!(value(repeat), "2");
    set(ui, repeat, "99999");
    assert_eq!(value(repeat), "65535");

    // the staged macro took them all, and Discard brings every box back
    let e = backend.get_macro_edit();
    let steps = &e.steps;
    let (motion, press, pause) = (
        steps.row_data(0).unwrap(),
        steps.row_data(1).unwrap(),
        steps.row_data(3).unwrap(),
    );
    assert_eq!(
        (motion.dx, motion.dy, press.button, pause.ms, e.repeat),
        (0, -7, 4, 61, 65535)
    );
    by_label(ui, "Discard the changes to Macro 1").invoke_accessible_default_action();
    assert_eq!(value(&id("step/1/delay")), "50");
    assert_eq!(value(repeat), "1");
    ui.window()
        .set_size(slint::LogicalSize::new(1400.0, 6000.0));

    // The box shows what Save writes, also when the click on Save leaves the focus in the box:
    // with one digit less than the 7000 saved, it holds 700.
    let delay = &id("step/1/delay");
    let save = async || {
        by_label(ui, "Save Macro 1 to the device")
            .single_click(PointerEventButton::Left)
            .await;
        until("the macro saved", || {
            let e = backend.get_macro_edit();
            !e.saving && !e.dirty
        })
        .await;
    };
    let saved = || backend.get_macro_edit().steps.row_data(1).unwrap().ms;
    sleep(Duration::from_millis(50)).await; // the page settles after the resize
    click(at(delay, 40.0));
    press_key(Key::Backspace);
    press_key(Key::Backspace);
    for digit in ["7", "0", "0", "0", "0"] {
        key(ui, digit);
    }
    assert_eq!(value(delay), "7000");
    save().await;
    assert_eq!(saved(), 7000);
    press_key(Key::Backspace);
    assert_eq!(
        value(delay),
        "700",
        "the box showed another number than the saved one"
    );
    set(ui, delay, "50");
    save().await;
    assert_eq!(saved(), 50);
}

/// Waits until the worker has run every command sent before this: commands run in order, so
/// the reply to a toggle of the mock keyboard's N-key rollover comes after theirs.
async fn barrier(ui: &AppWindow) {
    let on = control(ui, "mock:keyboard", "nkro").on;
    // not a press: the switch may be scrolled out of sight
    ui.global::<Backend>()
        .invoke_set_toggle("mock:keyboard".into(), "nkro".into(), !on);
    until("barrier", || control(ui, "mock:keyboard", "nkro").on != on).await;
}

/// Waits up to 10 s of wall-clock time for `cond`, letting the event loop deliver worker
/// updates meanwhile. On a loaded machine a worker reply can come more than 3 s late, which
/// the old 300-poll wait (about 3 s) failed.
async fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        if Instant::now() > deadline {
            panic!("timed out waiting for {what}");
        }
        sleep(Duration::from_millis(10)).await;
    }
}

fn sleep(duration: Duration) -> impl Future<Output = ()> {
    let state = Rc::new(RefCell::new((false, None::<Waker>)));
    let timer_state = state.clone();
    slint::Timer::single_shot(duration, move || {
        let mut s = timer_state.borrow_mut();
        s.0 = true;
        if let Some(w) = s.1.take() {
            w.wake();
        }
    });
    std::future::poll_fn(move |cx| {
        let mut s = state.borrow_mut();
        if s.0 {
            Poll::Ready(())
        } else {
            s.1 = Some(cx.waker().clone());
            Poll::Pending
        }
    })
}

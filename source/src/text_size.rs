//! GNOME's text size ("Large Text" in its accessibility settings), from the desktop portal.
//! Slint 1.19 follows the font's own size there, but not this factor (#989). Only on Wayland: on
//! X11 the desktop puts it into the screen's scale (`Xft.dpi`), which enlarges the whole window.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedValue;

const GNOME: &str = "org.gnome.desktop.interface";
/// How long the start waits for the first answer, so that the text doesn't grow before the
/// user's eyes. A portal that takes longer (it may only be starting at login) is followed once
/// it answers.
const FIRST: Duration = Duration::from_millis(200);

/// Asks for the size of the window's text in logical px, 0 for the desktop's own. The returned
/// function waits for the first answer; `changed` gets each later one, on a thread of its own.
pub fn watch(changed: impl Fn(f32) + Send + 'static) -> impl FnOnce() -> f32 {
    let (tx, first) = mpsc::sync_channel(0);
    // the first goes to the start, unless it has stopped waiting
    let tell = move |size| {
        if tx.send(size).is_err() {
            changed(size);
        }
    };
    // as winit chooses
    let wayland = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()));
    // on X11, or without a bus, `tell` is dropped and the wait ends at once
    if wayland {
        let watching = thread::Builder::new()
            .name("text-size".into())
            .spawn(move || Connection::session().and_then(|bus| follow(&bus, tell)));
        if let Err(e) = watching {
            eprintln!("rgbgui: the desktop's text size isn't followed: {e}");
        }
    }
    move || first.recv_timeout(FIRST).unwrap_or(0.0)
}

fn follow(bus: &Connection, tell: impl Fn(f32)) -> zbus::Result<()> {
    let portal = Proxy::new(
        bus,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )?;
    // before the first question, so that no change falls between the two
    let changes = portal.receive_signal_with_args("SettingChanged", &[(0, GNOME)])?;
    // `ReadOne` is newer (Ubuntu 22.04 doesn't have it)
    let read = |key: &str| portal.call::<_, _, OwnedValue>("Read", &(GNOME, key));
    let size = || {
        let (font, factor) = (read("font-name").ok()?, read("text-scaling-factor").ok()?);
        size(font.downcast_ref().ok()?, factor.downcast_ref().ok()?)
    };
    let mut last = size();
    tell(last.unwrap_or(0.0));
    for _ in changes {
        let now = size();
        if now != last {
            tell(now.unwrap_or(0.0));
            last = now;
        }
    }
    Ok(())
}

/// The size of `font`, such as "Adwaita Sans 11" (points), times `factor`. None at factor 1.
fn size(font: &str, factor: f64) -> Option<f32> {
    let points: f32 = font.split_whitespace().next_back()?.parse().ok()?;
    let size = points * 96.0 / 72.0 * factor as f32;
    (factor != 1.0 && size.is_finite() && size > 0.0).then_some(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resume::tests::Bus;
    use zbus::object_server::SignalEmitter;
    use zbus::zvariant::Value;

    struct Portal(f64);

    #[zbus::interface(name = "org.freedesktop.portal.Settings")]
    impl Portal {
        /// Wrapped twice, as the real one's.
        fn read(&self, namespace: &str, key: &str) -> Value<'static> {
            assert_eq!(namespace, GNOME);
            Value::Value(Box::new(match key {
                "font-name" => "Adwaita Sans 12".into(),
                _ => self.0.into(),
            }))
        }

        #[zbus(signal)]
        async fn setting_changed(
            emitter: &SignalEmitter<'_>,
            namespace: &str,
            key: &str,
            value: Value<'_>,
        ) -> zbus::Result<()>;
    }

    #[test]
    fn a_text_size_is_followed_while_the_app_runs() {
        let Some(bus) = Bus::start("text-size") else {
            eprintln!("skipped: needs dbus-daemon, and an account for this user");
            return;
        };
        let app = bus.connect();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || follow(&app, |size| tx.send(size).unwrap()));
        let next = || rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(next(), 0.0, "no portal: the start needn't wait");
        const PATH: &str = "/org/freedesktop/portal/desktop";
        let desktop = bus.connect();
        desktop.object_server().at(PATH, Portal(1.0)).unwrap();
        desktop
            .request_name("org.freedesktop.portal.Desktop")
            .unwrap();
        for (factor, size) in [(1.5, 24.0), (1.25, 20.0), (1.0, 0.0)] {
            let portal = desktop
                .object_server()
                .interface::<_, Portal>(PATH)
                .unwrap();
            portal.get_mut().0 = factor;
            let key = "text-scaling-factor";
            let told = Portal::setting_changed(portal.signal_emitter(), GNOME, key, factor.into());
            zbus::block_on(told).unwrap();
            assert_eq!(next(), size, "{factor}");
        }
    }

    #[test]
    fn an_odd_font_or_factor_is_left_to_the_desktop() {
        assert_eq!(size("Adwaita Sans 11", 1.0), None);
        assert_eq!(size("Adwaita Sans", 1.5), None);
        assert_eq!(size("Adwaita Sans 11", 0.0), None);
        assert_eq!(size("Adwaita Sans 11", f64::NAN), None);
        assert_eq!(size("Sans Bold 10.5", 2.0), Some(28.0));
    }
}

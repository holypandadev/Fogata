//! The tray icon on Linux, which the application serves itself on the session bus
//! (fogata-tray). macOS and Windows use the tray_manager plugin instead; there these calls
//! show nothing.

use std::sync::Mutex;

use anyhow::Result;

use crate::frb_generated::StreamSink;

/// A menu entry; one with an empty `key` is a line between entries.
#[derive(Clone, Debug)]
pub struct UiTrayItem {
    pub key: String,
    pub label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiTrayEventKind {
    /// A click on the icon itself.
    Activate,
    /// The menu entry `key` was chosen.
    Item,
}

#[derive(Clone, Debug)]
pub struct UiTrayEvent {
    pub kind: UiTrayEventKind,
    pub key: String,
}

static EVENTS: Mutex<Option<StreamSink<UiTrayEvent>>> = Mutex::new(None);

#[cfg(target_os = "linux")]
static TRAY: Mutex<Option<fogata_tray::Tray>> = Mutex::new(None);

/// Clicks on the icon and its menu from now on; a new call replaces the previous stream.
pub fn tray_events(sink: StreamSink<UiTrayEvent>) -> Result<()> {
    *EVENTS.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    Ok(())
}

/// Shows the icon, a `width` × `height` picture in rows of red, green, blue and alpha
/// bytes, named `title`, with the menu `items`, in place of one shown before. False when
/// no icon is shown: none could be made (no session bus, say), and none was shown before,
/// or the desktop shows no tray icons now (no StatusNotifier host), when one shown before
/// is taken away too, as nobody sees it.
pub async fn show_tray(
    title: String,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    items: Vec<UiTrayItem>,
) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        use fogata_tray::{Event, Item, Pixmap, Spec};

        let spec = Spec {
            id: "fogata".into(),
            title,
            icon: vec![Pixmap {
                width,
                height,
                rgba,
            }],
            items: items
                .into_iter()
                .map(|i| {
                    if i.key.is_empty() {
                        Item::Separator
                    } else {
                        Item::Action {
                            key: i.key,
                            label: i.label,
                        }
                    }
                })
                .collect(),
        };
        let on_event = |event: Event| {
            let event = match event {
                Event::Activate => UiTrayEvent {
                    kind: UiTrayEventKind::Activate,
                    key: String::new(),
                },
                Event::Item(key) => UiTrayEvent {
                    kind: UiTrayEventKind::Item,
                    key,
                },
            };
            if let Some(sink) = EVENTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                let _ = sink.add(event);
            }
        };
        // On the core's runtime, which keeps the icon registered for as long as it is shown.
        let tray = super::app::RUNTIME
            .spawn(fogata_tray::start(spec, on_event))
            .await?;
        let tray = match tray {
            Ok(fogata_tray::Shown::Icon(tray)) => Made::Icon(tray),
            Ok(fogata_tray::Shown::NoHost) => {
                tracing::info!("no tray icon: the desktop shows none");
                Made::NoHost
            }
            Ok(fogata_tray::Shown::Refused) => Made::NotMade,
            Err(e) => {
                tracing::info!("no tray icon: {e}");
                Made::NotMade
            }
        };
        Ok(keep_shown(
            &mut TRAY.lock().unwrap_or_else(|e| e.into_inner()),
            tray,
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (title, width, height, rgba, items);
        Ok(false)
    }
}

/// What came of making the icon (again).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum Made<T> {
    Icon(T),
    /// The desktop shows no tray icons now.
    NoHost,
    /// It could not be made.
    NotMade,
}

/// Puts `new` in `shown`'s place when there is one, and says whether an icon is shown. An
/// icon made again (its menu in another language) that cannot be made leaves the one shown
/// before: without it, the window would hide with nothing to bring it back. With no host
/// that shows icons, the one shown before goes too: nobody sees it, and the window must
/// not hide to it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn keep_shown<T>(shown: &mut Option<T>, new: Made<T>) -> bool {
    match new {
        Made::Icon(icon) => *shown = Some(icon),
        Made::NoHost => *shown = None,
        Made::NotMade => {}
    }
    shown.is_some()
}

/// Takes the icon away, as the application quits.
pub fn hide_tray() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        // Its connection to the bus closes with it, and the watcher forgets it.
        drop(TRAY.lock().unwrap_or_else(|e| e.into_inner()).take());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Made, keep_shown};

    #[test]
    fn an_icon_that_cannot_be_made_again_leaves_the_one_shown() {
        let mut shown = None;
        assert!(!keep_shown(&mut shown, Made::<&str>::NotMade));
        assert!(keep_shown(&mut shown, Made::Icon("English")));
        assert!(keep_shown(&mut shown, Made::NotMade));
        assert_eq!(shown, Some("English"));
        assert!(keep_shown(&mut shown, Made::Icon("Español")));
        assert_eq!(shown, Some("Español"));
    }

    /// With no host that shows icons, the icon shown before is seen by nobody: it goes, and
    /// the window no longer counts on it.
    #[test]
    fn with_no_host_the_icon_shown_before_goes() {
        let mut shown = Some("English");
        assert!(!keep_shown(&mut shown, Made::NoHost));
        assert_eq!(shown, None);
    }
}

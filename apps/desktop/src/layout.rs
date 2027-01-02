//! The saved workspace: `layout.json` in the data directory.

use std::path::Path;
use std::{fs, io};

use gpui_kit::component::dock::{DockAreaState, PanelInfo, PanelState};
use prism_core::InstrumentKey;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::charts::Sync;
use crate::kind::WidgetKind;

/// Raise it when an older app could no longer read the file.
pub const VERSION: u32 = 1;
const FILE: &str = "layout.json";
const OLD_FILE: &str = "layout.old.json";

/// A window's place, in points. On macOS it is counted from the corner of the
/// window's own screen, so it means nothing without that screen.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    /// The screen's lasting id, where the system tells it.
    #[serde(default)]
    pub screen: Option<String>,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub state: WindowState,
}

/// How a window is shown. Maximised or full screen, its frame is the one it
/// goes back to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowState {
    #[default]
    Normal,
    Maximized,
    FullScreen,
}

/// What one widget saves inside the layout.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WidgetState {
    /// The symbol a chart shows.
    pub symbol: Option<InstrumentKey>,
    /// This is the chart that watchlists drive.
    pub active: bool,
    /// Set while the widget is popped out: its own window's place.
    pub window: Option<Frame>,
    /// The kind's own settings.
    pub settings: Value,
}

impl WidgetState {
    /// What can be read of a saved state, and whether that is all of it. A
    /// field that can't be read gets its default.
    pub fn read(saved: &Value) -> (Self, bool) {
        let Value::Object(fields) = saved else {
            return (Self::default(), saved.is_null());
        };
        let (mut state, mut good, mut whole) = (Self::default(), Map::new(), true);
        for (name, value) in fields {
            good.insert(name.clone(), value.clone());
            match serde_json::from_value(Value::Object(good.clone())) {
                Ok(read) => state = read,
                Err(_) => {
                    good.remove(name);
                    whole = false;
                }
            }
        }
        (state, whole)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub version: u32,
    /// The main window's place.
    #[serde(default)]
    pub window: Option<Frame>,
    #[serde(flatten)]
    pub sync: Sync,
    pub dock: DockAreaState,
}

/// The saved layout, or `None` for the default one. A file this version can't
/// use is moved aside, and one it can use only in part is copied, so the next
/// save doesn't lose it. An error means that failed: don't save over the file.
pub fn load(dir: &Path) -> io::Result<Option<Layout>> {
    let (path, old) = (dir.join(FILE), dir.join(OLD_FILE));
    let problem = match fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Layout>(&bytes) {
            Ok(layout) if layout.version <= VERSION => {
                if !readable(&layout.dock.center) {
                    eprintln!("{} is only partly readable", path.display());
                    fs::copy(&path, old)?;
                }
                return Ok(Some(layout));
            }
            Ok(layout) => format!("it is from a newer version ({})", layout.version),
            Err(e) => e.to_string(),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => e.to_string(),
    };
    eprintln!("cannot use {}: {problem}", path.display());
    fs::rename(&path, old)?;
    Ok(None)
}

/// Whether every widget here that this version knows can be read whole. One it
/// doesn't know keeps what it saved.
fn readable(state: &PanelState) -> bool {
    let known = WidgetKind::ALL.iter().any(|k| k.name() == state.panel_name);
    let whole = match &state.info {
        PanelInfo::Panel(saved) if known => WidgetState::read(saved).1,
        _ => true,
    };
    whole && state.children.iter().all(readable)
}

/// Writes a new file and swaps it in, so a crash never leaves half a layout.
pub fn save(dir: &Path, layout: &Layout) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let new = dir.join("layout.json.new");
    fs::write(&new, serde_json::to_vec_pretty(layout)?)?;
    fs::rename(new, dir.join(FILE))
}

/// Whether enough of the frame is on its screen to see it and take hold of
/// it. Each screen is given as its id and its own bounds.
pub fn fits(frame: &Frame, screens: &[Frame]) -> bool {
    let shared = |start: f32, length: f32, from: f32, size: f32| {
        (start + length).min(from + size) - start.max(from)
    };
    screens
        .iter()
        .filter(|screen| frame.screen.is_none() || frame.screen == screen.screen)
        .any(|s| {
            shared(frame.x, frame.width, s.x, s.width) >= 100.
                && shared(frame.y, frame.height, s.y, s.height) >= 40.
        })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const FRAME: Frame = Frame {
        screen: None,
        x: 10.,
        y: 20.,
        width: 800.,
        height: 600.,
        state: WindowState::Normal,
    };

    fn layout() -> Layout {
        Layout {
            version: VERSION,
            window: Some(FRAME),
            sync: Sync {
                symbol: true,
                ..Sync::default()
            },
            dock: DockAreaState {
                center: PanelState::new("chart"),
                ..Default::default()
            },
        }
    }

    #[test]
    fn a_layout_survives_a_save() {
        let home = tempfile::tempdir().unwrap();
        // The data directory does not exist before the engine's first run.
        let dir = home.path().join("prism");
        save(&dir, &layout()).unwrap();
        assert_eq!(load(&dir).unwrap(), Some(layout()));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn a_first_run_has_no_layout() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), None);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn a_damaged_layout_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE), "{\"version\":1,").unwrap();
        assert_eq!(load(dir.path()).unwrap(), None);
        let kept = fs::read_to_string(dir.path().join(OLD_FILE)).unwrap();
        assert_eq!(kept, "{\"version\":1,");
    }

    #[test]
    fn a_newer_layout_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let newer = Layout {
            version: VERSION + 1,
            ..layout()
        };
        save(dir.path(), &newer).unwrap();
        let written = fs::read(dir.path().join(FILE)).unwrap();
        assert_eq!(load(dir.path()).unwrap(), None);
        assert_eq!(fs::read(dir.path().join(OLD_FILE)).unwrap(), written);
    }

    #[test]
    fn a_widget_state_without_fields_gets_defaults() {
        let state: WidgetState = serde_json::from_value(json!({})).unwrap();
        assert_eq!(state, WidgetState::default());
    }

    #[test]
    fn a_widget_saved_with_a_link_colour_is_read_whole() {
        let saved = json!({"link": "green", "symbol": {"exchange": "NSE", "symbol": "TCS"}});
        let (state, whole) = WidgetState::read(&saved);
        assert_eq!(state.symbol.unwrap().to_string(), "NSE:TCS");
        assert!(whole);
    }

    #[test]
    fn a_frame_without_a_state_is_a_normal_window() {
        let saved = json!({"x": 10., "y": 20., "width": 800., "height": 600.});
        assert_eq!(serde_json::from_value::<Frame>(saved).unwrap(), FRAME);
    }

    fn screen(id: &str, x: f32) -> Frame {
        Frame {
            screen: Some(id.into()),
            x,
            y: 0.,
            width: 1000.,
            height: 800.,
            state: WindowState::Normal,
        }
    }

    #[test]
    fn a_window_off_every_screen_does_not_fit() {
        // Windows and X11 count from the corner of the main screen.
        let both = [screen("a", 0.), screen("b", 1000.)];
        let on_b = Frame { x: 1100., ..FRAME };
        assert!(fits(&on_b, &both));
        assert!(!fits(&on_b, &both[..1]));
        // 20 points of it are not enough to grab.
        assert!(!fits(&Frame { x: 980., ..FRAME }, &both[..1]));
    }

    #[test]
    fn a_window_fits_only_its_own_screen() {
        // macOS counts from the corner of each screen, so both start at 0.
        let both = [screen("a", 0.), screen("b", 0.)];
        let on_b = Frame {
            screen: Some("b".into()),
            ..FRAME
        };
        assert!(fits(&on_b, &both));
        assert!(!fits(&on_b, &both[..1]));
    }
}

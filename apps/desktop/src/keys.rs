//! The app's menus and keys.

use gpui_kit::{App, KeyBinding, Menu, MenuItem, actions};

use crate::kill_switch;

actions!(prism, [Quit, ToggleFullScreen, TurnKillSwitchOn]);

pub fn register(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| cx.quit());
    // Without this only the button in the title bar leaves full screen, and
    // that is hidden there.
    cx.on_action(|_: &ToggleFullScreen, cx| {
        // Later, as the window is still busy with the key.
        cx.defer(|cx| {
            if let Some(window) = cx.active_window() {
                window
                    .update(cx, |_, window, _| window.toggle_fullscreen())
                    .ok();
            }
        });
    });
    // On only: turning it off takes the button and a yes.
    cx.on_action(|_: &TurnKillSwitchOn, cx| {
        // Without a window in front, any one can tell of a failure.
        let window = cx.active_window().or_else(|| cx.windows().first().copied());
        if let Some(window) = window {
            kill_switch::turn(true, window, cx);
        }
    });
    let (quit, full_screen, kill_switch) = if cfg!(target_os = "macos") {
        ("cmd-q", "ctrl-cmd-f", "cmd-shift-k")
    } else {
        ("ctrl-q", "f11", "ctrl-shift-k")
    };
    cx.bind_keys([
        KeyBinding::new(quit, Quit, None),
        KeyBinding::new(full_screen, ToggleFullScreen, None),
        KeyBinding::new(kill_switch, TurnKillSwitchOn, None),
    ]);
    cx.set_menus([
        Menu::new("Prism").items([MenuItem::action("Quit Prism", Quit)]),
        Menu::new("Trading").items([MenuItem::action("Turn Kill Switch On", TurnKillSwitchOn)]),
        Menu::new("Window").items([MenuItem::action("Toggle Full Screen", ToggleFullScreen)]),
    ]);
}

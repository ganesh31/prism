//! The app's menus and keys.

use gpui_kit::{App, KeyBinding, Menu, MenuItem, actions};

actions!(prism, [Quit, ToggleFullScreen]);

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
    let (quit, full_screen) = if cfg!(target_os = "macos") {
        ("cmd-q", "ctrl-cmd-f")
    } else {
        ("ctrl-q", "f11")
    };
    cx.bind_keys([
        KeyBinding::new(quit, Quit, None),
        KeyBinding::new(full_screen, ToggleFullScreen, None),
    ]);
    cx.set_menus([
        Menu::new("Prism").items([MenuItem::action("Quit Prism", Quit)]),
        Menu::new("Window").items([MenuItem::action("Toggle Full Screen", ToggleFullScreen)]),
    ]);
}

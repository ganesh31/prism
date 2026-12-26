//! Prism's desktop app: a workspace of widgets (docs/adr/0006). It does not
//! talk to the engine yet; that is P-43.

mod keys;
mod kind;
mod layout;
mod links;
mod place;
mod placeholder;
mod popout;
mod widget;
mod workspace;

use std::path::PathBuf;

use clap::Parser;
use gpui_kit::TaskExt as _;

/// Prism's desktop app.
#[derive(Parser)]
#[command(name = "prism", version)]
struct Args {
    /// Where layout.json lives. Defaults to the OS data directory.
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

fn main() {
    let dir = Args::parse().data_dir.or_else(|| {
        // The same directory as the engine's.
        directories::ProjectDirs::from("", "", "prism").map(|dirs| dirs.data_dir().to_path_buf())
    });
    let Some(dir) = dir else {
        eprintln!("cannot find the home directory; give --data-dir");
        std::process::exit(1);
    };
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            widget::register(cx);
            keys::register(cx);
            workspace::open(dir, cx).detach_and_log_err(cx);
            cx.activate(true);
        });
}

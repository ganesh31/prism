//! Prism's desktop app: a workspace of widgets (docs/adr/0006) and one
//! connection to prism-engine.

mod bar;
mod chart;
mod charts;
mod engine;
mod icons;
mod keys;
mod kill_switch;
mod kind;
mod layout;
mod link;
mod login;
mod place;
mod placeholder;
mod popout;
mod prices;
mod quotes;
mod start;
mod state;
mod watchlist;
mod watchlists;
mod widget;
mod workspace;

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use gpui_kit::TaskExt as _;

/// Prism's desktop app.
#[derive(Parser)]
#[command(name = "prism", version)]
struct Args {
    /// Where layout.json lives. Defaults to the OS data directory.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// The engine's port on 127.0.0.1.
    #[arg(long, default_value_t = 5005)]
    port: u16,
    /// The engine to start when none is running. Defaults to the one next to
    /// this program.
    #[arg(long)]
    engine: Option<PathBuf>,
}

fn main() {
    let args = Args::parse();
    let dir = args.data_dir.or_else(|| {
        // The same directory as the engine's.
        directories::ProjectDirs::from("", "", "prism").map(|dirs| dirs.data_dir().to_path_buf())
    });
    let Some(dir) = dir else {
        eprintln!("cannot find the home directory; give --data-dir");
        std::process::exit(1);
    };
    let config = link::Config {
        port: args.port,
        key: Arc::new(link::key),
        launch: Arc::new(link::launch(args.engine, dir.clone(), args.port)),
        log: dir.join("engine.log"),
        times: link::Times::default(),
    };
    gpui_kit::application()
        .with_assets(icons::Icons)
        .run(move |cx| {
            gpui_kit::init(cx);
            if let Err(e) = engine::connect(config, cx) {
                eprintln!("cannot start the engine connection: {e}");
                std::process::exit(1);
            }
            widget::register(cx);
            keys::register(cx);
            workspace::open(dir, cx).detach_and_log_err(cx);
            cx.activate(true);
        });
}

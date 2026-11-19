//! `soundcraft-cli`: SoundCraft without a window. See the library crate for the commands.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

/// The process allocator: rusty_alloc (Remade With Rust), pure Rust. A double free aborts instead
/// of handing one block to two owners.
#[global_allocator]
static ALLOC: rusty_alloc_api::RustyAlloc = rusty_alloc_api::RustyAlloc;

fn main() {
    soundcraft_cli::logger::install();
    // `args_os`, not `args`: a non-Unicode argument must reach clap, not panic before anything is printed.
    // FH-21: off unless the person starting this says otherwise, with --allow-plugins as the first argument.
    soundcraft_dsp::hosting::start_with_plugins_off();
    let mut args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == "--allow-plugins") {
        args.remove(0);
        soundcraft_dsp::hosting::turn_on_for_this_run();
    }
    let code = soundcraft_cli::run(args, &mut std::io::stdout(), &mut std::io::stderr());
    // The subcommand's engine and its plugin instances are gone by now. This is process teardown,
    // so it lives here and not in `run`, which tests call many times in one process.
    soundcraft_engine::shutdown_plugin_hosts();
    std::process::exit(code);
}

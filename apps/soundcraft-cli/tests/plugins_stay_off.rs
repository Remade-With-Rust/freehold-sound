//! Freehold: the real command line loads no plugin unless told to (FH-21). This runs the program, so it
//! fails if `main` stops turning plugins off.

use std::path::{Path, PathBuf};
use std::process::Command;

const GAIN: &str = "org.soundcraft.test.gain";

fn fixture_folder() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/clap-host/tests/fixture/Cargo.toml");
    let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("clap-fixture-target");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let st = Command::new(cargo)
        .args(["build", "--quiet", "--manifest-path"])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target)
        .env_remove("RUSTFLAGS")
        .status()
        .unwrap();
    assert!(st.success());
    let lib = if cfg!(target_os = "macos") {
        "libclap_fixture.dylib"
    } else if cfg!(windows) {
        "clap_fixture.dll"
    } else {
        "libclap_fixture.so"
    };
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cli-stay-off-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(target.join("debug").join(lib), dir.join("Fixture.clap")).unwrap();
    dir
}

fn list_plugins(folder: &Path, first: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_freehold-sound-cli"))
        .args(first)
        .args(["run", "--cmd", "engine.clap_plugins"])
        .env("CLAP_PATH", folder)
        .env("SOUNDCRAFT_NO_PREFS", "1")
        .env_remove("SOUNDCRAFT_CONTROL_PORT")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn the_program_lists_no_plugin_until_told_to() {
    let folder = fixture_folder();
    // Listing means loading: a CLAP plugin names itself from inside its own binary.
    assert!(!list_plugins(&folder, &[]).contains(GAIN), "off by default");
    assert!(list_plugins(&folder, &["--allow-plugins"]).contains(GAIN), "the same folder is read once a person asks");
}

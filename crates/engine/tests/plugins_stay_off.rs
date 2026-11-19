//! Freehold: a session file's plugins don't run until a person turns them on (FH-21). In its own test
//! program, because the setting is for the whole process. It counts plugin binaries really loaded and
//! hears the plugin in the mix, and the same file must load and play the plugin once turned on, or the
//! rest proves nothing.

use serde_json::json;
use soundcraft_audio_io::{AudioBuffer, BitDepth, EncodeOptions, FileFormat, encode};
use soundcraft_dsp::hosting;
use soundcraft_engine::Engine;
use soundcraft_model::{Insert, Session, TrackKind};
use soundcraft_time::Range;
use std::path::{Path, PathBuf};
use std::process::Command;

const GAIN: &str = "clap:org.soundcraft.test.gain";
const STATE: &[u8] = b"settings only the plugin understands";

/// The test plugin from `crates/clap-host/tests/fixture`, a gain whose param "7" is linear gain, in a
/// folder of its own. Built, but not loaded: that's for the host to do or not.
fn fixture_folder() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../clap-host/tests/fixture/Cargo.toml");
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
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("stay-off-clap-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(target.join("debug").join(lib), dir.join("Fixture.clap")).unwrap();
    dir
}

fn level(s: &Session) -> f32 {
    soundcraft_mix::render_range(s, Range::new(0, 4800), 512)[0][2000]
}

fn insert_of(s: &Session) -> Insert {
    s.tracks.iter().find_map(|t| t.mixer.inserts.iter().flatten().find(|i| i.plugin == GAIN)).cloned().expect("the session keeps its plugin")
}

#[test]
fn plugins_stay_off_until_a_person_chooses() {
    hosting::start_with_plugins_off();
    assert!(!hosting::allowed());
    let folder = fixture_folder();
    assert_eq!(soundcraft_clap_host::add_search_dir(&folder), 0, "a folder is remembered, not read");

    // A session that asks for the plugin at gain 2, as a stranger's file would.
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("stay-off-session-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("tone.wav");
    let tone = AudioBuffer { sample_rate: 48_000, channels: vec![vec![0.25; 4800]] };
    let opts = EncodeOptions { format: FileFormat::Wav, bit_depth: BitDepth::Float32, dither: false, bwf: None };
    std::fs::write(&wav, encode(&tone, &opts).unwrap()).unwrap();
    let mut e = Engine::default();
    e.execute("file.import_audio", &json!({"path": wav.to_str().unwrap()})).unwrap();
    let t = e.session().tracks.iter().find(|t| t.kind == TrackKind::Audio).expect("the imported track").id;
    let dry = level(e.session());
    assert!(dry.abs() > 0.01);
    let mut wanted = Insert::new(GAIN);
    wanted.params.insert("7".into(), 2.0);
    wanted.set_state_bytes(STATE);
    e.session_mut().track_mut(t).unwrap().mixer.inserts[0] = Some(wanted);

    let path = dir.join("stranger.scraft");
    let path = path.to_str().unwrap();
    soundcraft_engine::io::save_session(&mut e, path).unwrap();

    // Off: opening, playing and every way of asking load nothing, and the file loses nothing.
    let mut opened = Engine::default();
    soundcraft_engine::io::open_session(&mut opened, path).unwrap();
    let heard = level(opened.session());
    assert!((heard - dry).abs() < 1e-5, "the plugin isn't heard: {heard} against {dry}");
    assert_eq!(opened.execute("engine.clap_plugins", &json!({})).unwrap(), json!([]));
    assert_eq!(opened.execute("engine.clap_plugins", &json!({"rescan": true})).unwrap(), json!([]));
    assert!(soundcraft_clap_host::scan().is_empty());
    assert!(soundcraft_clap_host::scan_paths(std::slice::from_ref(&folder)).is_empty());
    assert!(soundcraft_clap_host::load_bundle(&folder.join("Fixture.clap")).is_err());
    assert!(soundcraft_clap_host::plugin_info(GAIN).is_none());
    assert!(soundcraft_mix::create_instance(GAIN, None, 48_000.0, 512, 1).is_none());
    assert!(opened.execute("mix.insert", &json!({"track": t.0, "slot": 1, "plugin": GAIN})).is_err(), "nor when asked to");
    assert_eq!(hosting::binaries_loaded(), 0, "no plugin binary was loaded");

    let again = dir.join("saved-while-off.scraft");
    let again = again.to_str().unwrap();
    soundcraft_engine::io::save_session(&mut opened, again).unwrap();
    let mut reopened = Engine::default();
    soundcraft_engine::io::open_session(&mut reopened, again).unwrap();
    let kept = insert_of(reopened.session());
    assert_eq!(kept.state_bytes().as_deref(), Some(STATE), "its settings survive a save while off");
    assert_eq!(kept.params.get("7"), Some(&2.0));
    assert_eq!(hosting::binaries_loaded(), 0);

    // On: the same file loads the plugin and plays through it.
    hosting::choose(true).unwrap();
    assert!((level(reopened.session()) - 2.0 * dry).abs() < 1e-4, "the same file runs its plugin when turned on");
    assert!(hosting::binaries_loaded() > 0, "and the count sees it");
    let list = reopened.execute("engine.clap_plugins", &json!({})).unwrap();
    assert!(list.as_array().unwrap().iter().any(|d| d["id"] == GAIN), "{list}");

    // Off again: a person's choice wins either way, for anything made from now on.
    hosting::choose(false).unwrap();
    assert!(soundcraft_mix::create_instance(GAIN, None, 48_000.0, 512, 1).is_none());
    assert_eq!(reopened.execute("engine.clap_plugins", &json!({})).unwrap(), json!([]));
    assert!((level(reopened.session()) - dry).abs() < 1e-5);
}

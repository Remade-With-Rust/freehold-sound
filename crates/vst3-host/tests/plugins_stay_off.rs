//! Freehold: VST3 plugins stay off until a person turns them on (FH-21). In its own test program,
//! because the setting is for the whole process.

mod common;

use soundcraft_dsp::hosting;

const ID: &str = "vst3:";

#[test]
fn a_loaded_plugin_cant_be_made_or_listed_while_off() {
    // On first: the fixture's own helper needs to read it, and this shows it really runs.
    let dir = common::fixture_dir();
    let listed = soundcraft_vst3_host::scan();
    let first = listed.first().expect("the fixture is listed").clone();
    assert!(first.id.starts_with(ID));
    assert!(soundcraft_vst3_host::create(&first.id).is_some(), "it runs when turned on");
    let loaded = hosting::binaries_loaded();
    assert!(loaded > 0, "and the count sees it");

    hosting::start_with_plugins_off();
    assert!(soundcraft_vst3_host::scan().is_empty());
    assert!(soundcraft_vst3_host::rescan().is_empty());
    assert_eq!(soundcraft_vst3_host::add_search_dir(dir), 0);
    assert!(soundcraft_vst3_host::scan_paths(&[dir.to_path_buf()]).is_empty());
    assert!(soundcraft_vst3_host::load_bundle(&first.path).is_err());
    assert!(soundcraft_vst3_host::create(&first.id).is_none());
    assert_eq!(hosting::binaries_loaded(), loaded, "nothing more was loaded");

    hosting::choose(true).unwrap();
    assert!(soundcraft_vst3_host::scan().iter().any(|d| d.id == first.id), "a person's choice brings it back");
    assert!(soundcraft_vst3_host::create(&first.id).is_some());
    soundcraft_vst3_host::shutdown();
}

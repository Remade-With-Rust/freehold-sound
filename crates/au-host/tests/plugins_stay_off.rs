//! Freehold (FH-21): Audio Units stay off until a person turns them on.
//!
//! The gate is in the registry's scan: off, the scan is empty, so creating an instance by id finds
//! nothing and loads nothing. This proves it against the units Apple ships, by counting the images
//! the process has mapped (dyld), the way the Windows checks count loaded modules: off, creating a
//! unit maps nothing new; on, the same call maps the unit's code, which shows the count can see it.
//! One test, because the setting is for the whole process.
#![cfg(target_os = "macos")]
#![allow(unsafe_code)]

use std::ffi::CStr;
use std::os::raw::c_char;

use soundcraft_au_host as au;
use soundcraft_dsp::hosting;

const LOWPASS: &str = "au:aufx:lpas:appl";
const DELAY: &str = "au:aufx:dely:appl";
const DLS: &str = "au:aumu:dls :appl";

unsafe extern "C" {
    fn _dyld_image_count() -> u32;
    fn _dyld_get_image_name(index: u32) -> *const c_char;
}

/// Every image mapped into this process now.
fn images() -> Vec<String> {
    // SAFETY: dyld's own accessors; an index below the count names a loaded image, and the name
    // is a NUL-terminated string dyld keeps for the image's lifetime. Read once, copied.
    unsafe {
        (0.._dyld_image_count())
            .filter_map(|i| {
                let p = _dyld_get_image_name(i);
                (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
            })
            .collect()
    }
}

fn new_since(before: &[String]) -> Vec<String> {
    images().into_iter().filter(|i| !before.contains(i)).collect()
}

#[test]
fn audio_units_stay_off_until_turned_on() {
    hosting::start_with_plugins_off();
    let before = images();

    // Off: nothing is listed, nothing is made, by any of the ways the engine asks.
    assert!(au::scan().is_empty(), "the scan lists nothing while off");
    assert!(au::rescan().is_empty(), "a rescan lists nothing while off");
    for id in [LOWPASS, DELAY, DLS] {
        assert!(matches!(au::instantiate(id), Err(au::AuError::NotFound(_))), "{id} is refused while off");
        assert!(au::create(id).is_none(), "{id}: the session path gets nothing while off");
        assert!(au::plugin_info(id).is_none(), "{id}: no instance is made to read its parameters");
    }
    let mapped_off = new_since(&before);
    eprintln!("mapped while off: {mapped_off:?}");

    // On: the same calls work, and they map code: the count above could have seen a load.
    hosting::turn_on_for_this_run();
    let listed = au::scan();
    eprintln!("listed when on: {} units", listed.len());
    if !listed.iter().any(|d| d.id == LOWPASS) {
        eprintln!("{LOWPASS} not installed; the on half can't run here");
        return;
    }
    let p = au::instantiate(LOWPASS).expect("on: Apple's low-pass is made");
    let mapped_on = new_since(&before);
    eprintln!("mapped once on: {mapped_on:?}");
    assert!(mapped_on.len() > mapped_off.len(), "making a unit maps code, so the off count means something");
    assert!(mapped_off.is_empty(), "nothing was mapped while off: {mapped_off:?}");
    drop(p);

    // Off again: applies to what is made next, even for a unit made before.
    hosting::choose(false).expect("no choice file: nothing to write");
    assert!(au::scan().is_empty());
    assert!(au::instantiate(LOWPASS).is_err(), "a unit made earlier is refused once off again");
    assert!(au::instantiate(DELAY).is_err());
}

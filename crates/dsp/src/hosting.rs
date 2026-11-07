//! Freehold: third-party plugins stay off until a person turns them on (FH-21).
//!
//! A CLAP, VST3 or Audio Units plugin is a program, loaded into this process with this person's
//! rights, and a session file names the plugins it wants. So a Freehold program calls
//! [`start_with_plugins_off`] first thing, and every host asks [`allowed`] before it loads or lists
//! anything. A session that names a plugin still opens and still keeps that plugin's settings: the
//! plugin just doesn't run.
//!
//! The person's choice lives in its own file, not in the interface settings, because those can be
//! replaced as a whole by a command and a saved layout. Nothing but [`choose`] writes it.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

static OFF: AtomicBool = AtomicBool::new(false);
static LOADED: AtomicUsize = AtomicUsize::new(0);
static CHOICE_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// What [`choose`] writes for on. Anything else in the file, or no file, means off.
const ON: &str = "on";

/// Off for this process until a person says otherwise. The first line of a Freehold `main`.
pub fn start_with_plugins_off() {
    OFF.store(true, Ordering::SeqCst);
}

/// Turn plugins on for this run only, as a command line's flag does. Nothing is saved.
pub fn turn_on_for_this_run() {
    OFF.store(false, Ordering::SeqCst);
}

/// Where the person's choice is kept. Applies what it says, and [`choose`] saves there from now on.
pub fn remember_choice_in(path: PathBuf) {
    let on = read_choice(&path);
    OFF.store(!on, Ordering::SeqCst);
    *CHOICE_FILE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path);
}

fn read_choice(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| text.trim() == ON)
}

/// May a host load or list third-party plugins now?
pub fn allowed() -> bool {
    !OFF.load(Ordering::SeqCst)
}

/// A person's choice, from Preferences. Takes effect at once; instances already running stay until
/// their session closes, and a binary already loaded stays mapped until the program ends. An error
/// means the choice holds for this run but wasn't saved.
pub fn choose(on: bool) -> std::io::Result<()> {
    OFF.store(!on, Ordering::SeqCst);
    let file = CHOICE_FILE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    match file {
        Some(path) => std::fs::write(path, if on { "on\n" } else { "off\n" }),
        None => Ok(()),
    }
}

/// A host loaded a plugin binary, which ran its code. For the tests that prove nothing did.
pub fn note_loaded() {
    LOADED.fetch_add(1, Ordering::SeqCst);
}

/// How many plugin binaries this process has loaded.
pub fn binaries_loaded() -> usize {
    LOADED.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test: the setting is for the whole process.
    #[test]
    fn only_the_word_on_in_the_choice_file_turns_plugins_on() {
        let dir = std::env::temp_dir().join(format!("freehold-sound-choice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("third-party-plugins");
        let _ = std::fs::remove_file(&file);

        assert!(allowed(), "a program that doesn't say gets upstream's default");
        start_with_plugins_off();
        assert!(!allowed());

        remember_choice_in(file.clone());
        assert!(!allowed(), "no file is off");
        for other in ["", "true", "1", "ON", "on please"] {
            std::fs::write(&file, other).unwrap();
            remember_choice_in(file.clone());
            assert!(!allowed(), "{other:?} is off");
        }

        choose(true).unwrap();
        assert!(allowed());
        start_with_plugins_off();
        remember_choice_in(file.clone());
        assert!(allowed(), "a person's choice comes back at the next start");

        choose(false).unwrap();
        start_with_plugins_off();
        remember_choice_in(file.clone());
        assert!(!allowed(), "and so does turning it off");
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }
}

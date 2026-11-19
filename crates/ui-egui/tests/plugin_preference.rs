//! Freehold: Setup > Preferences is how a person turns third-party plugins on (FH-21), and a script
//! that replaces the interface's settings can't. In its own test program: the setting is for the process.

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use serde_json::json;
use soundcraft_dsp::hosting;
use soundcraft_engine::Engine;
use soundcraft_ui_egui::preferences::PreferencesPage;
use soundcraft_ui_egui::{Services, SoundApp};

fn harness() -> Harness<'static, SoundApp> {
    let mut app = SoundApp::new(Engine::default(), None, Services::default());
    app.ui.show_preferences = true;
    app.ui.preferences_page = PreferencesPage::Processing;
    Harness::builder().with_size(egui::vec2(1280.0, 1000.0)).build_ui_state(
        |ui, app: &mut SoundApp| {
            app.logic(&ui.ctx().clone());
            app.ui(ui);
        },
        app,
    )
}

#[test]
fn only_the_preference_turns_plugins_on() {
    hosting::start_with_plugins_off();

    // The interface's settings, wholesale, by command: there is no such field to set.
    let mut app = SoundApp::new(Engine::default(), None, Services::default());
    let _ = app.run("ui.set", json!({"third_party_plugins": true, "allow_third_party_plugins": true, "hosted_plugins": true}));
    assert!(!hosting::allowed(), "ui.set can't turn plugins on");
    assert!(!serde_json::to_string(&app.ui).unwrap().contains("third_party"), "and saved interface settings don't hold it");

    // Ticking isn't choosing until OK.
    let mut h = harness();
    h.run_steps(4);
    h.get_by_label("Allow Third-Party Plugins").click();
    h.run_steps(2);
    assert!(!hosting::allowed(), "still a draft");
    h.get_by_label("Cancel").click();
    h.run_steps(2);
    assert!(!hosting::allowed(), "cancelled");

    let mut h = harness();
    h.run_steps(4);
    h.get_by_label("Allow Third-Party Plugins").click();
    h.run_steps(2);
    h.get_by_label("OK").click();
    h.run_steps(2);
    assert!(hosting::allowed(), "a person's choice");

    let mut h = harness();
    h.run_steps(4);
    h.get_by_label("Allow Third-Party Plugins").click();
    h.run_steps(2);
    h.get_by_label("OK").click();
    h.run_steps(2);
    assert!(!hosting::allowed(), "and it turns off the same way");
}

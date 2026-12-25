#[cfg(feature = "gtk")]
fn main() {
    agi_settings_linux::ui::run();
}

#[cfg(not(feature = "gtk"))]
fn main() {
    eprintln!(
        "AGI Mizar native Settings was built without GTK4/libadwaita. \
         Rebuild with the default `gtk` feature on a Linux desktop."
    );
}

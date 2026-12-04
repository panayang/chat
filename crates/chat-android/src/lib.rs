//! Experimental pure-Rust NativeActivity entry point for the shared iced UI.
//! This is not a production client; Android lifecycle and input need validation.

#[cfg(target_os = "android")]
mod clipboard;
#[cfg(target_os = "android")]
mod gallery;

#[cfg(target_os = "android")]
#[path = "../../chat-desktop/src/main.rs"]
#[allow(dead_code, unused_imports)]
// The compact mobile view exposes only part of the shared prototype.
mod desktop;

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub fn android_main(app: android_activity::AndroidApp) {
    app.set_window_flags(
        android_activity::WindowManagerFlags::SECURE,
        android_activity::WindowManagerFlags::empty(),
    );
    clipboard::set_app(app.clone());
    iced_winit::set_android_app(app);
    if let Err(error) = desktop::run_app() {
        eprintln!("Android iced runtime failed: {error}");
    }
}

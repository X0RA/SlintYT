slint::include_modules!();

mod app;
mod bookmarks;
mod browser;
mod cache;
mod comment_timestamps;
mod config;
mod cookies;
mod feed;
mod github;
mod history;
#[cfg(target_os = "macos")]
mod macos_tools;
mod playback_settings;
mod player;
mod twitch;
mod twitch_library;
mod updates;
mod url_open;
mod watch;
mod youtube;

/// Slint's winit backend reads `SLINT_SCALE_FACTOR` once, so Settings →
/// Interface scale is applied here, before any window or thread exists.
fn apply_scale_override() {
    if std::env::var_os("SLINT_SCALE_FACTOR").is_some() {
        return;
    }
    let scale = config::Store::new()
        .and_then(|s| s.load_settings())
        .ok()
        .and_then(|s| s.interface.scale_override);
    if let Some(scale) = scale.filter(|s| s.is_finite() && *s > 0.) {
        // SAFETY: no other threads exist yet, so nothing reads the
        // environment concurrently.
        unsafe { std::env::set_var("SLINT_SCALE_FACTOR", scale.to_string()) };
    }
}

fn main() -> Result<(), slint::PlatformError> {
    apply_scale_override();
    // A link passed on the command line opens once the app is connected.
    let initial = std::env::args()
        .nth(1)
        .and_then(|arg| url_open::parse(&arg));
    if std::env::var_os("SLINTYT_PREVIEW").is_none() {
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("femtovg".into())
            .require_opengl()
            .select()?;
    }
    let app = AppWindow::new()?;
    slint::set_xdg_app_id("slintyt")?;
    // Keep the runtime alive for the lifetime of the native event loop.
    let runtime = if std::env::var_os("SLINTYT_PREVIEW").is_none() {
        Some(app::wire(&app, initial))
    } else {
        None
    };
    let result = app.run();
    if let Some((runtime, player)) = runtime {
        // The event loop has ended, but final watch reports still need the runtime.
        runtime.block_on(async {
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(8), player.shutdown()).await;
            // An update may be committing files in an elevated helper. Let it
            // finish before dropping the runtime and its subprocess readers.
            updates::shutdown().await;
        });
        runtime.shutdown_background();
    }
    twitch_library::flush();
    result
}

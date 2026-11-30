//! PokéAgent's desktop shell: one window onto the town, plus the server that
//! feeds it, started and stopped with the app.
//!
//! The server runs inside this process, on a thread of its own — it is a
//! library (`pokeagent-server`), so there is no child process to spawn, watch
//! or clean up after. It also serves the built client, so the window loads
//! everything from one origin on :4444 and `client/src/config.ts` needs no
//! special case.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use pokeagent_server::{Config, DEFAULT_PORT, Server};
use tauri::menu::{
    CheckMenuItem, CheckMenuItemBuilder, Menu, MenuBuilder, MenuItemBuilder, SubmenuBuilder,
};
use tauri::webview::{Color, NewWindowResponse};
use tauri::{
    AppHandle, Manager, RunEvent, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent, Wry,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt as _};
use tauri_plugin_dialog::{DialogExt as _, MessageDialogKind};
use tauri_plugin_opener::OpenerExt as _;
use tokio::sync::oneshot;

const PORT: u16 = DEFAULT_PORT;
const WINDOW: &str = "main";

/// Marker that the first-run login-item default has been applied.
const LOGIN_DEFAULT_MARKER: &str = "login-item-default-applied";

mod menu_id {
    pub const OPEN_AT_LOGIN: &str = "open-at-login";
    pub const SHOW_LOG: &str = "show-server-log";
    pub const QUIT: &str = "quit";
    pub const RELOAD: &str = "reload";
    pub const DEVTOOLS: &str = "toggle-devtools";
    pub const VILLAGE: &str = "village";
}

fn origin() -> String {
    format!("http://localhost:{PORT}")
}

/// What the running app holds on to.
struct Shell {
    /// Set once the app is on its way out, so the server stopping isn't an error.
    quitting: AtomicBool,
    server: Mutex<Option<RunningServer>>,
    open_at_login: Mutex<Option<CheckMenuItem<Wry>>>,
}

/// A dialog's title and message.
type Failure = (&'static str, String);

struct RunningServer {
    shutdown: oneshot::Sender<()>,
    thread: JoinHandle<()>,
}

// --- Server log ------------------------------------------------------------

/// Appends everything the server logs to a file the menu can open.
struct FileLogger(Mutex<File>);

impl log::Log for FileLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata())
            && let Ok(mut file) = self.0.lock()
        {
            let _ = writeln!(file, "{}", record.args());
        }
    }

    fn flush(&self) {
        if let Ok(mut file) = self.0.lock() {
            let _ = file.flush();
        }
    }
}

fn log_path(app: &AppHandle) -> PathBuf {
    app.path()
        .app_log_dir()
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("server.log")
}

fn start_logging(path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    writeln!(file, "\n--- starting PokéAgent (unix time {started}) ---")?;
    if log::set_boxed_logger(Box::new(FileLogger(Mutex::new(file)))).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    Ok(())
}

// --- Server ----------------------------------------------------------------

/// Where the built client lives: beside the app when packaged, in the repo
/// when run from source.
fn client_dir(app: &AppHandle) -> PathBuf {
    if tauri::is_dev() {
        return Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("client")
            .join("dist");
    }
    app.path().resource_dir().unwrap_or_default().join("client")
}

/// Tell the user why the app can't run, then quit.
fn fail(app: &AppHandle, (title, message): Failure) {
    app.state::<Shell>().quitting.store(true, Ordering::Relaxed);
    let handle = app.clone();
    app.dialog()
        .message(message)
        .title(title)
        .kind(MessageDialogKind::Error)
        .show(move |_| handle.exit(1));
}

/// Take :4444 and run the server on a thread of its own.
fn start_server(app: &AppHandle) -> Result<(), Failure> {
    let config = Config {
        port: PORT,
        client_url: origin(),
        client_dir: Some(client_dir(app)),
        ..Config::from_env()
    };
    let server = Server::bind(config).map_err(|err| match err.kind() {
        // Something already answering on :4444 is almost always `bun start` —
        // whose server doesn't serve the built client. Say so instead of
        // showing a blank window.
        io::ErrorKind::AddrInUse => (
            "Port 4444 is in use",
            "Another PokéAgent server is already running (probably `bun start`). Stop it and open PokéAgent again."
                .to_string(),
        ),
        _ => (
            "PokéAgent server did not start",
            format!("Could not listen on port {PORT}: {err}"),
        ),
    })?;

    let (shutdown, stopped) = oneshot::channel::<()>();
    let handle = app.clone();
    let thread = thread::Builder::new()
        .name("pokeagent-server".to_string())
        .spawn(move || {
            let result = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .and_then(|runtime| runtime.block_on(server.serve(async { drop(stopped.await) })));
            if let Err(err) = &result {
                log::error!("[Server] {err}");
            }
            log::logger().flush();
            if !handle.state::<Shell>().quitting.load(Ordering::Relaxed) {
                let log = log_path(&handle);
                fail(
                    &handle,
                    (
                        "PokéAgent server stopped",
                        format!(
                            "The town's server exited unexpectedly. Details are in:\n{}",
                            log.display()
                        ),
                    ),
                );
            }
        })
        .map_err(|err| ("PokéAgent server did not start", err.to_string()))?;

    *app.state::<Shell>().server.lock().expect("server lock") =
        Some(RunningServer { shutdown, thread });
    Ok(())
}

/// Stop the server and wait for it: it writes the ledger on its way out.
fn stop_server(app: &AppHandle) {
    let shell = app.state::<Shell>();
    shell.quitting.store(true, Ordering::Relaxed);
    let running = shell.server.lock().expect("server lock").take();
    if let Some(RunningServer { shutdown, thread }) = running {
        let _ = shutdown.send(());
        let _ = thread.join();
    }
}

// --- Window ----------------------------------------------------------------

fn is_ours(url: &Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        && url.port_or_known_default() == Some(PORT)
}

fn create_window(app: &AppHandle) -> tauri::Result<()> {
    let url: Url = origin().parse().expect("origin is a valid URL");
    let open_in_browser = {
        let app = app.clone();
        move |url: &Url| {
            if let Err(err) = app.opener().open_url(url.as_str(), None::<&str>) {
                log::warn!("[Shell] could not open {url}: {err}");
            }
        }
    };
    let window = WebviewWindowBuilder::new(app, WINDOW, WebviewUrl::External(url))
        .title("PokéAgent")
        .inner_size(1440.0, 900.0)
        .min_inner_size(800.0, 500.0)
        .background_color(Color(0x1a, 0x1a, 0x2e, 0xff))
        // Links out of the app open in the real browser.
        .on_navigation({
            let open_in_browser = open_in_browser.clone();
            move |url| {
                if !matches!(url.scheme(), "http" | "https") || is_ours(url) {
                    return true;
                }
                open_in_browser(url);
                false
            }
        })
        .on_new_window(move |url, _features| {
            open_in_browser(&url);
            NewWindowResponse::Deny
        })
        .build()?;

    // On macOS, closing the window leaves the app (and server) running in the
    // dock, so reopening is instant and the town keeps its state.
    if cfg!(target_os = "macos") {
        window.on_window_event({
            let window = window.clone();
            move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        });
    }
    Ok(())
}

fn show_window(app: &AppHandle) {
    match app.get_webview_window(WINDOW) {
        Some(window) => {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        }
        // Not there yet when the server never came up; nothing to show then.
        None if app
            .state::<Shell>()
            .server
            .lock()
            .expect("server lock")
            .is_some() =>
        {
            if let Err(err) = create_window(app) {
                log::error!("[Shell] could not open the window: {err}");
            }
        }
        None => {}
    }
}

// --- Open at login ---------------------------------------------------------

/// Login items only make sense for the installed app, not a run from source.
fn can_open_at_login() -> bool {
    !tauri::is_dev()
}

fn opens_at_login(app: &AppHandle) -> bool {
    can_open_at_login() && app.autolaunch().is_enabled().unwrap_or(false)
}

fn set_open_at_login(app: &AppHandle, enabled: bool) {
    if !can_open_at_login() {
        return;
    }
    let launcher = app.autolaunch();
    let result = if enabled {
        launcher.enable()
    } else {
        launcher.disable()
    };
    if let Err(err) = result {
        log::warn!("[Shell] could not change the login item: {err}");
    }
    // Show what is true now, whatever the click asked for.
    if let Some(item) = &*app
        .state::<Shell>()
        .open_at_login
        .lock()
        .expect("menu lock")
    {
        let _ = item.set_checked(opens_at_login(app));
    }
}

/// Turn "open at login" on the first time the installed app runs. After that
/// the menu item (or System Settings → Login Items) is the user's to change,
/// so this never re-enables it.
fn apply_login_item_default(app: &AppHandle) {
    if !can_open_at_login() {
        return;
    }
    let Ok(data_dir) = app.path().app_data_dir() else {
        return;
    };
    let marker = data_dir.join(LOGIN_DEFAULT_MARKER);
    if marker.exists() {
        return;
    }
    // The Electron build kept its marker under the app's name. Someone who
    // ran that one has already had the default, and may have turned it off.
    let had_default_before = app
        .path()
        .data_dir()
        .is_ok_and(|dir| dir.join("PokeAgent").join(LOGIN_DEFAULT_MARKER).exists());
    if !had_default_before && let Err(err) = app.autolaunch().enable() {
        log::warn!("[Shell] could not add the login item: {err}");
    }
    let _ = fs::create_dir_all(&data_dir);
    let _ = fs::write(marker, "applied");
}

// --- Menu ------------------------------------------------------------------

fn build_menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let open_at_login = CheckMenuItemBuilder::with_id(menu_id::OPEN_AT_LOGIN, "Open at Login")
        .checked(opens_at_login(app))
        .enabled(can_open_at_login())
        .build(app)?;
    let item = |id: &str, text: &str, accelerator: Option<&str>| {
        let builder = MenuItemBuilder::with_id(id, text);
        match accelerator {
            Some(keys) => builder.accelerator(keys).build(app),
            None => builder.build(app),
        }
    };

    let app_menu = SubmenuBuilder::new(app, "PokéAgent")
        .about(None)
        .separator()
        .item(&open_at_login)
        .item(&item(menu_id::SHOW_LOG, "Show Server Log", None)?)
        .separator()
        .hide()
        .hide_others()
        .show_all()
        .separator()
        // Not the predefined Quit: that one terminates the process without
        // giving the server the chance to write the ledger.
        .item(&item(menu_id::QUIT, "Quit PokéAgent", Some("CmdOrCtrl+Q"))?)
        .build()?;
    let edit = SubmenuBuilder::new(app, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;
    let view = SubmenuBuilder::new(app, "View")
        .item(&item(menu_id::RELOAD, "Reload", Some("CmdOrCtrl+R"))?)
        .item(&item(
            menu_id::DEVTOOLS,
            "Toggle Developer Tools",
            Some("Alt+CmdOrCtrl+I"),
        )?)
        .separator()
        .fullscreen()
        .build()?;
    let window = SubmenuBuilder::new(app, "Window")
        .item(&item(menu_id::VILLAGE, "Village", Some("CmdOrCtrl+1"))?)
        .minimize()
        .maximize()
        .build()?;

    *app.state::<Shell>()
        .open_at_login
        .lock()
        .expect("menu lock") = Some(open_at_login);
    MenuBuilder::new(app)
        .items(&[&app_menu, &edit, &view, &window])
        .build()
}

fn on_menu_event(app: &AppHandle, id: &str) {
    let window = app.get_webview_window(WINDOW);
    match id {
        menu_id::OPEN_AT_LOGIN => set_open_at_login(app, !opens_at_login(app)),
        menu_id::SHOW_LOG => {
            if let Err(err) = app
                .opener()
                .open_path(log_path(app).to_string_lossy(), None::<&str>)
            {
                log::warn!("[Shell] could not open the server log: {err}");
            }
        }
        menu_id::QUIT => app.exit(0),
        menu_id::RELOAD => {
            if let Some(window) = window {
                let _ = window.reload();
            }
        }
        menu_id::DEVTOOLS => {
            if let Some(window) = window {
                if window.is_devtools_open() {
                    window.close_devtools();
                } else {
                    window.open_devtools();
                }
            }
        }
        menu_id::VILLAGE => show_window(app),
        _ => {}
    }
}

// --- App -------------------------------------------------------------------

fn main() {
    let app = tauri::Builder::default()
        // First, so a second launch hands over to the running one before anything else happens.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_window(app)
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(Shell {
            quitting: AtomicBool::new(false),
            server: Mutex::new(None),
            open_at_login: Mutex::new(None),
        })
        .on_menu_event(|app, event| on_menu_event(app, event.id().as_ref()))
        .setup(|app| {
            let app = app.handle();
            if let Err(err) = start_logging(&log_path(app)) {
                eprintln!("could not open the server log: {err}");
            }
            apply_login_item_default(app);
            app.set_menu(build_menu(app)?)?;
            match start_server(app) {
                // The server is still replaying the sessions on disk; the
                // window's first request waits in its backlog until it is up.
                Ok(()) => create_window(app)?,
                Err(failure) => fail(app, failure),
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("could not start PokéAgent");

    app.run(|app, event| match event {
        // Clicking the dock icon brings the window back.
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => show_window(app),
        RunEvent::Exit => stop_server(app),
        _ => {}
    });
}

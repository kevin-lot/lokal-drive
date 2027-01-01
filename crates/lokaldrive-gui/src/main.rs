//! The window of Lokal Drive: the Drive tree, to choose what stays here, and the sync status.
//! It only reads the folder and calls the daemon over D-Bus, so closing it stops nothing.

mod availability;
mod console;
mod daemon;
mod prefs;
mod setup;
mod sidebar;
mod status;
mod toast;
mod trash;
mod tree;

use std::cell::RefCell;
use std::env;
use std::future;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::thread;
use std::time::Duration;

use adw::prelude::*;
use futures_channel::oneshot;
use gtk::glib;
use lokaldrive_api::Link;
use lokaldrive_api::Status;
use lokaldrive_exit::OrNone as _;

use crate::availability::tr;
use crate::console::log;
use crate::daemon::Daemon;
use crate::daemon::Event;
use crate::daemon::Events;
use crate::daemon::StatusError;
use crate::sidebar::WindowPage;

const APP_ID: AppId = AppId("me.kevinlot.LokalDrive");
/// A status slower than this shows "not responding" while the call goes on.
const STATUS_SLOW: Duration = Duration::from_secs(3);
/// Shown under the sidebar's title: the version of the release, else 0.0.0 (`LOKALDRIVE_BUILD`,
/// from `mise run local:package` or `build.rs`).
const VERSION: &str = match option_env!("LOKALDRIVE_BUILD") {
    None => env!("CARGO_PKG_VERSION"),
    Some(build) => build,
};

/// The ID of an app for the desktop.
struct AppId(&'static str);

#[derive(Debug, PartialEq, Eq)]
struct BannerText {
    button: Option<&'static str>,
    title: &'static str,
}

/// The page of a failed start.
struct FailedPage {
    page: adw::StatusPage,
    /// Ends when the user asks to try again.
    retry: oneshot::Receiver<()>,
}

/// The window's parts that change after start.
#[derive(Clone)]
struct Ui {
    banner: adw::Banner,
    /// The pages on the left, shown once the daemon answers.
    sidebar: Rc<sidebar::Sidebar>,
    split: adw::OverlaySplitView,
    /// Drive, Preferences, Status and Trash, filled once the daemon answers.
    stack: adw::ViewStack,
    toasts: adw::ToastOverlay,
    toolbar: adw::ToolbarView,
    window: adw::ApplicationWindow,
}

/// `lokaldrive` next to this program, or from `PATH`.
#[must_use = "it only finds the program, and does not start it"]
pub fn lokaldrive_program() -> PathBuf {
    return env::current_exe()
        .ok()
        .and_then(|exe| return exe.parent().map(|dir| return dir.join("lokaldrive")))
        .filter(|path| return path.exists())
        .unwrap_or_else(|| return PathBuf::from("lokaldrive"));
}

/// Runs `lokaldrive <command>` in the background.
pub fn run_lokaldrive(command: &str) {
    spawn_detached(
        Command::new(lokaldrive_program()).arg(command),
        &format!("run lokaldrive {command}"),
    );
}

/// Runs `command` in the background; `what` names it in the error message.
pub fn spawn_detached(
    command: &mut Command,
    what: &str,
) {
    match command.spawn() {
        Err(error) => log(&format!("cannot {what}: {error}")),
        // The command can run long (`start` waits for the mount): a thread reaps it.
        Ok(mut child) => {
            thread::spawn(move || return child.wait());
        }
    }
}

/// Adds a page to the stack and its row on the left.
fn add_page(
    icon: &str,
    page: WindowPage,
    title: &str,
    ui: &Ui,
    widget: &impl IsA<gtk::Widget>,
) {
    ui.stack.add_titled_with_icon(widget, Some(page.name()), title, icon);
    ui.sidebar.add(icon, page, title);
}

/// What the banner shows, when the link to Google needs saying.
fn banner(status: &Status) -> Option<BannerText> {
    match status.link() {
        Link::Expired => {
            return Some(BannerText {
                button: Some(tr("Sign in again", "Se reconnecter")),
                title: tr(
                    "Google login expired: changes wait until you sign in again",
                    "Connexion Google expirée : les modifications attendent que vous vous reconnectiez",
                ),
            });
        }
        Link::Offline => {
            return Some(BannerText {
                button: None,
                title: tr(
                    "Offline: files on this device stay available, changes are sent later",
                    "Hors ligne : les fichiers sur cet appareil restent disponibles, les modifications partiront plus tard",
                ),
            });
        }
        Link::Online => return None,
        Link::Waiting => {
            return Some(BannerText {
                button: None,
                title: tr(
                    "Waiting for your session's keyring to connect to Google; files on this device are available",
                    "En attente du trousseau de la session pour se connecter à Google ; les fichiers sur cet appareil sont disponibles",
                ),
            });
        }
    }
}

fn build_window(app: &adw::Application) {
    let stack = adw::ViewStack::new();
    let title = adw::WindowTitle::new("Lokal Drive", "");
    let header = adw::HeaderBar::builder().title_widget(&title).build();
    let banner = adw::Banner::new("");
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.add_top_bar(&banner);
    toolbar.set_content(Some(
        &gtk::Spinner::builder()
            .spinning(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build(),
    ));

    let sidebar = sidebar::Sidebar::new(&stack, &title);
    let side = adw::ToolbarView::new();
    side.add_top_bar(
        &adw::HeaderBar::builder()
            .title_widget(&adw::WindowTitle::new(
                "Lokal Drive",
                VERSION,
            ))
            .show_end_title_buttons(false)
            .build(),
    );
    side.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .child(sidebar.widget())
            .vexpand(true)
            .build(),
    ));
    // Hidden while starting and during the first-start assistant.
    let split = adw::OverlaySplitView::builder()
        .sidebar(&side)
        .content(&toolbar)
        .show_sidebar(false)
        .min_sidebar_width(180.0)
        .max_sidebar_width(220.0)
        .build();

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&split));
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Lokal Drive")
        .default_width(860)
        .default_height(640)
        .content(&toasts)
        .build();
    let ui = Ui {
        banner,
        sidebar,
        split,
        stack,
        toasts,
        toolbar,
        window,
    };
    let failures = ui.toasts.clone();
    ui.banner.connect_button_clicked(move |_| {
        let failures = failures.clone();
        glib::spawn_future_local(async move { setup::sign_in_again(&failures).await });
    });
    ui.window.present();
    glib::spawn_future_local(start(ui));
}

fn error_page(message: &str) -> adw::StatusPage {
    return adw::StatusPage::builder()
        .icon_name("dialog-error-symbolic")
        .title(tr(
            "Cannot reach the session bus",
            "Bus de session injoignable",
        ))
        .description(glib::markup_escape_text(message).as_str())
        .build();
}

fn failed_page() -> FailedPage {
    let button = gtk::Button::builder()
        .label(tr("Try again", "Réessayer"))
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .build();
    let (sender, retry) = oneshot::channel();
    let sender = RefCell::new(Some(sender));
    button.connect_clicked(move |_| {
        match sender.take() {
            None => {}
            Some(sender) => {
                // Nobody waits any more: nothing to tell.
                sender.send(()).unwrap_or_default();
            }
        }
    });
    let page = adw::StatusPage::builder()
        .icon_name("dialog-warning-symbolic")
        .title(tr(
            "Lokal Drive could not start",
            "Lokal Drive n'a pas pu démarrer",
        ))
        .description(tr(
            "Not signed in yet? Run <tt>lokaldrive login</tt>. \
             Details: <tt>journalctl --user -u lokaldrive</tt>",
            "Pas encore connecté ? Lancez <tt>lokaldrive login</tt>. \
             Détails : <tt>journalctl --user -u lokaldrive</tt>",
        ))
        .child(&button)
        .build();
    return FailedPage { page, retry };
}

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID.0).build();
    app.connect_activate(|app| {
        match app.active_window() {
            None => {}
            Some(window) => return window.present(),
        }
        build_window(app);
    });
    return app.run();
}

/// The daemon's next status, from its signals. Says meanwhile when it stops, and gives each
/// event to the tree. `None` once the window is closed or the bus is gone.
async fn next_status(
    events: &mut Events,
    tree: &mut tree::Follower,
    ui: &Ui,
) -> Option<Status> {
    loop {
        let event = events.next().await.or_none()?;
        // Closed.
        if ui.window.root().is_none() {
            return None;
        }
        tree.follow(&event);
        match event {
            Event::Failed | Event::States(_) => {}
            Event::Running(false) => show_banner(
                None,
                tr(
                    "Lokal Drive is stopped",
                    "Lokal Drive est arrêté",
                ),
                ui,
            ),
            // A new daemon mounts after it takes its name: its first status comes after the mount.
            Event::Running(true) => show_banner(
                None,
                tr(
                    "Lokal Drive is starting…",
                    "Lokal Drive démarre…",
                ),
                ui,
            ),
            Event::Status(status) => return Some(*status),
        }
    }
}

/// The daemon's status, after starting it (and the first-start assistant) when needed.
async fn running_status(
    daemon: &Daemon,
    events: &mut Events,
    ui: &Ui,
) -> Status {
    match status_or_silence(daemon, ui).await {
        Err(_) => {}
        Ok(status) => return status,
    }
    // Not running: never set up yet means the first-start assistant.
    if !setup::logged_in().await {
        setup::run(&ui.toasts, &ui.toolbar, &ui.window).await;
    }
    return start_daemon(daemon, events, ui).await;
}

fn show_banner(
    button: Option<&str>,
    title: &str,
    ui: &Ui,
) {
    ui.banner.set_title(title);
    ui.banner.set_button_label(button);
    ui.banner.set_revealed(true);
}

fn show_status(
    status: &Status,
    ui: &Ui,
) {
    match banner(status) {
        None => ui.banner.set_revealed(false),
        Some(BannerText { button, title }) => show_banner(button, title, ui),
    }
}

/// Waits for the daemon, shows the tree, then follows the daemon's status.
async fn start(ui: Ui) {
    let daemon = match Daemon::connect().await {
        Err(error) => {
            ui.toolbar.set_content(Some(&error_page(&error.to_string())));
            return;
        }
        Ok(daemon) => daemon,
    };
    // To look at or test the assistant on a set-up machine.
    if env::var_os("LOKALDRIVE_SHOW_SETUP").is_some() {
        setup::run(&ui.toasts, &ui.toolbar, &ui.window).await;
    }
    // Before the first read of the status: no change is lost.
    let mut events = daemon.events();
    let mut status = running_status(&daemon, &mut events, &ui).await;
    // The tree is rebuilt when the folder moves (preferences, then a restart).
    let drive = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let mut mount = status.mount_point.clone();
    let mut tree = tree::view(&daemon, &mount, &ui.toasts);
    drive.append(&tree.widget);
    // Pages in the order of the sidebar.
    add_page(
        "folder-remote-symbolic",
        WindowPage::Drive,
        "Drive",
        &ui,
        &drive,
    );
    let prefs = prefs::PrefsPage::new(&daemon, &ui.toasts, &ui.window);
    add_page(
        "preferences-system-symbolic",
        WindowPage::Preferences,
        tr("Preferences", "Préférences"),
        &ui,
        prefs.widget(),
    );
    let page = status::StatusPage::new(&daemon, &ui.toasts);
    add_page(
        "emblem-synchronizing-symbolic",
        WindowPage::Status,
        tr("Status", "État"),
        &ui,
        page.widget(),
    );
    let trash = trash::TrashPage::new(&daemon, &ui.toasts, &ui.window);
    add_page(
        "user-trash-symbolic",
        WindowPage::Trash,
        tr("Trash", "Corbeille"),
        &ui,
        trash.widget(),
    );
    // Read when shown: the trash changes from elsewhere too (drive.google.com).
    ui.stack.connect_visible_child_name_notify(move |stack| {
        if stack.visible_child_name().as_deref() == Some(WindowPage::Trash.name()) {
            let trash = Rc::clone(&trash);
            glib::spawn_future_local(async move { trash.load().await });
        }
    });
    prefs.load().await;
    ui.toolbar.set_content(Some(&ui.stack));
    ui.split.set_show_sidebar(true);
    loop {
        if status.mount_point != mount {
            mount = status.mount_point.clone();
            drive.remove(&tree.widget);
            tree = tree::view(&daemon, &mount, &ui.toasts);
            drive.append(&tree.widget);
            prefs.load().await;
        }
        show_status(&status, &ui);
        page.update(&status);
        ui.sidebar.set_badge(
            status.attention().count(),
            WindowPage::Status,
        );
        status = match next_status(&mut events, &mut tree.follower, &ui).await {
            None => return,
            Some(next) => next,
        };
    }
}

/// Opening the window means wanting Lokal Drive: starts the service (stopped, or ejected
/// from the file manager) and waits for it, offering to retry when it fails.
async fn start_daemon(
    daemon: &Daemon,
    events: &mut Events,
    ui: &Ui,
) -> Status {
    // Only while the window starts the service: systemd then sends the signals of all units.
    daemon.follow_service(true).await;
    loop {
        ui.toolbar.set_content(Some(&starting_page()));
        // A failure of the last try must not end this one.
        events.clear();
        run_lokaldrive("start");
        match wait_for_start(daemon, events).await {
            None => {}
            Some(status) => {
                daemon.follow_service(false).await;
                return status;
            }
        }
        let FailedPage { page, retry } = failed_page();
        ui.toolbar.set_content(Some(&page));
        // A closed window drops the button: then nothing more to do.
        if retry.await.is_err() {
            future::pending::<()>().await;
        }
    }
}

fn starting_page() -> adw::StatusPage {
    let spinner = gtk::Spinner::builder()
        .spinning(true)
        .width_request(32)
        .height_request(32)
        .halign(gtk::Align::Center)
        .build();
    return adw::StatusPage::builder()
        .icon_name("folder-remote-symbolic")
        .title(tr(
            "Starting Lokal Drive…",
            "Démarrage de Lokal Drive…",
        ))
        .description(tr(
            "The first start lists the whole Drive: about a minute for 100 000 items.",
            "Le premier démarrage liste tout le Drive : environ une minute pour 100 000 éléments.",
        ))
        .child(&spinner)
        .build();
}

/// The daemon's status, showing "not responding" when it takes a while.
async fn status_or_silence(
    daemon: &Daemon,
    ui: &Ui,
) -> Result<Status, StatusError> {
    let call = daemon.status();
    let mut call = std::pin::pin!(call);
    match glib::future_with_timeout(STATUS_SLOW, call.as_mut()).await {
        Err(_) => {}
        Ok(answer) => return answer,
    }
    show_banner(
        None,
        tr(
            "Lokal Drive is not responding: the folder waits until it is free again",
            "Lokal Drive ne répond pas : le dossier attend qu'il se libère",
        ),
        ui,
    );
    return call.await;
}

/// The status of the started daemon, or `None` when systemd says that the start failed.
async fn wait_for_start(
    daemon: &Daemon,
    events: &mut Events,
) -> Option<Status> {
    // The daemon can be on the bus before the subscription.
    match daemon.status().await {
        Err(_) => {}
        Ok(status) => return Some(status),
    }
    loop {
        let event = events.next().await.or_none()?;
        match event {
            Event::Failed => return None,
            Event::Running(false) | Event::States(_) => continue,
            Event::Running(true) => {}
            Event::Status(status) => return Some(*status),
        }
        // On the bus while its first listing goes on: the status comes after it.
        match daemon.status().await {
            Err(_) => {}
            Ok(status) => return Some(status),
        }
    }
}

#[cfg(test)]
mod tests {
    use lokaldrive_api::Login;

    use super::*;

    #[test]
    fn an_expired_login_comes_first_with_its_button() {
        let expired = Status {
            login: Login::Expired,
            ..status(None, false)
        };
        let text = banner(&expired).unwrap();
        assert!(text.button.is_some(), "sign in again");
    }

    #[test]
    fn no_banner_while_all_is_well() {
        assert_eq!(banner(&status(None, true)), None);
        assert_eq!(
            banner(&status(Some("quota exceeded"), true)),
            None
        );
    }

    fn status(
        last_error: Option<&str>,
        online: bool,
    ) -> Status {
        return Status {
            last_error: last_error.map(str::to_owned),
            online,
            ..Status::default()
        };
    }

    #[test]
    fn waiting_for_the_keyring_is_not_called_offline() {
        let offline = banner(&status(None, false)).unwrap();
        let keyring = Status {
            login: Login::Waiting,
            ..status(None, false)
        };
        let waiting = banner(&keyring).unwrap();
        assert_ne!(waiting.title, offline.title);
        assert_eq!(
            (waiting.button, offline.button),
            (None, None)
        );
    }
}

//! Lokal Drive's window: the whole Drive as a tree, to choose what stays on this device, and
//! the status of the synchronisation.
//!
//! A plain client of the daemon: it reads the mounted folder and calls the daemon over D-Bus,
//! so it can be closed at any time without stopping anything.

mod availability;
mod daemon;
mod prefs;
mod setup;
mod status;
mod trash;
mod tree;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gio, glib};

use crate::availability::tr;
use crate::daemon::{Daemon, Status};

const APP_ID: &str = "org.lokaldrive.LokalDrive";
const STATUS_INTERVAL: Duration = Duration::from_secs(5);

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(|app| {
        if let Some(window) = app.active_window() {
            window.present();
        } else {
            build_window(app);
        }
    });
    app.run()
}

/// The window's parts that change after start.
#[derive(Clone)]
struct Ui {
    banner: adw::Banner,
    /// The "Drive" and "Status" tabs, filled once the daemon answers.
    stack: adw::ViewStack,
    toasts: adw::ToastOverlay,
    toolbar: adw::ToolbarView,
    window: adw::ApplicationWindow,
}

fn build_window(app: &adw::Application) {
    let stack = adw::ViewStack::new();
    let switcher = adw::ViewSwitcher::builder()
        .stack(&stack)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();
    let header = adw::HeaderBar::builder().title_widget(&switcher).build();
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
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&toolbar));
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Lokal Drive")
        .default_width(760)
        .default_height(640)
        .content(&toasts)
        .build();
    let ui = Ui {
        banner,
        stack,
        toasts,
        toolbar,
        window,
    };
    ui.banner
        .connect_button_clicked(|_| run_lokaldrive("login"));
    header.pack_end(&open_folder_button(&ui));
    ui.window.present();
    glib::spawn_future_local(start(ui));
}

/// Waits for the daemon, shows the tree, then follows the daemon's status.
async fn start(ui: Ui) {
    let daemon = match Daemon::connect().await {
        Ok(daemon) => daemon,
        Err(e) => {
            ui.toolbar.set_content(Some(&error_page(&e.to_string())));
            return;
        }
    };
    // To look at or test the assistant on a set-up machine.
    if std::env::var_os("LOKALDRIVE_SHOW_SETUP").is_some() {
        setup::run(&ui.toolbar, &ui.window, &ui.toasts).await;
    }
    let status = if let Ok(status) = daemon.status().await {
        status
    } else {
        // Not running: never set up yet means the first-start assistant.
        if !setup::logged_in().await {
            setup::run(&ui.toolbar, &ui.window, &ui.toasts).await;
        }
        start_daemon(&ui, &daemon).await
    };
    // The tree is rebuilt when the folder moves (preferences, then a restart).
    let drive = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let mut mount = PathBuf::from(&status.mount_point);
    let mut tree = tree::view(&mount, &daemon, &ui.toasts);
    drive.append(&tree);
    ui.stack
        .add_titled_with_icon(&drive, Some("drive"), "Drive", "folder-remote-symbolic");
    let page = status::StatusPage::new(&daemon, &ui.toasts);
    let status_tab = ui.stack.add_titled_with_icon(
        page.widget(),
        Some("status"),
        tr("Status", "État"),
        "emblem-synchronizing-symbolic",
    );
    let trash = trash::TrashPage::new(&daemon, &ui.toasts, &ui.window);
    ui.stack.add_titled_with_icon(
        trash.widget(),
        Some("trash"),
        tr("Trash", "Corbeille"),
        "user-trash-symbolic",
    );
    // Read when shown: the trash changes from elsewhere too (drive.google.com).
    ui.stack.connect_visible_child_name_notify(move |stack| {
        if stack.visible_child_name().as_deref() == Some("trash") {
            let trash = Rc::clone(&trash);
            glib::spawn_future_local(async move { trash.load().await });
        }
    });
    let prefs = prefs::PrefsPage::new(&daemon, &ui.toasts, &ui.window);
    ui.stack.add_titled_with_icon(
        prefs.widget(),
        Some("preferences"),
        tr("Preferences", "Préférences"),
        "preferences-system-symbolic",
    );
    prefs.load().await;
    ui.toolbar.set_content(Some(&ui.stack));
    let mut status = status;
    loop {
        if Path::new(&status.mount_point) != mount {
            mount = PathBuf::from(&status.mount_point);
            drive.remove(&tree);
            tree = tree::view(&mount, &daemon, &ui.toasts);
            drive.append(&tree);
            prefs.load().await;
        }
        show_status(&ui, &status);
        page.update(&status);
        let problems = status.attention().count();
        status_tab.set_needs_attention(problems > 0);
        status_tab.set_badge_number(u32::try_from(problems).unwrap_or(u32::MAX));
        glib::timeout_future(STATUS_INTERVAL).await;
        if ui.window.root().is_none() {
            return;
        }
        match daemon.status().await {
            Ok(next) => status = next,
            Err(_) => show_stopped(&ui),
        }
    }
}

fn show_status(ui: &Ui, status: &Status) {
    if status.login_expired() {
        ui.banner.set_title(tr(
            "Google login expired: changes wait until you sign in again",
            "Connexion Google expirée : les modifications attendent que vous vous reconnectiez",
        ));
        ui.banner
            .set_button_label(Some(tr("Sign in again", "Se reconnecter")));
        ui.banner.set_revealed(true);
    } else if status.waiting_for_keyring() {
        ui.banner.set_title(tr(
            "Waiting for your session's keyring to connect to Google; files on this device are available",
            "En attente du trousseau de la session pour se connecter à Google ; les fichiers sur cet appareil sont disponibles",
        ));
        ui.banner.set_button_label(None);
        ui.banner.set_revealed(true);
    } else if !status.online {
        ui.banner.set_title(tr(
            "Offline: files on this device stay available, changes are sent later",
            "Hors ligne : les fichiers sur cet appareil restent disponibles, les modifications partiront plus tard",
        ));
        ui.banner.set_button_label(None);
        ui.banner.set_revealed(true);
    } else {
        ui.banner.set_revealed(false);
    }
}

fn show_stopped(ui: &Ui) {
    ui.banner
        .set_title(tr("Lokal Drive is stopped", "Lokal Drive est arrêté"));
    ui.banner.set_button_label(None);
    ui.banner.set_revealed(true);
}

fn open_folder_button(ui: &Ui) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name("folder-open-symbolic")
        .tooltip_text(tr("Open the folder", "Ouvrir le dossier"))
        .build();
    button.connect_clicked(glib::clone!(
        #[weak(rename_to = window)]
        ui.window,
        move |_| {
            glib::spawn_future_local(async move {
                let Ok(daemon) = Daemon::connect().await else {
                    return;
                };
                let Ok(status) = daemon.status().await else {
                    return;
                };
                let launcher =
                    gtk::FileLauncher::new(Some(&gio::File::for_path(&status.mount_point)));
                if let Err(e) = launcher.launch_future(Some(&window)).await {
                    eprintln!("cannot open {}: {e}", status.mount_point);
                }
            });
        }
    ));
    button
}

/// Opening the window means wanting Lokal Drive: starts the service (stopped, or ejected
/// from the file manager) and waits for it, offering to retry when it fails.
async fn start_daemon(ui: &Ui, daemon: &Daemon) -> Status {
    loop {
        ui.toolbar.set_content(Some(&starting_page()));
        run_lokaldrive("start");
        loop {
            glib::timeout_future(Duration::from_secs(2)).await;
            if let Ok(status) = daemon.status().await {
                return status;
            }
            if service_failed() {
                break;
            }
        }
        let retry = Rc::new(Cell::new(false));
        ui.toolbar.set_content(Some(&failed_page(&retry)));
        while !retry.get() {
            glib::timeout_future(Duration::from_millis(300)).await;
        }
    }
}

/// Whether systemd gave up on the service, or waits to restart it after a failure.
fn service_failed() -> bool {
    Command::new("systemctl")
        .args([
            "--user",
            "show",
            "--property=ActiveState,SubState",
            "lokaldrive",
        ])
        .output()
        .is_ok_and(|out| failed_state(&String::from_utf8_lossy(&out.stdout)))
}

/// Parses `systemctl show --property=ActiveState,SubState`.
fn failed_state(show: &str) -> bool {
    show.lines()
        .any(|line| line == "ActiveState=failed" || line == "SubState=auto-restart")
}

fn starting_page() -> adw::StatusPage {
    let spinner = gtk::Spinner::builder()
        .spinning(true)
        .width_request(32)
        .height_request(32)
        .halign(gtk::Align::Center)
        .build();
    adw::StatusPage::builder()
        .icon_name("folder-remote-symbolic")
        .title(tr("Starting Lokal Drive…", "Démarrage de Lokal Drive…"))
        .description(tr(
            "The first start lists the whole Drive: about a minute for 100 000 items.",
            "Le premier démarrage liste tout le Drive : environ une minute pour 100 000 éléments.",
        ))
        .child(&spinner)
        .build()
}

fn failed_page(retry: &Rc<Cell<bool>>) -> adw::StatusPage {
    let button = gtk::Button::builder()
        .label(tr("Try again", "Réessayer"))
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .build();
    button.connect_clicked(glib::clone!(
        #[strong]
        retry,
        move |_| retry.set(true)
    ));
    adw::StatusPage::builder()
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
        .build()
}

fn error_page(message: &str) -> adw::StatusPage {
    adw::StatusPage::builder()
        .icon_name("dialog-error-symbolic")
        .title(tr(
            "Cannot reach the session bus",
            "Bus de session injoignable",
        ))
        .description(message)
        .build()
}

/// `lokaldrive` next to this program, or from `PATH`.
#[must_use]
pub fn lokaldrive_program() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("lokaldrive")))
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("lokaldrive"))
}

/// Runs `lokaldrive <command>` in the background.
pub fn run_lokaldrive(command: &str) {
    match Command::new(lokaldrive_program()).arg(command).spawn() {
        // Reaped in the background: `start` returns once the folder is mounted.
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => eprintln!("cannot run lokaldrive {command}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crashing_or_given_up_service_counts_as_failed() {
        assert!(failed_state("ActiveState=failed\nSubState=failed\n"));
        assert!(failed_state(
            "ActiveState=activating\nSubState=auto-restart\n"
        ));
        assert!(!failed_state("ActiveState=activating\nSubState=start\n"));
        assert!(!failed_state("ActiveState=active\nSubState=running\n"));
    }
}

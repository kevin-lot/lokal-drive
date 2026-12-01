//! First-start assistant: the Google client, the sign-in in the browser, then the folder and
//! writing. Each step runs the `lokaldrive` program (`login`, `setup`, `install`), so the window
//! keeps no secret: the client secret only goes to `lokaldrive login`, through its environment.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use futures_channel::oneshot;
use gtk::{gio, glib};

use crate::availability::tr;
use crate::lokaldrive_program;

const CONSOLE_URL: &str = "https://console.cloud.google.com/apis/credentials";
const GUIDE: &str = "/usr/share/doc/lokaldrive/google-cloud-setup.md";
const CLIENT_SUFFIX: &str = ".apps.googleusercontent.com";

/// Whether a Google login is stored (`lokaldrive account --json`). When it cannot tell, it
/// answers yes, so the window falls back to starting the service as before.
pub async fn logged_in() -> bool {
    match lokaldrive(&["account", "--json"], &[]).await {
        Ok(out) => serde_json::from_str::<serde_json::Value>(&out)
            .ok()
            .and_then(|v| v["logged_in"].as_bool())
            .unwrap_or(true),
        Err(_) => true,
    }
}

/// Runs the assistant in `toolbar` until the service is set up and starting.
pub async fn run(
    toolbar: &adw::ToolbarView,
    window: &adw::ApplicationWindow,
    toasts: &adw::ToastOverlay,
) {
    let (mut client_id, mut client_secret) = client_page(toolbar).await;
    loop {
        match sign_in(toolbar, &client_id, &client_secret).await {
            Ok(email) => {
                folder_page(toolbar, window, toasts, &email).await;
                return;
            }
            Err(error) => {
                if !failed_sign_in(toolbar, &error).await {
                    (client_id, client_secret) = client_page(toolbar).await;
                }
            }
        }
    }
}

/// Step 1: what the Google client is, where to create it, and its two values.
async fn client_page(toolbar: &adw::ToolbarView) -> (String, String) {
    let id = adw::EntryRow::builder()
        .title(tr("Client ID", "Identifiant du client"))
        .build();
    let secret = adw::PasswordEntryRow::builder()
        .title(tr("Client secret", "Secret du client"))
        .build();
    let fields = adw::PreferencesGroup::new();
    fields.add(&id);
    fields.add(&secret);

    let console = gtk::Button::builder()
        .label(tr(
            "Open the Google Cloud console",
            "Ouvrir la console Google Cloud",
        ))
        .build();
    console.connect_clicked(|_| open_uri(CONSOLE_URL));
    let links = gtk::Box::builder()
        .spacing(12)
        .halign(gtk::Align::Center)
        .build();
    links.append(&console);
    if std::path::Path::new(GUIDE).exists() {
        let guide = gtk::Button::builder()
            .label(tr("Read the guide", "Lire le guide"))
            .build();
        guide.connect_clicked(|_| open_uri(&gio::File::for_path(GUIDE).uri()));
        links.append(&guide);
    }
    let next = suggested(tr("Continue", "Continuer"));
    next.set_sensitive(false);
    let check = glib::clone!(
        #[weak]
        id,
        #[weak]
        secret,
        #[weak]
        next,
        move || next.set_sensitive(client_ok(&id.text(), &secret.text()))
    );
    let c = check.clone();
    id.connect_changed(move |_| c());
    secret.connect_changed(move |_| check());

    let content = column(&[links.upcast_ref(), fields.upcast_ref(), next.upcast_ref()]);
    toolbar.set_content(Some(&page(
        "dialog-password-symbolic",
        tr("Connect your Google Drive", "Connectez votre Google Drive"),
        tr(
            "Lokal Drive uses your own free Google Cloud project: create its client once \
             (Desktop app type, about 5 minutes with the guide), then paste its two values.",
            "Lokal Drive utilise votre propre projet Google Cloud, gratuit : créez son client \
             une fois (type « Application de bureau », environ 5 minutes avec le guide), puis \
             collez ses deux valeurs.",
        ),
        &content,
    )));
    clicked(&next).await;
    (id.text().trim().to_owned(), secret.text().trim().to_owned())
}

/// Step 2: `lokaldrive login` opens the browser; answers the account's address.
async fn sign_in(
    toolbar: &adw::ToolbarView,
    client_id: &str,
    client_secret: &str,
) -> Result<String, String> {
    let spinner = gtk::Spinner::builder()
        .spinning(true)
        .width_request(32)
        .height_request(32)
        .halign(gtk::Align::Center)
        .build();
    toolbar.set_content(Some(&page(
        "web-browser-symbolic",
        tr(
            "Allow access in your browser",
            "Autorisez l'accès dans le navigateur",
        ),
        tr(
            "Your browser opened Google's sign-in page. Choose your account and allow Lokal \
             Drive; with an app in Testing, Google warns that it is not verified: continue.",
            "Le navigateur a ouvert la page de connexion de Google. Choisissez votre compte et \
             autorisez Lokal Drive ; avec une application en mode Test, Google prévient qu'elle \
             n'est pas validée : continuez.",
        ),
        &spinner,
    )));
    let out = lokaldrive(
        &["login"],
        &[
            ("LOKALDRIVE_CLIENT_ID", client_id),
            ("LOKALDRIVE_CLIENT_SECRET", client_secret),
        ],
    )
    .await?;
    Ok(connected_as(&out).unwrap_or_default())
}

/// The sign-in failed: answers `true` to try again with the same client, `false` to go back.
async fn failed_sign_in(toolbar: &adw::ToolbarView, error: &str) -> bool {
    let again = suggested(tr("Try again", "Réessayer"));
    let back = gtk::Button::builder()
        .label(tr("Change the client", "Changer de client"))
        .css_classes(["pill"])
        .build();
    let buttons = gtk::Box::builder()
        .spacing(12)
        .halign(gtk::Align::Center)
        .build();
    buttons.append(&back);
    buttons.append(&again);
    toolbar.set_content(Some(&page(
        "dialog-warning-symbolic",
        tr("The sign-in did not work", "La connexion n'a pas abouti"),
        error,
        &buttons,
    )));
    let (sender, receiver) = oneshot::channel();
    let sender = Rc::new(RefCell::new(Some(sender)));
    for (button, answer) in [(&again, true), (&back, false)] {
        let sender = Rc::clone(&sender);
        button.connect_clicked(move |_| {
            if let Some(sender) = sender.borrow_mut().take() {
                let _ = sender.send(answer);
            }
        });
    }
    receiver.await.unwrap_or(false)
}

/// Step 3: the folder and writing, then `lokaldrive setup` and `lokaldrive install`.
async fn folder_page(
    toolbar: &adw::ToolbarView,
    window: &adw::ApplicationWindow,
    toasts: &adw::ToastOverlay,
    email: &str,
) {
    let folder = Rc::new(RefCell::new(default_folder()));
    let row = adw::ActionRow::builder()
        .title(tr("Drive folder", "Dossier Drive"))
        .subtitle(glib::markup_escape_text(&folder.borrow().display().to_string()).as_str())
        .build();
    let change = gtk::Button::builder()
        .label(tr("Change…", "Changer…"))
        .valign(gtk::Align::Center)
        .build();
    row.add_suffix(&change);
    let writing = adw::SwitchRow::builder()
        .title(tr(
            "Send local changes to Drive",
            "Envoyer les modifications locales sur Drive",
        ))
        .subtitle(tr(
            "Off: the folder is read-only",
            "Désactivé : le dossier est en lecture seule",
        ))
        .active(true)
        .build();
    let group = adw::PreferencesGroup::new();
    group.add(&row);
    group.add(&writing);
    change.connect_clicked(glib::clone!(
        #[weak]
        window,
        #[weak]
        row,
        #[strong]
        folder,
        move |_| {
            let folder = Rc::clone(&folder);
            glib::spawn_future_local(async move {
                let dialog = gtk::FileDialog::builder()
                    .title(tr("Drive folder", "Dossier Drive"))
                    .build();
                if let Ok(file) = dialog.select_folder_future(Some(&window)).await
                    && let Some(path) = file.path()
                {
                    row.set_subtitle(&glib::markup_escape_text(&path.display().to_string()));
                    folder.replace(path);
                }
            });
        }
    ));
    let finish = suggested(tr("Start Lokal Drive", "Démarrer Lokal Drive"));
    let content = column(&[group.upcast_ref(), finish.upcast_ref()]);
    let signed_in = signed_in(email);
    toolbar.set_content(Some(&page(
        "folder-remote-symbolic",
        tr("Where should your Drive appear?", "Où faire apparaître votre Drive ?"),
        &format!(
            "{signed_in} {}",
            tr(
                "An empty or new folder; nothing is downloaded until you open a file or choose to keep it on this device.",
                "Un dossier vide ou nouveau ; rien n'est téléchargé tant que vous n'ouvrez pas un fichier ou ne choisissez pas de le garder sur cet appareil.",
            )
        ),
        &content,
    )));
    loop {
        clicked(&finish).await;
        let path = folder.borrow().display().to_string();
        let mut args = vec!["setup", "--mount-point", path.as_str()];
        if !writing.is_active() {
            args.push("--read-only");
        }
        match lokaldrive(&args, &[]).await {
            Ok(_) => break,
            Err(e) => toasts.add_toast(adw::Toast::new(&e)),
        }
    }
    // Enables the service for this user and starts it. The first listing takes a while: the
    // window does not wait for this command, it follows the service itself.
    crate::run_lokaldrive("install");
}

/// "Connected as me@example.com.", or without the address when it is unknown.
fn signed_in(email: &str) -> String {
    if email.is_empty() {
        return tr("Connected to Google.", "Connecté à Google.").to_owned();
    }
    format!("{} {email}.", tr("Connected as", "Connecté en tant que"))
}

fn default_folder() -> PathBuf {
    glib::home_dir().join("GoogleDrive")
}

/// The two values look like a Google desktop client.
fn client_ok(id: &str, secret: &str) -> bool {
    let id = id.trim();
    id.len() > CLIENT_SUFFIX.len() && id.ends_with(CLIENT_SUFFIX) && !secret.trim().is_empty()
}

/// The address in `lokaldrive login`'s last line: "Connected as me@example.com. Credentials…".
fn connected_as(out: &str) -> Option<String> {
    let line = out.lines().rev().find(|l| l.starts_with("Connected as "))?;
    let rest = line.strip_prefix("Connected as ")?;
    Some(rest.split(". ").next()?.trim_end_matches('.').to_owned())
}

/// Runs `lokaldrive` with `args` and extra environment; its output, or its error message.
async fn lokaldrive(args: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
    let launcher = gio::SubprocessLauncher::new(
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
    );
    for (name, value) in env {
        launcher.setenv(name, value, true);
    }
    let program = lokaldrive_program();
    let mut command: Vec<&std::ffi::OsStr> = vec![program.as_os_str()];
    command.extend(args.iter().map(std::ffi::OsStr::new));
    let process = launcher.spawn(&command).map_err(|e| e.to_string())?;
    let (out, err) = process
        .communicate_utf8_future(None)
        .await
        .map_err(|e| e.to_string())?;
    if !process.is_successful() {
        let err = err.map(|s| s.to_string()).unwrap_or_default();
        return Err(last_error_line(&err));
    }
    Ok(out.map(|s| s.to_string()).unwrap_or_default())
}

/// The meaningful line of a failed command's error output.
fn last_error_line(err: &str) -> String {
    err.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map_or_else(
            || tr("Lokal Drive failed", "Lokal Drive a échoué").to_owned(),
            |l| l.trim().trim_start_matches("Error: ").to_owned(),
        )
}

fn open_uri(uri: &str) {
    gtk::UriLauncher::new(uri).launch(gtk::Window::NONE, gio::Cancellable::NONE, |result| {
        if let Err(e) = result {
            eprintln!("cannot open the link: {e}");
        }
    });
}

fn suggested(label: &str) -> gtk::Button {
    gtk::Button::builder()
        .label(label)
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .build()
}

fn column(children: &[&gtk::Widget]) -> gtk::Box {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 24);
    for child in children {
        column.append(*child);
    }
    column
}

fn page(
    icon: &str,
    title: &str,
    description: &str,
    child: &impl IsA<gtk::Widget>,
) -> adw::StatusPage {
    adw::StatusPage::builder()
        .icon_name(icon)
        .title(title)
        .description(glib::markup_escape_text(description).as_str())
        .child(child)
        .build()
}

/// Waits for one click on `button`.
async fn clicked(button: &gtk::Button) {
    let (sender, receiver) = oneshot::channel::<()>();
    let sender = RefCell::new(Some(sender));
    let handler = button.connect_clicked(move |_| {
        if let Some(sender) = sender.borrow_mut().take() {
            let _ = sender.send(());
        }
    });
    let _ = receiver.await;
    button.disconnect(handler);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_desktop_client_ids_are_accepted() {
        assert!(client_ok(
            " 123-abc.apps.googleusercontent.com\n",
            "GOCSPX-x"
        ));
        assert!(!client_ok("123-abc", "GOCSPX-x"));
        assert!(!client_ok("123-abc.apps.googleusercontent.com", " "));
        assert!(!client_ok(".apps.googleusercontent.com", "x"));
    }

    #[test]
    fn the_account_comes_from_the_login_output() {
        let out = "Open this URL to authorize Lokal Drive:\n\n  https://x\n\n\
                   Connected as me@example.com. Credentials stored in the system keyring.\n";
        assert_eq!(connected_as(out).as_deref(), Some("me@example.com"));
        assert_eq!(connected_as("nothing"), None);
    }

    #[test]
    fn errors_show_their_last_line_without_prefix() {
        assert_eq!(
            last_error_line("warning\nError: timed out waiting for the browser\n\n"),
            "timed out waiting for the browser"
        );
    }
}

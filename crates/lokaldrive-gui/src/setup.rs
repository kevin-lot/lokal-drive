//! First-start assistant: the Google client, the sign-in, the folder. Each step runs `lokaldrive`.
//! So the window keeps no secret: the client secret goes to `lokaldrive login` in its environment.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::path::Path;
use std::rc::Rc;

use adw::prelude::*;
use futures_channel::oneshot;
use gtk::gio;
use gtk::glib;
use lokaldrive_exit::OrError as _;
use lokaldrive_login::ClientId;
use lokaldrive_login::ClientSecret;
use lokaldrive_paths::MountPoint;

use crate::availability::tr;
use crate::console::log;
use crate::lokaldrive_program;
use crate::prefs::FolderRows;
use crate::prefs::choose_folder;
use crate::prefs::folder_rows;
use crate::toast;

const CONSOLE_URL: &str = "https://console.cloud.google.com/apis/credentials";
// The same path as `install::SETUP_GUIDE` of `lokaldrive` (a test there makes sure).
const GUIDE: &str = "/usr/share/doc/lokaldrive/doc/google-cloud-setup.md";

/// Why `lokaldrive` did not do a step: the assistant shows the message.
#[derive(Debug, thiserror::Error)]
enum SetupError {
    #[error("{0}")]
    Output(#[source] glib::Error),
    /// The last line of its error output.
    #[error("{0}")]
    Program(String),
    #[error("{0}")]
    Start(#[source] glib::Error),
}

struct EnvVar<'text> {
    name: &'static str,
    value: &'text str,
}

/// The Google client that the user pasted.
struct NewClient {
    id: ClientId,
    secret: ClientSecret,
}

impl NewClient {
    /// The client of the two pasted texts, when they look like a Google desktop client.
    fn pasted(
        id_text: &str,
        secret_text: &str,
    ) -> Option<Self> {
        let id = ClientId::new(id_text.trim()).ok();
        let secret = ClientSecret::new(secret_text.trim()).ok();
        return id.zip(secret).map(|(id, secret)| return Self { id, secret });
    }
}

/// Whether a Google login is stored (`lokaldrive account --json`). When it cannot tell, it
/// answers yes, so the window falls back to starting the service as before.
pub(crate) async fn logged_in() -> bool {
    match lokaldrive(&["account", "--json"], &[]).await {
        Err(_) => return true,
        Ok(out) => {
            return serde_json::from_str::<serde_json::Value>(&out)
                .ok()
                .and_then(|account| {
                    return account.get("logged_in").and_then(serde_json::Value::as_bool);
                })
                .unwrap_or(true);
        }
    }
}

/// Runs the assistant in `toolbar` until the service is set up and starting.
pub(crate) async fn run(
    toasts: &adw::ToastOverlay,
    toolbar: &adw::ToolbarView,
    window: &adw::ApplicationWindow,
) {
    let mut client = client_page(toolbar).await;
    loop {
        match sign_in(&client, toolbar).await {
            Err(error) => {
                if !failed_sign_in(&error, toolbar).await {
                    client = client_page(toolbar).await;
                }
            }
            Ok(email) => {
                folder_page(&email, toasts, toolbar, window).await;
                return;
            }
        }
    }
}

/// Signs in again with the stored client, after Google refused the login. Shows why it failed.
pub(crate) async fn sign_in_again(toasts: &adw::ToastOverlay) {
    match lokaldrive(&["login"], &[]).await {
        Err(error) => {
            let failed = tr(
                "The sign-in did not work",
                "La connexion n'a pas abouti",
            );
            toast::show(&format!("{failed}: {error}"), toasts);
        }
        // The daemon uses the new login at its next check, and the banner goes away.
        Ok(_) => {}
    }
}

/// Waits for one click on `button`.
async fn clicked(button: &gtk::Button) {
    let (sender, receiver) = oneshot::channel::<()>();
    let sender = RefCell::new(Some(sender));
    let handler = button.connect_clicked(move |_| {
        match sender.borrow_mut().take() {
            None => {}
            Some(sender) => {
                // Nobody waits any more: nothing to tell.
                sender.send(()).unwrap_or_default();
            }
        }
    });
    // The button lives until the end of this function: the wait ends only with a click.
    receiver.await.unwrap_or_default();
    button.disconnect(handler);
}

/// Step 1: what the Google client is, where to create it, and its two values.
async fn client_page(toolbar: &adw::ToolbarView) -> NewClient {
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
    let links = gtk::Box::builder().spacing(12).halign(gtk::Align::Center).build();
    links.append(&console);
    if Path::new(GUIDE).exists() {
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
        move || next.set_sensitive(NewClient::pasted(&id.text(), &secret.text()).is_some())
    );
    let check_id = check.clone();
    id.connect_changed(move |_| check_id());
    secret.connect_changed(move |_| check());

    let content = column(&[
        links.upcast_ref(),
        fields.upcast_ref(),
        next.upcast_ref(),
    ]);
    toolbar.set_content(Some(&page(
        &content,
        tr(
            "Lokal Drive uses your own free Google Cloud project: create its client once \
             (Desktop app type, about 5 minutes with the guide), then paste its two values.",
            "Lokal Drive utilise votre propre projet Google Cloud, gratuit : créez son client \
             une fois (type « Application de bureau », environ 5 minutes avec le guide), puis \
             collez ses deux valeurs.",
        ),
        "dialog-password-symbolic",
        tr(
            "Connect your Google Drive",
            "Connectez votre Google Drive",
        ),
    )));
    loop {
        clicked(&next).await;
        match NewClient::pasted(&id.text(), &secret.text()) {
            None => {}
            Some(client) => return client,
        }
    }
}

fn column(children: &[&gtk::Widget]) -> gtk::Box {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 24);
    for child in children {
        column.append(*child);
    }
    return column;
}

/// The address in `lokaldrive login`'s last line: "Connected as me@example.com. Credentials…".
fn connected_as(out: &str) -> Option<String> {
    return out
        .lines()
        .rev()
        .find_map(|line| return line.strip_prefix("Connected as "))
        .and_then(|rest| return rest.split(". ").next())
        .map(|email| return email.trim_end_matches('.').to_owned());
}

fn default_folder() -> MountPoint {
    return MountPoint::new(glib::home_dir().join("GoogleDrive"));
}

/// The sign-in failed: answers `true` to try again with the same client, `false` to go back.
async fn failed_sign_in(
    error: &SetupError,
    toolbar: &adw::ToolbarView,
) -> bool {
    let again = suggested(tr("Try again", "Réessayer"));
    let back = gtk::Button::builder()
        .label(tr(
            "Change the client",
            "Changer de client",
        ))
        .css_classes(["pill"])
        .build();
    let buttons = gtk::Box::builder().spacing(12).halign(gtk::Align::Center).build();
    buttons.append(&back);
    buttons.append(&again);
    toolbar.set_content(Some(&page(
        &buttons,
        &error.to_string(),
        "dialog-warning-symbolic",
        tr(
            "The sign-in did not work",
            "La connexion n'a pas abouti",
        ),
    )));
    let (sender, receiver) = oneshot::channel();
    let sender = Rc::new(RefCell::new(Some(sender)));
    for (button, answer) in [(&again, true), (&back, false)] {
        let sender = Rc::clone(&sender);
        button.connect_clicked(move |_| {
            match sender.borrow_mut().take() {
                None => {}
                Some(sender) => {
                    // Nobody waits any more: nothing to tell.
                    sender.send(answer).unwrap_or_default();
                }
            }
        });
    }
    return receiver.await.unwrap_or(false);
}

/// Step 3: the folder and writing, then `lokaldrive setup` and `lokaldrive install`.
async fn folder_page(
    email: &str,
    toasts: &adw::ToastOverlay,
    toolbar: &adw::ToolbarView,
    window: &adw::ApplicationWindow,
) {
    let folder = Rc::new(RefCell::new(default_folder()));
    let FolderRows {
        choose: change,
        folder: row,
        writing,
    } = folder_rows();
    row.set_subtitle(&glib::markup_escape_text(
        &folder.borrow().to_string(),
    ));
    writing.set_active(true);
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
                match choose_folder(&window).await {
                    None => {}
                    Some(mount_point) => {
                        row.set_subtitle(&glib::markup_escape_text(
                            &mount_point.to_string(),
                        ));
                        folder.replace(mount_point);
                    }
                }
            });
        }
    ));
    let finish = suggested(tr(
        "Start Lokal Drive",
        "Démarrer Lokal Drive",
    ));
    let content = column(&[group.upcast_ref(), finish.upcast_ref()]);
    let description = format!(
        "{} {}",
        signed_in(email),
        tr(
            "An empty or new folder; nothing is downloaded until you open a file or choose to keep it on this device.",
            "Un dossier vide ou nouveau ; rien n'est téléchargé tant que vous n'ouvrez pas un fichier ou ne choisissez pas de le garder sur cet appareil.",
        )
    );
    toolbar.set_content(Some(&page(
        &content,
        &description,
        "folder-remote-symbolic",
        tr(
            "Where should your Drive appear?",
            "Où faire apparaître votre Drive ?",
        ),
    )));
    loop {
        clicked(&finish).await;
        let path = folder.borrow().to_string();
        let mut args = vec!["setup", "--mount-point", path.as_str()];
        if !writing.is_active() {
            args.push("--read-only");
        }
        match lokaldrive(&args, &[]).await {
            Err(error) => toast::show(&error.to_string(), toasts),
            Ok(_) => break,
        }
    }
    // Enables the service for this user and starts it. The first listing takes a while: the
    // window does not wait for this command, it follows the service itself.
    crate::run_lokaldrive("install");
}

/// The meaningful line of a failed command's error output.
fn last_error_line(err: &str) -> String {
    return err
        .lines()
        .rev()
        .find(|line| return !line.trim().is_empty())
        .map_or_else(
            || {
                return tr(
                    "Lokal Drive failed",
                    "Lokal Drive a échoué",
                )
                .to_owned();
            },
            |line| return line.trim().trim_start_matches("error: ").to_owned(),
        );
}

/// Runs `lokaldrive` with `args` and extra environment; its output.
async fn lokaldrive(
    args: &[&str],
    env: &[EnvVar<'_>],
) -> Result<String, SetupError> {
    let launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE);
    for EnvVar { name, value } in env {
        launcher.setenv(name, value, true);
    }
    let program = lokaldrive_program();
    let mut command: Vec<&OsStr> = vec![program.as_os_str()];
    command.extend(args.iter().map(OsStr::new));
    let process = launcher.spawn(&command).map_err(SetupError::Start).or_error()?;
    let (out, err) = process
        .communicate_utf8_future(None)
        .await
        .map_err(SetupError::Output)
        .or_error()?;
    if !process.is_successful() {
        let err = err.map_or_default(|text| return text.to_string());
        return Err(SetupError::Program(last_error_line(
            &err,
        )));
    }
    return Ok(out.map_or_default(|text| return text.to_string()));
}

fn open_uri(uri: &str) {
    gtk::UriLauncher::new(uri).launch(
        gtk::Window::NONE,
        gio::Cancellable::NONE,
        |result| match result {
            Err(error) => {
                log(&format!(
                    "cannot open the link: {error}"
                ));
            }
            Ok(()) => {}
        },
    );
}

fn page(
    child: &impl IsA<gtk::Widget>,
    description: &str,
    icon: &str,
    title: &str,
) -> adw::StatusPage {
    return adw::StatusPage::builder()
        .icon_name(icon)
        .title(title)
        .description(glib::markup_escape_text(description).as_str())
        .child(child)
        .build();
}

/// Step 2: `lokaldrive login` opens the browser; answers the account's address.
async fn sign_in(
    client: &NewClient,
    toolbar: &adw::ToolbarView,
) -> Result<String, SetupError> {
    let spinner = gtk::Spinner::builder()
        .spinning(true)
        .width_request(32)
        .height_request(32)
        .halign(gtk::Align::Center)
        .build();
    toolbar.set_content(Some(&page(
        &spinner,
        tr(
            "Your browser opened Google's sign-in page. Choose your account and allow Lokal \
             Drive; with an app in Testing, Google warns that it is not verified: continue.",
            "Le navigateur a ouvert la page de connexion de Google. Choisissez votre compte et \
             autorisez Lokal Drive ; avec une application en mode Test, Google prévient qu'elle \
             n'est pas validée : continuez.",
        ),
        "web-browser-symbolic",
        tr(
            "Allow access in your browser",
            "Autorisez l'accès dans le navigateur",
        ),
    )));
    let out = lokaldrive(
        &["login"],
        &[
            EnvVar {
                name: "LOKALDRIVE_CLIENT_ID",
                value: client.id.as_str(),
            },
            EnvVar {
                name: "LOKALDRIVE_CLIENT_SECRET",
                value: client.secret.as_str(),
            },
        ],
    )
    .await
    .or_error()?;
    return Ok(connected_as(&out).unwrap_or_default());
}

/// "Connected as me@example.com.", or without the address when it is unknown.
fn signed_in(email: &str) -> String {
    if email.is_empty() {
        return tr(
            "Connected to Google.",
            "Connecté à Google.",
        )
        .to_owned();
    }
    return format!(
        "{} {email}.",
        tr("Connected as", "Connecté en tant que")
    );
}

fn suggested(label: &str) -> gtk::Button {
    return gtk::Button::builder()
        .label(label)
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .build();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_show_their_last_line_without_prefix() {
        assert_eq!(
            last_error_line("warning\nerror: timed out waiting for the browser\n\n"),
            "timed out waiting for the browser"
        );
    }

    #[test]
    fn only_desktop_client_ids_are_accepted() {
        let client = NewClient::pasted(
            " 123-abc.apps.googleusercontent.com\n",
            "GOCSPX-x\r\n",
        );
        assert_eq!(
            client.unwrap().secret.as_str(),
            "GOCSPX-x"
        );
        assert!(NewClient::pasted("123-abc", "GOCSPX-x").is_none());
        assert!(
            NewClient::pasted(
                "123-abc.apps.googleusercontent.com",
                " "
            )
            .is_none()
        );
        assert!(NewClient::pasted(".apps.googleusercontent.com", "x").is_none());
    }

    #[test]
    fn the_account_comes_from_the_login_output() {
        let out = "Open this URL to authorize Lokal Drive:\n\n  https://x\n\n\
                   Connected as me@example.com. Credentials stored in the system keyring.\n";
        assert_eq!(
            connected_as(out).as_deref(),
            Some("me@example.com")
        );
        assert_eq!(connected_as("nothing"), None);
    }
}

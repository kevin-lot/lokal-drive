//! `lokaldrive`: on-demand Google Drive sync for Linux.

#[cfg(test)]
#[path = "../build/version.rs"]
mod build_version;
mod cli;
mod config;
mod console;
mod dbus;
mod events;
mod folder;
mod install;
mod keyring;
mod mount;
mod notify;
mod poll;
mod settings;
mod systemd;
mod tasks;
mod tray;
mod upgrade;

use std::env;
use std::io;
use std::io::IsTerminal as _;
use std::path;
use std::path::PathBuf;
use std::process;
use std::process::ExitCode;
use std::process::Stdio;
use std::time::SystemTime;

use lokaldrive_api::FailedItem;
use lokaldrive_api::Link;
use lokaldrive_api::Status;
use lokaldrive_exit::OrError as _;
use lokaldrive_fs::mount_check;
use lokaldrive_fs::mount_check::CheckError;
use lokaldrive_gdrive::DriveError;
use lokaldrive_gdrive::auth;
use lokaldrive_gdrive::auth::ClientCredentials;
use lokaldrive_gdrive::auth::OAuthEndpoints;
use lokaldrive_gdrive::auth::Pkce;
use lokaldrive_gdrive::credentials::CredentialStore;
use lokaldrive_gdrive::credentials::StoredLogin;
use lokaldrive_gdrive::files::DriveClient;
use lokaldrive_gdrive::files::DriveFile;
use lokaldrive_login::ClientId;
use lokaldrive_login::ClientSecret;
use lokaldrive_login::InvalidLoginValue;
use lokaldrive_login::LoginCode;
use lokaldrive_login::RedirectUri;
use lokaldrive_paths::MountPoint;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::task;
use tokio::task::JoinError;
use tokio::time;
use tokio::time::error::Elapsed;

use crate::cli::Command;
use crate::config::ConfigError;
use crate::dbus::DaemonError;
use crate::install::InstallError;
use crate::mount::MountError;
use crate::settings::SettingsError;

/// Where `login` reads the OAuth client secret when it cannot ask for it.
const CLIENT_SECRET_VARIABLE: &str = "LOKALDRIVE_CLIENT_SECRET";

/// The file and the keyring.
const LOGIN_STORES: usize = 2;
/// `0.1.0-1` in the release 0.1.0, `0.0.0-1.42.gabc1234` out of a release (`LOKALDRIVE_BUILD`,
/// from `mise run local:package` or `build.rs`); `0.0.0` without git.
const VERSION: &str = match option_env!("LOKALDRIVE_BUILD") {
    None => env!("CARGO_PKG_VERSION"),
    Some(build) => build,
};

/// Why a command fails: the text after `error:`.
#[derive(Debug, thiserror::Error)]
enum CommandError {
    #[error(transparent)]
    Check(#[from] CheckError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Daemon(#[from] DaemonError),
    #[error(transparent)]
    Drive(#[from] DriveError),
    #[cfg(debug_assertions)]
    #[error("LOKALDRIVE_TEST_GOOGLE: {0}")]
    FakeGoogle(#[source] url::ParseError),
    #[error(transparent)]
    Install(#[from] InstallError),
    #[error(transparent)]
    InvalidLoginValue(#[from] InvalidLoginValue),
    #[error("cannot listen for the answer of the browser: {0}")]
    Listen(#[source] io::Error),
    #[error("timed out waiting for the browser authorization: {0}")]
    LoginTimeout(#[source] Elapsed),
    #[error(transparent)]
    Mount(#[from] MountError),
    #[error(
        "no OAuth client configured: pass --client-id, and the secret in \
         {CLIENT_SECRET_VARIABLE} (see {})",
        guide_hint()
    )]
    NoClient,
    #[error("Google returned no refresh token; revoke the app's access and retry")]
    NoRefreshToken,
    #[error("cannot open the folder: {0}")]
    OpenFolder(#[source] io::Error),
    #[error("cannot find the absolute path of {}: {source}", .path.display())]
    Path { path: PathBuf, source: io::Error },
    #[error("cannot read the answer in the terminal: {0}")]
    Prompt(#[source] io::Error),
    #[error(transparent)]
    Settings(#[from] SettingsError),
    /// A task of the runtime panicked.
    #[error("internal error: {0}")]
    Task(#[source] JoinError),
}

/// The servers of the fake Google.
#[cfg(debug_assertions)]
struct FakeGoogle {
    api_base: url::Url,
    endpoints: OAuthEndpoints,
}

/// The answer of Google in the browser, and what proves that this program asked for it.
struct Grant {
    code: LoginCode,
    pkce: Pkce,
    redirect_uri: RedirectUri,
}

/// Where the login is kept, and the login if there is one.
struct LoginPlace {
    login: Option<StoredLogin>,
    store: CredentialStore,
}

const fn access(read_only: bool) -> &'static str {
    if read_only {
        return "read-only";
    }
    return "read-write";
}

/// Whether a login is stored, and where; never the secrets themselves.
async fn account(json: bool) -> Result<(), CommandError> {
    let LoginPlace { login, store } = stored_login().await.or_error()?;
    let location = store.describe();
    let logged_in = login.is_some();
    if json {
        let answer = serde_json::json!({ "logged_in": logged_in, "store": location });
        console::line(&answer.to_string());
        return Ok(());
    }
    if logged_in {
        console::line(&format!(
            "A Google login is stored in the {location}."
        ));
        return Ok(());
    }
    console::line(&format!(
        "No Google login yet: run `lokaldrive login` (see {}).",
        guide_hint()
    ));
    return Ok(());
}

fn ago(unix_secs: Option<u64>) -> String {
    let secs = match unix_secs {
        None => return "never".to_owned(),
        Some(secs) => secs,
    };
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |duration| return duration.as_secs());
    let elapsed = jiff::SignedDuration::from_secs(i64::try_from(now.saturating_sub(secs)).unwrap_or(i64::MAX));
    return format!("{elapsed:#} ago");
}

async fn authenticated_client() -> Result<DriveClient, CommandError> {
    let place = stored_login().await.or_error()?;
    let creds = place.login.ok_or(DriveError::NotLoggedIn).or_error()?;
    let http = lokaldrive_gdrive::http_client(VERSION).or_error()?;
    return DriveClient::new(creds, http).map_err(CommandError::Drive);
}

/// Asks the user to authorize Lokal Drive in the browser.
async fn authorize(
    client: &ClientCredentials,
    endpoints: &OAuthEndpoints,
) -> Result<Grant, CommandError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(CommandError::Listen)
        .or_error()?;
    let address = listener.local_addr().map_err(CommandError::Listen).or_error()?;
    let redirect_uri = RedirectUri::new(format!(
        "http://127.0.0.1:{}",
        address.port()
    ));
    let pkce = Pkce::generate().or_error()?;
    let state = auth::new_state().or_error()?;
    let url = auth::authorize_url(
        client,
        endpoints,
        &pkce,
        &redirect_uri,
        &state,
    );

    console::line(&format!(
        "Open this URL to authorize Lokal Drive:\n\n  {url}\n"
    ));
    if process::Command::new("xdg-open")
        .arg(url.as_str())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_err()
    {
        console::line("(could not open a browser automatically)");
    }

    let received = time::timeout(
        auth::LOGIN_TIMEOUT,
        auth::receive_code(&state, &listener),
    )
    .await
    .map_err(CommandError::LoginTimeout)
    .or_error()?;
    let code = received.or_error()?;
    return Ok(Grant {
        code,
        pkce,
        redirect_uri,
    });
}

fn connection(status: &Status) -> String {
    let link = match status.link() {
        Link::Expired => "login expired".to_owned(),
        Link::Offline => format!(
            "OFFLINE ({})",
            status.last_error.as_deref().unwrap_or("unknown error")
        ),
        Link::Online => "online".to_owned(),
        Link::Waiting => "waiting for the session's keyring".to_owned(),
    };
    return format!(
        "{link}, last sync {}",
        ago(status.last_sync)
    );
}

async fn credential_store() -> Result<CredentialStore, CommandError> {
    let dir = config::config_dir().or_error()?;
    let file = dir.join("credentials.json");
    let detected = task::spawn_blocking(move || return CredentialStore::detect(file))
        .await
        .map_err(CommandError::Task)
        .or_error()?;
    return detected.map_err(CommandError::Drive);
}

/// The daemon's client: it mounts at once, and reads the login when the session's keyring is
/// there (see `keyring`); a later `lokaldrive login` is picked up without a restart.
async fn daemon_client() -> Result<DriveClient, CommandError> {
    let dir = config::config_dir().or_error()?;
    let file = dir.join("credentials.json");
    let present = keyring::watch().await;
    let http = lokaldrive_gdrive::http_client(VERSION).or_error()?;
    let source = keyring::source(file, present);
    #[cfg(debug_assertions)]
    match fake_google() {
        Err(error) => return Err(error),
        Ok(None) => {}
        Ok(Some(FakeGoogle { api_base, endpoints })) => {
            return Ok(DriveClient::from_source_with_endpoints(
                api_base,
                endpoints,
                http,
                source,
            ));
        }
    }
    return DriveClient::from_source(http, source).map_err(CommandError::Drive);
}

async fn daemon_status(daemon: &dbus::Daemon) -> Result<Status, CommandError> {
    let json = daemon.status().await.map_err(DaemonError::from_call).or_error()?;
    let status = serde_json::from_str(&json).map_err(DaemonError::Status).or_error()?;
    return Ok(status);
}

/// Folders end with a `/`, like `ls -F`.
fn display_name(entry: &DriveFile) -> String {
    let name = printable(entry.name.as_str());
    if entry.is_folder() {
        return format!("{name}/");
    }
    return name;
}

async fn doctor() -> Result<(), CommandError> {
    match console::text("FUSE mount ... ") {
        Err(error) => {
            tracing::debug!("cannot write to the terminal: {error}");
        }
        Ok(()) => {}
    }
    let checked = task::spawn_blocking(mount_check::check)
        .await
        .map_err(CommandError::Task)
        .or_error()?;
    match checked {
        Err(error) => {
            console::line("FAILED");
            return Err(CommandError::Check(error));
        }
        Ok(()) => {}
    }
    console::line("ok");
    return Ok(());
}

/// Tells systemd not to start the daemon again when only the user can correct the failure.
fn exit_code(error: &CommandError) -> ExitCode {
    if matches!(error, CommandError::Mount(cause) if cause.is_permanent()) {
        return ExitCode::from(install::PERMANENT_FAILURE);
    }
    return ExitCode::FAILURE;
}

/// A fake Google for the tests of the daemon (`tests/daemon.rs`), at `LOKALDRIVE_TEST_GOOGLE`.
/// Debug builds only: in a release, it would send the login to another server.
#[cfg(debug_assertions)]
fn fake_google() -> Result<Option<FakeGoogle>, CommandError> {
    let address = match env::var_os("LOKALDRIVE_TEST_GOOGLE") {
        None => return Ok(None),
        Some(address) => address,
    };
    let base = url::Url::parse(&address.to_string_lossy())
        .map_err(CommandError::FakeGoogle)
        .or_error()?;
    tracing::warn!("using the fake Google at {base}");
    let at = |path: &str| return base.join(path).map_err(CommandError::FakeGoogle);
    let api_base = at("drive/v3/").or_error()?;
    let authorize = at("authorize").or_error()?;
    let revoke = at("revoke").or_error()?;
    let token = at("token").or_error()?;
    let endpoints = OAuthEndpoints {
        authorize,
        revoke,
        token,
    };
    return Ok(Some(FakeGoogle { api_base, endpoints }));
}

/// Forgets one login: at Google, then in `store`.
async fn forget(
    login: &StoredLogin,
    store: CredentialStore,
) -> Result<(), CommandError> {
    let http = lokaldrive_gdrive::http_client(VERSION).or_error()?;
    let endpoints = OAuthEndpoints::google().or_error()?;
    match auth::revoke(&endpoints, &http, &login.refresh_token).await {
        Err(error) => {
            console::error(&format!(
                "warning: could not revoke the token at Google ({error}); \
             forgetting it locally anyway"
            ));
        }
        Ok(()) => {}
    }
    let deleted = task::spawn_blocking(move || return store.delete())
        .await
        .map_err(CommandError::Task)
        .or_error()?;
    return deleted.map_err(CommandError::Drive);
}

fn format_entry(
    entry: &DriveFile,
    long: bool,
) -> String {
    let name = display_name(entry);
    if !long {
        return name;
    }
    let size = match entry.size {
        Some(bytes) => human_size(bytes),
        None if entry.is_google_app() => "gdoc".to_owned(),
        None => "-".to_owned(),
    };
    let modified = entry
        .modified_time
        .as_deref()
        .and_then(|time| return time.get(..16))
        .map_or_else(
            || return "-".to_owned(),
            |time| return time.replace('T', " "),
        );
    return format!("{size:>9}  {modified:<16}  {name}");
}

/// Where to read the guide to create a Google OAuth client: in the packages, or in the sources.
fn guide_hint() -> String {
    return format!(
        "{}, or doc/google-cloud-setup.md in the sources",
        install::SETUP_GUIDE
    );
}

/// Decimal units, like the desktop and `config.toml` (`10.0G` = 10 GB).
fn human_size(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes}B");
    }
    let mut value = to_float(bytes) / 1000.0_f64;
    for unit in ["K", "M", "G"] {
        if value < 1000.0_f64 {
            return format!("{value:.1}{unit}");
        }
        value /= 1000.0_f64;
    }
    return format!("{value:.1}T");
}

/// `lokaldrive install`, with or without the start of the service.
fn install_desktop(systemctl: bool) -> Result<(), CommandError> {
    let layout = install::Layout::from_env().or_error()?;
    let gui_source = install::Options::gui_beside_this_program().or_error()?;
    let options = install::Options {
        copy_binary: true,
        gui_source,
        systemctl,
    };
    let report = install::install(&layout, &options).or_error()?;
    print_report(&report);
    return Ok(());
}

async fn load_credentials(store: CredentialStore) -> Result<LoginPlace, CommandError> {
    let outcome = task::spawn_blocking(move || {
        let creds = store.load();
        return creds.map(|login| return LoginPlace { login, store });
    })
    .await
    .map_err(CommandError::Task)
    .or_error()?;
    return outcome.map_err(CommandError::Drive);
}

/// What is waiting to be sent; nothing when mounted read-only.
fn local_changes(status: &Status) -> Option<String> {
    if status.read_only {
        return None;
    }
    if status.pending() == 0 {
        return Some("all sent to Drive".to_owned());
    }
    return Some(format!(
        "{} to upload ({}), {} new folders, {} renames, {} deletions",
        status.pending_uploads,
        human_size(status.pending_upload_bytes),
        status.pending_folders,
        status.pending_renames,
        status.pending_deletions
    ));
}

async fn login(
    client_id: Option<ClientId>,
    client_secret: Option<String>,
) -> Result<(), CommandError> {
    // Trimmed: a pasted value often ends with a new line.
    let client_secret = client_secret
        .map(|text| return ClientSecret::new(text.trim()))
        .transpose()
        .or_error()?;
    let LoginPlace { login: existing, store } = stored_login().await.or_error()?;
    let client = match (client_id, client_secret, existing) {
        (Some(client_id), Some(client_secret), _) => ClientCredentials {
            client_id,
            client_secret,
        },
        (None, None, Some(creds)) => creds.client,
        (client_id, client_secret, _) => prompt_client(client_id, client_secret).or_error()?,
    };

    let http = lokaldrive_gdrive::http_client(VERSION).or_error()?;
    let endpoints = OAuthEndpoints::google().or_error()?;
    let grant = authorize(&client, &endpoints).await.or_error()?;
    let exchanged = auth::exchange_code(
        &client,
        &grant.code,
        &endpoints,
        &http,
        &grant.pkce,
        &grant.redirect_uri,
    );
    let tokens = exchanged.await.or_error()?;
    let refresh_token = tokens.refresh_token.ok_or(CommandError::NoRefreshToken).or_error()?;
    let creds = StoredLogin { client, refresh_token };

    let drive = DriveClient::new(creds.clone(), http).or_error()?;
    let email = drive.account_email().await.or_error()?;
    let location = store.describe();
    let saved = task::spawn_blocking(move || return store.save(&creds))
        .await
        .map_err(CommandError::Task)
        .or_error()?;
    saved.or_error()?;
    console::line(&format!(
        "Connected as {email}. Credentials stored in the {location}."
    ));
    return Ok(());
}

/// Forgets the login of the file, then the one of the keyring.
async fn logout() -> Result<(), CommandError> {
    let mut forgotten = false;
    for _ in 0..LOGIN_STORES {
        let LoginPlace { login, store } = stored_login().await.or_error()?;
        match login {
            None => break,
            Some(login) => forget(&login, store).await.or_error()?,
        }
        forgotten = true;
    }
    if forgotten {
        console::line("Logged out.");
        return Ok(());
    }
    console::line("Not logged in.");
    return Ok(());
}

async fn ls(
    long: bool,
    path: &str,
) -> Result<(), CommandError> {
    let client = authenticated_client().await.or_error()?;
    let found = client.resolve_path(path).await.or_error()?;
    let entries = match found {
        None => client.list_children(None).await.or_error()?,
        Some(folder) if folder.is_folder() => client.list_children(Some(&folder.id)).await.or_error()?,
        Some(file) => vec![file],
    };
    for entry in &entries {
        console::line(&format_entry(entry, long));
    }
    return Ok(());
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| return "lokaldrive=info,fuser=error,warn".into()),
        )
        .with_writer(io::stderr)
        .init();

    let command = cli::parse();
    let runtime = match Runtime::new() {
        Err(error) => {
            console::error(&format!(
                "error: cannot start the async runtime: {error}"
            ));
            return ExitCode::FAILURE;
        }
        Ok(runtime) => runtime,
    };
    match runtime.block_on(run(command)) {
        Err(error) => {
            console::error(&format!("error: {error}"));
            return exit_code(&error);
        }
        Ok(()) => return ExitCode::SUCCESS,
    }
}

fn pinned_missing(status: &Status) -> String {
    if status.pinned_missing_files == 0 {
        return "all on this device".to_owned();
    }
    return format!(
        "{} files ({}) still to download",
        status.pinned_missing_files,
        human_size(status.pinned_missing_bytes)
    );
}

fn print_failures(
    failures: &[FailedItem],
    title: &str,
) {
    if failures.is_empty() {
        return;
    }
    console::line(&format!("{title}:"));
    for failure in failures {
        console::line(&format!(
            "  {}: {}",
            printable(&failure.name),
            failure.detail(false)
        ));
    }
}

/// What needs the attention of the user: conflicts, and changes that are not synchronized.
fn print_problems(status: &Status) {
    if !status.conflicts.is_empty() {
        console::line("Conflicts    (both sides edited; your version was kept as a copy)");
        for name in &status.conflicts {
            console::line(&format!("  {}", printable(name)));
        }
    }
    print_failures(&status.send_failures, "Not sent");
    print_failures(
        &status.download_failures,
        "Not downloaded",
    );
    let mut failures = status.send_failures.iter().chain(&status.download_failures);
    if failures.any(|failure| return failure.needs_user) {
        console::line("To try again: `lokaldrive retry`");
    }
}

fn print_report(report: &install::Report) {
    for line in &report.done {
        console::line(&format!("✓ {line}"));
    }
    for hint in &report.hints {
        console::line(&format!("! {hint}"));
    }
}

fn print_status(status: &Status) {
    console::line(&format!(
        "Mounted at   {} ({})",
        status.mount_point,
        access(status.read_only)
    ));
    console::line(&format!(
        "Items        {}",
        status.items
    ));
    console::line(&format!(
        "Connection   {}",
        connection(status)
    ));
    if status.link() == Link::Expired {
        console::line("LOGIN        Google login expired: run `lokaldrive login` to reconnect");
    }
    console::line(&format!(
        "Full resync  {}",
        ago(status.last_full_sync)
    ));
    console::line(&format!(
        "Pinned       {} files, {} — {}",
        status.pinned_files,
        human_size(status.pinned_bytes),
        pinned_missing(status)
    ));
    console::line(&format!(
        "Cache        {} used: {} pinned + {} of {} evictable",
        human_size(status.cache_bytes),
        human_size(status.cache_bytes.saturating_sub(status.evictable_bytes)),
        human_size(status.evictable_bytes),
        human_size(status.cache_max_bytes)
    ));
    match status.quota_used {
        None => {}
        Some(used) => {
            let limit = status.quota_limit.map_or_else(
                || return "unlimited".to_owned(),
                human_size,
            );
            console::line(&format!(
                "Drive space  {} used of {limit}",
                human_size(used)
            ));
        }
    }
    match local_changes(status) {
        None => {}
        Some(changes) => {
            console::line(&format!("Local changes {changes}"));
        }
    }
    match status.deletions_paused {
        None => {}
        Some(count) => {
            console::line(&format!(
                "PAUSED       {count} deletions wait for confirmation: `lokaldrive resume --confirm`"
            ));
        }
    }
    print_problems(status);
}

/// `text` that is safe to print in a terminal. A Drive name is text from other people.
/// Its control characters could act on the terminal or hide the extension. They become escapes.
fn printable(text: &str) -> String {
    return text
        .chars()
        .map(|character| match character {
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
                return character.escape_unicode().to_string();
            }
            _ if character.is_control() => return character.escape_default().to_string(),
            _ => return character.to_string(),
        })
        .collect();
}

/// Asks for whatever part of the OAuth client was not given on the command line.
fn prompt_client(
    client_id: Option<ClientId>,
    client_secret: Option<ClientSecret>,
) -> Result<ClientCredentials, CommandError> {
    if !io::stdin().is_terminal() {
        return Err(CommandError::NoClient);
    }
    console::line(&format!(
        "No OAuth client configured yet (see {}).",
        guide_hint()
    ));
    let client_id = match client_id {
        None => {
            let text = prompt_line("OAuth client ID: ").or_error()?;
            ClientId::new(text.trim()).or_error()?
        }
        Some(id) => id,
    };
    let client_secret = match client_secret {
        None => {
            let text = rpassword::prompt_password("OAuth client secret (hidden): ")
                .map_err(CommandError::Prompt)
                .or_error()?;
            ClientSecret::new(text.trim()).or_error()?
        }
        Some(secret) => secret,
    };
    return Ok(ClientCredentials {
        client_id,
        client_secret,
    });
}

fn prompt_line(prompt: &str) -> Result<String, CommandError> {
    console::text(prompt).map_err(CommandError::Prompt).or_error()?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(CommandError::Prompt)
        .or_error()?;
    return Ok(line);
}

/// Confirms the deletions held back by the safety limit: those that the status shows now, and no
/// deletion that comes after.
async fn resume() -> Result<(), CommandError> {
    let daemon = dbus::connect().await.or_error()?;
    let status = daemon_status(&daemon).await.or_error()?;
    let (count, list) = match status.deletions_paused.zip(status.deletions_paused_list) {
        None => {
            console::line("No deletions wait for confirmation.");
            return Ok(());
        }
        Some(shown) => shown,
    };
    daemon
        .confirm_deletions(&list)
        .await
        .map_err(DaemonError::from_call)
        .or_error()?;
    console::line(&format!(
        "{count} pending deletions will be sent to the Drive trash."
    ));
    return Ok(());
}

/// Starts again all that failed, also what nothing tries again alone.
async fn retry() -> Result<(), CommandError> {
    let daemon = dbus::connect().await.or_error()?;
    daemon.retry().await.map_err(DaemonError::from_call).or_error()?;
    console::line("A new try starts. See the result with `lokaldrive status`.");
    return Ok(());
}

async fn run(command: Command) -> Result<(), CommandError> {
    match command {
        Command::Account { json } => return account(json).await,
        Command::Doctor => return doctor().await,
        Command::Free { paths } => return set_pin(&paths, "online-only").await,
        Command::Install { no_start } => return install_desktop(!no_start),
        Command::Login { client_id } => {
            let client_secret = env::var(CLIENT_SECRET_VARIABLE).ok();
            return login(client_id, client_secret).await;
        }
        Command::Logout => return logout().await,
        Command::Ls { long, path } => return ls(long, &path).await,
        Command::Mount { mount_point } => {
            let client = daemon_client().await.or_error()?;
            return mount::run(client, mount_point).await.map_err(CommandError::Mount);
        }
        Command::Open { file } => return install::open_link(&file).map_err(CommandError::Install),
        Command::Pin { paths } => return set_pin(&paths, "pinned").await,
        Command::Resume => return resume().await,
        Command::Retry => return retry().await,
        Command::Setup { mount_point, read_only } => return setup(&mount_point, read_only),
        Command::Start { open } => return start(open),
        Command::Status => return status().await,
        Command::Stop => {
            return install::systemctl(&["stop", install::UNIT_NAME]).map_err(CommandError::Install);
        }
        Command::Uninstall => return uninstall_desktop(),
        Command::Unpin { paths } => return set_pin(&paths, "inherit").await,
    }
}

async fn set_pin(
    paths: &[PathBuf],
    state: &str,
) -> Result<(), CommandError> {
    let daemon = dbus::connect().await.or_error()?;
    let items = paths
        .iter()
        .map(|path| return dbus::normalise(path))
        .collect::<Result<Vec<_>, DaemonError>>()
        .or_error()?;
    daemon
        .set_pin(&items, state)
        .await
        .map_err(DaemonError::from_call)
        .or_error()?;
    let verb = match state {
        "online-only" => "Freed",
        "pinned" => "Pinned (downloading in the background)",
        _ => "Unpinned",
    };
    for path in items {
        console::line(&format!("{verb}: {path}"));
    }
    return Ok(());
}

/// `lokaldrive setup`: an absolute folder, whatever the current folder is.
fn setup(
    mount_point: &MountPoint,
    read_only: bool,
) -> Result<(), CommandError> {
    let dir = config::config_dir().or_error()?;
    let absolute = path::absolute(mount_point.as_path())
        .map_err(|source| {
            return CommandError::Path {
                path: mount_point.as_path().to_path_buf(),
                source,
            };
        })
        .or_error()?;
    return settings::setup(
        &dir.join("config.toml"),
        &MountPoint::new(absolute),
        read_only,
    )
    .map_err(CommandError::Settings);
}

/// Starts the service, then opens the folder with `open`.
fn start(open: bool) -> Result<(), CommandError> {
    // `Type=notify`: returns once the folder is mounted.
    install::systemctl(&["start", install::UNIT_NAME]).or_error()?;
    if !open {
        return Ok(());
    }
    let dir = config::config_dir().or_error()?;
    let config = config::Config::load(&dir.join("config.toml")).or_error()?;
    let mount_point = config.mount_point().or_error()?;
    process::Command::new("xdg-open")
        .arg(mount_point.as_path())
        .spawn()
        .map_err(CommandError::OpenFolder)
        .or_error()?;
    return Ok(());
}

async fn status() -> Result<(), CommandError> {
    let daemon = dbus::connect().await.or_error()?;
    let status = daemon_status(&daemon).await.or_error()?;
    print_status(&status);
    return Ok(());
}

async fn stored_login() -> Result<LoginPlace, CommandError> {
    let store = credential_store().await.or_error()?;
    return load_credentials(store).await;
}

/// The number nearest to `bytes`, for the display only.
fn to_float(bytes: u64) -> f64 {
    let high = u32::try_from(bytes >> 32_u32).unwrap_or(u32::MAX);
    let low = u32::try_from(bytes & u64::from(u32::MAX)).unwrap_or(u32::MAX);
    return f64::from(high).mul_add(4_294_967_296.0_f64, f64::from(low));
}

fn uninstall_desktop() -> Result<(), CommandError> {
    let layout = install::Layout::from_env().or_error()?;
    let options = install::Options {
        copy_binary: false,
        gui_source: PathBuf::new(),
        systemctl: true,
    };
    let report = install::uninstall(&layout, &options).or_error()?;
    print_report(&report);
    return Ok(());
}

#[cfg(test)]
mod tests {
    use std::fs;

    use lokaldrive_api::Login;
    use lokaldrive_core::testing::file_id;
    use lokaldrive_core::values::DriveName;
    use lokaldrive_core::values::MimeType;

    use super::*;

    #[test]
    fn an_error_shows_its_causes_one_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "poll_interval = \"1s\"\n").unwrap();
        let error = CommandError::from(config::Config::load(&path).unwrap_err());
        assert_eq!(
            error.to_string(),
            format!(
                "invalid {}: poll_interval must be at least 5s",
                path.display()
            )
        );
        let missing = dir.path().join("a.gdoc");
        let not_read = CommandError::from(install::open_link(&missing).unwrap_err());
        assert_eq!(
            not_read.to_string(),
            format!(
                "cannot read {}: No such file or directory (os error 2)",
                missing.display()
            )
        );
    }

    #[test]
    fn the_connection_tells_the_login_before_the_network() {
        let waiting = Status {
            login: Login::Waiting,
            ..Status::default()
        };
        assert!(connection(&waiting).starts_with("waiting for the session's keyring"));
        let offline = Status {
            last_error: Some("timeout".to_owned()),
            ..Status::default()
        };
        assert!(connection(&offline).starts_with("OFFLINE (timeout)"));
    }

    #[test]
    fn durations_ago_read_as_before() {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(
            ago(Some(now - 3723)).starts_with("1h 2m "),
            "{}",
            ago(Some(now - 3723))
        );
        assert_eq!(ago(None), "never");
    }

    fn entry(
        mime: &str,
        name: &str,
        size: Option<u64>,
    ) -> DriveFile {
        return DriveFile {
            id: file_id("x"),
            mime_type: MimeType::new(mime),
            modified_time: Some("2026-11-30T14:05:09.123Z".to_owned()),
            name: DriveName::new(name),
            size,
        };
    }

    #[test]
    fn formats_entries() {
        let folder = entry(
            MimeType::FOLDER.as_str(),
            "Documents",
            None,
        );
        assert_eq!(
            format_entry(&folder, false),
            "Documents/"
        );
        let doc = entry(
            "application/vnd.google-apps.document",
            "Plan",
            None,
        );
        assert_eq!(
            format_entry(&doc, true),
            "     gdoc  2026-11-30 14:05  Plan"
        );
        let pdf = entry("application/pdf", "a.pdf", Some(1536));
        assert_eq!(
            format_entry(&pdf, true),
            "     1.5K  2026-11-30 14:05  a.pdf"
        );
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(0), "0B");
        assert_eq!(human_size(999), "999B");
        assert_eq!(human_size(10_000_000_000), "10.0G");
        assert_eq!(human_size(1_500_000), "1.5M");
    }

    #[test]
    fn names_from_drive_cannot_act_on_the_terminal() {
        // Writes the clipboard on some terminals, then shows "invoiceexe.pdf".
        let name = "a\u{1b}]52;c;cm0gLXJm\u{7}invoice\u{202e}fdp.exe";
        let printed = format_entry(
            &entry("application/pdf", name, Some(1)),
            false,
        );
        assert_eq!(
            printed,
            "a\\u{1b}]52;c;cm0gLXJm\\u{7}invoice\\u{202e}fdp.exe"
        );
        assert_eq!(
            printable("Résumé\tété.txt"),
            "Résumé\\tété.txt"
        );
    }
}

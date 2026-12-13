//! `lokaldrive`: on-demand Google Drive sync for Linux.

mod cli;
mod config;
mod console;
mod dbus;
mod events;
mod install;
mod keyring;
mod mount;
mod notify;
mod settings;
mod tray;
mod upgrade;

use std::env;
use std::io::{self, IsTerminal as _};
use std::path::{self, Path, PathBuf};
use std::process::{self, ExitCode, Stdio};
use std::time::SystemTime;

use anyhow::{Context as _, Result, bail};
use lokaldrive_fs::mount_check;
use lokaldrive_gdrive::DriveError;
use lokaldrive_gdrive::auth::{self, ClientCredentials, OAuthEndpoints, Pkce};
use lokaldrive_gdrive::credentials::{CredentialStore, StoredLogin};
use lokaldrive_gdrive::files::{DriveClient, DriveFile};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::{task, time};
use zbus::{DBusError as _, fdo};

use crate::cli::Command;

/// Where `login` reads the OAuth client secret when it cannot ask for it.
const CLIENT_SECRET_VARIABLE: &str = "LOKALDRIVE_CLIENT_SECRET";

/// The version from the last git tag: `0.1.0-1` on it, `0.1.0-1.3.gabc1234` three commits
/// later (`LOKALDRIVE_BUILD`, from `mise run local:package` or `build.rs`); `0.0.0` without git.
const VERSION: &str = match option_env!("LOKALDRIVE_BUILD") {
    None => env!("CARGO_PKG_VERSION"),
    Some(build) => build,
};

/// The answer of Google in the browser, and what proves that this program asked for it.
struct Grant {
    code: String,
    pkce: Pkce,
    redirect_uri: String,
}

const fn access(read_only: bool) -> &'static str {
    if read_only {
        return "read-only";
    }
    return "read-write";
}

/// Whether a login is stored, and where; never the secrets themselves.
async fn account(json: bool) -> Result<()> {
    let (store, credentials) = match stored_login().await {
        Err(error) => return Err(error),
        Ok(found) => found,
    };
    let location = store.describe();
    let logged_in = credentials.is_some();
    if json {
        let answer = serde_json::json!({ "logged_in": logged_in, "store": location });
        console::line(&answer.to_string());
        return Ok(());
    }
    if !logged_in {
        console::line(&format!(
            "No Google login yet: run `lokaldrive login` (see {}).",
            guide_hint()
        ));
        return Ok(());
    }
    console::line(&format!("A Google login is stored in the {location}."));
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
    let elapsed = jiff::SignedDuration::from_secs(
        i64::try_from(now.saturating_sub(secs)).unwrap_or(i64::MAX),
    );
    return format!("{elapsed:#} ago");
}

async fn authenticated_client() -> Result<DriveClient> {
    let (_, creds) = match stored_login().await {
        Err(error) => return Err(error),
        Ok(found) => found,
    };
    let creds = match creds.ok_or(DriveError::NotLoggedIn) {
        Err(error) => return Err(error.into()),
        Ok(creds) => creds,
    };
    let http = match lokaldrive_gdrive::http_client(VERSION) {
        Err(error) => return Err(error.into()),
        Ok(http) => http,
    };
    return DriveClient::new(creds, http).map_err(Into::into);
}

/// Asks the user to authorize Lokal Drive in the browser.
async fn authorize(client: &ClientCredentials, endpoints: &OAuthEndpoints) -> Result<Grant> {
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Err(error) => return Err(error.into()),
        Ok(listener) => listener,
    };
    let address = match listener.local_addr() {
        Err(error) => return Err(error.into()),
        Ok(address) => address,
    };
    let redirect_uri = format!("http://127.0.0.1:{}", address.port());
    let pkce = match Pkce::generate() {
        Err(error) => return Err(error.into()),
        Ok(pkce) => pkce,
    };
    let state = match auth::random_token() {
        Err(error) => return Err(error.into()),
        Ok(state) => state,
    };
    let url = auth::authorize_url(client, endpoints, &pkce, &redirect_uri, &state);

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

    let received = match time::timeout(auth::LOGIN_TIMEOUT, auth::receive_code(&state, &listener))
        .await
        .context("timed out waiting for the browser authorization")
    {
        Err(error) => return Err(error),
        Ok(received) => received,
    };
    match received {
        Err(error) => return Err(error.into()),
        Ok(code) => {
            return Ok(Grant {
                code,
                pkce,
                redirect_uri,
            });
        }
    }
}

fn connection(status: &dbus::Status) -> String {
    if status.online {
        return format!("online, last sync {}", ago(status.last_sync));
    }
    return format!(
        "OFFLINE ({}), last sync {}",
        status.last_error.as_deref().unwrap_or("unknown error"),
        ago(status.last_sync)
    );
}

async fn credential_store() -> Result<CredentialStore> {
    let dir = match config::config_dir() {
        Err(error) => return Err(error),
        Ok(dir) => dir,
    };
    let fallback = dir.join("credentials.json");
    return task::spawn_blocking(move || return CredentialStore::detect(fallback))
        .await
        .map_err(Into::into);
}

/// The daemon's client: it mounts at once, and reads the login when the session's keyring is
/// there (see `keyring`); a later `lokaldrive login` is picked up without a restart.
async fn daemon_client() -> Result<DriveClient> {
    let dir = match config::config_dir() {
        Err(error) => return Err(error),
        Ok(dir) => dir,
    };
    let file = dir.join("credentials.json");
    let present = keyring::watch().await;
    let http = match lokaldrive_gdrive::http_client(VERSION) {
        Err(error) => return Err(error.into()),
        Ok(http) => http,
    };
    let source = keyring::source(file, present);
    #[cfg(debug_assertions)]
    match fake_google() {
        Err(error) => return Err(error),
        Ok(None) => {}
        Ok(Some((api_base, endpoints))) => {
            return Ok(DriveClient::from_source_with_endpoints(
                api_base, endpoints, http, source,
            ));
        }
    }
    return DriveClient::from_source(http, source).map_err(Into::into);
}

/// The daemon's message for a D-Bus error, without the error name.
fn daemon_error(error: zbus::Error) -> anyhow::Error {
    let detail = match &error {
        zbus::Error::FDO(cause)
            if matches!(**cause, fdo::Error::Failed(_) | fdo::Error::InvalidArgs(_)) =>
        {
            cause.description().map(ToOwned::to_owned)
        }
        zbus::Error::MethodError(_, detail, _) => detail.clone(),
        // The other errors of zbus.
        zbus::Error::FDO(_) | _ => None,
    };
    match detail {
        None => return error.into(),
        Some(detail) => return anyhow::anyhow!(detail),
    }
}

async fn daemon_status(daemon: &dbus::Daemon) -> Result<dbus::Status> {
    let json = match daemon.status().await.map_err(daemon_error) {
        Err(error) => return Err(error),
        Ok(json) => json,
    };
    return serde_json::from_str(&json).context("unexpected status from the daemon");
}

/// Folders end with a `/`, like `ls -F`.
fn display_name(entry: &DriveFile) -> String {
    let name = printable(&entry.name);
    if entry.is_folder() {
        return format!("{name}/");
    }
    return name;
}

async fn doctor() -> Result<()> {
    match console::text("FUSE mount ... ") {
        Err(error) => {
            tracing::debug!("cannot write to the terminal: {error}");
        }
        Ok(()) => {}
    }
    let checked = match task::spawn_blocking(mount_check::check).await {
        Err(error) => return Err(error.into()),
        Ok(checked) => checked,
    };
    match checked {
        Err(error) => {
            console::line("FAILED");
            bail!("{error}")
        }
        Ok(()) => {}
    }
    console::line("ok");
    return Ok(());
}

/// A fake Google for the tests of the daemon (`tests/daemon.rs`), at `LOKALDRIVE_TEST_GOOGLE`.
/// Debug builds only: in a release, it would send the login to another server.
#[cfg(debug_assertions)]
fn fake_google() -> Result<Option<(url::Url, OAuthEndpoints)>> {
    let address = match env::var_os("LOKALDRIVE_TEST_GOOGLE") {
        None => return Ok(None),
        Some(address) => address,
    };
    let base = match url::Url::parse(&address.to_string_lossy()).context("LOKALDRIVE_TEST_GOOGLE") {
        Err(error) => return Err(error),
        Ok(base) => base,
    };
    tracing::warn!("using the fake Google at {base}");
    let at = |path: &str| return base.join(path).context("LOKALDRIVE_TEST_GOOGLE");
    let api_base = match at("drive/v3/") {
        Err(error) => return Err(error),
        Ok(url) => url,
    };
    let authorize = match at("authorize") {
        Err(error) => return Err(error),
        Ok(url) => url,
    };
    let revoke = match at("revoke") {
        Err(error) => return Err(error),
        Ok(url) => url,
    };
    let token = match at("token") {
        Err(error) => return Err(error),
        Ok(url) => url,
    };
    let endpoints = OAuthEndpoints {
        authorize,
        revoke,
        token,
    };
    return Ok(Some((api_base, endpoints)));
}

fn format_entry(entry: &DriveFile, long: bool) -> String {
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
fn install_desktop(systemctl: bool) -> Result<()> {
    let layout = match install::Layout::from_env() {
        Err(error) => return Err(error),
        Ok(layout) => layout,
    };
    let gui_source = match install::Options::gui_beside_this_program() {
        Err(error) => return Err(error),
        Ok(gui_source) => gui_source,
    };
    let options = install::Options {
        copy_binary: true,
        gui_source,
        systemctl,
    };
    match install::install(&layout, &options) {
        Err(error) => return Err(error),
        Ok(report) => print_report(&report),
    }
    return Ok(());
}

async fn load_credentials(
    store: CredentialStore,
) -> Result<(CredentialStore, Option<StoredLogin>)> {
    let outcome = match task::spawn_blocking(move || {
        let creds = store.load();
        return creds.map(|login| return (store, login));
    })
    .await
    {
        Err(error) => return Err(error.into()),
        Ok(outcome) => outcome,
    };
    return outcome.map_err(Into::into);
}

/// What is waiting to be sent; nothing when mounted read-only.
fn local_changes(status: &dbus::Status) -> Option<String> {
    if status.read_only {
        return None;
    }
    let nothing = status.pending_folders == 0
        && status.pending_uploads == 0
        && status.pending_renames == 0
        && status.pending_deletions == 0;
    if nothing {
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

async fn login(client_id: Option<String>, client_secret: Option<String>) -> Result<()> {
    let (store, existing) = match stored_login().await {
        Err(error) => return Err(error),
        Ok(found) => found,
    };
    let client = match (client_id, client_secret, existing) {
        (Some(client_id), Some(client_secret), _) => ClientCredentials {
            client_id,
            client_secret,
        },
        (None, None, Some(creds)) => creds.client,
        (client_id, client_secret, _) => match prompt_client(client_id, client_secret) {
            Err(error) => return Err(error),
            Ok(client) => client,
        },
    };

    let http = match lokaldrive_gdrive::http_client(VERSION) {
        Err(error) => return Err(error.into()),
        Ok(http) => http,
    };
    let endpoints = match OAuthEndpoints::google() {
        Err(error) => return Err(error.into()),
        Ok(endpoints) => endpoints,
    };
    let grant = match authorize(&client, &endpoints).await {
        Err(error) => return Err(error),
        Ok(grant) => grant,
    };
    let exchanged = auth::exchange_code(
        &client,
        &grant.code,
        &endpoints,
        &http,
        &grant.pkce,
        &grant.redirect_uri,
    );
    let tokens = match exchanged.await {
        Err(error) => return Err(error.into()),
        Ok(tokens) => tokens,
    };
    let refresh_token = match tokens
        .refresh_token
        .context("Google returned no refresh token; revoke the app's access and retry")
    {
        Err(error) => return Err(error),
        Ok(refresh_token) => refresh_token,
    };
    let creds = StoredLogin {
        client,
        refresh_token,
    };

    let drive = match DriveClient::new(creds.clone(), http) {
        Err(error) => return Err(error.into()),
        Ok(drive) => drive,
    };
    let email = match drive.account_email().await {
        Err(error) => return Err(error.into()),
        Ok(email) => email,
    };
    let location = store.describe();
    let saved = match task::spawn_blocking(move || return store.save(&creds)).await {
        Err(error) => return Err(error.into()),
        Ok(saved) => saved,
    };
    match saved {
        Err(error) => return Err(error.into()),
        Ok(()) => {}
    }
    console::line(&format!(
        "Connected as {email}. Credentials stored in the {location}."
    ));
    return Ok(());
}

async fn logout() -> Result<()> {
    let (store, creds) = match stored_login().await {
        Err(error) => return Err(error),
        Ok(found) => found,
    };
    let creds = match creds {
        None => {
            console::line("Not logged in.");
            return Ok(());
        }
        Some(creds) => creds,
    };
    let http = match lokaldrive_gdrive::http_client(VERSION) {
        Err(error) => return Err(error.into()),
        Ok(http) => http,
    };
    let endpoints = match OAuthEndpoints::google() {
        Err(error) => return Err(error.into()),
        Ok(endpoints) => endpoints,
    };
    match auth::revoke(&endpoints, &http, &creds.refresh_token).await {
        Err(error) => {
            console::error(&format!(
                "warning: could not revoke the token at Google ({error}); \
             forgetting it locally anyway"
            ));
        }
        Ok(()) => {}
    }
    let deleted = match task::spawn_blocking(move || return store.delete()).await {
        Err(error) => return Err(error.into()),
        Ok(deleted) => deleted,
    };
    match deleted {
        Err(error) => return Err(error.into()),
        Ok(()) => {}
    }
    console::line("Logged out.");
    return Ok(());
}

async fn ls(long: bool, path: &str) -> Result<()> {
    let client = match authenticated_client().await {
        Err(error) => return Err(error),
        Ok(client) => client,
    };
    let found = match client.resolve_path(path).await {
        Err(error) => return Err(error.into()),
        Ok(found) => found,
    };
    let entries = match found {
        None => match client.list_children("root").await {
            Err(error) => return Err(error.into()),
            Ok(children) => children,
        },
        Some(folder) if folder.is_folder() => match client.list_children(&folder.id).await {
            Err(error) => return Err(error.into()),
            Ok(children) => children,
        },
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
            console::error(&format!("error: cannot start the async runtime: {error}"));
            return ExitCode::FAILURE;
        }
        Ok(runtime) => runtime,
    };
    match runtime.block_on(run(command)) {
        Err(error) => {
            console::error(&format!("error: {:#}", dbus::explained(error)));
            return ExitCode::FAILURE;
        }
        Ok(()) => return ExitCode::SUCCESS,
    }
}

fn pinned_missing(status: &dbus::Status) -> String {
    if status.pinned_missing_files == 0 {
        return "all on this device".to_owned();
    }
    return format!(
        "{} files ({}) still to download",
        status.pinned_missing_files,
        human_size(status.pinned_missing_bytes)
    );
}

/// What needs the attention of the user: conflicts, and changes that are not synchronized.
fn print_problems(status: &dbus::Status) {
    if !status.conflicts.is_empty() {
        console::line("Conflicts    (both sides edited; your version was kept as a copy)");
        for name in &status.conflicts {
            console::line(&format!("  {}", printable(name)));
        }
    }
    for (name, error) in &status.upload_failures {
        console::line(&format!(
            "  not sent: {}: {}",
            printable(name),
            printable(error)
        ));
    }
    if !status.pin_failures.is_empty() {
        console::line("Problems:");
        for (name, error) in &status.pin_failures {
            console::line(&format!("  {}: {}", printable(name), printable(error)));
        }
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

fn print_status(status: &dbus::Status) {
    console::line(&format!(
        "Mounted at   {} ({})",
        status.mount_point,
        access(status.read_only)
    ));
    console::line(&format!("Items        {}", status.items));
    console::line(&format!("Connection   {}", connection(status)));
    if status
        .last_error
        .as_deref()
        .is_some_and(dbus::login_expired)
    {
        console::line("LOGIN        Google login expired: run `lokaldrive login` to reconnect");
    }
    console::line(&format!("Full resync  {}", ago(status.last_full_sync)));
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
            let limit = status
                .quota_limit
                .map_or_else(|| return "unlimited".to_owned(), human_size);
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
    client_id: Option<String>,
    client_secret: Option<String>,
) -> Result<ClientCredentials> {
    if !io::stdin().is_terminal() {
        bail!(
            "no OAuth client configured: pass --client-id, and the secret in \
             {CLIENT_SECRET_VARIABLE} (see {})",
            guide_hint()
        );
    }
    console::line(&format!(
        "No OAuth client configured yet (see {}).",
        guide_hint()
    ));
    let client_id = match client_id {
        None => match prompt_line("OAuth client ID: ") {
            Err(error) => return Err(error),
            Ok(line) => line,
        },
        Some(id) => id,
    };
    let client_secret = match client_secret {
        None => match rpassword::prompt_password("OAuth client secret (hidden): ") {
            Err(error) => return Err(error.into()),
            Ok(secret) => secret,
        },
        Some(secret) => secret,
    };
    return validated_client(&client_id, &client_secret);
}

fn prompt_line(prompt: &str) -> Result<String> {
    match console::text(prompt) {
        Err(error) => return Err(error.into()),
        Ok(()) => {}
    }
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    return Ok(line);
}

/// Confirms the deletions held back by the safety limit: the number that the status shows
/// now, and no deletion that comes after.
async fn resume() -> Result<()> {
    let daemon = match dbus::connect().await {
        Err(error) => return Err(error),
        Ok(daemon) => daemon,
    };
    let status = match daemon_status(&daemon).await {
        Err(error) => return Err(error),
        Ok(status) => status,
    };
    let count = match status.deletions_paused {
        None => {
            console::line("No deletions wait for confirmation.");
            return Ok(());
        }
        Some(count) => count,
    };
    match daemon
        .confirm_deletions(u64::try_from(count).unwrap_or(u64::MAX))
        .await
        .map_err(daemon_error)
    {
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    console::line(&format!(
        "{count} pending deletions will be sent to the Drive trash."
    ));
    return Ok(());
}

async fn run(command: Command) -> Result<()> {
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
        Command::Mount { mount_point } => match daemon_client().await {
            Err(error) => return Err(error),
            Ok(client) => return mount::run(client, mount_point).await,
        },
        Command::Open { file } => return install::open_link(&file),
        Command::Pin { paths } => return set_pin(&paths, "pinned").await,
        Command::Resume => return resume().await,
        Command::Setup {
            mount_point,
            read_only,
        } => return setup(&mount_point, read_only),
        Command::Start { open } => return start(open),
        Command::Status => return status().await,
        Command::Stop => return install::systemctl(&["stop", install::UNIT_NAME]),
        Command::Uninstall => return uninstall_desktop(),
        Command::Unpin { paths } => return set_pin(&paths, "inherit").await,
    }
}

async fn set_pin(paths: &[PathBuf], state: &str) -> Result<()> {
    let daemon = match dbus::connect().await {
        Err(error) => return Err(error),
        Ok(daemon) => daemon,
    };
    let items = match paths
        .iter()
        .map(|path| return dbus::normalise(path))
        .collect::<Result<Vec<_>>>()
    {
        Err(error) => return Err(error),
        Ok(items) => items,
    };
    match daemon.set_pin(&items, state).await.map_err(daemon_error) {
        Err(error) => return Err(error),
        Ok(()) => {}
    }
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
fn setup(mount_point: &Path, read_only: bool) -> Result<()> {
    let dir = match config::config_dir() {
        Err(error) => return Err(error),
        Ok(dir) => dir,
    };
    let absolute = match path::absolute(mount_point) {
        Err(error) => return Err(error.into()),
        Ok(absolute) => absolute,
    };
    return settings::setup(&dir.join("config.toml"), &absolute, read_only);
}

/// Starts the service, then opens the folder with `open`.
fn start(open: bool) -> Result<()> {
    // `Type=notify`: returns once the folder is mounted.
    match install::systemctl(&["start", install::UNIT_NAME]) {
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    if !open {
        return Ok(());
    }
    let dir = match config::config_dir() {
        Err(error) => return Err(error),
        Ok(dir) => dir,
    };
    let config = match config::Config::load(&dir.join("config.toml")) {
        Err(error) => return Err(error),
        Ok(config) => config,
    };
    let mount_point = match config.mount_point() {
        Err(error) => return Err(error),
        Ok(mount_point) => mount_point,
    };
    match process::Command::new("xdg-open")
        .arg(mount_point)
        .spawn()
        .context("cannot open the folder")
    {
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    return Ok(());
}

async fn status() -> Result<()> {
    let daemon = match dbus::connect().await {
        Err(error) => return Err(error),
        Ok(daemon) => daemon,
    };
    match daemon_status(&daemon).await {
        Err(error) => return Err(error),
        Ok(status) => print_status(&status),
    }
    return Ok(());
}

/// The place of the login, and the login if there is one.
async fn stored_login() -> Result<(CredentialStore, Option<StoredLogin>)> {
    match credential_store().await {
        Err(error) => return Err(error),
        Ok(store) => return load_credentials(store).await,
    }
}

/// The number nearest to `bytes`, for the display only.
fn to_float(bytes: u64) -> f64 {
    let high = u32::try_from(bytes >> 32_u32).unwrap_or(u32::MAX);
    let low = u32::try_from(bytes & u64::from(u32::MAX)).unwrap_or(u32::MAX);
    return f64::from(high).mul_add(4_294_967_296.0_f64, f64::from(low));
}

fn uninstall_desktop() -> Result<()> {
    let layout = match install::Layout::from_env() {
        Err(error) => return Err(error),
        Ok(layout) => layout,
    };
    let options = install::Options {
        copy_binary: false,
        gui_source: PathBuf::new(),
        systemctl: true,
    };
    match install::uninstall(&layout, &options) {
        Err(error) => return Err(error),
        Ok(report) => print_report(&report),
    }
    return Ok(());
}

/// Trims pasted values and rejects obviously wrong ones before opening the browser.
fn validated_client(client_id: &str, client_secret: &str) -> Result<ClientCredentials> {
    let client_id = client_id.trim();
    let client_secret = client_secret.trim();
    if !client_id.ends_with(".apps.googleusercontent.com")
        || client_id.contains(char::is_whitespace)
    {
        bail!("this does not look like a Google OAuth client ID (…apps.googleusercontent.com)");
    }
    if client_secret.is_empty() || client_secret.contains(char::is_whitespace) {
        bail!("the OAuth client secret is empty or malformed");
    }
    return Ok(ClientCredentials {
        client_id: client_id.to_owned(),
        client_secret: client_secret.to_owned(),
    });
}

#[cfg(test)]
mod tests {
    use lokaldrive_gdrive::files;

    use super::*;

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

    fn entry(mime: &str, name: &str, size: Option<u64>) -> DriveFile {
        return DriveFile {
            id: "x".to_owned(),
            md5_checksum: None,
            mime_type: mime.to_owned(),
            modified_time: Some("2026-11-30T14:05:09.123Z".to_owned()),
            name: name.to_owned(),
            size,
        };
    }

    #[test]
    fn formats_entries() {
        let folder = entry(files::FOLDER_MIME, "Documents", None);
        assert_eq!(format_entry(&folder, false), "Documents/");
        let doc = entry("application/vnd.google-apps.document", "Plan", None);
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
        let printed = format_entry(&entry("application/pdf", name, Some(1)), false);
        assert_eq!(
            printed,
            "a\\u{1b}]52;c;cm0gLXJm\\u{7}invoice\\u{202e}fdp.exe"
        );
        assert_eq!(printable("Résumé\tété.txt"), "Résumé\\tété.txt");
    }

    #[test]
    fn validates_pasted_client_credentials() {
        let ok = validated_client(" 123-abc.apps.googleusercontent.com\n", "GOCSPX-x\r\n").unwrap();
        assert_eq!(ok.client_id, "123-abc.apps.googleusercontent.com");
        assert_eq!(ok.client_secret, "GOCSPX-x");
        validated_client("not-an-id", "s").unwrap_err();
        validated_client("1-a.apps.googleusercontent.com", "  ").unwrap_err();
    }
}

//! `lokaldrive`: on-demand Google Drive sync for Linux.

mod config;
mod dbus;
mod events;
mod install;
mod keyring;
mod mount;
mod notify;
mod settings;
mod tray;

use std::io::{IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use lokaldrive_gdrive::auth::{self, OAuthEndpoints, Pkce};
use lokaldrive_gdrive::{
    ClientCredentials, CredentialStore, DriveClient, DriveFile, StoredCredentials,
};
use tokio::net::TcpListener;

/// Where `login` reads the OAuth client secret when it cannot ask for it.
const CLIENT_SECRET_VARIABLE: &str = "LOKALDRIVE_CLIENT_SECRET";

/// The version from the last git tag: `0.1.0-1` on it, `0.1.0-1.3.gabc1234` three commits
/// later (`LOKALDRIVE_BUILD`, from `mise run package` or `build.rs`); `0.0.0` without git.
const VERSION: &str = match option_env!("LOKALDRIVE_BUILD") {
    None => env!("CARGO_PKG_VERSION"),
    Some(build) => build,
};

#[derive(Parser)]
#[command(version = VERSION, about = "On-demand Google Drive sync for Linux")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Tell whether a Google client and login are stored (never shows them).
    Account {
        /// Machine-readable output, for the window.
        #[arg(long)]
        json: bool,
    },
    /// Check that this system supports what Lokal Drive needs.
    Doctor,
    /// Free up space: delete the local copies now and keep these items online only.
    Free {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Install the systemd user service and the desktop integrations, then start the service.
    Install {
        /// Write the files without enabling or starting the service.
        #[arg(long)]
        no_start: bool,
    },
    /// Connect a Google account (opens the browser).
    Login {
        /// OAuth client ID of your Google Cloud project ("Desktop app" type). Its secret is asked
        /// for, or read from `LOKALDRIVE_CLIENT_SECRET`, never from the command line.
        #[arg(long, env = "LOKALDRIVE_CLIENT_ID")]
        client_id: Option<String>,
    },
    /// Revoke access and forget the stored credentials.
    Logout,
    /// List a Drive folder.
    Ls {
        /// Show size and modification time.
        #[arg(short, long)]
        long: bool,
        /// Path from the root of My Drive.
        #[arg(default_value = "/")]
        path: String,
    },
    /// Mount My Drive (read-only for now) and keep it in sync until interrupted.
    Mount {
        /// Overrides `mount_point` from the configuration file.
        mount_point: Option<PathBuf>,
    },
    /// Open a Google Docs link file (`.gdoc`…) in the browser.
    Open { file: PathBuf },
    /// Always keep these files or folders on this device (and their future content).
    Pin {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Send the local deletions held back by the safety limit (`[safety] max_delete`).
    Resume {
        /// Confirms that the pending deletions are intended.
        #[arg(long, required = true)]
        confirm: bool,
    },
    /// Choose the folder and whether local changes are sent, before the first start.
    Setup {
        /// Where My Drive appears: an empty or new folder.
        #[arg(long)]
        mount_point: PathBuf,
        /// Accept no local change (nothing is sent to Drive).
        #[arg(long)]
        read_only: bool,
    },
    /// Start the service (after an eject, for instance) and wait until the folder is mounted.
    Start {
        /// Then open the folder in the file manager.
        #[arg(long)]
        open: bool,
    },
    /// Show what the daemon is doing.
    Status,
    /// Stop the service: the folder is unmounted, pending changes are kept for the next start.
    Stop,
    /// Stop the service and remove what `install` added (settings and data are kept).
    Uninstall,
    /// Stop forcing these items to stay on this device (they stay cached until evicted).
    Unpin {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
}

fn access(read_only: bool) -> &'static str {
    if read_only {
        return "read-only";
    }
    "read-write"
}

/// Whether a login is stored, and where; never the secrets themselves.
async fn account(json: bool) -> Result<()> {
    let store = credential_store().await?;
    let location = store.describe();
    let (_, credentials) = load_credentials(store).await?;
    let logged_in = credentials.is_some();
    if json {
        println!(
            "{}",
            serde_json::json!({ "logged_in": logged_in, "store": location })
        );
        return Ok(());
    }
    if !logged_in {
        println!(
            "No Google login yet: run `lokaldrive login` (see {}).",
            guide_hint()
        );
        return Ok(());
    }
    println!("A Google login is stored in the {location}.");
    Ok(())
}

fn ago(unix_secs: Option<u64>) -> String {
    let secs = match unix_secs {
        None => return "never".to_owned(),
        Some(secs) => secs,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let elapsed = jiff::SignedDuration::from_secs(
        i64::try_from(now.saturating_sub(secs)).unwrap_or(i64::MAX),
    );
    format!("{elapsed:#} ago")
}

async fn authenticated_client() -> Result<DriveClient> {
    let (_, creds) = load_credentials(credential_store().await?).await?;
    let creds = creds.ok_or(lokaldrive_gdrive::Error::NotLoggedIn)?;
    Ok(DriveClient::new(
        creds,
        lokaldrive_gdrive::http_client(VERSION)?,
    )?)
}

fn connection(s: &dbus::Status) -> String {
    if s.online {
        return format!("online, last sync {}", ago(s.last_sync));
    }
    format!(
        "OFFLINE ({}), last sync {}",
        s.last_error.as_deref().unwrap_or("unknown error"),
        ago(s.last_sync)
    )
}

async fn credential_store() -> Result<CredentialStore> {
    let fallback = config::config_dir()?.join("credentials.json");
    Ok(tokio::task::spawn_blocking(move || CredentialStore::detect(fallback)).await?)
}

/// The daemon's client: it mounts at once, and reads the login when the session's keyring is
/// there (see `keyring`); a later `lokaldrive login` is picked up without a restart.
async fn daemon_client() -> Result<DriveClient> {
    let file = config::config_dir()?.join("credentials.json");
    let present = keyring::watch().await;
    let http = lokaldrive_gdrive::http_client(VERSION)?;
    let source = keyring::source(file, present);
    #[cfg(debug_assertions)]
    if let Some(fake) = fake_google()? {
        let (api_base, endpoints) = fake;
        return Ok(DriveClient::from_source_with_endpoints(
            api_base, endpoints, http, source,
        ));
    }
    Ok(DriveClient::from_source(http, source)?)
}

/// The daemon's message for a D-Bus error, without the error name.
fn daemon_error(error: zbus::Error) -> anyhow::Error {
    match error {
        zbus::Error::FDO(e) => match *e {
            zbus::fdo::Error::InvalidArgs(detail) | zbus::fdo::Error::Failed(detail) => {
                anyhow::anyhow!(detail)
            }
            other => other.into(),
        },
        zbus::Error::MethodError(_, Some(detail), _) => anyhow::anyhow!(detail),
        other => other.into(),
    }
}

/// Folders end with a `/`, like `ls -F`.
fn display_name(entry: &DriveFile) -> String {
    let name = printable(&entry.name);
    if entry.is_folder() {
        return format!("{name}/");
    }
    name
}

async fn doctor() -> Result<()> {
    print!("FUSE mount ... ");
    if let Err(e) = tokio::task::spawn_blocking(lokaldrive_fs::mount_check::check).await? {
        println!("FAILED");
        bail!("{e}")
    }
    println!("ok");
    Ok(())
}

/// A fake Google for the tests of the daemon (`tests/daemon.rs`), at `LOKALDRIVE_TEST_GOOGLE`.
/// Debug builds only: in a release, it would send the login to another server.
#[cfg(debug_assertions)]
fn fake_google() -> Result<Option<(url::Url, OAuthEndpoints)>> {
    let base = match std::env::var_os("LOKALDRIVE_TEST_GOOGLE") {
        None => return Ok(None),
        Some(base) => base,
    };
    let base = url::Url::parse(&base.to_string_lossy()).context("LOKALDRIVE_TEST_GOOGLE")?;
    tracing::warn!("using the fake Google at {base}");
    let at = |path: &str| base.join(path).context("LOKALDRIVE_TEST_GOOGLE");
    Ok(Some((
        at("drive/v3/")?,
        OAuthEndpoints {
            authorize: at("authorize")?,
            revoke: at("revoke")?,
            token: at("token")?,
        },
    )))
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
        .and_then(|t| t.get(..16))
        .map_or_else(|| "-".to_owned(), |t| t.replace('T', " "));
    format!("{size:>9}  {modified:<16}  {name}")
}

/// Where to read the guide to create a Google OAuth client: in the packages, or in the sources.
fn guide_hint() -> String {
    format!(
        "{}, or doc/google-cloud-setup.md in the sources",
        install::SETUP_GUIDE
    )
}

/// Decimal units, like the desktop and `config.toml` (`10.0G` = 10 GB).
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    #[allow(clippy::cast_precision_loss)] // display only
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        return format!("{bytes}{}", UNITS[0]);
    }
    format!("{value:.1}{}", UNITS[unit])
}

async fn load_credentials(
    store: CredentialStore,
) -> Result<(CredentialStore, Option<StoredCredentials>)> {
    Ok(tokio::task::spawn_blocking(move || {
        let creds = store.load();
        creds.map(|c| (store, c))
    })
    .await??)
}

/// What is waiting to be sent; nothing when mounted read-only.
fn local_changes(s: &dbus::Status) -> Option<String> {
    if s.read_only {
        return None;
    }
    let pending = s.pending_folders + s.pending_uploads + s.pending_renames + s.pending_deletions;
    if pending == 0 {
        return Some("all sent to Drive".to_owned());
    }
    Some(format!(
        "{} to upload ({}), {} new folders, {} renames, {} deletions",
        s.pending_uploads,
        human_size(s.pending_upload_bytes),
        s.pending_folders,
        s.pending_renames,
        s.pending_deletions
    ))
}

async fn login(client_id: Option<String>, client_secret: Option<String>) -> Result<()> {
    let (store, existing) = load_credentials(credential_store().await?).await?;
    let client = match (client_id, client_secret, existing) {
        (Some(client_id), Some(client_secret), _) => ClientCredentials {
            client_id,
            client_secret,
        },
        (None, None, Some(creds)) => creds.client,
        (client_id, client_secret, _) => prompt_client(client_id, client_secret)?,
    };

    let http = lokaldrive_gdrive::http_client(VERSION)?;
    let endpoints = OAuthEndpoints::google()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let redirect_uri = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let pkce = Pkce::generate()?;
    let state = auth::random_token()?;
    let url = auth::authorize_url(&client, &endpoints, &pkce, &redirect_uri, &state);

    println!("Open this URL to authorize Lokal Drive:\n\n  {url}\n");
    if std::process::Command::new("xdg-open")
        .arg(url.as_str())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_err()
    {
        println!("(could not open a browser automatically)");
    }

    let code = tokio::time::timeout(auth::LOGIN_TIMEOUT, auth::receive_code(&state, &listener))
        .await
        .context("timed out waiting for the browser authorization")??;
    let tokens =
        auth::exchange_code(&client, &code, &endpoints, &http, &pkce, &redirect_uri).await?;
    let refresh_token = tokens
        .refresh_token
        .context("Google returned no refresh token; revoke the app's access and retry")?;
    let creds = StoredCredentials {
        client,
        refresh_token,
    };

    let email = DriveClient::new(creds.clone(), http)?
        .account_email()
        .await?;
    let location = store.describe();
    tokio::task::spawn_blocking(move || store.save(&creds)).await??;
    println!("Connected as {email}. Credentials stored in the {location}.");
    Ok(())
}

async fn logout() -> Result<()> {
    let (store, creds) = load_credentials(credential_store().await?).await?;
    let creds = match creds {
        None => {
            println!("Not logged in.");
            return Ok(());
        }
        Some(creds) => creds,
    };
    let http = lokaldrive_gdrive::http_client(VERSION)?;
    if let Err(e) = auth::revoke(&OAuthEndpoints::google()?, &http, &creds.refresh_token).await {
        eprintln!(
            "warning: could not revoke the token at Google ({e}); forgetting it locally anyway"
        );
    }
    tokio::task::spawn_blocking(move || store.delete()).await??;
    println!("Logged out.");
    Ok(())
}

async fn ls(long: bool, path: &str) -> Result<()> {
    let client = authenticated_client().await?;
    let entries = match client.resolve_path(path).await? {
        None => client.list_children("root").await?,
        Some(folder) if folder.is_folder() => client.list_children(&folder.id).await?,
        Some(file) => vec![file],
    };
    for entry in &entries {
        println!("{}", format_entry(entry, long));
    }
    Ok(())
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "lokaldrive=info,fuser=error,warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let runtime = match tokio::runtime::Runtime::new() {
        Err(e) => {
            eprintln!("error: cannot start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
        Ok(rt) => rt,
    };
    match runtime.block_on(run(cli.command)) {
        Err(e) => {
            eprintln!("error: {:#}", dbus::explained(e));
            ExitCode::FAILURE
        }
        Ok(()) => ExitCode::SUCCESS,
    }
}

fn pinned_missing(s: &dbus::Status) -> String {
    if s.pinned_missing_files == 0 {
        return "all on this device".to_owned();
    }
    format!(
        "{} files ({}) still to download",
        s.pinned_missing_files,
        human_size(s.pinned_missing_bytes)
    )
}

fn print_report(report: &install::Report) {
    for line in &report.done {
        println!("✓ {line}");
    }
    for hint in &report.hints {
        println!("! {hint}");
    }
}

/// `text` that is safe to print in a terminal. A Drive name is text from other people.
/// Its control characters could act on the terminal or hide the extension. They become escapes.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
                c.escape_unicode().to_string()
            }
            c if c.is_control() => c.escape_default().to_string(),
            c => c.to_string(),
        })
        .collect()
}

/// Asks for whatever part of the OAuth client was not given on the command line.
fn prompt_client(
    client_id: Option<String>,
    client_secret: Option<String>,
) -> Result<ClientCredentials> {
    if !std::io::stdin().is_terminal() {
        bail!(
            "no OAuth client configured: pass --client-id, and the secret in \
             {CLIENT_SECRET_VARIABLE} (see {})",
            guide_hint()
        );
    }
    println!("No OAuth client configured yet (see {}).", guide_hint());
    let client_id = match client_id {
        None => prompt_line("OAuth client ID: ")?,
        Some(id) => id,
    };
    let client_secret = match client_secret {
        None => rpassword::prompt_password("OAuth client secret (hidden): ")?,
        Some(secret) => secret,
    };
    validated_client(&client_id, &client_secret)
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line)
}

/// Confirms the deletions held back by the safety limit: the number that the status shows
/// now, and no deletion that comes after.
async fn resume() -> Result<()> {
    let daemon = dbus::connect().await?;
    let json = daemon.status().await.map_err(daemon_error)?;
    let s: dbus::Status =
        serde_json::from_str(&json).context("unexpected status from the daemon")?;
    let count = match s.deletions_paused {
        None => {
            println!("No deletions wait for confirmation.");
            return Ok(());
        }
        Some(count) => count,
    };
    daemon
        .confirm_deletions(u64::try_from(count).unwrap_or(u64::MAX))
        .await
        .map_err(daemon_error)?;
    println!("{count} pending deletions will be sent to the Drive trash.");
    Ok(())
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Account { json } => account(json).await,
        Command::Doctor => doctor().await,
        Command::Free { paths } => set_pin(&paths, "online-only").await,
        Command::Install { no_start } => {
            let report = install::install(
                &install::Layout::from_env()?,
                &install::Options {
                    copy_binary: true,
                    gui_source: install::Options::gui_beside_this_program()?,
                    systemctl: !no_start,
                },
            )?;
            print_report(&report);
            Ok(())
        }
        Command::Login { client_id } => {
            let client_secret = std::env::var(CLIENT_SECRET_VARIABLE).ok();
            login(client_id, client_secret).await
        }
        Command::Logout => logout().await,
        Command::Ls { long, path } => ls(long, &path).await,
        Command::Mount { mount_point } => mount::run(daemon_client().await?, mount_point).await,
        Command::Open { file } => install::open_link(&file),
        Command::Pin { paths } => set_pin(&paths, "pinned").await,
        Command::Resume { .. } => resume().await,
        Command::Setup {
            mount_point,
            read_only,
        } => settings::setup(
            &config::config_dir()?.join("config.toml"),
            &std::path::absolute(&mount_point)?,
            read_only,
        ),
        Command::Start { open } => {
            // `Type=notify`: returns once the folder is mounted.
            install::systemctl(&["start", install::UNIT_NAME])?;
            if open {
                let config = config::Config::load(&config::config_dir()?.join("config.toml"))?;
                std::process::Command::new("xdg-open")
                    .arg(config.mount_point()?)
                    .spawn()
                    .context("cannot open the folder")?;
            }
            Ok(())
        }
        Command::Status => status().await,
        Command::Stop => install::systemctl(&["stop", install::UNIT_NAME]),
        Command::Uninstall => {
            let report = install::uninstall(
                &install::Layout::from_env()?,
                &install::Options {
                    copy_binary: false,
                    gui_source: PathBuf::new(),
                    systemctl: true,
                },
            )?;
            print_report(&report);
            Ok(())
        }
        Command::Unpin { paths } => set_pin(&paths, "inherit").await,
    }
}

async fn set_pin(paths: &[PathBuf], state: &str) -> Result<()> {
    let daemon = dbus::connect().await?;
    let paths = paths
        .iter()
        .map(|p| dbus::normalise(p))
        .collect::<Result<Vec<_>>>()?;
    daemon
        .set_pin(paths.clone(), state)
        .await
        .map_err(daemon_error)?;
    let verb = match state {
        "online-only" => "Freed",
        "pinned" => "Pinned (downloading in the background)",
        _ => "Unpinned",
    };
    for path in paths {
        println!("{verb}: {path}");
    }
    Ok(())
}

async fn status() -> Result<()> {
    let daemon = dbus::connect().await?;
    let json = daemon.status().await.map_err(daemon_error)?;
    let s: dbus::Status =
        serde_json::from_str(&json).context("unexpected status from the daemon")?;
    println!("Mounted at   {} ({})", s.mount_point, access(s.read_only));
    println!("Items        {}", s.items);
    println!("Connection   {}", connection(&s));
    if s.last_error
        .as_deref()
        .is_some_and(|e| e.contains("invalid_grant"))
    {
        println!("LOGIN        Google login expired: run `lokaldrive login` to reconnect");
    }
    println!("Full resync  {}", ago(s.last_full_sync));
    println!(
        "Pinned       {} files, {} — {}",
        s.pinned_files,
        human_size(s.pinned_bytes),
        pinned_missing(&s)
    );
    println!(
        "Cache        {} used: {} pinned + {} of {} evictable",
        human_size(s.cache_bytes),
        human_size(s.cache_bytes.saturating_sub(s.evictable_bytes)),
        human_size(s.evictable_bytes),
        human_size(s.cache_max_bytes)
    );
    if let Some(used) = s.quota_used {
        let limit = s
            .quota_limit
            .map_or_else(|| "unlimited".to_owned(), human_size);
        println!("Drive space  {} used of {limit}", human_size(used));
    }
    if let Some(changes) = local_changes(&s) {
        println!("Local changes {changes}");
    }
    if let Some(count) = s.deletions_paused {
        println!(
            "PAUSED       {count} deletions wait for confirmation: `lokaldrive resume --confirm`"
        );
    }
    if !s.conflicts.is_empty() {
        println!("Conflicts    (both sides edited; your version was kept as a copy)");
        for name in &s.conflicts {
            println!("  {}", printable(name));
        }
    }
    for (name, error) in &s.upload_failures {
        println!("  not sent: {}: {}", printable(name), printable(error));
    }
    if !s.pin_failures.is_empty() {
        println!("Problems:");
        for (name, error) in &s.pin_failures {
            println!("  {}: {}", printable(name), printable(error));
        }
    }
    Ok(())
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
    Ok(ClientCredentials {
        client_id: client_id.to_owned(),
        client_secret: client_secret.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_ago_read_as_before() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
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
        DriveFile {
            id: "x".to_owned(),
            md5_checksum: None,
            mime_type: mime.to_owned(),
            modified_time: Some("2026-11-30T14:05:09.123Z".to_owned()),
            name: name.to_owned(),
            size,
        }
    }

    #[test]
    fn formats_entries() {
        let folder = entry(lokaldrive_gdrive::drive::FOLDER_MIME, "Documents", None);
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

    /// Other users of the computer can read a process's command line (`ps`).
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
    fn the_client_secret_is_never_taken_from_the_command_line() {
        let secret = Cli::try_parse_from(["lokaldrive", "login", "--client-secret", "s"]);
        assert!(secret.is_err());
        let id = Cli::try_parse_from(["lokaldrive", "login", "--client-id", "id"]).unwrap();
        assert!(matches!(id.command, Command::Login { client_id: Some(ref c) } if c == "id"));
    }

    #[test]
    fn validates_pasted_client_credentials() {
        let ok = validated_client(" 123-abc.apps.googleusercontent.com\n", "GOCSPX-x\r\n").unwrap();
        assert_eq!(ok.client_id, "123-abc.apps.googleusercontent.com");
        assert_eq!(ok.client_secret, "GOCSPX-x");
        assert!(validated_client("not-an-id", "s").is_err());
        assert!(validated_client("1-a.apps.googleusercontent.com", "  ").is_err());
    }
}

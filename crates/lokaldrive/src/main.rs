//! `lokaldrive`: on-demand Google Drive sync for Linux.

mod config;
mod dbus;
mod install;
mod mount;
mod notify;
mod settings;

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

#[derive(Parser)]
#[command(version, about = "On-demand Google Drive sync for Linux")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Connect a Google account (opens the browser).
    Login {
        /// OAuth client ID of your own Google Cloud project ("Desktop app" type).
        #[arg(long, env = "LOKALDRIVE_CLIENT_ID")]
        client_id: Option<String>,
        /// OAuth client secret matching the client ID.
        #[arg(long, env = "LOKALDRIVE_CLIENT_SECRET", hide_env_values = true)]
        client_secret: Option<String>,
    },
    /// Revoke access and forget the stored credentials.
    Logout,
    /// List a Drive folder.
    Ls {
        /// Path from the root of My Drive.
        #[arg(default_value = "/")]
        path: String,
        /// Show size and modification time.
        #[arg(short, long)]
        long: bool,
    },
    /// Mount My Drive (read-only for now) and keep it in sync until interrupted.
    Mount {
        /// Overrides `mount_point` from the configuration file.
        mount_point: Option<PathBuf>,
    },
    /// Always keep these files or folders on this device (and their future content).
    Pin {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Stop forcing these items to stay on this device (they stay cached until evicted).
    Unpin {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Free up space: delete the local copies now and keep these items online only.
    Free {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Show what the daemon is doing.
    Status,
    /// Send the local deletions held back by the safety limit (`[safety] max_delete`).
    Resume {
        /// Confirms that the pending deletions are intended.
        #[arg(long, required = true)]
        confirm: bool,
    },
    /// Install the systemd user service and the desktop integrations, then start the service.
    Install {
        /// Write the files without enabling or starting the service.
        #[arg(long)]
        no_start: bool,
    },
    /// Stop the service and remove what `install` added (settings and data are kept).
    Uninstall,
    /// Start the service (after an eject, for instance) and wait until the folder is mounted.
    Start {
        /// Then open the folder in the file manager.
        #[arg(long)]
        open: bool,
    },
    /// Stop the service: the folder is unmounted, pending changes are kept for the next start.
    Stop,
    /// Open a Google Docs link file (`.gdoc`…) in the browser.
    Open { file: PathBuf },
    /// Check that this system supports what Lokal Drive needs.
    Doctor,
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
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(cli.command)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Login {
            client_id,
            client_secret,
        } => login(client_id, client_secret).await,
        Command::Logout => logout().await,
        Command::Ls { path, long } => ls(&path, long).await,
        Command::Mount { mount_point } => mount::run(daemon_client().await?, mount_point).await,
        Command::Pin { paths } => set_pin(&paths, "pinned").await,
        Command::Unpin { paths } => set_pin(&paths, "inherit").await,
        Command::Free { paths } => set_pin(&paths, "online-only").await,
        Command::Status => status().await,
        Command::Resume { .. } => {
            dbus::connect()
                .await?
                .confirm_deletions()
                .await
                .map_err(daemon_error)?;
            println!("Pending deletions will be sent to the Drive trash.");
            Ok(())
        }
        Command::Install { no_start } => {
            let report = install::install(
                &install::Layout::from_env()?,
                &install::Options {
                    systemctl: !no_start,
                    copy_binary: true,
                    gui_source: install::Options::gui_beside_this_program()?,
                },
            )?;
            print_report(&report);
            Ok(())
        }
        Command::Uninstall => {
            let report = install::uninstall(
                &install::Layout::from_env()?,
                &install::Options {
                    systemctl: true,
                    copy_binary: false,
                    gui_source: PathBuf::new(),
                },
            )?;
            print_report(&report);
            Ok(())
        }
        Command::Open { file } => install::open_link(&file),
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
        Command::Stop => install::systemctl(&["stop", install::UNIT_NAME]),
        Command::Doctor => doctor().await,
    }
}

async fn credential_store() -> Result<CredentialStore> {
    let fallback = config::config_dir()?.join("credentials.json");
    Ok(tokio::task::spawn_blocking(move || CredentialStore::detect(fallback)).await?)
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

async fn authenticated_client() -> Result<DriveClient> {
    let (_, creds) = load_credentials(credential_store().await?).await?;
    let creds = creds.ok_or(lokaldrive_gdrive::Error::NotLoggedIn)?;
    Ok(DriveClient::new(lokaldrive_gdrive::http_client()?, creds))
}

/// The desktop's secret service (oo7, GNOME Keyring, `KWallet`…).
const SECRET_SERVICE: &str = "org.freedesktop.secrets";
/// How long the daemon waits for the session to start its secret service.
const SECRET_SERVICE_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// At login, the session starts its own secret service a moment after this daemon. Asking for
/// it earlier makes D-Bus start whichever one installed an activation file, possibly not the
/// session's: GNOME Keyring instead of oo7, with another keyring where the login is missing.
/// So the daemon first waits for it to appear; without one, D-Bus activation applies as usual.
async fn wait_for_secret_service() {
    let Ok(bus) = zbus::Connection::session().await else {
        return;
    };
    let Ok(dbus) = zbus::fdo::DBusProxy::new(&bus).await else {
        return;
    };
    let present = || {
        let dbus = &dbus;
        async move {
            let name = zbus::names::BusName::try_from(SECRET_SERVICE).expect("valid name");
            dbus.name_has_owner(name).await.unwrap_or(false)
        }
    };
    let step = std::time::Duration::from_millis(250);
    if !wait_until(present, SECRET_SERVICE_WAIT, step).await {
        tracing::warn!(
            "no secret service after {}s: letting D-Bus start one",
            SECRET_SERVICE_WAIT.as_secs()
        );
    }
}

/// Polls `check` every `step` until it holds (`true`) or `timeout` elapses (`false`).
async fn wait_until<F, Fut>(
    mut check: F,
    timeout: std::time::Duration,
    step: std::time::Duration,
) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if check().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(step).await;
    }
}

/// Like `authenticated_client`, and picks up a later `lokaldrive login` without a restart.
async fn daemon_client() -> Result<DriveClient> {
    wait_for_secret_service().await;
    let (store, creds) = load_credentials(credential_store().await?).await?;
    let creds = creds.ok_or(lokaldrive_gdrive::Error::NotLoggedIn)?;
    let store = std::sync::Arc::new(store);
    Ok(DriveClient::new(lokaldrive_gdrive::http_client()?, creds)
        .reload_credentials_from(std::sync::Arc::new(move || store.load())))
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

    let http = lokaldrive_gdrive::http_client()?;
    let endpoints = OAuthEndpoints::default();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let redirect_uri = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let pkce = Pkce::generate()?;
    let state = auth::random_token()?;
    let url = auth::authorize_url(&endpoints, &client, &redirect_uri, &pkce, &state);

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

    let code = tokio::time::timeout(auth::LOGIN_TIMEOUT, auth::receive_code(&listener, &state))
        .await
        .context("timed out waiting for the browser authorization")??;
    let tokens =
        auth::exchange_code(&http, &endpoints, &client, &code, &redirect_uri, &pkce).await?;
    let refresh_token = tokens
        .refresh_token
        .context("Google returned no refresh token; revoke the app's access and retry")?;
    let creds = StoredCredentials {
        client,
        refresh_token,
    };

    let email = DriveClient::new(http, creds.clone())
        .account_email()
        .await?;
    let location = store.describe();
    tokio::task::spawn_blocking(move || store.save(&creds)).await??;
    println!("Connected as {email}. Credentials stored in the {location}.");
    Ok(())
}

/// Asks for whatever part of the OAuth client was not given on the command line.
fn prompt_client(
    client_id: Option<String>,
    client_secret: Option<String>,
) -> Result<ClientCredentials> {
    if !std::io::stdin().is_terminal() {
        bail!(
            "no OAuth client configured: pass --client-id and --client-secret \
             (see docs/google-cloud-setup.md)"
        );
    }
    println!("No OAuth client configured yet (see docs/google-cloud-setup.md).");
    let client_id = if let Some(id) = client_id {
        id
    } else {
        print!("OAuth client ID: ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line
    };
    let client_secret = match client_secret {
        Some(secret) => secret,
        None => rpassword::prompt_password("OAuth client secret (hidden): ")?,
    };
    validated_client(&client_id, &client_secret)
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

async fn logout() -> Result<()> {
    let (store, creds) = load_credentials(credential_store().await?).await?;
    let Some(creds) = creds else {
        println!("Not logged in.");
        return Ok(());
    };
    let http = lokaldrive_gdrive::http_client()?;
    if let Err(e) = auth::revoke(&http, &OAuthEndpoints::default(), &creds.refresh_token).await {
        eprintln!(
            "warning: could not revoke the token at Google ({e}); forgetting it locally anyway"
        );
    }
    tokio::task::spawn_blocking(move || store.delete()).await??;
    println!("Logged out.");
    Ok(())
}

async fn ls(path: &str, long: bool) -> Result<()> {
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

fn format_entry(entry: &DriveFile, long: bool) -> String {
    let name = if entry.is_folder() {
        format!("{}/", entry.name)
    } else {
        entry.name.clone()
    };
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
        format!("{bytes}{}", UNITS[0])
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

/// The daemon's message for a D-Bus error, without the error name.
fn daemon_error(error: zbus::Error) -> anyhow::Error {
    match error {
        zbus::Error::MethodError(_, Some(detail), _) => anyhow::anyhow!(detail),
        zbus::Error::FDO(e) => match *e {
            zbus::fdo::Error::InvalidArgs(detail) | zbus::fdo::Error::Failed(detail) => {
                anyhow::anyhow!(detail)
            }
            other => other.into(),
        },
        other => other.into(),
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
        "pinned" => "Pinned (downloading in the background)",
        "online-only" => "Freed",
        _ => "Unpinned",
    };
    for path in paths {
        println!("{verb}: {path}");
    }
    Ok(())
}

fn ago(unix_secs: Option<u64>) -> String {
    let Some(secs) = unix_secs else {
        return "never".to_owned();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let elapsed = std::time::Duration::from_secs(now.saturating_sub(secs));
    format!("{} ago", humantime::format_duration(elapsed))
}

async fn status() -> Result<()> {
    let daemon = dbus::connect().await?;
    let json = daemon.status().await.map_err(daemon_error)?;
    let s: dbus::Status =
        serde_json::from_str(&json).context("unexpected status from the daemon")?;
    println!(
        "Mounted at   {} ({})",
        s.mount_point,
        if s.read_only {
            "read-only"
        } else {
            "read-write"
        }
    );
    println!("Items        {}", s.items);
    if s.online {
        println!("Connection   online, last sync {}", ago(s.last_sync));
    } else {
        println!(
            "Connection   OFFLINE ({}), last sync {}",
            s.last_error.as_deref().unwrap_or("unknown error"),
            ago(s.last_sync)
        );
    }
    if s.last_error
        .as_deref()
        .is_some_and(|e| e.contains("invalid_grant"))
    {
        println!("LOGIN        Google login expired: run `lokaldrive login` to reconnect");
    }
    println!("Full resync  {}", ago(s.last_full_sync));
    let missing = if s.pinned_missing_files == 0 {
        "all on this device".to_owned()
    } else {
        format!(
            "{} files ({}) still to download",
            s.pinned_missing_files,
            human_size(s.pinned_missing_bytes)
        )
    };
    println!(
        "Pinned       {} files, {} — {missing}",
        s.pinned_files,
        human_size(s.pinned_bytes)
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
    let pending = s.pending_folders + s.pending_uploads + s.pending_renames + s.pending_deletions;
    if !s.read_only {
        if pending == 0 {
            println!("Local changes all sent to Drive");
        } else {
            println!(
                "Local changes {} to upload ({}), {} new folders, {} renames, {} deletions",
                s.pending_uploads,
                human_size(s.pending_upload_bytes),
                s.pending_folders,
                s.pending_renames,
                s.pending_deletions
            );
        }
    }
    if let Some(count) = s.deletions_paused {
        println!(
            "PAUSED       {count} deletions wait for confirmation: `lokaldrive resume --confirm`"
        );
    }
    if !s.conflicts.is_empty() {
        println!("Conflicts    (both sides edited; your version was kept as a copy)");
        for name in &s.conflicts {
            println!("  {name}");
        }
    }
    for (name, error) in &s.upload_failures {
        println!("  not sent: {name}: {error}");
    }
    if !s.pin_failures.is_empty() {
        println!("Problems:");
        for (name, error) in &s.pin_failures {
            println!("  {name}: {error}");
        }
    }
    Ok(())
}

fn print_report(report: &install::Report) {
    for line in &report.done {
        println!("✓ {line}");
    }
    for hint in &report.hints {
        println!("! {hint}");
    }
}

async fn doctor() -> Result<()> {
    print!("FUSE mount ... ");
    match tokio::task::spawn_blocking(lokaldrive_fs::mount_check::check).await? {
        Ok(()) => {
            println!("ok");
            Ok(())
        }
        Err(e) => {
            println!("FAILED");
            bail!("{e}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waiting_stops_as_soon_as_the_service_appears_or_at_the_timeout() {
        use std::time::Duration;
        let mut checks = 0;
        let appears_third = || {
            checks += 1;
            let found = checks == 3;
            async move { found }
        };
        let step = Duration::from_millis(1);
        assert!(wait_until(appears_third, Duration::from_secs(5), step).await);
        assert_eq!(checks, 3);
        let never = || async { false };
        assert!(!wait_until(never, Duration::from_millis(20), step).await);
    }

    fn entry(name: &str, mime: &str, size: Option<u64>) -> DriveFile {
        DriveFile {
            id: "x".to_owned(),
            name: name.to_owned(),
            mime_type: mime.to_owned(),
            size,
            modified_time: Some("2026-11-30T14:05:09.123Z".to_owned()),
            md5_checksum: None,
        }
    }

    #[test]
    fn formats_entries() {
        let folder = entry("Documents", lokaldrive_gdrive::drive::FOLDER_MIME, None);
        assert_eq!(format_entry(&folder, false), "Documents/");
        let doc = entry("Plan", "application/vnd.google-apps.document", None);
        assert_eq!(
            format_entry(&doc, true),
            "     gdoc  2026-11-30 14:05  Plan"
        );
        let pdf = entry("a.pdf", "application/pdf", Some(1536));
        assert_eq!(
            format_entry(&pdf, true),
            "     1.5K  2026-11-30 14:05  a.pdf"
        );
    }

    #[test]
    fn validates_pasted_client_credentials() {
        let ok = validated_client(" 123-abc.apps.googleusercontent.com\n", "GOCSPX-x\r\n").unwrap();
        assert_eq!(ok.client_id, "123-abc.apps.googleusercontent.com");
        assert_eq!(ok.client_secret, "GOCSPX-x");
        assert!(validated_client("not-an-id", "s").is_err());
        assert!(validated_client("1-a.apps.googleusercontent.com", "  ").is_err());
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(0), "0B");
        assert_eq!(human_size(999), "999B");
        assert_eq!(human_size(10_000_000_000), "10.0G");
        assert_eq!(human_size(1_500_000), "1.5M");
    }
}

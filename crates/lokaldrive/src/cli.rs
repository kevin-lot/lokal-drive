//! The command line. It uses the builder of clap: the code of `derive` does not pass the lints.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

use clap::Arg;
use clap::ArgAction;
use clap::ArgMatches;
use clap::Id;
use clap::error::ErrorKind;
use clap::value_parser;
use lokaldrive_exit::OrError as _;
use lokaldrive_login::ClientId;
use lokaldrive_paths::MountPoint;

use crate::VERSION;

const COMMANDS: [CommandHelp; 18] = [
    CommandHelp {
        about: "Tell whether a Google client and login are stored (never shows them)",
        name: "account",
    },
    CommandHelp {
        about: "Check that this system supports what Lokal Drive needs",
        name: "doctor",
    },
    CommandHelp {
        about: "Free up space: delete the local copies now and keep these items online only",
        name: "free",
    },
    CommandHelp {
        about: "Install the systemd user service and the desktop integrations, then start the service",
        name: "install",
    },
    CommandHelp {
        about: "Connect a Google account (opens the browser)",
        name: "login",
    },
    CommandHelp {
        about: "Revoke access and forget the stored credentials",
        name: "logout",
    },
    CommandHelp {
        about: "List a Drive folder",
        name: "ls",
    },
    CommandHelp {
        about: "Mount My Drive and keep it in sync until interrupted",
        name: "mount",
    },
    CommandHelp {
        about: "Open a Google Docs link file (`.gdoc`…) in the browser",
        name: "open",
    },
    CommandHelp {
        about: "Always keep these files or folders on this device (and their future content)",
        name: "pin",
    },
    CommandHelp {
        about: "Send the local deletions held back by the safety limit (`[safety] max_delete`)",
        name: "resume",
    },
    CommandHelp {
        about: "Try again all that could not be sent or downloaded",
        name: "retry",
    },
    CommandHelp {
        about: "Choose the folder and whether local changes are sent, before the first start",
        name: "setup",
    },
    CommandHelp {
        about: "Start the service (after an eject, for instance) and wait until the folder is mounted",
        name: "start",
    },
    CommandHelp {
        about: "Show what the daemon is doing",
        name: "status",
    },
    CommandHelp {
        about: "Stop the service: the folder is unmounted, pending changes are kept for the next start",
        name: "stop",
    },
    CommandHelp {
        about: "Stop the service and remove what `install` added (settings and data are kept)",
        name: "uninstall",
    },
    CommandHelp {
        about: "Stop forcing these items to stay on this device (they stay cached until evicted)",
        name: "unpin",
    },
];

/// What the user asks for.
#[derive(Debug)]
pub(crate) enum Command {
    Account { json: bool },
    Doctor,
    Free { paths: Vec<PathBuf> },
    Install { no_start: bool },
    Login { client_id: Option<ClientId> },
    Logout,
    Ls { long: bool, path: String },
    Mount { mount_point: Option<MountPoint> },
    Open { file: PathBuf },
    Pin { paths: Vec<PathBuf> },
    Resume,
    Retry,
    Setup { mount_point: MountPoint, read_only: bool },
    Start { open: bool },
    Status,
    Stop,
    Uninstall,
    Unpin { paths: Vec<PathBuf> },
}

/// A command, and its line in the help.
struct CommandHelp {
    about: &'static str,
    name: &'static str,
}

/// Reads the command line of this process. Help, the version and an error stop the process.
pub(crate) fn parse() -> Command {
    match parse_from(env::args_os()) {
        Err(error) => error.exit(),
        Ok(command) => return command,
    }
}

/// Reads `words`, the program name first.
pub(crate) fn parse_from<I, T>(words: I) -> Result<Command, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut matches = definition().try_get_matches_from(words).or_error()?;
    let (name, mut args) = match matches.remove_subcommand() {
        None => {
            return Err(clap::Error::new(
                ErrorKind::MissingSubcommand,
            ));
        }
        Some(subcommand) => subcommand,
    };
    match name.as_str() {
        "account" => {
            return Ok(Command::Account {
                json: args.get_flag("json"),
            });
        }
        "doctor" => return Ok(Command::Doctor),
        "free" => {
            return Ok(Command::Free {
                paths: paths(&mut args),
            });
        }
        "install" => {
            return Ok(Command::Install {
                no_start: args.get_flag("no_start"),
            });
        }
        "login" => {
            return Ok(Command::Login {
                client_id: args.remove_one("client_id"),
            });
        }
        "logout" => return Ok(Command::Logout),
        "ls" => {
            return Ok(Command::Ls {
                long: args.get_flag("long"),
                path: args.remove_one("path").unwrap_or_else(|| return "/".to_owned()),
            });
        }
        "mount" => {
            return Ok(Command::Mount {
                mount_point: args.remove_one::<PathBuf>("mount_point").map(MountPoint::new),
            });
        }
        "open" => {
            return required(&mut args, &Id::from("file")).map(|file| return Command::Open { file });
        }
        "pin" => {
            return Ok(Command::Pin {
                paths: paths(&mut args),
            });
        }
        "resume" => return Ok(Command::Resume),
        "retry" => return Ok(Command::Retry),
        "setup" => {
            let read_only = args.get_flag("read_only");
            return required(&mut args, &Id::from("mount_point")).map(|mount_point| {
                return Command::Setup {
                    mount_point: MountPoint::new(mount_point),
                    read_only,
                };
            });
        }
        "start" => {
            return Ok(Command::Start {
                open: args.get_flag("open"),
            });
        }
        "status" => return Ok(Command::Status),
        "stop" => return Ok(Command::Stop),
        "uninstall" => return Ok(Command::Uninstall),
        "unpin" => {
            return Ok(Command::Unpin {
                paths: paths(&mut args),
            });
        }
        _ => {
            return Err(clap::Error::new(
                ErrorKind::InvalidSubcommand,
            ));
        }
    }
}

/// The arguments of the command `name`, and their help.
fn arguments(name: &str) -> Vec<Arg> {
    match name {
        "account" => {
            return vec![flag(
                "Machine-readable output, for the window",
                Id::from("json"),
                "json",
            )];
        }
        "free" | "pin" | "unpin" => {
            return vec![
                path(Id::from("paths"), "PATHS")
                    .action(ArgAction::Append)
                    .num_args(1..)
                    .required(true),
            ];
        }
        "install" => {
            return vec![flag(
                "Write the files without enabling or starting the service",
                Id::from("no_start"),
                "no-start",
            )];
        }
        "login" => {
            return vec![
                Arg::new("client_id")
                    .env("LOKALDRIVE_CLIENT_ID")
                    .help(
                        "OAuth client ID of your Google Cloud project (\"Desktop app\" type). Its \
                         secret is asked for, or read from `LOKALDRIVE_CLIENT_SECRET`, never \
                         from the command line",
                    )
                    .long("client-id")
                    .value_name("CLIENT_ID")
                    // Trimmed: a pasted value often ends with a new line.
                    .value_parser(|text: &str| return ClientId::new(text.trim())),
            ];
        }
        "ls" => {
            return vec![
                flag(
                    "Show size and modification time",
                    Id::from("long"),
                    "long",
                )
                .short('l'),
                Arg::new("path")
                    .default_value("/")
                    .help("Path from the root of My Drive")
                    .value_name("PATH"),
            ];
        }
        "mount" => {
            return vec![
                path(Id::from("mount_point"), "MOUNT_POINT")
                    .help("Overrides `mount_point` from the configuration file"),
            ];
        }
        "open" => return vec![path(Id::from("file"), "FILE").required(true)],
        "resume" => {
            return vec![
                flag(
                    "Confirms that the pending deletions are intended",
                    Id::from("confirm"),
                    "confirm",
                )
                .required(true),
            ];
        }
        "setup" => {
            return vec![
                path(Id::from("mount_point"), "MOUNT_POINT")
                    .help("Where My Drive appears: an empty or new folder")
                    .long("mount-point")
                    .required(true),
                flag(
                    "Accept no local change (nothing is sent to Drive)",
                    Id::from("read_only"),
                    "read-only",
                ),
            ];
        }
        "start" => {
            return vec![flag(
                "Then open the folder in the file manager",
                Id::from("open"),
                "open",
            )];
        }
        _ => return Vec::new(),
    }
}

fn definition() -> clap::Command {
    let commands = COMMANDS.map(|CommandHelp { about, name }| {
        return clap::Command::new(name).about(about).args(arguments(name));
    });
    return clap::Command::new("lokaldrive")
        .version(VERSION)
        .about("On-demand Google Drive sync for Linux")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommands(commands);
}

/// An option without a value.
fn flag(
    help: &'static str,
    id: Id,
    long: &'static str,
) -> Arg {
    return Arg::new(id).action(ArgAction::SetTrue).help(help).long(long);
}

fn path(
    id: Id,
    value_name: &'static str,
) -> Arg {
    return Arg::new(id).value_name(value_name).value_parser(value_parser!(PathBuf));
}

fn paths(args: &mut ArgMatches) -> Vec<PathBuf> {
    return args.remove_many("paths").into_iter().flatten().collect();
}

/// The path `id`. clap refuses the command line without it, before this.
fn required(
    args: &mut ArgMatches,
    id: &Id,
) -> Result<PathBuf, clap::Error> {
    return args
        .remove_one(id.as_str())
        .ok_or_else(|| return clap::Error::new(ErrorKind::MissingRequiredArgument));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_command_reads_its_arguments() {
        definition().debug_assert();
        for words in [
            "account --json",
            "doctor",
            "free a b",
            "install --no-start",
            "login",
            "logout",
            "ls --long",
            "mount",
            "open a",
            "pin a",
            "resume --confirm",
            "setup --mount-point a --read-only",
            "start --open",
            "status",
            "stop",
            "uninstall",
            "unpin a",
        ] {
            let line = format!("lokaldrive {words}");
            parse_from(line.split(' ').map(str::to_owned)).unwrap();
        }
    }

    #[test]
    fn paths_and_flags_reach_the_command() {
        let pin = parse_from(["lokaldrive", "pin", "a", "b"]).unwrap();
        assert!(matches!(
            pin,
            Command::Pin { paths } if paths == [PathBuf::from("a"), PathBuf::from("b")]
        ));
        let setup = parse_from([
            "lokaldrive",
            "setup",
            "--mount-point",
            "d",
        ])
        .unwrap();
        assert!(matches!(
            setup,
            Command::Setup { mount_point, read_only: false } if mount_point == MountPoint::new("d")
        ));
        let list = parse_from(["lokaldrive", "ls"]).unwrap();
        assert!(matches!(list, Command::Ls { long: false, path } if path == "/"));
        assert!(
            parse_from(["lokaldrive", "resume"]).is_err(),
            "the deletions need a confirmation"
        );
    }

    #[test]
    fn the_client_id_is_trimmed_and_checked() {
        let id = "123-abc.apps.googleusercontent.com";
        let pasted = format!(" {id}\n");
        let login = parse_from([
            "lokaldrive",
            "login",
            "--client-id",
            &pasted,
        ])
        .unwrap();
        assert!(matches!(
            login,
            Command::Login { client_id } if client_id == ClientId::new(id).ok()
        ));
        let refused = parse_from([
            "lokaldrive",
            "login",
            "--client-id",
            "id",
        ])
        .unwrap_err();
        assert_eq!(
            refused.kind(),
            ErrorKind::ValueValidation
        );
        assert_eq!(refused.exit_code(), 2_i32);
        assert!(
            refused.to_string().contains("--client-id"),
            "{refused}"
        );
    }

    /// Other users of the computer can read a process's command line (`ps`).
    #[test]
    fn the_client_secret_is_never_taken_from_the_command_line() {
        parse_from([
            "lokaldrive",
            "login",
            "--client-secret",
            "s",
        ])
        .unwrap_err();
        parse_from(["lokaldrive", "login"]).unwrap();
    }
}

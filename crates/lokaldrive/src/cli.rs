//! The command line. It uses the builder of clap: the code of `derive` does not pass the lints.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

use clap::error::ErrorKind;
use clap::{Arg, ArgAction, ArgMatches, value_parser};

use crate::VERSION;

/// The name and the help of each command.
const COMMANDS: [(&str, &str); 17] = [
    (
        "account",
        "Tell whether a Google client and login are stored (never shows them)",
    ),
    (
        "doctor",
        "Check that this system supports what Lokal Drive needs",
    ),
    (
        "free",
        "Free up space: delete the local copies now and keep these items online only",
    ),
    (
        "install",
        "Install the systemd user service and the desktop integrations, then start the service",
    ),
    ("login", "Connect a Google account (opens the browser)"),
    ("logout", "Revoke access and forget the stored credentials"),
    ("ls", "List a Drive folder"),
    (
        "mount",
        "Mount My Drive (read-only for now) and keep it in sync until interrupted",
    ),
    (
        "open",
        "Open a Google Docs link file (`.gdoc`…) in the browser",
    ),
    (
        "pin",
        "Always keep these files or folders on this device (and their future content)",
    ),
    (
        "resume",
        "Send the local deletions held back by the safety limit (`[safety] max_delete`)",
    ),
    (
        "setup",
        "Choose the folder and whether local changes are sent, before the first start",
    ),
    (
        "start",
        "Start the service (after an eject, for instance) and wait until the folder is mounted",
    ),
    ("status", "Show what the daemon is doing"),
    (
        "stop",
        "Stop the service: the folder is unmounted, pending changes are kept for the next start",
    ),
    (
        "uninstall",
        "Stop the service and remove what `install` added (settings and data are kept)",
    ),
    (
        "unpin",
        "Stop forcing these items to stay on this device (they stay cached until evicted)",
    ),
];

/// What the user asks for.
#[derive(Debug)]
pub(crate) enum Command {
    Account {
        json: bool,
    },
    Doctor,
    Free {
        paths: Vec<PathBuf>,
    },
    Install {
        no_start: bool,
    },
    Login {
        client_id: Option<String>,
    },
    Logout,
    Ls {
        long: bool,
        path: String,
    },
    Mount {
        mount_point: Option<PathBuf>,
    },
    Open {
        file: PathBuf,
    },
    Pin {
        paths: Vec<PathBuf>,
    },
    Resume,
    Setup {
        mount_point: PathBuf,
        read_only: bool,
    },
    Start {
        open: bool,
    },
    Status,
    Stop,
    Uninstall,
    Unpin {
        paths: Vec<PathBuf>,
    },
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
    let mut matches = match definition().try_get_matches_from(words) {
        Err(error) => return Err(error),
        Ok(matches) => matches,
    };
    let (name, mut args) = match matches.remove_subcommand() {
        None => return Err(clap::Error::new(ErrorKind::MissingSubcommand)),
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
                path: args
                    .remove_one("path")
                    .unwrap_or_else(|| return "/".to_owned()),
            });
        }
        "mount" => {
            return Ok(Command::Mount {
                mount_point: args.remove_one("mount_point"),
            });
        }
        "open" => return required(&mut args, "file").map(|file| return Command::Open { file }),
        "pin" => {
            return Ok(Command::Pin {
                paths: paths(&mut args),
            });
        }
        "resume" => return Ok(Command::Resume),
        "setup" => {
            let read_only = args.get_flag("read_only");
            return required(&mut args, "mount_point").map(|mount_point| {
                return Command::Setup {
                    mount_point,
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
        _ => return Err(clap::Error::new(ErrorKind::InvalidSubcommand)),
    }
}

/// The arguments of the command `name`, and their help.
fn arguments(name: &str) -> Vec<Arg> {
    match name {
        "account" => {
            return vec![flag(
                "Machine-readable output, for the window",
                "json",
                "json",
            )];
        }
        "free" | "pin" | "unpin" => {
            return vec![
                path("paths", "PATHS")
                    .action(ArgAction::Append)
                    .num_args(1..)
                    .required(true),
            ];
        }
        "install" => {
            return vec![flag(
                "Write the files without enabling or starting the service",
                "no_start",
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
                    .value_name("CLIENT_ID"),
            ];
        }
        "ls" => {
            return vec![
                flag("Show size and modification time", "long", "long").short('l'),
                Arg::new("path")
                    .default_value("/")
                    .help("Path from the root of My Drive")
                    .value_name("PATH"),
            ];
        }
        "mount" => {
            return vec![
                path("mount_point", "MOUNT_POINT")
                    .help("Overrides `mount_point` from the configuration file"),
            ];
        }
        "open" => return vec![path("file", "FILE").required(true)],
        "resume" => {
            return vec![
                flag(
                    "Confirms that the pending deletions are intended",
                    "confirm",
                    "confirm",
                )
                .required(true),
            ];
        }
        "setup" => {
            return vec![
                path("mount_point", "MOUNT_POINT")
                    .help("Where My Drive appears: an empty or new folder")
                    .long("mount-point")
                    .required(true),
                flag(
                    "Accept no local change (nothing is sent to Drive)",
                    "read_only",
                    "read-only",
                ),
            ];
        }
        "start" => {
            return vec![flag(
                "Then open the folder in the file manager",
                "open",
                "open",
            )];
        }
        _ => return Vec::new(),
    }
}

fn definition() -> clap::Command {
    let commands = COMMANDS.map(|(name, about)| {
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
fn flag(help: &'static str, id: &'static str, long: &'static str) -> Arg {
    return Arg::new(id)
        .action(ArgAction::SetTrue)
        .help(help)
        .long(long);
}

fn path(id: &'static str, value_name: &'static str) -> Arg {
    return Arg::new(id)
        .value_name(value_name)
        .value_parser(value_parser!(PathBuf));
}

fn paths(args: &mut ArgMatches) -> Vec<PathBuf> {
    return args.remove_many("paths").into_iter().flatten().collect();
}

/// The path `id`. clap refuses the command line without it, before this.
fn required(args: &mut ArgMatches, id: &str) -> Result<PathBuf, clap::Error> {
    return args
        .remove_one(id)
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
        let setup = parse_from(["lokaldrive", "setup", "--mount-point", "d"]).unwrap();
        assert!(matches!(
            setup,
            Command::Setup { mount_point, read_only: false } if mount_point.as_os_str() == "d"
        ));
        let list = parse_from(["lokaldrive", "ls"]).unwrap();
        assert!(matches!(list, Command::Ls { long: false, path } if path == "/"));
        assert!(
            parse_from(["lokaldrive", "resume"]).is_err(),
            "the deletions need a confirmation"
        );
    }

    /// Other users of the computer can read a process's command line (`ps`).
    #[test]
    fn the_client_secret_is_never_taken_from_the_command_line() {
        parse_from(["lokaldrive", "login", "--client-secret", "s"]).unwrap_err();
        let login = parse_from(["lokaldrive", "login", "--client-id", "id"]).unwrap();
        assert!(matches!(
            login,
            Command::Login { client_id } if client_id.as_deref() == Some("id")
        ));
    }
}

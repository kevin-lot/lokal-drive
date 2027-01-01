//! The process that makes a request, and the only way for this request to wait.

use std::fs;
use std::future;
use std::time::Duration;

use fuser::Errno;
use fuser::asynchronous::RequestContext;
use lokaldrive_exit::OrNone as _;
use nix::unistd::Pid;
use tokio::sync::watch;
use tokio::time;

/// The kernel tells of the first signal only. After it, the process is checked again at this pace.
const DEATH_CHECK: Duration = Duration::from_secs(1);
/// The signals that do not end a process by default: `SIGCHLD` to `SIGURG`, and `SIGWINCH`.
const HARMLESS_SIGNALS: u64 = 0x087f_0000;

/// Programs that read files on their own, without the user asking for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackgroundReader {
    /// Desktop search indexers: never trigger a download (they would fetch the whole Drive).
    Indexer,
    /// Thumbnail generators: allowed to download small files only.
    Thumbnailer,
}

pub(crate) struct Caller<'request> {
    context: &'request RequestContext,
    /// The daemon stops: no request waits from now on.
    stopping: watch::Receiver<bool>,
}

impl<'request> Caller<'request> {
    /// Reads the program name from the command line: `comm` is truncated to 15 bytes.
    pub(crate) fn background_reader(&self) -> Option<BackgroundReader> {
        let cmdline = fs::read(format!("/proc/{}/cmdline", self.pid())).ok().or_none()?;
        let program = cmdline.split(|byte| return *byte == 0).next().unwrap_or_default();
        let name = program.rsplit(|byte| return *byte == b'/').next().unwrap_or_default();
        return classify_program(&String::from_utf8_lossy(name));
    }

    pub(crate) const fn new(
        context: &'request RequestContext,
        stopping: watch::Receiver<bool>,
    ) -> Self {
        return Self { context, stopping };
    }

    /// The thread that made the request.
    pub(crate) fn pid(&self) -> Pid {
        return Pid::from_raw(i32::try_from(self.context.pid()).unwrap_or(0));
    }

    /// Waits for `work`. The death of the process and the stop of the daemon end the wait, and drop
    /// `work`. A signal that the process handles does not: few programs expect `EINTR` from a file.
    pub(crate) async fn wait<F>(
        &self,
        work: F,
    ) -> Result<F::Output, Errno>
    where
        F: Future + Send,
    {
        let mut stopping = self.stopping.clone();
        tokio::select! {
            biased;
            output = work => return Ok(output),
            () = self.death() => return Err(Errno::EINTR),
            _ = stopping.wait_for(|stops| return *stops) => return Err(Errno::EIO),
        }
    }

    async fn death(&self) {
        let _interrupted = self.context.interruptible(future::pending::<()>()).await;
        loop {
            if is_dying(self.pid()) {
                return;
            }
            time::sleep(DEATH_CHECK).await;
        }
    }
}

fn classify_program(program: &str) -> Option<BackgroundReader> {
    if program.contains("thumbnail") || program == "tumblerd" {
        return Some(BackgroundReader::Thumbnailer);
    }
    let indexer = [
        "baloo",
        "localsearch",
        "tracker-extract",
        "tracker-miner",
    ]
    .iter()
    .any(|prefix| return program.starts_with(prefix));
    return indexer.then_some(BackgroundReader::Indexer);
}

/// Whether `status`, from `/proc`, has a signal that ends the process once the request has its answer.
fn has_deadly_signal(status: &str) -> bool {
    let pending = signals(status, "SigPnd:") | signals(status, "ShdPnd:");
    let survived =
        HARMLESS_SIGNALS | signals(status, "SigBlk:") | signals(status, "SigCgt:") | signals(status, "SigIgn:");
    return pending & !survived != 0;
}

fn is_dying(pid: Pid) -> bool {
    return fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|status| return has_deadly_signal(&status));
}

/// The set of signals that the line `name` gives: the bit 0 is the signal 1.
fn signals(
    status: &str,
    name: &str,
) -> u64 {
    return status
        .lines()
        .find_map(|line| return line.strip_prefix(name))
        .and_then(|mask| return u64::from_str_radix(mask.trim(), 16).ok())
        .unwrap_or(0);
}

#[cfg(test)]
mod tests {
    use super::BackgroundReader;
    use super::classify_program;
    use super::has_deadly_signal;

    #[test]
    fn background_readers_are_recognised() {
        for program in [
            "gdk-pixbuf-thumbnailer",
            "totem-video-thumbnailer",
            "ffmpegthumbnailer",
            "papers-thumbnailer",
            "tumblerd",
        ] {
            assert_eq!(
                classify_program(program),
                Some(BackgroundReader::Thumbnailer),
                "{program}"
            );
        }
        for program in [
            "localsearch-3",
            "localsearch-extractor-3",
            "tracker-extract-3",
            "tracker-miner-fs-3",
            "baloo_file_extractor",
        ] {
            assert_eq!(
                classify_program(program),
                Some(BackgroundReader::Indexer),
                "{program}"
            );
        }
        for program in [
            "nautilus",
            "nemo",
            "thunar",
            "eog",
            "vlc",
            "cp",
            "rsync",
        ] {
            assert_eq!(
                classify_program(program),
                None,
                "{program}"
            );
        }
    }

    #[test]
    fn only_a_signal_that_ends_the_process_is_deadly() {
        let (interrupt, kill, child, window) = (2, 9, 17, 28);
        assert!(has_deadly_signal(&status(kill, 0)));
        assert!(has_deadly_signal(&status(interrupt, 0)));
        // The program handles Ctrl+C itself.
        assert!(!has_deadly_signal(&status(
            interrupt,
            0b10
        )));
        assert!(!has_deadly_signal(&status(child, 0)));
        assert!(!has_deadly_signal(&status(window, 0)));
        assert!(!has_deadly_signal(""));
    }

    /// The lines of `/proc/<pid>/status` for one signal that waits, and the signals handled.
    fn status(
        pending: u32,
        caught: u64,
    ) -> String {
        let bit = 1_u64 << pending.checked_sub(1).unwrap();
        return format!(
            "Name:\tcat\nSigPnd:\t{bit:016x}\nShdPnd:\t{:016x}\nSigBlk:\t{:016x}\n\
             SigIgn:\t{:016x}\nSigCgt:\t{caught:016x}\n",
            0, 0, 0
        );
    }
}

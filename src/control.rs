//! See docs/scheduler-redesign.md.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityKind {
    Foreground,
    Hold,
    Reservation,
}

impl ActivityKind {
    fn filename(self) -> &'static str {
        match self {
            Self::Foreground => "activity-foreground",
            Self::Hold => "activity-hold",
            Self::Reservation => "activity-reservation",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityMarks {
    pub foreground: String,
    pub hold: String,
    pub reservation: String,
}

fn uuid_hex() -> io::Result<String> {
    use std::fmt::Write as _;
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        write!(&mut hex, "{byte:02x}").expect("writing to String cannot fail");
    }
    Ok(hex)
}

fn publish(dir: &Path, name: &str, content: &str) -> io::Result<()> {
    let temp = dir.join(format!(".activity-{}", uuid_hex()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = file
        .write_all(content.as_bytes())
        .and_then(|()| fs::rename(&temp, dir.join(name)));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub fn activity(dir: &Path, kind: ActivityKind) -> io::Result<()> {
    let value = uuid_hex()?;
    publish(dir, kind.filename(), &value)?;
    publish(dir, "activity", &value)
}

fn read_mark(dir: &Path, name: &str) -> io::Result<String> {
    match fs::read_to_string(dir.join(name)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        result => result,
    }
}

pub fn generation(dir: &Path) -> io::Result<String> {
    read_mark(dir, "activity")
}

pub fn activity_mark(dir: &Path, kind: ActivityKind) -> io::Result<String> {
    read_mark(dir, kind.filename())
}

pub fn activity_marks(dir: &Path) -> io::Result<ActivityMarks> {
    Ok(ActivityMarks {
        foreground: activity_mark(dir, ActivityKind::Foreground)?,
        hold: activity_mark(dir, ActivityKind::Hold)?,
        reservation: activity_mark(dir, ActivityKind::Reservation)?,
    })
}

fn open_lock(dir: &Path) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join("foreground.lock"))
}

fn flock(file: &File, operation: libc::c_int) -> io::Result<()> {
    loop {
        // SAFETY: file keeps the descriptor alive and the operation comes from flock constants.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub fn foreground_active(dir: &Path) -> io::Result<bool> {
    match flock(&open_lock(dir)?, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(()) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(true),
        Err(error) => Err(error),
    }
}

pub fn set_hold(dir: &Path, held: bool) -> io::Result<()> {
    if held {
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(dir.join("hold"))?;
        activity(dir, ActivityKind::Hold)
    } else {
        match fs::remove_file(dir.join("hold")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

pub fn hold_reason(dir: &Path) -> io::Result<&'static str> {
    if dir.join("hold").try_exists()? {
        Ok("manually held")
    } else if foreground_active(dir)? {
        Ok("waiting for foreground tasks to exit")
    } else {
        Ok("")
    }
}

/// Run an owned command with the shared lock inherited by its child.
pub fn foreground(dir: &Path, mut cmd: Command, notify: impl FnOnce()) -> io::Result<ExitStatus> {
    let lock = open_lock(dir)?;
    flock(&lock, libc::LOCK_SH)?;
    activity(dir, ActivityKind::Foreground)?;
    notify();
    let fd = lock.as_raw_fd();
    // SAFETY: the callback runs only async-signal-safe fcntl in the child.
    // The descriptor stays live until status returns, and the command cannot be reused.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.status()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_and_hold_reasons_and_activity_generation() {
        let dir = std::env::temp_dir().join(uuid_hex().unwrap());
        fs::create_dir(&dir).unwrap();
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "test -f activity-foreground && ! flock -nx foreground.lock true",
            ])
            .current_dir(&dir);
        assert_eq!(hold_reason(&dir).unwrap(), "");
        assert!(foreground(&dir, command, || {}).unwrap().success());
        let mark = activity_mark(&dir, ActivityKind::Foreground).unwrap();
        assert_eq!(generation(&dir).unwrap(), mark);
        assert_eq!(mark.len(), 32);
        let lock = open_lock(&dir).unwrap();
        flock(&lock, libc::LOCK_SH).unwrap();
        assert_eq!(
            hold_reason(&dir).unwrap(),
            "waiting for foreground tasks to exit"
        );
        set_hold(&dir, true).unwrap();
        assert_eq!(hold_reason(&dir).unwrap(), "manually held");
        assert_ne!(generation(&dir).unwrap(), mark);
        set_hold(&dir, false).unwrap();
        drop(lock);
        // Other tests in this process may fork while the lock is open; their child keeps a copy
        // of the descriptor (and so the flock) until it execs. Allow that brief window.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while hold_reason(&dir).unwrap() != "" && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(hold_reason(&dir).unwrap(), "");
        fs::remove_dir_all(dir).unwrap();
    }
}

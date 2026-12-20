//! The phone's graphical session: whose it is and how to run things in it.
//!
//! SSH lands as root on some phones and as the session's owner on others
//! (phonewave's lab tools handle both the same way). leapd finds the Wayland
//! socket under /run/user, and runs session programs as its owner with the
//! session's environment.

use std::ffi::CStr;
use std::fs::File;
use std::os::fd::FromRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use leap_proto::SessionInfo;

/// Detaches stdin/stdout for the protocol: returns them as files and points
/// fds 0 and 1 elsewhere, so a stray print can never corrupt the stream and
/// children never inherit it.
pub fn take_stdio() -> (File, File) {
    // SAFETY: duplicating and replacing the process's own standard fds.
    unsafe {
        let input = libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3);
        let output = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3);
        assert!(input >= 0 && output >= 0, "could not duplicate stdio");
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            libc::dup2(null, 0);
            libc::close(null);
        }
        libc::dup2(2, 1);
        (File::from_raw_fd(input), File::from_raw_fd(output))
    }
}

pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
    pub shell: PathBuf,
}

pub fn user_by_uid(uid: u32) -> Option<User> {
    // SAFETY: getpwuid_r fills `entry` from `buffer`; both outlive the reads.
    unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        let mut buffer = vec![0 as libc::c_char; 16 << 10];
        let mut result = std::ptr::null_mut();
        libc::getpwuid_r(
            uid,
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result,
        );
        if result.is_null() {
            return None;
        }
        let text = |pointer: *const libc::c_char| {
            CStr::from_ptr(pointer).to_string_lossy().into_owned()
        };
        Some(User {
            name: text(entry.pw_name),
            uid: entry.pw_uid,
            gid: entry.pw_gid,
            home: text(entry.pw_dir).into(),
            shell: text(entry.pw_shell).into(),
        })
    }
}

pub fn current_user() -> User {
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    user_by_uid(uid).unwrap_or(User {
        name: uid.to_string(),
        uid,
        gid: unsafe { libc::getgid() },
        home: std::env::var_os("HOME").unwrap_or("/".into()).into(),
        shell: "/bin/sh".into(),
    })
}

/// The Wayland session to use: `LEAP_WAYLAND_DISPLAY` (an absolute socket
/// path) if set, else the first `wayland-N` socket under /run/user, our own
/// user's first.
pub fn find() -> Option<SessionInfo> {
    let socket = match std::env::var_os("LEAP_WAYLAND_DISPLAY") {
        Some(path) => PathBuf::from(path),
        None => find_socket()?,
    };
    let runtime_dir = socket.parent()?.to_path_buf();
    let uid = std::fs::metadata(&runtime_dir).ok()?.uid();
    let user = user_by_uid(uid).map_or(uid.to_string(), |user| user.name);
    Some(SessionInfo {
        user,
        uid,
        runtime_dir: runtime_dir.display().to_string(),
        wayland_display: socket.file_name()?.to_string_lossy().into_owned(),
    })
}

fn find_socket() -> Option<PathBuf> {
    let me = current_user().uid;
    let mut candidates = Vec::new();
    for dir in std::fs::read_dir("/run/user").ok()?.flatten() {
        let Ok(entries) = std::fs::read_dir(dir.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("wayland-") || name.ends_with(".lock") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.file_type().is_socket() {
                candidates.push((meta.uid() != me, entry.path()));
            }
        }
    }
    candidates.sort();
    candidates.into_iter().next().map(|(_, path)| path)
}

impl SessionDetails for SessionInfo {
    fn socket(&self) -> PathBuf {
        Path::new(&self.runtime_dir).join(&self.wayland_display)
    }
}

pub trait SessionDetails {
    fn socket(&self) -> PathBuf;
}

/// Makes `command` run inside `session`: its environment, and its owner's
/// identity when leapd is root.
pub fn enter(command: &mut Command, session: &SessionInfo) {
    command
        .env("XDG_RUNTIME_DIR", &session.runtime_dir)
        .env("WAYLAND_DISPLAY", &session.wayland_display)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}/bus", session.runtime_dir),
        )
        .env("PIPEWIRE_RUNTIME_DIR", &session.runtime_dir);
    // SAFETY: getuid cannot fail.
    let me = unsafe { libc::getuid() };
    if me == 0
        && session.uid != 0
        && let Some(owner) = user_by_uid(session.uid)
    {
        command
            .env("HOME", &owner.home)
            .env("USER", &owner.name)
            .env("LOGNAME", &owner.name)
            .current_dir(&owner.home);
        drop_to(command, owner);
    }
}

/// Runs `command` as `user` (leapd must be root).
pub fn drop_to(command: &mut Command, user: User) {
    let name = std::ffi::CString::new(user.name).unwrap_or_default();
    let (uid, gid) = (user.uid, user.gid);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::initgroups(name.as_ptr(), gid) != 0
                || libc::setgid(gid) != 0
                || libc::setuid(uid) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Expands a leading `~` and makes relative paths relative to $HOME, like
/// scp does.
pub fn resolve_path(path: &str) -> PathBuf {
    let home = current_user().home;
    if path == "~" {
        home
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        home.join(path)
    }
}


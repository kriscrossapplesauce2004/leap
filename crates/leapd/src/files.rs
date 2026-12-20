//! File transfer. A push writes a temporary file beside the target and
//! renames it into place, so an interrupted transfer never leaves half a
//! file under the real name.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use anyhow::{Context, Result, bail};
use leap_proto::mux::Channel;
use leap_proto::{CHUNK, ExitStatus, Msg};

use crate::session::resolve_path;

pub fn push(channel: Channel, path: &str, name: &str, mode: u32, size: u64) -> Result<()> {
    let mut target = resolve_path(path);
    if target.is_dir() || path.ends_with('/') {
        if name.is_empty() || name.contains('/') || name == ".." {
            bail!("{} is a directory", target.display());
        }
        target = target.join(name);
    }
    if target.is_dir() {
        bail!("{} is a directory", target.display());
    }
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .context("no parent directory")?;
    if !parent.is_dir() {
        bail!("{} does not exist", parent.display());
    }
    let name = target.file_name().context("no file name")?.to_string_lossy();
    let temporary = parent.join(format!(".{name}.leap-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode & 0o7777)
        .open(&temporary)
        .with_context(|| format!("cannot write in {}", parent.display()))?;
    let result = (|| -> Result<()> {
        channel.send(Msg::Accepted {
            size: None,
            mode: None,
        });
        let mut written = 0u64;
        loop {
            match channel.recv() {
                Some(Msg::Data(data)) => {
                    written += data.len() as u64;
                    if written > size {
                        bail!("more data than announced");
                    }
                    file.write_all(&data)
                        .with_context(|| format!("writing {}", target.display()))?;
                }
                Some(Msg::Eof) => break,
                Some(Msg::Close) | None => bail!("the transfer was interrupted"),
                Some(_) => {}
            }
        }
        if written != size {
            bail!("received {written} of {size} bytes");
        }
        file.sync_all()?;
        // The mode given to open() is masked by the umask; set it exactly.
        fs::set_permissions(&temporary, fs::Permissions::from_mode(mode & 0o7777))?;
        fs::rename(&temporary, &target)
            .with_context(|| format!("replacing {}", target.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    channel.send(Msg::Exit(ExitStatus::Code(0)));
    Ok(())
}

pub fn pull(channel: Channel, path: &str) -> Result<()> {
    let source = resolve_path(path);
    let mut file =
        File::open(&source).with_context(|| format!("cannot read {}", source.display()))?;
    let meta = file.metadata()?;
    if meta.is_dir() {
        bail!(
            "{} is a directory; pull its files one by one",
            source.display()
        );
    }
    // Files in /proc and /sys report size 0 but have content: stream until
    // EOF and let the client cope with an unknown size.
    let size = (meta.len() > 0).then_some(meta.len());
    channel.send(Msg::Accepted {
        size,
        mode: Some(meta.permissions().mode() & 0o7777),
    });
    let mut buffer = vec![0u8; CHUNK];
    loop {
        // Do not let a fast disk flood a slow link.
        while channel.mux().backlog() > 4 * CHUNK {
            if channel.mux().is_closed() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if !channel.send(Msg::Data(buffer[..read].to_vec())) {
            return Ok(());
        }
    }
    channel.send(Msg::Eof);
    Ok(())
}

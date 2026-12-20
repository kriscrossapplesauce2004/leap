//! What `leap pair` remembers: the phone's account name, and its Wi-Fi
//! address when it was paired over Wi-Fi.
//!
//! A tiny `key=value` file: `~/.config/leap/phone` (`%APPDATA%\leap\phone`
//! on Windows; `$LEAP_CONFIG_DIR/phone` when that is set, which the ChromeOS
//! wrapper does because `/root` is read-only there).

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Saved {
    /// The account on the phone.
    pub user: Option<String>,
    /// The phone's address when it isn't on the USB cable.
    pub wifi: Option<String>,
}

pub fn dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("LEAP_CONFIG_DIR") {
        return Some(dir.into());
    }
    if cfg!(windows) {
        return std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("leap"));
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir).join("leap"));
    }
    #[allow(deprecated)]
    std::env::home_dir().map(|home| home.join(".config").join("leap"))
}

fn path() -> Option<PathBuf> {
    dir().map(|dir| dir.join("phone"))
}

impl Saved {
    pub fn load() -> Saved {
        let Some(text) = path().and_then(|path| fs::read_to_string(path).ok()) else {
            return Saved::default();
        };
        Saved::parse(&text)
    }

    fn parse(text: &str) -> Saved {
        let mut saved = Saved::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            match key.trim() {
                "user" => saved.user = Some(value.into()),
                "wifi" => saved.wifi = Some(value.into()),
                _ => {}
            }
        }
        saved
    }

    fn render(&self) -> String {
        let mut text = String::from("# Written by `leap pair`.\n");
        if let Some(user) = &self.user {
            text += &format!("user={user}\n");
        }
        if let Some(wifi) = &self.wifi {
            text += &format!("wifi={wifi}\n");
        }
        text
    }

    pub fn store(&self) -> Result<PathBuf> {
        let path = path().context("no place for leap's settings (set LEAP_CONFIG_DIR)")?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        fs::write(&path, self.render()).with_context(|| format!("writing {}", path.display()))?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let saved = Saved {
            user: Some("kris".into()),
            wifi: Some("192.168.1.50".into()),
        };
        assert_eq!(Saved::parse(&saved.render()), saved);
        assert_eq!(Saved::parse("# nothing\nuser=\njunk\n"), Saved::default());
    }
}

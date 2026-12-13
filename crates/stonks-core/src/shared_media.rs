//! Optional, per-user tools for shared media playback and YouTube.

use std::{io, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Module {
    Playback,
    Youtube,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    pub playback: bool,
    pub youtube: bool,
}

pub mod diagnostics;
pub use managed::{downloads_configured, executable, status};

static CHANGES: std::sync::LazyLock<tokio::sync::watch::Sender<()>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(()).0);

#[cfg(all(
    feature = "native-voice",
    any(target_os = "linux", target_os = "windows")
))]
pub(crate) fn changed() -> tokio::sync::watch::Receiver<()> {
    CHANGES.subscribe()
}

pub async fn install(module: Module) -> Result<(), String> {
    managed::install(module).await?;
    CHANGES.send_replace(());
    Ok(())
}

pub async fn uninstall(module: Module) -> Result<(), String> {
    managed::uninstall(module).await?;
    CHANGES.send_replace(());
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod managed;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod managed {
    use super::*;

    const UNSUPPORTED: &str = "Shared Media is not supported on this platform.";

    pub fn executable(_name: &str) -> io::Result<PathBuf> {
        Err(io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED))
    }

    pub fn status() -> Status {
        Status::default()
    }

    pub fn downloads_configured() -> bool {
        false
    }

    pub async fn install(_module: Module) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    pub async fn uninstall(_module: Module) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
}

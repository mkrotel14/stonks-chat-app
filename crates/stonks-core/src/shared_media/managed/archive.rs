use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use ring::digest::{Context, Digest, SHA256};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

use super::{
    catalog::{FileSpec, UpstreamAsset},
    download::{self, Asset, Length, Source},
};

const EXTRACT_TIMEOUT: Duration = Duration::from_secs(120);

pub(super) struct Cache<'a> {
    staging: &'a Path,
    verified: HashMap<&'a UpstreamAsset, PathBuf>,
}

impl<'a> Cache<'a> {
    pub(super) fn new(staging: &'a Path) -> Self {
        Self {
            staging,
            verified: HashMap::new(),
        }
    }

    pub(super) async fn extract(
        &mut self,
        source: &impl Source,
        asset: &'a UpstreamAsset,
        member: &str,
        spec: &FileSpec,
        output: &mut fs::File,
    ) -> Result<Digest, String> {
        let path = if let Some(path) = self.verified.get(asset) {
            path
        } else {
            let path = self
                .staging
                .join(format!("archive-{}", self.verified.len()));
            let mut file = super::storage::create_staged_file(&path)
                .await
                .map_err(|error| {
                    format!("Could not stage the archive for {}: {error}", spec.path)
                })?;
            let actual = download::copy(
                source,
                Asset::Upstream(&asset.url),
                Length::Exact(asset.size),
                &mut file,
            )
            .await?;
            if actual.as_ref() != asset.sha256 {
                return Err(format!(
                    "SHA-256 verification failed for upstream archive {}.",
                    asset.url
                ));
            }
            drop(file);
            self.verified.entry(asset).or_insert(path)
        };

        let zip = asset.url.path().ends_with(".zip");
        let input = fs::File::open(path).await.map_err(|error| {
            format!(
                "Could not open the verified archive for {}: {error}",
                spec.path
            )
        })?;
        let mut command = system_tar(zip)?;
        let mut child = command
            // Only the catalog's exact, allowlisted member is selected, and tar never writes a path.
            .args(["--no-recursion", "-xOf", "-", "--", member])
            .stdin(Stdio::from(input.into_std().await))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("Could not start system tar for {}: {error}", spec.path))?;
        #[cfg(target_os = "linux")]
        let mut group = TarProcessGroup(child.id());
        let mut stdout = child.stdout.take().expect("tar stdout is piped");

        let description = if cfg!(target_os = "linux") && zip {
            "system tar (ZIP requires libarchive tar, e.g. /usr/bin/bsdtar)"
        } else {
            "system tar"
        };
        timeout(EXTRACT_TIMEOUT, async {
            let mut digest = Context::new(&SHA256);
            let mut remaining = spec.size;
            let mut buffer = [0; 16 * 1024];
            loop {
                let count = stdout.read(&mut buffer).await.map_err(|error| {
                    format!("Could not read {description} output for {member}: {error}")
                })?;
                if count == 0 {
                    break;
                }
                if count as u64 > remaining {
                    return Err(format!("Decoded {member} exceeds the allowed size."));
                }
                remaining -= count as u64;
                digest.update(&buffer[..count]);
                output
                    .write_all(&buffer[..count])
                    .await
                    .map_err(|error| format!("Could not stage {}: {error}", spec.path))?;
            }
            let status = child.wait().await.map_err(|error| {
                format!("Could not wait for {description} for {member}: {error}")
            })?;
            #[cfg(target_os = "linux")]
            {
                group.0 = None;
            }
            if !status.success() {
                return Err(format!(
                    "Could not extract {member} with {description}: {status}."
                ));
            }
            if remaining != 0 {
                return Err(format!("Decoded {member} is shorter than expected."));
            }
            output
                .flush()
                .await
                .map_err(|error| format!("Could not stage {}: {error}", spec.path))?;
            Ok(digest.finish())
        })
        .await
        .map_err(|_| format!("{description} timed out extracting {member}."))?
    }
}

#[cfg(target_os = "linux")]
fn system_tar(zip: bool) -> Result<Command, String> {
    // GNU tar cannot read ZIP; use the fixed OS libarchive tar path where installed.
    let bsdtar = Path::new("/usr/bin/bsdtar");
    let mut command = Command::new(if zip && bsdtar.is_file() {
        bsdtar
    } else {
        Path::new("/usr/bin/tar")
    });
    command.env_clear().env("PATH", "/usr/bin").process_group(0);
    if !zip {
        command.arg("-J");
    }
    Ok(command)
}

// GNU tar may spawn xz. Stop the whole group on errors, timeout, or cancellation.
#[cfg(target_os = "linux")]
struct TarProcessGroup(Option<u32>);

#[cfg(target_os = "linux")]
impl Drop for TarProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self
            .0
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 1)
        {
            // The child was spawned as group leader and has not been reaped.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

#[cfg(target_os = "windows")]
fn system_tar(_zip: bool) -> Result<Command, String> {
    use std::{ffi::OsString, io, os::windows::ffi::OsStringExt};

    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }

    let mut buffer = [0u16; 260];
    // Ask Windows for its system directory, not a user-controlled environment variable.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 {
        return Err(format!(
            "Could not locate Windows system tar: {}",
            io::Error::last_os_error()
        ));
    }
    if len >= buffer.len() {
        return Err("Windows system directory path is too long.".into());
    }
    let directory = PathBuf::from(OsString::from_wide(&buffer[..len]));
    if !directory.is_absolute() {
        return Err("Windows did not return an absolute system directory.".into());
    }
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(directory.join("tar.exe"));
    command
        .env_clear()
        .current_dir(directory)
        .creation_flags(CREATE_NO_WINDOW);
    Ok(command)
}

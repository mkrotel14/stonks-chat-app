use std::{
    env,
    fs::{self, File, Metadata, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

#[cfg(target_os = "linux")]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
#[cfg(target_os = "windows")]
use std::os::windows::fs::MetadataExt;

use super::{
    catalog::{self, invalid, Platform},
    Module,
};

const APP_DIR: &str = "com.rdxlabs.stonks";
const MEDIA_DIR: &str = "shared-media";
const MANIFEST: &str = "manifest.json";
const SIGNATURE: &str = "manifest.sig";

pub(super) struct Store(PathBuf);

impl Store {
    pub(super) fn local(create: bool) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        let data = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| valid_data_path(path))
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
        #[cfg(target_os = "windows")]
        let data = env::var_os("LOCALAPPDATA").map(PathBuf::from);

        let data = data.filter(|path| valid_data_path(path)).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "No absolute local app data directory is configured for Shared Media.",
            )
        })?;
        Self::at(&data, create)
    }

    pub(super) fn at(data: &Path, create: bool) -> io::Result<Self> {
        if !valid_data_path(data) {
            return Err(invalid(
                "Shared Media requires an absolute local app data path.",
            ));
        }
        if create {
            fs::create_dir_all(data)?;
        }
        // The OS/user-selected data directory is the trust anchor. Never follow links
        // in the Stonks-owned part of the tree below it.
        let mut path = data.canonicalize()?;
        if !valid_data_path(&path) {
            return Err(invalid(
                "Shared Media app data does not resolve to a local path.",
            ));
        }
        directory(&path)?;
        for name in [APP_DIR, MEDIA_DIR] {
            path.push(name);
            if create {
                match create_dir(&path) {
                    Ok(()) => (),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error),
                }
            }
            directory(&path)?;
        }
        Ok(Self(path))
    }

    pub(super) fn lock(&self) -> io::Result<File> {
        let path = self.0.join("installer.lock");
        let file = match file_options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                regular_file(&path)?;
                file_options().read(true).write(true).open(&path)?
            }
            Err(error) => return Err(error),
        };
        file.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "Another Shared Media install or uninstall is in progress.",
            ),
            TryLockError::Error(error) => error,
        })?;
        Ok(file)
    }

    pub(super) fn module_path(&self, module: Module) -> PathBuf {
        self.0.join(module.id())
    }

    pub(super) fn has_directory(&self, module: Module) -> io::Result<bool> {
        match directory(&self.module_path(module)) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) fn verify_installed(
        &self,
        key: &[u8; 32],
        platform: Platform,
        module: Module,
    ) -> io::Result<PathBuf> {
        let dir = self.module_path(module);
        directory(&dir)?;
        let (manifest, signature) = (
            read_bounded(&dir.join(MANIFEST), catalog::MANIFEST_LIMIT)?,
            read_bounded(&dir.join(SIGNATURE), catalog::SIGNATURE_SIZE)?,
        );
        for file in catalog::verify(key, platform, module, &manifest, &signature)? {
            let meta = regular_file(&dir.join(&file.path))?;
            if meta.len() != file.size || !is_executable(&meta) {
                return Err(invalid(format!(
                    "Installed {} has an incorrect size or permissions.",
                    file.path
                )));
            }
        }
        Ok(dir)
    }

    pub(super) fn stage(&self) -> io::Result<(tempfile::TempDir, PathBuf)> {
        let temporary = tempfile::Builder::new()
            .prefix(".staging-")
            .tempdir_in(&self.0)?;
        let ready = temporary.path().join("ready");
        create_dir(&ready)?;
        Ok((temporary, ready))
    }

    pub(super) fn activate(&self, stage: &Path, module: Module) -> io::Result<()> {
        fs::rename(stage, self.module_path(module))
    }

    pub(super) fn uninstall(&self, module: Module) -> Result<(), String> {
        let _guard = self.lock().map_err(|error| error.to_string())?;
        if !self
            .has_directory(module)
            .map_err(|error| error.to_string())?
        {
            return Ok(());
        }
        if module == Module::Playback
            && self
                .has_directory(Module::Youtube)
                .map_err(|error| error.to_string())?
        {
            return Err("Uninstall YouTube Support before uninstalling Shared Media.".into());
        }
        let retired = tempfile::Builder::new()
            .prefix(".removed-")
            .tempdir_in(&self.0)
            .map_err(|error| {
                format!("Could not prepare to uninstall {}: {error}", module.label())
            })?;
        fs::rename(self.module_path(module), retired.path().join("retired")).map_err(|error| {
            format!(
                "Could not uninstall {}. Stop any active shared media and retry: {error}",
                module.label()
            )
        })?;
        let path = retired.path().to_owned();
        retired.close().map_err(|error| {
            format!(
                "{} is inactive, but some files could not be removed from {}: {error}",
                module.label(),
                path.display()
            )
        })
    }
}

pub(super) fn save_catalog(dir: &Path, manifest: &[u8], signature: &[u8]) -> io::Result<()> {
    for (name, contents) in [(MANIFEST, manifest), (SIGNATURE, signature)] {
        let mut file = file_options()
            .write(true)
            .create_new(true)
            .open(dir.join(name))?;
        file.write_all(contents)?;
        file.sync_all()?;
    }
    Ok(())
}

pub(super) async fn create_staged_file(path: &Path) -> io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    #[cfg(target_os = "linux")]
    options.mode(0o600);
    options.write(true).create_new(true).open(path).await
}

pub(super) async fn finish_executable(file: tokio::fs::File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    file.set_permissions(fs::Permissions::from_mode(0o700))
        .await?;
    file.sync_all().await
}

pub(super) fn valid_data_path(path: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::path::Prefix;
        if !matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        {
            return false;
        }
    }
    path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
}

fn create_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(target_os = "linux")]
    builder.mode(0o700);
    builder.create(path)
}

fn file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(target_os = "linux")]
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    options
}

fn directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || !is_safe(&metadata) {
        return Err(invalid(format!(
            "Unsafe Shared Media directory: {}",
            path.display()
        )));
    }
    Ok(())
}

fn regular_file(path: &Path) -> io::Result<Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || !is_safe(&metadata) {
        return Err(invalid(format!(
            "Unsafe Shared Media file: {}",
            path.display()
        )));
    }
    Ok(metadata)
}

fn is_safe(metadata: &Metadata) -> bool {
    #[cfg(target_os = "linux")]
    {
        !metadata.file_type().is_symlink() && metadata.permissions().mode() & 0o022 == 0
    }
    #[cfg(target_os = "windows")]
    {
        const REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & REPARSE_POINT == 0
    }
}

fn is_executable(metadata: &Metadata) -> bool {
    #[cfg(target_os = "linux")]
    {
        metadata.permissions().mode() & 0o100 != 0
    }
    #[cfg(target_os = "windows")]
    {
        let _ = metadata;
        true
    }
}

fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let metadata = regular_file(path)?;
    if metadata.len() > limit {
        return Err(invalid(
            "Installed Shared Media catalog exceeds the allowed size.",
        ));
    }
    let mut contents = Vec::with_capacity(metadata.len() as usize);
    file_options()
        .read(true)
        .open(path)?
        .take(limit + 1)
        .read_to_end(&mut contents)?;
    if contents.len() as u64 > limit {
        return Err(invalid(
            "Installed Shared Media catalog exceeds the allowed size.",
        ));
    }
    Ok(contents)
}

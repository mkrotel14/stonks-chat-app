use super::{io, Module, PathBuf, Status};

mod archive;
mod catalog;
mod download;
mod storage;
#[cfg(test)]
mod tests;

use catalog::{pinned_key, Platform, BASE_REQUIRED};
use download::{Asset, Length, Registry, Source};
use storage::Store;

/// Returns the absolute app-managed path for one of the five public tool names.
/// Never consults `PATH` or accepts an extension, directory, or alias.
pub fn executable(name: &str) -> io::Result<PathBuf> {
    let module = catalog::tool_module(name)?;
    let platform = Platform::current()?;
    let key = pinned_key()?;
    let store = Store::local(false).map_err(|error| {
        if module == Module::Youtube && error.kind() == io::ErrorKind::NotFound {
            io::Error::new(io::ErrorKind::NotFound, BASE_REQUIRED)
        } else {
            missing_module(module, error)
        }
    })?;
    installed_tool(&store, &key, platform, module, name)
}

fn installed_tool(
    store: &Store,
    key: &[u8; 32],
    platform: Platform,
    module: Module,
    name: &str,
) -> io::Result<PathBuf> {
    if module == Module::Youtube {
        store
            .verify_installed(key, platform, Module::Playback)
            .map_err(|error| io::Error::new(error.kind(), format!("{BASE_REQUIRED} {error}")))?;
    }
    let dir = store
        .verify_installed(key, platform, module)
        .map_err(|error| missing_module(module, error))?;
    Ok(dir.join(platform.filename(name)))
}

fn missing_module(module: Module, error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotFound {
        return io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} is not installed or is incomplete.", module.label()),
        );
    }
    error
}

/// Reports usable installed modules without network requests.
pub fn status() -> Status {
    let (Ok(platform), Ok(key)) = (Platform::current(), pinned_key()) else {
        return Status::default();
    };
    let Ok(store) = Store::local(false) else {
        return Status::default();
    };
    installed_status(&store, &key, platform)
}

fn installed_status(store: &Store, key: &[u8; 32], platform: Platform) -> Status {
    let playback = store
        .verify_installed(key, platform, Module::Playback)
        .is_ok();
    let youtube = playback
        && store
            .verify_installed(key, platform, Module::Youtube)
            .is_ok();
    Status { playback, youtube }
}

/// Whether this build has a registry key and supports the current platform.
/// Does not probe the network for release assets.
pub fn downloads_configured() -> bool {
    Platform::current().is_ok() && pinned_key().is_ok()
}

/// Installs a module for this user, without changing the system installation.
pub async fn install(module: Module) -> Result<(), String> {
    let platform = Platform::current().map_err(|error| error.to_string())?;
    let key = pinned_key().map_err(|error| error.to_string())?;
    let store = Store::local(true)
        .map_err(|error| format!("Could not open Shared Media storage: {error}"))?;
    install_from(&store, &Registry::new()?, &key, platform, module).await
}

async fn install_from(
    store: &Store,
    source: &impl Source,
    key: &[u8; 32],
    platform: Platform,
    module: Module,
) -> Result<(), String> {
    let _guard = store.lock().map_err(|error| error.to_string())?;
    if module == Module::Youtube {
        store
            .verify_installed(key, platform, Module::Playback)
            .map_err(|error| format!("{BASE_REQUIRED} {error}"))?;
    }
    if store
        .has_directory(module)
        .map_err(|error| error.to_string())?
    {
        return store
            .verify_installed(key, platform, module)
            .map(|_| ())
            .map_err(|error| {
                format!(
                    "{} is incomplete or untrusted. Uninstall it and try again: {error}",
                    module.label()
                )
            });
    }

    let mut manifest = Vec::new();
    download::copy(
        source,
        Asset::Registry(&platform.catalog_asset(module, "json")),
        Length::AtMost(catalog::MANIFEST_LIMIT),
        &mut manifest,
    )
    .await?;
    let mut signature = Vec::new();
    download::copy(
        source,
        Asset::Registry(&platform.catalog_asset(module, "sig")),
        Length::Exact(catalog::SIGNATURE_SIZE),
        &mut signature,
    )
    .await?;
    let files = catalog::verify(key, platform, module, &manifest, &signature)
        .map_err(|error| error.to_string())?;

    let (stage, ready) = store
        .stage()
        .map_err(|error| format!("Could not stage {}: {error}", module.label()))?;
    let mut archives = archive::Cache::new(stage.path());
    for spec in &files {
        let mut file = storage::create_staged_file(&ready.join(&spec.path))
            .await
            .map_err(|error| format!("Could not stage {}: {error}", spec.path))?;
        let registry_asset = platform.file_asset(&spec.path);
        let actual = match &spec.upstream {
            Some(upstream) => match upstream.member.as_deref() {
                Some(member) => {
                    archives
                        .extract(source, &upstream.asset, member, spec, &mut file)
                        .await?
                }
                None => {
                    let asset = Asset::Upstream(&upstream.asset.url);
                    let actual = download::copy(
                        source,
                        asset,
                        Length::Exact(upstream.asset.size),
                        &mut file,
                    )
                    .await?;
                    if actual.as_ref() != upstream.asset.sha256 {
                        return Err(format!(
                            "SHA-256 verification failed for upstream file {}.",
                            asset.label()
                        ));
                    }
                    actual
                }
            },
            None => {
                download::copy(
                    source,
                    Asset::Registry(&registry_asset),
                    Length::Exact(spec.size),
                    &mut file,
                )
                .await?
            }
        };
        if actual.as_ref() != spec.sha256 {
            return Err(format!("SHA-256 verification failed for {}.", spec.path));
        }
        storage::finish_executable(file)
            .await
            .map_err(|error| format!("Could not finish staging {}: {error}", spec.path))?;
    }
    storage::save_catalog(&ready, &manifest, &signature)
        .map_err(|error| format!("Could not save the {} catalog: {error}", module.label()))?;
    store
        .activate(&ready, module)
        .map_err(|error| format!("Could not activate {}: {error}", module.label()))
}

/// Deactivates and removes a module. Remove YouTube Support before Shared Media.
pub async fn uninstall(module: Module) -> Result<(), String> {
    Platform::current().map_err(|error| error.to_string())?;
    match Store::local(false) {
        Ok(store) => store.uninstall(module),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Could not open Shared Media storage: {error}")),
    }
}

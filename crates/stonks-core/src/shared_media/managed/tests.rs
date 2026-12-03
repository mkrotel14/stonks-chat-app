use std::{collections::HashMap, fs, path::Path, sync::Mutex};

use futures_util::stream;
use ring::{digest, signature::Ed25519KeyPair};
use serde_json::{json, Value};

use super::{
    catalog::{self, Os, TAG},
    download, *,
};

mod upstream;

const LINUX: Platform = Platform {
    os: Os::Linux,
    arch: "x86_64",
};
const WINDOWS: Platform = Platform {
    os: Os::Windows,
    arch: "x86_64",
};
const SEED: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
    0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];
const KEY: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";

fn public_key() -> [u8; 32] {
    catalog::parse_key(Some(KEY)).unwrap()
}

fn sign(manifest: &[u8]) -> Vec<u8> {
    Ed25519KeyPair::from_seed_unchecked(&SEED)
        .unwrap()
        .sign(manifest)
        .as_ref()
        .to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Default)]
struct Fixture {
    assets: HashMap<String, Vec<u8>>,
    requested: Mutex<Vec<String>>,
}

impl Fixture {
    fn add_module(&mut self, platform: Platform, module: Module) -> Value {
        let names: &[&str] = match module {
            Module::Playback => &["stonks-media-helper", "ffmpeg", "ffprobe"],
            Module::Youtube => &["yt-dlp", "deno"],
        };
        let files: Vec<_> = names.iter().map(|name| {
            let path = platform.filename(name);
            let bytes = format!("fixture for {path}").into_bytes();
            let file = json!({ "path": path, "size": bytes.len(), "sha256": hex(digest::digest(&digest::SHA256, &bytes).as_ref()) });
            self.assets.insert(platform.file_asset(&path), bytes);
            file
        }).collect();
        let manifest = json!({ "schema": 1, "tag": TAG, "platform": platform.id(), "module": module.id(), "files": files });
        self.set_manifest(platform, module, &manifest);
        manifest
    }

    fn set_manifest(&mut self, platform: Platform, module: Module, manifest: &Value) {
        let bytes = serde_json::to_vec(manifest).unwrap();
        self.assets
            .insert(platform.catalog_asset(module, "sig"), sign(&bytes));
        self.assets
            .insert(platform.catalog_asset(module, "json"), bytes);
    }
}

impl Source for Fixture {
    async fn stream(
        &self,
        asset: Asset<'_>,
        _length: Length,
    ) -> Result<impl futures_util::Stream<Item = Result<impl AsRef<[u8]>, String>>, String> {
        let asset = asset.label();
        self.requested.lock().unwrap().push(asset.into());
        let bytes = self
            .assets
            .get(asset)
            .ok_or_else(|| format!("Fixture asset missing: {asset}"))?;
        Ok(stream::iter(bytes.chunks(7).map(Ok)))
    }
}

#[test]
fn verifies_signature_before_parsing_and_binds_release_platform_and_module() {
    let mut fixture = Fixture::default();
    fixture.add_module(LINUX, Module::Playback);
    let bytes = &fixture.assets[&LINUX.catalog_asset(Module::Playback, "json")];
    let sig = &fixture.assets[&LINUX.catalog_asset(Module::Playback, "sig")];
    assert!(catalog::verify(&public_key(), LINUX, Module::Playback, bytes, sig).is_ok());
    assert!(catalog::verify(&public_key(), WINDOWS, Module::Playback, bytes, sig).is_err());
    assert!(catalog::verify(&public_key(), LINUX, Module::Youtube, bytes, sig).is_err());
    let mut wrong_key = public_key();
    wrong_key[0] ^= 1;
    assert!(catalog::verify(&wrong_key, LINUX, Module::Playback, bytes, sig).is_err());
    let invalid_json = b"not json";
    let error = |sig: &[u8]| {
        catalog::verify(&public_key(), LINUX, Module::Playback, invalid_json, sig)
            .err()
            .unwrap()
            .to_string()
    };
    assert!(error(sig).contains("signature verification failed"));
    assert!(error(&sign(invalid_json)).contains("Invalid Shared Media manifest"));
}

#[test]
fn rejects_signed_manifests_with_extra_paths_bad_sizes_or_hashes() {
    let mut fixture = Fixture::default();
    let original = fixture.add_module(LINUX, Module::Playback);
    for (field, invalid) in [
        ("path", json!("../stonks-media-helper")),
        ("path", json!("/usr/local/bin/stonks-media-helper")),
        ("path", json!("ffmpeg")),
        ("path", json!("stonks-media-helper.exe")),
        ("size", json!(0)),
        ("size", json!(256_u64 * 1024 * 1024 + 1)),
        ("sha256", json!("invalid")),
        ("asset", json!("https://example.com/asset")),
    ] {
        let mut bad = original.clone();
        bad["files"][0][field] = invalid;
        let manifest = serde_json::to_vec(&bad).unwrap();
        assert!(
            catalog::verify(
                &public_key(),
                LINUX,
                Module::Playback,
                &manifest,
                &sign(&manifest)
            )
            .is_err(),
            "accepted: {bad}"
        );
    }
    for (field, invalid) in [("schema", json!(2)), ("tag", json!("latest"))] {
        let mut bad = original.clone();
        bad[field] = invalid;
        let manifest = serde_json::to_vec(&bad).unwrap();
        assert!(catalog::verify(
            &public_key(),
            LINUX,
            Module::Playback,
            &manifest,
            &sign(&manifest)
        )
        .is_err());
    }
}

#[tokio::test]
#[ignore = "requires the production public key and public module release; downloads upstream tools"]
async fn production_module_install_round_trip() {
    let data = tempfile::tempdir().unwrap();
    let store = Store::at(data.path(), true).unwrap();
    let key = pinned_key().expect("Set STONKS_MEDIA_PUBLIC_KEY_HEX when building the test");
    let platform = Platform::current().unwrap();
    let registry = Registry::new().unwrap();
    assert_eq!(installed_status(&store, &key, platform), Status::default());
    for module in [Module::Playback, Module::Youtube] {
        install_from(&store, &registry, &key, platform, module)
            .await
            .unwrap_or_else(|error| panic!("{}: {error}", module.label()));
    }
    for (module, name, arg) in [
        (
            Module::Playback,
            "stonks-media-helper",
            "--protocol-version",
        ),
        (Module::Playback, "ffmpeg", "-version"),
        (Module::Playback, "ffprobe", "-version"),
        (Module::Youtube, "yt-dlp", "--version"),
        (Module::Youtube, "deno", "--version"),
    ] {
        let path = installed_tool(&store, &key, platform, module, name).unwrap();
        // The install path and file have already been verified by the same
        // code the client uses; also make sure each download actually runs.
        let mut command = tokio::process::Command::new(path);
        #[cfg(target_os = "windows")]
        command.creation_flags(0x08000000);
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            command.kill_on_drop(true).arg(arg).output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(output.status.success(), "Could not run {name}");
        if name == "stonks-media-helper" {
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "1");
        }
    }
    let status = installed_status(&store, &key, platform);
    assert!(status.playback && status.youtube);
    assert!(store.uninstall(Module::Playback).is_err());
    store.uninstall(Module::Youtube).unwrap();
    store.uninstall(Module::Playback).unwrap();
    assert_eq!(installed_status(&store, &key, platform), Status::default());
}

#[tokio::test]
async fn installs_and_removes_app_local_modules_with_correct_names_and_permissions() {
    for platform in [LINUX, WINDOWS] {
        let data = tempfile::tempdir().unwrap();
        let store = Store::at(data.path(), true).unwrap();
        let key = public_key();
        let mut source = Fixture::default();
        source.add_module(platform, Module::Playback);
        source.add_module(platform, Module::Youtube);
        let error = install_from(&store, &source, &key, platform, Module::Youtube)
            .await
            .unwrap_err();
        assert!(error.contains(BASE_REQUIRED));
        assert!(source.requested.lock().unwrap().is_empty());
        assert_eq!(installed_status(&store, &key, platform), Status::default());
        install_from(&store, &source, &key, platform, Module::Playback)
            .await
            .unwrap();
        assert_eq!(
            installed_status(&store, &key, platform),
            Status {
                playback: true,
                youtube: false
            }
        );
        install_from(&store, &source, &key, platform, Module::Youtube)
            .await
            .unwrap();
        install_from(&store, &Fixture::default(), &key, platform, Module::Youtube)
            .await
            .unwrap();
        assert_eq!(
            installed_status(&store, &key, platform),
            Status {
                playback: true,
                youtube: true
            }
        );
        for (module, name) in [(Module::Playback, "ffmpeg"), (Module::Youtube, "yt-dlp")] {
            let tool = installed_tool(&store, &key, platform, module, name).unwrap();
            let filename = platform.filename(name);
            assert_eq!(
                tool,
                data.path()
                    .canonicalize()
                    .unwrap()
                    .join("com.rdxlabs.stonks")
                    .join("shared-media")
                    .join(module.id())
                    .join(&filename)
            );
            assert_eq!(
                fs::read(&tool).unwrap(),
                source.assets[&platform.file_asset(&filename)]
            );
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(&tool).unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
        }
        assert!(store
            .uninstall(Module::Playback)
            .unwrap_err()
            .contains("Uninstall YouTube Support"));
        store.uninstall(Module::Youtube).unwrap();
        store.uninstall(Module::Playback).unwrap();
        store.uninstall(Module::Playback).unwrap();
        assert_eq!(installed_status(&store, &key, platform), Status::default());
    }
}

#[tokio::test]
async fn failed_downloads_and_invalid_catalogs_never_activate_or_leave_staged_files() {
    let data = tempfile::tempdir().unwrap();
    let store = Store::at(data.path(), true).unwrap();
    let key = public_key();
    let module = Module::Playback;
    for failure in [
        "missing manifest",
        "oversized manifest",
        "wrong signature",
        "too long",
        "too short",
        "wrong hash",
    ] {
        let mut source = Fixture::default();
        source.add_module(LINUX, module);
        let catalog = LINUX.catalog_asset(module, "json");
        let last = LINUX.file_asset("ffprobe");
        match failure {
            "missing manifest" => {
                source.assets.remove(&catalog);
            }
            "oversized manifest" => source
                .assets
                .get_mut(&catalog)
                .unwrap()
                .resize(catalog::MANIFEST_LIMIT as usize + 1, 0),
            "wrong signature" => {
                source
                    .assets
                    .get_mut(&LINUX.catalog_asset(module, "sig"))
                    .unwrap()[0] ^= 1
            }
            "too long" => source.assets.get_mut(&last).unwrap().push(b'x'),
            "too short" => {
                source.assets.get_mut(&last).unwrap().pop();
            }
            "wrong hash" => source.assets.get_mut(&last).unwrap()[0] ^= 1,
            _ => unreachable!(),
        }
        let error = install_from(&store, &source, &key, LINUX, module)
            .await
            .unwrap_err();
        let expected = match failure {
            "missing manifest" => "Fixture asset missing",
            "oversized manifest" | "too long" => "exceeds the allowed size",
            "too short" => "Incomplete download",
            "wrong signature" => "signature verification failed",
            _ => "SHA-256 verification failed",
        };
        assert!(error.contains(expected), "{failure}: {error}");
        assert_eq!(
            store
                .module_path(module)
                .parent()
                .unwrap()
                .read_dir()
                .unwrap()
                .count(),
            1,
            "{failure}"
        );
        assert_eq!(installed_status(&store, &key, LINUX), Status::default());
        if matches!(
            failure,
            "missing manifest" | "oversized manifest" | "wrong signature"
        ) {
            assert!(source
                .requested
                .lock()
                .unwrap()
                .iter()
                .all(|name| name.contains("manifest.")));
        }
    }
}

#[test]
fn rejects_unknown_names_and_unconfigured_keys() {
    for name in [
        "",
        "yt-dlp.exe",
        "FFmpeg",
        "bin/ffmpeg",
        "../ffmpeg",
        "ffplay",
        "ffmpeg\0",
    ] {
        assert_eq!(
            executable(name).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    for config in [None, Some(""), Some("wrong"), Some(&"0".repeat(64))] {
        assert!(catalog::parse_key(config)
            .unwrap_err()
            .to_string()
            .contains("not configured"));
    }
    assert!(catalog::parse_key(Some(&KEY.to_uppercase())).is_ok());
    assert!(!storage::valid_data_path(Path::new("relative/data")));
}

#[test]
fn registry_is_fixed_and_redirects_are_scoped_to_https_release_cdn() {
    assert_eq!(catalog::asset_url(&WINDOWS.catalog_asset(Module::Youtube, "json")), "https://github.com/mkrotel14/Stonks-Release/releases/download/shared-media-v1/windows-x86_64-youtube-manifest.json");
    for (url, allowed) in [
        (
            "https://release-assets.githubusercontent.com/object?sig=x",
            true,
        ),
        ("https://objects.githubusercontent.com/object", true),
        ("https://github.com/another-repo", false),
        (
            "https://release-assets.githubusercontent.com.example.com/object",
            false,
        ),
        ("http://release-assets.githubusercontent.com/object", false),
        (
            "https://release-assets.githubusercontent.com:444/object",
            false,
        ),
        (
            "https://user@release-assets.githubusercontent.com/object",
            false,
        ),
    ] {
        assert_eq!(
            download::allowed_redirect(&url.parse().unwrap()),
            allowed,
            "{url}"
        );
    }
}

#[tokio::test]
async fn only_one_writer_and_incomplete_base_disables_addon() {
    let data = tempfile::tempdir().unwrap();
    let store = Store::at(data.path(), true).unwrap();
    let guard = store.lock().unwrap();
    let another_store = Store::at(data.path(), false).unwrap();
    assert_eq!(
        another_store.lock().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(guard);
    let mut source = Fixture::default();
    for module in [Module::Playback, Module::Youtube] {
        source.add_module(LINUX, module);
        install_from(&store, &source, &public_key(), LINUX, module)
            .await
            .unwrap();
    }
    fs::remove_file(store.module_path(Module::Playback).join("ffprobe")).unwrap();
    assert_eq!(
        installed_status(&store, &public_key(), LINUX),
        Status::default()
    );
    assert!(
        installed_tool(&store, &public_key(), LINUX, Module::Youtube, "yt-dlp")
            .unwrap_err()
            .to_string()
            .contains(BASE_REQUIRED)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn refuses_group_writable_data_roots() {
    use std::os::unix::fs::PermissionsExt;

    let data = tempfile::tempdir().unwrap();
    fs::set_permissions(data.path(), fs::Permissions::from_mode(0o770)).unwrap();
    assert!(Store::at(data.path(), true).is_err());
    assert_eq!(data.path().read_dir().unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn refuses_symlinks_in_app_directories_and_installed_tools() {
    use std::os::unix::fs::symlink;

    let data = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let app = data.path().join("com.rdxlabs.stonks");
    symlink(external.path(), &app).unwrap();
    assert!(Store::at(data.path(), true).is_err());
    assert_eq!(external.path().read_dir().unwrap().count(), 0);
    fs::remove_file(app).unwrap();

    let store = Store::at(data.path(), true).unwrap();
    let module = Module::Playback;
    let mut source = Fixture::default();
    source.add_module(LINUX, module);
    install_from(&store, &source, &public_key(), LINUX, module)
        .await
        .unwrap();
    let exe = store.module_path(module).join("ffmpeg");
    let elsewhere = external.path().join("ffmpeg");
    fs::rename(&exe, &elsewhere).unwrap();
    symlink(&elsewhere, exe).unwrap();
    assert!(!installed_status(&store, &public_key(), LINUX).playback);
    store.uninstall(module).unwrap();
    assert!(elsewhere.is_file());
}

#[test]
fn public_futures_are_send() {
    fn assert_send(_: impl Send) {}
    assert_send(install(Module::Playback));
    assert_send(uninstall(Module::Playback));
}

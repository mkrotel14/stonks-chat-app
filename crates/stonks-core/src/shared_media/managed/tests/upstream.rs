use super::*;

const TAG_FF: &str = "autobuild-2026-12-03-12-48";
const FF_REPO: &str = "FFmpeg-Builds/FFmpeg-Builds";
const YT_REPO: &str = "yt-dlp/yt-dlp";
const DENO_REPO: &str = "denoland/deno";
// Only inert text payloads with the exact release member names, plus an unused README.
const TAR_XZ: &[u8] = include_bytes!("fixture.tar.xz");
const ZIP: &[u8] = include_bytes!("fixture.zip");

fn url(repo: &str, tag: &str, asset: &str) -> String {
    format!("https://github.com/{repo}/releases/download/{tag}/{asset}")
}

fn upstream(url: &str, bytes: &[u8], member: Option<&str>) -> Value {
    let mut spec = json!({
        "url": url,
        "size": bytes.len(),
        "sha256": hex(digest::digest(&digest::SHA256, bytes).as_ref()),
    });
    if let Some(member) = member {
        spec["member"] = json!(member);
    }
    spec
}

fn playback(source: &mut Fixture, platform: Platform) -> (Value, String) {
    let mut manifest = source.add_module(platform, Module::Playback);
    let (root, suffix, data) = match platform.os {
        Os::Linux => ("ffmpeg-n8.1.4-linux64-lgpl-8.1", ".tar.xz", TAR_XZ),
        Os::Windows => ("ffmpeg-n8.1.4-win64-lgpl-8.1", ".zip", ZIP),
    };
    let url = url(FF_REPO, TAG_FF, &format!("{root}{suffix}"));
    for (index, name) in [(1, "ffmpeg"), (2, "ffprobe")] {
        let path = platform.filename(name);
        let member = format!("{root}/bin/{path}");
        manifest["files"][index]["upstream"] = upstream(&url, data, Some(&member));
        source.assets.remove(&platform.file_asset(&path)).unwrap();
    }
    source.assets.insert(url.clone(), data.into());
    source.set_manifest(platform, Module::Playback, &manifest);
    (manifest, url)
}

fn youtube(source: &mut Fixture, platform: Platform) -> (Value, String, String) {
    let mut manifest = source.add_module(platform, Module::Youtube);
    let (yt_asset, deno_asset) = match platform.os {
        Os::Linux => ("yt-dlp_linux", "deno-x86_64-unknown-linux-gnu.zip"),
        Os::Windows => ("yt-dlp.exe", "deno-x86_64-pc-windows-msvc.zip"),
    };
    let yt = url(YT_REPO, "2026.11.23", yt_asset);
    let deno = url(DENO_REPO, "v2.9.8", deno_asset);
    let yt_data = source
        .assets
        .remove(&platform.file_asset(&platform.filename("yt-dlp")))
        .unwrap();
    manifest["files"][0]["upstream"] = upstream(&yt, &yt_data, None);
    manifest["files"][1]["upstream"] = upstream(&deno, ZIP, Some(&platform.filename("deno")));
    source
        .assets
        .remove(&platform.file_asset(&platform.filename("deno")))
        .unwrap();
    source.assets.insert(yt.clone(), yt_data);
    source.assets.insert(deno.clone(), ZIP.into());
    source.set_manifest(platform, Module::Youtube, &manifest);
    (manifest, yt, deno)
}

fn verify(platform: Platform, module: Module, manifest: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(manifest).unwrap();
    catalog::verify(&public_key(), platform, module, &bytes, &sign(&bytes)).map(|_| ())
}

#[test]
fn signed_upstream_sources_are_bound_to_release_tool_asset_and_exact_member() {
    let mut source = Fixture::default();
    let (playback, ff) = playback(&mut source, LINUX);
    let (youtube, yt, deno) = youtube(&mut source, LINUX);
    verify(LINUX, Module::Playback, &playback).unwrap();
    verify(LINUX, Module::Youtube, &youtube).unwrap();

    // The retained upstream month-end build is a git-describe snapshot.
    let mut month_end = playback.clone();
    for (index, name) in [(1, "ffmpeg"), (2, "ffprobe")] {
        let root = "ffmpeg-n8.1.3-1018-g945159fc5b-linux64-lgpl-8.1";
        month_end["files"][index]["upstream"]["url"] = json!(url(
            FF_REPO,
            "autobuild-2026-11-30-12-45",
            &format!("{root}.tar.xz"),
        ));
        month_end["files"][index]["upstream"]["member"] = json!(format!("{root}/bin/{name}"));
    }
    verify(LINUX, Module::Playback, &month_end).unwrap();

    for bad in [
        ff.replace("https:", "http:"),
        ff.replace("github.com", "github.com.evil.example"),
        ff.replace("github.com", "github.com:443"),
        ff.replace("github.com", "someone@github.com"),
        ff.replace("github.com", "release-assets.githubusercontent.com"),
        ff.replace(FF_REPO, "BtbN/FFmpeg-Builds"),
        ff.replace(FF_REPO, "ffmpeg-builds/FFmpeg-Builds"),
        ff.replace(TAG_FF, "latest"),
        ff.replace(TAG_FF, "../download"),
        ff.replace(TAG_FF, "autobuild-2026-12-03-12-%34%38"),
        ff.replace("releases/download", "releases/latest/download"),
        ff.replace("releases/download", "releases\\download"),
        ff.replace("ffmpeg-n", "../ffmpeg-n"),
        ff.replace("linux64", "win64"),
        ff.replace("lgpl", "gpl"),
        format!("{ff}?download=1"),
        format!("{ff}#asset"),
        format!("{ff}\n"),
        yt.clone(),
    ] {
        let mut manifest = playback.clone();
        manifest["files"][1]["upstream"]["url"] = json!(bad);
        assert!(verify(LINUX, Module::Playback, &manifest).is_err(), "{bad}");
    }
    for bad in [
        json!(null),
        json!("../ffmpeg"),
        json!("--checkpoint-action=echo"),
        json!("ffmpeg-n8.1.4-linux64-lgpl-8.1/bin/*"),
        playback["files"][2]["upstream"]["member"].clone(),
    ] {
        let mut manifest = playback.clone();
        manifest["files"][1]["upstream"]["member"] = bad.clone();
        assert!(verify(LINUX, Module::Playback, &manifest).is_err(), "{bad}");
    }
    let mut helper = playback.clone();
    helper["files"][0]["upstream"] = helper["files"][1]["upstream"].clone();
    assert!(verify(LINUX, Module::Playback, &helper).is_err());

    for (index, field, invalid) in [
        (0, "url", json!(yt.replace("2026.11.23", "latest"))),
        (0, "url", json!(yt.replace("yt-dlp_linux", "yt-dlp.exe"))),
        (0, "url", json!(deno)),
        (0, "member", json!("yt-dlp")),
        (0, "size", json!(1)),
        (0, "sha256", json!("1".repeat(64))),
        (1, "url", json!(deno.replace("v2.9.8", "canary"))),
        (1, "url", json!(deno.replace("x86_64", "aarch64"))),
        (1, "member", json!("deno.exe")),
        (1, "member", json!("./deno")),
        (1, "size", json!(0)),
        (1, "size", json!(256 * 1024 * 1024 + 1)),
        (1, "sha256", json!("not a hash")),
        (1, "mirror", json!(deno)),
    ] {
        let mut manifest = youtube.clone();
        manifest["files"][index]["upstream"][field] = invalid.clone();
        assert!(
            verify(LINUX, Module::Youtube, &manifest).is_err(),
            "{field}: {invalid}"
        );
    }
    let arm64 = Platform {
        arch: "aarch64",
        ..LINUX
    };
    let mut arm_manifest = playback;
    arm_manifest["platform"] = json!(arm64.id());
    assert!(verify(arm64, Module::Playback, &arm_manifest).is_err());
}

#[tokio::test]
async fn mixed_install_extracts_only_the_pinned_members_and_downloads_ffmpeg_once() {
    for platform in [LINUX, WINDOWS] {
        let data = tempfile::tempdir().unwrap();
        let store = Store::at(data.path(), true).unwrap();
        let mut source = Fixture::default();
        let (_, ff) = playback(&mut source, platform);
        let (_, yt, deno) = youtube(&mut source, platform);
        for module in [Module::Playback, Module::Youtube] {
            install_from(&store, &source, &public_key(), platform, module)
                .await
                .unwrap();
            let dir = store.module_path(module);
            let tools: &[&str] = match module {
                Module::Playback => &["stonks-media-helper", "ffmpeg", "ffprobe"],
                Module::Youtube => &["yt-dlp", "deno"],
            };
            for name in tools {
                let path = platform.filename(name);
                assert_eq!(
                    fs::read(dir.join(&path)).unwrap(),
                    format!("fixture for {path}").as_bytes()
                );
            }
            assert_eq!(dir.read_dir().unwrap().count(), tools.len() + 2);
        }
        assert_eq!(
            store
                .module_path(Module::Playback)
                .parent()
                .unwrap()
                .read_dir()
                .unwrap()
                .count(),
            3
        );
        let requests = source.requested.lock().unwrap();
        assert_eq!(
            *requests,
            [
                platform.catalog_asset(Module::Playback, "json"),
                platform.catalog_asset(Module::Playback, "sig"),
                platform.file_asset(&platform.filename("stonks-media-helper")),
                ff,
                platform.catalog_asset(Module::Youtube, "json"),
                platform.catalog_asset(Module::Youtube, "sig"),
                yt,
                deno,
            ]
        );
    }
}

#[tokio::test]
async fn bad_archive_or_decoded_bytes_are_never_activated() {
    let platform = LINUX;
    let module = Module::Playback;
    for (damage, expected) in [
        (
            "archive hash",
            "SHA-256 verification failed for upstream archive",
        ),
        ("archive too short", "Incomplete download"),
        ("archive too long", "exceeds the allowed size"),
        ("verified non-archive", "Could not extract"),
        ("trusted file absent", "Could not extract"),
        (
            "different archive pin",
            "SHA-256 verification failed for upstream archive",
        ),
        ("decoded too short", "shorter than expected"),
        ("decoded too long", "exceeds the allowed size"),
        ("decoded hash", "SHA-256 verification failed for ffprobe"),
        ("untrusted URL", "Invalid Shared Media upstream source"),
    ] {
        let data = tempfile::tempdir().unwrap();
        let store = Store::at(data.path(), true).unwrap();
        let mut source = Fixture::default();
        let (mut manifest, ff) = playback(&mut source, platform);
        let bytes = source.assets.get_mut(&ff).unwrap();
        let decoded_size = "fixture for ffprobe".len();
        match damage {
            "archive hash" => bytes[0] ^= 1,
            "archive too short" => {
                bytes.pop();
            }
            "archive too long" => bytes.push(0),
            "verified non-archive" => {
                *bytes = b"not an archive".to_vec();
                let member = manifest["files"][1]["upstream"]["member"].as_str();
                manifest["files"][1]["upstream"] = upstream(&ff, bytes, member);
            }
            "trusted file absent" => {
                let pin = &mut manifest["files"][2]["upstream"];
                let other_url = ff.replace("n8.1.4", "n8.1.5");
                pin["url"] = json!(other_url);
                pin["member"] = json!("ffmpeg-n8.1.5-linux64-lgpl-8.1/bin/ffprobe");
                source.assets.insert(other_url, TAR_XZ.into());
            }
            "different archive pin" => {
                manifest["files"][2]["upstream"]["sha256"] = json!("0".repeat(64));
            }
            "decoded too short" => manifest["files"][2]["size"] = json!(decoded_size + 1),
            "decoded too long" => manifest["files"][2]["size"] = json!(decoded_size - 1),
            "decoded hash" => manifest["files"][2]["sha256"] = json!("0".repeat(64)),
            "untrusted URL" => {
                manifest["files"][2]["upstream"]["url"] = json!("https://example.com/ffmpeg")
            }
            _ => unreachable!(),
        }
        source.set_manifest(platform, module, &manifest);
        let error = install_from(&store, &source, &public_key(), platform, module)
            .await
            .unwrap_err();
        assert!(error.contains(expected), "{damage}: {error}");
        assert!(!store.has_directory(module).unwrap());
        assert_eq!(
            store
                .module_path(module)
                .parent()
                .unwrap()
                .read_dir()
                .unwrap()
                .count(),
            1
        );
        if damage == "untrusted URL" {
            assert_eq!(source.requested.lock().unwrap().len(), 2);
        } else if damage == "different archive pin" {
            assert_eq!(
                source
                    .requested
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|url| *url == &ff)
                    .count(),
                2
            );
        }
    }
}

#[tokio::test]
async fn damaged_raw_upstream_is_not_activated() {
    let data = tempfile::tempdir().unwrap();
    let store = Store::at(data.path(), true).unwrap();
    let mut source = Fixture::default();
    source.add_module(LINUX, Module::Playback);
    let (_, raw, archive) = youtube(&mut source, LINUX);
    install_from(&store, &source, &public_key(), LINUX, Module::Playback)
        .await
        .unwrap();
    source.assets.get_mut(&raw).unwrap()[0] ^= 1;
    let error = install_from(&store, &source, &public_key(), LINUX, Module::Youtube)
        .await
        .unwrap_err();
    assert!(error.contains("SHA-256 verification failed for upstream file"));
    assert!(!source.requested.lock().unwrap().contains(&archive));
    assert!(!store.has_directory(Module::Youtube).unwrap());
    assert!(store.has_directory(Module::Playback).unwrap());
}

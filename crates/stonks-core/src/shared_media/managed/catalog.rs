use std::io;

use reqwest::Url;
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::Deserialize;

use super::Module;

pub(super) const TAG: &str = "shared-media-v1";
const REGISTRY: &str = "https://github.com/mkrotel14/Stonks-Release/releases/download/";
pub(super) const MANIFEST_LIMIT: u64 = 16 * 1024;
pub(super) const SIGNATURE_SIZE: u64 = 64;
const FILE_LIMIT: u64 = 256 * 1024 * 1024;
pub(super) const BASE_REQUIRED: &str =
    "Install Shared Media before installing or using YouTube Support.";

const PLAYBACK: &[&str] = &["stonks-media-helper", "ffmpeg", "ffprobe"];
const YOUTUBE: &[&str] = &["yt-dlp", "deno"];

pub(super) fn tool_module(name: &str) -> io::Result<Module> {
    if PLAYBACK.contains(&name) {
        Ok(Module::Playback)
    } else if YOUTUBE.contains(&name) {
        Ok(Module::Youtube)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unknown Shared Media executable.",
        ))
    }
}

impl Module {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Playback => "playback",
            Self::Youtube => "youtube",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Playback => "Shared Media",
            Self::Youtube => "YouTube Support",
        }
    }

    fn tools(self) -> &'static [&'static str] {
        match self {
            Self::Playback => PLAYBACK,
            Self::Youtube => YOUTUBE,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Os {
    Linux,
    Windows,
}

#[derive(Clone, Copy)]
pub(super) struct Platform {
    pub(super) os: Os,
    pub(super) arch: &'static str,
}

impl Platform {
    pub(super) fn current() -> io::Result<Self> {
        let arch = std::env::consts::ARCH;
        if !matches!(arch, "x86_64" | "aarch64") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Shared Media is not supported on this architecture.",
            ));
        }
        let os = if cfg!(target_os = "windows") {
            Os::Windows
        } else {
            Os::Linux
        };
        Ok(Self { os, arch })
    }

    pub(super) fn id(self) -> String {
        let os = match self.os {
            Os::Linux => "linux",
            Os::Windows => "windows",
        };
        format!("{os}-{}", self.arch)
    }

    pub(super) fn filename(self, tool: &str) -> String {
        match self.os {
            Os::Linux => tool.to_owned(),
            Os::Windows => format!("{tool}.exe"),
        }
    }

    pub(super) fn catalog_asset(self, module: Module, suffix: &str) -> String {
        format!("{}-{}-manifest.{suffix}", self.id(), module.id())
    }

    pub(super) fn file_asset(self, path: &str) -> String {
        format!("{}-{path}", self.id())
    }
}

pub(super) fn asset_url(asset: &str) -> String {
    format!("{REGISTRY}{TAG}/{asset}")
}

pub(super) fn pinned_key() -> io::Result<[u8; 32]> {
    parse_key(option_env!("STONKS_MEDIA_PUBLIC_KEY_HEX"))
}

pub(super) fn parse_key(config: Option<&str>) -> io::Result<[u8; 32]> {
    match config {
        None | Some("") => Err(io::Error::new(io::ErrorKind::NotFound, "Shared Media downloads are not configured in this build (missing STONKS_MEDIA_PUBLIC_KEY_HEX).")),
        Some(value) => decode_hex(value).filter(|key| *key != [0; 32]).ok_or_else(|| {
            invalid("Shared Media downloads are not configured in this build (STONKS_MEDIA_PUBLIC_KEY_HEX must be a 32-byte Ed25519 public key in hex).")
        }),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    tag: String,
    platform: String,
    module: String,
    files: Vec<ManifestFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    path: String,
    size: u64,
    sha256: String,
    upstream: Option<ManifestUpstream>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestUpstream {
    url: String,
    size: u64,
    sha256: String,
    member: Option<String>,
}

pub(super) struct FileSpec {
    pub(super) path: String,
    pub(super) size: u64,
    pub(super) sha256: [u8; 32],
    pub(super) upstream: Option<Upstream>,
}

pub(super) struct Upstream {
    pub(super) asset: UpstreamAsset,
    pub(super) member: Option<String>,
}

#[derive(PartialEq, Eq, Hash)]
pub(super) struct UpstreamAsset {
    pub(super) url: Url,
    pub(super) size: u64,
    pub(super) sha256: [u8; 32],
}

pub(super) fn verify(
    key: &[u8; 32],
    platform: Platform,
    module: Module,
    manifest: &[u8],
    signature: &[u8],
) -> io::Result<Vec<FileSpec>> {
    if manifest.len() as u64 > MANIFEST_LIMIT || signature.len() as u64 != SIGNATURE_SIZE {
        return Err(invalid(
            "Shared Media manifest or signature has an invalid length.",
        ));
    }
    UnparsedPublicKey::new(&ED25519, key)
        .verify(manifest, signature)
        .map_err(|_| invalid("Shared Media catalog signature verification failed."))?;

    let manifest: Manifest = serde_json::from_slice(manifest)
        .map_err(|error| invalid(format!("Invalid Shared Media manifest: {error}")))?;
    if manifest.schema != 1
        || manifest.tag != TAG
        || manifest.platform != platform.id()
        || manifest.module != module.id()
    {
        return Err(invalid(
            "Shared Media manifest does not match this release, platform, or module.",
        ));
    }
    let tools = module.tools();
    if manifest.files.len() != tools.len() {
        return Err(invalid(
            "Shared Media manifest has an unexpected file list.",
        ));
    }
    // Resolve the allowlist to literal local filenames; never join arbitrary manifest paths.
    tools
        .iter()
        .map(|tool| {
            let path = platform.filename(tool);
            let mut matches = manifest.files.iter().filter(|file| file.path == path);
            let file = matches
                .next()
                .filter(|_| matches.next().is_none())
                .ok_or_else(|| {
                    invalid(format!(
                        "Shared Media manifest must list {path} exactly once."
                    ))
                })?;
            if !(1..=FILE_LIMIT).contains(&file.size) {
                return Err(invalid(format!(
                    "Shared Media manifest has an invalid size for {path}."
                )));
            }
            let sha256 = decode_hex(&file.sha256).ok_or_else(|| {
                invalid(format!(
                    "Shared Media manifest has an invalid SHA-256 for {path}."
                ))
            })?;
            let upstream = file
                .upstream
                .as_ref()
                .map(|upstream| {
                    verify_upstream(platform, tool, &path, file.size, sha256, upstream).ok_or_else(
                        || invalid(format!("Invalid Shared Media upstream source for {path}.")),
                    )
                })
                .transpose()?;
            Ok(FileSpec {
                path,
                size: file.size,
                sha256,
                upstream,
            })
        })
        .collect()
}

fn verify_upstream(
    platform: Platform,
    tool: &str,
    path: &str,
    final_size: u64,
    final_sha256: [u8; 32],
    upstream: &ManifestUpstream,
) -> Option<Upstream> {
    if platform.arch != "x86_64" || !(1..=FILE_LIMIT).contains(&upstream.size) {
        return None;
    }
    let sha256 = decode_hex(&upstream.sha256)?;
    let prefix = match tool {
        "ffmpeg" | "ffprobe" => "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/",
        "yt-dlp" => "https://github.com/yt-dlp/yt-dlp/releases/download/",
        "deno" => "https://github.com/denoland/deno/releases/download/",
        _ => return None,
    };
    // Check the literal spelling before URL parsing can normalize separators or dot segments.
    let (tag, asset) = upstream.url.strip_prefix(prefix)?.split_once('/')?;
    let member = upstream.member.as_deref();
    match tool {
        "ffmpeg" | "ffprobe" => {
            let date = tag.strip_prefix("autobuild-")?;
            if !fixed_digits(date, '-', &[4, 2, 2, 2, 2]) {
                return None;
            }
            let (suffix, build) = match platform.os {
                Os::Linux => (".tar.xz", "-linux64-lgpl-"),
                Os::Windows => (".zip", "-win64-lgpl-"),
            };
            let root = asset.strip_suffix(suffix)?;
            let (version, series) = root.strip_prefix("ffmpeg-n")?.split_once(build)?;
            if !ffmpeg_version(version)
                || !numeric_version(series, 2)
                || member != Some(format!("{root}/bin/{path}").as_str())
            {
                return None;
            }
        }
        "yt-dlp" => {
            let expected = match platform.os {
                Os::Linux => "yt-dlp_linux",
                Os::Windows => "yt-dlp.exe",
            };
            if !fixed_digits(tag, '.', &[4, 2, 2])
                || asset != expected
                || member.is_some()
                || upstream.size != final_size
                || sha256 != final_sha256
            {
                return None;
            }
        }
        "deno" => {
            let expected = match platform.os {
                Os::Linux => "deno-x86_64-unknown-linux-gnu.zip",
                Os::Windows => "deno-x86_64-pc-windows-msvc.zip",
            };
            if !numeric_version(tag.strip_prefix('v')?, 3)
                || asset != expected
                || member != Some(path)
            {
                return None;
            }
        }
        _ => return None,
    }
    Some(Upstream {
        asset: UpstreamAsset {
            url: Url::parse(&upstream.url).ok()?,
            size: upstream.size,
            sha256,
        },
        member: upstream.member.clone(),
    })
}

fn fixed_digits(value: &str, separator: char, widths: &[usize]) -> bool {
    let mut parts = value.split(separator);
    widths.iter().all(|&width| {
        parts.next().is_some_and(|part| {
            part.len() == width && part.bytes().all(|byte| byte.is_ascii_digit())
        })
    }) && parts.next().is_none()
}

fn ffmpeg_version(value: &str) -> bool {
    let Some((base, snapshot)) = value.split_once('-') else {
        return numeric_version(value, 3);
    };
    // Month-end builds may use git-describe's version-distance-gSHA form.
    let Some((distance, revision)) = snapshot.split_once("-g") else {
        return false;
    };
    numeric_version(base, 3)
        && numeric_version(distance, 1)
        && (7..=40).contains(&revision.len())
        && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn numeric_version(value: &str, count: usize) -> bool {
    let mut parts = value.split('.');
    (0..count).all(|_| {
        parts.next().is_some_and(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit())
        })
    }) && parts.next().is_none()
}

fn decode_hex<const N: usize>(value: &str) -> Option<[u8; N]> {
    if value.len() != N * 2 {
        return None;
    }
    let mut decoded = [0; N];
    for (byte, pair) in decoded.iter_mut().zip(value.as_bytes().chunks_exact(2)) {
        *byte = (char::from(pair[0]).to_digit(16)? as u8) << 4
            | (char::from(pair[1]).to_digit(16)? as u8);
    }
    Some(decoded)
}

pub(super) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

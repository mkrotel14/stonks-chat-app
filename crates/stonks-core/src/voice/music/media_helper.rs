//! Private, versioned IPC to the installed media planner/metadata normalizer.
use serde::de::DeserializeOwned;
use std::{
    io,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

pub(in crate::voice::music) const PLAYBACK_UNAVAILABLE: &str =
    "Shared playback requires the optional Stonks media tools.";
pub(in crate::voice::music) const YOUTUBE_UNAVAILABLE: &str =
    "YouTube playback and playlist imports require the optional Stonks YouTube tools.";
pub(in crate::voice::music) const MAX_EXTRACTOR_BYTES: usize = 16 * 1024 * 1024;
const MAX_PLAN_BYTES: usize = 128 * 1024;
const MAX_METADATA_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BYTES: usize = 8 * 1024;
const IPC_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub(in crate::voice::music) struct Helper(PathBuf);

impl Helper {
    pub(in crate::voice::music) async fn connect() -> io::Result<Self> {
        Self::connect_at(executable("stonks-media-helper")?).await
    }

    async fn connect_at(path: PathBuf) -> io::Result<Self> {
        let helper = Self(path);
        let version = helper.request(&["--protocol-version"], None, 16).await?;
        if String::from_utf8_lossy(&version).trim() != "1" {
            return Err(io::Error::other("Unsupported media helper protocol"));
        }
        Ok(helper)
    }

    pub(in crate::voice::music) async fn plan(&self, args: &[&str]) -> io::Result<Vec<String>> {
        let bytes = self.request(args, None, MAX_PLAN_BYTES).await?;
        serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid media helper plan"))
    }

    pub(in crate::voice::music) async fn parse<T: DeserializeOwned>(
        &self,
        args: &[&str],
        input: &[u8],
        fallback: &'static str,
        allowed_errors: &[&'static str],
    ) -> Result<T, &'static str> {
        if input.len() > MAX_EXTRACTOR_BYTES {
            return Err(fallback);
        }
        let output = self
            .run(args, Some(input), MAX_METADATA_BYTES)
            .await
            .map_err(|_| fallback)?;
        if !output.status.success() {
            // The parser has fixed error messages in protocol 1. Match exact
            // known messages and return our own copy; never forward stderr.
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(allowed_errors
                .iter()
                .copied()
                .find(|error| *error == stderr.trim())
                .unwrap_or(fallback));
        }
        serde_json::from_slice(&output.stdout).map_err(|_| fallback)
    }

    async fn request(
        &self,
        args: &[&str],
        input: Option<&[u8]>,
        limit: usize,
    ) -> io::Result<Vec<u8>> {
        let output = self.run(args, input, limit).await?;
        if !output.status.success() {
            return Err(io::Error::other(
                "Media helper did not complete the request",
            ));
        }
        Ok(output.stdout)
    }

    async fn run(&self, args: &[&str], input: Option<&[u8]>, limit: usize) -> io::Result<Output> {
        let mut command = process(&self.0);
        command.args(args);
        if input.is_some() {
            command.stderr(Stdio::piped());
        }
        timeout(IPC_TIMEOUT, capture(command, input, limit))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Media helper timed out"))?
    }
}

pub(in crate::voice::music) fn local_arg(local: bool) -> &'static str {
    if local {
        "1"
    } else {
        "0"
    }
}

pub(in crate::voice::music) fn executable(name: &str) -> io::Result<PathBuf> {
    // Opt-in tests can run local fixtures with explicit tools, without a
    // signed production installation or an ambient PATH lookup.
    #[cfg(test)]
    if let Some(dir) = std::env::var_os("STONKS_TEST_MEDIA_DIR") {
        let path = PathBuf::from(dir).join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        return if path.is_absolute() && path.is_file() {
            Ok(path)
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Missing test media executable",
            ))
        };
    }
    crate::shared_media::executable(name)
}

pub(in crate::voice::music) fn process(path: &Path) -> Command {
    let mut command = Command::new(path);
    #[cfg(target_os = "windows")]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

/// Capture bounded stdout, and only a bounded prefix of stderr if the caller
/// opted into a pipe for fixed-message error classification. Dropping this
/// future (including on a timeout or size violation) drops the child.
pub(in crate::voice::music) async fn capture(
    mut command: Command,
    input: Option<&[u8]>,
    stdout_limit: usize,
) -> io::Result<Output> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn()?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take();
    let write = async {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            stdin.write_all(input).await?;
        }
        Ok(())
    };
    let read = async {
        let mut bytes = Vec::new();
        stdout
            .take(stdout_limit as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > stdout_limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Media output exceeds the IPC limit",
            ));
        }
        Ok(bytes)
    };
    let read_stderr = async {
        Ok(match stderr {
            Some(stderr) => read_error_prefix(stderr).await,
            None => Vec::new(),
        })
    };
    let ((), stdout, stderr, status) = tokio::try_join!(write, read, read_stderr, child.wait())?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::voice::music) enum ToolFailure {
    AccessDenied,
    Unavailable,
    TimedOut,
    NoFormat,
    UnsupportedCodec,
    Other,
}

impl ToolFailure {
    pub(in crate::voice::music) fn classify(stderr: &[u8]) -> Self {
        let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
        let has = |patterns: &[&str]| patterns.iter().any(|pattern| text.contains(pattern));
        if has(&[
            "403 forbidden",
            "401 unauthorized",
            "server returned 403",
            "server returned 401",
            "http error 403",
            "http error 401",
            "sign in to confirm",
        ]) {
            Self::AccessDenied
        } else if has(&[
            "404 not found",
            "server returned 404",
            "http error 404",
            "video unavailable",
        ]) {
            Self::Unavailable
        } else if has(&["timed out", "timeout"]) {
            Self::TimedOut
        } else if has(&[
            "matches no streams",
            "does not contain any stream",
            "requested format is not available",
            "no video formats found",
        ]) {
            Self::NoFormat
        } else if text.contains("decoder") && text.contains("not found") {
            Self::UnsupportedCodec
        } else {
            Self::Other
        }
    }

    pub(in crate::voice::music) fn audio_message(self) -> &'static str {
        match self {
            Self::AccessDenied => "The source server refused access to the audio stream.",
            Self::Unavailable => "The audio stream is no longer available on the source server.",
            Self::TimedOut => "The audio stream timed out while loading.",
            Self::NoFormat => "This source does not contain a playable audio track.",
            Self::UnsupportedCodec => "The installed FFmpeg cannot decode this audio format.",
            Self::Other => "Could not decode this audio stream. Try another URL or file.",
        }
    }
}

pub(in crate::voice::music) async fn read_error_prefix(
    mut input: impl AsyncRead + Unpin,
) -> Vec<u8> {
    let mut prefix = Vec::new();
    let mut chunk = [0; 1024];
    while let Ok(n @ 1..) = input.read(&mut chunk).await {
        prefix.extend_from_slice(&chunk[..n.min(MAX_ERROR_BYTES - prefix.len())]);
    }
    prefix
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn helper_fixture(body: &str) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("helper");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        directory
    }

    #[tokio::test]
    async fn versioned_ipc_validates_and_decodes_json() {
        let fixture = helper_fixture(
            r#"case "$1" in
                --protocol-version) printf '1\n';;
                plan-music) printf '["-i","some path"]';;
                parse-youtube) exec /bin/cat;;
                known) printf 'Known failure\n' >&2; exit 1;;
                *) printf 'secret stderr\n' >&2; exit 1;;
            esac"#,
        );
        let helper = Helper::connect_at(fixture.path().join("helper"))
            .await
            .unwrap();
        assert_eq!(
            helper.plan(&["plan-music"]).await.unwrap(),
            ["-i", "some path"]
        );
        let parsed: String = helper
            .parse(&["parse-youtube"], br#""signed URL""#, "fallback", &[])
            .await
            .unwrap();
        assert_eq!(parsed, "signed URL");
        let error = helper.plan(&["fail"]).await.unwrap_err();
        assert!(!error.to_string().contains("secret"));
        for (command, expected) in [("known", "Known failure"), ("fail", "fallback")] {
            assert_eq!(
                helper
                    .parse::<String>(&[command], b"", "fallback", &["Known failure"])
                    .await,
                Err(expected)
            );
        }
        assert_eq!(
            helper
                .request(&["plan-music"], None, 2)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn diagnostic_categories_do_not_echo_tool_output() {
        let secret = b"[https] HTTP error 403 Forbidden: https://example.test/stream?token=private";
        let category = ToolFailure::classify(secret);
        assert_eq!(category, ToolFailure::AccessDenied);
        assert!(!category.audio_message().contains("private"));
        assert_eq!(
            ToolFailure::classify(b"Output file does not contain any stream"),
            ToolFailure::NoFormat
        );
        assert_eq!(
            ToolFailure::classify(b"unrecognized private detail"),
            ToolFailure::Other
        );
    }

    #[tokio::test]
    async fn rejects_an_incompatible_protocol() {
        let fixture = helper_fixture("printf '2\\n'");
        assert!(Helper::connect_at(fixture.path().join("helper"))
            .await
            .is_err());
    }
}

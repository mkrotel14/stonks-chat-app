# Shared Media release contract (schema 1)

The native client downloads signed catalogs and the Stonks helper from the
**public** prerelease at
`https://github.com/mkrotel14/Stonks-Release/releases/download/shared-media-v1/`.
It downloads third-party tools directly from pinned releases in their allowed
upstream GitHub repositories. There is no `latest` lookup, client token,
catalog override, or `PATH` fallback.

Build the app with `STONKS_MEDIA_PUBLIC_KEY_HEX` set to the 64 hex characters of
an Ed25519 **raw 32-byte public key** (not PEM/DER or the private key). Keep the
private signing key out of the app and the release assets. An unset or malformed
key disables downloads and use of installed modules; an unavailable release
catalog fails the install without activating anything. `downloads_configured()`
checks the build configuration only, not whether the prerelease is published.
A key rotation needs a rebuilt client; installations signed by the old key must
be uninstalled and reinstalled to be usable by the new-key client.

## Asset names and contents

Publish a catalog for each available module on `linux-x86_64` and
`windows-x86_64`. No arm64 catalog is currently provisioned: an install on
`linux-aarch64` or `windows-aarch64` reports the missing platform catalog, and
it never falls back to x86_64.

- `<platform>-<module>-manifest.json`: UTF-8 JSON, at most 16 KiB.
- `<platform>-<module>-manifest.sig`: **64 raw signature bytes** from signing
  the exact JSON bytes with standard Ed25519. Do not hex/base64 encode the
  signature, change the JSON after signing, or sign a digest instead of the
  JSON.
- `<platform>-<path>`: exact standalone bytes of `stonks-media-helper` (with
  `.exe` for Windows). Do not upload third-party executables or their archives
  to the Stonks release. A file entry without `upstream` uses the original
  schema 1 registry lookup; production catalogs omit it only for the helper.

| `module` | Required file basenames |
| --- | --- |
| `playback` (Shared Media) | `stonks-media-helper`, `ffmpeg`, `ffprobe` |
| `youtube` (YouTube Support) | `yt-dlp`, `deno` |

Example layout (replace the illustrative sizes and hashes with values from the
pinned assets and installed executables):

```json
{
  "schema": 1,
  "tag": "shared-media-v1",
  "platform": "windows-x86_64",
  "module": "youtube",
  "files": [
    {
      "path": "yt-dlp.exe",
      "size": 10,
      "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "upstream": {
        "url": "https://github.com/yt-dlp/yt-dlp/releases/download/2026.11.23/yt-dlp.exe",
        "size": 10,
        "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
      }
    },
    {
      "path": "deno.exe",
      "size": 20,
      "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      "upstream": {
        "url": "https://github.com/denoland/deno/releases/download/v2.9.8/deno-x86_64-pc-windows-msvc.zip",
        "size": 30,
        "sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        "member": "deno.exe"
      }
    }
  ]
}
```

Each required filename must appear exactly once, with its exact case and no
separators. No extra paths or JSON fields are accepted. Both source and installed
file sizes must be in `1..=268435456` bytes; SHA-256 is 64 hex characters. A raw
asset omits `member` (or uses `null`), and both size/hash pairs must match. An
archive names exactly one member, with its full path in the archive. Binaries
must run without sidecar libraries, other extracted files, or post-install
scripts.

- FFmpeg and FFprobe: `FFmpeg-Builds/FFmpeg-Builds`, timestamped `autobuild-…`
  tag, static LGPL x86_64 `.tar.xz` (Linux) or `.zip` (Windows). Use the
  corresponding `<asset-stem>/bin/<path>` member for each executable.
- yt-dlp: `yt-dlp/yt-dlp`, date-tagged stable release, raw `yt-dlp_linux` or
  `yt-dlp.exe`.
- Deno: `denoland/deno`, stable `v<major>.<minor>.<patch>` tag, platform-specific
  x86_64 ZIP, with `deno` or `deno.exe` at its root.

Use literal `https://github.com/<repo>/releases/download/<tag>/<asset>` URLs
and only pinned builds that remain available upstream. Redirects are limited to
GitHub's HTTPS release asset hosts. Treat published schema 1 assets as immutable;
this contract has no update channels or rollback protection. Older clients that
predate the `upstream` field cannot install the new catalogs.

## Local activation

Linux uses `${XDG_DATA_HOME:-$HOME/.local/share}/com.rdxlabs.stonks/shared-media`;
Windows uses `%LOCALAPPDATA%\com.rdxlabs.stonks\shared-media`. The installer
verifies the detached signature before parsing the manifest. It verifies each
archive's size and SHA-256 before invoking system tar, and verifies the bounded
stdout stream for the requested member against the installed file size and
SHA-256. Archives are temporary and shared within the install when the URL,
size and hash match. Linux uses `/usr/bin/tar` for tarballs and needs a
ZIP-capable system tar for Deno (`/usr/bin/bsdtar` on GNU tar systems). Windows
uses the OS system directory's `tar.exe` without opening a console.

The installer sets Linux owner-execute permissions and renames the complete
staged directory into `playback` or `youtube`. A per-user lock serializes
mutations across processes. Runtime checks the local signed
catalog, file types, sizes and permissions; it does not rehash binaries on
lookup and assumes the OS-protected per-user app data has not been modified by
that same user. This is not a system-wide package manager.

YouTube Support needs an intact Shared Media base. Remove YouTube Support
first when uninstalling the base. Installing an already intact module is
idempotent; uninstall and reinstall to repair an incomplete installation. On
Windows you may need to stop active media before removing its executables. The
resolver API takes the extensionless basenames on both platforms.

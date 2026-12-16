"""Promote verified native artifacts independently, without rebuilding them."""

import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
import time
import tomllib
import zipfile
from dataclasses import dataclass
from pathlib import Path, PurePosixPath


@dataclass(frozen=True)
class Package:
    artifact: str
    job: str
    steps: tuple[str, ...]
    files: tuple[str, ...]

    @property
    def checksum_name(self):
        return f"SHA256SUMS-{self.artifact}"


def packages(version):
    linux = "Linux x64 tests, AppImage and Arch package"
    linux_modules = "Verify public modules from a clean Linux data directory"
    return (
        Package("gpui-arch-x86_64", linux, (
            linux_modules, "Build and verify both Arch package identities", "Upload verified Arch packages",
        ), (f"stonks-{version}-1-x86_64.pkg.tar.zst", f"stonks-gpui-{version}-1-x86_64.pkg.tar.zst")),
        Package("gpui-appimage-x86_64", linux, (
            linux_modules, "Build and verify the AppImage", "Upload verified AppImage",
        ), (f"Stonks.GPUI_{version}_x86_64.AppImage",)),
        Package("gpui-fedora-44-x86_64", "Fedora 44 x64 native RPM", (
            "Verify public modules from a clean Fedora data directory",
            "Install and smoke-test in a fresh Fedora container", "Upload verified Fedora RPM",
        ), (f"stonks-gpui-{version}-1.fc44.x86_64.rpm",)),
        Package("gpui-windows-x86_64", "Windows x64 compile, link and installer gate", (
            "Verify public modules from a clean Windows data directory",
            "Smoke-test the Windows base package without optional media tools", "Upload verified Windows installer",
        ), (f"Stonks.GPUI_{version}_x64-setup.exe",)),
    )


def latest_jobs(jobs):
    latest = {}
    for job in jobs:
        name = job["name"]
        if name not in latest or (job["run_attempt"], job["id"]) > (latest[name]["run_attempt"], latest[name]["id"]):
            latest[name] = job
    return latest


def ready_artifact(package, jobs, artifacts):
    job = jobs.get(package.job)
    if not job or not job["started_at"]:
        return None
    passed = {step["name"] for step in job["steps"] if step["conclusion"] == "success"}
    if not set(package.steps) <= passed:
        return None
    # An artifact from an earlier attempt of this job is not proof of a new upload.
    matching = [item for item in artifacts if item["name"] == package.artifact
                and not item["expired"] and item["created_at"] >= job["started_at"]]
    if len(matching) > 1:
        raise ValueError(f"Ambiguous CI artifact: {package.artifact}")
    return matching[0] if matching else None


def gh(*args, **kwargs):
    return subprocess.check_output(["gh", *args], timeout=180, **kwargs)


def api(repo, endpoint):
    return json.loads(gh("api", f"repos/{repo}/{endpoint}"))


def pages(repo, endpoint, key):
    result = json.loads(gh("api", "--paginate", "--slurp", f"repos/{repo}/{endpoint}"))
    return [item for page in result for item in page[key]]


def fetch(repo, artifact, package, dest):
    archive = dest / "artifact.zip"
    with archive.open("wb") as stream:
        subprocess.run(["gh", "api", f"repos/{repo}/actions/artifacts/{artifact['id']}/zip"],
                       stdout=stream, check=True, timeout=180)
    if artifact.get("digest") != digest(archive):
        raise ValueError(f"Downloaded CI archive did not match: {package.artifact}")
    with zipfile.ZipFile(archive) as bundle:
        for name in package.files:
            matches = [item for item in bundle.infolist()
                       if not item.is_dir() and PurePosixPath(item.filename).name == name]
            if len(matches) != 1 or matches[0].file_size == 0:
                raise ValueError(f"Missing, empty or ambiguous CI package: {name}")
            # Only write the fixed expected names, not paths supplied by the archive.
            with bundle.open(matches[0]) as source, (dest / name).open("wb") as output:
                shutil.copyfileobj(source, output)
    archive.unlink()
    return [dest / name for name in package.files]


def digest(path):
    with path.open("rb") as stream:
        return "sha256:" + hashlib.file_digest(stream, "sha256").hexdigest()


def asset_matches(asset, path):
    return asset["size"] == path.stat().st_size and asset.get("digest") == digest(path)


def checksum_text(assets, names):
    lines = []
    for name in sorted(names):
        asset = assets[name]
        value = asset.get("digest") or ""
        if not re.fullmatch(r"sha256:[a-f0-9]{64}", value) or asset["size"] <= 0:
            raise ValueError(f"Package has no valid GitHub size or digest: {name}")
        lines.append(f"{value[7:]}  {name}\n")
    return "".join(lines).encode("ascii")


class Publisher:
    def __init__(self, repo, run_id, sha, version, notes):
        self.repo, self.run_id, self.sha = repo, run_id, sha
        self.version, self.tag, self.notes = version, f"v{version}", notes
        self.marker = f"<!-- stonks-native-ci:{run_id}:{sha} -->"
        self.packages = packages(version)
        self.expected = {name for package in self.packages for name in package.files}
        self.expected_checksums = {package.checksum_name for package in self.packages} | {"SHA256SUMS"}

    def run(self):
        run = api(self.repo, f"actions/runs/{self.run_id}")
        if (run["path"].split("@")[0] != ".github/workflows/gpui.yml"
                or run["head_branch"] != "main" or run["event"] != "workflow_dispatch"
                or run["head_sha"] != self.sha):
            raise ValueError("Build run is not the requested native CI dispatch on main")
        return run

    def release(self):
        try:
            release = json.loads(gh("release", "view", self.tag, "--repo", self.repo,
                                    "--json", "body,isDraft,isPrerelease,assets", stderr=subprocess.PIPE))
        except subprocess.CalledProcessError as error:
            if error.stderr.strip().lower() == b"release not found":
                return None
            raise
        ref = api(self.repo, f"git/ref/tags/{self.tag}")["object"]
        if (ref["type"] != "commit" or ref["sha"] != self.sha or release["isPrerelease"]
                or self.marker not in release["body"].splitlines()):
            raise ValueError("Existing release is not bound to this build run and commit")
        return release

    def assets(self, release):
        assets = {asset["name"]: asset for asset in release["assets"]}
        if len(assets) != len(release["assets"]) or not assets.keys() <= self.expected | self.expected_checksums:
            raise ValueError("Release contains unexpected or duplicate assets")
        return assets

    def verified_packages(self, assets):
        verified = set()
        for package in self.packages:
            sums = assets.get(package.checksum_name)
            if sums is None:
                continue
            if not set(package.files) <= assets.keys():
                raise ValueError(f"Package set lost a verified asset: {package.artifact}")
            contents = checksum_text(assets, package.files)
            if (sums["size"] != len(contents)
                    or sums.get("digest") != "sha256:" + hashlib.sha256(contents).hexdigest()):
                raise ValueError(f"Verified asset no longer matches checksums: {package.artifact}")
            verified.add(package)
        return verified

    def upload_sums(self, assets, names, path):
        path.write_bytes(checksum_text(assets, names))
        if path.name not in assets:
            gh("release", "upload", self.tag, str(path), "--repo", self.repo)
        check = self.assets(self.release()).get(path.name)
        if check is None or not asset_matches(check, path):
            raise ValueError(f"Uploaded checksum list did not match: {path.name}")

    def complete_checksums(self):
        assets = self.assets(self.release())
        if self.verified_packages(assets) != set(self.packages):
            raise ValueError("Not all package sets have verified checksums")
        with tempfile.TemporaryDirectory() as temporary:
            self.upload_sums(assets, self.expected, Path(temporary) / "SHA256SUMS")

    def create_draft(self):
        gh("api", "--method", "POST", f"repos/{self.repo}/git/refs",
           "-f", f"ref=refs/tags/{self.tag}", "-f", f"sha={self.sha}")
        notes = (self.notes + "\n\nPackages are added here as their native checks pass. "
                 f"[Native CI](https://github.com/{self.repo}/actions/runs/{self.run_id}).\n\n"
                 + self.marker + "\n")
        gh("release", "create", self.tag, "--repo", self.repo, "--verify-tag", "--draft",
           "--title", f"Stonks Chat {self.version}", "--notes-file", "-", input=notes.encode())

    def publish(self, package, files, dest):
        release = self.release()
        if release is None:
            self.create_draft()
            release = self.release()
        existing = self.assets(release)
        missing = []
        for path in files:
            if path.name not in existing:
                missing.append(path)
            elif not asset_matches(existing[path.name], path):
                raise ValueError(f"Refusing to replace an existing package: {path.name}")
        if missing:
            gh("release", "upload", self.tag, *map(str, missing), "--repo", self.repo)
        assets = self.assets(self.release())
        for path in files:
            if path.name not in assets or not asset_matches(assets[path.name], path):
                raise ValueError(f"Uploaded package did not match: {path.name}")
        self.upload_sums(assets, package.files, dest / package.checksum_name)
        if release["isDraft"]:
            print(gh("release", "edit", self.tag, "--repo", self.repo, "--draft=false", "--latest",
                     text=True).strip(), flush=True)
        print("Published:", ", ".join(package.files), flush=True)

    def follow(self, timeout=75 * 60, interval=15):
        self.run()
        manifest = gh("api", "-H", "Accept: application/vnd.github.raw+json",
                      f"repos/{self.repo}/contents/crates/stonks-app/Cargo.toml?ref={self.sha}", text=True)
        if tomllib.loads(manifest)["package"]["version"] != self.version:
            raise ValueError("Version does not match the tested commit")
        release = self.release()
        verified = self.verified_packages(self.assets(release)) if release and not release["isDraft"] else set()
        remaining = [package for package in self.packages if package not in verified]
        if not remaining:
            self.complete_checksums()
            return
        failed = {}
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            run = self.run()
            jobs = latest_jobs(pages(self.repo, f"actions/runs/{self.run_id}/jobs?filter=all&per_page=100", "jobs"))
            artifacts = pages(self.repo, f"actions/runs/{self.run_id}/artifacts?per_page=100", "artifacts")
            for package in remaining[:]:
                artifact = ready_artifact(package, jobs, artifacts)
                if artifact is None or failed.get(package) == artifact["id"]:
                    continue
                try:
                    with tempfile.TemporaryDirectory() as temporary:
                        dest = Path(temporary)
                        files = fetch(self.repo, artifact, package, dest)
                        if self.run()["run_attempt"] != run["run_attempt"]:
                            break  # Refresh the job and artifact snapshots before publishing.
                        self.publish(package, files, dest)
                except (ValueError, OSError, zipfile.BadZipFile, subprocess.SubprocessError) as error:
                    failed[package] = artifact["id"]
                    print(f"Could not promote {package.artifact}: {error}", flush=True)
                    continue
                remaining.remove(package)
            if not remaining:
                self.complete_checksums()
                return
            if run["status"] == "completed" and self.run()["run_attempt"] == run["run_attempt"]:
                break
            time.sleep(interval)
        missing = ", ".join(package.artifact for package in remaining)
        raise ValueError(f"Release incomplete; not promoted: {missing}. Published packages remain available.")


def main():
    run, sha, version = (os.environ[key] for key in ("BUILD_RUN", "RELEASE_SHA", "RELEASE_VERSION"))
    if not (re.fullmatch(r"[0-9]+", run) and re.fullmatch(r"[a-f0-9]{40}", sha)
            and re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version)):
        raise SystemExit("Malformed release inputs")
    try:
        Publisher(os.environ["GITHUB_REPOSITORY"], run, sha, version, os.environ["RELEASE_NOTES"]).follow()
    except (ValueError, subprocess.SubprocessError) as error:
        if isinstance(error, subprocess.CalledProcessError) and error.stderr:
            print(error.stderr.decode(errors="replace"), flush=True)
        raise SystemExit(str(error)) from error


if __name__ == "__main__":
    main()

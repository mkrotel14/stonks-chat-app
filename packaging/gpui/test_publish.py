import hashlib
import io
import tempfile
import zipfile
import unittest
from pathlib import Path
from unittest.mock import patch

import publish


VERSION = "1.2.3"
START = "2026-01-01T10:00:00Z"
UPLOAD = "2026-01-01T10:05:00Z"


def passed_steps(*packages):
    names = dict.fromkeys(step for package in packages for step in package.steps)
    return [{"name": name, "conclusion": "success"} for name in names]


def job(package, *, steps=None, status="completed", conclusion="success",
        attempt=1, job_id=10, started_at=START):
    return {
        "name": package.job,
        "id": job_id,
        "run_attempt": attempt,
        "started_at": None if status == "queued" else started_at,
        "status": status,
        "conclusion": conclusion if status == "completed" else None,
        "steps": passed_steps(package) if steps is None else steps,
    }


def artifact(package, artifact_id, created_at=UPLOAD):
    return {"name": package.artifact, "id": artifact_id,
            "created_at": created_at, "expired": False}


class PublishTests(unittest.TestCase):
    def setUp(self):
        packages = {package.artifact: package for package in publish.packages(VERSION)}
        self.arch = packages["gpui-arch-x86_64"]
        self.appimage = packages["gpui-appimage-x86_64"]
        self.fedora = packages["gpui-fedora-44-x86_64"]
        self.windows = packages["gpui-windows-x86_64"]
        self.artifacts = {package: artifact(package, i)
                          for i, package in enumerate(packages.values(), 100)}
        self.publisher = publish.Publisher("example/stonks", "123", "a" * 40, VERSION, "Test release")

    def assert_follow(self, snapshots, *, incomplete=(), previously_published=(), fail_upload=()):
        # A snapshot is (run status, jobs, packages with artifacts, packages published).
        poll = 0
        published = []

        def current_run():
            status, jobs, _, _ = snapshots[poll]
            conclusion = "failure" if any(item["conclusion"] == "failure" for item in jobs) else "success"
            return {"status": status, "run_attempt": 1,
                    "conclusion": conclusion if status == "completed" else None}

        def read_page(_repo, _endpoint, key):
            _, jobs, available, _ = snapshots[poll]
            return {"jobs": jobs, "artifacts": [self.artifacts[package] for package in available]}[key]

        def fetch_files(_repo, artifact, package, dest):
            self.assertEqual(artifact, self.artifacts[package])
            return [dest / name for name in package.files]

        def record_publish(_package, files, _dest):
            names = tuple(path.name for path in files)
            if any(package.files == names for package in fail_upload):
                raise OSError("injected upload failure")
            published.append((poll, names))

        def advance(_seconds):
            nonlocal poll
            poll += 1
            self.assertLess(poll, len(snapshots), "Unexpected extra poll")

        with (
            patch.object(self.publisher, "run", side_effect=current_run),
            patch.object(self.publisher, "release", return_value={"isDraft": False, "assets": []}),
            patch.object(self.publisher, "verified_packages", return_value=set(previously_published)),
            patch.object(self.publisher, "complete_checksums") as complete_checksums,
            patch.object(publish, "gh", return_value=f'[package]\nversion = "{VERSION}"\n'),
            patch.object(publish, "pages", side_effect=read_page),
            patch.object(publish, "fetch", side_effect=fetch_files),
            patch.object(self.publisher, "publish", side_effect=record_publish),
            patch.object(publish, "time") as clock,
        ):
            clock.monotonic.side_effect = lambda: poll
            clock.sleep.side_effect = advance
            if incomplete:
                with self.assertRaises(ValueError) as error:
                    self.publisher.follow()
                for package in incomplete:
                    self.assertIn(package.artifact, str(error.exception))
                for _, _, _, expected in snapshots:
                    for package in expected:
                        self.assertNotIn(package.artifact, str(error.exception))
                complete_checksums.assert_not_called()
            else:
                self.publisher.follow()
                complete_checksums.assert_called_once_with()

        self.assertEqual(published, [
            (index, package.files)
            for index, (_, _, _, expected) in enumerate(snapshots)
            for package in expected
        ])

    def test_follow_publishes_arch_while_unrelated_jobs_are_running(self):
        self.assert_follow([
            ("in_progress", [
                job(self.arch, status="in_progress"),
                job(self.fedora, status="in_progress", steps=[]),
                job(self.windows, status="in_progress", steps=[]),
            ], [self.arch], [self.arch]),
            ("completed", [
                job(self.arch, steps=passed_steps(self.arch, self.appimage)),
                job(self.fedora), job(self.windows),
            ], [self.arch, self.appimage, self.fedora, self.windows],
             [self.appimage, self.fedora, self.windows]),
        ])

    def test_follow_publishes_fedora_first_while_windows_waits(self):
        windows_waiting = job(self.windows, status="in_progress", steps=passed_steps(self.windows)[:-1])
        linux_done = job(self.arch, steps=passed_steps(self.arch, self.appimage))
        self.assert_follow([
            ("in_progress", [job(self.arch, status="in_progress", steps=[]), job(self.fedora), windows_waiting],
             [self.fedora], [self.fedora]),
            ("in_progress", [linux_done, job(self.fedora), windows_waiting],
             [self.arch, self.appimage, self.fedora], [self.arch, self.appimage]),
            ("completed", [linux_done, job(self.fedora), job(self.windows)],
             [self.arch, self.appimage, self.fedora, self.windows], [self.windows]),
        ])

    def test_follow_publishes_late_windows_even_when_other_jobs_failed(self):
        linux_steps = passed_steps(self.arch, self.appimage)
        linux_steps[0]["conclusion"] = "failure"
        failed_jobs = [
            job(self.arch, steps=linux_steps, conclusion="failure"),
            job(self.fedora, steps=passed_steps(self.fedora)[:-1], conclusion="failure"),
        ]
        unverified = [self.arch, self.appimage, self.fedora]
        self.assert_follow([
            ("in_progress", [*failed_jobs, job(self.windows, status="in_progress", steps=[])], unverified, []),
            ("completed", [*failed_jobs, job(self.windows)], [*unverified, self.windows], [self.windows]),
        ], incomplete=unverified)

    def test_one_failed_upload_does_not_block_the_next_verified_package(self):
        self.assert_follow([
            ("completed", [job(self.arch), job(self.fedora)], [self.arch, self.fedora], [self.fedora]),
        ], incomplete=[self.arch, self.appimage, self.windows], fail_upload=[self.arch])

    def test_follow_resumes_without_rebuilding_or_replacing_previously_published_files(self):
        self.assert_follow([
            ("completed", [job(self.windows)], [self.windows], [self.windows]),
        ], previously_published=[self.arch, self.appimage, self.fedora])

    def test_ready_artifact_rejects_failed_or_missing_verification(self):
        verification, smoke, after = passed_steps(self.fedora)
        artifacts = [self.artifacts[self.fedora]]
        cases = {
            "failed": [{**verification, "conclusion": "failure"}, smoke, after],
            "missing": [smoke, after],
        }
        for label, steps in cases.items():
            with self.subTest(verification=label):
                jobs = {self.fedora.job: job(self.fedora, steps=steps)}
                self.assertIsNone(publish.ready_artifact(self.fedora, jobs, artifacts))

    def test_ready_artifact_rejects_upload_from_previous_attempt(self):
        first = job(self.fedora)
        stale = self.artifacts[self.fedora]
        retry = job(self.fedora, attempt=2, job_id=20, started_at="2026-01-01T10:10:00Z")
        fresh = artifact(self.fedora, 200, created_at="2026-01-01T10:15:00Z")

        self.assertEqual(publish.ready_artifact(self.fedora, publish.latest_jobs([first]), [stale]), stale)
        jobs = publish.latest_jobs([retry, first])
        self.assertEqual(jobs[self.fedora.job], retry)
        self.assertIsNone(publish.ready_artifact(self.fedora, jobs, [stale]))
        self.assertEqual(publish.ready_artifact(self.fedora, jobs, [stale, fresh]), fresh)

    def test_archive_digest_is_verified_before_extracting(self):
        archive = io.BytesIO()
        with zipfile.ZipFile(archive, "w") as bundle:
            for name in self.arch.files:
                bundle.writestr(name, b"package contents")
        body = archive.getvalue()
        artifact = {"id": 1, "digest": "sha256:" + hashlib.sha256(body).hexdigest()}

        def download(_args, *, stdout, **_kwargs):
            stdout.write(body)

        with tempfile.TemporaryDirectory() as directory, patch.object(publish.subprocess, "run", side_effect=download):
            dest = Path(directory)
            with self.assertRaisesRegex(ValueError, "Downloaded CI archive did not match"):
                publish.fetch("example/stonks", {**artifact, "digest": "sha256:bad"}, self.arch, dest)
            self.assertTrue(all(not (dest / name).exists() for name in self.arch.files))
            self.assertTrue(all(path.read_bytes() == b"package contents"
                                for path in publish.fetch("example/stonks", artifact, self.arch, dest)))

    def test_verified_platform_checksums_do_not_depend_on_other_platforms(self):
        assets = {name: {"size": 5, "digest": "sha256:" + "a" * 64} for name in self.arch.files}
        contents = publish.checksum_text(assets, self.arch.files)
        assets[self.arch.checksum_name] = {"size": len(contents), "digest": "sha256:" + hashlib.sha256(contents).hexdigest()}
        self.assertEqual(self.publisher.verified_packages(assets), {self.arch})
        assets[self.arch.files[0]]["digest"] = "sha256:" + "b" * 64
        with self.assertRaisesRegex(ValueError, "no longer matches checksums"):
            self.publisher.verified_packages(assets)

    def test_publish_refuses_to_replace_an_existing_package(self):
        with tempfile.TemporaryDirectory() as directory:
            dest = Path(directory)
            missing, existing = (dest / name for name in self.arch.files)
            missing.write_bytes(b"new")
            existing.write_bytes(b"new")
            release = {"isDraft": False, "assets": [{
                "name": existing.name,
                "size": len(b"old"),
                "digest": "sha256:" + hashlib.sha256(b"old").hexdigest(),
            }]}
            with (
                patch.object(self.publisher, "release", return_value=release),
                patch.object(publish, "gh") as gh,
                self.assertRaisesRegex(ValueError, "Refusing to replace an existing package") as error,
            ):
                self.publisher.publish(self.arch, [missing, existing], dest)
            self.assertIn(existing.name, str(error.exception))
            gh.assert_not_called()


if __name__ == "__main__":
    unittest.main()

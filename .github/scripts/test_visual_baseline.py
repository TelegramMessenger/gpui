#!/usr/bin/env python3
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from zipfile import ZipFile


SCRIPT = Path(__file__).with_name("visual-baseline.sh")


def fake_gh(args):
    fixtures = Path(os.environ["VISUAL_FIXTURES"])
    if args[0] == "api":
        endpoint = args[1]
        if "/workflows/" in endpoint:
            runs = json.loads((fixtures / "runs.json").read_text())
            response = {"workflow_runs": runs}
        else:
            run = endpoint.split("/")[5]
            if endpoint.endswith("/artifacts"):
                if run == os.getenv("VISUAL_FAIL_ARTIFACTS_FOR"):
                    sys.exit("artifacts API unavailable")
                response = {
                    "artifacts": [
                        {"name": path.stem, "expired": False}
                        for path in sorted((fixtures / run).glob("*.zip"))
                    ]
                }
            else:
                response = {
                    "path": ".github/workflows/visual.yml",
                    "head_branch": "main",
                    "event": "schedule",
                }
        subprocess.run(
            ["jq", "-r", args[3]], input=json.dumps(response), text=True, check=True
        )
        return
    command, download, run, repo, _, selector, name, option, directory = args
    assert (command, download, repo, option) == ("run", "download", "--repo", "--dir")
    archives = sorted((fixtures / run).glob(f"{name}.zip"))
    assert archives, name
    for archive in archives:
        target = Path(directory)
        if selector == "--pattern":
            target /= archive.stem
        else:
            assert selector == "--name"
        with ZipFile(archive) as source:
            source.extractall(target)


class VisualBaselineTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.baseline = root / "visual" / "baseline"
        self.fixtures = root / "fixtures"
        self.fixtures.mkdir()
        (root / "gh").symlink_to(Path(__file__).resolve())
        self.env = dict(
            os.environ,
            PATH=f"{root}:{os.environ['PATH']}",
            VISUAL_FIXTURES=str(self.fixtures),
            GITHUB_REPOSITORY="test/gpui",
            GITHUB_RUN_ID="3",
        )

    def archive(self, run, platform, renderer, scenes):
        directory = self.fixtures / str(run)
        directory.mkdir(exist_ok=True)
        images = {f"{scene}@1x-light.png": pixels for scene, pixels in scenes.items()}
        manifest = {
            "platform": {"os": platform.lower(), "renderer": renderer},
            "images": [{"file": name} for name in images],
        }
        with ZipFile(directory / f"visual-scenes-{platform}.zip", "w") as archive:
            for name, pixels in images.items():
                archive.writestr(name, pixels)
            archive.writestr("manifest.json", json.dumps(manifest))

    def run_baseline(self, *args, check=True):
        return subprocess.run(
            ["bash", SCRIPT, *args, self.baseline],
            env=self.env,
            capture_output=True,
            text=True,
            check=check,
        )

    def test_promoting_again_replaces_removed_scenes_and_backends(self):
        self.archive(1, "Linux", "wgpu", {"text": b"linux-old", "old": b"removed"})
        self.archive(1, "macOS", "Metal", {"text": b"mac-old"})
        self.archive(2, "Linux", "wgpu", {"text": b"linux-new"})
        self.archive(2, "Windows", "Direct3D 11", {"text": b"windows-new", "grid": b"grid"})

        self.run_baseline("promote", "1")
        promotion = self.run_baseline("promote", "2")
        self.assertEqual(
            {
                path.relative_to(self.baseline).as_posix()
                for path in self.baseline.rglob("*")
                if path.is_file()
            },
            {
                "visual-scenes-Linux/manifest.json",
                "visual-scenes-Linux/text@1x-light.png",
                "visual-scenes-Windows/manifest.json",
                "visual-scenes-Windows/text@1x-light.png",
                "visual-scenes-Windows/grid@1x-light.png",
            },
        )
        self.assertEqual(
            (self.baseline / "visual-scenes-Linux/text@1x-light.png").read_bytes(), b"linux-new"
        )
        self.assertEqual(
            (self.baseline / "visual-scenes-Windows/text@1x-light.png").read_bytes(), b"windows-new"
        )
        self.assertIn("from 2 platforms", promotion.stdout)

    def test_promotion_with_no_fresh_manifest_keeps_previous_baseline(self):
        self.archive(1, "Linux", "wgpu", {"text": b"linux"})
        incomplete = self.fixtures / "2"
        incomplete.mkdir()
        with ZipFile(incomplete / "visual-scenes-Windows.zip", "w") as archive:
            archive.writestr("text@1x-light.png", b"partial")

        self.run_baseline("promote", "1")
        result = self.run_baseline("promote", "2", check=False)

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Run 2 has no rendered images", result.stderr)
        self.assertEqual(
            (self.baseline / "visual-scenes-Linux/text@1x-light.png").read_bytes(), b"linux"
        )
        self.assertFalse((self.baseline / "visual-scenes-Windows").exists())

    def test_latest_without_artifacts_leaves_an_empty_directory(self):
        self.archive(1, "Linux", "wgpu", {"text": b"linux"})
        (self.fixtures / "runs.json").write_text("[]")
        self.run_baseline("promote", "1")

        self.run_baseline("latest")

        self.assertEqual(list(self.baseline.iterdir()), [])

    def test_refuses_to_replace_an_unrelated_directory(self):
        self.baseline.mkdir(parents=True)
        unrelated = self.baseline / "keep.txt"
        unrelated.write_text("keep")
        self.archive(1, "Linux", "wgpu", {"text": b"linux"})

        result = self.run_baseline("promote", "1", check=False)

        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(list(self.baseline.iterdir()), [unrelated])

    def test_latest_keeps_baseline_if_artifact_lookup_fails(self):
        self.archive(1, "Linux", "wgpu", {"text": b"linux"})
        self.run_baseline("promote", "1")
        (self.fixtures / "runs.json").write_text(
            json.dumps([{"id": 2, "event": "schedule", "conclusion": "success"}])
        )
        self.env["VISUAL_FAIL_ARTIFACTS_FOR"] = "2"

        result = self.run_baseline("latest", check=False)

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("artifacts API unavailable", result.stderr)
        self.assertEqual(
            (self.baseline / "visual-scenes-Linux/text@1x-light.png").read_bytes(), b"linux"
        )
        self.assertFalse(list(self.baseline.parent.glob(".visual-baseline.*")))

    def test_latest_preserves_paths_in_a_retained_baseline_archive(self):
        self.archive(1, "Linux", "wgpu", {"text": b"linux"})
        self.run_baseline("promote", "1")
        run = self.fixtures / "2"
        run.mkdir()
        with ZipFile(run / "visual-baseline.zip", "w") as archive:
            for path in self.baseline.rglob("*"):
                if path.is_file():
                    archive.write(path, path.relative_to(self.baseline))
        (self.fixtures / "runs.json").write_text(
            json.dumps([{"id": 2, "event": "schedule", "conclusion": "success"}])
        )

        self.run_baseline("latest")

        self.assertEqual(
            (self.baseline / "visual-scenes-Linux/text@1x-light.png").read_bytes(), b"linux"
        )

    def test_latest_fallback_keeps_single_backend_directory(self):
        self.archive(1, "macOS", "Metal", {"text": b"mac"})
        (self.fixtures / "runs.json").write_text(
            json.dumps([{"id": 1, "event": "schedule", "conclusion": "success"}])
        )

        self.run_baseline("latest")

        self.assertEqual(
            (self.baseline / "visual-scenes-macOS/text@1x-light.png").read_bytes(), b"mac"
        )


if __name__ == "__main__":
    if Path(sys.argv[0]).name == "gh":
        fake_gh(sys.argv[1:])
    else:
        unittest.main()

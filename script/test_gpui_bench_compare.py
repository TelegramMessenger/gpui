import contextlib
import io
import json
from pathlib import Path
import runpy
import sys
import tempfile
import unittest
from unittest.mock import patch


class BenchmarkComparisonTest(unittest.TestCase):
    def test_reports_elapsed_time_once_per_process(self):
        script = Path(__file__).with_name("gpui-bench-compare")
        main = runpy.run_path(str(script))["main"]
        target = "dashboard_table"
        identifiers = ["DashboardTable/frame/refresh-300", "DashboardTable/frame/scroll-3000"]
        durations = iter([3.0, 7.0, 11.0, 13.0])

        def run(command, *, cwd, environment, log, timeout):
            if "--list" in command:
                log.write_text("".join(f"{identifier}: benchmark\n" for identifier in identifiers))
            elif log.name == "run.log":
                log.write_text("".join(
                    f"Benchmarking {identifier}\n"
                    "wall time per iteration: median 1.000 ms (min 1.000, max 1.000, samples 1)\n"
                    for identifier in identifiers
                ))
                for index, identifier in enumerate(identifiers):
                    sample = Path(environment["CRITERION_HOME"]) / str(index) / "new"
                    sample.mkdir(parents=True)
                    (sample / "benchmark.json").write_text(json.dumps({"full_id": identifier}))
                    (sample / "sample.json").write_text('{"times": [1000000], "iters": [1]}')
                return next(durations)
            return 0.0

        def prepare(root, cache, revision, features, timeout, environment):
            return {
                "binaries": {target: revision},
                "binary_sha256": {target: revision},
                "build_seconds": 0.0,
                "commit": revision,
                "gpui_tree": revision,
                "lockfile_sha256": "same",
            }

        with tempfile.TemporaryDirectory() as scratch:
            cache = Path(scratch)
            stdout = io.StringIO()
            with (
                patch.dict(main.__globals__, {
                    "TARGETS": (target,),
                    "git": lambda *args: scratch,
                    "prepare": prepare,
                    "run": run,
                }),
                patch.object(sys, "argv", [
                    str(script), "baseline", "candidate",
                    "--cache", str(cache), "--repetitions", "2",
                ]),
                contextlib.redirect_stdout(stdout),
            ):
                main()

            output = stdout.getvalue()
            self.assertNotIn("run s B/N", output)
            self.assertIn("measured processes 16.00s (2 runs/case)", output)
            self.assertIn("measured processes 18.00s (2 runs/case)", output)
            summary = json.loads(next(cache.glob("runs/*/summary.json")).read_text())
            self.assertEqual(summary["batch_elapsed_seconds"], {target: [[3.0, 13.0], [7.0, 11.0]]})
            for pair in summary["results"].values():
                for side in pair:
                    for sample in side:
                        self.assertNotIn("elapsed_seconds", sample)


if __name__ == "__main__":
    unittest.main()

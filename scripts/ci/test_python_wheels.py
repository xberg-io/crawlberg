"""Exercise the Python wheel matrix's platform coverage and macOS deployment floor."""

from __future__ import annotations

import re
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/publish.yaml"

# ~keep An allowlist rather than a regex on "intel"/"arm": GitHub's runner labels carry no
# ~keep consistent architecture marker (`macos-26` is arm64, `macos-26-intel` was x86_64), so a
# ~keep rename must force a conscious update here instead of silently passing. Intel macOS is
# ~keep unsupported, so only the arm64 runner is allowed.
MACOS_RUNNER_ARCH = {
    "macos-26": "arm64",
}


def _python_wheels_job() -> dict:
    workflow = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    return workflow["jobs"]["python-wheels"]


def _build_step(job: dict) -> dict:
    steps = [s for s in job["steps"] if str(s.get("uses", "")).startswith("xberg-io/actions/build-python-wheels")]
    assert len(steps) == 1, f"expected exactly one build-python-wheels step, found {len(steps)}"
    return steps[0]


class PythonWheelMatrixTests(unittest.TestCase):
    def test_matrix_covers_only_apple_silicon_on_macos(self) -> None:
        runners = _python_wheels_job()["strategy"]["matrix"]["os"]
        macos = [r for r in runners if r.startswith("macos")]
        assert macos, f"no macOS runner in the python-wheels matrix: {runners}"
        unknown = [r for r in macos if r not in MACOS_RUNNER_ARCH]
        assert not unknown, f"unrecognised macOS runner label(s) {unknown}; add them to MACOS_RUNNER_ARCH"
        covered = {MACOS_RUNNER_ARCH[r] for r in macos}
        assert covered == {"arm64"}, f"python-wheels must publish an arm64 macOS wheel only; got {sorted(covered)}"
        assert not [r for r in runners if "intel" in r or r == "macos-13"], f"Intel macOS runner in matrix: {runners}"

    def test_macos_wheels_target_the_public_macos_minimum(self) -> None:
        minimums = re.findall(r"\.macOS\(\.v([0-9]+)(?:_([0-9]+))?\)", (ROOT / "Package.swift").read_text())
        assert len(minimums) == 1, "Expected one public macOS deployment minimum in Package.swift"
        expected = (int(minimums[0][0]), int(minimums[0][1] or 0))
        env = _build_step(_python_wheels_job())["with"].get("cibw-environment-macos", "")
        match = re.search(r"MACOSX_DEPLOYMENT_TARGET=(\d+)(?:\.(\d+))?", env)
        assert match, (
            "cibw-environment-macos must pin MACOSX_DEPLOYMENT_TARGET; without it the wheel inherits "
            f"the runner's SDK version. Got: {env!r}"
        )
        target = (int(match.group(1)), int(match.group(2) or 0))
        assert target == expected, (
            f"MACOSX_DEPLOYMENT_TARGET={match.group(0).split('=')[1]} differs from the macOS "
            f"{expected[0]}.{expected[1]} minimum in Package.swift; every package shares one macOS floor."
        )


if __name__ == "__main__":
    unittest.main()

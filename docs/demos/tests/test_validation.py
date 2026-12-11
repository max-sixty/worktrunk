import os
import sys
from pathlib import Path

import pytest

DEMOS_DIR = Path(__file__).parents[1]
sys.path.insert(0, str(DEMOS_DIR))

from shared.validation import extract_frames  # noqa: E402


@pytest.fixture
def fake_ffmpeg(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """An `ffmpeg` that writes one frame, as for a range mostly past the GIF's end."""
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    ffmpeg = bin_dir / "ffmpeg"
    ffmpeg.write_text(
        """#!/usr/bin/env python3
import sys
from pathlib import Path

Path(sys.argv[-1].replace("%04d", "0001")).write_bytes(b"png")
"""
    )
    ffmpeg.chmod(0o755)
    monkeypatch.setenv("PATH", f"{bin_dir}{os.pathsep}{os.environ['PATH']}")


@pytest.mark.usefixtures("fake_ffmpeg")
def test_extract_frames_ignores_an_earlier_calls_files(tmp_path: Path) -> None:
    work_dir = tmp_path / "work"
    work_dir.mkdir()
    # An earlier checkpoint extracted three frames into the same directory.
    first = extract_frames(Path("demo.gif"), [10], work_dir)
    assert list(first) == [10]
    for i in (2, 3):
        (work_dir / f"frame_{i:04d}.png").write_bytes(b"stale")

    frames = extract_frames(Path("demo.gif"), [1000, 1010, 1020], work_dir)

    assert list(frames) == [1000]
    assert frames[1000] != first[10]

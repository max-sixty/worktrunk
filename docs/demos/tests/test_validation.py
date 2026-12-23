import os
import sys
from pathlib import Path

import pytest

DEMOS_DIR = Path(__file__).parents[1]
sys.path.insert(0, str(DEMOS_DIR))

from shared.validation import extract_frames, ocr_image  # noqa: E402

# These tests put shebang scripts on PATH as fake executables, which Windows
# can't run. The demo tooling itself (VHS, Zellij, ttyd) is Unix-only too.
fakes_executables = pytest.mark.skipif(
    sys.platform == "win32", reason="fake executables are shebang scripts"
)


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


@fakes_executables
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


@fakes_executables
@pytest.mark.parametrize("succeeds", [True, False])
def test_ocr_image_leaves_no_files_behind(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, succeeds: bool
) -> None:
    """OCR runs once per sampled frame, so a leaked output file per call adds up."""
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    tesseract = bin_dir / "tesseract"
    tesseract.write_text(
        f"""#!/usr/bin/env python3
import sys
from pathlib import Path

if {succeeds}:
    Path(sys.argv[2] + ".txt").write_text("Claude Code")
sys.exit(0 if {succeeds} else 1)
"""
    )
    tesseract.chmod(0o755)
    monkeypatch.setenv("PATH", f"{bin_dir}{os.pathsep}{os.environ['PATH']}")
    scratch = tmp_path / "scratch"
    scratch.mkdir()
    monkeypatch.setattr("tempfile.tempdir", str(scratch))

    assert ocr_image(Path("frame.png")) == ("Claude Code" if succeeds else "")
    assert list(scratch.iterdir()) == []

"""Builds the NJ-Wallpaper logo exports from the three hand-written vector masters in assets/.

  assets/logo.svg        full mark   (48 px and up)
  assets/logo-small.svg  simplified  (20, 24, 32, 40 px)
  assets/logo-tiny.svg   pixel-grid  (16 px)

Writes assets/logo-1024.png, assets/logo-256.png and assets/app.ico (16 20 24 32 40 48 64 128 256). Each master is
rendered once at 1024 px by headless Edge on a transparent page, then reduced with Lanczos (the tiny master is a
16-unit grid, so its 16 px frame lands on whole pixels).
Run:  uv run --with pillow python tools/make-logo.py
"""
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"
SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]
MASTER = {"full": "logo.svg", "small": "logo-small.svg", "tiny": "logo-tiny.svg"}


def variant(px: int) -> str:
    return "tiny" if px <= 16 else "small" if px <= 40 else "full"


def edge() -> str:
    for base in (os.environ.get("ProgramFiles(x86)"), os.environ.get("ProgramFiles")):
        if base:
            p = Path(base) / "Microsoft/Edge/Application/msedge.exe"
            if p.exists():
                return str(p)
    sys.exit("msedge.exe not found")


def render_master(name: str, work: Path) -> Image.Image:
    svg = (ASSETS / MASTER[name]).read_text(encoding="utf-8").split("?>", 1)[-1]
    page = work / f"{name}.html"
    page.write_text(f'<!doctype html><html><body style="margin:0;background:transparent">{svg}</body></html>', encoding="utf-8")
    out = work / f"{name}.png"
    prof = work / f"profile-{name}"
    subprocess.run(
        [edge(), "--headless=new", "--disable-gpu", "--hide-scrollbars", "--force-device-scale-factor=1",
         "--default-background-color=00000000", f"--user-data-dir={prof}", "--window-size=1024,1024",
         "--virtual-time-budget=1500", f"--screenshot={out}", page.as_uri()],
        check=True, timeout=120, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if not out.exists():
        sys.exit(f"edge wrote no screenshot for {name}")
    return Image.open(out).convert("RGBA").crop((0, 0, 1024, 1024))


def main():
    work = Path(tempfile.mkdtemp(prefix="njw-logo-"))
    try:
        masters = {n: render_master(n, work) for n in MASTER}
    finally:
        shutil.rmtree(work, ignore_errors=True)
    frames = {px: masters[variant(px)].resize((px, px), Image.LANCZOS) for px in SIZES}
    masters["full"].save(ASSETS / "logo-1024.png")
    masters["full"].resize((256, 256), Image.LANCZOS).save(ASSETS / "logo-256.png")
    frames[256].save(ASSETS / "app.ico", format="ICO", sizes=[(s, s) for s in SIZES],
                     append_images=[frames[s] for s in SIZES if s != 256])
    got = sorted(Image.open(ASSETS / "app.ico").info.get("sizes", []))
    print("app.ico frames:", got)


if __name__ == "__main__":
    main()

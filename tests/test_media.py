"""static checks for brand identity icons, tokens, and deterministic hero media."""

import pathlib
import re
import struct
import unittest
import urllib.parse
import xml.etree.ElementTree as ET

ROOT = pathlib.Path(__file__).resolve().parents[1]
MEDIA_DIR = ROOT / "docs/media"
ICON_COLOR = MEDIA_DIR / "icon.svg"
ICON_MONO = MEDIA_DIR / "icon-mono.svg"
HERO_WEBP = MEDIA_DIR / "hero.webp"
INDEX_HTML = ROOT / "crates/nanodrip-app/src/index.html"
MAKEFILE = ROOT / "Makefile"
README = ROOT / "README.md"
CAPTURE_SCRIPT = ROOT / "tools/capture_media.py"

MAX_ICON_BYTES = 10 * 1024
MAX_HERO_BYTES = 500 * 1024
HERO_WIDTH = 1280
HERO_HEIGHT = 800
LOCAL_PATH = re.compile(r"(/home/|/Users/)")
PRIVATE_LAN = re.compile(r"\b(?:10\.\d+\.\d+\.\d+|192\.168\.\d+\.\d+|172\.(?:1[6-9]|2\d|3[01])\.\d+\.\d+)\b")
HEX_COLOR = re.compile(r"#[0-9a-fA-F]{3,8}\b")
README_H2 = re.compile(r"^##\s+(.+?)\s*$", re.MULTILINE)
EXPECTED_H2 = ["features", "quick start", "usage", "architecture", "development"]


def webp_dimensions(data: bytes) -> tuple[int, int]:
    """parse width and height from a RIFF WEBP image without external deps."""
    if len(data) < 30 or data[:4] != b"RIFF" or data[8:12] != b"WEBP":
        raise ValueError("not a valid WEBP file")
    chunk = data[12:16]
    if chunk == b"VP8X":
        width = 1 + int.from_bytes(data[24:27], "little")
        height = 1 + int.from_bytes(data[27:30], "little")
        return width, height
    if chunk == b"VP8 ":
        if data[23:26] != b"\x9d\x01\x2a":
            raise ValueError("invalid VP8 frame start code")
        raw_w, raw_h = struct.unpack("<HH", data[26:30])
        return raw_w & 0x3FFF, raw_h & 0x3FFF
    if chunk == b"VP8L":
        if data[20] != 0x2F:
            raise ValueError("invalid VP8L signature")
        bits = struct.unpack("<I", data[21:25])[0]
        return (bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1
    raise ValueError(f"unsupported WEBP chunk: {chunk!r}")


def strip_ns(tag: str) -> str:
    return tag.rsplit("}", 1)[-1]


class MediaAndBrandTest(unittest.TestCase):
    def test_icons_exist_and_follow_brand_contract(self):
        for path in (ICON_COLOR, ICON_MONO):
            self.assertTrue(path.is_file(), f"missing {path.relative_to(ROOT)}")
            raw = path.read_bytes()
            self.assertGreater(len(raw), 0)
            self.assertLessEqual(len(raw), MAX_ICON_BYTES, f"{path.name} exceeds 10 KB")
            text = raw.decode("utf-8")
            self.assertTrue(text.isascii(), f"{path.name} must be ASCII only")
            root = ET.fromstring(text)
            self.assertEqual(strip_ns(root.tag), "svg")
            self.assertEqual(root.attrib.get("viewBox"), "0 0 48 48")
            for elem in root.iter():
                name = strip_ns(elem.tag)
                self.assertNotIn(name, ("text", "image", "filter", "style", "rect"))

        mono_text = ICON_MONO.read_text(encoding="utf-8")
        mono_root = ET.fromstring(mono_text)
        self.assertEqual(mono_root.attrib.get("fill"), "none")
        self.assertIsNone(HEX_COLOR.search(mono_text), "icon-mono.svg must use currentColor only")
        self.assertIn('stroke="currentColor"', mono_text)

        color_text = ICON_COLOR.read_text(encoding="utf-8")
        for legacy in (ROOT / "assets/icon.svg", ROOT / "assets/logo.svg"):
            self.assertEqual(
                ET.canonicalize(legacy.read_text(encoding="utf-8"), strip_text=True),
                ET.canonicalize(color_text, strip_text=True),
                f"{legacy.relative_to(ROOT)} must match docs/media/icon.svg",
            )

    def test_index_html_brand_tokens_and_favicon(self):
        html = INDEX_HTML.read_text(encoding="utf-8")
        self.assertTrue(html.isascii(), "index.html must be ASCII only")
        for token in (
            "color-scheme: dark;",
            "--bg: #09090b;",
            "--surface: #121215;",
            "--border: #232329;",
            "--accent: #e3a21a;",
            "--series: #3987e5;",
            "--band: #3987e51f;",
            "--low: #c0851f;",
            "--high: #e0654f;",
        ):
            self.assertIn(token, html, f"missing token {token} in index.html")
        self.assertNotIn("--series: var(--accent)", html, "in-range CGM curve must not use amber accent")
        self.assertNotIn("--band: var(--accent-soft)", html, "in-range CGM band must not use amber accent")

        icon_match = re.search(
            r'<link rel="icon" href="data:image/svg\+xml,([^"]*)">',
            html,
        )
        self.assertIsNotNone(icon_match, "missing SVG data-URI favicon in index.html")
        favicon_svg = urllib.parse.unquote(icon_match.group(1))
        self.assertEqual(
            ET.canonicalize(favicon_svg, strip_text=True),
            ET.canonicalize(ICON_COLOR.read_text(encoding="utf-8"), strip_text=True),
            "favicon data URI must match docs/media/icon.svg",
        )

        header = re.search(r"<header>.*?</header>", html, re.DOTALL)
        self.assertIsNotNone(header)
        self.assertIn('viewBox="0 0 48 48"', header.group())
        for shape in re.findall(r"<path [^>]*>", ICON_COLOR.read_text(encoding="utf-8")):
            self.assertIn(shape, header.group())

    def test_hero_media_exists_and_within_budget(self):
        self.assertTrue(HERO_WEBP.is_file(), "missing docs/media/hero.webp")
        data = HERO_WEBP.read_bytes()
        self.assertGreater(len(data), 1024, "docs/media/hero.webp looks empty")
        self.assertLessEqual(len(data), MAX_HERO_BYTES, "docs/media/hero.webp exceeds 500 KB")
        width, height = webp_dimensions(data)
        self.assertEqual((width, height), (HERO_WIDTH, HERO_HEIGHT))

    def test_makefile_media_target_and_script_hygiene(self):
        makefile = MAKEFILE.read_text(encoding="utf-8")
        self.assertIn("media:", makefile, "Makefile missing media target")
        self.assertIn("tools/capture_media.py", makefile)
        self.assertTrue(CAPTURE_SCRIPT.is_file(), "missing tools/capture_media.py")
        script = CAPTURE_SCRIPT.read_text(encoding="utf-8")
        self.assertTrue(script.isascii(), "capture_media.py must be ASCII only")
        self.assertIsNone(LOCAL_PATH.search(script), "capture_media.py contains local path")
        self.assertIsNone(PRIVATE_LAN.search(script), "capture_media.py contains private LAN IP")

        readme = README.read_text(encoding="utf-8")
        self.assertTrue(readme.isascii(), "README.md must be ASCII only")
        self.assertIn("docs/media/hero.webp", readme)
        self.assertIn("docs/media/icon.svg", readme)
        self.assertEqual(
            README_H2.findall(readme),
            EXPECTED_H2,
            "README.md must use exact 5 lowercase visitor-sequence H2 headings",
        )
        self.assertIn("status: active | tags: hardware, embedded", readme)
        self.assertIn("reap install -a 'nanodrip-server-*linux-musl*.tar.gz' github.com/khimaros/nanodrip", readme)
        self.assertIn("espflash write-bin 0x0", readme)
        self.assertIsNone(PRIVATE_LAN.search(readme), "README.md must not contain RFC 1918 IPs")
        self.assertIsNone(LOCAL_PATH.search(readme), "README.md must not contain local home paths")


if __name__ == "__main__":
    unittest.main()

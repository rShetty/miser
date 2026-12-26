"""Generate named synthetic PDFs using only Pillow's bundled default font."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from io import BytesIO
from pathlib import Path
import sys
import zlib

from PIL import Image, ImageDraw, ImageFilter, ImageFont

DETECTORS = ("email", "api_key", "aadhaar_india")
POSITIVE = frozenset(DETECTORS)
PAGE_PT = (360, 252)
SCAN_PX = (1000, 700)


@dataclass(frozen=True, slots=True)
class Fixture:
    fixture_class: str
    lines: tuple[str, ...]
    expected: frozenset[str] = frozenset()
    title: str | None = None

    @property
    def source_text(self) -> str:
        return "\n".join((self.title, *self.lines) if self.title else self.lines)

    @property
    def page_dimensions_pt(self) -> tuple[int, int]:
        return PAGE_PT[::-1] if self.fixture_class == "rotated" else PAGE_PT

    @property
    def raster_dimensions_px(self) -> tuple[int, int]:
        if self.fixture_class == "rotated":
            return SCAN_PX[::-1]
        if self.fixture_class == "low_quality":
            return SCAN_PX[0] // 2, SCAN_PX[1] // 2
        return SCAN_PX


# Reserved .test domains, fake labelled keys, and the repo's Aadhaar checksum
# test vector. Negatives include a near match for each of the same rules.
FIXTURES = {
    "image-positive": Fixture("image_only", (
        "Synthetic account worksheet",
        "Contact: willow@example.test",
        "api_key=synthetic_demo_6c78b321",
        "Test Aadhaar: 2341 2341 2346",
    ), POSITIVE),
    "image-negative": Fixture("image_only", (
        "Practice inventory worksheet",
        "Contact: willow at example.test",
        "api_key=demo_only",
        "Inventory reference: 2341 2341 2340",
    )),
    "mixed-positive": Fixture("mixed", (
        "Return the completed sample form.",
        "Contact: river@example.test",
        "api_key=synthetic_trial_79d27bc4",
        "Test Aadhaar: 2341 2341 2346",
    ), POSITIVE, title="Sample intake form"),
    "mixed-negative": Fixture("mixed", (
        "Archive the completed sample form.",
        "Contact: river at example.test",
        "api_key=not_used",
        "Archive reference: 2341 2341 2340",
    ), title="Sample archive form"),
    "rotated-positive": Fixture("rotated", (
        "Sample correspondence record",
        "Contact: robin@example.test",
        "api_key=synthetic_mail_73f2bc9d",
        "Test Aadhaar: 2341 2341 2346",
    ), POSITIVE),
    "rotated-negative": Fixture("rotated", (
        "Sample correspondence index",
        "Contact: robin at example.test",
        "api_key=none_today",
        "Folder reference: 2341 2341 2340",
    )),
    "low-quality-positive": Fixture("low_quality", (
        "Synthetic handover note",
        "Contact: hazel@example.test",
        "api_key=synthetic_note_32d9c6ab",
        "Test Aadhaar: 2341 2341 2346",
    ), POSITIVE),
    "low-quality-negative": Fixture("low_quality", (
        "Practice handover reminder",
        "Contact: hazel at example.test",
        "api_key=omit_this",
        "Parcel reference: 2341 2341 2340",
    )),
}


def _scan(fixture: Fixture) -> tuple[bytes, bytes]:
    low_quality = fixture.fixture_class == "low_quality"
    paper, ink = (216, 89) if low_quality else (255, 0)
    image = Image.new("L", SCAN_PX, paper)
    draw = ImageDraw.Draw(image)
    font = ImageFont.load_default(size=42)
    top = 178 if fixture.title else 103
    for index, line in enumerate(fixture.lines):
        draw.text((60, top + 68 * index), line, font=font, fill=ink, anchor="lt")

    if fixture.fixture_class == "rotated":
        # Physical scan rotation, not a PDF /Rotate flag the renderer would honor.
        image = image.transpose(Image.Transpose.ROTATE_90)
    if low_quality:
        image = image.rotate(1.4, resample=Image.Resampling.BICUBIC, fillcolor=paper)
        image = image.filter(ImageFilter.GaussianBlur(0.75)).resize(
            fixture.raster_dimensions_px, Image.Resampling.BILINEAR,
        )
        with BytesIO() as out:
            image.save(out, format="JPEG", quality=39)
            return b"/DCTDecode", out.getvalue()
    return b"/FlateDecode", zlib.compress(image.tobytes())


def _stream(data: bytes, attributes: bytes = b"") -> bytes:
    return b"<< /Length %d %s >>\nstream\n%s\nendstream" % (len(data), attributes, data)


def _title_font() -> tuple[bytes, bytes, bytes]:
    # Embed the same Aileron font that Pillow uses for the scan; PDF viewers
    # therefore need no system font to render or select the separate title.
    font = ImageFont.load_default(size=1000)
    widths = " ".join(str(round(font.getlength(chr(code)))) for code in range(32, 127))
    ascent, descent = font.getmetrics()
    cap_height = -font.getbbox("H", anchor="ls")[1]
    return (
        b"<< /Type /Font /Subtype /TrueType /BaseFont /Aileron-Regular "
        b"/Encoding /WinAnsiEncoding /FirstChar 32 /LastChar 126 /Widths [%s] "
        b"/FontDescriptor 7 0 R >>" % widths.encode("ascii"),
        b"<< /Type /FontDescriptor /FontName /Aileron-Regular /Flags 32 "
        b"/FontBBox [-200 -300 1200 1100] /ItalicAngle 0 /StemV 80 "
        b"/Ascent %d /Descent %d /CapHeight %d /FontFile2 8 0 R >>"
        % (ascent, -descent, cap_height),
        _stream(zlib.compress(font.font_bytes), b"/Filter /FlateDecode /Length1 %d" % len(font.font_bytes)),
    )


def make_pdf(fixture: Fixture) -> bytes:
    """Return a single-page PDF with visible raster content and an optional selectable title."""
    width, height = fixture.page_dimensions_pt
    raster_width, raster_height = fixture.raster_dimensions_px
    image_filter, scan = _scan(fixture)
    commands = b"q\n%d 0 0 %d 0 0 cm\n/Scan Do\nQ\n" % (width, height)
    resources = b"/XObject << /Scan 4 0 R >>"
    if fixture.title:
        title = fixture.title.encode("ascii").replace(b"\\", b"\\\\").replace(b"(", b"\\(").replace(b")", b"\\)")
        resources += b" /Font << /Title 6 0 R >>"
        commands += b"BT /Title 22 Tf 22 %d Td (%s) Tj ET\n" % (height - 36, title)
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 %d %d] "
        b"/Resources << %s >> /Contents 5 0 R >>" % (width, height, resources),
        _stream(scan, b"/Type /XObject /Subtype /Image /Width %d /Height %d "
                      b"/ColorSpace /DeviceGray /BitsPerComponent 8 /Filter %s"
                % (raster_width, raster_height, image_filter)),
        _stream(commands),
    ]
    if fixture.title:
        objects.extend(_title_font())
    pdf = bytearray(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
    offsets = []
    for number, obj in enumerate(objects, 1):
        offsets.append(len(pdf))
        pdf.extend(b"%d 0 obj\n%s\nendobj\n" % (number, obj))
    xref = len(pdf)
    pdf.extend(b"xref\n0 %d\n0000000000 65535 f \n" % (len(objects) + 1))
    for offset in offsets:
        pdf.extend(b"%010d 00000 n \n" % offset)
    pdf.extend(b"trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (len(objects) + 1, xref))
    return bytes(pdf)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, epilog="Example: python fixtures.py mixed-positive -o mixed.pdf")
    parser.add_argument("name", choices=FIXTURES, help="named synthetic PDF")
    parser.add_argument("-o", "--output", type=Path, help="output PDF path (default: binary stdout)")
    args = parser.parse_args()
    pdf = make_pdf(FIXTURES[args.name])
    if args.output is None:
        sys.stdout.buffer.write(pdf)
    else:
        args.output.write_bytes(pdf)


if __name__ == "__main__":
    main()

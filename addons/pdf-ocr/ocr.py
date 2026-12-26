"""Local PDF rasterization and OCR. Native execution belongs in a dedicated process."""

import math
import os
from contextlib import closing, contextmanager
from ctypes import CFUNCTYPE, POINTER, c_int
from hashlib import file_digest
from pathlib import Path
from threading import Lock

import pypdfium2 as pdfium
from pypdfium2 import raw
from tesserocr import OEM, PSM, PyTessBaseAPI

_MAX_INPUT = 512 * 1024
_MAX_PAGES = 4
_MAX_PAGE_PIXELS = 4_000_000
_MAX_PIXELS = 16_000_000
_MAX_TEXT_BYTES = 256 * 1024
_MAX_IMAGE_SIDE = 32_767  # Tesseract's signed 16-bit layout coordinates.
_DPI = 200
_SCALE = _DPI / 72
_RENDER_FLAGS = raw.FPDF_GRAYSCALE | raw.FPDF_ANNOT | raw.FPDF_RENDER_LIMITEDIMAGECACHE
_NATIVE_LOCK = Lock()  # PDFium does not allow concurrent calls, even on different documents.
# tessdata_fast 4.1.0, commit 65727574dfcd264acbb0c3e07860e4e9e9b22185.
_ENG_SHA256 = "7d4322bd2a7749724879683fc3912cb542f19906c83bcc1a52132556427170b2"
_OSD_SHA256 = "9cf5d576fcc47564f11265841e5ca839001e7e6f38ff7f7aacf46d15a96b00ff"


class OcrFailure(Exception):
    """Document processing failed; the code is safe to include in metadata."""

    def __init__(self, code: str) -> None:
        self.code = code
        super().__init__(code)


@contextmanager
def _quiet_native():
    # Native diagnostics bypass Python stderr. Do not run unrelated work in this
    # process while OCR is running; the descriptor is process-wide.
    try:
        inheritable = os.get_inheritable(2)
        with open(os.devnull, "wb", buffering=0) as sink:
            saved_stderr = os.dup(2)
            try:
                os.dup2(sink.fileno(), 2, inheritable=inheritable)
                try:
                    yield
                finally:
                    os.dup2(saved_stderr, 2, inheritable=inheritable)
            finally:
                os.close(saved_stderr)
    except OSError:
        raise OcrFailure("native_io") from None


def _preflight(
    doc: pdfium.PdfDocument, max_pages: int, max_pixels: int, expected_pages: int | None,
) -> list[tuple[int, int]]:
    page_count = len(doc)
    if page_count < 1:
        raise OcrFailure("invalid_pdf")
    if page_count > max_pages:
        raise OcrFailure("page_limit")
    if expected_pages is not None and page_count != expected_pages:
        raise OcrFailure("page_count_mismatch")

    sizes = []
    total_pixels = 0
    for index in range(page_count):
        try:
            width_pt, height_pt = doc.get_page_size(index)
        except pdfium.PdfiumError:
            raise OcrFailure("invalid_pdf") from None
        if not (math.isfinite(width_pt) and width_pt > 0 and math.isfinite(height_pt) and height_pt > 0):
            raise OcrFailure("invalid_pdf")
        # The raster uses these exact rounded dimensions, including PDF /Rotate.
        width, height = math.ceil(width_pt * _SCALE), math.ceil(height_pt * _SCALE)
        pixels = width * height
        total_pixels += pixels
        if (
            width > _MAX_IMAGE_SIDE or height > _MAX_IMAGE_SIDE
            or pixels > _MAX_PAGE_PIXELS or total_pixels > max_pixels
        ):
            raise OcrFailure("pixel_limit")
        sizes.append((width, height))
    return sizes


@CFUNCTYPE(c_int, POINTER(raw.IFSDK_PAUSE))
def _never_pause(_pause):
    return 0


def _set_page_image(doc: pdfium.PdfDocument, index: int, size: tuple[int, int], api: PyTessBaseAPI) -> bool:
    """Set a nonwhite raster as Tesseract input; return false for an all-white page."""
    width, height = size
    try:
        with (
            closing(doc[index]) as page,
            closing(pdfium.PdfBitmap.new_native(width, height, raw.FPDFBitmap_Gray)) as bitmap,
        ):
            if not bitmap.raw:
                raise OcrFailure("render_failed")
            bitmap.fill_rect((255, 255, 255, 255), 0, 0, width, height)
            pause = raw.IFSDK_PAUSE(version=1, NeedToPauseNow=_never_pause)
            try:
                status = raw.FPDF_RenderPageBitmap_Start(bitmap, page, 0, 0, width, height, 0, _RENDER_FLAGS, pause)
                if status != raw.FPDF_RENDER_DONE:
                    raise OcrFailure("render_failed")
            finally:
                raw.FPDF_RenderPage_Close(page)
            if doc.formenv is not None:
                raw.FPDF_FFLDraw(doc.formenv, bitmap, page, 0, 0, width, height, 0, _RENDER_FLAGS)

            # Ignore any alignment bytes beyond the width of each grayscale row.
            pixels = bytes(bitmap.buffer)
            stride = bitmap.stride
            if stride == width:
                white = pixels.count(b"\xff") == width * height
            else:
                white = all(
                    pixels.count(b"\xff", start, start + width) == width
                    for start in range(0, stride * height, stride)
                )
            if white:
                return False

            # Tesseract copies the pixels; PDFium's bitmap can now be released.
            api.SetImageBytes(pixels, width, height, 1, stride)
            api.SetSourceResolution(_DPI)
            return True
    except pdfium.PdfiumError:
        raise OcrFailure("render_failed") from None


def _verify_tessdata(tessdata: Path, orientation: bool) -> None:
    # AUTO_OSD can silently fall back if its separate model cannot be loaded.
    assets = (("eng.traineddata", _ENG_SHA256),)
    if orientation:
        assets += (("osd.traineddata", _OSD_SHA256),)
    try:
        for name, digest in assets:
            with (tessdata / name).open("rb") as model:
                if file_digest(model, "sha256").hexdigest() != digest:
                    raise OcrFailure("tessdata_failed")
    except OSError:
        raise OcrFailure("tessdata_failed") from None


def recognize(
    pdf: bytes,
    tessdata: Path,
    *,
    max_pages: int = _MAX_PAGES,
    max_pixels: int = _MAX_PIXELS,
    expected_pages: int | None = None,
    orientation: bool = True,
) -> tuple[int, list[str]]:
    """Return rendered pixel count and one OCR string per page, or raise OcrFailure.

    Requires pinned tessdata_fast 4.1.0 eng data and, unless orientation is
    disabled for a baseline, osd data. The optional limits can only tighten the
    built-in limits. Empty strings denote all-white rasters; a nonwhite raster
    without recognized text makes the whole document incomplete.
    """
    if len(pdf) > _MAX_INPUT:
        raise OcrFailure("input_limit")
    if max_pages < 1 or max_pixels < 1:
        raise OcrFailure("invalid_limits")
    max_pages = min(max_pages, _MAX_PAGES)
    max_pixels = min(max_pixels, _MAX_PIXELS)

    with _NATIVE_LOCK, _quiet_native():
        try:
            doc = pdfium.PdfDocument(pdf)
        except pdfium.PdfiumError:
            raise OcrFailure("invalid_pdf") from None
        with doc:
            sizes = _preflight(doc, max_pages, max_pixels, expected_pages)
            _verify_tessdata(tessdata, orientation)
            form_type = doc.get_formtype()
            if form_type != raw.FORMTYPE_NONE:
                # Draw AcroForm widget appearances without JavaScript or XFA.
                if form_type != raw.FORMTYPE_ACRO_FORM:
                    raise OcrFailure("render_failed")
                try:
                    doc.init_forms(raw.FPDF_FORMFILLINFO(version=2, xfa_disabled=True))
                except pdfium.PdfiumError:
                    raise OcrFailure("render_failed") from None
            try:
                api = PyTessBaseAPI(
                    path=str(tessdata), lang="eng", oem=OEM.LSTM_ONLY,
                    psm=PSM.AUTO_OSD if orientation else PSM.AUTO,
                )
            except RuntimeError:
                raise OcrFailure("tessdata_failed") from None

            pages = []
            total_pixels = 0
            remaining_bytes = _MAX_TEXT_BYTES
            with api:
                for index, size in enumerate(sizes):
                    width, height = size
                    total_pixels += width * height
                    if not _set_page_image(doc, index, size, api):
                        pages.append("")
                        continue
                    try:
                        if not api.Recognize():
                            raise OcrFailure("recognize_failed")
                        text = api.GetUTF8Text()
                    except (RuntimeError, UnicodeDecodeError):
                        raise OcrFailure("recognize_failed") from None
                    finally:
                        api.Clear()
                    if not text or text.isspace():
                        raise OcrFailure("nonblank_no_text")
                    if len(text) > remaining_bytes:
                        raise OcrFailure("output_limit")
                    remaining_bytes -= len(text) if text.isascii() else len(text.encode("utf-8"))
                    if remaining_bytes < 0:
                        raise OcrFailure("output_limit")
                    pages.append(text)
            return total_pixels, pages

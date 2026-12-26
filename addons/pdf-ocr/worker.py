"""Read one OCR request from stdin and write one JSON response to stdout."""

import json
import os
from pathlib import Path
from struct import Struct
import sys
from typing import BinaryIO

_HEADER = Struct("!II")
_LIMIT_FAILURES = {"input_limit", "page_limit", "pixel_limit", "output_limit"}
_UNAVAILABLE_FAILURES = {"native_io", "tessdata_failed"}


def _process(stream: BinaryIO, tessdata: Path) -> dict:
    from ocr import _MAX_INPUT, _MAX_PAGES, _MAX_PIXELS, OcrFailure, recognize

    header = stream.read(_HEADER.size)
    if len(header) != _HEADER.size:
        return {"error": "incomplete"}
    expected_pages, max_pixels = _HEADER.unpack(header)
    if expected_pages > _MAX_PAGES or not 0 < max_pixels <= _MAX_PIXELS:
        return {"error": "limit"}
    if expected_pages == 0:
        return {"error": "incomplete"}
    pdf = stream.read(_MAX_INPUT + 1)
    if len(pdf) > _MAX_INPUT:
        return {"error": "limit"}
    if not pdf:
        return {"error": "incomplete"}
    try:
        pixels, pages = recognize(pdf, tessdata, expected_pages=expected_pages, max_pixels=max_pixels)
    except OcrFailure as failure:
        if failure.code in _LIMIT_FAILURES:
            return {"error": "limit"}
        if failure.code in _UNAVAILABLE_FAILURES:
            return {"error": "unavailable"}
        return {"error": "incomplete"}
    return {"pixels": pixels, "pages": pages}


def main() -> None:
    # Give the protocol a private descriptor before importing native bindings;
    # neither their diagnostics nor a traceback should reach the client or logs.
    with os.fdopen(os.dup(sys.stdout.fileno()), "wb") as reply, open(os.devnull, "wb") as sink:
        os.dup2(sink.fileno(), sys.stdout.fileno())
        os.dup2(sink.fileno(), sys.stderr.fileno())
        try:
            if len(sys.argv) != 2 or not (tessdata := Path(sys.argv[1])).is_absolute():
                response = {"error": "unavailable"}
            else:
                response = _process(sys.stdin.buffer, tessdata)
        except (ImportError, MemoryError, OSError):
            response = {"error": "unavailable"}
        reply.write(json.dumps(response, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))


if __name__ == "__main__":
    main()

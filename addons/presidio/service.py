"""Local PII recognition over a private Unix socket."""

import argparse
from contextlib import contextmanager
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler
import json
import logging
import os
from pathlib import Path
import re
import signal
from socketserver import UnixStreamServer
import stat
import sys
from threading import Thread

MODEL_NAMES = ("en_core_web_sm", "en_core_web_lg", "en_core_web_trf")
PERSON_NAME = "person_name"
MEDICATION_REQUEST = "medication_request"
CONTEXTUAL_LABELS = frozenset(("date_of_birth", "postal_address", MEDICATION_REQUEST))
PHONE_REGIONS = ("US", "GB", "DE", "FR", "IL", "IN", "CA", "BR", "AU", "NZ", "JP", "CN")
PRESIDIO_ENTITIES = {PERSON_NAME: "PERSON", "phone": "PHONE_NUMBER", "iban": "IBAN_CODE"}

# Only the value is returned. Require an immediate label on the same line;
# a bare passport, account, routing or document reference is not sufficient.
US = r"(?:U\.?S\.?(?:A\.?)?|United[ \t]+States)"


def _labeled_value(label, value):
    return re.compile(
        rf"(?<![\w-])(?:{label})(?:[ \t]+(?:number|no\.?|id))?"
        rf"(?:[ \t]+is\b)?(?:[ \t]*[:=#-][ \t]*(?:#[ \t]*)?|[ \t]+)"
        rf"(?P<value>{value})(?!\w|[./-][0-9])",
        re.IGNORECASE,
    )


STRUCTURED_PATTERNS = {
    "us_bank_account": _labeled_value(
        rf"(?:(?:{US}[ \t]+)?(?:bank|checking|savings)[ \t]+|{US}[ \t]+)(?:account|acct\.?)",
        r"[0-9]{8,17}",
    ),
    "us_passport": _labeled_value(rf"{US}[ \t]+passport", r"(?:[0-9]{9}|(?a:[A-Z])[0-9]{8})"),
    "in_passport": _labeled_value(
        r"(?:Indian|India|IN)[ \t]+passport", r"(?a:[A-Z])[1-9][0-9][ \t]?[0-9]{4}[1-9]",
    ),
}
SUPPORTED_LABELS = CONTEXTUAL_LABELS | PRESIDIO_ENTITIES.keys() | STRUCTURED_PATTERNS.keys()
MAX_FIELDS = 256
MAX_TEXT_BYTES = 262_144
MAX_FINDINGS = 4096
# JSON can encode one ASCII byte (e.g. a control character) as six bytes.
# Reserve per-field framing for all nine labels as well.
MAX_BODY_BYTES = MAX_TEXT_BYTES * 6 + MAX_FIELDS * 256
# Keep in step with the gateway's nonblocking NLP semaphore.
MAX_CONCURRENT_JOBS = 2
_BUSY_BODY = b'{"error":"analyzer busy"}'
_BUSY_RESPONSE = (
    "HTTP/1.1 503 Service Unavailable\r\n"
    "Connection: close\r\n"
    "Content-Type: application/json\r\n"
    f"Content-Length: {len(_BUSY_BODY)}\r\n\r\n"
).encode("ascii") + _BUSY_BODY


class RequestError(Exception):
    def __init__(self, status, message):
        super().__init__(message)
        self.status = status


class LocalAnalyzer:
    # Keep the former Presidio engine's threshold; recognizers perform their
    # own validation. Contextual and label-anchored rules are boolean decisions.
    default_score_threshold = 0.0

    def __init__(self, pipeline, recognizers, artifacts_type, contextual_analyze):
        self.pipeline = pipeline
        self.recognizers = recognizers
        self.artifacts_type = artifacts_type
        self.contextual_analyze = contextual_analyze
        # The small and large profiles embed tok2vec in NER; the transformer
        # profile uses a shared transformer component upstream of NER.
        self.ner_only_disable = [name for name in pipeline.pipe_names if name not in ("ner", "transformer")]

    def analyze(self, text, labels):
        matches = []
        for label in labels - {PERSON_NAME}:
            if label in self.recognizers:
                matches.extend(self._presidio_matches(text, label))
            elif label in STRUCTURED_PATTERNS:
                matches.extend((label, *match.span("value")) for match in STRUCTURED_PATTERNS[label].finditer(text))

        contextual = labels & CONTEXTUAL_LABELS
        if PERSON_NAME in labels or MEDICATION_REQUEST in contextual:
            # Release dynamic vocabulary entries after both consumers have
            # extracted offsets. Never return a Doc or Span from this zone.
            with self.pipeline.memory_zone():
                disable = () if MEDICATION_REQUEST in contextual else self.ner_only_disable
                doc = self.pipeline(text, disable=disable)
                if PERSON_NAME in labels:
                    # The pinned English models use the PERSON label directly.
                    # No lemma or token context is required by SpacyRecognizer.
                    artifacts = self.artifacts_type(
                        entities=doc.ents, tokens=doc, tokens_indices=[], lemmas=[], nlp_engine=None, language="en",
                    )
                    matches.extend(self._presidio_matches(text, PERSON_NAME, artifacts))
                if contextual:
                    matches.extend(self.contextual_analyze(text, doc, contextual))
        elif contextual:
            matches.extend(self.contextual_analyze(text, None, contextual))
        return matches

    def _presidio_matches(self, text, label, artifacts=None):
        results = self.recognizers[label].analyze(text, [PRESIDIO_ENTITIES[label]], nlp_artifacts=artifacts)
        return ((label, result.start, result.end) for result in results if result.score > self.default_score_threshold)


def load_analyzer(model):
    """Load one installed, pinned spaCy model and the enabled local recognizers."""
    if model not in MODEL_NAMES:
        raise ValueError("unsupported model")

    import spacy
    from contextual import analyze as contextual_analyze
    from presidio_analyzer.nlp_engine import NlpArtifacts
    from presidio_analyzer.predefined_recognizers import IbanRecognizer, PhoneRecognizer, SpacyRecognizer
    from regex import ASCII, IGNORECASE

    if not spacy.util.is_package(model):
        raise RuntimeError("model wheel is not installed")
    spacy.require_cpu()
    pipeline = spacy.load(model)
    recognizers = {
        PERSON_NAME: SpacyRecognizer(supported_entities=["PERSON"]),
        "phone": PhoneRecognizer(supported_regions=PHONE_REGIONS, leniency=1),
        # Require full country-specific structure as well as the checksum.
        "iban": IbanRecognizer(exact_match=True, regex_flags=ASCII | IGNORECASE),
    }
    return LocalAnalyzer(pipeline, recognizers, NlpArtifacts, contextual_analyze)


def _invalid_request():
    return RequestError(HTTPStatus.BAD_REQUEST, "invalid request")


def _validate_fields(fields):
    if not isinstance(fields, list):
        raise _invalid_request()
    if len(fields) > MAX_FIELDS:
        raise RequestError(HTTPStatus.REQUEST_ENTITY_TOO_LARGE, "too many fields")

    text_bytes = 0
    for field in fields:
        if not isinstance(field, dict) or field.keys() != {"text", "entities"}:
            raise _invalid_request()
        text, entities = field["text"], field["entities"]
        if not isinstance(text, str) or not isinstance(entities, list):
            raise _invalid_request()
        if len(entities) > len(SUPPORTED_LABELS):
            raise RequestError(HTTPStatus.REQUEST_ENTITY_TOO_LARGE, "too many entities")
        for entity in entities:
            if not isinstance(entity, str):
                raise _invalid_request()
            if entity not in SUPPORTED_LABELS:
                raise RequestError(HTTPStatus.UNPROCESSABLE_ENTITY, "unsupported entity")
        try:
            text_bytes += len(text) if text.isascii() else len(text.encode("utf-8"))
        except UnicodeEncodeError:
            raise _invalid_request() from None
        if text_bytes > MAX_TEXT_BYTES:
            raise RequestError(HTTPStatus.REQUEST_ENTITY_TOO_LARGE, "too much text")


def _byte_offsets(text, spans):
    if text.isascii():
        return spans
    offsets = {}
    prev = offset = 0
    for pos in sorted({pos for start, end, _ in spans for pos in (start, end)}):
        offset += len(text[prev:pos].encode("utf-8"))
        offsets[pos] = offset
        prev = pos
    return ((offsets[start], offsets[end], label) for start, end, label in spans)


def analyze_fields(analyzer, fields):
    """Analyze entire requested fields and return ordered UTF-8 byte spans."""
    _validate_fields(fields)
    result = []
    findings = 0
    for field in fields:
        text = field["text"]
        if not text or not field["entities"]:
            result.append([])
            continue

        labels = frozenset(field["entities"])
        matches = analyzer.analyze(text, labels)
        findings += len(matches)
        if findings > MAX_FINDINGS:
            raise RequestError(HTTPStatus.REQUEST_ENTITY_TOO_LARGE, "too many findings")
        spans = sorted({(start, end, label) for label, start, end in matches})
        if any(label not in labels or not 0 <= start < end <= len(text) for start, end, label in spans):
            raise RuntimeError("invalid analyzer finding")
        result.append([
            {"entity": label, "start": start, "end": end}
            for start, end, label in _byte_offsets(text, spans)
        ])
    return result


def _unique_object(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise _invalid_request()
    return obj


class AnalyzeHandler(BaseHTTPRequestHandler):
    def __init__(self, request, client_address, server, analyzer):
        self.analyzer = analyzer
        super().__init__(request, client_address, server)

    def log_message(self, format, *args):
        pass

    def send_error(self, code, message=None, explain=None):
        # BaseHTTPRequestHandler may put an invalid request line into its error.
        self._send_json(code, {"error": "invalid HTTP request"})

    def _send_json(self, status, result):
        body = json.dumps(result, separators=(",", ":")).encode("utf-8")
        self.close_connection = True
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def _read_fields(self):
        lengths = self.headers.get_all("Content-Length", [])
        if self.headers.get_all("Transfer-Encoding") or len(lengths) > 1:
            raise _invalid_request()
        if not lengths:
            raise RequestError(HTTPStatus.LENGTH_REQUIRED, "content length required")
        length = lengths[0]
        if not length.isascii() or not length.isdecimal():
            raise _invalid_request()
        if len(length) > len(str(MAX_BODY_BYTES)):
            raise RequestError(HTTPStatus.REQUEST_ENTITY_TOO_LARGE, "request too large")
        length = int(length)
        if length > MAX_BODY_BYTES:
            raise RequestError(HTTPStatus.REQUEST_ENTITY_TOO_LARGE, "request too large")
        body = self.rfile.read(length)
        if len(body) != length:
            raise _invalid_request()
        try:
            request = json.loads(body.decode("utf-8"), object_pairs_hook=_unique_object)
        except (UnicodeDecodeError, ValueError, RecursionError):
            raise _invalid_request() from None
        if not isinstance(request, dict) or request.keys() != {"fields"}:
            raise _invalid_request()
        return request["fields"]

    def do_POST(self):
        if self.path != "/analyze":
            self._send_json(HTTPStatus.NOT_FOUND, {"error": "unknown endpoint"})
            return
        try:
            result = analyze_fields(self.analyzer, self._read_fields())
        except RequestError as error:
            self._send_json(error.status, {"error": str(error)})
        except Exception:
            self._send_json(HTTPStatus.INTERNAL_SERVER_ERROR, {"error": "analysis failed"})
        else:
            self._send_json(HTTPStatus.OK, {"fields": result})


class AnalyzeServer(UnixStreamServer):
    def __init__(self, socket_path, analyzers):
        # Only the accepting thread updates these slots. A live thread owns its
        # analyzer until it finishes, even if the gateway disconnects first.
        self._workers = [(analyzer, None) for analyzer in analyzers]
        super().__init__(socket_path, AnalyzeHandler, bind_and_activate=False)

    def get_request(self):
        connection, address = super().get_request()
        connection.settimeout(5)
        return connection, address

    def process_request(self, request, client_address):
        for index, (analyzer, worker) in enumerate(self._workers):
            if worker is None or not worker.is_alive():
                worker = Thread(target=self._run_request, args=(request, client_address, analyzer))
                worker.start()
                self._workers[index] = analyzer, worker
                return

        # Reject before reading any bytes or starting another thread. A client
        # that cannot accept the small reply immediately gets a closed socket.
        try:
            request.setblocking(False)
            request.sendall(_BUSY_RESPONSE)
        except OSError:
            pass
        finally:
            self.shutdown_request(request)

    def _run_request(self, request, client_address, analyzer):
        try:
            self.RequestHandlerClass(request, client_address, self, analyzer)
        except Exception:
            self.handle_error(request, client_address)
        finally:
            self.shutdown_request(request)

    def handle_error(self, request, client_address):
        # Disconnected clients and parser errors must not dump request details.
        pass

    def server_close(self):
        super().server_close()
        for _, worker in self._workers:
            if worker is not None:
                worker.join()


@contextmanager
def open_server(socket_path, analyzers):
    """Bind a 0600 socket in a preexisting private directory owned by this UID."""
    path = Path(socket_path)
    directory = path.parent.resolve(strict=True)
    info = directory.stat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
        raise PermissionError("socket directory must be private and owned by the service UID")
    path = directory / path.name

    with AnalyzeServer(str(path), analyzers) as server:
        # Do not remove an existing path: it could belong to another service.
        old_umask = os.umask(0o177)
        try:
            server.server_bind()
        finally:
            os.umask(old_umask)
        try:
            path.chmod(0o600)
            server.server_activate()
            yield server
        finally:
            path.unlink()


def _terminate(_signum, _frame):
    raise KeyboardInterrupt


def main():
    parser = argparse.ArgumentParser(
        description="Local Presidio and contextual PII detection.",
        epilog="Install the model before running: uv sync --locked --python 3.12 --extra sm (or --extra lg or trf).",
    )
    parser.add_argument("--socket", required=True, help="Unix socket path inside an owned 0700 directory")
    parser.add_argument("--model", choices=MODEL_NAMES, default=MODEL_NAMES[0])
    args = parser.parse_args()

    logging.captureWarnings(True)
    logging.disable()
    signal.signal(signal.SIGTERM, _terminate)
    try:
        # Each worker needs a private pipeline: spaCy's memory zone mutates
        # the vocabulary and frees its temporary allocations on exit.
        analyzers = tuple(load_analyzer(args.model) for _ in range(MAX_CONCURRENT_JOBS))
    except Exception:
        print("Could not initialize local PII analysis; check the model and dependencies installed by uv sync --locked.",
              file=sys.stderr)
        return 1
    try:
        with open_server(args.socket, analyzers) as server:
            server.serve_forever()
    except KeyboardInterrupt:
        return 0
    except OSError:
        print("Could not serve on the Unix socket; check its private directory and ensure the path is unused.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

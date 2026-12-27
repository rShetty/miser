from concurrent.futures import ThreadPoolExecutor
import contextlib
from http.client import HTTPConnection, HTTPResponse
from importlib.util import find_spec
from io import StringIO
import json
from pathlib import Path
import socket
import stat
import tempfile
from threading import Event, Thread
import unittest

from service import (
    MAX_BODY_BYTES,
    MAX_FIELDS,
    MAX_FINDINGS,
    MAX_TEXT_BYTES,
    MODEL_NAMES,
    SUPPORTED_LABELS,
    analyze_fields,
    load_analyzer,
    open_server,
)


class LocalConnection(HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.host)


class SyntheticAnalyzer:
    def __init__(self, calls=None):
        self.calls = [] if calls is None else calls

    def analyze(self, text, labels):
        self.calls.append((text, labels))
        if text == "Synthetic failure input":
            raise RuntimeError(text)
        if text == "x":
            return [("person_name", 0, 1)] * (MAX_FINDINGS + 1)
        samples = (("person_name", "Núria Vidal"), ("person_name", "Avery Reed"), ("phone", "+442079460958"))
        return [(label, text.index(value), text.index(value) + len(value))
                for label, value in samples if label in labels and value in text]


def field(text, *entities):
    return {"text": text, "entities": list(entities)}


class ServiceTests(unittest.TestCase):
    def setUp(self):
        directory = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="miser-presidio-")))
        self.path = directory / "analyzer.sock"
        self.calls = []
        self.analyzers = (SyntheticAnalyzer(self.calls), SyntheticAnalyzer(self.calls))
        self.server = self.enterContext(open_server(self.path, self.analyzers))
        self.thread = Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.01})
        self.thread.start()
        self.addCleanup(self.thread.join)
        self.addCleanup(self.server.shutdown)

    def post(self, fields=None, *, body=None, headers=None, path="/analyze", timeout=3):
        if body is None:
            body = json.dumps({"fields": fields}).encode("utf-8")
        conn = LocalConnection(str(self.path), timeout=timeout)
        try:
            conn.request("POST", path, body=body, headers=headers or {})
            response = conn.getresponse()
            return response.status, json.loads(response.read())
        finally:
            conn.close()

    def test_full_fields_with_utf8_boundaries_and_empty_positions(self):
        text = "🧪 Québec: Núria Vidal called +442079460958 for Avery Reed."
        status, result = self.post([
            field("do not analyze this"), field(text, "phone", "person_name"), field("", "person_name"),
        ])
        self.assertEqual(status, 200)
        self.assertEqual(self.calls, [(text, {"person_name", "phone"})])
        self.assertEqual(result["fields"], [[], expected(text, (
            ("person_name", "Núria Vidal"), ("phone", "+442079460958"), ("person_name", "Avery Reed"),
        )), []])

    def test_rejects_unsupported_labels_before_any_inference(self):
        status, result = self.post([
            field("Núria Vidal", "person_name"), field("sensitive sample", "unsupported_label"),
        ])
        self.assertEqual(status, 422)
        self.assertIn("unsupported entity", result["error"])
        self.assertEqual(self.calls, [])

    def test_input_bounds_apply_before_inference(self):
        for fields in ([field("")] * (MAX_FIELDS + 1),
                       [field("text", *(["phone"] * (len(SUPPORTED_LABELS) + 1)))],
                       [field("é" * (MAX_TEXT_BYTES // 2), "person_name"), field("x", "person_name")]):
            with self.subTest(count=len(fields)):
                self.assertEqual(self.post(fields)[0], 413)
        self.assertEqual(self.calls, [])

    def test_body_and_finding_bounds_return_no_partial_results(self):
        status, _ = self.post(body=b"", headers={"Content-Length": str(MAX_BODY_BYTES + 1)})
        self.assertEqual(status, 413)
        self.assertEqual(self.calls, [])
        status, result = self.post([field("Núria Vidal", "person_name"), field("x", "person_name")])
        self.assertEqual(status, 413)
        self.assertNotIn("fields", result)

    def test_invalid_wire_json_is_rejected_before_inference(self):
        for body in (
            b'{"fields": [',
            b'{"fields":[{"text":"\xff","entities":["phone"]}]}',
            b'{"fields":[],"fields":[]}',
            b'{"fields":[{"text":"x","text":"y","entities":["phone"]}]}',
            b'{"fields":[{"text":"x","entities":"phone"}]}',
            b'{"fields":[{"text":"x","entities":[7]}]}',
            b'{"fields":[{"text":"x","entities":["phone"],"hints":[]}]}',
        ):
            with self.subTest(body=body):
                self.assertEqual(self.post(body=body), (400, {"error": "invalid request"}))
        self.assertEqual(self.calls, [])

    def test_protocol_errors_do_not_echo_or_log_request_details(self):
        stderr = StringIO()
        with contextlib.redirect_stderr(stderr):
            malformed = b'{"fields":[{"text":"\\ud800","entities":["person_name"]}]}'
            self.assertEqual(self.post(body=malformed), (400, {"error": "invalid request"}))
            # Unknown routes close without reading a body. Probe the route
            # without racing that close against a separate body write.
            self.assertEqual(self.post(body=b"", path="/synthetic-private-value"),
                             (404, {"error": "unknown endpoint"}))
            self.assertEqual(self.post([field("Synthetic failure input", "person_name")]),
                             (500, {"error": "analysis failed"}))
        self.assertEqual(stderr.getvalue(), "")

    def test_socket_is_private_and_an_existing_listener_is_not_replaced(self):
        self.assertEqual(stat.S_IMODE(self.path.stat().st_mode), 0o600)
        with self.assertRaises(OSError):
            with open_server(self.path, self.analyzers):
                self.fail("a second service replaced the bound socket")
        self.assertEqual(self.post([]), (200, {"fields": []}))

    def test_load_sheds_before_reading_when_both_analyzers_are_busy(self):
        first_entered, second_entered, release = Event(), Event(), Event()

        def pause(entered):
            entered.set()
            if not release.wait(8):
                raise RuntimeError("synthetic work was not released")
            return []

        self.analyzers[0].analyze = lambda *_: pause(first_entered)
        self.analyzers[1].analyze = lambda *_: pause(second_entered)
        with ThreadPoolExecutor(max_workers=2) as clients:
            first = clients.submit(self.post, [field("synthetic work A", "person_name")], timeout=8)
            try:
                self.assertTrue(first_entered.wait(2))
                second = clients.submit(self.post, [field("synthetic work B", "person_name")], timeout=8)
                self.assertTrue(second_entered.wait(2))
                # No request bytes: overload must be reported before reading a body.
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
                    client.settimeout(2)
                    client.connect(str(self.path))
                    with HTTPResponse(client) as response:
                        response.begin()
                        self.assertEqual(response.status, 503)
                        self.assertEqual(json.loads(response.read()), {"error": "analyzer busy"})
            finally:
                release.set()
            for accepted in (first, second):
                self.assertEqual(accepted.result(), (200, {"fields": [[]]}))


def expected(text, mentions):
    findings = []
    for label, value in mentions:
        start = len(text[:text.index(value)].encode("utf-8"))
        findings.append({"entity": label, "start": start, "end": start + len(value.encode("utf-8"))})
    return findings


class InstalledProfileTests(unittest.TestCase):
    def test_structured_recognizers_with_installed_profiles(self):
        profiles = [model for model in MODEL_NAMES if find_spec(model) is not None]
        if not profiles:
            self.skipTest("install a pinned spaCy model profile")
        text = ("🧪 Québec — phone: +442079460958; AU reception: 02 5550 1234; "
                "IBAN: DE02 9900 0001 0000 4020 19; checking account: 00008471395261; "
                "U.S. passport no. A98007642; Indian passport: T98 00374.")
        positive = (
            ("phone", "+442079460958"), ("phone", "02 5550 1234"),
            ("iban", "DE02 9900 0001 0000 4020 19"), ("us_bank_account", "00008471395261"),
            ("us_passport", "A98007642"), ("in_passport", "T98 00374"),
        )
        labels = tuple(dict.fromkeys(label for label, _ in positive))
        negative = [
            field("The number +1 000-555-0199 does not exist.", "phone"),
            field("IBAN: DE02 9900 0001 0000 4020 18; alternative GB00TEMPLATE0000.", "iban"),
            field("US bank account migration ticket 00008471395261; routing number: 000000000.", "us_bank_account"),
            field("U.S. passport renewal form A98007642; Indian passport: T9800374.", "us_passport"),
            field("Indian passport office reference T9800374; U.S. passport: A98007642.", "in_passport"),
            field("Indian passport: T98003740; Indian passport: İ9800374.", "in_passport"),
        ]
        for model in profiles:
            with self.subTest(model=model):
                analyzer = load_analyzer(model)
                self.assertEqual(analyze_fields(analyzer, [field(text, *labels)]), [expected(text, positive)])
                self.assertEqual(
                    analyze_fields(analyzer, [field(text, "iban", "iban"), field(text, "us_passport")]),
                    [expected(text, (positive[2],)), expected(text, (positive[4],))],
                )
                self.assertEqual(analyze_fields(analyzer, negative), [[] for _ in negative])
                del analyzer


class SocketPathTests(unittest.TestCase):
    def test_rejects_shared_directory_and_cleans_up_private_socket(self):
        with tempfile.TemporaryDirectory(prefix="miser-presidio-") as directory:
            directory = Path(directory)
            path = directory / "analyzer.sock"
            analyzers = (SyntheticAnalyzer(), SyntheticAnalyzer())
            directory.chmod(0o750)
            with self.assertRaises(PermissionError):
                with open_server(path, analyzers):
                    self.fail("service listened in a shared directory")
            self.assertFalse(path.exists())
            directory.chmod(0o700)
            with open_server(path, analyzers):
                self.assertTrue(path.is_socket())
            self.assertFalse(path.exists())


if __name__ == "__main__":
    unittest.main()

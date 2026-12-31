import asyncio
import json
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import tapekeep_sdk as tk


class Receiver(BaseHTTPRequestHandler):
    def do_POST(self):
        data = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.requests.append((self.path, self.headers, json.loads(data)))
        self.send_response(self.server.status)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(self.server.reply).encode())

    def log_message(self, *args):
        pass


class SDKTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.http = ThreadingHTTPServer(("127.0.0.1", 0), Receiver)
        cls.worker = threading.Thread(target=cls.http.serve_forever)
        cls.worker.start()
        cls.url = "http://127.0.0.1:%s" % cls.http.server_port

    @classmethod
    def tearDownClass(cls):
        cls.http.shutdown()
        cls.worker.join()
        cls.http.server_close()

    def setUp(self):
        self.http.requests = []
        self.http.status = 200
        self.http.reply = {}
        tk.init(url=self.url, token="archive-token", service="app",
                repo="github.com/acme/repo", redact=lambda text: text.replace("Acme", "[company]"))

    def spans(self):
        self.assertTrue(tk.flush())
        spans = []
        for path, headers, body in self.http.requests:
            self.assertEqual(path, "/v1/traces")
            self.assertEqual(headers["Authorization"], "Bearer archive-token")
            self.assertEqual(headers["X-Tapekeep-Protocol"], "1")
            group = body["resourceSpans"][0]
            spans.extend(group["scopeSpans"][0]["spans"])
        return spans

    def test_nested_decorator_and_context_manager(self):
        @tk.trace(kind="agent")
        def answer(private_argument):
            with tk.span("predict", kind="llm", model="gpt-4o") as call:
                self.assertIs(tk.current_span(), call)
                call.first_token()
                first = call.attributes["gen_ai.response.time_to_first_token"]
                call.first_token()
                self.assertEqual(call.attributes["gen_ai.response.time_to_first_token"], first)
                call.usage(input_tokens=100, output_tokens=7, cache_read_tokens=30, cost_usd=0.004)
            return private_argument

        self.assertEqual(answer("not collected"), "not collected")
        self.assertIsNone(tk.current_span())
        child, root = self.spans()
        self.assertEqual(len(self.http.requests), 1)
        self.assertNotIn("not collected", json.dumps(root))
        self.assertNotIn("parentSpanId", root)
        self.assertEqual(child["parentSpanId"], root["spanId"])
        self.assertEqual(child["traceId"], root["traceId"])
        self.assertRegex(child["traceId"], "^[0-9a-f]{32}$")
        self.assertRegex(child["spanId"], "^[0-9a-f]{16}$")
        self.assertGreaterEqual(int(child["endTimeUnixNano"]), int(child["startTimeUnixNano"]))
        attrs = {a["key"]: a["value"] for a in child["attributes"]}
        self.assertEqual(attrs["gen_ai.operation.name"]["stringValue"], "chat")
        self.assertEqual(attrs["gen_ai.usage.cost_usd"]["doubleValue"], 0.004)
        self.assertEqual(attrs["gen_ai.usage.input_tokens"]["intValue"], "100")
        self.assertGreaterEqual(attrs["gen_ai.response.time_to_first_token"]["doubleValue"], 0)

    def test_concurrent_tasks_and_exceptions(self):
        @tk.trace("outer", kind="agent")
        async def outer():
            await asyncio.sleep(0)
            with tk.span("tool", kind="tool"):
                await asyncio.sleep(0)
                raise ValueError("private payload")

        async def run():
            return await asyncio.gather(outer(), outer(), return_exceptions=True)

        self.assertTrue(all(isinstance(e, ValueError) for e in asyncio.run(run())))
        spans = self.spans()
        parents = {s["traceId"]: s["spanId"] for s in spans if s["name"] == "outer"}
        self.assertEqual(len(parents), 2)
        for span in spans:
            self.assertEqual(span["status"]["code"], 2)
            self.assertNotIn("private payload", json.dumps(span))
            if span["name"] == "tool":
                self.assertEqual(span["parentSpanId"], parents[span["traceId"]])

    def test_redaction_before_enqueue_and_score(self):
        with tk.span("Acme lookup", attributes={
            "api_key": "key-value", "text": "Authorization: Bearer raw-value",
            "note": "archive-token sk-secretcode tk_adm_sensitive", "nested": {"password": "inner-value"}
        }):
            pass
        encoded = json.dumps(self.spans())
        for secret in ("key-value", "raw-value", "archive-token", "sk-secretcode", "tk_adm_sensitive", "inner-value", "Acme"):
            self.assertNotIn(secret, encoded)
        self.assertIn("[company]", encoded)
        self.assertIn("[REDACTED]", encoded)
        self.http.reply = {"score_uid": "scr_a"}
        self.assertEqual(tk.score("ses_1", "quality", 0.75, event_uid="evt_a",
                                  label="ok", comment="Bearer private"), self.http.reply)
        path, headers, body = self.http.requests[-1]
        self.assertEqual(path, "/v1/scores")
        self.assertEqual(headers["Authorization"], "Bearer archive-token")
        self.assertEqual(body, dict(session_uid="ses_1", event_uid="evt_a", source="api",
                                    name="quality", label="ok", value_num=0.75, comment="[REDACTED]"))

    def test_split_receiver_has_no_archive_token(self):
        tk.init(url=self.url, token="private", otlp_url=self.url + "/collector")
        with tk.span("root"):
            pass
        self.assertTrue(tk.flush())
        path, headers, _ = self.http.requests[0]
        self.assertEqual(path, "/collector/v1/traces")
        self.assertNotIn("Authorization", headers)

    def test_flush_reports_rejections_and_failures(self):
        for status, reply in [(200, {"partialSuccess": {"rejectedSpans": "1"}}), (503, {})]:
            self.http.status, self.http.reply = status, reply
            with tk.span("run"):
                pass
            self.assertFalse(tk.flush())
            self.assertTrue(tk.flush())

    def test_hook_exception_drops_span(self):
        def hook(s):
            if s == "bad":
                raise ValueError()
            return s
        tk.init(self.url, redact=hook)
        with tk.span("bad"):
            pass
        self.assertFalse(tk.flush())
        self.assertEqual(self.http.requests, [])

    def test_only_loopback_can_use_http(self):
        for url in ["http://example.com", "file:///tmp/trace", "https://u:p@example.com"]:
            with self.assertRaises(ValueError):
                tk.init(url)

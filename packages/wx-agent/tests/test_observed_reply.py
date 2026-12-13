"""Closed publisher reply shapes and unknown-write handling. No subprocesses."""
import hashlib
import json
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest import mock

from wx_agent import gateway, gateway_client, observed_reply


CID = "a" * 32
APP = "app_a"
KEY = f"reply-{CID}-9"
QUERY = dict(conversation_id=CID, request_id=KEY, creation_id="b" * 32, delivery_id=9, turn_id="t1")
CREATE = dict(QUERY, token="lease", text="Line one\n合成  ")
RESULT = dict(application_id=APP, conversation_id=CID, request_id=APP + "." + KEY,
              creation_id=QUERY["creation_id"], text_sha256=hashlib.sha256(CREATE["text"].encode()).hexdigest(),
              status="managed_queued", attempt_number=0)


class ObservedReplyTests(unittest.TestCase):
    def test_closed_parameters_and_exact_utf8(self):
        self.assertTrue(observed_reply.valid_params("create_reply_once", CREATE))
        for key, value in (("text", None), ("text", "\ud800"), ("text", "x\n"), ("delivery_id", True),
                           ("delivery_id", 2**63), ("request_id", "app_a." + KEY), ("thread_id", "user"),
                           ("creation_id", "F" * 32), ("creation_id", "x"), ("turn_id", " space ")):
            self.assertFalse(observed_reply.valid_params("create_reply_once", dict(CREATE, **{key: value})))
        self.assertTrue(observed_reply.valid_response("create_reply_once", CREATE, APP, RESULT))
        self.assertFalse(observed_reply.valid_response("create_reply_once", dict(CREATE, text=CREATE["text"].strip()),
                                                       APP, RESULT))
        self.assertFalse(observed_reply.valid_params("reply_result", dict(QUERY, token="lease")))

    def test_read_and_link_shapes_never_weaken_claims(self):
        for state in ("ui_observed", "recipient_confirmed", "indeterminate", "failed", "attempt_recorded"):
            read = dict(RESULT, status=state, attempt_number=1)
            self.assertTrue(observed_reply.valid_response("reply_result", QUERY, APP, read))
            self.assertFalse(observed_reply.valid_response("create_reply_once", CREATE, APP, read))
        for change in ({"application_id": "app_b"}, {"conversation_id": "c" * 32}, {"creation_id": "d" * 32},
                       {"request_id": KEY}, {"text_sha256": "unknown"}, {"attempt_number": False},
                       {"status": "ui_observed", "attempt_number": 2}, {"status": "unknown"},
                       {"text": "should not appear"}, {"evidence": "sensitive"}):
            self.assertFalse(observed_reply.valid_response("reply_result", QUERY, APP, dict(RESULT, **change)))
        link = dict(QUERY, token="lease", reason="Verified")
        done = dict(delivery_id=9, request_id=APP + "." + KEY, decision="reply", status="replied")
        self.assertTrue(observed_reply.valid_response("complete_observed_reply", link, APP, done))
        for change in ({"delivery_id": 9.0}, {"status": "completed"}, {"request_id": KEY}, {"token": "secret"}):
            self.assertFalse(observed_reply.valid_response("complete_observed_reply", link, APP, dict(done, **change)))

    def test_lost_write_and_duplicate_command_fields_are_unknown(self):
        client = SimpleNamespace(wx_cli=Path("/synthetic"), coordinator_root=Path("/synthetic-root"))
        for command in ("complete-observed-reply", *observed_reply.OPERATIONS.values()):
            with mock.patch.object(gateway.local, "command", side_effect=gateway.local.CommandError):
                with self.assertRaisesRegex(gateway.GatewayError, "^result_unknown$"):
                    gateway.Gateway._co(client, "inbox", command)
        with mock.patch.object(gateway.local, "command", return_value='{"status":"bad","status":"ui_observed"}'):
            with self.assertRaisesRegex(gateway.GatewayError, "^result_unknown$"):
                gateway.Gateway._co(client, "inbox", "reply-result")

    def test_untrusted_response_is_bounded_and_never_retried(self):
        with mock.patch.object(gateway_client, "_private_json",
                               return_value=dict(version=1, application_id=APP, token="synthetic",
                                                 command=["/synthetic", "--config", "/synthetic-config", "request"])):
            client = gateway_client.GatewayClient(Path("/test"))
        good = dict(protocol_version=1, id="one", ok=True, result=RESULT)
        for value in (dict(good, protocol_version=True), dict(good, result=dict(RESULT, evidence="private")),
                      dict(protocol_version=1, id="one", ok=False, error={"code": "invalid_params", "path": "private"}),
                      dict(protocol_version=1, id="one", ok=False, error={"code": "secret"})):
            done = SimpleNamespace(stdout=json.dumps(value).encode(), returncode=0)
            with mock.patch.object(gateway_client.subprocess, "run", return_value=done) as run:
                with self.assertRaisesRegex(gateway_client.GatewayUnknown, "^response_unknown$"):
                    client.request("reply_result", QUERY, request_id="one")
                run.assert_called_once()


    def test_explicit_refusals_are_closed_per_method(self):
        self.assertEqual(observed_reply.refusal("reply_result", {"status": "not_found"}), "not_found")
        self.assertEqual(observed_reply.refusal("create_reply_once", {"status": "already_created"}), "already_created")
        self.assertEqual(observed_reply.refusal("complete_observed_reply", {"status": "not_found"}), "not_found")
        for method in ("create_reply_once", "reply_result", "complete_observed_reply"):
            self.assertEqual(observed_reply.refusal(method, {"status": "creation_conflict"}), "creation_conflict")
        for method, value in (("create_reply_once", {"status": "not_found"}),
                              ("reply_result", {"status": "already_created"}),
                              ("complete_observed_reply", {"status": "already_created"}),
                              ("reply_result", {"status": "not_found", "request_id": KEY}),
                              ("reply_result", {"status": "managed_queued"}), ("reply_result", RESULT),
                              ("reply_result", ["not_found"])):
            self.assertIsNone(observed_reply.refusal(method, value))

    def test_client_reports_refusals_as_definite_rejections(self):
        with mock.patch.object(gateway_client, "_private_json",
                               return_value=dict(version=1, application_id=APP, token="synthetic",
                                                 command=["/synthetic", "--config", "/synthetic-config", "request"])):
            client = gateway_client.GatewayClient(Path("/test"))
        for method, params, code in (("reply_result", QUERY, "not_found"),
                                     ("reply_result", QUERY, "creation_conflict"),
                                     ("create_reply_once", CREATE, "already_created"),
                                     ("create_reply_once", CREATE, "creation_conflict")):
            value = dict(protocol_version=1, id="one", ok=False, error={"code": code})
            done = SimpleNamespace(stdout=json.dumps(value).encode(), returncode=1)
            with mock.patch.object(gateway_client.subprocess, "run", return_value=done):
                with self.assertRaises(gateway_client.GatewayRejected) as raised:
                    client.request(method, params, request_id="one")
            self.assertEqual(raised.exception.code, code)
        value = dict(protocol_version=1, id="one", ok=False, error={"code": "already_created"})
        done = SimpleNamespace(stdout=json.dumps(value).encode(), returncode=1)
        with mock.patch.object(gateway_client.subprocess, "run", return_value=done):
            with self.assertRaisesRegex(gateway_client.GatewayUnknown, "^response_unknown$"):
                client.request("reply_result", QUERY, request_id="one")

"""The receipt capability never falls back to a sending or journal-opening path."""
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

from wx_agent import gateway, gateway_client
from wx_agent.application_client import ApplicationClient
from wx_agent.gateway import Gateway, GatewayError, METHOD_SCOPE
from wx_agent.gateway_client import GatewayClient, GatewayRejected, GatewayUnknown


CID = "a" * 32
OTHER = "b" * 32
PIN = {"session_ref": "synthetic:bound", "thread_id": "thread-a"}
TOKEN = "synthetic-test-token"
REQUEST = {"conversation_id": CID, "request_id": "notice-001"}
OBSERVED = {"status": "ui_observed", "attempt_number": 1}


class ReceiptTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.policy = self.root / "policy.json"
        self.entry = {"state_dir": str(self.root / "channel"), "owner": "operator", "expected_epoch": 3}
        self.config = {"version": 1, "application_id": "app_a", "wx_agent": str(self.root / "agent"),
                       "wx_cli": str(self.root / "wx-cli"), "conversation_config": str(self.root / "config"),
                       "coordinator_root": str(self.root / "coordinator"), "conversations": {CID: self.entry}}
        self.grant = {"token_sha256": hashlib.sha256(TOKEN.encode()).hexdigest(),
                      "client_config": str(self.root / "app.json"), "permissions": ["receipt"],
                      "session_bindings": {CID: PIN.copy()}}
        self.save()
        patch = mock.patch.object(ApplicationClient, "_run")
        self.run = patch.start()
        self.addCleanup(patch.stop)
        self.run.return_value = subprocess.CompletedProcess([], 0, json.dumps(OBSERVED), "")

    def save(self):
        for file, data in ((self.policy, {"version": 1, "applications": {"app_a": self.grant}}),
                           (self.root / "app.json", self.config)):
            file.write_text(json.dumps(data))
            file.chmod(0o600)

    def request(self, method="receipt", params=REQUEST, **extra):
        envelope = {"protocol_version": 1, "id": "call-1", "application_id": "app_a",
                    "token": TOKEN, "method": method, "params": params}
        return Gateway(self.policy).handle({**envelope, **extra})

    def test_one_command_uses_only_configured_route_session_and_publisher(self):
        self.assertEqual(self.request(), {"protocol_version": 1, "id": "call-1", "ok": True, "result": OBSERVED})
        self.run.assert_called_once_with(
            [self.config["wx_cli"], "coordinator", "--state-dir", self.config["coordinator_root"],
             "receipt", "--conversation-id", CID, "--channel-state-dir", self.entry["state_dir"],
             "--owner", "operator", "--expected-epoch", "3", "--session-ref", PIN["session_ref"],
             "--publisher", "app_a", "--request-id", "app_a.notice-001"], None, 30)

    def test_scope_does_not_grant_any_other_method_or_local_operator_lookup(self):
        for method in set(METHOD_SCOPE) - {"receipt"}:
            with self.subTest(method=method):
                self.assertEqual(self.request(method)["error"]["code"], "permission_denied")
        for method in ("owner-receipt", "owner_receipt"):
            self.assertEqual(self.request(method)["error"]["code"], "method_denied")
        self.grant["permissions"] = ["inbox", "send", "result"]
        self.save()
        self.assertEqual(self.request()["error"]["code"], "permission_denied")
        self.run.assert_not_called()

    def test_rejects_unpinned_unauthorized_or_overridden_request(self):
        for key in ("owner", "expected_epoch", "session_ref", "thread_id", "publisher", "channel_state_dir",
                    "state_dir", "channel_id", "application_id", "text", "driver"):
            self.assertEqual(self.request(params={**REQUEST, key: "override"})["error"]["code"], "invalid_params")
        for params in ({}, {"conversation_id": CID}, {**REQUEST, "request_id": None},
                       {**REQUEST, "request_id": "app_a.notice-001"}, {**REQUEST, "conversation_id": OTHER}):
            self.assertFalse(self.request(params=params)["ok"])
        self.assertEqual(self.request(token="wrong")["error"]["code"], "auth_failed")
        self.grant["session_bindings"] = {OTHER: PIN}
        self.save()
        self.assertEqual(self.request()["error"]["code"], "conversation_out_of_scope")
        for malformed in ({"session_ref": "bound"}, {"thread_id": "thread"}, {**PIN, "session_ref": ""}):
            self.grant["session_bindings"] = {CID: malformed}
            self.save()
            with self.assertRaises(GatewayError):
                Gateway(self.policy)
        self.run.assert_not_called()

    def test_managed_attempt_states_and_unknown_are_returned_without_inference(self):
        for status in ("managed_queued", "attempt_recorded", "failed", "indeterminate",
                       "ui_observed", "recipient_confirmed"):
            value = {"status": status, "attempt_number": 0 if status == "managed_queued" else 2}
            self.run.return_value.stdout = json.dumps(value)
            self.assertEqual(self.request()["result"], value)
        self.assertEqual(self.run.call_count, 6)

    def test_no_fallback_or_diagnostic_on_rejection_timeout_or_invalid_response(self):
        self.run.return_value = subprocess.CompletedProcess([], 1, json.dumps(OBSERVED),
                                                            '{"error":{"code":"private_details"}}')
        self.assertEqual(self.request()["error"], {"code": "operation_failed"})
        self.run.assert_called_once()
        self.run.reset_mock()
        self.run.side_effect = subprocess.TimeoutExpired(["synthetic"], 30)
        self.assertEqual(self.request()["error"], {"code": "result_unknown"})
        self.run.assert_called_once()
        self.run.side_effect = None
        invalid = [{}, None, [], {"status": "failed"}, {**OBSERVED, "text": "private"},
                   {**OBSERVED, "status": "managed_queued"}, {**OBSERVED, "status": "managed_media_queued"},
                   {**OBSERVED, "status": "pending"}, {**OBSERVED, "status": {"path": "/private"}}]
        invalid += [{**OBSERVED, "attempt_number": n} for n in (False, True, -1, 0, 1.5, "1", 2**63)]
        for raw in [json.dumps(value) for value in invalid] + [
                "invalid", " " * 513 + json.dumps(OBSERVED),
                '{"status":"failed","status":"ui_observed","attempt_number":1}']:
            self.run.reset_mock()
            self.run.return_value = subprocess.CompletedProcess([], 0, raw, "")
            self.assertEqual(self.request()["error"], {"code": "result_unknown"})
            self.run.assert_called_once()
            self.assertEqual(self.run.call_args.args[0][4], "receipt")

    def test_duplicate_fields_refused_before_routing_and_in_private_policy(self):
        for key in ("method", "conversation_id", "request_id"):
            envelope = {"protocol_version": 1, "id": "call-1", "application_id": "app_a",
                        "token": TOKEN, "method": "receipt", "params": REQUEST}
            raw = json.dumps(envelope).replace('"' + key + '":', '"' + key + '":"different","' + key + '":')
            with mock.patch.object(gateway.sys, "stdin", io.TextIOWrapper(io.BytesIO(raw.encode()))), \
                    mock.patch.object(gateway.sys, "stdout", new_callable=io.StringIO) as output:
                self.assertEqual(gateway.main(["--config", str(self.policy), "request"]), 1)
            self.assertEqual(json.loads(output.getvalue())["error"], {"code": "invalid_request"})
        raw = b'{"request_id":"first","request_id":"last","conversation_id":"a"}'
        with mock.patch.object(gateway_client.sys, "stdin", io.TextIOWrapper(io.BytesIO(raw))), \
                mock.patch.object(gateway_client.sys, "stdout", new_callable=io.StringIO) as output, \
                mock.patch.object(gateway_client, "GatewayClient") as client:
            self.assertEqual(gateway_client.main(["--config", str(self.policy), "receipt", "--params-stdin"]), 1)
            client.assert_not_called()
        self.assertEqual(json.loads(output.getvalue())["error"], {"code": "invalid_request"})
        self.assertEqual(self.request(protocol_version=True)["error"]["code"], "invalid_request")
        self.policy.write_text(self.policy.read_text().replace('"permissions":', '"permissions":[],"permissions":'))
        with self.assertRaises(GatewayError):
            Gateway(self.policy)
        self.run.assert_not_called()

    def test_remote_read_enforces_the_same_narrow_contract(self):
        path = self.root / "client.json"
        path.write_text(json.dumps({"version": 1, "application_id": "app_a", "token": TOKEN,
                                    "command": [str(self.root / "gateway"), "--config", str(self.policy), "request"]}))
        path.chmod(0o600)
        client = GatewayClient(path)
        value = self.request()
        with mock.patch("wx_agent.gateway_client.subprocess.run") as remote:
            with self.assertRaises(GatewayRejected):
                client.request("receipt", {**REQUEST, "owner": "override"})
            remote.assert_not_called()
            remote.return_value = subprocess.CompletedProcess([], 0, json.dumps(value).encode())
            self.assertEqual(client.request("receipt", REQUEST, "call-1"), OBSERVED)
            sent = json.loads(remote.call_args.kwargs["input"])
            self.assertEqual((sent["method"], sent["params"]), ("receipt", REQUEST))
            for result in ({**OBSERVED, "text_sha256": "private"}, {**OBSERVED, "attempt_number": False}):
                remote.return_value.stdout = json.dumps({**value, "result": result}).encode()
                with self.assertRaises(GatewayUnknown):
                    client.request("receipt", REQUEST, "call-1")
            rejected = {"protocol_version": 1, "id": "call-1", "ok": False}
            for malformed in ({**value, "protocol_version": True}, {**value, "protocol_version": 1.0},
                              {**rejected, "error": {"code": "operation_failed", "evidence": "private"}},
                              {**rejected, "error": {"code": "private_information"}}):
                remote.return_value.stdout = json.dumps(malformed).encode()
                with self.assertRaises(GatewayUnknown) as caught:
                    client.request("receipt", REQUEST, "call-1")
                self.assertEqual(caught.exception.code, "response_unknown")
            remote.return_value.stdout = json.dumps(value).replace('"ok":', '"ok":false,"ok":').encode()
            with self.assertRaises(GatewayUnknown):
                client.request("receipt", REQUEST, "call-1")
            self.assertEqual(remote.call_count, 8)


if __name__ == "__main__":
    unittest.main()

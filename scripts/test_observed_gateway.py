"""Fresh publisher reply protocol, compiled CLI + gateway, synthetic journals only."""
import concurrent.futures
import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import unittest

from scripts import test_gateway_integration as base
from wx_agent.gateway_client import GatewayClientError, GatewayRejected, GatewayUnknown


class PublisherReplyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        base.GatewayIntegrationTests.setUpClass()

    def setUp(self):
        base.GatewayIntegrationTests.setUp(self)
        self.cid = self.fixture.cids["app_a"]
        self.client = self.clients["app_a"]
        self.state = self.fixture.clients["app_a"].conversations[self.cid]["state_dir"]
        self.db = self.fixture.ui / "coordinator.sqlite3"
        self.out = self.state / "outgoing.sqlite3"
        self.rules = json.loads(self.policy.read_text())
        self.grant = self.rules["applications"]["app_a"]
        self.pin = self.grant["session_bindings"][self.cid]
        self.pin["require_bound_session"] = True
        self.grant["permissions"].append("observed_reply")
        self.save()
        with sqlite3.connect(self.db) as db:
            db.execute("UPDATE binding SET session_ref=? WHERE conversation_id=?", (self.pin["session_ref"], self.cid))
        with sqlite3.connect(self.state / "channel.sqlite3") as db:
            db.execute("UPDATE channel_binding SET self_wxid='synthetic_self'")
            db.execute("INSERT INTO channel_events(kind,server_id,message_json) VALUES('message_observed',900,?)",
                       (json.dumps({"sort_seq": 100, "server_id": 900, "msg_type": 1, "sub_type": 0,
                                    "sender": "synthetic_member", "talker": "synthetic_group@chatroom",
                                    "create_time": 1700000000, "content": {"Text": "Synthetic request"}, "status": 0}),))
        self.fixture.cli("coordinator", self.fixture.ui, "inbox", "reconcile", "--conversation-id", self.cid)
        self.text = "An answer with whitespace.\n第二行  "
        self.digest = hashlib.sha256(self.text.encode()).hexdigest()

    def save(self):
        self.policy.write_text(json.dumps(self.rules))
        self.policy.chmod(0o600)

    def call(self, method, **params):
        return self.client.request(method, {"conversation_id": self.cid, **params})

    def record(self, legacy=False):
        if legacy:
            self.grant["permissions"].remove("observed_reply")
            self.save()
        binding = self.call("binding")
        if not legacy:
            self.assertIs(binding["observed_reply"], True)
            self.assertEqual(binding["application_id"], "app_a")
        claim = self.call("inbox_claim")
        self.delivery = claim["delivery_id"]
        self.lease = {"delivery_id": self.delivery, "token": claim["token"]}
        self.call("reserve_turn", **self.lease)
        self.call("record_turn", **self.lease, turn_id="native-turn")
        self.key = f"reply-{self.cid}-{self.delivery}"
        self.full = "app_a." + self.key
        self.query = {"delivery_id": self.delivery, "request_id": self.key,
                      "creation_id": "b" * 32, "turn_id": "native-turn"}
        self.create = dict(self.query, token=claim["token"], text=self.text)
        self.complete = dict(self.query, token=claim["token"], reason="Positive original observation")
        if legacy:
            self.grant["permissions"].append("observed_reply")
            self.save()

    def counts(self):
        with sqlite3.connect(self.db) as db:
            dispatch, proof, decisions = [db.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0]
                for table in ("dispatch", "publisher_reply_creation", "delivery_decision_history")]
        with sqlite3.connect(self.out) as db:
            intents, attempts = [db.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0]
                for table in ("outgoing_intent", "outgoing_attempt")]
        self.assertFalse((self.root / "driver-events.jsonl").exists())
        return dispatch, proof, decisions, intents, attempts

    def observe(self):
        with sqlite3.connect(self.out) as db:
            db.execute("UPDATE managed_control SET gate=1")
            db.execute("UPDATE outgoing_intent SET status='ui_observed',attempt_number=1,result_evidence='synthetic'")
            db.execute("INSERT INTO outgoing_attempt(request_id,attempt_number,status,result_evidence,claimed_at,finished_at)"
                       " VALUES(?,1,'ui_observed','synthetic',1,2)", (self.full,))
            db.execute("UPDATE managed_control SET gate=0")
        with sqlite3.connect(self.db) as db:
            db.execute("UPDATE dispatch SET status='done', result='ui_observed' WHERE request_id=?", (self.full,))

    def test_one_original_through_terminal_without_a_driver(self):
        self.record()
        expected = {"application_id": "app_a", "conversation_id": self.cid, "request_id": self.full,
                    "creation_id": self.query["creation_id"], "status": "managed_queued", "attempt_number": 0,
                    "text_sha256": self.digest}
        shown = self.call("inbox_show", delivery_id=self.delivery)
        self.assertNotIn("_reply_pin", shown)
        self.assertEqual((shown["token"], shown["transport_token"], shown["request_id"]),
                         (self.lease["token"], self.lease["token"], None))
        self.assertEqual(self.call("create_reply_once", **self.create), expected)
        self.assertEqual(self.call("reply_result", **self.query), expected)
        with self.assertRaises(GatewayUnknown):
            self.call("complete_observed_reply", **self.complete)
        with self.assertRaises(GatewayUnknown):
            self.call("finish_turn", **self.lease, status="completed")
        self.assertEqual(self.counts(), (1, 1, 0, 1, 0))
        self.observe()
        expected.update(status="ui_observed", attempt_number=1)
        before = {p: (p.stat().st_mtime_ns, hashlib.sha256(p.read_bytes()).digest()) for p in (self.out, self.db)}
        self.assertEqual(self.call("reply_result", **self.query), expected)
        self.assertEqual(before, {p: (p.stat().st_mtime_ns, hashlib.sha256(p.read_bytes()).digest()) for p in before})
        self.assertEqual(self.call("complete_observed_reply", **self.complete),
                         {"delivery_id": self.delivery, "decision": "reply", "status": "replied", "request_id": self.full})
        active = self.call("transport_status")["deliveries"][0]
        self.assertEqual((active["status"], active["turn_state"]), ("replied", "recorded"))
        self.assertEqual(self.call("reply_result", **self.query), expected)
        self.call("finish_turn", delivery_id=self.delivery, token=active["transport_token"], status="completed")
        self.assertEqual(self.call("transport_status")["deliveries"], [])
        self.assertTrue(self.call("events", delivery_id=self.delivery)["events"])
        final = self.call("inbox_status")["deliveries"][0]
        self.assertEqual((final["status"], final["turn_state"], final["request_id"]), ("replied", "completed", self.full))
        self.assertEqual(self.call("reply_result", **self.query), expected)
        for method, params in (("create_reply_once", self.create), ("complete_observed_reply", self.complete)):
            with self.assertRaises(GatewayClientError):
                self.call(method, **params)
        self.assertEqual(self.counts(), (1, 1, 1, 1, 1))

    def refused(self, code, method, **params):
        with self.assertRaises(GatewayRejected) as raised:
            self.call(method, **params)
        self.assertEqual(raised.exception.code, code)

    def test_race_same_text_duplicate_and_wrong_creator(self):
        self.record()
        def send(creation):
            try:
                return self.call("create_reply_once", **dict(self.create, creation_id=creation))["creation_id"]
            except GatewayRejected as exc:
                return exc.code
        keys = ["b" * 32, "c" * 32]
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            hits = list(pool.map(send, keys))
        self.assertEqual(hits.count("creation_conflict"), 1)
        winner = next(x for x in hits if x in keys)
        loser = next(x for x in keys if x != winner)
        self.assertEqual(send(winner), "already_created")
        self.refused("creation_conflict", "create_reply_once", **dict(self.create, creation_id=winner, text="different"))
        self.refused("creation_conflict", "reply_result", **dict(self.query, creation_id=loser))
        self.assertEqual(self.call("reply_result", **dict(self.query, creation_id=winner))["creation_id"], winner)
        self.observe()
        with self.assertRaises(GatewayUnknown):
            self.call("complete_observed_reply", **dict(self.complete, creation_id=loser))
        self.assertEqual(self.counts(), (1, 1, 0, 1, 1))

    def test_explicit_refusals_write_nothing_and_differ_from_unknown(self):
        self.record()
        journals = (self.out, self.db)
        def snapshot():
            return {p: hashlib.sha256(p.read_bytes()).digest() for p in journals}
        before = snapshot()
        self.refused("not_found", "reply_result", **self.query)
        self.assertEqual(snapshot(), before)
        self.assertEqual(self.counts(), (0, 0, 0, 0, 0))
        created = self.call("create_reply_once", **self.create)
        self.assertEqual((created["status"], created["attempt_number"]), ("managed_queued", 0))
        before = snapshot()
        self.refused("already_created", "create_reply_once", **self.create)
        for change in ({"creation_id": "c" * 32}, {"text": "A different answer"}):
            self.refused("creation_conflict", "create_reply_once", **dict(self.create, **change))
        self.refused("creation_conflict", "reply_result", **dict(self.query, creation_id="c" * 32))
        self.assertEqual(snapshot(), before)
        self.assertEqual(self.call("reply_result", **self.query), created)
        self.assertEqual(self.counts(), (1, 1, 0, 1, 0))
        # A different turn is outside the recorded scope, not a refusal code.
        with self.assertRaises(GatewayRejected) as raised:
            self.call("reply_result", **dict(self.query, turn_id="other-turn"))
        self.assertEqual(raised.exception.code, "delivery_out_of_scope")

    def test_old_claim_cannot_gain_creation(self):
        self.record(legacy=True)
        with self.assertRaises(GatewayRejected):
            self.call("create_reply_once", **self.create)
        self.assertEqual(self.counts(), (0, 0, 0, 0, 0))

    def test_legacy_unattempted_intent_is_not_dispatched_or_adopted(self):
        self.record()
        binding = self.fixture.cli("coordinator", self.fixture.ui, "status", "--conversation-id", self.cid)
        args = [str(base.app_fixture.BINARY), "outbox", "--state-dir", str(self.state), "queue",
                "--request-id", self.full, "--channel-id", binding["channel_id"], "--session-id", binding["session_id"],
                "--owner", binding["owner"], "--expected-epoch", "1", "--publisher", "app_a", "--text-stdin"]
        subprocess.run(args, check=True, timeout=15, input=self.text, capture_output=True, text=True)
        for method, params in (("create_reply_once", self.create), ("reply_result", self.query)):
            self.refused("creation_conflict", method, **params)
        rebuilt = self.fixture.cli("coordinator", self.fixture.ui, "reconcile-outbox", "--conversation-id", self.cid)
        self.assertEqual((rebuilt["created"], rebuilt["quarantined"]), (0, 1))
        self.assertEqual(self.counts(), (0, 0, 0, 1, 0))

    def test_dispatch_revalidates_digest_after_claim(self):
        self.record()
        self.call("create_reply_once", **self.create)
        self.fixture.cli("coordinator", self.fixture.ui, "dispatch", "resume")
        claim = self.fixture.cli("coordinator", self.fixture.ui, "dispatch", "claim", "--worker", "synthetic")
        self.assertEqual(claim["status"], "claimed")
        args = ["dispatch", "validate", "--dispatch-id", str(claim["dispatch_id"]), "--token", claim["token"]]
        self.assertEqual(self.fixture.cli("coordinator", self.fixture.ui, *args)["status"], "claimed")
        with sqlite3.connect(self.out) as db:
            db.execute("UPDATE outgoing_intent SET text='drift'")
        result = subprocess.run([str(base.app_fixture.BINARY), "coordinator", "--state-dir", str(self.fixture.ui),
                                 *args], capture_output=True, timeout=15)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.counts(), (1, 1, 0, 1, 0))

    def test_terminal_scope_requires_original_app_grant_epoch_and_completed(self):
        self.record()
        self.call("create_reply_once", **self.create)
        self.observe()
        self.call("complete_observed_reply", **self.complete)
        for end in ("failed", "interrupted"):
            with self.assertRaises(GatewayUnknown):
                self.call("finish_turn", **self.lease, status=end)
        def reject_transport(client):
            for method, params in [("transport_status", {}), ("inbox_show", {"delivery_id": self.delivery}),
                                   ("finish_turn", dict(self.lease, status="completed"))]:
                with self.assertRaises(GatewayRejected):
                    client.request(method, dict(params, conversation_id=self.cid))
        for scope in ("observed_reply", "send", "result"):
            self.grant["permissions"].remove(scope)
            self.save()
            reject_transport(self.client)
            self.grant["permissions"].append(scope)
        other = self.rules["applications"]["app_b"]
        other_path = self.root / "app_b" / "application.json"
        copied = json.loads((self.root / "app_a" / "application.json").read_text())
        copied.update(application_id="app_b")
        other_path.write_text(json.dumps(copied))
        other.update(session_bindings=self.grant["session_bindings"], permissions=self.grant["permissions"])
        self.save()
        reject_transport(self.clients["app_b"])
        for publisher in ([], ["--reply-publisher", "app_b", "--reply-thread", self.pin["thread_id"]]):
            direct = subprocess.run([str(base.app_fixture.BINARY), "coordinator", "--state-dir", str(self.fixture.ui),
                                     "inbox", "finish-turn", "--delivery-id", str(self.delivery),
                                     "--token", self.lease["token"], "--status", "completed", *publisher],
                                    capture_output=True, timeout=15)
            self.assertNotEqual(direct.returncode, 0)
        with sqlite3.connect(self.db) as db:
            db.execute("UPDATE binding SET epoch=epoch+1 WHERE conversation_id=?", (self.cid,))
        reject_transport(self.client)
        with sqlite3.connect(self.db) as db:
            self.assertEqual(db.execute("SELECT turn_state FROM delivery WHERE id=?", (self.delivery,)).fetchone(),
                             ("recorded",))
        self.assertEqual(self.counts(), (1, 1, 1, 1, 1))

    def test_late_insert_failure_rolls_back_both_journals(self):
        self.record()
        with sqlite3.connect(self.db) as db:
            db.execute("CREATE TRIGGER synthetic_refusal BEFORE INSERT ON publisher_reply_creation "
                       "BEGIN SELECT RAISE(ABORT,'synthetic abort'); END")
        with self.assertRaises(GatewayUnknown):
            self.call("create_reply_once", **self.create)
        self.assertEqual(self.counts(), (0, 0, 0, 0, 0))

    def test_rpc_scope_and_legacy_bypasses(self):
        self.record()
        for key, value in (("turn_id", "wrong"), ("token", "wrong"), ("request_id", "ev-old"),
                           ("delivery_id", True), ("creation_id", "A" * 32), ("publisher", "app_b"),
                           ("owner", "other"), ("channel_state_dir", "other"), ("text", "invalid\n")):
            with self.assertRaises(GatewayRejected):
                self.call("create_reply_once", **dict(self.create, **{key: value}))
        with self.assertRaises(GatewayRejected):
            self.call("send_text", request_id=self.key, text=self.text)
        with self.assertRaises(GatewayRejected):
            self.call("complete", **self.lease, decision="reply", request_id=self.key)
        with self.assertRaises(GatewayRejected):
            self.call("complete_observed_reply", **self.lease, request_id=self.key, reason="No origin")
        self.grant["permissions"].append("receipt")  # keep the policy well-formed without inbox
        for permission in ["inbox", "send", "result", "observed_reply"]:
            self.grant["permissions"].remove(permission)
            self.save()
            with self.assertRaises(GatewayRejected):
                self.call("create_reply_once", **self.create)
            self.grant["permissions"].append(permission)
        self.pin["require_bound_session"] = False
        self.save()
        with self.assertRaises(GatewayRejected):
            self.call("create_reply_once", **self.create)
        self.assertEqual(self.counts(), (0, 0, 0, 0, 0))

    def test_content_or_epoch_drift_blocks_recovery(self):
        self.record()
        self.call("create_reply_once", **self.create)
        self.observe()
        with sqlite3.connect(self.db) as db:
            for table in ("publisher_reply_claim", "publisher_reply_creation"):
                with self.assertRaises(sqlite3.IntegrityError):
                    db.execute(f"DELETE FROM {table}")
                with self.assertRaises(sqlite3.IntegrityError):
                    db.execute(f"INSERT OR REPLACE INTO {table} SELECT * FROM {table}")
            with self.assertRaises(sqlite3.IntegrityError):
                db.execute("UPDATE publisher_reply_creation SET creation_id='other'")
        with sqlite3.connect(self.out) as db:
            db.execute("UPDATE outgoing_intent SET text='altered'")
        for method, params in (("reply_result", self.query), ("complete_observed_reply", self.complete)):
            with self.assertRaises(GatewayUnknown):
                self.call(method, **params)
        with sqlite3.connect(self.out) as db:
            db.execute("UPDATE outgoing_intent SET text=?, managed_epoch=2", (self.text,))
        with self.assertRaises(GatewayUnknown):
            self.call("reply_result", **self.query)
        self.assertEqual(self.counts(), (1, 1, 0, 1, 1))


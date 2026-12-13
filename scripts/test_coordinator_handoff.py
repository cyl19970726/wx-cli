"""Synthetic owner transfers through the real CLI and strict local gateway."""
import array
import concurrent.futures
import fcntl
import json
import os
import sqlite3
import subprocess
import termios
import time
import unittest

from scripts import test_gateway_integration as gateway
from scripts.test_local_channel import TABLE
from wx_agent.gateway_client import GatewayRejected


class CoordinatorHandoffTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        gateway.GatewayIntegrationTests.setUpClass()

    def setUp(self):
        gateway.GatewayIntegrationTests.setUp(self)
        self.cid = self.fixture.cids["app_a"]
        self.state = self.fixture.clients["app_a"].conversations[self.cid]["state_dir"]
        self.client = self.clients["app_a"]
        self.initial = self.status()
        self.other = self.status("app_b")
        self.owner = self.initial["owner"]
        self.cursor = self.initial["watermark"]
        self.grant = dict(version=1, conversation_id=self.cid, channel_id=self.initial["channel_id"],
                          session_id=self.initial["session_id"], source_owner=self.owner,
                          source_epoch=1, source_scope="shared", source_bound=False,
                          source_session_ref="shared:old", target_owner="new-owner",
                          target_session_ref="dedicated:new", target_thread_id="thread-new")
        self.path = self.root / "grant.json"
        self.write_grant()

    def write_grant(self, **changes):
        gateway.app_fixture.private_json(self.path, {**self.grant, **changes})

    def co(self, *args):
        return self.fixture.cli("coordinator", self.fixture.ui, *args)

    def raw(self, *args):
        return subprocess.run([str(gateway.app_fixture.BINARY), "coordinator", "--state-dir",
                               self.fixture.ui, *map(str, args)], capture_output=True, timeout=10)

    def status(self, app="app_a"):
        return self.co("status", "--conversation-id", self.fixture.cids[app])

    def authorize(self):
        self.co("inbox", "authorize-shared-session", "--conversation-id", self.cid,
                "--owner", self.owner, "--expected-epoch", 1, "--session-ref",
                self.grant["source_session_ref"], "--reason", "synthetic shared owner")

    def swap(self, epoch, *flags, owner=None, cursor=None, reject=False):
        args = ("handoff", "--conversation-id", self.cid, "--authorization-file", self.path,
                "--expected-owner", owner or self.owner, "--expected-epoch", epoch,
                "--expected-cursor", self.cursor if cursor is None else cursor, *flags)
        result = self.raw(*args)
        if reject:
            self.assertNotEqual(result.returncode, 0)
            return None
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def takeover(self, epoch):
        self.co("takeover", "--conversation-id", self.cid, "--expected-epoch", epoch)

    def route(self, owner, epoch, session, thread, strict=True):
        app = self.root / "app_a" / "application.json"
        config = json.loads(app.read_text())
        config["conversations"][self.cid].update(owner=owner, expected_epoch=epoch)
        gateway.app_fixture.private_json(app, config)
        policy = json.loads(self.policy.read_text())
        pin = policy["applications"]["app_a"]["session_bindings"][self.cid]
        pin.update(session_ref=session, thread_id=thread, require_bound_session=strict)
        gateway.app_fixture.private_json(self.policy, policy)

    def incoming(self, number):
        source = self.root / "app_a/synthetic/message/message_0.db"
        with sqlite3.connect(source) as db:
            db.execute(f"INSERT INTO [{TABLE}] VALUES (?,?,1,1,?,?,NULL,0)",
                       (number, number + 100, 1700000000 + number, b"synthetic_member:\nfixture"))
        with sqlite3.connect(self.state / "channel.sqlite3") as db:
            db.execute("UPDATE channel_binding SET self_wxid='synthetic_self'")
        self.fixture.cli("channel", self.state, "sync")
        self.co("inbox", "reconcile", "--conversation-id", self.cid)
        self.cursor = self.status()["watermark"]

    def claim(self):
        return self.client.request("inbox_claim", {"conversation_id": self.cid})

    def finish(self, claim):
        params = dict(conversation_id=self.cid, token=claim["token"], delivery_id=claim["delivery_id"])
        self.client.request("reserve_turn", params)
        self.client.request("record_turn", dict(params, turn_id="test-turn"))
        self.client.request("finish_turn", dict(params, status="completed"))
        self.client.request("complete", dict(params, decision="skip"))

    def test_strict_cold_start_preserves_shared_history_and_rollback(self):
        self.authorize()
        self.route(self.owner, 1, "shared:old", "thread-old", strict=False)
        self.incoming(31)
        self.finish(self.claim())
        self.assertEqual(self.status()["owner_session_ref"], "shared:old")
        self.grant.update(source_bound=True)
        self.write_grant()
        self.assertTrue(self.swap(1, "--check")["checked"])
        self.swap(1, reject=True)
        self.takeover(1)
        self.swap(2, owner="wrong", reject=True)
        self.swap(2, cursor=self.cursor - 1, reject=True)
        self.assertEqual(self.swap(2)["epoch"], 3)
        self.swap(2, reject=True)
        with self.assertRaises(GatewayRejected):
            self.claim()
        self.route("new-owner", 3, "dedicated:new", "wrong-thread")
        with self.assertRaises(GatewayRejected):
            self.claim()
        self.route("new-owner", 3, "dedicated:new", "thread-new")
        binding = self.client.request("binding", {"conversation_id": self.cid})
        self.assertEqual(binding["thread_id"], "thread-new")
        self.assertEqual(binding["processed_cursor"], self.cursor)
        self.incoming(32)
        self.swap(3, "--check", "--rollback", owner="new-owner", reject=True)
        claim = self.claim()
        self.assertEqual(claim["epoch"], 3)
        self.finish(claim)
        self.swap(3, "--check", "--rollback", owner="new-owner")
        self.takeover(3)
        self.write_grant(source_owner="forged")
        self.swap(4, "--rollback", owner="new-owner", reject=True)
        self.write_grant()
        self.assertEqual(self.swap(4, "--rollback", owner="new-owner")["epoch"], 5)
        with self.assertRaises(GatewayRejected):
            self.claim()
        self.route(self.owner, 5, "shared:old", "thread-old")
        self.incoming(33)
        self.finish(self.claim())
        self.assertEqual(self.status("app_b"), self.other)
        self.assertEqual(self.status()["processed_cursor"], self.cursor)
        self.assertFalse((self.root / "driver-events.jsonl").exists())

    def test_new_input_during_pause_stays_with_original_owner_on_abort(self):
        self.authorize()
        self.swap(1, "--check")
        self.takeover(1)
        self.incoming(31)
        self.swap(2, reject=True)
        original = self.co("inbox", "status", "--conversation-id", self.cid)["deliveries"][0]
        self.assertEqual(original["status"], "pending")
        restored = self.swap(2, "--abort")
        self.assertIsNone(restored["owner_session_ref"])
        self.assertEqual(restored["processed_cursor"], self.initial["processed_cursor"])
        self.route(self.owner, 3, "shared:old", "thread-old", strict=False)
        claim = self.claim()
        self.assertEqual(claim["delivery_id"], original["delivery_id"])
        self.assertEqual(claim["epoch"], 3)
        self.finish(claim)
        self.assertEqual(self.claim()["status"], "empty")

    def test_scope_and_private_grant_fail_closed(self):
        self.swap(1, "--check", reject=True)
        self.authorize()
        for fields in ({"source_bound": True}, {"source_scope": "dedicated"},
                       {"source_epoch": 2}, {"source_session_ref": "unproven"},
                       {"conversation_id": self.other["conversation_id"]},
                       {"target_session_ref": "shared:old"}, {"target_thread_id": "bad thread"},
                       {"channel_id": self.other["channel_id"]}, {"unexpected": 1}):
            self.write_grant(**fields)
            self.swap(1, "--check", reject=True)
        self.write_grant()
        self.path.chmod(0o644)
        self.swap(1, "--check", reject=True)
        self.path.chmod(0o600)
        self.path.write_text('{"version":1,' + self.path.read_text()[1:])
        self.swap(1, "--check", reject=True)
        self.assertEqual(self.status(), self.initial | {"last_control_event": self.status()["last_control_event"]})
        self.assertEqual(self.status("app_b"), self.other)

    def queue_command(self):
        return [str(gateway.app_fixture.BINARY), "outbox", "--state-dir", str(self.state), "queue",
                "--request-id", "test-notice", "--channel-id", self.initial["channel_id"],
                "--session-id", self.initial["session_id"], "--owner", self.owner,
                "--expected-epoch", "1", "--text-stdin"]

    def test_unenqueued_intent_alone_blocks_preflight(self):
        self.authorize()
        result = subprocess.run(self.queue_command(), input=b"test", capture_output=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.swap(1, "--check", reject=True)
        self.assertEqual(self.status()["epoch"], 1)
        self.assertFalse((self.root / "driver-events.jsonl").exists())

    def test_queue_waiting_for_stdin_cannot_write_after_handoff(self):
        self.authorize()
        reader, writer = os.pipe()
        with os.fdopen(reader, "rb") as src, os.fdopen(writer, "wb", buffering=0) as dst:
            dst.write(b"test")
            with subprocess.Popen(self.queue_command(), stdin=src, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE) as child:
                try:
                    # Confirm the caller passed its first validation and is now
                    # reading stdin. Do not race against subprocess startup.
                    available = array.array("i", [0])
                    until = time.monotonic() + 5
                    while time.monotonic() < until:
                        fcntl.ioctl(src, termios.FIONREAD, available, True)
                        if available[0] == 0:
                            break
                        time.sleep(0.01)
                    self.assertEqual(available[0], 0)
                    self.assertIsNone(child.poll())
                    self.takeover(1)
                    self.swap(2)
                finally:
                    dst.close()
                child.communicate(timeout=10)
                self.assertNotEqual(child.returncode, 0)
        with sqlite3.connect(self.state / "outgoing.sqlite3") as db:
            self.assertEqual(db.execute("SELECT count(*) FROM outgoing_intent").fetchone()[0], 0)

    def test_reverse_freeze_can_abort_then_retry_without_losing_delivery(self):
        self.authorize()
        self.takeover(1)
        self.swap(2)
        for epoch in (3, 5):
            self.swap(epoch, "--rollback", "--check", owner="new-owner")
            self.takeover(epoch)
            self.incoming(30 + epoch)
            pending = self.co("inbox", "status", "--conversation-id", self.cid)["deliveries"][-1]
            self.swap(epoch + 1, "--rollback", owner="new-owner", reject=True)
            self.write_grant(target_thread_id="another-thread")
            self.swap(epoch + 1, "--rollback", "--abort", owner="new-owner", reject=True)
            self.write_grant()
            restored = self.swap(epoch + 1, "--rollback", "--abort", owner="new-owner")
            self.assertEqual((restored["owner"], restored["epoch"]), ("new-owner", epoch + 2))
            self.route("new-owner", epoch + 2, "dedicated:new", "thread-new")
            claim = self.claim()
            self.assertEqual(claim["delivery_id"], pending["delivery_id"])
            self.finish(claim)
        self.takeover(7)
        restored = self.swap(8, "--rollback", owner="new-owner")
        self.assertEqual((restored["owner"], restored["epoch"]), (self.owner, 9))
        self.assertEqual(self.status("app_b"), self.other)

    def test_mid_transaction_error_does_not_change_owner_or_pin(self):
        self.authorize()
        self.takeover(1)
        prior = self.status()
        with sqlite3.connect(self.fixture.ui / "coordinator.sqlite3") as db:
            db.execute("CREATE TRIGGER inject_failure BEFORE INSERT ON control_event "
                       "WHEN new.action='handoff' BEGIN SELECT RAISE(ABORT,'fixture'); END")
        self.swap(2, reject=True)
        self.assertEqual(self.status(), prior)
        with sqlite3.connect(self.fixture.ui / "coordinator.sqlite3") as db:
            self.assertEqual(db.execute("SELECT count(*) FROM session_scope WHERE session_ref=?",
                                        (self.grant["target_session_ref"],)).fetchone()[0], 0)
        self.assertEqual(self.swap(2, "--abort")["owner"], self.owner)

    def test_exactly_one_transfer_wins_and_other_group_is_unchanged(self):
        self.authorize()
        self.takeover(1)
        args = ("handoff", "--conversation-id", self.cid, "--authorization-file", self.path,
                "--expected-owner", self.owner, "--expected-epoch", 2, "--expected-cursor", self.cursor)
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            results = list(pool.map(lambda _: self.raw(*args).returncode == 0, range(2)))
        self.assertEqual(sum(results), 1)
        self.assertEqual(self.status()["epoch"], 3)
        self.assertEqual(self.status("app_b"), self.other)

#!/usr/bin/env python3
"""Gateway and client through real Rust journals, using only synthetic source data."""
import concurrent.futures
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import unittest

from scripts import test_application_integration as app_fixture
from scripts.test_local_channel import GROUP, TABLE
from scripts.test_multi_conversation import PRIVATE
from wx_agent.gateway_client import GatewayClient, GatewayRejected


class GatewayIntegrationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not app_fixture.BINARY.is_file():
            raise unittest.SkipTest("compiled target/debug/wx-cli is required")

    def setUp(self):
        # Compose its setup only; none of the application suite's tests run here.
        self.fixture = app_fixture.ApplicationIntegrationTests("test_two_apps_concurrent_enqueue_original_ids_and_no_gui")
        self.fixture.setUp()
        self.addCleanup(self.fixture.doCleanups)
        self.root = self.fixture.root
        self.policy = self.root / "gateway-policy.json"
        grants = {}
        self.clients = {}
        gateway_executable = self.root / "synthetic-gateway"
        gateway_executable.write_text("#!" + sys.executable + "\n"
            "import importlib.abc,sys\n"
            "class DenyProvider(importlib.abc.MetaPathFinder):\n"
            " def find_spec(self,name,path=None,target=None):\n"
            "  if name in ('wx_agent.session_adapter','wx_agent.integrations.codex','wx_agent.session_routes'): raise AssertionError(name)\n"
            "sys.meta_path.insert(0,DenyProvider())\n"
            "from wx_agent.gateway import main\nraise SystemExit(main())\n")
        gateway_executable.chmod(0o700)
        for app in ("app_a", "app_b"):
            cid = self.fixture.cids[app]
            token = "synthetic-token-for-" + app
            grants[app] = {"token_sha256": hashlib.sha256(token.encode()).hexdigest(),
                           "client_config": str(self.root / app / "application.json"),
                           "permissions": ["send", "result", "inbox"],
                           "session_bindings": {cid: {"session_ref": "codex:synthetic:" + app,
                                                       "thread_id": "thread-" + app}}}
            config = self.root / app / "gateway-client.json"
            config.write_text(json.dumps({"version": 1, "application_id": app, "token": token,
                                          "command": [str(gateway_executable), "--config", str(self.policy), "request"]}))
            config.chmod(0o600)
            self.clients[app] = GatewayClient(config)
        self.policy.write_text(json.dumps({"version": 1, "applications": grants}))
        self.policy.chmod(0o600)
        self.fixture.cli("coordinator", self.fixture.ui, "dispatch", "pause", "--reason", "synthetic gateway test")

    def test_two_apps_queue_and_one_inbox_turn_without_gui_or_provider(self):
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            sent = list(pool.map(lambda app: self.clients[app].request("send_text", {
                "conversation_id": self.fixture.cids[app], "request_id": "notice-001",
                "text": "synthetic notice"}), ("app_a", "app_b")))
        self.assertEqual({item["request_id"] for item in sent}, {"app_a.notice-001", "app_b.notice-001"})
        self.assertEqual({item["status"] for item in sent}, {"pending"})
        for app in ("app_a", "app_b"):
            result = self.clients[app].request("result", {"conversation_id": self.fixture.cids[app],
                                                             "request_id": "notice-001"})
            self.assertEqual((result["status"], result["attempt_number"]), ("managed_queued", 0))
        self.assertFalse((self.root / "driver-events.jsonl").exists())

        cid = self.fixture.cids["app_a"]
        source = self.root / "app_a" / "synthetic" / "message" / "message_0.db"
        with sqlite3.connect(source) as db:
            db.execute(f"INSERT INTO [{TABLE}] VALUES (30, 130, 1, 1, 1700000030, ?, NULL, 0)",
                       (b'synthetic_member:\nnew inbox message',))
        state = self.fixture.clients["app_a"].conversations[cid]["state_dir"]
        with sqlite3.connect(state / "channel.sqlite3") as db:
            db.execute("UPDATE channel_binding SET self_wxid='synthetic_self'")
        self.fixture.cli("channel", state, "sync")
        reconciled = self.fixture.cli("coordinator", self.fixture.ui, "inbox", "reconcile",
                                      "--conversation-id", cid)
        self.assertEqual(reconciled["created"], 1)
        client = self.clients["app_a"]
        binding = client.request("binding", {"conversation_id": cid})
        self.assertEqual(binding["owner"], "synthetic_app_a_owner")
        self.assertNotIn("channel_state_dir", binding)
        status = client.request("inbox_status", {"conversation_id": cid})
        self.assertEqual(status["deliveries"][0]["status"], "pending")
        client_config = self.root / "app_a" / "gateway-client.json"
        cli = subprocess.run([sys.executable, "-m", "wx_agent.gateway_client", "--config",
                              str(client_config), "inbox_status", "--params-stdin"],
                             input=json.dumps({"conversation_id": cid}), capture_output=True, text=True,
                             env=self.fixture.env, timeout=20)
        self.assertEqual(cli.returncode, 0, cli.stderr)
        self.assertEqual(json.loads(cli.stdout)["result"]["deliveries"][0]["status"], "pending")
        claim = client.request("inbox_claim", {"conversation_id": cid})
        self.assertEqual(claim["status"], "claimed")
        self.assertNotIn("channel_state_dir", claim)
        delivery = claim["delivery_id"]
        token = claim["token"]
        shown = client.request("inbox_show", {"conversation_id": cid, "delivery_id": delivery})
        self.assertEqual(shown["token"], token)
        events = client.request("events", {"conversation_id": cid, "delivery_id": delivery})
        self.assertEqual(events["events"][0]["direction"], "incoming")
        reserved = client.request("reserve_turn", {"conversation_id": cid, "delivery_id": delivery, "token": token})
        self.assertEqual(reserved["session_ref"], "codex:synthetic:app_a")
        recorded = client.request("record_turn", {"conversation_id": cid, "delivery_id": delivery,
                                                    "token": token, "turn_id": "turn-synthetic"})
        self.assertEqual(recorded["thread_id"], "thread-app_a")
        terminal = client.request("finish_turn", {"conversation_id": cid, "delivery_id": delivery,
                                                    "token": token, "status": "completed"})
        self.assertEqual(terminal["turn_state"], "completed")
        completed = client.request("complete", {"conversation_id": cid, "delivery_id": delivery,
                                                  "token": token, "decision": "skip"})
        self.assertEqual(completed["status"], "skipped")
        other = self.fixture.cids["app_b"]
        self.fixture.cli("coordinator", self.fixture.ui, "configure", "--conversation-id", other,
                         "--expected-epoch", 1, "--owner", "successor_owner", "--input", "pull",
                         "--reply-policy", "observe")
        old_result = self.clients["app_b"].request("result", {"conversation_id": other,
                                                                  "request_id": "notice-001"})
        self.assertEqual((old_result["status"], old_result["attempt_number"]), ("managed_queued", 0))
        self.assertFalse((self.root / "driver-events.jsonl").exists())


    def test_old_grant_finishes_recorded_turn_and_rust_rehomes_undecided_delivery(self):
        cid = self.fixture.cids["app_a"]
        state = self.fixture.clients["app_a"].conversations[cid]["state_dir"]
        source = self.root / "app_a" / "synthetic" / "message" / "message_0.db"
        with sqlite3.connect(source) as db:
            db.execute(f"INSERT INTO [{TABLE}] VALUES (30, 131, 1, 1, 1700000030, ?, NULL, 0)",
                       (b'synthetic_member:\nturn before takeover',))
        with sqlite3.connect(state / "channel.sqlite3") as db:
            db.execute("UPDATE channel_binding SET self_wxid='synthetic_self'")
        self.fixture.cli("channel", state, "sync")
        self.fixture.cli("coordinator", self.fixture.ui, "inbox", "reconcile", "--conversation-id", cid)
        client = self.clients["app_a"]
        claim = client.request("inbox_claim", {"conversation_id": cid})
        delivery, token = claim["delivery_id"], claim["token"]
        client.request("reserve_turn", {"conversation_id": cid, "delivery_id": delivery, "token": token})
        self.fixture.cli("coordinator", self.fixture.ui, "configure", "--conversation-id", cid,
                         "--expected-epoch", 1, "--owner", "successor_owner", "--input", "pull",
                         "--reply-policy", "observe")
        records = client.request("transport_status", {"conversation_id": cid})["deliveries"]
        self.assertEqual([(row["delivery_id"], row["transport_token"]) for row in records], [(delivery, token)])
        self.assertEqual(records[0]["turn_state"], "reserved")
        recorded = client.request("record_turn", {"conversation_id": cid, "delivery_id": delivery,
                                                   "token": token, "turn_id": "old-turn"})
        self.assertEqual(recorded["thread_id"], "thread-app_a")
        finished = client.request("finish_turn", {"conversation_id": cid, "delivery_id": delivery,
                                                   "token": token, "status": "completed"})
        self.assertEqual(finished["turn_state"], "completed")
        current = self.fixture.cli("coordinator", self.fixture.ui, "inbox", "status", "--conversation-id", cid)
        row = next(item for item in current["deliveries"] if item["delivery_id"] == delivery)
        self.assertEqual((row["status"], row["owner"], row["epoch"], row["turn_state"]),
                         ("pending", "successor_owner", 2, None))
        self.assertEqual(client.request("transport_status", {"conversation_id": cid})["deliveries"], [])

    def test_long_history_reads_in_bounded_pages_and_transport_stays_bounded(self):
        cid = self.fixture.cids["app_a"]
        state = self.fixture.clients["app_a"].conversations[cid]["state_dir"]
        source = self.root / "app_a" / "synthetic" / "message" / "message_0.db"
        with sqlite3.connect(source) as db:
            db.execute(f"INSERT INTO [{TABLE}] VALUES (30, 132, 1, 1, 1700000030, ?, NULL, 0)",
                       (b'synthetic_member:\nlong history',))
        with sqlite3.connect(state / "channel.sqlite3") as db:
            db.execute("UPDATE channel_binding SET self_wxid='synthetic_self'")
        self.fixture.cli("channel", state, "sync")
        self.fixture.cli("coordinator", self.fixture.ui, "inbox", "reconcile", "--conversation-id", cid)
        client = self.clients["app_a"]
        claim = client.request("inbox_claim", {"conversation_id": cid})
        delivery, token = claim["delivery_id"], claim["token"]
        client.request("reserve_turn", {"conversation_id": cid, "delivery_id": delivery, "token": token})
        owner = client.request("binding", {"conversation_id": cid})["owner"]
        # Synthetic finished history, large enough that one unbounded listing
        # exceeds the 1 MiB gateway response cap.
        history = 1300
        with sqlite3.connect(self.fixture.ui / "coordinator.sqlite3") as db:
            db.executemany("INSERT INTO delivery(conversation_id,cursor_start,cursor_end,owner,epoch,status,reason,"
                           "created_at,updated_at) VALUES(?,?,?,?,1,'skipped',?,0,0)",
                           [(cid, 10000 + n, 10000 + n, owner, "synthetic reason " + "x" * 700) for n in range(history)])
        with self.assertRaises(GatewayRejected) as raised:
            client.request("inbox_status", {"conversation_id": cid})
        self.assertEqual(raised.exception.code, "backend_unavailable")
        seen, after, pages = [], 0, 0
        while True:
            page = client.request("inbox_status", {"conversation_id": cid, "after_delivery_id": after, "limit": 200})
            pages += 1
            self.assertLessEqual(len(page["deliveries"]), 200)
            self.assertEqual((page["conversation_id"], page["owner"]), (cid, owner))
            seen += [row["delivery_id"] for row in page["deliveries"]]
            after = page["next_after_delivery_id"]
            if not page["has_more"]:
                break
            self.assertEqual(after, seen[-1])
        self.assertEqual(len(seen), history + 1)
        self.assertEqual(seen, sorted(set(seen)))
        self.assertGreaterEqual(pages, (history + 1) // 200)
        one = client.request("inbox_status", {"conversation_id": cid, "after_delivery_id": delivery - 1, "limit": 1})
        self.assertEqual([row["delivery_id"] for row in one["deliveries"]], [delivery])
        self.assertEqual((one["deliveries"][0]["status"], one["deliveries"][0]["turn_state"]), ("claimed", "reserved"))
        self.assertNotIn("channel_state_dir", one)
        default = client.request("inbox_status", {"conversation_id": cid, "after_delivery_id": 0})
        self.assertEqual(len(default["deliveries"]), 50)
        active = client.request("transport_status", {"conversation_id": cid})["deliveries"]
        self.assertEqual([(row["delivery_id"], row["transport_token"]) for row in active], [(delivery, token)])
        for bad in ({"limit": 0}, {"limit": 201}, {"limit": True}, {"limit": "5"},
                    {"after_delivery_id": -1}, {"after_delivery_id": 1.5}, {"before_delivery_id": 3}):
            with self.subTest(bad=bad), self.assertRaises(GatewayRejected) as raised:
                client.request("inbox_status", dict(bad, conversation_id=cid))
            self.assertEqual(raised.exception.code, "invalid_params")

    def add_event(self, app, talker, server_id):
        cid = self.fixture.cids[app]
        state = self.fixture.clients[app].conversations[cid]["state_dir"]
        event = {"sort_seq": server_id - 800, "server_id": server_id, "msg_type": 1, "sub_type": 0,
                 "sender": "synthetic_member", "talker": talker, "create_time": 1700000000 + server_id,
                 "content": {"Text": "Synthetic question"}, "status": 0}
        with sqlite3.connect(state / "channel.sqlite3") as db:
            db.execute("UPDATE channel_binding SET self_wxid='synthetic_self'")
            db.execute("INSERT INTO channel_events(kind,server_id,message_json) VALUES('message_observed',?,?)",
                       (server_id, json.dumps(event)))
        self.fixture.cli("coordinator", self.fixture.ui, "inbox", "reconcile", "--conversation-id", cid)
        return cid

    def test_new_gateway_with_a_cli_built_before_paging(self):
        # Upgrade the Rust CLI first. Until then the gateway reads the old,
        # unpaged transport listing; explicit paging is refused as unavailable.
        cid = self.add_event("app_a", GROUP, 900)
        old = self.root / "pre-paging-wx-cli"
        wrapper = str(self.fixture.wrapper)
        old.write_text("#!" + sys.executable + "\n"
                       "import os, sys\n"
                       "args = sys.argv[1:]\n"
                       "new = {'--active-turns', '--limit', '--after-delivery-id'}\n"
                       "if 'inbox' in args and args[args.index('inbox') + 1:][:1] == ['status'] and new & set(args):\n"
                       "    sys.stderr.write('error: unexpected argument\\n')\n"
                       "    sys.exit(2)\n"
                       f"os.execv({wrapper!r}, [{wrapper!r}, *args])\n")
        old.chmod(0o700)
        config_path = self.root / "app_a" / "application.json"
        config = json.loads(config_path.read_text())
        config["wx_cli"] = str(old)
        config_path.write_text(json.dumps(config))
        config_path.chmod(0o600)
        client = self.clients["app_a"]
        claim = client.request("inbox_claim", {"conversation_id": cid})
        client.request("reserve_turn", {"conversation_id": cid, "delivery_id": claim["delivery_id"],
                                        "token": claim["token"]})
        active = client.request("transport_status", {"conversation_id": cid})["deliveries"]
        self.assertEqual([(row["delivery_id"], row["turn_state"], row["transport_token"]) for row in active],
                         [(claim["delivery_id"], "reserved", claim["token"])])
        self.assertEqual(len(client.request("inbox_status", {"conversation_id": cid})["deliveries"]), 1)
        with self.assertRaises(GatewayRejected) as raised:
            client.request("inbox_status", {"conversation_id": cid, "limit": 10})
        self.assertEqual(raised.exception.code, "backend_unavailable")

    def test_live_work_from_state_written_before_publisher_tables(self):
        # main's coordinator schema is this one without the publisher reply
        # tables: open() differs only by that ensure_schema call, and handoff
        # tables are created on first use. Leave a live claim, a reserved turn
        # and a queued send, then drop the new objects as main never had them.
        db_path = self.fixture.ui / "coordinator.sqlite3"
        group = self.add_event("app_a", GROUP, 900)
        private = self.add_event("app_b", PRIVATE, 901)
        a, b = self.clients["app_a"], self.clients["app_b"]
        live = b.request("inbox_claim", {"conversation_id": private})
        turn = a.request("inbox_claim", {"conversation_id": group})
        a_lease = {"conversation_id": group, "delivery_id": turn["delivery_id"], "token": turn["token"]}
        a.request("reserve_turn", a_lease)
        sent = a.request("send_text", {"conversation_id": group, "request_id": "notice-restart", "text": "synthetic"})
        self.assertEqual(sent["status"], "pending")
        tables = ("publisher_reply_claim", "publisher_reply_creation")
        with sqlite3.connect(db_path) as db:
            for (name,) in db.execute("SELECT name FROM sqlite_master WHERE type='trigger' AND tbl_name IN (?,?)",
                                      tables).fetchall():
                db.execute(f"DROP TRIGGER {name}")
            for table in tables:
                db.execute(f"DROP TABLE {table}")
            self.assertEqual(db.execute("SELECT COUNT(*) FROM sqlite_master WHERE tbl_name IN (?,?)", tables)
                             .fetchone()[0], 0)
            before = db.execute("SELECT id,status,turn_state,token,transport_token FROM delivery ORDER BY id").fetchall()
        # A read-only command needs none of them; the next writable open adds
        # empty tables and changes no existing row.
        self.fixture.cli("coordinator", self.fixture.ui, "status")
        self.fixture.cli("coordinator", self.fixture.ui, "inbox", "reconcile", "--conversation-id", group)
        with sqlite3.connect(db_path) as db:
            self.assertEqual([db.execute(f"SELECT COUNT(*) FROM {t}").fetchone()[0] for t in tables], [0, 0])
            self.assertEqual(db.execute("SELECT id,status,turn_state,token,transport_token FROM delivery "
                                        "ORDER BY id").fetchall(), before)
        # The live claim is re-read with its token and runs to a decision.
        again = b.request("inbox_claim", {"conversation_id": private})
        self.assertEqual((again["delivery_id"], again["token"]), (live["delivery_id"], live["token"]))
        b_lease = {"conversation_id": private, "delivery_id": live["delivery_id"], "token": live["token"]}
        b.request("reserve_turn", b_lease)
        b.request("complete", dict(b_lease, decision="skip", reason="Synthetic restart"))
        b.request("finish_turn", dict(b_lease, status="interrupted"))
        # The reserved turn is still found, recorded and finished.
        active = a.request("transport_status", {"conversation_id": group})["deliveries"]
        self.assertEqual([(row["delivery_id"], row["turn_state"]) for row in active],
                         [(turn["delivery_id"], "reserved")])
        a.request("record_turn", dict(a_lease, turn_id="native-restart"))
        a.request("complete", dict(a_lease, decision="skip", reason="Synthetic restart"))
        self.assertEqual(a.request("finish_turn", dict(a_lease, status="completed"))["turn_state"], "completed")
        # The queued send keeps its original intent and dispatch.
        self.fixture.cli("coordinator", self.fixture.ui, "dispatch", "resume")
        claim = self.fixture.cli("coordinator", self.fixture.ui, "dispatch", "claim", "--worker", "synthetic")
        self.assertEqual((claim["status"], claim["request_id"]), ("claimed", "app_a.notice-restart"))
        with sqlite3.connect(db_path) as db:
            self.assertEqual(db.execute("SELECT COUNT(*) FROM publisher_reply_claim").fetchone()[0], 0)


class ReceiptIntegrationTests(unittest.TestCase):
    """Exercise both entry points on generated journals, never a desktop writer."""

    @classmethod
    def setUpClass(cls):
        if not app_fixture.BINARY.is_file():
            raise unittest.SkipTest("compiled target/debug/wx-cli is required")

    def setUp(self):
        GatewayIntegrationTests.setUp(self)
        self.binary = app_fixture.BINARY.resolve()
        self.cid = self.fixture.cids["app_a"]
        self.client = self.clients["app_a"]
        self.ui = self.fixture.ui
        self.config = self.root / "app_a" / "application.json"
        self.app = json.loads(self.config.read_text())
        self.app["wx_cli"] = str(self.binary)
        self.policy_data = json.loads(self.policy.read_text())
        self.grant = self.policy_data["applications"]["app_a"]
        self.grant["permissions"] = ["receipt"]
        self.pin = self.grant["session_bindings"][self.cid]
        self.binding = self.prepare(self.cid, "synthetic_group@chatroom", self.pin)
        self.state = Path(self.binding["channel_state_dir"])
        self.outbox = self.state / "outgoing.sqlite3"
        self.request = {"conversation_id": self.cid, "request_id": "notice-001"}
        self.save_policy()

    def save_policy(self):
        app_fixture.private_json(self.config, self.app)
        app_fixture.private_json(self.policy, self.policy_data)

    def co(self, *args):
        return self.fixture.cli("coordinator", self.ui, *args)

    def prepare(self, cid, talker, pin):
        # Leave a real pending turn and a nonempty dispatch. A read must not
        # lease, complete, migrate or otherwise modify either of them.
        binding = self.co("status", "--conversation-id", cid)
        state = Path(binding["channel_state_dir"])
        event = {"sort_seq": 100, "server_id": 900, "msg_type": 1, "sub_type": 0,
                 "sender": "synthetic_member", "talker": talker, "create_time": 1700000000,
                 "content": {"Text": "Synthetic question"}, "status": 0}
        with sqlite3.connect(state / "channel.sqlite3") as db:
            db.execute("UPDATE channel_binding SET self_wxid='synthetic_self'")
            db.execute("INSERT INTO channel_events(kind,server_id,message_json) "
                       "VALUES('message_observed',900,?)", (json.dumps(event),))
        self.co("inbox", "reconcile", "--conversation-id", cid)
        claim = self.co("inbox", "claim", "--conversation-id", cid, "--owner", binding["owner"],
                        "--expected-epoch", 1)
        self.co("inbox", "reserve-turn", "--delivery-id", claim["delivery_id"],
                "--token", claim["token"], "--session-ref", pin["session_ref"])
        self.co("inbox", "record-turn", "--delivery-id", claim["delivery_id"],
                "--token", claim["token"], "--thread-id", pin["thread_id"], "--turn-id", "turn-" + cid)
        self.queue(binding, "app_a.notice-001", "app_a")
        return binding

    def queue(self, binding, request_id, publisher=None):
        args = [str(self.binary), "outbox", "--state-dir", binding["channel_state_dir"],
                "queue", "--request-id", request_id, "--text-stdin", "--owner", binding["owner"],
                "--expected-epoch", "1", "--channel-id", binding["channel_id"],
                "--session-id", binding["session_id"]]
        if publisher:
            args += ["--publisher", publisher]
        done = subprocess.run(args, input="Synthetic text must stay private", text=True,
                              capture_output=True, timeout=15)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.co("enqueue", "--conversation-id", binding["conversation_id"],
                "--request-id", request_id, "--expected-epoch", 1)

    def snapshot(self):
        # Include directory mtimes to catch even short-lived journal sidecars.
        return {p.relative_to(self.root): (p.stat().st_mtime_ns, p.stat().st_ino,
                hashlib.sha256(p.read_bytes()).digest() if p.is_file() else None)
                for p in self.root.rglob("*")}

    def read(self, params=None, denied=None, method="receipt"):
        before = self.snapshot()
        try:
            if denied:
                with self.assertRaises(GatewayRejected) as error:
                    self.client.request(method, params or self.request)
                self.assertEqual(error.exception.code, denied)
            else:
                return self.client.request(method, params or self.request)
        finally:
            self.assertEqual(self.snapshot(), before)

    def owner_read(self, key, denied=False, **changes):
        fields = dict(conversation_id=self.cid, channel_state_dir=str(self.state),
                      owner=self.binding["owner"], expected_epoch=1,
                      channel_id=self.binding["channel_id"], session_id=self.binding["session_id"],
                      request_id=key)
        fields.update(changes)
        before = self.snapshot()
        done = subprocess.run([str(self.binary), "coordinator", "--state-dir", str(self.ui),
                               "owner-receipt", *[s for k, v in fields.items()
                                                  for s in ("--" + k.replace("_", "-"), str(v))]],
                              text=True, capture_output=True, timeout=15)
        self.assertEqual(self.snapshot(), before)
        if denied:
            self.assertNotEqual(done.returncode, 0)
            self.assertFalse(done.stdout)
            for private in (key, self.cid, str(self.root), "Synthetic text must stay private"):
                self.assertNotIn(private, done.stderr)
        else:
            self.assertEqual(done.returncode, 0, done.stderr)
            return json.loads(done.stdout)

    def mark_unknown(self, key):
        with sqlite3.connect(self.outbox) as db:
            db.execute("UPDATE managed_control SET gate=1")
            db.execute("UPDATE outgoing_intent SET status='indeterminate',attempt_number=1,"
                       "result_evidence='synthetic-private' WHERE request_id=?", (key,))
            db.execute("INSERT INTO outgoing_attempt(request_id,attempt_number,status,result_evidence,"
                       "claimed_at,finished_at) VALUES(?,1,'indeterminate','synthetic-private',100,101)", (key,))
            db.execute("UPDATE managed_control SET gate=0")
        with sqlite3.connect(self.ui / "coordinator.sqlite3") as db:
            db.execute("UPDATE dispatch SET status='unknown',result='indeterminate' "
                       "WHERE conversation_id=? AND request_id=?", (self.cid, key))

    def test_same_publisher_and_key_in_two_groups_stay_independent(self):
        talker = "synthetic_second_group@chatroom"
        other = hashlib.sha256(("synthetic\0" + talker).encode()).hexdigest()[:32]
        state = self.root / "second-state"
        source = self.root / "empty-source"
        source.mkdir(mode=0o700)
        self.fixture.cli("channel", state, "bind", "--account", "synthetic", "--talker", talker,
                         "--session", "second-session", "--source", source)
        self.co("bind", "--conversation-id", other, "--channel-state-dir", state,
                "--owner", "another-owner", "--input", "push", "--reply-policy", "authorized")
        pin = {"session_ref": "codex:synthetic:second", "thread_id": "second-thread"}
        self.prepare(other, talker, pin)
        self.mark_unknown("app_a.notice-001")
        other_request = dict(self.request, conversation_id=other)
        self.read(other_request, "conversation_out_of_scope")
        self.app["conversations"][other] = dict(state_dir=str(state), owner="another-owner", expected_epoch=1)
        self.grant["session_bindings"][other] = pin
        self.save_policy()
        for _ in range(2):
            self.assertEqual(self.read(), {"status": "indeterminate", "attempt_number": 1})
            self.assertEqual(self.read(other_request), {"status": "managed_queued", "attempt_number": 0})
        self.app["conversations"][other]["state_dir"] = str(self.state)
        self.save_policy()
        self.read(other_request, "operation_failed")
        self.app["conversations"][other]["state_dir"] = str(state)
        self.save_policy()
        with sqlite3.connect(self.ui / "coordinator.sqlite3") as db:
            db.execute("UPDATE dispatch SET status='done',result='cancelled_by_user' "
                       "WHERE conversation_id=? AND request_id='app_a.notice-001'", (other,))
        self.read(other_request, "operation_failed")
        self.assertEqual(self.read(), {"status": "indeterminate", "attempt_number": 1})

    def test_dispatch_controls_can_invalidate_a_still_queued_outbox_intent(self):
        self.queue(self.binding, "local")
        queued = {"status": "managed_queued", "attempt_number": 0}
        self.assertEqual(self.read(), queued)
        self.assertEqual(self.owner_read("local"), queued)
        # A cancellation deliberately preserves the original outbox and its
        # attempt count. Never describe the retained intent as ready to send.
        for case, overrides in (
            ("cancelled", dict(status="done", result="cancelled_by_user")),
            ("blocked", dict(status="blocked", result="owner_epoch_changed")),
            ("another epoch", dict(epoch=2)),
            ("another channel", dict(channel_id="other-channel")),
            ("focus only", dict(operation="focus")),
            ("active surface", {}),
            ("attempt pending", dict(status="claimed", worker="test", token="lease", lease_until=4102444800)),
        ):
            for key in ("local", "app_a.notice-001"):
                with self.subTest(case=case, key=key):
                    row = dict(status="queued", result=None, operation="send", epoch=1,
                               channel_id=self.binding["channel_id"], worker=None, token=None, lease_until=None)
                    row.update(overrides)
                    with sqlite3.connect(self.ui / "coordinator.sqlite3") as db:
                        db.execute("UPDATE surface SET active_dispatch=NULL")
                        db.execute("UPDATE dispatch SET status='queued',result=NULL,operation='send',"
                                   "channel_id=?,epoch=1,worker=NULL,token=NULL,lease_until=NULL "
                                   "WHERE conversation_id=?", (self.binding["channel_id"], self.cid))
                        changed = db.execute("UPDATE dispatch SET status=:status,result=:result,epoch=:epoch,"
                                             "operation=:operation,channel_id=:channel_id,worker=:worker,"
                                             "token=:token,lease_until=:lease_until WHERE conversation_id=:cid "
                                             "AND request_id=:key", dict(row, cid=self.cid, key=key))
                        self.assertEqual(changed.rowcount, 1)
                        if row["status"] == "claimed" or case == "active surface":
                            db.execute("UPDATE surface SET active_dispatch=(SELECT id FROM dispatch "
                                       "WHERE conversation_id=? AND request_id=?)", (self.cid, key))
                    if key == "local":
                        self.owner_read(key, denied=True)
                    else:
                        self.read(denied="operation_failed")

    def test_missing_dispatch_is_only_valid_before_the_first_attempt(self):
        self.queue(self.binding, "local")
        with sqlite3.connect(self.ui / "coordinator.sqlite3") as db:
            self.assertEqual(db.execute("DELETE FROM dispatch WHERE conversation_id=?",
                                        (self.cid,)).rowcount, 2)
        queued = {"status": "managed_queued", "attempt_number": 0}
        self.assertEqual(self.read(), queued)
        self.assertEqual(self.owner_read("local"), queued)
        for key in ("local", "app_a.notice-001"):
            self.mark_unknown(key)
        self.read(denied="operation_failed")
        self.owner_read("local", denied=True)

    def test_receipt_does_not_grant_inbox_send_result_or_local_owner_lookup(self):
        self.assertEqual(self.read(), {"status": "managed_queued", "attempt_number": 0})
        for method in ("inbox_claim", "inbox_status", "binding"):
            self.read({"conversation_id": self.cid}, "permission_denied", method)
        self.read(dict(self.request, text="not authorized"), "permission_denied", "send_text")
        self.read(denied="permission_denied", method="result")
        self.read(denied="method_denied", method="owner-receipt")
        self.read(dict(self.request, owner=self.binding["owner"]), "invalid_params")
        self.pin["session_ref"] = "codex:synthetic:other"
        self.save_policy()
        self.read(denied="operation_failed")

    def test_owner_and_application_receipts_cannot_substitute_for_each_other(self):
        self.queue(self.binding, "app_a.local")
        self.queue(self.binding, "app_a.foreign", "app_b")
        self.mark_unknown("app_a.local")
        for k in ("local", "foreign", "missing"):
            self.read(dict(self.request, request_id=k), "operation_failed")
        for key in ("app_a.notice-001", "app_a.foreign", "absent"):
            self.owner_read(key, denied=True)
        for _ in range(2):
            self.assertEqual(self.owner_read("app_a.local"), {"status": "indeterminate", "attempt_number": 1})
        for field in ("session_id", "channel_id", "owner"):
            self.owner_read("app_a.local", denied=True, **{field: "other"})
        with sqlite3.connect(self.outbox) as db:
            db.execute("UPDATE outgoing_intent SET managed_owner=NULL,managed_epoch=NULL "
                       "WHERE request_id='app_a.local'")
        self.owner_read("app_a.local", denied=True)

    def test_epoch_change_neither_reassigns_old_requests_nor_grants_history(self):
        self.queue(self.binding, "local")
        self.co("configure", "--conversation-id", self.cid, "--expected-epoch", 1,
                "--owner", "successor", "--input", "push", "--reply-policy", "authorized")
        self.read(denied="operation_failed")
        self.owner_read("local", denied=True)
        with sqlite3.connect(self.ui / "coordinator.sqlite3") as db:
            db.execute("UPDATE binding SET session_ref=? WHERE conversation_id=?",
                       (self.pin["session_ref"], self.cid))
        self.app["conversations"][self.cid].update(owner="successor", expected_epoch=2)
        self.save_policy()
        self.read(denied="operation_failed")
        self.owner_read("local", denied=True, owner="successor", expected_epoch=2)

    def test_a_local_observation_needs_separate_nonblank_recipient_evidence(self):
        key = "app_a.notice-001"
        self.mark_unknown(key)
        with sqlite3.connect(self.outbox) as db:
            db.execute("UPDATE outgoing_intent SET status='ui_observed'")
        with sqlite3.connect(self.ui / "coordinator.sqlite3") as db:
            db.execute("UPDATE dispatch SET status='done',result='ui_observed' WHERE conversation_id=?",
                       (self.cid,))
        # A positive status with neither a positive attempt nor a verified
        # late observation is not enough.
        self.read(denied="operation_failed")
        with sqlite3.connect(self.outbox) as db:
            db.execute("UPDATE outgoing_attempt SET status='ui_observed'")
        self.assertEqual(self.read(), {"status": "ui_observed", "attempt_number": 1})
        with sqlite3.connect(self.outbox) as db:
            db.execute("UPDATE outgoing_intent SET status='recipient_confirmed',receipt_evidence=?",
                       ("independent synthetic acknowledgement",))
        self.assertEqual(self.read(), {"status": "recipient_confirmed", "attempt_number": 1})
        for blank in (None, "", " \n\t\u3000"):
            with sqlite3.connect(self.outbox) as db:
                db.execute("UPDATE outgoing_intent SET receipt_evidence=?", (blank,))
            self.read(denied="operation_failed")

    def test_no_backfill_or_fallback_for_an_incomplete_attempt(self):
        self.mark_unknown("app_a.notice-001")
        with sqlite3.connect(self.outbox) as db:
            db.execute("DELETE FROM outgoing_attempt")
        # A normal outbox open can backfill this row. The read path must not.
        self.read(denied="operation_failed")
        with sqlite3.connect(self.outbox) as db:
            self.assertEqual(db.execute("SELECT count(*) FROM outgoing_attempt").fetchone(), (0,))

    def test_positive_receipt_cannot_be_sourced_from_a_different_attempt(self):
        self.mark_unknown("app_a.notice-001")
        with sqlite3.connect(self.ui / "coordinator.sqlite3") as db:
            db.execute("UPDATE dispatch SET status='done',result='ui_observed' WHERE conversation_id=?",
                       (self.cid,))
        with sqlite3.connect(self.outbox) as db:
            db.execute("UPDATE outgoing_intent SET status='ui_observed'")
            db.execute("UPDATE outgoing_attempt SET status='ui_observed'")
        self.assertEqual(self.read(), {"status": "ui_observed", "attempt_number": 1})
        with sqlite3.connect(self.outbox) as db:
            db.execute("UPDATE outgoing_attempt SET result_evidence='other-report'")
        self.read(denied="operation_failed")

    def test_active_writer_is_neither_recovered_nor_misread_as_a_stable_snapshot(self):
        self.queue(self.binding, "local")
        with sqlite3.connect(self.outbox) as writer:
            writer.execute("UPDATE managed_control SET gate=1")
            self.assertTrue(writer.in_transaction)
            self.read(denied="operation_failed")
            self.owner_read("local", denied=True)
            self.assertTrue(writer.in_transaction)
            writer.rollback()
        queued = {"status": "managed_queued", "attempt_number": 0}
        self.assertEqual(self.read(), queued)
        self.assertEqual(self.owner_read("local"), queued)

    def test_no_initialization_or_migration_on_missing_or_legacy_journals(self):
        self.queue(self.binding, "local")
        for path in (self.outbox, self.state / "channel.sqlite3", self.ui / "coordinator.sqlite3"):
            with self.subTest(path=path.name):
                saved = path.with_suffix(".saved")
                path.rename(saved)
                self.read(denied="operation_failed")
                self.owner_read("local", denied=True)
                saved.rename(path)
        with sqlite3.connect(self.outbox) as db:
            db.execute("ALTER TABLE outgoing_intent RENAME TO legacy_intent")
            db.execute("CREATE TABLE outgoing_intent AS SELECT request_id,status,text FROM legacy_intent")
        self.read(denied="operation_failed")
        self.owner_read("local", denied=True)


if __name__ == "__main__":
    unittest.main()

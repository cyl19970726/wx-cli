"""Opt-in delivery-bound reply protocol. No local queue or retry state."""
from __future__ import annotations

from contextlib import contextmanager
import hashlib
import re

from .application_client import CONVERSATION_ID, MANAGED_ID, valid_receipt
from .macos_sender_driver import Refused, validate_text

PERMISSIONS = {"observed_reply", "inbox", "send", "result"}
COMMON = {"conversation_id", "delivery_id", "request_id", "creation_id", "turn_id"}
FIELDS = {
    "create_reply_once": COMMON | {"token", "text"},
    "reply_result": COMMON,
    "complete_observed_reply": COMMON | {"token", "reason"},
}
OPERATIONS = {"create_reply_once": "create-reply-once", "reply_result": "reply-result",
              "complete_observed_reply": "link-created-reply"}
# Definite refusals: nothing was written. already_created means this exact
# creation exists; creation_conflict means a different creation, a creation of
# another claim generation (linking), or a legacy use of the delivery's key
# exists; not_found means nothing was created for it.
REFUSALS = {"create_reply_once": frozenset({"already_created", "creation_conflict"}),
            "reply_result": frozenset({"not_found", "creation_conflict"}),
            "complete_observed_reply": frozenset({"not_found", "creation_conflict"})}


def selected(method, params):
    return method in ("create_reply_once", "reply_result") or (
        method == "complete_observed_reply" and isinstance(params, dict)
        and ("creation_id" in params or "turn_id" in params))


def valid_params(method, params):
    if not isinstance(params, dict) or set(params) != FIELDS[method]:
        return False
    cid, delivery = params["conversation_id"], params["delivery_id"]
    if (not isinstance(cid, str) or not CONVERSATION_ID.fullmatch(cid)
            or type(delivery) is not int or not 0 < delivery < 2**63
            or params["request_id"] != f"reply-{cid}-{delivery}"
            or not isinstance(params["creation_id"], str)
            or not re.fullmatch("[0-9a-f]{32}", params["creation_id"])
            or not isinstance(params["turn_id"], str) or not MANAGED_ID.fullmatch(params["turn_id"])
            or ("token" in params and (not isinstance(params["token"], str) or not params["token"]))):
        return False
    try:
        if method == "create_reply_once":
            validate_text(params["text"])
        if method == "complete_observed_reply":
            reason = params["reason"]
            return isinstance(reason, str) and bool(reason.strip()) and len(reason.encode()) <= 512 and "\0" not in reason
    except (Refused, UnicodeError):
        return False
    return True


def refusal(method, value):
    """Return the explicit coordinator refusal code, if this is one."""
    if (isinstance(value, dict) and set(value) == {"status"}
            and value["status"] in REFUSALS.get(method, ())):
        return value["status"]
    return None


def valid_response(method, params, app, value):
    full = app + "." + params["request_id"]
    if not isinstance(value, dict) or value.get("request_id") != full:
        return False
    if method == "complete_observed_reply":
        return (type(value.get("delivery_id")) is int and value == {
            "delivery_id": params["delivery_id"], "decision": "reply", "status": "replied", "request_id": full})
    if (set(value) != {"application_id", "conversation_id", "request_id", "creation_id", "text_sha256",
                       "status", "attempt_number"} or value["application_id"] != app
            or value["conversation_id"] != params["conversation_id"] or value["creation_id"] != params["creation_id"]
            or not isinstance(value["text_sha256"], str) or not re.fullmatch("[0-9a-f]{64}", value["text_sha256"])
            or not valid_receipt({k: value[k] for k in ("status", "attempt_number")})
            or value["attempt_number"] > 1):
        return False
    return method != "create_reply_once" or (value["status"] == "managed_queued"
        and value["text_sha256"] == hashlib.sha256(params["text"].encode()).hexdigest())


@contextmanager
def preflight(client, cid):
    # Keep the same registry lock, exact target, sender setup and managed
    # owner/epoch fences as conversations.send_intent, without its key reuse.
    from . import conversations as conv
    settings = conv.config(client.conversation_config)
    grant = client.conversations[cid]
    with conv.selected_channel(settings, cid) as (snapshot, entry):
        root = conv._managed_root(settings, entry)
        conv.require(settings["wx_cli"] == str(client.wx_cli) and root == client.coordinator_root
                     and entry["state_dir"] == str(grant["state_dir"]), "binding_drift", "reply scope changed")
        conv._managed_fence(settings, entry, grant["owner"], grant["expected_epoch"], root)
        conv.fresh(settings, cid, entry, unique_name=True)
        conv.assert_selection(settings, snapshot, entry)
        conv.one_json(settings, "channel", entry["state_dir"], "sync")
        conv.channel_status(settings, entry)
        conv.prepare_driver(settings, entry)
        conv._managed_fence(settings, entry, grant["owner"], grant["expected_epoch"], root)
        yield

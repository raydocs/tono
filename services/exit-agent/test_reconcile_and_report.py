#!/usr/bin/env python3
"""Tests for the parts where an error costs money.

Counters reset when xray restarts, so lifetime totals are maintained here. Get the
fold wrong in one direction and every restart forgives whatever an account had
used; get it wrong in the other and accounts are billed twice for the same bytes.
Neither is visible from the outside — the numbers simply look plausible.

The other half is the labels. A label the control plane does not use makes usage
unattributable, and a removal driven from the wrong set disconnects a paying
customer — also invisible from here, and reported by the customer.
"""

from __future__ import annotations

import http.client
import importlib.util
import json
import os
import tempfile
import threading
import unittest
import urllib.error
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "agent", Path(__file__).with_name("reconcile_and_report.py")
)
agent = importlib.util.module_from_spec(spec)
assert spec.loader is not None
spec.loader.exec_module(agent)
# Mocked run_once cycles must never touch a real node's installed hy2 list.
_no_hy2 = tempfile.TemporaryDirectory(prefix="tono-tests-no-hy2-")
unittest.addModuleCleanup(_no_hy2.cleanup)
agent.HY2_AUTH_ALLOWLIST = Path(_no_hy2.name) / "not-installed" / "auth-allow.sha256"


def fresh_state() -> dict:
    return {"totals": {}, "counterBaseline": {}, "pendingReports": []}


class ApiOrigin(unittest.TestCase):
    def test_api_base_is_an_https_origin_without_credentials_or_custom_port(self) -> None:
        for invalid in (
            "http://api.example.com",
            "https://user:password@api.example.com",
            "https://api.example.com:8443",
            "https://api.example.com:not-a-port",
            "https://api.example.com/prefix",
            "https://api.example.com?next=https://attacker.example",
            "https://api.example.com#fragment",
        ):
            with self.subTest(invalid=invalid), patch.dict(
                os.environ, {"TONO_API_BASE": invalid}, clear=False
            ):
                with self.assertRaisesRegex(agent.Refusal, "HTTPS origin"):
                    agent.api_base()

    def test_all_authenticated_requests_disable_redirects(self) -> None:
        requests = []

        class Response:
            def __init__(self, body: bytes):
                self.body = body

            def __enter__(self):
                return self

            def __exit__(self, *_args):
                return None

            def read(self, _limit: int) -> bytes:
                return self.body

        def respond(request, timeout=None):  # noqa: ARG001
            requests.append(request)
            if request.full_url.endswith("/exit-identities"):
                return Response(json.dumps({
                    "nodeId": "exit-one",
                    "observedAt": 1,
                    "identities": [],
                }).encode("utf-8"))
            return Response(b"{}")

        with patch.object(
            agent.urllib.request,
            "urlopen",
            side_effect=respond,
        ) as redirect_following, patch.object(
            agent.urllib.request,
            "build_opener",
        ) as build_opener:
            build_opener.return_value.open.side_effect = respond
            agent.fetch_roster("https://api.example.com", "node-token")
            agent.acknowledge_roster("https://api.example.com", "node-token", 1)
            agent.acknowledge_metering("https://api.example.com", "node-token", 1)
            agent.deliver("https://api.example.com", "node-token", [])

        redirect_following.assert_not_called()
        self.assertEqual(build_opener.call_count, 4)
        self.assertTrue(all(
            call.args and call.args[0].__name__ == "NoRedirect"
            for call in build_opener.call_args_list
        ))
        self.assertTrue(all(
            request.unredirected_hdrs.get("Authorization") == "Bearer node-token"
            for request in requests
        ))
        self.assertEqual(
            json.loads(requests[2].data.decode("utf-8"))["meteringProtocolVersion"],
            2,
        )

    def test_a_redirect_is_refused_without_contacting_its_destination(self) -> None:
        contacted = []

        class Destination(BaseHTTPRequestHandler):
            def do_GET(self):
                contacted.append(self.headers.get("Authorization"))
                self.send_response(200)
                self.end_headers()

            def log_message(self, *_args):
                pass

        destination = ThreadingHTTPServer(("127.0.0.1", 0), Destination)

        class Redirect(BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(302)
                self.send_header(
                    "Location",
                    f"http://127.0.0.1:{destination.server_port}/stolen",
                )
                self.end_headers()

            def log_message(self, *_args):
                pass

        redirect = ThreadingHTTPServer(("127.0.0.1", 0), Redirect)
        threads = [
            threading.Thread(target=server.serve_forever, daemon=True)
            for server in (destination, redirect)
        ]
        try:
            for thread in threads:
                thread.start()
            request = agent.urllib.request.Request(
                f"http://127.0.0.1:{redirect.server_port}/roster"
            )
            request.add_unredirected_header("Authorization", "Bearer node-token")
            with self.assertRaises(urllib.error.HTTPError) as failure:
                agent.open_control_plane(request, timeout=2)
            self.assertEqual(failure.exception.code, 302)
            failure.exception.close()
            self.assertEqual(contacted, [])
        finally:
            for server in (redirect, destination):
                server.shutdown()
                server.server_close()
            for thread in threads:
                thread.join(timeout=2)


class LifetimeTotals(unittest.TestCase):
    def test_save_state_syncs_the_ledger_before_and_the_directory_after_the_rename(self) -> None:
        events: list[str] = []
        real_fsync, real_replace = agent.os.fsync, Path.replace

        def fsync(descriptor: int) -> None:
            events.append("fsync-dir" if os.path.isdir(f"/dev/fd/{descriptor}") else "fsync-file")
            real_fsync(descriptor)

        def replace(source: Path, target: Path) -> Path:
            events.append("rename")
            return real_replace(source, target)

        with tempfile.TemporaryDirectory() as directory, \
             patch.object(agent.os, "fsync", side_effect=fsync), \
             patch.object(Path, "replace", replace):
            agent.save_state(Path(directory) / "state.json", fresh_state())
        self.assertEqual(events, ["fsync-file", "rename", "fsync-dir"])

    def test_save_state_never_writes_the_ledger_readable_by_others(self) -> None:
        # The ledger names every client and its usage. It must be 0600 while its
        # bytes are written, not only after the rename, including over a stale
        # world-readable `.new` left by a crashed run.
        modes: list[int] = []
        real_fsync = agent.os.fsync

        def fsync(descriptor: int) -> None:
            if not os.path.isdir(f"/dev/fd/{descriptor}"):
                modes.append(os.fstat(descriptor).st_mode & 0o777)
            real_fsync(descriptor)

        previous = os.umask(0o022)
        try:
            with tempfile.TemporaryDirectory() as directory, \
                 patch.object(agent.os, "fsync", side_effect=fsync):
                path = Path(directory) / "state.json"
                stale = path.with_suffix(".new")
                stale.write_text("{}")
                stale.chmod(0o644)
                agent.save_state(path, fresh_state())
                final = path.stat().st_mode & 0o777
        finally:
            os.umask(previous)
        self.assertEqual(modes, [0o600])
        self.assertEqual(final, 0o600)

    def test_first_reading_is_the_whole_total(self) -> None:
        state = fresh_state()
        self.assertEqual(agent.lifetime_totals(state, {"u1": 500}), {"u1": 500})

    def test_growth_between_readings_adds_the_delta_not_the_reading(self) -> None:
        state = fresh_state()
        agent.lifetime_totals(state, {"u1": 500})
        state["totals"] = {"u1": 500}
        # Billing the reading rather than the delta would charge 500 + 900 for 900
        # bytes of traffic.
        self.assertEqual(agent.lifetime_totals(state, {"u1": 900}), {"u1": 900})

    def test_a_restart_contributes_the_new_reading_as_fresh_usage(self) -> None:
        state = fresh_state()
        agent.lifetime_totals(state, {"u1": 900})
        state["totals"] = {"u1": 900}
        # xray restarted: the counter is below its last raw value, so everything it
        # now reports happened after the restart. Treating the decrease as a
        # decrease would roll the lifetime total backwards and forgive the 900.
        self.assertEqual(agent.lifetime_totals(state, {"u1": 120}), {"u1": 1020})

    def test_a_restart_landing_above_the_old_reading_is_still_a_restart(self) -> None:
        state = fresh_state()
        agent.lifetime_totals(state, {"u1": 900})
        state["totals"] = {"u1": 900}
        # The other direction of the same restart. A busy account can pass its
        # pre-restart figure before this agent's next run, and a counter that rose
        # is indistinguishable from 300 bytes of growth — reading it as growth
        # forgives the 900 that came before the restart. Only the node saying it
        # restarted can tell the two apart.
        self.assertEqual(
            agent.lifetime_totals(state, {"u1": 1200}, restarted=True), {"u1": 2100}
        )

    def test_a_restart_settles_every_account_in_one_observation(self) -> None:
        state = fresh_state()
        agent.lifetime_totals(state, {"u1": 900, "u2": 100})
        state["totals"] = {"u1": 900, "u2": 100}
        # A restart is node-level: it resets every counter at once, whichever
        # direction each account's next reading happens to land in.
        self.assertEqual(
            agent.lifetime_totals(state, {"u1": 1200, "u2": 40}, restarted=True),
            {"u1": 2100, "u2": 140},
        )

    def test_an_account_absent_after_a_restart_uses_a_zero_baseline_when_it_returns(self) -> None:
        state = fresh_state()
        state["totals"] = agent.lifetime_totals(state, {"u1": 900})
        # The restart resets even an idle account's counter. Its first new
        # reading may arrive only after the restart marker has been committed.
        state["totals"] = agent.lifetime_totals(state, {}, restarted=True)
        self.assertEqual(state["totals"], {"u1": 900})
        self.assertEqual(agent.lifetime_totals(state, {"u1": 1200}), {"u1": 2100})

    def test_without_a_restart_a_risen_counter_is_growth(self) -> None:
        state = fresh_state()
        agent.lifetime_totals(state, {"u1": 900})
        state["totals"] = {"u1": 900}
        # And the signal is only ever additive: absent it, nothing changes, and a
        # false one would bill the account for its own history a second time.
        self.assertEqual(agent.lifetime_totals(state, {"u1": 1200}), {"u1": 1200})

    def test_an_account_missing_from_a_reading_keeps_its_total(self) -> None:
        state = fresh_state()
        agent.lifetime_totals(state, {"u1": 700, "u2": 300})
        state["totals"] = {"u1": 700, "u2": 300}
        # u2 was removed from the roster, so it no longer appears. Dropping it here
        # would let a re-added account resume from zero.
        self.assertEqual(
            agent.lifetime_totals(state, {"u1": 800}), {"u1": 800, "u2": 300}
        )

    def test_a_readmitted_account_does_not_restart_from_zero(self) -> None:
        state = fresh_state()
        agent.lifetime_totals(state, {"u1": 400})
        state["totals"] = {"u1": 400}
        agent.lifetime_totals(state, {})          # removed
        state["totals"] = {"u1": 400}
        # Back on the roster with a counter of its own starting from zero.
        self.assertEqual(agent.lifetime_totals(state, {"u1": 50}), {"u1": 450})

    def test_a_total_past_the_reportable_range_is_refused(self) -> None:
        state = fresh_state()
        state["totals"] = {"u1": agent.MAX_SAFE_INTEGER}
        state["counterBaseline"] = {"u1": 0}
        with self.assertRaises(agent.Refusal):
            agent.lifetime_totals(state, {"u1": 1})

    def test_a_missing_ledger_adopts_a_higher_server_watermark(self) -> None:
        state = fresh_state()
        folded = agent.lifetime_totals(state, {"u:usr_1": 80})
        adopted = agent.adopt_source_watermarks(
            folded, {"usr_1": 1050}, ledger_missing=True,
        )
        # The raw 80 is the baseline for the next delta, not a second lifetime.
        self.assertEqual(adopted, {"u:usr_1": 1050})
        self.assertEqual(state["counterBaseline"], {"u:usr_1": 80})

    def test_a_missing_ledger_without_a_watermark_publishes_nothing(self) -> None:
        adopted = agent.adopt_source_watermarks(
            {"u:usr_1": 80}, None, ledger_missing=False,
        )
        self.assertEqual(adopted, {"u:usr_1": 80})
        adopted = agent.adopt_source_watermarks(
            {"u:usr_1": 80}, None, ledger_missing=True,
        )
        self.assertEqual(adopted, {"u:usr_1": 0})

    def test_a_zero_watermark_keeps_the_first_raw_reading(self) -> None:
        adopted = agent.adopt_source_watermarks(
            {"u:usr_1": 80}, {"usr_1": 0}, ledger_missing=True,
        )
        self.assertEqual(adopted, {"u:usr_1": 80})

    def test_a_local_total_ahead_of_the_watermark_is_left_alone(self) -> None:
        adopted = agent.adopt_source_watermarks(
            {"u:usr_1": 1130}, {"usr_1": 1050}, ledger_missing=False,
        )
        self.assertEqual(adopted, {"u:usr_1": 1130})


class RestartMarker(unittest.TestCase):
    """The out-of-band restart signal, read off /proc rather than asked of xray.

    It only ever adds a restart the counters could not see, so an unreadable or
    ambiguous node must produce nothing at all: a marker invented here would bill
    an account for its own history a second time on the next round.
    """

    BINARY = Path("/opt/tono-xray/current/xray")
    BOOT_ID = "6f1b0f2c-0000-4000-8000-0123456789ab"
    # `comm` is parenthesised and may contain spaces; starttime is the 22nd field.
    STAT = "{pid} (x ray) S 1 {pid} {pid} 0 -1 4194560 90 0 0 0 7 3 0 0 20 0 12 0 {start}"

    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.proc = Path(directory.name)
        random = self.proc / "sys/kernel/random"
        random.mkdir(parents=True)
        (random / "boot_id").write_text(f"{self.BOOT_ID}\n", encoding="utf-8")

    def process(self, pid: int, start: int, *, executable: str,
                by_cmdline: bool = False) -> None:
        entry = self.proc / str(pid)
        entry.mkdir()
        entry.joinpath("stat").write_text(
            self.STAT.format(pid=pid, start=start), encoding="utf-8"
        )
        if by_cmdline:
            # No readable `exe`, which is what an unprivileged run sees.
            entry.joinpath("cmdline").write_bytes(
                executable.encode("utf-8") + b"\0run\0-c\0/etc/xray/config.json\0"
            )
        else:
            entry.joinpath("exe").symlink_to(executable)

    def test_the_marker_names_the_boot_and_the_process_start(self) -> None:
        self.process(4242, 987654, executable=str(self.BINARY))
        self.assertEqual(
            agent.xray_start_marker(self.BINARY, self.proc),
            f"{self.BOOT_ID}:987654",
        )

    def test_a_restart_changes_the_marker(self) -> None:
        self.process(4242, 987654, executable=str(self.BINARY))
        before = agent.xray_start_marker(self.BINARY, self.proc)
        (self.proc / "4242" / "exe").unlink()
        (self.proc / "4242" / "stat").unlink()
        (self.proc / "4242").rmdir()
        self.process(5150, 1122334, executable=str(self.BINARY))
        self.assertNotEqual(agent.xray_start_marker(self.BINARY, self.proc), before)

    def test_cmdline_answers_when_exe_cannot_be_read(self) -> None:
        self.process(4242, 555, executable=str(self.BINARY), by_cmdline=True)
        self.assertEqual(
            agent.xray_start_marker(self.BINARY, self.proc), f"{self.BOOT_ID}:555"
        )

    def test_other_processes_are_not_the_exit(self) -> None:
        self.process(4242, 555, executable="/usr/bin/python3")
        self.assertIsNone(agent.xray_start_marker(self.BINARY, self.proc))

    def test_two_candidates_are_ambiguous_rather_than_a_restart(self) -> None:
        # Nothing here can say which of them the counters came from, and guessing
        # wrong reads as a restart on every run.
        self.process(4242, 555, executable=str(self.BINARY))
        self.process(4243, 666, executable=str(self.BINARY))
        self.assertIsNone(agent.xray_start_marker(self.BINARY, self.proc))

    def test_a_node_that_cannot_be_read_reports_no_restart(self) -> None:
        self.process(4242, 555, executable=str(self.BINARY))
        (self.proc / "sys/kernel/random/boot_id").unlink()
        self.assertIsNone(agent.xray_start_marker(self.BINARY, self.proc))


class RestartMarkerRound(unittest.TestCase):
    """What a whole round records about the process its counters came from.

    A restart can land between reading the marker and reading the counters. That
    round folds it correctly, because the counters fell; the question is which
    marker it leaves behind for the next round. Leaving the one read before the
    counters has the next round see a marker it has never recorded, call the same
    restart a second time, and bill the bytes this round already folded.
    """

    def rounds(self, markers: list[str], readings: list[dict[str, int]],
               recorded_marker: str, round_count: int | None = None) -> dict:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        path.write_text(json.dumps({
            "totals": {"u:alice": 900},
            "counterBaseline": {"u:alice": 900},
            "pendingReports": [],
            "sourceId": "node-under-test",
            "startMarker": recorded_marker,
        }), encoding="utf-8")

        def fake_env(name: str, *, required: bool = True) -> str:
            values = {
                "TONO_HOME_AGENT_TOKEN": "agent-token",
                "TONO_SOURCE_ID": "node-under-test",
            }
            value = values.get(name, "")
            if not value and required:
                raise agent.Refusal(f"missing {name}")
            return value

        def fake_deliver(base: str, token: str, queue_path: Path, state: dict):
            delivered = len(state["pendingReports"])
            state["pendingReports"] = []
            agent.save_state(queue_path, state)
            return delivered, 0

        with patch.object(agent, "env", fake_env), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/opt/tono-xray/current/xray")), \
             patch.object(agent, "api_address", return_value="127.0.0.1:10085"), \
             patch.object(agent, "inbound_tag", return_value="vless-in"), \
             patch.object(agent, "state_path", return_value=path), \
             patch.object(agent, "require_commands", return_value={"stats_query": "statsquery"}), \
             patch.object(
                 agent,
                 "fetch_roster",
                 return_value=("node-under-test", 1_700_000_000, [], False, None),
             ), \
             patch.object(agent, "installed_clients", return_value={"u:alice"}), \
             patch.object(agent, "reconcile", return_value=(0, 0, {"u:alice"})), \
             patch.object(agent, "read_counters", side_effect=readings), \
             patch.object(agent, "xray_start_marker", side_effect=markers), \
             patch.object(agent, "acknowledge_roster"), \
             patch.object(agent, "acknowledge_metering"), \
             patch.object(agent, "deliver_queue", side_effect=fake_deliver):
            for _ in range(round_count if round_count is not None else len(readings)):
                agent.main()
        return json.loads(path.read_text(encoding="utf-8"))

    def test_a_restart_between_the_two_reads_is_folded_once(self) -> None:
        # Round one reads the marker, xray restarts, and the first 50-byte read
        # cannot be assigned safely to either process. The retry reads the new
        # process at 50 and folds it once. Round two then adds only 300 - 50.
        state = self.rounds(
            markers=[
                "boot:100", "boot:200",
                "boot:200", "boot:200",
                "boot:200", "boot:200",
            ],
            readings=[{"u:alice": 50}, {"u:alice": 50}, {"u:alice": 300}],
            recorded_marker="boot:100",
            round_count=2,
        )
        self.assertEqual(state["totals"], {"u:alice": 1200})
        self.assertEqual(state["startMarker"], "boot:200")

    def test_a_restart_between_rounds_is_still_folded(self) -> None:
        # The signal's own case, unchanged: the restart lands between two rounds,
        # the second round's reading rose past the first, and only the marker can
        # say the counters started over.
        state = self.rounds(
            markers=["boot:100", "boot:100", "boot:200", "boot:200"],
            readings=[{"u:alice": 950}, {"u:alice": 1200}],
            recorded_marker="boot:100",
        )
        self.assertEqual(state["totals"], {"u:alice": 2150})
        self.assertEqual(state["startMarker"], "boot:200")

    def test_an_unreadable_marker_is_forgotten_rather_than_kept(self) -> None:
        state = self.rounds(
            markers=["boot:100", None, "boot:100", "boot:100"],
            readings=[{"u:alice": 950}, {"u:alice": 1000}],
            recorded_marker="boot:100",
        )
        self.assertEqual(state["startMarker"], "boot:100")
        self.assertEqual(state["totals"], {"u:alice": 1000})


class RosterValidation(unittest.TestCase):
    def test_a_repeated_identity_is_refused(self) -> None:
        # Two accounts on one identity is the state this whole system exists to
        # end: their counters would merge and usage would be unattributable again.
        payload = {
            "nodeId": "exit-node-a",
            "observedAt": 1,
            "identities": [
                {"userId": "a", "clientUUID": "11111111-1111-4111-8111-111111111111"},
                {"userId": "b", "clientUUID": "11111111-1111-4111-8111-111111111111"},
            ],
        }
        with self.assertRaises(agent.Refusal):
            self._parse(payload)

    def test_a_malformed_identity_is_refused(self) -> None:
        payload = {
            "nodeId": "exit-node-a",
            "observedAt": 1,
            "identities": [{"userId": "a", "clientUUID": "not-a-uuid"}],
        }
        with self.assertRaises(agent.Refusal):
            self._parse(payload)

    def test_a_present_but_invalid_device_id_is_not_downgraded_to_legacy(self) -> None:
        payload = {
            "nodeId": "exit-node-a",
            "observedAt": 1,
            "identities": [{
                "userId": "a",
                "deviceId": "",
                "clientUUID": "11111111-1111-4111-8111-111111111111",
            }],
        }
        with self.assertRaises(agent.Refusal):
            self._parse(payload)

    def test_a_valid_roster_is_accepted(self) -> None:
        payload = {
            "nodeId": "exit-node-a",
            "observedAt": 7,
            "identities": [
                {"userId": "a", "clientUUID": "11111111-1111-4111-8111-111111111111"},
                {"userId": "b", "clientUUID": "22222222-2222-4222-8222-222222222222"},
            ],
        }
        node_id, observed_at, roster, retire_shared_legacy, watermarks = self._parse(payload)
        self.assertEqual(node_id, "exit-node-a")
        self.assertEqual(observed_at, 7)
        self.assertEqual([entry["userId"] for entry in roster], ["a", "b"])
        self.assertFalse(retire_shared_legacy)

    def test_a_source_watermark_that_is_not_a_count_is_refused(self) -> None:
        payload = {
            "nodeId": "exit-node-a",
            "observedAt": 7,
            "identities": [{
                "userId": "a",
                "clientUUID": "11111111-1111-4111-8111-111111111111",
                "sourceUsageBytes": True,
            }],
        }
        with self.assertRaisesRegex(agent.Refusal, "sourceUsageBytes"):
            self._parse(payload)

    def test_an_independent_recovery_watermark_must_be_an_integer_count(self) -> None:
        with self.assertRaisesRegex(agent.Refusal, "sourceUsageWatermarks"):
            self._parse({
                "nodeId": "exit-node-a", "observedAt": 7, "identities": [],
                "sourceUsageWatermarks": [{"userId": "expired", "sourceUsageBytes": True}],
            })

    def test_independent_recovery_watermarks_cannot_repeat_an_account(self) -> None:
        with self.assertRaisesRegex(agent.Refusal, "repeats an account"):
            self._parse({
                "nodeId": "exit-node-a", "observedAt": 7, "identities": [],
                "sourceUsageWatermarks": [
                    {"userId": "expired", "sourceUsageBytes": 1050},
                    {"userId": "expired", "sourceUsageBytes": 80},
                ],
            })

    def test_independent_recovery_watermarks_must_agree_with_identity_watermarks(self) -> None:
        with self.assertRaisesRegex(agent.Refusal, "disagrees with an identity"):
            self._parse({
                "nodeId": "exit-node-a", "observedAt": 7,
                "identities": [{
                    "userId": "active", "clientUUID": "11111111-1111-4111-8111-111111111111",
                    "sourceUsageBytes": 1050,
                }],
                "sourceUsageWatermarks": [{"userId": "active", "sourceUsageBytes": 80}],
            })

    def test_a_roster_without_an_authenticated_node_id_is_refused(self) -> None:
        with self.assertRaises(agent.Refusal):
            self._parse({"observedAt": 7, "identities": []})

    def test_the_shared_legacy_retirement_signal_is_returned(self) -> None:
        self.assertEqual(
            self._parse({
                "nodeId": "exit-node-a",
                "observedAt": 7,
                "retireSharedLegacy": True,
                "identities": [],
            }),
            ("exit-node-a", 7, [], True, None),
        )

    def _parse(self, payload: dict):
        # Exercises the validation without a network round trip by standing in for
        # the response body.
        import io
        import json as json_module
        from contextlib import contextmanager

        encoded = json_module.dumps(payload).encode("utf-8")

        @contextmanager
        def fake_urlopen(_request, timeout=None):  # noqa: ARG001
            yield io.BytesIO(encoded)

        with patch.object(agent, "open_control_plane", fake_urlopen):
            return agent.fetch_roster("https://example.invalid", "token")


class RosterControlSignals(unittest.TestCase):
    def test_missing_ledger_preserves_accounting_carry_before_a_new_device_counter_appears(self) -> None:
        import io
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        posted: list[dict] = []
        old = {
            "userId": "usr_saved", "deviceId": "dev_old",
            "clientUUID": "11111111-1111-4111-8111-111111111111", "sourceUsageBytes": 1050,
        }
        new = {
            "userId": "usr_saved", "deviceId": "dev_new",
            "clientUUID": "22222222-2222-4222-8222-222222222222", "sourceUsageBytes": 1050,
        }
        old_label = agent.client_label(old["userId"], old["deviceId"], old["clientUUID"])
        new_label = agent.client_label(new["userId"], new["deviceId"], new["clientUUID"])
        carry_label = agent.client_label("usr_saved")
        payloads = [{
            "nodeId": "exit-node-a", "observedAt": 200 + index, "identities": [identity],
            "sourceUsageWatermarks": [{"userId": "usr_saved", "sourceUsageBytes": 1050}],
        } for index, identity in enumerate([old, new])]
        installed: set[str] = set()
        counter_samples = iter([{}, {new_label: 80}])
        mutations: list[tuple[str, str]] = []

        def fake_xray(_binary, arguments):
            command = arguments[1]
            if command == "inbounduser":
                output = json.dumps({"users": [{"email": label} for label in sorted(installed)]})
            elif command == "adu":
                client = json.loads(Path(arguments[-1]).read_text())["inbounds"][0]["settings"]["clients"][0]
                installed.add(client["email"])
                mutations.append(("add", client["email"]))
                output = "Added 1 user(s) in total."
            elif command == "rmu":
                installed.discard(arguments[-1])
                mutations.append(("remove", arguments[-1]))
                output = "Removed 1 user(s) in total."
            elif command == "statsquery":
                output = json.dumps({"stat": [{
                    "name": f"user>>>{label}>>>traffic>>>uplink", "value": count,
                } for label, count in next(counter_samples).items()]})
            else:
                raise AssertionError(arguments)
            return agent.subprocess.CompletedProcess([], 0, output, "")

        def capture_deliver(_base, _token, state_path, state):
            posted.extend(state["pendingReports"])
            count = len(state["pendingReports"])
            state["pendingReports"] = []
            agent.save_state(state_path, state)
            return count, 0

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery", "list_users": "inbounduser",
             }), \
             patch.object(agent, "open_control_plane", side_effect=[
                 io.BytesIO(json.dumps(payload).encode()) for payload in payloads
             ]), \
             patch.object(agent, "run_xray", side_effect=fake_xray), \
             patch.object(agent, "xray_start_marker", return_value="boot:100"), \
             patch.object(agent, "sync_hy2_roster") as hy2, \
             patch.object(agent, "acknowledge_roster"), \
             patch.object(agent, "acknowledge_metering"), \
             patch.object(agent, "deliver_queue", side_effect=capture_deliver):
            agent.run_once(path)
            first = json.loads(path.read_text())
            self.assertEqual(first["totals"], {carry_label: 1050})
            self.assertEqual(first["installedClients"], [old_label])
            self.assertEqual(first["startMarker"], "boot:100")
            self.assertEqual([report["totalBytes"] for report in posted], [1050])
            agent.run_once(path)

        saved = json.loads(path.read_text())
        self.assertEqual([report["totalBytes"] for report in posted], [1050, 1130])
        self.assertEqual(saved["totals"], {carry_label: 1050, new_label: 80})
        self.assertEqual(saved["counterBaseline"], {carry_label: 0, new_label: 80})
        self.assertEqual(saved["installedClients"], [new_label])
        self.assertEqual(saved["startMarker"], "boot:100")
        self.assertEqual(mutations, [("add", old_label), ("remove", old_label), ("add", new_label)])
        self.assertEqual(hy2.call_args_list[0].args[0], [old])
        self.assertEqual(hy2.call_args_list[1].args[0], [new])

    def test_missing_ledger_recovers_inactive_counters_without_reauthorizing_or_rebilling(self) -> None:
        import io
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        posted: list[dict] = []
        identity = {"userId": "usr_expired", "clientUUID": "11111111-1111-4111-8111-111111111111"}
        payloads = [{
            "nodeId": "exit-node-a", "observedAt": 200 + index, "identities": identities,
            "sourceUsageWatermarks": [{"userId": "usr_expired", "sourceUsageBytes": 1050}],
        } for index, identities in enumerate([[], [], [identity]])]

        def capture_deliver(_base, _token, state_path, state):
            posted.extend(state["pendingReports"])
            count = len(state["pendingReports"])
            state["pendingReports"] = []
            agent.save_state(state_path, state)
            return count, 0

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "require_commands", return_value={"stats_query": "statsquery"}), \
             patch.object(agent, "open_control_plane", side_effect=[
                 io.BytesIO(json.dumps(payload).encode()) for payload in payloads
             ]), \
             patch.object(agent, "reconcile_and_read_stable", side_effect=[
                 (0, 0, set(), {"u:usr_expired": 80}, None),
                 (0, 0, set(), {"u:usr_expired": 80}, None),
                 (1, 0, {"u:usr_expired"}, {"u:usr_expired": 90}, None),
             ]) as reconcile, \
             patch.object(agent, "sync_hy2_roster") as hy2, \
             patch.object(agent, "acknowledge_roster"), \
             patch.object(agent, "acknowledge_metering"), \
             patch.object(agent, "deliver_queue", side_effect=capture_deliver):
            agent.run_once(path)
            self.assertEqual([report["totalBytes"] for report in posted], [1050])
            self.assertEqual(json.loads(path.read_text())["installedClients"], [])
            agent.run_once(path)
            self.assertEqual([report["totalBytes"] for report in posted], [1050])
            agent.run_once(path)

        self.assertEqual([report["totalBytes"] for report in posted], [1050, 1060])
        self.assertEqual(reconcile.call_args_list[0].args[4], [])
        self.assertEqual(reconcile.call_args_list[1].args[4], [])
        self.assertEqual(hy2.call_args_list[0].args[0], [])
        self.assertEqual(hy2.call_args_list[1].args[0], [])
        saved = json.loads(path.read_text())
        self.assertEqual(saved["totals"]["u:usr_expired"], 1060)
        self.assertEqual(saved["counterBaseline"]["u:usr_expired"], 90)
        cached = json.loads(agent.roster_cache_path(path).read_text())
        self.assertEqual(cached["sourceUsageWatermarks"], payloads[-1]["sourceUsageWatermarks"])

    def run_round(
        self,
        *,
        server_retire: bool,
        override: str | None = None,
        ack_error: Exception | None = None,
        reconcile_error: Exception | None = None,
        inventory_known: bool = True,
        hy2_error: Exception | None = None,
        persist_error: Exception | None = None,
        counters: dict[str, int] | None = None,
        seed_state: dict | None = None,
    ):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        if seed_state is not None:
            path.write_text(json.dumps(seed_state), encoding="utf-8")
        environment = {
            "TONO_HOME_AGENT_TOKEN": "node-token",
            "TONO_SOURCE_ID": "exit-node-a",
        }
        if override is not None:
            environment["TONO_RETIRE_SHARED_LEGACY"] = override

        reconcile_result = (0, 0, set() if inventory_known else None, counters or {}, None)
        with patch.dict(agent.os.environ, environment, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "api_address", return_value="127.0.0.1:10085"), \
             patch.object(agent, "inbound_tag", return_value="vless-in"), \
             patch.object(agent, "require_commands", return_value={"stats_query": "statsquery"}), \
             patch.object(
                 agent,
                 "fetch_roster",
                 return_value=("exit-node-a", 1_700_000_000, [], server_retire, None),
             ), \
             patch.object(
                 agent,
                 "reconcile_and_read_stable",
                 return_value=reconcile_result,
                 side_effect=reconcile_error,
             ) as reconcile, \
             patch.object(agent, "sync_hy2_roster", side_effect=hy2_error), \
             patch.object(agent, "persist_shared_legacy_retirement", side_effect=persist_error), \
             patch.object(agent, "acknowledge_roster", side_effect=ack_error) as acknowledge, \
             patch.object(agent, "acknowledge_metering") as self.acknowledge_metering:
            if ack_error or reconcile_error or hy2_error or persist_error or not inventory_known:
                with self.assertRaises(agent.Refusal):
                    agent.run_once(path)
            else:
                agent.run_once(path)
        return path, reconcile, acknowledge

    def test_a_missing_state_file_reports_the_server_watermark_not_the_raw_counter(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        posted: list[dict] = []

        def capture_deliver(_base, _token, state_path, state):
            posted.extend(state["pendingReports"])
            state["pendingReports"] = []
            agent.save_state(state_path, state)
            return (1, 0)

        roster = [{
            "userId": "usr_1",
            "clientUUID": "11111111-1111-4111-8111-111111111111",
            "deviceId": None,
            "sourceUsageBytes": 1050,
        }]
        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token",
                 "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "api_address", return_value="127.0.0.1:10085"), \
             patch.object(agent, "inbound_tag", return_value="vless-in"), \
             patch.object(agent, "require_commands", return_value={"stats_query": "statsquery"}), \
             patch.object(agent, "fetch_roster", return_value=(
                 "exit-node-a", 1_700_000_000, roster, False, None,
             )), \
             patch.object(agent, "reconcile_and_read_stable", return_value=(
                 0, 0, {"u:usr_1"}, {"u:usr_1": 80}, None,
             )), \
             patch.object(agent, "sync_hy2_roster"), \
             patch.object(agent, "acknowledge_roster"), \
             patch.object(agent, "acknowledge_metering"), \
             patch.object(agent, "deliver_queue", side_effect=capture_deliver):
            agent.run_once(path)

        self.assertEqual([report["totalBytes"] for report in posted], [1050])
        self.assertEqual(posted[0]["userId"], "usr_1")
        saved = json.loads(path.read_text(encoding="utf-8"))
        self.assertNotIn("_ledgerMissing", saved)
        self.assertEqual(saved["totals"]["u:usr_1"], 1050)
        self.assertEqual(saved["counterBaseline"]["u:usr_1"], 80)

    def test_an_unset_override_follows_the_server_retirement_signal(self) -> None:
        _, reconcile, acknowledge = self.run_round(server_retire=True)
        self.assertTrue(reconcile.call_args.kwargs["retire_shared_legacy"])
        acknowledge.assert_called_once_with(
            "https://control.example", "node-token", 1_700_000_000,
        )

    def test_an_explicit_false_override_blocks_server_retirement(self) -> None:
        _, reconcile, _ = self.run_round(server_retire=True, override="false")
        self.assertFalse(reconcile.call_args.kwargs["retire_shared_legacy"])

    def test_an_unrecognized_override_leaves_shared_legacy_in_place(self) -> None:
        # Retirement is persisted and one-way, so a typo must not trigger it.
        _, reconcile, _ = self.run_round(server_retire=True, override="flase")
        self.assertFalse(reconcile.call_args.kwargs["retire_shared_legacy"])

    def test_a_failed_retirement_write_still_meters_before_refusing(self) -> None:
        path, _, acknowledge = self.run_round(
            server_retire=True,
            persist_error=agent.Refusal("xray rejected config.json"),
        )
        acknowledge.assert_called_once()
        self.acknowledge_metering.assert_called_once()
        self.assertTrue(path.exists())

    def test_a_static_validation_timeout_keeps_new_clients_removable(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "state.json"
            config = Path(directory) / "config.json"
            path.write_text(json.dumps({**fresh_state(), "installedClients": ["u:stay"]}))
            original_config = json.dumps({"inbounds": [{
                "protocol": "vless", "settings": {"clients": [{"email": "shared-legacy"}]},
            }]})
            config.write_text(original_config)
            live = {"u:stay"}
            posted: list[dict] = []

            def invoke(_binary, arguments):
                if arguments[0] == "run":
                    raise agent.subprocess.TimeoutExpired("xray -test", 30)
                if "adu" in arguments:
                    snippet = json.loads(Path(arguments[-1]).read_text())
                    live.add(snippet["inbounds"][0]["settings"]["clients"][0]["email"])
                    stdout = "Added 1 user(s) in total."
                else:
                    live.discard(arguments[-1])
                    stdout = "Removed 1 user(s) in total."
                return agent.subprocess.CompletedProcess(arguments, 0, stdout, "")

            def deliver(_base, _token, state_path, state):
                posted.extend(state["pendingReports"])
                state["pendingReports"] = []
                agent.save_state(state_path, state)
                return len(posted), 0

            with patch.dict(agent.os.environ, {
                     "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
                 }, clear=True), \
                 patch.object(agent, "api_base", return_value="https://control.example"), \
                 patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
                 patch.object(agent, "xray_config_path", return_value=config), \
                 patch.object(agent, "xray_start_marker", return_value="boot:1"), \
                 patch.object(agent, "require_commands", return_value={
                     "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery",
                 }), \
                 patch.object(agent, "fetch_roster", side_effect=[
                     ("exit-node-a", 200, [
                         {"userId": "new", "clientUUID": "11111111-1111-4111-8111-111111111111"},
                         {"userId": "stay", "clientUUID": "22222222-2222-4222-8222-222222222222"},
                     ], True, None),
                     ("exit-node-a", 260, [], False, None),
                 ]), \
                 patch.object(agent, "run_xray", side_effect=invoke), \
                 patch.object(agent, "read_counters", return_value={"u:new": 50}), \
                 patch.object(agent, "acknowledge_roster") as acknowledge, \
                 patch.object(agent, "acknowledge_metering"), \
                 patch.object(agent, "deliver_queue", side_effect=deliver):
                with self.assertRaisesRegex(agent.Refusal, "cannot persist.*retirement"):
                    agent.run_once(path)
                saved = json.loads(path.read_text())
                self.assertEqual(saved["installedClients"], ["u:new", "u:stay"])
                self.assertEqual([report["totalBytes"] for report in posted], [50])
                self.assertEqual(config.read_text(), original_config)
                self.assertEqual(list(config.parent.glob(".config-*.json")), [])
                acknowledge.assert_called_once()
                agent.run_once(path)
                self.assertEqual(live, set())

    def test_an_ack_failure_reports_nothing(self) -> None:
        path, _, _ = self.run_round(
            server_retire=False,
            ack_error=agent.Refusal("roster ack failed"),
        )
        self.assertEqual(json.loads(path.read_text(encoding="utf-8")), {
            **fresh_state(), "installedClients": [], "sourceId": "exit-node-a", "userTotals": {},
        })
        self.acknowledge_metering.assert_not_called()

    def test_an_ack_failure_keeps_newly_installed_clients_in_the_durable_inventory(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        initial = {
            **fresh_state(),
            "installedClients": ["u:usr_a", "u:revoked"],
            "totals": {"u:usr_a": 900}, "counterBaseline": {"u:usr_a": 900},
            "userTotals": {"usr_a": 900}, "startMarker": "boot:100",
            "lastReportObservedAt": 100,
            "pendingReports": [{"reportId": "pending", "userId": "usr_a",
                                "sourceId": "exit-node-a", "totalBytes": 900,
                                "observedAt": 100}],
        }
        path.write_text(json.dumps(initial), encoding="utf-8")
        calls: list[list[str]] = []

        def fake_xray(_binary, arguments):
            calls.append(arguments)
            stdout = ("Removed 1 user(s) in total." if "rmu" in arguments
                      else "Added 1 user(s) in total.")
            return type("Result", (), {"returncode": 0, "stdout": stdout, "stderr": ""})

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "xray_start_marker", return_value="boot:200"), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery",
             }), \
             patch.object(agent, "fetch_roster", return_value=("exit-node-a", 200, [
                 {"userId": "usr_a", "clientUUID": "11111111-1111-4111-8111-111111111111"},
                 {"userId": "usr_b", "clientUUID": "22222222-2222-4222-8222-222222222222"},
             ], False, None)), \
             patch.object(agent, "installed_clients", return_value=None), \
             patch.object(agent, "run_xray", fake_xray), \
             patch.object(agent, "read_counters", return_value={"u:usr_a": 1200}), \
             patch.object(agent, "acknowledge_roster", side_effect=agent.Refusal("roster ack failed")), \
             patch.object(agent, "deliver_queue") as deliver:
            with self.assertRaisesRegex(agent.Refusal, "roster ack failed"):
                agent.run_once(path)

        self.assertIn("u:revoked", [a for c in calls if "rmu" in c for a in c])
        self.assertEqual(sum("adu" in c for c in calls), 2)
        # The reading after the restart (boot:100 -> boot:200) is folded into
        # the lifetime total; the reported total and the queue stay as they
        # were, so the next round reports the 1,200 new bytes exactly once.
        self.assertEqual(json.loads(path.read_text(encoding="utf-8")), {
            **initial, "installedClients": ["u:usr_a", "u:usr_b"],
            "totals": {"u:usr_a": 2100}, "counterBaseline": {"u:usr_a": 1200},
            "startMarker": "boot:200", "sourceId": "exit-node-a",
        })
        deliver.assert_not_called()

    def test_a_counter_read_failure_keeps_a_new_client_removable_without_a_live_listing(self) -> None:
        # Xray has accepted the new client before the counter read refuses.
        # With no live listing, the next roster can remove that client only
        # when this round saved the label. Usage totals stay on the old snapshot.
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        initial = {**fresh_state(), "installedClients": ["u:usr_a"], "totals": {"u:usr_a": 40}}
        path.write_text(json.dumps(initial), encoding="utf-8")
        removed: list[str] = []
        reads = {"n": 0}

        def fake_xray(_binary, arguments):
            if "rmu" in arguments:
                removed.append(arguments[-1])
                stdout = "Removed 1 user(s) in total."
            else:
                stdout = "Added 1 user(s) in total."
            return type("Result", (), {"returncode": 0, "stdout": stdout, "stderr": ""})

        def counters(*_args, **_kwargs):
            reads["n"] += 1
            if reads["n"] == 1:
                raise agent.Refusal("reading counters failed: injected")
            return {}

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "xray_start_marker", return_value="boot:1"), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery",
             }), \
             patch.object(agent, "fetch_roster", side_effect=[
                 ("exit-node-a", 200, [
                     {"userId": "usr_a", "clientUUID": "11111111-1111-4111-8111-111111111111"},
                     {"userId": "usr_b", "clientUUID": "22222222-2222-4222-8222-222222222222"},
                 ], False, None),
                 ("exit-node-a", 260, [], False, None),
             ]), \
             patch.object(agent, "run_xray", fake_xray), \
             patch.object(agent, "read_counters", side_effect=counters), \
             patch.object(agent, "acknowledge_roster") as acknowledge, \
             patch.object(agent, "acknowledge_metering"):
            with self.assertRaisesRegex(agent.Refusal, "reading counters failed"):
                agent.run_once(path)
            saved = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(saved["installedClients"], ["u:usr_a", "u:usr_b"])
            self.assertEqual(saved["totals"], {"u:usr_a": 40})
            self.assertEqual(saved["pendingReports"], [])
            acknowledge.assert_not_called()
            agent.run_once(path)

        self.assertCountEqual(removed, ["u:usr_a", "u:usr_b"])
        acknowledge.assert_called_once()

    def test_a_later_add_failure_keeps_clients_already_accepted(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        initial = {**fresh_state(), "installedClients": ["u:stay"], "totals": {}}
        path.write_text(json.dumps(initial), encoding="utf-8")

        def fake_xray(_binary, arguments):
            # `adu` takes a temp JSON path, not the email, so the label is read back.
            if "adu" in arguments:
                email = json.loads(Path(arguments[-1]).read_text(encoding="utf-8"))[
                    "inbounds"][0]["settings"]["clients"][0]["email"]
                stdout = (
                    "rpc error: code = Unknown desc = proxy/vless: User u:zzz_fail rejected."
                    if email == "u:zzz_fail" else "Added 1 user(s) in total."
                )
            else:
                stdout = "Removed 1 user(s) in total." if "rmu" in arguments else ""
            return type("Result", (), {"returncode": 0, "stdout": stdout, "stderr": ""})

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "xray_start_marker", return_value="boot:1"), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery",
             }), \
             patch.object(agent, "fetch_roster", return_value=("exit-node-a", 200, [
                 {"userId": "stay", "clientUUID": "11111111-1111-4111-8111-111111111111"},
                 {"userId": "aaa_ok", "clientUUID": "22222222-2222-4222-8222-222222222222"},
                 {"userId": "zzz_fail", "clientUUID": "33333333-3333-4333-8333-333333333333"},
             ], False, None)), \
             patch.object(agent, "run_xray", fake_xray), \
             patch.object(agent, "read_counters", return_value={}), \
             patch.object(agent, "acknowledge_roster") as acknowledge:
            with self.assertRaisesRegex(agent.Refusal, "adding u:zzz_fail failed"):
                agent.run_once(path)

        saved = json.loads(path.read_text(encoding="utf-8"))
        self.assertEqual(saved["installedClients"], ["u:aaa_ok", "u:stay"])
        self.assertEqual(saved["totals"], {})
        acknowledge.assert_not_called()

    def test_a_failed_reconcile_is_never_acknowledged(self) -> None:
        _, _, acknowledge = self.run_round(
            server_retire=False,
            reconcile_error=agent.Refusal("xray reconcile failed"),
        )
        acknowledge.assert_not_called()

    def test_a_cli_timeout_keeps_accepted_and_uncertain_clients_removable(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        initial = {
            **fresh_state(), "installedClients": ["u:stay"],
            "totals": {"u:stay": 40}, "counterBaseline": {"u:stay": 40},
        }
        path.write_text(json.dumps(initial), encoding="utf-8")
        live = {"u:stay"}

        def invoke(arguments, **_kwargs):
            if "adu" in arguments:
                label = json.loads(Path(arguments[-1]).read_text(encoding="utf-8"))[
                    "inbounds"][0]["settings"]["clients"][0]["email"]
                live.add(label)
                if label == "u:bbb_timeout":
                    # The RPC applied, but its CLI never delivered the result.
                    raise agent.subprocess.TimeoutExpired(arguments, 30)
                stdout = "Added 1 user(s) in total."
            elif "rmu" in arguments:
                live.discard(arguments[-1])
                stdout = "Removed 1 user(s) in total."
            else:
                stdout = "{}"
            return agent.subprocess.CompletedProcess(arguments, 0, stdout, "")

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "xray_start_marker", return_value="boot:1"), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery",
             }), \
             patch.object(agent, "fetch_roster", side_effect=[
                 ("exit-node-a", 200, [
                     {"userId": "aaa_ok", "clientUUID": "11111111-1111-4111-8111-111111111111"},
                     {"userId": "bbb_timeout", "clientUUID": "22222222-2222-4222-8222-222222222222"},
                     {"userId": "stay", "clientUUID": "33333333-3333-4333-8333-333333333333"},
                 ], False, None),
                 ("exit-node-a", 260, [], False, None),
             ]), \
             patch.object(agent.subprocess, "run", side_effect=invoke), \
             patch.object(agent, "acknowledge_roster") as acknowledge, \
             patch.object(agent, "acknowledge_metering") as metering:
            with self.assertRaises((agent.Refusal, agent.subprocess.TimeoutExpired)) as refused:
                agent.run_once(path)
            self.assertEqual(json.loads(path.read_text(encoding="utf-8")), {
                **initial, "installedClients": ["u:aaa_ok", "u:bbb_timeout", "u:stay"],
                "sourceId": "exit-node-a", "startMarker": "boot:1", "userTotals": {"stay": 40},
            })
            self.assertIsInstance(refused.exception, agent.Refusal)
            acknowledge.assert_not_called()
            metering.assert_not_called()
            agent.run_once(path)

        self.assertEqual(live, set())
        acknowledge.assert_called_once()
        metering.assert_called_once()

    def test_a_wedged_api_revokes_then_stops_after_the_first_add_timeout(self) -> None:
        # EXIT-AGENT-ROUND-DEADLINE: each CLI call waits 30 s, so trying every
        # add against a wedged API held the round lock for N x 30 s.
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        path.write_text(json.dumps({**fresh_state(), "installedClients": ["u:old"]}),
                        encoding="utf-8")
        calls: list[tuple[str, str]] = []

        def invoke(arguments, **_kwargs):
            if "inbounduser" in arguments:
                raise agent.subprocess.TimeoutExpired(arguments, 30)
            if "rmu" in arguments:
                calls.append(("remove", arguments[-1]))
                return agent.subprocess.CompletedProcess(
                    arguments, 0, "Removed 1 user(s) in total.", "",
                )
            if "adu" in arguments:
                calls.append(("add", json.loads(Path(arguments[-1]).read_text(
                    encoding="utf-8"))["inbounds"][0]["settings"]["clients"][0]["email"]))
                raise agent.subprocess.TimeoutExpired(arguments, 30)
            return agent.subprocess.CompletedProcess(arguments, 0, "{}", "")

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "xray_start_marker", return_value="boot:1"), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu", "list_users": "inbounduser",
                 "stats_query": "statsquery",
             }), \
             patch.object(agent, "fetch_roster", return_value=("exit-node-a", 200, [
                 {"userId": "aaa", "clientUUID": "11111111-1111-4111-8111-111111111111"},
                 {"userId": "bbb", "clientUUID": "22222222-2222-4222-8222-222222222222"},
             ], False, None)), \
             patch.object(agent.subprocess, "run", side_effect=invoke), \
             patch.object(agent, "acknowledge_roster") as acknowledge:
            with self.assertRaisesRegex(agent.Refusal, "adding u:aaa failed"):
                agent.run_once(path)

        self.assertEqual(calls, [("remove", "u:old"), ("add", "u:aaa")])
        saved = json.loads(path.read_text(encoding="utf-8"))
        self.assertEqual(saved["installedClients"], ["u:aaa"])
        acknowledge.assert_not_called()

    def test_a_failed_hy2_publish_still_revokes_xray_and_keeps_usage_but_is_never_acknowledged(self) -> None:
        # TF-opus-8: a hy2 error used to end the round before the Xray
        # reconcile, so revoked accounts stayed on VLESS and no counter was read.
        # The file has to exist: a missing ledger must not adopt the raw counter
        # (see the following test). An empty existing ledger keeps this growth.
        label = agent.client_label("usr_1")
        path, reconcile, acknowledge = self.run_round(
            server_retire=False, hy2_error=agent.Refusal("injected hy2 write failure"),
            counters={label: 1_500},
            seed_state=fresh_state(),
        )
        reconcile.assert_called_once()
        acknowledge.assert_not_called()
        self.acknowledge_metering.assert_not_called()
        self.assertEqual(json.loads(path.read_text(encoding="utf-8"))["totals"], {label: 1_500})

    def test_a_hy2_failure_on_a_missing_ledger_does_not_publish_the_raw_counter(self) -> None:
        # The outage and disabled-node paths pass ledger_missing into
        # keep_usage_locally. A hy2 failure on a state file that did not exist
        # must do the same: the raw Xray counter is a baseline, not a new
        # lifetime. The next round, with no server watermark, must not report it.
        label = agent.client_label("usr_1")
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        posted: list[dict] = []

        def capture_deliver(_base, _token, state_path, state):
            posted.extend(state["pendingReports"])
            state["pendingReports"] = []
            agent.save_state(state_path, state)
            return len(posted), 0

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token",
                 "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "api_address", return_value="127.0.0.1:10085"), \
             patch.object(agent, "inbound_tag", return_value="vless-in"), \
             patch.object(agent, "require_commands", return_value={"stats_query": "statsquery"}), \
             patch.object(agent, "fetch_roster", return_value=(
                 "exit-node-a", 1_700_000_000, [], False, None,
             )), \
             patch.object(agent, "reconcile_and_read_stable", return_value=(
                 0, 0, {label}, {label: 80}, None,
             )), \
             patch.object(agent, "sync_hy2_roster", side_effect=agent.Refusal("injected hy2 write failure")), \
             patch.object(agent, "acknowledge_roster") as acknowledge, \
             patch.object(agent, "acknowledge_metering") as metering, \
             patch.object(agent, "deliver_queue", side_effect=capture_deliver):
            with self.assertRaisesRegex(agent.Refusal, "injected hy2 write failure"):
                agent.run_once(path)
            acknowledge.assert_not_called()
            metering.assert_not_called()
            saved = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(saved["totals"], {label: 0})
            self.assertEqual(saved["counterBaseline"], {label: 80})
            self.assertNotIn("_ledgerMissing", saved)

            agent.sync_hy2_roster.side_effect = None
            agent.run_once(path)

        self.assertEqual(posted, [])
        saved = json.loads(path.read_text(encoding="utf-8"))
        self.assertEqual(saved["totals"], {label: 0})
        self.assertEqual(saved["counterBaseline"], {label: 80})

    def test_an_unverifiable_live_client_inventory_is_never_acknowledged(self) -> None:
        path, _, acknowledge = self.run_round(
            server_retire=True,
            inventory_known=False,
        )

        acknowledge.assert_not_called()
        self.assertFalse(path.exists())

    def test_a_token_bound_to_another_source_stops_before_reconciliation(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        state = {
            **fresh_state(),
            "sourceId": "exit-node-a",
        }
        path.write_text(json.dumps(state), encoding="utf-8")
        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token",
                 "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "require_commands", return_value={}), \
             patch.object(
                 agent,
                 "fetch_roster",
                 return_value=("exit-node-b", 1_700_000_000, [], False, None),
             ), \
             patch.object(agent, "reconcile_and_read_stable") as reconcile:
            with self.assertRaises(agent.Refusal):
                agent.run_once(path)
        reconcile.assert_not_called()
        self.assertEqual(json.loads(path.read_text(encoding="utf-8")), state)

    def test_revocation_runs_before_metering_checks_and_past_a_failed_removal(self) -> None:
        # A queued report ahead of the roster clock is a metering problem. It
        # used to stop the round before any client was removed, and the first
        # failed removal stopped the rest.
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        path.write_text(json.dumps({**fresh_state(), "sourceId": "exit-node-a",
            "installedClients": ["u:gone_1", "u:gone_2"],
            "pendingReports": [{"reportId": "r", "userId": "usr_1", "sourceId": "exit-node-a",
                                "totalBytes": 1, "observedAt": 1_700_009_999}]}))
        removals: list[str] = []

        def fake_xray(_binary, arguments):
            failed = False
            if "rmu" in arguments:
                label = arguments[-1]
                removals.append(label)
                failed = label == "u:gone_1"
            return type("Result", (), {"returncode": 1 if failed else 0,
                                       "stdout": "" if failed or "rmu" not in arguments else "Removed 1 user(s) in total.",
                                       "stderr": "injected failure" if failed else ""})

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "xray_start_marker", return_value=None), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery",
             }), \
             patch.object(agent, "fetch_roster",
                          return_value=("exit-node-a", 1_700_000_000, [], False, None)), \
             patch.object(agent, "run_xray", fake_xray), \
             patch.object(agent, "sync_hy2_roster") as hy2, \
             patch.object(agent, "acknowledge_roster") as acknowledge:
            with self.assertRaises(agent.Refusal):
                agent.run_once(path)

        hy2.assert_called_once_with([])
        self.assertEqual(removals, ["u:gone_1", "u:gone_2"])
        acknowledge.assert_not_called()

    def test_a_state_file_that_is_not_an_object_still_lets_revocation_run(self) -> None:
        # Valid JSON of the wrong type used to raise AttributeError before any
        # client was removed. It is left untouched for the operator; the round
        # still removes the revoked client and then refuses.
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        path.write_text("[]", encoding="utf-8")
        removals: list[str] = []

        def fake_xray(_binary, arguments):
            if "rmu" in arguments:
                removals.append(arguments[-1])
            stdout = "Removed 1 user(s) in total." if "rmu" in arguments else ""
            return type("Result", (), {"returncode": 0, "stdout": stdout, "stderr": ""})

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "xray_start_marker", return_value=None), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery",
             }), \
             patch.object(agent, "fetch_roster",
                          return_value=("exit-node-a", 1_700_000_000, [], False, None)), \
             patch.object(agent, "installed_clients", return_value={"u:gone"}), \
             patch.object(agent, "run_xray", fake_xray), \
             patch.object(agent, "sync_hy2_roster"), \
             patch.object(agent, "acknowledge_roster") as acknowledge:
            with self.assertRaisesRegex(agent.Refusal, "not a JSON object"):
                agent.run_once(path)

        self.assertEqual(removals, ["u:gone"])
        acknowledge.assert_not_called()
        self.assertEqual(path.read_text(encoding="utf-8"), "[]")

    def test_only_an_explicit_disabled_answer_withdraws_every_client(self) -> None:
        import io

        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        removed: list[str] = []
        listing = json.dumps({"users": [
            {"email": "u:usr_1"}, {"email": agent.LEGACY_CLIENT_EMAIL}, {"email": "operator"},
        ]})

        def fake_xray(_binary, arguments):
            if "rmu" in arguments:
                removed.append(arguments[-1])
            stdout = listing if "inbounduser" in arguments else "Removed 1 user(s) in total." if "rmu" in arguments else ""
            return type("Result", (), {"returncode": 0, "stdout": stdout, "stderr": ""})

        def round_answering(body: bytes) -> None:
            def refuse(request, timeout=None):  # noqa: ARG001
                raise urllib.error.HTTPError(
                    request.full_url, 403, "Forbidden", {}, io.BytesIO(body),
                )
            with patch.dict(agent.os.environ, {
                     "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
                 }, clear=True), \
                 patch.object(agent, "api_base", return_value="https://control.example"), \
                 patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
                 patch.object(agent, "require_commands", return_value={
                     "add_user": "adu", "remove_user": "rmu",
                     "stats_query": "statsquery", "list_users": "inbounduser",
                 }), \
                 patch.object(agent, "run_xray", fake_xray), \
                 patch.object(agent.urllib.request, "build_opener") as opener, \
                 patch.object(agent, "acknowledge_roster") as acknowledge:
                opener.return_value.open.side_effect = refuse
                with self.assertRaises((agent.Refusal, urllib.error.HTTPError)):
                    agent.run_once(path)
            acknowledge.assert_not_called()

        # An edge block or any other refusal is not the control plane's answer.
        round_answering(b"<html>error code: 1010</html>")
        self.assertEqual(removed, [])
        round_answering(json.dumps({"error": {"code": "EXIT_NODE_DISABLED"}}).encode())
        self.assertEqual(sorted(removed), sorted(["u:usr_1", agent.LEGACY_CLIENT_EMAIL]))

    def test_a_superseded_token_withdraws_every_client_and_says_why(self) -> None:
        # #1296: the control plane answers a token rotated away on an active node
        # with the same 403 EXIT_NODE_DISABLED. The agent withdraws and tells the
        # operator the control plane's reason, so a rotation is not read as a
        # disabled node.
        import io

        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        removed: list[str] = []
        listing = json.dumps({"users": [{"email": "u:usr_1"}, {"email": agent.LEGACY_CLIENT_EMAIL}]})

        def fake_xray(_binary, arguments):
            if "rmu" in arguments:
                removed.append(arguments[-1])
            stdout = listing if "inbounduser" in arguments else "Removed 1 user(s) in total." if "rmu" in arguments else ""
            return type("Result", (), {"returncode": 0, "stdout": stdout, "stderr": ""})

        def refuse(request, timeout=None):  # noqa: ARG001
            raise urllib.error.HTTPError(request.full_url, 403, "Forbidden", {}, io.BytesIO(json.dumps({
                "error": {"code": "EXIT_NODE_DISABLED",
                          "message": "Exit node token was superseded by a rotation"},
            }).encode()))

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "old-node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu",
                 "stats_query": "statsquery", "list_users": "inbounduser",
             }), \
             patch.object(agent, "run_xray", fake_xray), \
             patch.object(agent.urllib.request, "build_opener") as opener, \
             patch.object(agent, "acknowledge_roster") as acknowledge:
            opener.return_value.open.side_effect = refuse
            with self.assertRaisesRegex(agent.Refusal, "control plane said: Exit node token was superseded"):
                agent.run_once(path)
        acknowledge.assert_not_called()
        self.assertEqual(sorted(removed), sorted(["u:usr_1", agent.LEGACY_CLIENT_EMAIL]))

    def test_a_disabled_round_still_folds_the_final_counter_sample(self) -> None:
        # TF-opus-4: the withdrawal round never read the counters, so traffic
        # since the last active round (1000 -> 1500) was never kept.
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        label = agent.client_label("usr_1")
        path.write_text(json.dumps({
            **fresh_state(), "sourceId": "exit-node-a", "installedClients": [label],
            "totals": {label: 1_000}, "counterBaseline": {label: 1_000},
            "userTotals": {"usr_1": 1_000},
        }), encoding="utf-8")
        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "xray_start_marker", return_value=None), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery",
             }), \
             patch.object(agent, "fetch_roster",
                          side_effect=agent.NodeDisabled("disabled")), \
             patch.object(agent, "withdraw_disabled_node", return_value=(1, set())), \
             patch.object(agent, "read_counters", return_value={label: 1_500}), \
             patch.object(agent, "acknowledge_roster") as acknowledge:
            with self.assertRaisesRegex(agent.Refusal, "disabled"):
                agent.run_once(path)

        acknowledge.assert_not_called()
        state = json.loads(path.read_text(encoding="utf-8"))
        self.assertEqual(state["totals"], {label: 1_500})
        self.assertEqual(state["userTotals"], {"usr_1": 1_000})

    def test_shared_legacy_retirement_survives_an_xray_restart(self) -> None:
        # Mixed-case override, no live listing, and a durable inventory that no
        # longer names shared-legacy: each used to leave it installed, and the
        # static config brought it back on every Xray restart.
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        path.write_text(json.dumps({**fresh_state(), "installedClients": ["u:usr_1"]}))
        config = Path(directory.name) / "config.json"
        config.write_text(json.dumps({"inbounds": [{
            "tag": "tono-vless", "protocol": "vless", "settings": {"clients": [
                {"id": "11111111-1111-4111-8111-111111111111", "email": agent.LEGACY_CLIENT_EMAIL},
                {"id": "22222222-2222-4222-8222-222222222222", "email": "operator"},
            ]},
        }]}))
        calls: list[list[str]] = []

        def fake_xray(_binary, arguments):
            calls.append(arguments)
            stdout = ('{"stat": []}' if "statsquery" in arguments
                      else "Removed 1 user(s) in total." if "rmu" in arguments
                      else "Added 1 user(s) in total." if "adu" in arguments else "")
            return type("Result", (), {"returncode": 0, "stdout": stdout, "stderr": ""})

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
                 "TONO_RETIRE_SHARED_LEGACY": "True", "TONO_XRAY_CONFIG": str(config),
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "xray_start_marker", return_value=None), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery",
             }), \
             patch.object(agent, "fetch_roster", return_value=("exit-node-a", 1_700_000_000, [
                 {"userId": "usr_1", "clientUUID": "33333333-3333-4333-8333-333333333333",
                  "deviceId": None},
             ], False, None)), \
             patch.object(agent, "run_xray", fake_xray), \
             patch.object(agent, "acknowledge_roster"), \
             patch.object(agent, "acknowledge_metering"):
            agent.run_once(path)

        self.assertIn(agent.LEGACY_CLIENT_EMAIL, [a for c in calls for a in c])
        clients = json.loads(config.read_text())["inbounds"][0]["settings"]["clients"]
        self.assertEqual([client["email"] for client in clients], ["operator"])


class DisabledNodeWithdrawal(unittest.TestCase):
    def test_a_hy2_filesystem_error_still_withdraws_xray_clients(self) -> None:
        # A disabled node must pull every Xray client even when the hy2 allowlist
        # cannot be rewritten; the hy2 failure is still reported.
        with patch.object(agent, "sync_hy2_roster", side_effect=PermissionError("injected lstat failure")), \
             patch.object(agent, "installed_clients", return_value={"tono-usr_1"}), \
             patch.object(agent, "reconcile", return_value=(0, 2, set())) as reconcile:
            with self.assertRaisesRegex(agent.Refusal, "injected lstat failure"):
                agent.withdraw_disabled_node(Path("/unused/xray"), {}, "127.0.0.1:1", "tag", None)
        reconcile.assert_called_once()

    def test_the_disabled_round_tells_the_operator_to_stop_xray_until_re_enabled(self) -> None:
        # TF-opus-3: the withdrawal also pulls shared-legacy from the running
        # Xray, and re-enabling without a restart leaves it removed.
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "exit-node-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "xray_start_marker", return_value=None), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery",
             }), \
             patch.object(agent, "fetch_roster", side_effect=agent.NodeDisabled("disabled")), \
             patch.object(agent, "withdraw_disabled_node", return_value=(2, set())), \
             patch.object(agent, "read_counters", return_value={}):
            with self.assertRaisesRegex(agent.Refusal, "stop tono-xray now.*start it again.*re-enabled"):
                agent.run_once(Path(directory.name) / "state.json")


class Hy2RosterAuthorization(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "auth-allow.sha256"
        self.path.write_text("bootstrap-must-not-survive\n", encoding="utf-8")
        self.path.chmod(0o640)
        patcher = patch.object(agent, "HY2_AUTH_ALLOWLIST", self.path)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.remote = (Path(__file__).resolve().parents[2] /
                       "tooling/scripts/remote/manage-tono-hy2-node.sh").read_text()

    def test_hy2_only_mode_preserves_metering_state_and_never_claims_node_readiness(self):
        state_path = self.path.parent / "state.json"
        original = b'{"sourceId":"unchanged-billing-source","pendingReports":[{"retained":true}]}'
        state_path.write_bytes(original)
        identity = "11111111-1111-4111-8111-111111111111"
        with patch.dict(agent.os.environ, {
            "TONO_API_BASE": "https://api.example.com",
            "TONO_HOME_AGENT_TOKEN": "test-node-token",
            "TONO_SOURCE_ID": "los-angeles-marina",
            "TONO_AGENT_STATE": str(state_path),
        }), patch.object(agent, "fetch_roster", return_value=(
            "los-angeles-marina", 1700000000, [{"clientUUID": identity}], False, None,
        )), patch.object(agent, "run_once") as full_cycle, \
                patch.object(agent, "run_xray") as xray, \
                patch.object(agent, "acknowledge_roster") as roster_ack, \
                patch.object(agent, "acknowledge_metering") as metering_ack:
            agent.main(hy2_roster_only=True)
        full_cycle.assert_not_called()
        xray.assert_not_called()
        roster_ack.assert_not_called()
        metering_ack.assert_not_called()
        self.assertEqual(state_path.read_bytes(), original)
        self.assertIn(agent.hashlib.sha256(identity.encode()).hexdigest(), self.path.read_text())

    def test_hy2_only_mode_and_a_failed_withdrawal_still_say_the_token_was_superseded(self):
        # #1296 review: the reason was printed only when the withdrawal succeeded.
        reason = "Exit node token was superseded by a rotation"
        env = {
            "TONO_API_BASE": "https://api.example.com",
            "TONO_HOME_AGENT_TOKEN": "old-node-token",
            "TONO_SOURCE_ID": "los-angeles-marina",
        }
        with patch.dict(agent.os.environ, env), patch.object(
            agent, "fetch_roster", side_effect=agent.NodeDisabled("disabled", reason),
        ):
            with self.assertRaisesRegex(agent.Refusal, f"hy2 allowlist emptied; control plane said: {reason}"):
                agent.run_hy2_roster_once()
        state_path = self.path.parent / "state.json"
        state_path.write_text(json.dumps({**fresh_state(), "sourceId": "los-angeles-marina"}), encoding="utf-8")
        with patch.dict(agent.os.environ, env, clear=True), \
                patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
                patch.object(agent, "require_commands", return_value={
                    "add_user": "adu", "remove_user": "rmu", "stats_query": "statsquery",
                }), \
                patch.object(agent, "fetch_roster", side_effect=agent.NodeDisabled("disabled", reason)), \
                patch.object(agent, "withdraw_disabled_node", side_effect=agent.Refusal("xray unreachable")), \
                patch.object(agent, "reconcile_and_read_stable", side_effect=agent.Refusal("no xray")), \
                patch.object(agent, "api_base", return_value="https://api.example.com"):
            with self.assertRaisesRegex(agent.Refusal, f"xray unreachable.*control plane said: {reason}"):
                agent.run_once(state_path)

    def test_hy2_only_mode_refuses_another_nodes_roster_before_changing_auth(self):
        original = self.path.read_bytes()
        with patch.dict(agent.os.environ, {
            "TONO_API_BASE": "https://api.example.com",
            "TONO_HOME_AGENT_TOKEN": "test-node-token",
            "TONO_SOURCE_ID": "los-angeles-marina",
        }), patch.object(agent, "fetch_roster", return_value=(
            "another-node", 1700000000, [], False, None,
        )):
            with self.assertRaisesRegex(agent.Refusal, "node identity"):
                agent.run_hy2_roster_once()
        self.assertEqual(self.path.read_bytes(), original)

    def test_live_http_checker_observes_add_revoke_and_empty_roster_without_restart(self):
        # Execute the actual embedded checker, not a duplicate auth implementation.
        code = self.remote.split('cat >"$AUTH_HTTP_PY" <<\'PY\'\n', 1)[1].split("\nPY\n", 1)[0]
        checker = {"__name__": "hy2_auth_under_test"}
        exec(compile(code, "hy2-auth-http.py", "exec"), checker)
        checker["ALLOW"] = self.path
        server = ThreadingHTTPServer(("127.0.0.1", 0), checker["Handler"])
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)

        def accepts(identity):
            request = agent.urllib.request.Request(
                f"http://127.0.0.1:{server.server_port}/auth",
                data=json.dumps({"auth": identity}).encode(),
                headers={"Content-Type": "application/json"}, method="POST",
            )
            with agent.urllib.request.urlopen(request, timeout=2) as response:
                return json.loads(response.read())["ok"]

        first = "11111111-1111-4111-8111-111111111111"
        replacement = "22222222-2222-4222-8222-222222222222"
        agent.sync_hy2_roster([{"clientUUID": first}])
        self.assertTrue(accepts(first))
        self.assertFalse(accepts(replacement))
        first_inode = self.path.stat().st_ino
        agent.sync_hy2_roster([{"clientUUID": replacement}])
        self.assertNotEqual(first_inode, self.path.stat().st_ino)
        self.assertFalse(accepts(first))
        self.assertTrue(accepts(replacement))
        agent.sync_hy2_roster([])
        self.assertFalse(accepts(first))
        self.assertFalse(accepts(replacement))
        self.assertEqual(self.path.read_text(), agent.HY2_ROSTER_MARKER + "\n")
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o640)
        # Single-file namespace binds would pin the old inode on a real node.
        self.assertIn("ReadOnlyPaths=$INSTALL_ROOT\n", self.remote)
        self.assertNotIn("ReadOnlyPaths=$AUTH_ALLOWLIST", self.remote)

    def test_failed_atomic_publish_preserves_the_previous_complete_list(self):
        before = self.path.read_bytes()
        with patch.object(agent.os, "replace", side_effect=OSError("injected rename failure")):
            with self.assertRaisesRegex(agent.Refusal, "could not be published"):
                agent.sync_hy2_roster([])
        self.assertEqual(self.path.read_bytes(), before)
        self.assertEqual(list(self.path.parent.glob(".auth-allow-*")), [])

    def test_static_sync_cannot_restore_credentials_after_managed_empty_revocation(self):
        agent.sync_hy2_roster([])
        start = self.remote.index("refuse_managed_allowlist_sync() {")
        end = self.remote.index("\n}\n", start) + 3
        # Only the pure guard is executed; no SSH/systemd/Xray operation runs.
        result = agent.subprocess.run([
            "bash", "-c",
            'fail() { printf "%s\n" "$*" >&2; exit 1; }; ' +
            self.remote[start:end] + '\nAUTH_ALLOWLIST="$1"; refuse_managed_allowlist_sync',
            "guard-test", str(self.path),
        ], capture_output=True, text=True, timeout=3)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("owned by exit-agent", result.stderr)
        self.assertEqual(self.path.read_text(), agent.HY2_ROSTER_MARKER + "\n")


class FakeHysteria:
    """The hysteria trafficStats API: one connection is cut per kick with traffic."""

    def __init__(self, test: unittest.TestCase, directory: Path) -> None:
        self.traffic: dict[str, dict[str, int]] = {}
        self.online: dict[str, int] = {}
        self.idle: set[str] = set()
        self.kicks: list[list[str]] = []
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args) -> None:
                return

            def answer(self, status: int, document: object = None) -> None:
                body = json.dumps(document).encode() if document is not None else b""
                self.send_response(status)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def authorized(self) -> bool:
                if self.headers.get("Authorization") == "s3cret":
                    return True
                self.answer(401)
                return False

            def do_GET(self) -> None:
                if self.authorized():
                    self.answer(200, {"/traffic": fake.traffic, "/online": fake.online}[self.path])

            def do_POST(self) -> None:
                if not self.authorized():
                    return
                ids = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                fake.kicks.append(ids)
                for session in ids:
                    if session in fake.online and session not in fake.idle:
                        fake.online[session] -= 1
                        if not fake.online[session]:
                            del fake.online[session]
                self.answer(200)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        test.addCleanup(self.server.server_close)
        test.addCleanup(self.server.shutdown)
        self.settings = directory / agent.HY2_STATS_FILE
        self.write_settings()

    def write_settings(self, secret: str = "s3cret") -> None:
        self.settings.write_text(json.dumps({"port": self.server.server_port, "secret": secret}))
        self.settings.chmod(0o600)


class Hy2Sessions(unittest.TestCase):
    ALICE = {"userId": "alice", "deviceId": "d1", "clientUUID": "11111111-1111-4111-8111-111111111111"}
    BOB = {"userId": "bob", "deviceId": "d2", "clientUUID": "22222222-2222-4222-8222-222222222222"}

    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        allowlist = Path(directory.name) / "auth-allow.sha256"
        allowlist.write_text("")
        allowlist.chmod(0o640)
        self.marker = "boot:1:1"
        for patcher in (
            patch.object(agent, "HY2_AUTH_ALLOWLIST", allowlist),
            patch.object(agent, "hy2_start_marker", side_effect=lambda: self.marker),
            patch.object(agent.time, "sleep"),
        ):
            patcher.start()
            self.addCleanup(patcher.stop)
        self.hysteria = FakeHysteria(self, Path(directory.name))
        self.alice = agent.hy2_session_id(self.ALICE["clientUUID"])
        self.bob = agent.hy2_session_id(self.BOB["clientUUID"])
        self.label = agent.client_label("alice", "d1", self.ALICE["clientUUID"])

    def switches(self, *names: str) -> None:
        environ = {name: "1" for name in names}
        patcher = patch.dict(agent.os.environ, environ)
        patcher.start()
        self.addCleanup(patcher.stop)

    def state(self) -> dict:
        return {"totals": {self.label: 100}, "counterBaseline": {self.label: 100},
                "pendingReports": [], "userTotals": {"alice": 100}}

    def moved(self, session: str, tx: int, rx: int) -> None:
        self.hysteria.traffic[session] = {"tx": tx, "rx": rx}

    def test_both_features_are_off_unless_switched_on(self) -> None:
        self.hysteria.online = {self.bob: 1}
        self.moved(self.alice, 5, 5)
        agent.sync_hy2_roster([self.ALICE])
        state = self.state()
        self.assertEqual(agent.kick_revoked_hy2(), 0)
        self.assertIsNone(agent.note_hy2_usage(state, [self.ALICE]))
        self.assertEqual(state, self.state())
        self.assertEqual(self.hysteria.kicks, [])

    def test_each_switch_works_without_the_other(self) -> None:
        self.hysteria.online = {self.bob: 1}
        agent.sync_hy2_roster([self.ALICE])
        with patch.dict(agent.os.environ, {"TONO_HY2_METERING": "1"}):
            self.assertEqual(agent.kick_revoked_hy2(), 0)
        with patch.dict(agent.os.environ, {"TONO_HY2_KICK_REVOKED": "1"}):
            state = self.state()
            agent.note_hy2_usage(state, [self.ALICE])
            self.assertEqual(state, self.state())
            self.assertEqual(agent.kick_revoked_hy2(), 1)

    def test_every_connection_of_a_revoked_account_is_cut_and_others_stay(self) -> None:
        self.switches("TONO_HY2_KICK_REVOKED")
        self.hysteria.online = {self.alice: 2, self.bob: 3}
        agent.sync_hy2_roster([self.ALICE])
        self.assertEqual(agent.kick_revoked_hy2(), 1)
        self.assertEqual(self.hysteria.online, {self.alice: 2})
        self.assertEqual(self.hysteria.kicks, [[self.bob]] * 3)

    def test_an_idle_revoked_session_is_armed_without_failing_the_round(self) -> None:
        self.switches("TONO_HY2_KICK_REVOKED")
        self.hysteria.online, self.hysteria.idle = {self.bob: 1}, {self.bob}
        agent.sync_hy2_roster([])
        self.assertEqual(agent.kick_revoked_hy2(), 1)
        self.assertEqual(len(self.hysteria.kicks), agent.HY2_KICK_PASSES)

    def test_a_static_allowlist_is_never_used_to_cut_sessions(self) -> None:
        self.switches("TONO_HY2_KICK_REVOKED")
        self.hysteria.online = {self.bob: 1}
        with self.assertRaisesRegex(agent.Refusal, "not owned by this agent"):
            agent.kick_revoked_hy2()
        self.assertEqual(self.hysteria.kicks, [])

    def test_a_wrong_secret_or_readable_settings_file_is_refused(self) -> None:
        self.switches("TONO_HY2_KICK_REVOKED")
        agent.sync_hy2_roster([])
        self.hysteria.write_settings("wrong")
        with self.assertRaisesRegex(agent.Refusal, "answered 401"):
            agent.kick_revoked_hy2()
        self.hysteria.settings.chmod(0o644)
        with self.assertRaisesRegex(agent.Refusal, "not a private"):
            agent.kick_revoked_hy2()
        self.hysteria.settings.unlink()
        with self.assertRaisesRegex(agent.Refusal, "not enabled on this node"):
            agent.kick_revoked_hy2()

    def test_traffic_before_the_switch_is_not_billed_and_later_traffic_is(self) -> None:
        self.switches("TONO_HY2_METERING")
        self.moved(self.alice, 5_000, 5_000)
        self.moved("0" * 12, 9, 9)
        state = self.state()
        self.assertIsNone(agent.note_hy2_usage(state, [self.ALICE]))
        self.assertEqual(state["totals"], {self.label: 100})
        self.moved(self.alice, 5_010, 5_020)
        self.moved("0" * 12, 99, 99)
        self.assertIsNone(agent.note_hy2_usage(state, [self.ALICE]))
        self.assertEqual(state["totals"], {self.label: 130})
        # The Xray fold that follows keeps the hy2 bytes and adds its own.
        self.assertEqual(agent.lifetime_totals(state, {self.label: 107}), {self.label: 137})
        self.assertEqual(state["userTotals"], {"alice": 100})

    def test_a_hysteria_restart_counts_the_whole_new_reading_once(self) -> None:
        self.switches("TONO_HY2_METERING")
        state = self.state()
        self.moved(self.alice, 10, 0)
        agent.note_hy2_usage(state, [self.ALICE])
        # Past the old figure already, so only the marker can tell.
        self.marker = "boot:2:2"
        self.moved(self.alice, 25, 0)
        agent.note_hy2_usage(state, [self.ALICE])
        self.assertEqual(state["totals"][self.label], 125)
        # Without a marker, a counter that shrank says the same.
        self.marker = None
        self.moved(self.alice, 7, 0)
        agent.note_hy2_usage(state, [self.ALICE])
        self.assertEqual(state["totals"][self.label], 132)
        agent.note_hy2_usage(state, [self.ALICE])
        self.assertEqual(state["totals"][self.label], 132)

    def test_a_revoked_account_still_owns_its_last_bytes(self) -> None:
        self.switches("TONO_HY2_METERING")
        state = self.state()
        agent.note_hy2_usage(state, [self.ALICE, self.BOB])
        self.moved(self.bob, 40, 2)
        agent.note_hy2_usage(state, [self.ALICE])
        self.assertEqual(agent.aggregate_user_totals(state["totals"]), {"alice": 100, "bob": 42})
        # Unreachable control plane, no roster: the remembered owner is used.
        self.moved(self.bob, 50, 2)
        agent.note_hy2_usage(state, None)
        self.assertEqual(agent.aggregate_user_totals(state["totals"])["bob"], 52)

    def test_switching_off_and_on_again_forgives_the_gap(self) -> None:
        state = self.state()
        with patch.dict(agent.os.environ, {"TONO_HY2_METERING": "1"}):
            agent.note_hy2_usage(state, [self.ALICE])
        self.moved(self.alice, 1_000, 0)
        agent.note_hy2_usage(state, [self.ALICE])
        self.assertNotIn("hy2Usage", state)
        with patch.dict(agent.os.environ, {"TONO_HY2_METERING": "1"}):
            agent.note_hy2_usage(state, [self.ALICE])
        self.assertEqual(state["totals"], {self.label: 100})

    def test_an_unreadable_counter_changes_nothing_and_is_caught_up_later(self) -> None:
        self.switches("TONO_HY2_METERING")
        state = self.state()
        agent.note_hy2_usage(state, [self.ALICE])
        before = json.dumps(state, sort_keys=True)
        self.moved(self.alice, 30, 0)
        self.hysteria.write_settings("wrong")
        self.assertIn("hy2 usage not counted", str(agent.note_hy2_usage(state, [self.ALICE])))
        self.assertEqual(json.dumps(state, sort_keys=True), before)
        self.hysteria.write_settings()
        self.assertIsNone(agent.note_hy2_usage(state, [self.ALICE]))
        self.assertEqual(state["totals"][self.label], 130)

    def run_round(self, state_path: Path, counters: dict[str, int]) -> tuple[list, bool, bool]:
        """One whole round against the fake hysteria; Xray and the network are mocked."""
        sent: list = []

        def deliver(_base, _token, path, state):
            sent.extend(state["pendingReports"])
            state["pendingReports"] = []
            agent.save_state(path, state)
            return len(sent), 0

        with patch.dict(agent.os.environ, {
            "TONO_API_BASE": "https://api.example.com",
            "TONO_HOME_AGENT_TOKEN": "test-node-token",
            "TONO_SOURCE_ID": "node-a",
            "TONO_AGENT_STATE": str(state_path),
        }), patch.object(agent, "xray_binary", return_value=Path("/nonexistent/xray")), \
                patch.object(agent, "require_commands", return_value={}), \
                patch.object(agent, "node_home_commands_present", return_value=False), \
                patch.object(agent, "fetch_roster", return_value=(
                    "node-a", 1_700_000_000, [self.ALICE], False, {"alice": 0})), \
                patch.object(agent, "reconcile_and_read_stable", return_value=(
                    0, 0, {self.label}, counters, "xray:1")), \
                patch.object(agent, "acknowledge_roster") as roster_ack, \
                patch.object(agent, "acknowledge_metering") as metering_ack, \
                patch.object(agent, "deliver_queue", side_effect=deliver):
            try:
                agent.run_once(state_path)
            except agent.Refusal as error:
                self.refusal = str(error)
        return sent, roster_ack.called, metering_ack.called

    def test_a_round_reports_xray_and_hy2_bytes_together(self) -> None:
        self.switches("TONO_HY2_METERING", "TONO_HY2_KICK_REVOKED")
        self.hysteria.online = {self.alice: 1, self.bob: 1}
        state_path = self.hysteria.settings.parent / "state.json"
        state_path.write_text(json.dumps({**self.state(), "sourceId": "node-a"}))
        self.moved(self.alice, 7, 0)
        self.assertEqual(self.run_round(state_path, {self.label: 100}), ([], True, True))
        self.assertEqual(self.hysteria.online, {self.alice: 1})
        self.moved(self.alice, 10, 20)
        sent, *acks = self.run_round(state_path, {self.label: 105})
        self.assertEqual([(r["userId"], r["totalBytes"]) for r in sent], [("alice", 128)])
        self.assertEqual(acks, [True, True])
        # Stats API gone: Xray usage is still reported, only the metering ACK waits.
        self.hysteria.write_settings("wrong")
        with patch.dict(agent.os.environ, {"TONO_HY2_KICK_REVOKED": "0"}):
            sent, *acks = self.run_round(state_path, {self.label: 110})
        self.assertEqual([r["totalBytes"] for r in sent], [133])
        self.assertEqual(acks, [True, False])
        self.assertIn("hy2 usage not counted", self.refusal)
        # With the kick switch on, an unverified cut keeps the whole round unacknowledged.
        self.assertEqual(self.run_round(state_path, {self.label: 111}), ([], False, False))


class XrayHy2Inbound(unittest.TestCase):
    """The hy2 inbound inside Xray, against outputs of the official v26.12.22."""

    ALICE = Hy2Sessions.ALICE
    BOB = Hy2Sessions.BOB
    COMMANDS = {"add_user": "adu", "remove_user": "rmu", "list_users": "inbounduser"}

    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.config = Path(directory.name) / "config.json"
        self.config.write_text(json.dumps({"inbounds": [{"tag": agent.HY2_INBOUND_TAG}]}))
        self.users: dict[str, int] = {}
        self.added: list[dict] = []
        self.removed: list[str] = []
        self.broken = ""
        for patcher in (
            patch.dict(agent.os.environ, {"TONO_XRAY_CONFIG": str(self.config)}),
            patch.object(agent, "run_xray", side_effect=self.xray),
        ):
            patcher.start()
            self.addCleanup(patcher.stop)

    def xray(self, _binary: Path, arguments: list[str]):
        verb, out = arguments[1], ""
        if verb == "inbounduser":
            self.assertIn(f"--tag={agent.HY2_INBOUND_TAG}", arguments)
            out = json.dumps({"users": [
                {"email": label, **({"level": level} if level else {})}
                for label, level in self.users.items()]})
        elif verb == "rmu":
            ok = self.broken != "rmu"
            if ok:
                self.users.pop(arguments[-1])
                self.removed.append(arguments[-1])
            out = f"Removed {int(ok)} user(s) in total."
        elif verb == "adu":
            inbound = json.loads(Path(arguments[-1]).read_text())["inbounds"][0]
            self.assertEqual((inbound["tag"], inbound["protocol"]), (agent.HY2_INBOUND_TAG, "hysteria"))
            client = inbound["settings"]["clients"][0]
            self.added.append(client)
            self.users[client["email"]] = client["level"]
            out = "result: ok\nAdded 1 user(s) in total."
        return agent.subprocess.CompletedProcess(arguments, int(self.broken == verb == "inbounduser"), out, "")

    def sync(self, *roster: dict) -> None:
        agent.reconcile_xray_hy2(Path("/xray"), self.COMMANDS, "127.0.0.1:10085", list(roster))

    def label(self, entry: dict) -> str:
        return agent.client_label(entry["userId"], entry["deviceId"], entry["clientUUID"])

    def test_the_inbound_follows_the_roster_and_is_not_counted_by_default(self) -> None:
        self.users["added-by-hand"] = 0
        self.sync(self.ALICE, self.BOB)
        self.assertEqual({client["level"] for client in self.added}, {agent.HY2_UNCOUNTED_LEVEL})
        self.assertEqual(self.added[0]["auth"], self.ALICE["clientUUID"])
        self.sync(self.ALICE)
        self.assertEqual(self.removed, [self.label(self.BOB)])
        self.assertEqual(set(self.users), {self.label(self.ALICE), "added-by-hand"})
        self.assertEqual(len(self.added), 2)

    def test_changing_the_metering_switch_never_reinstalls_a_connected_account(self) -> None:
        self.sync(self.ALICE)
        with patch.dict(agent.os.environ, {"TONO_HY2_METERING": "1"}):
            self.sync(self.ALICE, self.BOB)
        self.assertEqual(self.removed, [])
        self.assertEqual(self.users, {self.label(self.ALICE): agent.HY2_UNCOUNTED_LEVEL,
                                      self.label(self.BOB): 0})

    def test_a_failed_removal_or_listing_is_a_refusal(self) -> None:
        self.sync(self.ALICE, self.BOB)
        self.broken = "rmu"
        with self.assertRaisesRegex(agent.Refusal, "removing .* from hy2 failed"):
            self.sync(self.ALICE)
        self.broken = "inbounduser"
        with self.assertRaisesRegex(agent.Refusal, "could not be listed"):
            self.sync(self.ALICE)

    def test_a_node_without_the_inbound_is_left_alone(self) -> None:
        self.config.write_text(json.dumps({"inbounds": [{"tag": "tono-vless"}]}))
        self.sync(self.ALICE)
        self.config.unlink()
        self.sync(self.ALICE)
        agent.run_xray.assert_not_called()
        self.config.write_text("{")
        with self.assertRaisesRegex(agent.Refusal, "what serves hy2"):
            self.sync(self.ALICE)

    def test_the_old_services_switches_do_nothing_once_xray_serves_hy2(self) -> None:
        with patch.object(agent, "HY2_AUTH_ALLOWLIST", self.config), \
                patch.dict(agent.os.environ, {"TONO_HY2_KICK_REVOKED": "1", "TONO_HY2_METERING": "1"}):
            self.assertFalse(agent.hy2_switch("TONO_HY2_KICK_REVOKED"))
            self.assertFalse(agent.hy2_switch("TONO_HY2_METERING"))
            self.config.write_text("{}")
            self.assertTrue(agent.hy2_switch("TONO_HY2_KICK_REVOKED"))


class Labels(unittest.TestCase):
    def test_the_label_written_is_the_label_the_control_plane_issues(self) -> None:
        # The control plane hands out `u:<userId>` and the fleet audit counts
        # labels in that form. A bare userId makes every account on the node look
        # absent to one of the three.
        self.assertEqual(agent.client_label("usr_1"), "u:usr_1")
        self.assertEqual(agent.attributed_user(agent.client_label("usr_1")), "usr_1")

    def test_a_label_that_is_not_ours_is_attributed_to_nobody(self) -> None:
        # `shared-legacy` carries the whole fleet's traffic and hand-added entries
        # carry somebody's else. Billing either to an account bills the wrong one.
        self.assertIsNone(agent.attributed_user(agent.LEGACY_CLIENT_EMAIL))
        self.assertIsNone(agent.attributed_user("ops-laptop"))
        self.assertIsNone(agent.attributed_user("u:"))


class SourceIdentity(unittest.TestCase):
    def setUp(self) -> None:
        patcher = patch.dict(agent.os.environ, {}, clear=True)
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_the_source_can_be_the_control_plane_exit_node_id(self) -> None:
        state = fresh_state()
        with patch.dict(agent.os.environ, {"TONO_SOURCE_ID": "exit_node_123"}, clear=True):
            self.assertEqual(agent.source_id(state), "exit_node_123")

    def test_the_source_is_the_machine_identity_and_does_not_change_per_run(self) -> None:
        # A source that changed per run would read on the server as a new exit
        # each time, and the same account would be counted once per run.
        state = fresh_state()
        with patch.object(agent, "machine_identity", return_value="0123456789abcdef"):
            first = agent.source_id(state)
            second = agent.source_id(dict(state))
        self.assertEqual(first, "0123456789abcdef")
        self.assertEqual(first, second)
        self.assertEqual(state["sourceId"], first)

    def test_two_clones_of_one_image_do_not_present_the_same_name(self) -> None:
        # These nodes are provisioned from cloned images, and a clone carries the
        # source image's /etc/machine-id. Two exits under one name do not merely
        # merge: each reads the other's lower figure as a counter reset, and the
        # account's total runs away until enforcement revokes a paying customer.
        with tempfile.TemporaryDirectory() as directory:
            machine_id = Path(directory) / "machine-id"
            machine_id.write_text("0123456789abcdef0123456789abcdef\n", encoding="utf-8")
            with patch.object(agent, "Path", lambda _: machine_id):
                with patch.object(agent.socket, "gethostname", return_value="tono-exit-hk-1"):
                    first = agent.machine_identity()
                with patch.object(agent.socket, "gethostname", return_value="tono-exit-hk-2"):
                    second = agent.machine_identity()
        self.assertNotEqual(first, second)
        # And the part set per node survives the 64-character limit.
        self.assertTrue(first.startswith("tono-exit-hk-1"))

    def test_long_equal_hostnames_keep_the_machine_identity_in_the_source(self) -> None:
        hostname = "h" * 64
        first_state = fresh_state()
        second_state = fresh_state()
        with patch.object(agent, "machine_identity", return_value=f"{hostname}-machine-a"):
            first = agent.source_id(first_state)
        with patch.object(agent, "machine_identity", return_value=f"{hostname}-machine-b"):
            second = agent.source_id(second_state)
        self.assertNotEqual(first, second)
        self.assertEqual(len(first), 64)
        self.assertEqual(len(second), 64)

    def test_an_unusable_identity_is_refused_rather_than_invented(self) -> None:
        with patch.object(agent, "machine_identity", return_value="   "):
            with self.assertRaises(agent.Refusal):
                agent.source_id(fresh_state())

    def test_a_changed_source_is_refused_without_mutating_billing_state(self) -> None:
        # A rename cannot be made exactly-once: an old queued cumulative report
        # may or may not already have reached the old ledger. Rewriting it under
        # the new source can double-charge history; dropping it can lose usage.
        # Provision the node with this durable source identity instead.
        state = fresh_state()
        state["sourceId"] = "old-node"
        state["totals"] = {"u:usr_1": 900}
        state["counterBaseline"] = {"u:usr_1": 900}
        state["userTotals"] = {"usr_1": 900}
        state["pendingReports"] = [{
            "reportId": "pending-1",
            "userId": "usr_1",
            "sourceId": "old-node",
            "totalBytes": 900,
            "observedAt": 10,
        }]
        before = json.loads(json.dumps(state))
        with patch.object(agent, "machine_identity", return_value="new-node"):
            with self.assertRaises(agent.Refusal):
                agent.source_id(state)
        self.assertEqual(state, before)


class MultipleExits(unittest.TestCase):
    def test_two_exits_report_the_same_account_under_their_own_names(self) -> None:
        # Each exit reports only the bytes that crossed it, and names itself, so
        # the server can add the two rather than fold them to the larger one. The
        # sum is what an account spread over several exits actually used.
        reports = []
        for source, counters in (("exit-a", {"u:usr_1": 300}), ("exit-b", {"u:usr_1": 700})):
            state = fresh_state()
            state["sourceId"] = source
            totals = agent.lifetime_totals(state, counters)
            for label, total in totals.items():
                reports.append({
                    "reportId": f"{source}-1",
                    "userId": agent.attributed_user(label),
                    "sourceId": source,
                    "totalBytes": total,
                    "observedAt": 10,
                })
        self.assertEqual({report["sourceId"] for report in reports}, {"exit-a", "exit-b"})
        self.assertEqual({report["userId"] for report in reports}, {"usr_1"})
        self.assertEqual(sum(report["totalBytes"] for report in reports), 1000)

    def test_report_timestamps_follow_the_roster_clock_and_remain_strictly_monotonic(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        path.write_text(json.dumps(fresh_state()), encoding="utf-8")
        delivered: list[dict] = []

        def fake_deliver(base: str, token: str, queue_path: Path, state: dict):
            delivered.extend(dict(report) for report in state["pendingReports"])
            count = len(state["pendingReports"])
            state["pendingReports"] = []
            agent.save_state(queue_path, state)
            return count, 0

        stable_rounds = [
            (0, 0, {"u:usr_1"}, {"u:usr_1": 10}, None),
            (0, 0, {"u:usr_1"}, {"u:usr_1": 20}, None),
        ]
        with patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "env", return_value="node-token"), \
             patch.object(agent, "xray_binary", return_value=Path("/xray")), \
             patch.object(agent, "require_commands", return_value={}), \
             patch.object(
                 agent,
                 "fetch_roster",
                 return_value=("node-token", 500, [], False, None),
             ), \
             patch.object(agent, "reconcile_and_read_stable", side_effect=stable_rounds), \
             patch.object(agent, "acknowledge_roster"), \
             patch.object(agent, "acknowledge_metering"), \
             patch.object(agent, "deliver_queue", side_effect=fake_deliver), \
             patch.object(agent.time, "time", return_value=100):
            agent.run_once(path)
            agent.run_once(path)

        self.assertEqual(
            [report["observedAt"] for report in delivered],
            [500, 501],
            "the control-plane roster clock must survive a backwards local clock and same-second runs",
        )
        self.assertEqual([report.get("protocolVersion") for report in delivered], [2, 2])

    def test_a_timestamp_beyond_the_server_window_keeps_usage_uncommitted(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        initial = {
            **fresh_state(),
            "sourceId": "node-under-test",
            "lastReportObservedAt": 1_000,
        }
        path.write_text(json.dumps(initial), encoding="utf-8")

        with patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "env", return_value="node-under-test"), \
             patch.object(agent, "xray_binary", return_value=Path("/xray")), \
             patch.object(agent, "require_commands", return_value={}), \
             patch.object(
                 agent,
                 "fetch_roster",
                 return_value=("node-under-test", 100, [], False, None),
             ), \
             patch.object(
                 agent,
                 "reconcile_and_read_stable",
                 return_value=(0, 0, {"u:usr_1"}, {"u:usr_1": 10}, None),
             ), \
             patch.object(agent, "acknowledge_roster"), \
             patch.object(agent, "acknowledge_metering"), \
             patch.object(agent, "deliver_queue", return_value=(1, 0)) as deliver:
            with self.assertRaises(agent.Refusal):
                agent.run_once(path)

        # Folded but not reported: the next round inside the window reports it.
        self.assertEqual(json.loads(path.read_text(encoding="utf-8")), {
            **initial, "installedClients": ["u:usr_1"],
            "totals": {"u:usr_1": 10}, "counterBaseline": {"u:usr_1": 10}, "userTotals": {},
        })
        deliver.assert_not_called()

    def test_a_queued_future_timestamp_is_not_dropped_on_replay(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        initial = {
            **fresh_state(),
            "sourceId": "node-under-test",
            "lastReportObservedAt": 1_000,
            "pendingReports": [{
                "reportId": "future-1",
                "userId": "usr_1",
                "sourceId": "node-under-test",
                "totalBytes": 10,
                "observedAt": 1_000,
            }],
        }
        path.write_text(json.dumps(initial), encoding="utf-8")

        with patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "env", return_value="node-under-test"), \
             patch.object(agent, "xray_binary", return_value=Path("/xray")), \
             patch.object(agent, "require_commands", return_value={}), \
             patch.object(
                 agent,
                 "fetch_roster",
                 return_value=("node-under-test", 100, [], False, None),
             ), \
             patch.object(
                 agent,
                 "reconcile_and_read_stable",
                 return_value=(0, 0, set(), {}, None),
             ) as reconcile, \
             patch.object(agent, "acknowledge_roster"), \
             patch.object(agent, "acknowledge_metering"), \
             patch.object(agent, "deliver_queue", return_value=(1, 0)) as deliver:
            with self.assertRaises(agent.Refusal):
                agent.run_once(path)

        # Revocation is enforced first. The queued report stays, and the known
        # empty inventory is recorded without reporting anything new.
        reconcile.assert_called_once()
        deliver.assert_not_called()
        self.assertEqual(json.loads(path.read_text(encoding="utf-8")), {
            **initial, "installedClients": [], "userTotals": {},
        })

    def test_a_queued_report_is_superseded_only_within_its_own_source(self) -> None:
        # Collapsing the queue across sources would drop one exit's figure in
        # favour of another's, which is the same fault as folding with MAX.
        queued = [
            {"reportId": "a1", "userId": "usr_1", "sourceId": "exit-a", "totalBytes": 300},
            {"reportId": "b1", "userId": "usr_1", "sourceId": "exit-b", "totalBytes": 700},
        ]
        fresh = [
            {"reportId": "a2", "userId": "usr_1", "sourceId": "exit-a", "totalBytes": 450},
        ]
        merged = agent.merge_reports(queued, fresh)
        self.assertEqual(
            {(report["sourceId"], report["totalBytes"]) for report in merged},
            {("exit-a", 450), ("exit-b", 700)},
        )

    def test_a_report_without_a_source_keeps_its_place_in_the_queue(self) -> None:
        # A state file written before this agent named its source still holds
        # reports without one. They belong to the legacy source and are delivered,
        # not dropped.
        queued = [{"reportId": "old", "userId": "usr_1", "totalBytes": 900}]
        merged = agent.merge_reports(queued, [])
        self.assertEqual(merged, queued)

    def test_traffic_on_the_shared_credential_is_never_queued(self) -> None:
        queued = [{"reportId": "x", "userId": agent.LEGACY_CLIENT_EMAIL, "totalBytes": 900}]
        self.assertEqual(agent.merge_reports(queued, []), [])


class ReconcileSafety(unittest.TestCase):
    def setUp(self) -> None:
        self.calls: list[list[str]] = []
        self.adu_docs: list[dict] = []
        self.result = type("Result", (), {"returncode": 0, "stdout": "Added 1 user(s) in total.", "stderr": ""})

        def fake_run(_binary, arguments):
            self.calls.append(arguments)
            if "adu" in arguments:
                self.adu_docs.append(json.loads(Path(arguments[-1]).read_text()))
            if "rmu" in arguments:
                return type("Result", (), {"returncode": 0, "stdout": "Removed 1 user(s) in total.", "stderr": ""})
            return self.result

        patcher = patch.object(agent, "run_xray", fake_run)
        patcher.start()
        self.addCleanup(patcher.stop)

    def reconcile(self, roster, listed, recorded):
        return agent.reconcile(
            Path("/unused"),
            {"add_user": "adu", "remove_user": "rmu"},
            "127.0.0.1:10085",
            "tono-vless",
            roster,
            listed,
            recorded,
        )

    def test_a_verified_empty_roster_removes_only_managed_clients(self) -> None:
        added, removed, installed = self.reconcile([], {"u:usr_1", agent.LEGACY_CLIENT_EMAIL}, None)
        self.assertEqual((added, removed), (0, 1))
        self.assertEqual(installed, {agent.LEGACY_CLIENT_EMAIL})
        self.assertEqual(len(self.calls), 1)
        self.assertIn("u:usr_1", self.calls[0])

    def test_an_empty_roster_with_no_installed_inventory_removes_nothing(self) -> None:
        added, removed, installed = self.reconcile([], None, None)
        self.assertEqual((added, removed), (0, 0))
        self.assertIsNone(installed)
        self.assertEqual(self.calls, [])

    def test_an_empty_roster_uses_the_durable_inventory_when_listing_is_unavailable(self) -> None:
        added, removed, installed = self.reconcile([], None, {"u:usr_1"})
        self.assertEqual((added, removed), (0, 1))
        self.assertEqual(installed, set())
        self.assertIn("u:usr_1", self.calls[0])

    def test_a_removal_timeout_does_not_skip_later_revocations(self) -> None:
        attempted = []

        def remove(_binary, _command, _address, _tag, label):
            attempted.append(label)
            if label == "u:aaa_timeout":
                raise agent.subprocess.TimeoutExpired("xray", 30)
            return agent.subprocess.CompletedProcess([], 0, "Removed 1 user(s) in total.", "")

        with patch.object(agent, "remove_inbound_user", side_effect=remove):
            with self.assertRaisesRegex(agent.Refusal, "TimeoutExpired") as refused:
                self.reconcile([], None, {"u:aaa_timeout", "u:zzz_revoked"})

        self.assertEqual(attempted, ["u:aaa_timeout", "u:zzz_revoked"])
        self.assertEqual(agent.refusal_installed(refused.exception), {"u:aaa_timeout"})

    def test_nothing_is_removed_when_the_installed_set_is_unknown(self) -> None:
        # Counters used to stand in for this. They are created on first connect
        # and outlive the client, so every active customer looked removable — and
        # removal is the disconnect path.
        added, removed, installed = self.reconcile(
            [{"userId": "usr_1", "clientUUID": "11111111-1111-4111-8111-111111111111"}],
            None,
            None,
        )
        self.assertEqual(removed, 0)
        self.assertEqual(added, 1)
        self.assertIsNone(installed)
        self.assertTrue(all("rmu" not in call for call in self.calls))

    def test_dual_phase_remembers_shared_legacy_until_it_is_retired(self) -> None:
        added, removed, installed = self.reconcile(
            [{"userId": "usr_1", "clientUUID": "11111111-1111-4111-8111-111111111111"}],
            {"u:usr_1", agent.LEGACY_CLIENT_EMAIL},
            None,
        )

        self.assertEqual((added, removed), (0, 0))
        self.assertEqual(installed, {"u:usr_1", agent.LEGACY_CLIENT_EMAIL})

    def test_an_early_shared_legacy_removal_is_counted(self) -> None:
        # TF-opus-6: without a live listing shared-legacy is removed first and
        # was left out of the count (legacy + one u: client reported 1).
        _, removed, _ = agent.reconcile(
            Path("/unused"), {"add_user": "adu", "remove_user": "rmu"}, "127.0.0.1:10085",
            "tono-vless", [], None, {"u:usr_1", agent.LEGACY_CLIENT_EMAIL},
            retire_shared_legacy=True,
        )
        self.assertEqual(removed, 2)

    def test_an_early_shared_legacy_removal_is_counted_with_no_inventory(self) -> None:
        # Combined review codex:F4: with an empty roster and neither a listing nor
        # a record, the fail-safe return dropped the confirmed removal and reported 0.
        _, removed, _ = agent.reconcile(
            Path("/unused"), {"add_user": "adu", "remove_user": "rmu"}, "127.0.0.1:10085",
            "tono-vless", [], None, None, retire_shared_legacy=True,
        )
        self.assertEqual(removed, 1)

    def test_a_failed_early_shared_legacy_removal_still_revokes_the_rest(self) -> None:
        # TF-opus-7: the early removal's failure is reported with the others and
        # never skips the revocations after it.
        attempted: list[str] = []

        def fake_run(_binary, arguments):
            attempted.append(arguments[-1])
            if arguments[-1] == agent.LEGACY_CLIENT_EMAIL:
                return type("Result", (), {"returncode": 0, "stdout": "Removed 0 user(s) in total.",
                                           "stderr": "injected rpc failure"})
            return type("Result", (), {"returncode": 0, "stdout": "Removed 1 user(s) in total.", "stderr": ""})

        with patch.object(agent, "run_xray", fake_run):
            with self.assertRaisesRegex(agent.Refusal, f"removing {agent.LEGACY_CLIENT_EMAIL} failed"):
                agent.reconcile(
                    Path("/unused"), {"add_user": "adu", "remove_user": "rmu"}, "127.0.0.1:10085",
                    "tono-vless", [], None, {"u:usr_1"}, retire_shared_legacy=True,
                )
        self.assertEqual(attempted, [agent.LEGACY_CLIENT_EMAIL, "u:usr_1"])

    def test_an_account_still_on_the_roster_is_never_removed(self) -> None:
        added, removed, _ = self.reconcile(
            [{"userId": "usr_1", "clientUUID": "11111111-1111-4111-8111-111111111111"}],
            {"u:usr_1"},
            {"u:usr_1"},
        )
        self.assertEqual((added, removed), (0, 0))
        self.assertEqual(self.calls, [])

    def test_a_rotated_device_credential_removes_the_old_generation_before_adding_the_new_one(self) -> None:
        old_uuid = "11111111-1111-4111-8111-111111111111"
        new_uuid = "22222222-2222-4222-8222-222222222222"
        old_label = agent.client_label("usr_1", "device_1", old_uuid)
        new_label = agent.client_label("usr_1", "device_1", new_uuid)

        added, removed, installed = self.reconcile(
            [{"userId": "usr_1", "deviceId": "device_1", "clientUUID": new_uuid}],
            {old_label},
            {old_label},
        )

        self.assertEqual((added, removed), (1, 1))
        self.assertEqual(installed, {new_label})
        self.assertIn(old_label, self.calls[0])
        self.assertIn("rmu", self.calls[0])
        self.assertIn("adu", self.calls[1])
        self.assertEqual(self.adu_docs[0]["inbounds"][0]["tag"], "tono-vless")
        self.assertEqual(self.adu_docs[0]["inbounds"][0]["settings"]["clients"][0]["email"], new_label)
        self.assertEqual(self.adu_docs[0]["inbounds"][0]["settings"]["clients"][0]["id"], new_uuid)

    def test_only_this_agent_s_own_namespace_is_ever_removed(self) -> None:
        added, removed, _ = self.reconcile(
            [{"userId": "usr_1", "clientUUID": "11111111-1111-4111-8111-111111111111"}],
            {"u:usr_1", "u:usr_gone", agent.LEGACY_CLIENT_EMAIL, "ops-laptop"},
            None,
        )
        self.assertEqual((added, removed), (0, 1))
        removals = [call for call in self.calls if "rmu" in call]
        self.assertEqual(len(removals), 1)
        self.assertIn("u:usr_gone", removals[0])

    def test_rmu_success_is_read_from_its_output_not_its_exit_code(self) -> None:
        # Real Xray 26.3.27 outputs; every one exits 0.
        def result(stdout: str):
            return agent.subprocess.CompletedProcess([], 0, stdout, "")
        email = "u:usr_gone"
        missing = result(f"remove user: {email}\nrpc error: code = Unknown desc = "
                         f"proxy/vless: User {email} not found.\nRemoved 0 user(s) in total.\n")
        wrong_tag = result("rpc error: code = Unknown desc = app/proxyman/command: failed to get "
                           "handler: no-such-tag > app/proxyman/inbound: handler not found: "
                           "no-such-tag\nRemoved 0 user(s) in total.\n")
        removed = result("Removed 1 user(s) in total.\n")
        self.assertTrue(agent.removal_succeeded(missing, email))
        self.assertFalse(agent.removal_succeeded(wrong_tag, email))
        self.assertTrue(agent.removal_succeeded(removed, email))
        # Echoed text must not pass: an email that looks like a total, and a
        # tag that looks like a per-user not-found, both with a wrong tag.
        spoof_email = "u:Removed 1 user(s) in total."
        echoed_email = result(f"remove user: {spoof_email}\nrpc error: code = Unknown desc = "
                              "app/proxyman/command: failed to get handler: no-such-tag > "
                              "app/proxyman/inbound: handler not found: no-such-tag\n"
                              "Removed 0 user(s) in total.\n")
        self.assertFalse(agent.removal_succeeded(echoed_email, spoof_email))
        spoof_tag = "User u:x not found"
        echoed_tag = result(f"remove user: u:x\nrpc error: code = Unknown desc = "
                            f"app/proxyman/command: failed to get handler: {spoof_tag} > "
                            f"app/proxyman/inbound: handler not found: {spoof_tag}\n"
                            "Removed 0 user(s) in total.\n")
        self.assertFalse(agent.removal_succeeded(echoed_tag, "u:x"))
        # An email with a line break prints a whole success line of its own.
        spoof_lines = "u:x\nRemoved 1 user(s) in total.\ny"
        echoed_lines = result(f"remove user: {spoof_lines}\nRemoved 0 user(s) in total.\n")
        self.assertFalse(agent.removal_succeeded(echoed_lines, spoof_lines))
        self.assertEqual(agent.addition_outcome(
            result(f"{spoof_lines.replace('Removed', 'Added')}\nAdded 0 user(s) in total.\n"),
            spoof_lines.replace("Removed", "Added")), "failed")
        # The legacy `removeuser` keeps its exit-code rule.
        self.assertTrue(agent.removal_succeeded(result(""), email, "removeuser"))
        # The original bug was the argv: Xray 26 rejects `--email=`.
        self.reconcile([], {email}, None)
        self.assertEqual(
            self.calls[0], ["api", "rmu", "--server=127.0.0.1:10085", "-tag=tono-vless", email],
        )
        self.assertFalse(any("--email" in arg for arg in self.calls[0]))
        # A NUL byte never reaches subprocess, so later removals still run,
        # and a tag with a line break is refused before any Xray call.
        with self.assertRaises(agent.Refusal):
            self.reconcile([], {"u:a\x00bad", "u:z"}, None)
        self.assertIn("u:z", self.calls[-1])
        self.assertFalse(any("u:a\x00bad" in call for call in self.calls))
        # The legacy adduser/adi check reads "already exists" from stderr.
        self.assertNotIn("already exists", agent.add_inbound_user(
            Path("/unused"), "adduser", "a", "t", "u:a\x00already exists", "x").stderr)
        # Legacy commands: only a whole line naming this email counts, never
        # an echo of an email that merely contains the phrase.
        failed = agent.subprocess.CompletedProcess([], 1, "", "remove user: u:not found\n")
        self.assertFalse(agent.removal_succeeded(failed, "u:not found", "removeuser"))
        absent = agent.subprocess.CompletedProcess([], 1, "", "rpc error: User u:x not found.\n")
        self.assertTrue(agent.removal_succeeded(absent, "u:x", "removeuser"))
        self.result = type("Result", (), {"returncode": 1, "stdout": "add user: u:already exists", "stderr": ""})
        with self.assertRaises(agent.Refusal):
            agent.reconcile(Path("/unused"), {"add_user": "adduser", "remove_user": "removeuser"},
                            "127.0.0.1:10085", "tono-vless",
                            [{"userId": "already exists", "clientUUID": "11111111-1111-4111-8111-111111111111"}],
                            set(), None)
        with patch.dict(os.environ, {"TONO_XRAY_INBOUND_TAG": "x\nRemoved 1 user(s) in total."}):
            with self.assertRaises(agent.Refusal):
                agent.inbound_tag()

    def test_an_adu_that_exits_0_after_an_rpc_error_is_a_failure(self) -> None:
        # Xray 26 `adu` exits 0 and prints "Added 0" when the add failed.
        self.result = agent.subprocess.CompletedProcess([], 0, (
            "processing inbound: tono-vless\nadd user: u:usr_1\n"
            "rpc error: code = Unknown desc = app/proxyman/command: failed to get handler: "
            "tono-vless > app/proxyman/inbound: handler not found: tono-vless\n"
            "Added 0 user(s) in total.\n"), "")
        with self.assertRaises(agent.Refusal) as refused:
            self.reconcile(
                [{"userId": "usr_1", "clientUUID": "11111111-1111-4111-8111-111111111111"}],
                set(),
                None,
            )
        # A refusal returns no inventory, so the label cannot be recorded or ACKed.
        self.assertIn("adding u:usr_1 failed", str(refused.exception))

    def test_the_installed_label_is_the_prefixed_one(self) -> None:
        self.reconcile(
            [{"userId": "usr_1", "clientUUID": "11111111-1111-4111-8111-111111111111"}],
            set(),
            None,
        )
        additions = [call for call in self.calls if "adu" in call]
        self.assertEqual(len(additions), 1)
        self.assertNotIn("--email=u:usr_1", additions[0])
        client = self.adu_docs[0]["inbounds"][0]["settings"]["clients"][0]
        self.assertEqual(client["email"], "u:usr_1")
        self.assertEqual(client["id"], "11111111-1111-4111-8111-111111111111")

    def test_a_client_already_present_is_not_counted_as_an_addition(self) -> None:
        # Adds are attempted whenever the node cannot be asked what it holds,
        # because clients added over the API do not survive a restart. Counting
        # them would print the whole roster as added on every run.
        self.result = type("Result", (), {"returncode": 0, "stdout": (
            "add user: u:usr_1\nrpc error: code = Unknown desc = "
            "proxy/vless: User u:usr_1 already exists.\nAdded 0 user(s) in total.\n"), "stderr": ""})
        added, removed, _ = self.reconcile(
            [{"userId": "usr_1", "clientUUID": "11111111-1111-4111-8111-111111111111"}],
            None,
            None,
        )
        self.assertEqual((added, removed), (0, 0))


class InstalledClients(unittest.TestCase):
    def listing(self, returncode: int, stdout: str, commands=None) -> set[str] | None:
        result = type("Result", (), {"returncode": returncode, "stdout": stdout, "stderr": ""})
        with patch.object(agent, "run_xray", return_value=result):
            return agent.installed_clients(
                Path("/unused"),
                {"list_users": "inbounduser"} if commands is None else commands,
                "127.0.0.1:10085",
                "tono-vless",
            )

    def test_an_xray_without_the_listing_command_says_it_does_not_know(self) -> None:
        self.assertIsNone(self.listing(0, "{}", commands={}))

    def test_a_failed_or_unreadable_listing_says_it_does_not_know(self) -> None:
        # Unknown removes nothing; empty would remove everything.
        self.assertIsNone(self.listing(1, ""))
        self.assertIsNone(self.listing(0, "not json"))
        self.assertIsNone(self.listing(0, '{"users": ["u:usr_1"]}'))
        self.assertIsNone(self.listing(0, '{"users": [{"email": "u:usr_1"}, {}]}'))
        self.assertIsNone(self.listing(0, '{"users": [{"email": null}]}'))
        self.assertIsNone(self.listing(0, '{"users": [{"email": 42}]}'))

    def test_labels_come_back_in_the_form_the_control_plane_issues(self) -> None:
        listed = self.listing(
            0, '{"users": [{"email": "u:usr_1"}, {"email": "shared-legacy"}]}'
        )
        self.assertEqual(listed, {"u:usr_1", "shared-legacy"})


class RunLock(unittest.TestCase):
    def test_an_overlapping_run_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "state.json"
            with agent.agent_run_lock(path):
                with self.assertRaisesRegex(agent.Refusal, "another exit-agent run"):
                    with agent.agent_run_lock(path):
                        self.fail("the second run acquired the same state lock")


class StableXrayRead(unittest.TestCase):
    def test_a_counter_cli_timeout_preserves_the_reconciled_inventory(self) -> None:
        with patch.object(agent, "xray_start_marker", return_value="boot:1"), \
             patch.object(agent, "installed_clients", return_value=None), \
             patch.object(agent, "reconcile", return_value=(1, 0, {"u:new"})), \
             patch.object(agent.subprocess, "run", side_effect=agent.subprocess.TimeoutExpired(
                 "xray", 30,
             )):
            with self.assertRaisesRegex(agent.Refusal, "reading counters failed") as refused:
                agent.reconcile_and_read_stable(
                    Path("/unused"), {"stats_query": "statsquery"}, "127.0.0.1:10085",
                    "tono-vless", [], set(),
                )
        self.assertEqual(agent.refusal_installed(refused.exception), {"u:new"})

    def test_a_listing_cli_timeout_still_revokes_from_the_durable_inventory(self) -> None:
        removed: list[str] = []

        def xray(binary: Path, arguments: list[str]):
            if arguments[1] == "inbounduser":
                raise agent.subprocess.TimeoutExpired("xray", 30)
            if arguments[1] == "rmu":
                removed.append(arguments[-1])
                return agent.subprocess.CompletedProcess(
                    arguments, 0, "Removed 1 user(s) in total.\n", "",
                )
            return agent.subprocess.CompletedProcess(arguments, 0, '{"stat": []}', "")

        with patch.object(agent, "xray_start_marker", return_value="boot:1"), \
             patch.object(agent, "run_xray", side_effect=xray):
            _, revoked, installed, _, _ = agent.reconcile_and_read_stable(
                Path("/unused"),
                {"add_user": "adu", "remove_user": "rmu", "list_users": "inbounduser",
                 "stats_query": "statsquery"},
                "127.0.0.1:10085", "tono-vless", [], {"u:revoked"},
            )
        self.assertEqual((removed, revoked, installed), (["u:revoked"], 1, set()))

    def test_a_restart_during_the_read_reconciles_and_reads_the_new_process_again(self) -> None:
        with patch.object(agent, "xray_start_marker", side_effect=["old", "new", "new", "new"]), \
             patch.object(agent, "installed_clients", side_effect=[set(), set()]), \
             patch.object(agent, "reconcile", side_effect=[
                 (1, 0, {"u:usr_1"}),
                 (1, 0, {"u:usr_1"}),
             ]) as reconcile, \
             patch.object(agent, "read_counters", side_effect=[
                 {"u:usr_1": 150},
                 {"u:usr_1": 120},
             ]):
            result = agent.reconcile_and_read_stable(
                Path("/unused"),
                {"stats_query": "stats", "add_user": "add", "remove_user": "remove"},
                "127.0.0.1:10085",
                "tono-vless",
                [{"userId": "usr_1", "clientUUID": "11111111-1111-4111-8111-111111111111"}],
                None,
            )
        self.assertEqual(result, (1, 0, {"u:usr_1"}, {"u:usr_1": 120}, "new"))
        self.assertEqual(reconcile.call_count, 2)


class ControlPlaneOutage(unittest.TestCase):
    def test_an_outage_restores_the_last_verified_roster_and_keeps_metering(self) -> None:
        # Xray drops API-added clients when it restarts. While the control plane
        # cannot be reached, the node reinstalls its last verified roster for at
        # most a day and keeps folding counters. Any answer from the control
        # plane, here the 403 EXIT_NODE_DISABLED a disabled node gets (#375),
        # discards the copy before anything handles that answer.
        import io
        client_uuid = "11111111-2222-4333-8444-555555555555"
        label = agent.client_label("usr_a", "dev_a", client_uuid)
        roster = [{"userId": "usr_a", "clientUUID": client_uuid, "deviceId": "dev_a"}]
        online = ("node-under-test", 1_700_000_000_000, roster, False, None)
        down = urllib.error.URLError("control plane unreachable")
        real_fetch = agent.fetch_roster
        disabled_body = json.dumps({"error": {"code": "EXIT_NODE_DISABLED"}}).encode()

        class DisabledOpener:
            def open(self, request, timeout=None):  # noqa: ARG002
                raise urllib.error.HTTPError(
                    request.full_url, 403, "Forbidden", {}, io.BytesIO(disabled_body),
                )
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = Path(directory.name) / "state.json"
        path.write_text(
            json.dumps({**fresh_state(), "sourceId": "node-under-test"}), encoding="utf-8",
        )
        cache = agent.roster_cache_path(path)
        added: list[str] = []
        delivered: list[dict] = []

        def fake_add(_binary, _command, _address, _tag, added_label, _uuid):
            added.append(added_label)
            return agent.subprocess.CompletedProcess([], 0, "Added 1 user(s) in total.", "")

        def fake_deliver(_base, _token, queue_path, state):
            count = len(state["pendingReports"])
            delivered.extend(state["pendingReports"])
            state["pendingReports"] = []
            agent.save_state(queue_path, state)
            return count, 0

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-token",
                 "TONO_SOURCE_ID": "node-under-test",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/unused/xray")), \
             patch.object(agent, "require_commands", return_value={
                 "add_user": "adu", "remove_user": "rmu",
                 "stats_query": "statsquery", "list_users": "inbounduser",
             }), \
             patch.object(agent, "fetch_roster") as fetch, \
             patch.object(agent, "installed_clients") as listing, \
             patch.object(agent, "add_inbound_user", side_effect=fake_add), \
             patch.object(agent, "run_xray", return_value=agent.subprocess.CompletedProcess(
                 [], 0, "", "")), \
             patch.object(agent, "read_counters") as counters, \
             patch.object(agent, "xray_start_marker") as marker, \
             patch.object(agent, "acknowledge_roster"), \
             patch.object(agent, "acknowledge_metering"), \
             patch.object(agent, "deliver_queue", side_effect=fake_deliver), \
             patch.object(agent.time, "time") as clock:
            def run(at, outcome, listed, reading, start, raises=None):
                clock.return_value = at
                fetch.side_effect = outcome if callable(outcome) else [outcome]
                listing.return_value = listed
                counters.return_value = {label: reading}
                marker.return_value = start
                if raises is None:
                    agent.run_once(path)
                else:
                    with self.assertRaises(raises):
                        agent.run_once(path)

            run(1_000_000, online, set(), 1_000, "boot:1")
            self.assertEqual(added, [label])
            self.assertEqual(cache.stat().st_mode & 0o777, 0o600)
            # Down, then Xray restarts and forgets the client: it comes back
            # from the copy, and the 4,000 bytes before the restart are kept.
            run(1_000_060, down, {label}, 5_000, "boot:1", raises=agent.Unreachable)
            run(1_000_120, down, set(), 200, "boot:2", raises=agent.Unreachable)
            self.assertEqual(added, [label, label])
            # A copy older than a day restores nothing.
            run(1_090_000, down, set(), 250, "boot:2", raises=agent.Refusal)
            self.assertEqual(added, [label, label])
            run(1_090_060, online, set(), 300, "boot:2")
            self.assertEqual(delivered[-1]["totalBytes"], 5_300)
            # The real fetch path, so a merged #375 raises NodeDisabled here and
            # withdraws the clients; either way the copy must be gone.
            with patch.object(agent.urllib.request, "build_opener", return_value=DisabledOpener()):
                run(1_090_120, real_fetch, set(), 300, "boot:2",
                    raises=(urllib.error.HTTPError, agent.Refusal))
            self.assertFalse(cache.exists())
            run(1_090_180, down, set(), 300, "boot:2", raises=agent.Refusal)
            self.assertEqual(added, [label, label, label])


class MeteringAcrossFailedRounds(unittest.TestCase):
    """A round that reads Xray's counters and then refuses must not lose them.

    Each scenario fails one round after the counter read, then Xray restarts
    (resetting every counter) before a round succeeds. The bytes counted in the
    failed round must still be billed exactly once.
    """

    def setUp(self) -> None:
        import io
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "state.json"
        self.path.write_text(
            json.dumps({**fresh_state(), "sourceId": "node-under-test"}), encoding="utf-8",
        )
        self.cache = agent.roster_cache_path(self.path)
        self.uuid_a = "11111111-1111-4111-8111-111111111111"
        self.uuid_b = "22222222-2222-4222-8222-222222222222"
        self.label_a = agent.client_label("usr_a", "dev_a", self.uuid_a)
        self.label_b = agent.client_label("usr_b", "dev_b", self.uuid_b)
        self.roster = [
            {"userId": "usr_a", "clientUUID": self.uuid_a, "deviceId": "dev_a"},
            {"userId": "usr_b", "clientUUID": self.uuid_b, "deviceId": "dev_b"},
        ]
        self.live: set[str] = set()
        self.failing_add: set[str] = set()
        self.failing_remove: set[str] = set()
        self.deliver_down = False
        self.delivered: list[dict] = []
        self.io = io

        def fake_add(_binary, _command, _address, _tag, label, _uuid):
            if label in self.failing_add:
                return agent.subprocess.CompletedProcess([], 0, "Failed to add user", "")
            self.live.add(label)
            return agent.subprocess.CompletedProcess([], 0, "Added 1 user(s) in total.", "")

        def fake_remove(_binary, _command, _address, _tag, label):
            if label in self.failing_remove:
                return agent.subprocess.CompletedProcess([], 0, "failed to remove user", "")
            self.live.discard(label)
            return agent.subprocess.CompletedProcess([], 0, "Removed 1 user(s) in total.", "")

        def fake_deliver(_base, _token, queue_path, state):
            if self.deliver_down:
                raise agent.Unreachable("4 attempts failed: connection reset")
            count = len(state["pendingReports"])
            self.delivered.extend(state["pendingReports"])
            state["pendingReports"] = []
            agent.save_state(queue_path, state)
            return count, 0

        patches = [
            patch.dict(agent.os.environ, {
                "TONO_HOME_AGENT_TOKEN": "node-token", "TONO_SOURCE_ID": "node-under-test",
            }, clear=True),
            patch.object(agent, "api_base", return_value="https://control.example"),
            patch.object(agent, "xray_binary", return_value=Path("/unused/xray")),
            patch.object(agent, "require_commands", return_value={
                "add_user": "adu", "remove_user": "rmu",
                "stats_query": "statsquery", "list_users": "inbounduser",
            }),
            patch.object(agent, "add_inbound_user", side_effect=fake_add),
            patch.object(agent, "remove_inbound_user", side_effect=fake_remove),
            patch.object(agent, "installed_clients", side_effect=lambda *_: set(self.live)),
            patch.object(agent, "deliver_queue", side_effect=fake_deliver),
            patch.object(agent, "sync_hy2_roster", return_value=False),
        ]
        for patcher in patches:
            patcher.start()
            self.addCleanup(patcher.stop)
        self.real_fetch = agent.fetch_roster
        self.fetch = self.start(patch.object(agent, "fetch_roster"))
        self.counters = self.start(patch.object(agent, "read_counters"))
        self.marker = self.start(patch.object(agent, "xray_start_marker"))
        self.ack_roster = self.start(patch.object(agent, "acknowledge_roster"))
        self.ack_metering = self.start(patch.object(agent, "acknowledge_metering"))

    def start(self, patcher):
        mock = patcher.start()
        self.addCleanup(patcher.stop)
        return mock

    def run_round(self, at, reading, boot, *, raises=None, restart=False):
        if restart:
            self.live.clear()
        self.fetch.side_effect = [("node-under-test", at, self.roster, False, None)]
        if reading is not None:
            self.counters.return_value = reading
        self.marker.return_value = boot
        if raises is None:
            agent.run_once(self.path)
        else:
            with self.assertRaises(raises):
                agent.run_once(self.path)

    def billed(self, user_id: str) -> int:
        return max(r["totalBytes"] for r in self.delivered if r["userId"] == user_id)

    def test_a_failed_roster_ack_keeps_its_growth_across_an_xray_restart(self) -> None:
        self.run_round(1_000, {self.label_a: 1_000}, "boot:1")
        self.assertEqual(self.billed("usr_a"), 1_000)
        self.ack_roster.side_effect = agent.Refusal("roster ack failed: 503")
        self.run_round(1_060, {self.label_a: 5_000}, "boot:1", raises=agent.Refusal)
        self.ack_roster.side_effect = None
        self.run_round(1_120, {self.label_a: 200}, "boot:2", restart=True)
        self.assertEqual(self.billed("usr_a"), 5_200)

    def test_one_failing_client_does_not_stop_metering_the_rest_of_the_node(self) -> None:
        self.failing_add.add(self.label_b)
        self.run_round(1_000, {self.label_a: 1_000}, "boot:1", raises=agent.Refusal)
        # Usage still reaches the control plane, so quota enforcement keeps
        # working; the incomplete roster is never acknowledged.
        self.assertEqual(self.billed("usr_a"), 1_000)
        self.ack_roster.assert_not_called()
        self.ack_metering.assert_not_called()
        self.run_round(1_060, {self.label_a: 5_000}, "boot:1", raises=agent.Refusal)
        self.run_round(1_120, {self.label_a: 200}, "boot:2", restart=True, raises=agent.Refusal)
        self.assertEqual(self.billed("usr_a"), 5_200)
        self.failing_add.clear()
        self.run_round(1_180, {self.label_a: 300, self.label_b: 7}, "boot:2")
        self.assertEqual((self.billed("usr_a"), self.billed("usr_b")), (5_300, 7))
        self.ack_roster.assert_called_once()

    def test_a_failed_revocation_is_never_acknowledged_and_is_retried(self) -> None:
        self.run_round(1_000, {self.label_a: 100, self.label_b: 10}, "boot:1")
        self.ack_roster.assert_called_once()
        # usr_b is revoked, but Xray refuses the removal.
        self.roster = self.roster[:1]
        self.failing_remove.add(self.label_b)
        with self.assertRaisesRegex(agent.Refusal, "removing u:usr_b"):
            self.run_round(1_060, {self.label_a: 300, self.label_b: 40}, "boot:1")
        # Measured traffic is still reported, including the account whose
        # access could not be withdrawn; nothing claims the revocation happened.
        self.assertEqual((self.billed("usr_a"), self.billed("usr_b")), (300, 40))
        self.ack_roster.assert_called_once()
        self.assertEqual(self.ack_metering.call_count, 1)
        saved = json.loads(self.path.read_text(encoding="utf-8"))
        self.assertIn(self.label_b, saved["installedClients"])
        # The next round retries the removal; once it succeeds the roster is
        # acknowledged and nothing is billed twice.
        self.failing_remove.clear()
        self.run_round(1_120, {self.label_a: 350, self.label_b: 40}, "boot:1")
        self.assertNotIn(self.label_b, self.live)
        self.assertEqual(self.ack_roster.call_count, 2)
        self.assertEqual((self.billed("usr_a"), self.billed("usr_b")), (350, 40))
        self.assertEqual(sum(r["userId"] == "usr_b" for r in self.delivered), 2)

    def revoke_b_stuck_for_three_rounds(self) -> None:
        self.run_round(1_000, {self.label_a: 100, self.label_b: 10}, "boot:1")
        self.roster = self.roster[:1]
        self.failing_remove.add(self.label_b)
        self.run_round(1_060, {self.label_a: 300, self.label_b: 40}, "boot:1", raises=agent.Refusal)
        self.run_round(1_120, {self.label_a: 400, self.label_b: 50}, "boot:1", raises=agent.Refusal)

    def fake_systemctl(self, returncode: int):
        calls: list[list[str]] = []

        def run(arguments, **_kwargs):
            calls.append(arguments)
            if returncode == 0:
                # What a real restart does: API-added clients and counters go.
                self.live.clear()
                self.marker.return_value = "boot:2"
                self.counters.side_effect = None
                self.counters.return_value = {}
            return agent.subprocess.CompletedProcess(arguments, returncode, "", "denied")
        self.start(patch.object(agent.subprocess, "run", side_effect=run))
        return calls

    def test_stuck_revocation_never_restarts_xray_by_default(self) -> None:
        calls = self.fake_systemctl(0)
        self.revoke_b_stuck_for_three_rounds()
        self.run_round(1_180, {self.label_a: 500, self.label_b: 60}, "boot:1", raises=agent.Refusal)
        self.run_round(1_240, {self.label_a: 600, self.label_b: 70}, "boot:1", raises=agent.Refusal)
        self.assertEqual(calls, [])
        self.assertIn(self.label_b, self.live)

    def test_opt_in_restart_clears_a_stuck_revocation_and_bills_each_byte_once(self) -> None:
        self.start(patch.dict(agent.os.environ, {"TONO_RESTART_XRAY_ON_STUCK_REVOCATION": "1"}))
        calls = self.fake_systemctl(0)
        self.revoke_b_stuck_for_three_rounds()
        # Third failing round: the round's reading (500/60), then the reading
        # taken just before the restart (520/65), which must not be lost.
        self.counters.side_effect = [{self.label_a: 500, self.label_b: 60},
                                     {self.label_a: 520, self.label_b: 65}]
        with self.assertRaisesRegex(agent.Refusal, "1 revoked client.s. gone, roster restored"):
            self.run_round(1_180, None, "boot:1")
        self.assertEqual(calls, [[agent.SYSTEMCTL, "--no-ask-password", "restart", agent.XRAY_UNIT]])
        # The revoked client is gone and the other customer is back right away;
        # nothing claimed convergence in the restart round.
        self.assertEqual(self.live, {self.label_a})
        self.ack_roster.assert_called_once()
        self.counters.side_effect = None
        self.run_round(1_240, {self.label_a: 30}, "boot:2")
        self.assertEqual(self.ack_roster.call_count, 2)
        self.assertEqual((self.billed("usr_a"), self.billed("usr_b")), (550, 65))

    def test_a_failed_restart_is_not_acknowledged_and_is_not_retried_within_the_hour(self) -> None:
        self.start(patch.dict(agent.os.environ, {"TONO_RESTART_XRAY_ON_STUCK_REVOCATION": "1"}))
        calls = self.fake_systemctl(1)
        self.revoke_b_stuck_for_three_rounds()
        with self.assertRaisesRegex(agent.Refusal, "restart failed: systemctl exited 1"):
            self.run_round(1_180, {self.label_a: 500, self.label_b: 60}, "boot:1")
        with self.assertRaisesRegex(agent.Refusal, "restart skipped"):
            self.run_round(1_240, {self.label_a: 600, self.label_b: 70}, "boot:1")
        self.assertEqual(len(calls), 1)
        self.ack_roster.assert_called_once()
        saved = json.loads(self.path.read_text(encoding="utf-8"))
        self.assertIn(self.label_b, saved["installedClients"])
        self.assertEqual((self.billed("usr_a"), self.billed("usr_b")), (600, 70))
        # An hour of roster time later the next attempt is allowed.
        with self.assertRaisesRegex(agent.Refusal, "restart failed"):
            self.run_round(1_180 + 3_600, {self.label_a: 700, self.label_b: 80}, "boot:1")
        self.assertEqual(len(calls), 2)
        # Two attempts that never converged: no more hourly node-wide restarts.
        with self.assertRaisesRegex(agent.Refusal, "restart stopped"):
            self.run_round(1_180 + 7_200, {self.label_a: 800, self.label_b: 90}, "boot:1")
        self.assertEqual(len(calls), 2)
        # A converged round restores the budget for a later stuck revocation.
        self.failing_remove.clear()
        self.run_round(1_180 + 7_260, {self.label_a: 800, self.label_b: 90}, "boot:1")
        saved = json.loads(self.path.read_text(encoding="utf-8"))
        self.assertNotIn("xrayRestartsUnconverged", saved)
        self.assertNotIn("stuckRemovals", saved)

    def test_an_undeliverable_queue_replay_keeps_the_new_reading_across_a_restart(self) -> None:
        # Complete rounds: the queued report from an earlier round cannot be
        # sent, and Xray restarts before delivery comes back.
        self.deliver_down = True
        self.run_round(1_000, {self.label_a: 1_000, self.label_b: 0}, "boot:1", raises=agent.Unreachable)
        self.run_round(1_060, {self.label_a: 4_000, self.label_b: 0}, "boot:1", raises=agent.Unreachable)
        self.run_round(1_120, {self.label_a: 500, self.label_b: 0}, "boot:2", restart=True,
                       raises=agent.Unreachable)
        self.deliver_down = False
        self.run_round(1_180, {self.label_a: 600, self.label_b: 0}, "boot:2")
        self.assertEqual(self.billed("usr_a"), 4_600)

    def test_partial_rounds_with_delivery_down_and_a_restart_bill_each_byte_once(self) -> None:
        self.failing_add.add(self.label_b)
        self.deliver_down = True
        self.run_round(1_000, {self.label_a: 1_000}, "boot:1", raises=agent.Unreachable)
        self.run_round(1_060, {self.label_a: 4_000}, "boot:1", raises=agent.Unreachable)
        self.run_round(1_120, {self.label_a: 500}, "boot:2", restart=True, raises=agent.Unreachable)
        self.assertEqual(self.delivered, [])
        self.ack_roster.assert_not_called()
        self.ack_metering.assert_not_called()
        self.deliver_down = False
        self.run_round(1_180, {self.label_a: 600}, "boot:2", raises=agent.Refusal)
        # The queued cumulative 1,000 goes first, then one new total: 4,000
        # before the restart plus 600 after it. Totals are cumulative per
        # source, so the account is billed 4,600, not 5,600.
        self.assertEqual([r["totalBytes"] for r in self.delivered], [1_000, 4_600])
        self.failing_add.clear()
        self.run_round(1_240, {self.label_a: 600, self.label_b: 0}, "boot:2")
        self.assertEqual([r["totalBytes"] for r in self.delivered], [1_000, 4_600])
        self.ack_roster.assert_called_once()

    def test_an_edge_block_page_keeps_the_outage_roster(self) -> None:
        self.run_round(1_000, {self.label_a: 1_000}, "boot:1")
        self.assertTrue(self.cache.exists())

        def answering(status, body):
            class Opener:
                def open(self_, request, timeout=None):  # noqa: ARG002, N805
                    raise urllib.error.HTTPError(
                        request.full_url, status, "Forbidden", {}, self.io.BytesIO(body),
                    )
            return Opener()

        self.fetch.side_effect = self.real_fetch
        self.counters.return_value = {self.label_a: 1_100}
        # Cloudflare's browser-integrity block is the edge, not the control
        # plane: the saved roster stays and Xray keeps serving it.
        with patch.object(agent.urllib.request, "build_opener",
                          return_value=answering(403, b"error code: 1010")):
            with self.assertRaises(agent.Unreachable):
                agent.run_once(self.path)
        self.assertTrue(self.cache.exists())
        # The Worker's own JSON rejection still discards the copy.
        unauthorized = json.dumps({"error": {"code": "UNAUTHORIZED", "message": "x"}}).encode()
        with patch.object(agent.urllib.request, "build_opener",
                          return_value=answering(401, unauthorized)):
            with self.assertRaises(urllib.error.HTTPError):
                agent.run_once(self.path)
        self.assertFalse(self.cache.exists())


class Delivery(unittest.TestCase):
    def setUp(self) -> None:
        self.sent: list[list[dict]] = []
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.path = Path(self.directory.name) / "state.json"
        patcher = patch.object(agent.time, "sleep")
        patcher.start()
        self.addCleanup(patcher.stop)

    def queue(self, count: int) -> list[dict]:
        return [
            {
                "reportId": f"r{index}", "userId": f"usr_{index}", "sourceId": "exit-a",
                "totalBytes": 10 + index, "observedAt": 1,
            }
            for index in range(count)
        ]

    def deliver_queue(self, state: dict, responder) -> tuple[int, int]:
        with patch.object(agent, "deliver", side_effect=responder) as call:
            self.call = call
            return agent.deliver_queue("https://example.invalid", "token", self.path, state)

    def test_a_round_larger_than_one_request_is_delivered_in_batches(self) -> None:
        # A round over the server's limit used to be refused outright and never
        # sent, which stopped the meter until somebody noticed.
        state = fresh_state()
        state["pendingReports"] = self.queue(agent.BATCH_SIZE + 5)
        delivered, dropped = self.deliver_queue(state, lambda *_: None)
        self.assertEqual((delivered, dropped), (agent.BATCH_SIZE + 5, 0))
        self.assertEqual(state["pendingReports"], [])
        self.assertEqual([len(call.args[2]) for call in self.call.call_args_list],
                         [agent.BATCH_SIZE, 5])

    def test_a_failure_partway_keeps_what_was_already_delivered(self) -> None:
        state = fresh_state()
        state["pendingReports"] = self.queue(agent.BATCH_SIZE + 5)
        attempts: list[int] = []

        def responder(_base, _token, reports):
            attempts.append(len(reports))
            if len(attempts) > 1:
                raise agent.Unreachable("no route to host")

        with self.assertRaises(agent.Unreachable):
            self.deliver_queue(state, responder)
        # The delivered batch is gone from the queue and the rest is still in it,
        # on disk: the whole round used to be discarded together.
        self.assertEqual(len(state["pendingReports"]), 5)
        self.assertEqual(
            len(json.loads(self.path.read_text(encoding="utf-8"))["pendingReports"]), 5
        )

    def test_one_report_the_server_refuses_does_not_block_the_rest(self) -> None:
        # A permanent rejection used to wedge the meter: the same batch was
        # offered every run and refused every run. The figure is cumulative, but
        # an idle account has no "next" growth: forget only its local reported
        # watermark so the same cumulative total is regenerated next round.
        state = fresh_state()
        state["pendingReports"] = self.queue(4)
        state["userTotals"] = {
            report["userId"]: report["totalBytes"]
            for report in state["pendingReports"]
        }

        def responder(_base, _token, reports):
            if any(report["userId"] == "usr_2" for report in reports):
                raise agent.Rejection("400 VALIDATION_ERROR")

        delivered, dropped = self.deliver_queue(state, responder)
        self.assertEqual((delivered, dropped), (3, 1))
        self.assertEqual(state["pendingReports"], [])
        self.assertNotIn("usr_2", state["userTotals"])
        self.assertEqual(state["userTotals"]["usr_1"], 11)

    def test_a_transient_failure_is_retried_rather_than_losing_the_round(self) -> None:
        import io
        from contextlib import contextmanager

        attempts = {"count": 0}
        requests = []

        @contextmanager
        def fake_urlopen(_request, timeout=None):  # noqa: ARG001
            attempts["count"] += 1
            requests.append(_request)
            if attempts["count"] == 1:
                raise urllib.error.URLError("connection reset")
            if attempts["count"] == 2:
                # A truncated answer from a flaky edge is transient too.
                raise http.client.IncompleteRead(b"")
            yield io.BytesIO(b"{}")

        with patch.object(agent, "open_control_plane", fake_urlopen):
            agent.deliver("https://example.invalid", "token", self.queue(1))
        self.assertEqual(attempts["count"], 3)
        self.assertEqual(len({id(request) for request in requests}), 3)

    def test_a_failure_that_does_not_pass_is_given_up_on_and_stays_queued(self) -> None:
        attempts = {"count": 0}

        def fake_urlopen(_request, timeout=None):  # noqa: ARG001
            attempts["count"] += 1
            raise urllib.error.URLError("connection reset")

        with patch.object(agent, "open_control_plane", fake_urlopen):
            with self.assertRaises(agent.Unreachable):
                agent.deliver("https://example.invalid", "token", self.queue(1))
        self.assertEqual(attempts["count"], agent.DELIVERY_ATTEMPTS)

    def test_a_rejection_is_not_retried(self) -> None:
        def fake_urlopen(_request, timeout=None):  # noqa: ARG001
            raise urllib.error.HTTPError(
                "https://example.invalid", 400, "Bad Request", {}, None
            )

        with patch.object(agent, "open_control_plane", fake_urlopen):
            with self.assertRaises(agent.Rejection):
                agent.deliver("https://example.invalid", "token", self.queue(1))

    def test_a_rejected_token_keeps_the_queue_instead_of_discarding_it(self) -> None:
        # Splitting a batch down and dropping what is refused is right when the
        # batch is what is wrong. A rotated token would otherwise discard every
        # account's measurement one report at a time.
        def fake_urlopen(_request, timeout=None):  # noqa: ARG001
            raise urllib.error.HTTPError(
                "https://example.invalid", 401, "Unauthorized", {}, None
            )

        state = fresh_state()
        state["pendingReports"] = self.queue(3)
        with patch.object(agent, "open_control_plane", fake_urlopen):
            with self.assertRaises(agent.Refusal):
                agent.deliver_queue("https://example.invalid", "token", self.path, state)
        self.assertEqual(len(state["pendingReports"]), 3)


class ApiHelpParsing(unittest.TestCase):
    def test_tab_indented_xray_help_lists_handler_commands(self) -> None:
        help_text = (
            "xray api provides tools to manipulate Xray via its API.\n"
            "Usage:\n"
            "\txray api <command> [arguments]\n"
            "The commands are:\n"
            "\trestartlogger          Restart the logger\n"
            "\tstatsquery             Query statistics\n"
            "\tadu                    Add users to inbounds\n"
            "\trmu                    Remove users from inbounds\n"
            "\tinbounduser            Get users in an inbound\n"
        )

        class Result:
            stdout = ""
            stderr = help_text
            returncode = 2

        with patch.object(agent, "run_xray", return_value=Result()):
            found = agent.supported_api_commands(Path("/unused"))
            resolved = agent.require_commands(Path("/unused"))
        self.assertIn("adu", found)
        self.assertIn("rmu", found)
        self.assertIn("statsquery", found)
        self.assertEqual(resolved["list_users"], "inbounduser")

    def test_an_xray_without_the_listing_command_still_reconciles(self) -> None:
        # The listing is what makes removal safe, not what makes the agent work.
        # Requiring it would take metering off every node that has an older
        # build; its absence removes nothing instead.
        help_text = (
            "\tstatsquery             Query statistics\n"
            "\tadu                    Add users to inbounds\n"
            "\trmu                    Remove users from inbounds\n"
        )

        class Result:
            stdout = ""
            stderr = help_text
            returncode = 2

        with patch.object(agent, "run_xray", return_value=Result()):
            resolved = agent.require_commands(Path("/unused"))
        self.assertNotIn("list_users", resolved)

    def test_device_scoped_client_labels_and_attributed_user(self) -> None:
        credential = "11111111-1111-4111-8111-111111111111"
        label = agent.client_label("user123", "device456", credential)
        self.assertEqual(
            label,
            "u:user123:device456:"
            "bd7662a5eeb41614e720d477abfcb2272e19a8a70a93b7e3bc8560d44ad326e9",
        )
        self.assertNotIn(credential, label)
        self.assertEqual(agent.attributed_user(label), "user123")
        self.assertNotEqual(
            label,
            agent.client_label(
                "user123", "device456", "22222222-2222-4222-8222-222222222222"
            ),
        )

        # Legacy without device_id
        legacy_label = agent.client_label("user123")
        self.assertEqual(legacy_label, "u:user123")
        self.assertEqual(agent.attributed_user(legacy_label), "user123")

    def test_reconcile_supports_multiple_devices_for_same_user(self) -> None:
        roster = [
            {"userId": "userA", "deviceId": "dev1", "clientUUID": "00000000-0000-0000-0000-000000000001"},
            {"userId": "userA", "deviceId": "dev2", "clientUUID": "00000000-0000-0000-0000-000000000002"},
            {"userId": "userB", "deviceId": "dev3", "clientUUID": "00000000-0000-0000-0000-000000000003"},
        ]
        wanted = {
            agent.client_label(e["userId"], e.get("deviceId"), e["clientUUID"]): e["clientUUID"]
            for e in roster
        }
        self.assertEqual(len(wanted), 3)
        self.assertEqual({agent.attributed_user(label) for label in wanted}, {"userA", "userB"})
        self.assertTrue(
            all(
                not any(entry["clientUUID"] in label for label in wanted)
                for entry in roster
            )
        )

    def test_multi_device_usage_is_summed_into_single_user_report(self) -> None:
        device_a1 = agent.client_label(
            "userA", "dev1", "00000000-0000-0000-0000-000000000001"
        )
        device_a2 = agent.client_label(
            "userA", "dev2", "00000000-0000-0000-0000-000000000002"
        )
        device_b = agent.client_label(
            "userB", "dev3", "00000000-0000-0000-0000-000000000003"
        )
        totals = {
            device_a1: 300,
            device_a2: 700,
            device_b: 500,
        }
        aggregated = agent.aggregate_user_totals(totals)
        self.assertEqual(aggregated["userA"], 1000)
        self.assertEqual(aggregated["userB"], 500)

        reports = [
            {"userId": "userA", "sourceId": "node1", "totalBytes": 1000, "reportId": "r1"},
            {"userId": "userB", "sourceId": "node1", "totalBytes": 500, "reportId": "r2"},
        ]
        merged = agent.merge_reports([], reports)
        self.assertEqual(len(merged), 2)
        userA_rep = next(r for r in merged if r["userId"] == "userA")
        self.assertEqual(userA_rep["totalBytes"], 1000)

    def test_retire_shared_legacy_removes_shared_legacy_when_requested(self) -> None:
        class Result:
            returncode = 0
            stdout = "Removed 1 user(s) in total."
            stderr = ""

        removed_labels: list[str] = []
        def mock_run_xray(binary, args):
            if "rmu" in args:
                removed_labels.append(args[-1])
            return Result()

        commands = {"add_user": "adu", "remove_user": "rmu", "stats_query": "stats"}
        with patch.object(agent, "run_xray", side_effect=mock_run_xray):
            agent.reconcile(
                Path("/unused"), commands, "127.0.0.1:10085", "inbound",
                [], {"shared-legacy", "u:old_user"}, None,
                retire_shared_legacy=False,
            )
            self.assertIn("u:old_user", removed_labels)
            self.assertNotIn("shared-legacy", removed_labels)

            removed_labels.clear()

            agent.reconcile(
                Path("/unused"), commands, "127.0.0.1:10085", "inbound",
                [], {"shared-legacy", "u:old_user"}, None,
                retire_shared_legacy=True,
            )
            self.assertIn("u:old_user", removed_labels)
            self.assertIn("shared-legacy", removed_labels)


class NodeHomeSupport(unittest.TestCase):
    def setUp(self) -> None:
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.state_path = self.root / "state.json"
        self.config_path = self.root / "config.json"
        self._write_node_home_config()

    def _write_node_home_config(self) -> None:
        self.config_path.write_text(
            json.dumps({
                "inbounds": [
                    {
                        "tag": "tono-vless",
                        "protocol": "vless",
                        "settings": {
                            "decryption": "none",
                            "clients": [{"email": "shared-legacy", "id": "11111111-1111-4111-8111-111111111111"}],
                        },
                        "sniffing": {"enabled": False},
                    },
                    {"tag": "tono-api", "protocol": "dokodemo-door"},
                ],
                "outbounds": [
                    {"tag": "direct", "protocol": "freedom"},
                    {"tag": "home-blackhole", "protocol": "blackhole"},
                ],
                "api": {"tag": "api", "services": ["HandlerService", "RoutingService", "StatsService"]},
                "routing": {
                    "domainStrategy": "AsIs",
                    "rules": [
                        {"type": "field", "ruleTag": "tono-api-rule", "inboundTag": ["tono-api"], "outboundTag": "api"},
                        {
                            "type": "field",
                            "ruleTag": "tono-home-private-cidrs",
                            "user": ["regexp:^h:"],
                            "ip": list(agent.PRIVATE_HOME_CIDRS),
                            "outboundTag": "home-blackhole",
                        },
                        {"type": "field", "ruleTag": "tono-home-catchall", "user": ["regexp:^h:"], "outboundTag": "home-blackhole"},
                    ],
                },
            }),
            encoding="utf-8",
        )

    @staticmethod
    def _all_commands() -> dict[str, str]:
        return {
            "add_user": "adu",
            "remove_user": "rmu",
            "list_users": "inbounduser",
            "stats_query": "statsquery",
            "add_outbound": "ado",
            "remove_outbound": "rmo",
            "list_outbounds": "lso",
            "add_rules": "adrules",
            "list_rules": "lsrules",
        }

    def test_h_namespace_attribution_unifies_totals_and_reconciles_stale_h(self) -> None:
        u_lbl = agent.client_label("usr_1", "dev_1", "11111111-1111-4111-8111-111111111111")
        h_lbl = agent.home_client_label("usr_1", "dev_1", "22222222-2222-4222-8222-222222222222")
        self.assertTrue(h_lbl.startswith("h:usr_1:dev_1:"))
        self.assertEqual(agent.attributed_user(u_lbl), "usr_1")
        self.assertEqual(agent.attributed_user(h_lbl), "usr_1")
        self.assertTrue(agent.is_managed_label(u_lbl))
        self.assertTrue(agent.is_managed_label(h_lbl))
        self.assertFalse(agent.is_managed_label("ops-hand-added"))
        self.assertEqual(agent.aggregate_user_totals({u_lbl: 400, h_lbl: 650}), {"usr_1": 1050})

        calls: list[list[str]] = []

        def fake_run(_binary, arguments):
            calls.append(arguments)
            if arguments[1] == "rmu":
                return agent.subprocess.CompletedProcess(arguments, 0, "Removed 1 user(s) in total.", "")
            return agent.subprocess.CompletedProcess(arguments, 0, "Added 1 user(s) in total.", "")

        with patch.object(agent, "run_xray", side_effect=fake_run):
            added, removed, installed = agent.reconcile(
                Path("/unused"),
                {"add_user": "adu", "remove_user": "rmu"},
                "127.0.0.1:10085",
                "tono-vless",
                [],
                {"h:stale:dev1:gen0", "ops-manual"},
                None,
            )
        self.assertEqual((added, removed), (0, 1))
        self.assertEqual(installed, set())
        self.assertEqual(calls, [["api", "rmu", "--server=127.0.0.1:10085", "-tag=tono-vless", "h:stale:dev1:gen0"]])

        # list_home_outbounds never leaks raw lso JSON/secrets on parse errors
        bad_lso = agent.subprocess.CompletedProcess([], 0, '{"password":"leak_value"', "")
        with patch.object(agent, "run_xray", return_value=bad_lso):
            with self.assertRaises(agent.Refusal) as exc:
                agent.list_home_outbounds(Path("/xray"), {"list_outbounds": "lso"}, "127.0.0.1:10085")
        self.assertNotIn("leak_value", str(exc.exception))

    def test_parse_roster_validates_home_identities_outbounds_and_redacts_secrets(self) -> None:
        base_payload = {
            "nodeId": "exit-node-a",
            "observedAt": 100,
            "identities": [{"userId": "u1", "deviceId": "d1", "clientUUID": "11111111-1111-4111-8111-111111111111"}],
            "homeIdentities": [{
                "userId": "u1",
                "deviceId": "d1",
                "clientUUID": "22222222-2222-4222-8222-222222222222",
                "homeExitId": "he_1",
                "bindingGeneration": "gen_1",
            }],
            "homeOutbounds": [{
                "homeExitId": "he_1",
                "bindingGeneration": "gen_1",
                "host": "198.51.100.10",
                "port": 1080,
                "username": "resi_user",
                "password": "resi_secret_value",
            }],
        }
        parsed = agent.parse_roster(base_payload)
        self.assertEqual(parsed[:3], ("exit-node-a", 100, base_payload["identities"]))
        self.assertEqual(len(parsed.home_identities), 1)
        self.assertEqual(len(parsed.home_outbounds), 1)

        # Must provide homeIdentities & homeOutbounds together.
        missing_pair = json.loads(json.dumps(base_payload))
        del missing_pair["homeOutbounds"]
        with self.assertRaisesRegex(agent.Refusal, "together"):
            agent.parse_roster(missing_pair)

        # Cross-namespace UUID collision refused.
        uuid_collision = json.loads(json.dumps(base_payload))
        uuid_collision["homeIdentities"][0]["clientUUID"] = uuid_collision["identities"][0]["clientUUID"]
        with self.assertRaisesRegex(agent.Refusal, "repeats an identity"):
            agent.parse_roster(uuid_collision)

        # Home identity referencing unknown outbound refused.
        orphan_home = json.loads(json.dumps(base_payload))
        orphan_home["homeIdentities"][0]["bindingGeneration"] = "other_gen"
        with self.assertRaisesRegex(agent.Refusal, "missing outbound"):
            agent.parse_roster(orphan_home)

        # Bad host/port/secret refused cleanly without leaking secrets.
        bad_port = json.loads(json.dumps(base_payload))
        bad_port["homeOutbounds"][0]["port"] = 70000
        with self.assertRaises(agent.Refusal) as exc:
            agent.parse_roster(bad_port)
        self.assertNotIn("resi_secret_value", str(exc.exception))

        empty_secret = json.loads(json.dumps(base_payload))
        empty_secret["homeOutbounds"][0]["password"] = ""
        with self.assertRaisesRegex(agent.Refusal, "password"):
            agent.parse_roster(empty_secret)

    def test_sync_hy2_roster_refuses_residential_entries(self) -> None:
        allow_path = self.root / "auth-allow.sha256"
        allow_path.write_text("# header\n", encoding="utf-8")
        allow_path.chmod(0o640)
        with patch.object(agent, "HY2_AUTH_ALLOWLIST", allow_path):
            with self.assertRaisesRegex(agent.Refusal, "never receive residential"):
                agent.sync_hy2_roster([{
                    "userId": "u1",
                    "clientUUID": "22222222-2222-4222-8222-222222222222",
                    "homeExitId": "he_1",
                    "bindingGeneration": "gen_1",
                }])

    def test_capability_detection_checks_commands_version_and_static_topology(self) -> None:
        cmds = self._all_commands()
        with patch.object(agent, "xray_version", return_value="26.3.27"):
            ok, ver, reason = agent.detect_node_home_capability(Path("/xray"), self.config_path, cmds, "tono-vless")
            self.assertEqual((ok, ver, reason), (True, "26.3.27", None))
        with patch.object(agent, "xray_version", return_value="26.99.0"):
            ok, ver, _ = agent.detect_node_home_capability(Path("/xray"), self.config_path, cmds, "tono-vless")
            self.assertFalse(ok)
            self.assertEqual(ver, "26.99.0")
        bad_cfg = self.root / "bad-config.json"
        bad_cfg.write_text(json.dumps({"inbounds": [], "outbounds": []}), encoding="utf-8")
        with patch.object(agent, "xray_version", return_value="26.11.9"):
            ok, _, _ = agent.detect_node_home_capability(Path("/xray"), bad_cfg, cmds, "tono-vless")
            self.assertFalse(ok)

    def test_strict_add_remove_order_testroute_failure_and_drain_acks(self) -> None:
        u_uuid = "11111111-1111-4111-8111-111111111111"
        h_uuid = "22222222-2222-4222-8222-222222222222"
        h_lbl = agent.home_client_label("usr_1", "dev_1", h_uuid)
        state = {"totals": {}, "counterBaseline": {}, "pendingReports": [], "sourceId": "node-home-a"}
        self.state_path.write_text(json.dumps(state), encoding="utf-8")

        live_clients: set[str] = set()
        live_outbounds: list[dict] = []
        live_rules: list[dict] = [
            {"ruleTag": "tono-api-rule", "tag": "api"},
            {"ruleTag": "tono-home-private-cidrs", "tag": "home-blackhole"},
            {"ruleTag": "tono-home-catchall", "tag": "home-blackhole"},
        ]
        events: list[str] = []
        ack_payloads: list[dict] = []
        fail_testroute = False
        fail_ack = False

        def fake_run(_binary, arguments):
            cmd = arguments[0] if arguments and arguments[0] == "version" else arguments[1]
            if cmd == "version":
                return agent.subprocess.CompletedProcess(arguments, 0, "Xray 26.3.27 (Xray) commit", "")
            if cmd == "inbounduser":
                return agent.subprocess.CompletedProcess(
                    arguments, 0, json.dumps({"users": [{"email": lbl} for lbl in sorted(live_clients)]}), "",
                )
            if cmd == "lso":
                return agent.subprocess.CompletedProcess(arguments, 0, json.dumps({"outbounds": live_outbounds}), "")
            if cmd == "ado":
                doc = json.loads(Path(arguments[-1]).read_text())
                ob = doc["outbounds"][0]
                srv = ob["settings"]
                self.assertNotIn("servers", srv)
                # Check staging dir/file modes while staged file exists!
                staged_file = Path(arguments[-1])
                self.assertEqual(staged_file.stat().st_mode & 0o777, 0o600)
                self.assertEqual(staged_file.parent.stat().st_mode & 0o777, 0o700)
                events.append(f"ado:{ob['tag']}")
                live_outbounds[:] = [o for o in live_outbounds if o["tag"] != ob["tag"]]
                live_outbounds.append({
                    "tag": ob["tag"],
                    "proxySettings": {
                        "server": {
                            "address": srv["address"],
                            "port": srv["port"],
                            "user": {"account": {"username": srv["user"], "password": srv["pass"]}},
                        }
                    },
                })
                return agent.subprocess.CompletedProcess(arguments, 0, "{}", "")
            if cmd == "adrules":
                doc = json.loads(Path(arguments[-1]).read_text())
                live_rules[:] = [{"ruleTag": r["ruleTag"], "tag": r["outboundTag"]} for r in doc["routing"]["rules"]]
                events.append("adrules:" + ",".join(r["ruleTag"] for r in live_rules))
                return agent.subprocess.CompletedProcess(arguments, 0, "{}", "")
            if cmd == "lsrules":
                return agent.subprocess.CompletedProcess(arguments, 0, json.dumps({"rules": live_rules}), "")
            if cmd == "adu":
                client = json.loads(Path(arguments[-1]).read_text())["inbounds"][0]["settings"]["clients"][0]
                live_clients.add(client["email"])
                events.append(f"adu:{client['email']}")
                return agent.subprocess.CompletedProcess(arguments, 0, "Added 1 user(s) in total.", "")
            if cmd == "rmu":
                lbl = arguments[-1]
                live_clients.discard(lbl)
                events.append(f"rmu:{lbl}")
                return agent.subprocess.CompletedProcess(arguments, 0, "Removed 1 user(s) in total.", "")
            if cmd == "rmo":
                ob_tag = arguments[-1]
                live_outbounds[:] = [o for o in live_outbounds if o["tag"] != ob_tag]
                events.append(f"rmo:{ob_tag}")
                return agent.subprocess.CompletedProcess(arguments, 0, "{}", "")
            if cmd == "statsquery":
                return agent.subprocess.CompletedProcess(arguments, 0, json.dumps({"stat": []}), "")
            raise AssertionError(arguments)

        def fake_testroute(_address, *, inbound_tag_name, user, target_domain="", target_ip="", target_port=443):
            if fail_testroute:
                return {"outbound_tag": "direct"}
            if user == "h:unbound-probe:0:0" or target_ip in ("127.0.0.1", "10.0.0.1"):
                return {"outbound_tag": "home-blackhole"}
            events.append(f"testroute:{user}")
            return {"outbound_tag": "home:he1:gen1"}

        def capture_ack(_base, _token, observed_at, **kwargs):
            if fail_ack:
                raise agent.Refusal("roster ack failed: 503")
            ack_payloads.append({"observedAt": observed_at, **kwargs})

        round_payloads = [
            # Round 1: homeOutbounds absent -> registers nodeHomeCapable without homeObservedAt
            agent.ParsedRoster("node-home-a", 1000, [{"userId": "usr_1", "deviceId": "dev_1", "clientUUID": u_uuid}], False, None),
            # Round 2: succeeds TestRoute -> ado -> adrules -> testroute -> adu
            agent.ParsedRoster(
                "node-home-a", 1001, [{"userId": "usr_1", "deviceId": "dev_1", "clientUUID": u_uuid}], False, None,
                home_identities=[{"userId": "usr_1", "deviceId": "dev_1", "clientUUID": h_uuid, "homeExitId": "he1", "bindingGeneration": "gen1"}],
                home_outbounds=[{"homeExitId": "he1", "bindingGeneration": "gen1", "host": "198.51.100.1", "port": 1080, "username": "u", "password": "secret_p"}],
            ),
            # Round 3: unbind fails ack -> rmu -> adrules -> rmo, but pendingDrainAcks survives!
            agent.ParsedRoster(
                "node-home-a", 1002, [{"userId": "usr_1", "deviceId": "dev_1", "clientUUID": u_uuid}], False, None,
                home_identities=[], home_outbounds=[],
            ),
            # Round 4: ack succeeds -> drainedGenerations delivered and cleared!
            agent.ParsedRoster(
                "node-home-a", 1003, [{"userId": "usr_1", "deviceId": "dev_1", "clientUUID": u_uuid}], False, None,
                home_identities=[], home_outbounds=[],
            ),
        ]

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-tok",
                 "TONO_SOURCE_ID": "node-home-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/xray")), \
             patch.object(agent, "xray_config_path", return_value=self.config_path), \
             patch.object(agent, "require_commands", return_value=self._all_commands()), \
             patch.object(agent, "xray_start_marker", return_value="boot:1"), \
             patch.object(agent, "fetch_roster", side_effect=round_payloads), \
             patch.object(agent, "run_xray", side_effect=fake_run), \
             patch.object(agent, "grpc_test_route", side_effect=fake_testroute), \
             patch.object(agent, "acknowledge_roster", side_effect=capture_ack), \
             patch.object(agent, "acknowledge_metering"):
            # Round 1
            agent.run_once(self.state_path)
            self.assertEqual(ack_payloads[-1]["node_home_capable"], True)
            self.assertEqual(ack_payloads[-1]["metering_protocol_version"], 3)
            self.assertIsNone(ack_payloads[-1]["home_observed_at"])

            # Round 2: ado -> adrules -> testroute -> adu order verified + no homeOutbounds in roster cache!
            events.clear()
            fail_testroute = False
            agent.run_once(self.state_path)
            idx_ado = events.index("ado:home:he1:gen1")
            idx_adr = next(i for i, e in enumerate(events) if e.startswith("adrules:"))
            idx_tr = events.index(f"testroute:{h_lbl}")
            idx_adu = events.index(f"adu:{h_lbl}")
            self.assertLess(idx_ado, idx_adr)
            self.assertLess(idx_adr, idx_tr)
            self.assertLess(idx_tr, idx_adu)
            self.assertEqual(ack_payloads[-1]["home_observed_at"], 1001)

            cache_raw = agent.roster_cache_path(self.state_path).read_text(encoding="utf-8")
            self.assertNotIn("homeOutbounds", cache_raw)
            self.assertNotIn("secret_p", cache_raw)
            self.assertEqual(json.loads(cache_raw)["version"], 2)
            # Staging dir has zero leftover files!
            self.assertEqual(list((self.root / ".xray-staging").iterdir()), [])

            # Round 3: Unbind with failing ack -> strict rmu -> adrules -> rmo order & pendingDrainAcks kept
            events.clear()
            fail_ack = True
            with self.assertRaisesRegex(agent.Refusal, "roster ack failed"):
                agent.run_once(self.state_path)
            idx_rmu = events.index(f"rmu:{h_lbl}")
            idx_adr3 = next(i for i, e in enumerate(events) if e.startswith("adrules:"))
            idx_rmo = events.index("rmo:home:he1:gen1")
            self.assertLess(idx_rmu, idx_adr3)
            self.assertLess(idx_adr3, idx_rmo)
            saved_after_fail = json.loads(self.state_path.read_text(encoding="utf-8"))
            self.assertEqual(
                saved_after_fail["pendingDrainAcks"],
                [{"homeExitId": "he1", "retiredGeneration": "gen1"}],
            )

            # Round 4: Retry delivers pendingDrainAcks & clears state cleanly
            fail_ack = False
            agent.run_once(self.state_path)
            self.assertEqual(
                ack_payloads[-1]["drained_generations"],
                [{"homeExitId": "he1", "retiredGeneration": "gen1"}],
            )
            saved_after_ack = json.loads(self.state_path.read_text(encoding="utf-8"))
            self.assertNotIn("pendingDrainAcks", saved_after_ack)

            # Separate isolated TestRoute failure check: adu MUST NOT be called, rules reset fail-closed.
            fail_testroute = True
            events.clear()
            with patch.object(
                agent,
                "fetch_roster",
                return_value=agent.ParsedRoster(
                    "node-home-a", 1004, [], False, None,
                    home_identities=[{"userId": "usr_1", "deviceId": "dev_1", "clientUUID": h_uuid, "homeExitId": "he2", "bindingGeneration": "gen2"}],
                    home_outbounds=[{"homeExitId": "he2", "bindingGeneration": "gen2", "host": "198.51.100.2", "port": 1080, "username": "u2", "password": "p2"}],
                ),
            ):
                with self.assertRaisesRegex(agent.Refusal, "TestRoute"):
                    agent.run_once(self.state_path)
            self.assertNotIn(h_lbl, live_clients)
            self.assertFalse(any(e == f"adu:{h_lbl}" for e in events))
            self.assertEqual(
                [r["ruleTag"] for r in live_rules],
                ["tono-api-rule", "tono-home-private-cidrs", "tono-home-catchall",
                 "tono-local-port-guard", "tono-local-cidr-guard"],
            )

    def test_outage_lease_preserves_inside_300s_and_tears_down_after_expiry_or_restart(self) -> None:
        u_uuid = "11111111-1111-4111-8111-111111111111"
        h_uuid = "22222222-2222-4222-8222-222222222222"
        u_lbl = agent.client_label("usr_1", "dev_1", u_uuid)
        h_lbl = agent.home_client_label("usr_1", "dev_1", h_uuid)
        cache_path = agent.roster_cache_path(self.state_path)
        self.state_path.write_text(json.dumps({
            "totals": {},
            "counterBaseline": {},
            "pendingReports": [],
            "sourceId": "node-home-a",
            "installedClients": [u_lbl, h_lbl],
            "activeHomeGenerations": [{"homeExitId": "he1", "bindingGeneration": "gen1"}],
        }), encoding="utf-8")

        live_clients = {u_lbl, h_lbl}
        live_outbounds = [{
            "tag": "home:he1:gen1",
            "proxySettings": {"server": {"address": "198.51.100.1", "port": 1080, "user": {"account": {"username": "u", "password": "p"}}}},
        }]
        live_rules: list[dict] = []
        rmo_calls: list[str] = []

        def fake_run(_binary, arguments):
            cmd = arguments[0] if arguments and arguments[0] == "version" else arguments[1]
            if cmd == "version":
                return agent.subprocess.CompletedProcess(arguments, 0, "Xray 26.3.27", "")
            if cmd == "inbounduser":
                return agent.subprocess.CompletedProcess(
                    arguments, 0, json.dumps({"users": [{"email": lbl} for lbl in sorted(live_clients)]}), "",
                )
            if cmd == "lso":
                return agent.subprocess.CompletedProcess(arguments, 0, json.dumps({"outbounds": live_outbounds}), "")
            if cmd == "adrules":
                doc = json.loads(Path(arguments[-1]).read_text())
                live_rules[:] = doc["routing"]["rules"]
                return agent.subprocess.CompletedProcess(arguments, 0, "{}", "")
            if cmd == "rmu":
                live_clients.discard(arguments[-1])
                return agent.subprocess.CompletedProcess(arguments, 0, "Removed 1 user(s) in total.", "")
            if cmd == "rmo":
                ob_tag = arguments[-1]
                rmo_calls.append(ob_tag)
                live_outbounds[:] = [o for o in live_outbounds if o["tag"] != ob_tag]
                return agent.subprocess.CompletedProcess(arguments, 0, "{}", "")
            if cmd == "statsquery":
                return agent.subprocess.CompletedProcess(arguments, 0, json.dumps({"stat": []}), "")
            return agent.subprocess.CompletedProcess(arguments, 0, "Added 1 user(s) in total.", "")

        # Cache rejection check: v1 or file with homeOutbounds is rejected.
        cache_path.write_text(json.dumps({
            "version": 1, "savedAt": 1000, "nodeId": "node-home-a", "observedAt": 1000, "identities": [],
        }), encoding="utf-8")
        cache_path.chmod(0o600)
        with patch.object(agent.time, "time", return_value=1010):
            with self.assertRaisesRegex(agent.Refusal, "version"):
                agent.load_roster_cache(cache_path, "node-home-a")

        with patch.object(agent.time, "time", return_value=1000):
            agent.save_roster_cache(
                cache_path,
                "node-home-a",
                1000,
                [{"userId": "usr_1", "deviceId": "dev_1", "clientUUID": u_uuid}],
                False,
                home_identities=[{
                    "userId": "usr_1", "deviceId": "dev_1", "clientUUID": h_uuid,
                    "homeExitId": "he1", "bindingGeneration": "gen1",
                }],
                start_marker="boot:1",
            )

        with patch.dict(agent.os.environ, {"TONO_SOURCE_ID": "node-home-a"}, clear=True), \
             patch.object(agent, "xray_binary", return_value=Path("/xray")), \
             patch.object(agent, "xray_config_path", return_value=self.config_path), \
             patch.object(agent, "require_commands", return_value=self._all_commands()), \
             patch.object(agent, "xray_start_marker", return_value="boot:1"), \
             patch.object(agent, "run_xray", side_effect=fake_run), \
             patch.object(agent.time, "time", return_value=1100):
            with self.assertRaises(agent.Unreachable):
                agent.run_outage_round(
                    self.state_path, "node-home-a", Path("/xray"), self._all_commands(),
                    "127.0.0.1:10085", "tono-vless", None, urllib.error.URLError("down"),
                )
        # Inside <= 300s & same Xray startMarker -> live h: preserved!
        self.assertIn(h_lbl, live_clients)
        self.assertEqual(rmo_calls, [])

        # > 300s expiry tears down h:, rules, and rmo(home:he1:gen1), keeping u: intact!
        with patch.dict(agent.os.environ, {"TONO_SOURCE_ID": "node-home-a"}, clear=True), \
             patch.object(agent, "xray_binary", return_value=Path("/xray")), \
             patch.object(agent, "xray_config_path", return_value=self.config_path), \
             patch.object(agent, "require_commands", return_value=self._all_commands()), \
             patch.object(agent, "xray_start_marker", return_value="boot:1"), \
             patch.object(agent, "run_xray", side_effect=fake_run), \
             patch.object(agent.time, "time", return_value=1400):
            with self.assertRaises(agent.Unreachable):
                agent.run_outage_round(
                    self.state_path, "node-home-a", Path("/xray"), self._all_commands(),
                    "127.0.0.1:10085", "tono-vless", None, urllib.error.URLError("down"),
                )
        self.assertIn(u_lbl, live_clients)
        self.assertNotIn(h_lbl, live_clients)
        self.assertEqual(rmo_calls, ["home:he1:gen1"])
        self.assertEqual([r["ruleTag"] for r in live_rules], ["tono-api-rule", "tono-home-private-cidrs", "tono-home-catchall",
                 "tono-local-port-guard", "tono-local-cidr-guard"])
        saved = json.loads(self.state_path.read_text(encoding="utf-8"))
        self.assertEqual(saved["pendingDrainAcks"], [{"homeExitId": "he1", "retiredGeneration": "gen1"}])
        self.assertEqual(saved["activeHomeGenerations"], [])

        # Xray restart inside <= 300s (boot:1 -> boot:2) also tears down h: immediately!
        live_clients.add(h_lbl)
        rmo_calls.clear()
        with patch.dict(agent.os.environ, {"TONO_SOURCE_ID": "node-home-a"}, clear=True), \
             patch.object(agent, "xray_binary", return_value=Path("/xray")), \
             patch.object(agent, "xray_config_path", return_value=self.config_path), \
             patch.object(agent, "require_commands", return_value=self._all_commands()), \
             patch.object(agent, "xray_start_marker", return_value="boot:2"), \
             patch.object(agent, "run_xray", side_effect=fake_run), \
             patch.object(agent.time, "time", return_value=1100):
            with self.assertRaises(agent.Unreachable):
                agent.run_outage_round(
                    self.state_path, "node-home-a", Path("/xray"), self._all_commands(),
                    "127.0.0.1:10085", "tono-vless", None, urllib.error.URLError("down"),
                )
        self.assertNotIn(h_lbl, live_clients)
        self.assertIn(u_lbl, live_clients)

    def test_failed_h_rmu_withholds_rmo_and_drain_ack(self) -> None:
        h_uuid = "22222222-2222-4222-8222-222222222222"
        h_lbl = agent.home_client_label("usr_1", "dev_1", h_uuid)
        live_outbounds = {"home:he1:gen1": {"host": "198.51.100.1", "port": 1080, "username": "u", "password": "p"}}
        rmo_calls: list[str] = []

        def fake_rmu(_bin, _cmd, _addr, _tag, lbl):
            if lbl == h_lbl:
                return agent.subprocess.CompletedProcess([], 0, "rpc error: Failed\nRemoved 0 user(s) in total.", "")
            return agent.subprocess.CompletedProcess([], 0, "Removed 1 user(s) in total.", "")

        with patch.object(agent, "remove_inbound_user", side_effect=fake_rmu), \
             patch.object(agent, "list_home_outbounds", return_value=live_outbounds), \
             patch.object(agent, "replace_routing_rules"), \
             patch.object(agent, "verify_node_home_rules_and_routes"), \
             patch.object(agent, "remove_home_outbound", side_effect=lambda *_a: rmo_calls.append(_a[-1])):
            with self.assertRaises(agent.PartialReconcile) as exc:
                agent._sync_node_home_round(
                    Path("/xray"),
                    self._all_commands(),
                    "127.0.0.1:10085",
                    "tono-vless",
                    self.root,
                    [],
                    {h_lbl},
                    {h_lbl},
                    False,
                    [],
                    [],
                    [{"homeExitId": "he1", "bindingGeneration": "gen1"}],
                )
        self.assertEqual(rmo_calls, [])
        self.assertEqual(getattr(exc.exception, "drained_generations", []), [])

    def test_run_once_partial_reconcile_preserves_home_generations_and_drain_acks(self) -> None:
        u_uuid = "11111111-1111-4111-8111-111111111111"
        u_lbl = agent.client_label("usr_1", "dev_1", u_uuid)
        h_uuid = "22222222-2222-4222-8222-222222222222"
        h_lbl = agent.home_client_label("usr_1", "dev_1", h_uuid)
        self.state_path.write_text(json.dumps({
            "totals": {},
            "counterBaseline": {},
            "pendingReports": [],
            "sourceId": "node-home-a",
            "installedClients": [u_lbl],
            "activeHomeGenerations": [{"homeExitId": "he1", "bindingGeneration": "gen1"}],
        }), encoding="utf-8")

        partial_err = agent.attach_installed(
            agent.PartialReconcile("u: client rejected after partial home sync"),
            {h_lbl},
        )
        partial_err.active_home_generations = [{"homeExitId": "he2", "bindingGeneration": "gen2"}]
        partial_err.drained_generations = [{"homeExitId": "he1", "retiredGeneration": "gen1"}]
        reconcile_calls = 0

        def fake_reconcile(*_args, **_kwargs):
            nonlocal reconcile_calls
            reconcile_calls += 1
            if reconcile_calls == 1:
                raise partial_err
            return 0, 0, {h_lbl}, {}, "boot:1"

        roster = agent.ParsedRoster(
            "node-home-a", 1005, [{"userId": "usr_1", "deviceId": "dev_1", "clientUUID": u_uuid}], False, None,
            home_identities=[{"userId": "usr_1", "deviceId": "dev_1", "clientUUID": h_uuid, "homeExitId": "he2", "bindingGeneration": "gen2"}],
            home_outbounds=[{"homeExitId": "he2", "bindingGeneration": "gen2", "host": "198.51.100.2", "port": 1080, "username": "u2", "password": "p2"}],
        )

        with patch.dict(agent.os.environ, {
                 "TONO_HOME_AGENT_TOKEN": "node-tok",
                 "TONO_SOURCE_ID": "node-home-a",
             }, clear=True), \
             patch.object(agent, "api_base", return_value="https://control.example"), \
             patch.object(agent, "xray_binary", return_value=Path("/xray")), \
             patch.object(agent, "xray_config_path", return_value=self.config_path), \
             patch.object(agent, "require_commands", return_value=self._all_commands()), \
             patch.object(agent, "detect_node_home_capability", return_value=(True, "26.3.27", None)), \
             patch.object(agent, "xray_start_marker", return_value="boot:1"), \
             patch.object(agent, "fetch_roster", return_value=roster), \
             patch.object(agent, "sync_hy2_roster"), \
             patch.object(agent, "reconcile_and_read_stable", side_effect=fake_reconcile), \
             patch.object(agent, "acknowledge_metering"):
            with self.assertRaises(agent.PartialReconcile):
                agent.run_once(self.state_path)

        saved = json.loads(self.state_path.read_text(encoding="utf-8"))
        self.assertEqual(
            saved["activeHomeGenerations"],
            [{"homeExitId": "he2", "bindingGeneration": "gen2"}],
        )
        self.assertEqual(
            saved["pendingDrainAcks"],
            [{"homeExitId": "he1", "retiredGeneration": "gen1"}],
        )
        self.assertEqual(saved["installedClients"], [h_lbl])

    def test_withdraw_home_removes_only_home_and_sends_false_capability(self) -> None:
        u_lbl = agent.client_label("usr_1", "dev_1", "11111111-1111-4111-8111-111111111111")
        h_lbl = agent.home_client_label("usr_1", "dev_1", "22222222-2222-4222-8222-222222222222")
        self.state_path.write_text(json.dumps({
            "totals": {},
            "counterBaseline": {},
            "pendingReports": [],
            "sourceId": "node-home-a",
            "installedClients": [u_lbl, h_lbl],
            "activeHomeGenerations": [{"homeExitId": "he1", "bindingGeneration": "gen1"}],
        }), encoding="utf-8")
        cache_path = agent.roster_cache_path(self.state_path)
        cache_path.write_text(json.dumps({
            "version": 2,
            "savedAt": 1000,
            "nodeId": "node-home-a",
            "observedAt": 1000,
            "identities": [],
            "homeIdentities": [{"userId": "usr_1", "deviceId": "dev_1", "clientUUID": "22222222-2222-4222-8222-222222222222", "homeExitId": "he1", "bindingGeneration": "gen1"}],
            "homeLease": {"savedAt": 1000, "expiresAt": 1300, "startMarker": "boot:1"},
        }), encoding="utf-8")
        cache_path.chmod(0o600)

        live_clients = {u_lbl, h_lbl, "shared-legacy", "ops-manual"}
        live_outbounds = [{"tag": "home:he1:gen1", "proxySettings": {"server": {"address": "198.51.100.1", "port": 1080, "user": {"account": {"username": "u", "password": "p"}}}}}]
        acks: list[dict] = []

        def fake_run(_binary, arguments):
            cmd = arguments[1]
            if cmd == "inbounduser":
                return agent.subprocess.CompletedProcess(arguments, 0, json.dumps({"users": [{"email": c} for c in sorted(live_clients)]}), "")
            if cmd == "rmu":
                live_clients.discard(arguments[-1])
                return agent.subprocess.CompletedProcess(arguments, 0, "Removed 1 user(s) in total.", "")
            if cmd == "lso":
                return agent.subprocess.CompletedProcess(arguments, 0, json.dumps({"outbounds": live_outbounds}), "")
            if cmd == "adrules":
                return agent.subprocess.CompletedProcess(arguments, 0, "{}", "")
            if cmd == "rmo":
                live_outbounds[:] = [o for o in live_outbounds if o["tag"] != arguments[-1]]
                return agent.subprocess.CompletedProcess(arguments, 0, "{}", "")
            raise AssertionError(arguments)

        def capture_ack(_base, _token, observed_at, **kwargs):
            acks.append({"observedAt": observed_at, **kwargs})

        with patch.dict(agent.os.environ, {
                 "TONO_API_BASE": "https://control.example",
                 "TONO_HOME_AGENT_TOKEN": "node-tok",
                 "TONO_AGENT_STATE": str(self.state_path),
             }, clear=True), \
             patch.object(agent, "xray_binary", return_value=Path("/xray")), \
             patch.object(agent, "xray_config_path", return_value=self.config_path), \
             patch.object(agent, "require_commands", return_value=self._all_commands()), \
             patch.object(agent, "run_xray", side_effect=fake_run), \
             patch.object(agent, "acknowledge_roster", side_effect=capture_ack):
            agent.main(withdraw_home=True)

        self.assertEqual(live_clients, {u_lbl, "shared-legacy", "ops-manual"})
        saved_state = json.loads(self.state_path.read_text(encoding="utf-8"))
        self.assertEqual(saved_state["installedClients"], sorted([u_lbl, "shared-legacy"]))
        self.assertEqual(live_outbounds, [])
        self.assertEqual(len(acks), 1)
        self.assertEqual(acks[0]["node_home_capable"], False)
        self.assertEqual(acks[0]["metering_protocol_version"], 3)
        self.assertEqual(acks[0]["drained_generations"], [{"homeExitId": "he1", "retiredGeneration": "gen1"}])
        cache_doc = json.loads(cache_path.read_text(encoding="utf-8"))
        self.assertNotIn("homeIdentities", cache_doc)
        self.assertNotIn("homeLease", cache_doc)


if __name__ == "__main__":
    unittest.main()

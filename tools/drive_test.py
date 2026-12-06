"""Unit tests for tools/drive.py. Run: python3 -m unittest tools/drive_test.py"""

import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import drive  # noqa: E402


def dump(tabs, in_flight=0, quiet_ms=900, pending_writes=0):
    return {
        "tabs": tabs,
        "in_flight": in_flight,
        "pending_writes": pending_writes,
        "quiet_ms": quiet_ms,
    }


class SettleTest(unittest.TestCase):
    def test_settled_needs_idle_tabs_no_calls_and_quiet(self):
        idle = [{"busy": False}]
        self.assertTrue(drive.settled(dump(idle)))
        self.assertFalse(drive.settled(dump([{"busy": True}])))
        self.assertFalse(drive.settled(dump(idle, in_flight=1)))
        self.assertFalse(drive.settled(dump(idle, pending_writes=1)))
        self.assertFalse(drive.settled(dump(idle, quiet_ms=499)))
        self.assertTrue(drive.settled(dump(idle, quiet_ms=500)))
        self.assertFalse(drive.settled(dump(idle, quiet_ms=None)))


class RedactTest(unittest.TestCase):
    def test_masks_secret_lines_and_the_username(self):
        lines = [
            "plain line",
            "got access_token abc",
            "Authorization: Bearer x",
            "auth failed",
            "hello someuser",
        ]
        out = drive.redact(lines, "someuser")
        self.assertEqual(out[0], "plain line")
        self.assertTrue(all(line == "[redacted]" for line in out[1:]))

    def test_no_username_masks_only_secret_words(self):
        self.assertEqual(drive.redact(["a b"], None), ["a b"])


class ScrubTest(unittest.TestCase):
    def test_redact_masks_spotify_ids(self):
        out = drive.redact(["open spotify:track:4uLU6hMCjMI75M1A2tKUQC now"], None)
        self.assertEqual(out, ["open spotify:track:[id] now"])

    def test_redact_masks_bare_ids_and_drops_ipc_status_lines(self):
        lines = [
            'url: "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC"',
            '[ncspot::ipc] [DEBUG] IPC Status update: Status { title: "Some Song" }',
        ]
        out = drive.redact(lines, None)
        self.assertEqual(out[0], 'url: "https://open.spotify.com/track/[id]"')
        self.assertEqual(out[1], "[ipc status update]")

    def test_status_segments_keep_only_bracketed_segments(self):
        pane = ["  Some Artist - Some Song   3:01 |", " >> Song  [rate limited: shared 24s] [R1] 0:02"]
        self.assertEqual(drive.status_segments(pane), ["[rate limited: shared 24s] [R1]"])
        self.assertEqual(drive.status_segments(["no brackets"]), [])

    def test_scrub_dump_drops_the_title(self):
        self.assertEqual(drive.scrub_dump({"title": "Library of x", "seq": 1}), {"seq": 1})

    def test_library_client_follows_the_personal_client_id(self):
        self.assertEqual(drive.library_client({}), "shared")
        self.assertEqual(drive.library_client({"NCSPOT_CLIENT_ID": " "}), "shared")
        self.assertEqual(drive.library_client({"NCSPOT_CLIENT_ID": "ab" * 16}), "personal")


class ConfigTest(unittest.TestCase):
    def test_renders_scalars_and_one_level_tables(self):
        text = drive.render_config(
            {"internal_api": False, "internal_api_areas": {"metadata": False}, "x": "y"}
        )
        self.assertIn("internal_api = false\n", text)
        self.assertIn('x = "y"\n', text)
        self.assertIn("[internal_api_areas]\nmetadata = false\n", text)
        # Tables come after top-level keys, as TOML requires.
        self.assertLess(text.index("x ="), text.index("[internal_api_areas]"))


class ExitCodeTest(unittest.TestCase):
    def test_maps_results_to_exit_codes(self):
        self.assertEqual(drive.exit_code(["PASS", "PASS"]), 0)
        self.assertEqual(drive.exit_code(["PASS", "FAIL", "BLOCKED"]), 1)
        self.assertEqual(drive.exit_code(["PASS", "BLOCKED"]), 3)
        self.assertEqual(drive.exit_code([]), 0)


class WriteBackTest(unittest.TestCase):
    OLD = b'{"access_token": "a"}'
    NEW = b'{"access_token": "b"}'

    def test_unchanged_temp_is_not_written(self):
        self.assertFalse(drive.should_write_back(self.OLD, self.OLD, self.OLD))

    def test_changed_temp_with_unchanged_real_is_written(self):
        self.assertTrue(drive.should_write_back(self.OLD, self.NEW, self.OLD))

    def test_real_changed_meanwhile_is_left_alone(self):
        self.assertFalse(drive.should_write_back(self.OLD, self.NEW, b'{"access_token": "c"}'))

    def test_unusable_temp_is_not_written(self):
        self.assertFalse(drive.should_write_back(self.OLD, None, self.OLD))
        self.assertFalse(drive.should_write_back(self.OLD, b"not json", self.OLD))
        self.assertFalse(drive.should_write_back(self.OLD, b'{"access_token": ""}', self.OLD))
        self.assertFalse(drive.should_write_back(self.OLD, b"{}", self.OLD))

    def test_missing_real_is_not_written(self):
        self.assertFalse(drive.should_write_back(self.OLD, self.NEW, None))


class TokenFileTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)

    def path(self, name):
        return os.path.join(self.dir.name, name)

    def test_copy_returns_exactly_the_bytes_written(self):
        src, dst = self.path("real.json"), self.path("copy.json")
        with open(src, "wb") as f:
            f.write(b'{"access_token": "a"}')
        copied = drive.copy_token(src, dst)
        with open(dst, "rb") as f:
            self.assertEqual(f.read(), copied)
        self.assertEqual(copied, b'{"access_token": "a"}')
        self.assertEqual(os.stat(dst).st_mode & 0o777, 0o600)

    def test_atomic_write_replaces_the_file_private(self):
        real = self.path("real.json")
        with open(real, "wb") as f:
            f.write(b"old")
        drive.write_atomic(real, b"new")
        with open(real, "rb") as f:
            self.assertEqual(f.read(), b"new")
        self.assertEqual(os.stat(real).st_mode & 0o777, 0o600)
        self.assertFalse(os.path.exists(real + ".tmp"))

    def test_failed_atomic_write_leaves_no_part_file(self):
        real = self.path("real.json")
        os.mkdir(real)  # os.replace onto a directory fails
        with self.assertRaises(OSError):
            drive.write_atomic(real, b"new")
        self.assertFalse(os.path.exists(real + ".tmp"))


class AreaDeltaTest(unittest.TestCase):
    def test_area_delta_subtracts_the_baseline_and_sums_web_calls(self):
        def d(lib_ok, lib_fb, meta_ok, shared, personal):
            return {
                "areas": {
                    "library": {"internal_ok": lib_ok, "fallback": lib_fb},
                    "metadata": {"internal_ok": meta_ok, "fallback": 0},
                },
                "web": {"shared": shared, "personal": personal},
            }

        class Inst:
            base_dump = d(10, 1, 5, 2, 3)

        now = d(14, 2, 9, 3, 7)
        self.assertEqual(
            drive.area_delta(Inst, now, "library"), {"internal_ok": 4, "fallback": 1, "web": 5}
        )
        self.assertEqual(drive.delta(Inst, now), {"internal_ok": 4, "fallback": 0, "web": 5})


class LibraryDeltaTest(unittest.TestCase):
    @staticmethod
    def run_with(ok, fallback):
        def d(lib_ok, lib_fb):
            return {
                "areas": {
                    "library": {"internal_ok": lib_ok, "fallback": lib_fb, "latched": False}
                },
                "web": {"shared": 0, "personal": 0},
                "throttled": {},
            }

        class Inst:
            base_dump = d(10, 0)

            def send(self, cmd):
                pass

            def wait_library(self, timeout):
                return d(10 + ok, fallback)

        class Args:
            settle_timeout = 1

        drive.sc_library_delta(Inst(), Args())

    def test_a_small_internal_delta_passes(self):
        self.run_with(4, 0)

    def test_a_fallback_no_request_or_a_repage_fails(self):
        for ok, fallback in [(0, 1), (2, 1), (0, 0), (7, 0)]:
            with self.assertRaises(drive.Fail, msg=(ok, fallback)):
                self.run_with(ok, fallback)


class LibraryWriteTest(unittest.TestCase):
    URIS = [
        f"spotify:{k}:{i}"
        for k, i in [("track", drive.TRACK), ("artist", drive.ARTIST), ("show", drive.SHOW)]
    ]

    class Args:
        settle_timeout = 1

    @staticmethod
    def library_write_inst(ok=6, fallback=0, errors=()):
        """A fake instance; `errors` is the error of each successive save/unsave dump."""

        def d(lib_ok, lib_fb, error=None):
            return {
                "error": error,
                "areas": {
                    "library": {"internal_ok": lib_ok, "fallback": lib_fb, "latched": False}
                },
                "web": {"shared": 0, "personal": 0},
                "throttled": {},
            }

        errs = list(errors)

        class Inst:
            base_dump = d(10, 0)
            sent = []

            def send(self, cmd):
                self.sent.append(cmd)

            def wait_library(self, timeout, blocked_on=()):
                return d(10, 0)

            def wait_settled(self, timeout):
                return d(10 + ok, fallback, errs.pop(0) if errs else None)

        return Inst()

    @classmethod
    def run_with(cls, ok, fallback, errors=()):
        """Run the scenario against a fake instance. Returns the lines sent."""
        inst = cls.library_write_inst(ok, fallback, errors)
        drive.sc_library_write(inst, cls.Args())
        return inst.sent

    def test_library_write_during_sync_order(self):
        inst = self.library_write_inst()
        drive.sc_library_write_during_sync(inst, self.Args())
        sent = inst.sent
        first = next(i for i, c in enumerate(sent) if c.startswith("harness save"))
        self.assertIn("update", sent[:first])
        self.assertTrue(sent[first + 1].startswith("harness unsave"))

    def test_saves_then_removes_each_item(self):
        sent = self.run_with(6, 0)
        expected = ["update"]
        for u in self.URIS:
            expected += [f"harness save {u}", f"harness unsave {u}"]
        self.assertEqual(sent, expected)

    def test_a_fallback_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(6, 1)

    def test_an_error_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(6, 0, errors=["harness save: library unchanged"])

    def test_every_item_skipped_is_blocked(self):
        with self.assertRaises(drive.Blocked):
            self.run_with(0, 0, errors=["harness save: already in the library"] * 3)

    def test_an_item_already_saved_is_skipped_not_removed(self):
        sent = self.run_with(4, 0, errors=["harness save: already in the library"])
        self.assertNotIn(f"harness unsave {self.URIS[0]}", sent)
        self.assertIn(f"harness unsave {self.URIS[1]}", sent)


class CleanupTest(unittest.TestCase):
    def test_parses_the_two_subcommands(self):
        a = drive.parse_cleanup(["test-playlists"])
        self.assertEqual(a.command, "test-playlists")
        b = drive.parse_cleanup(["unfollow", "2", "--no-build"])
        self.assertEqual((b.command, b.n, b.no_build), ("unfollow", 2, True))

    def test_rejects_a_missing_or_bad_number(self):
        for argv in (["unfollow"], ["unfollow", "x"], ["unfollow", "0"], ["unfollow", "-1"]):
            with self.assertRaises(SystemExit):
                drive.parse_cleanup(argv)

    def test_subcommands_are_not_scenarios(self):
        for name in drive.CLEANUP_COMMANDS:
            self.assertNotIn(name, drive.SCENARIOS)

    def test_a_scenario_list_naming_a_subcommand_is_unknown(self):
        self.assertEqual(drive.main(["album", "test-playlists", "--no-build"]), 2)

    def test_formats_numbered_names_only(self):
        self.assertEqual(drive.format_test_playlists(["ncspot-test-1"]), ["1 ncspot-test-1"])
        self.assertEqual(
            drive.format_test_playlists(["ncspot-test-1", "(unknown)"]),
            ["1 ncspot-test-1", "2 (unknown)"],
        )
        self.assertEqual(drive.format_test_playlists([]), [])

    def test_the_child_gets_the_real_list_path(self):
        self.assertEqual(
            drive.TEST_PLAYLISTS_FILE, os.path.join(drive.REAL_CACHE, "test-playlists.txt")
        )


class PlaylistsScenarioTest(unittest.TestCase):
    @staticmethod
    def d(fallback=0, latched=False, stored=9, layout=8, rows=9, base=False, tab=True, last_len=3, error=None, order=None, renamed=None):
        return {
            "areas": {
                "playlists": {"internal_ok": 0 if base else 4, "fallback": fallback, "latched": latched}
            },
            "web": {"shared": 0, "personal": 0},
            "throttled": {},
            "playlists": {"stored": stored, "layout": layout, "last_test_len": last_len,
                          "last_test_order": order, "last_test_renamed": renamed},
            "error": error,
            "tabs": [{"name": "Playlists", "rows": rows}] if tab else [{"name": "Albums", "rows": 3}],
        }

    # The test playlist's length after the create and after each write command.
    WRITE_LENS = (0, 2, 1, 3)
    # The order after each of the three moves.
    WRITE_ORDERS = ("BAC", "BCA", "CAB", "ABC")

    def run_with(self, func, lens=None, orders=None, **kw):
        base = self.d(base=True)
        dump = self.d(**kw)
        if lens is None and func is drive.sc_playlist_write:
            lens = self.WRITE_LENS
        # One dump per settle, in order; past the end (or without lens) the same dump.
        settled = [self.d(**{**kw, "last_len": n}) for n in lens or ()]
        if func is drive.sc_playlist_write:
            orders = orders or self.WRITE_ORDERS
            settled += [self.d(**{**kw, "order": o}) for o in orders]
            settled.append(self.d(**{**kw, "renamed": True}))

        class Inst:
            base_dump = base

            def send(self, cmd):
                pass

            def wait_library(self, timeout, blocked_on=()):
                # The write scenario measures from the dump taken when the library is done.
                return base if func is drive.sc_playlist_write else dump

            def wait_settled(self, timeout):
                return settled.pop(0) if settled else dump

        class Args:
            settle_timeout = 1

        func(Inst(), Args())

    def test_playlists_passes(self):
        self.run_with(drive.sc_playlists)

    def test_playlists_fallback_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_playlists, fallback=1)

    def test_playlists_latched_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_playlists, latched=True)

    def test_playlists_missing_layout_or_unstored_fails(self):
        for kw in [{"layout": 0}, {"stored": 5, "layout": 8}]:
            with self.assertRaises(drive.Fail, msg=kw):
                self.run_with(drive.sc_playlists, **kw)

    def test_area_off_passes(self):
        self.run_with(drive.sc_playlists_area_off)

    def test_area_off_stale_count_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_playlists_area_off, stored=4, rows=4)

    def test_area_off_row_mismatch_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_playlists_area_off, rows=12)

    def test_area_off_missing_tab_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_playlists_area_off, tab=False)

    def test_playlist_write_passes(self):
        self.run_with(drive.sc_playlist_write)

    def test_playlist_write_fallback_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_playlist_write, fallback=1)

    def test_playlist_write_latched_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_playlist_write, latched=True)

    def test_playlist_write_wrong_length_fails(self):
        for lens in ((0, 1, 1, 3), (0, 2, 2, 3), (0, 2, 1, 2), (0, 2, 1, None)):
            with self.assertRaises(drive.Fail, msg=lens):
                self.run_with(drive.sc_playlist_write, lens=lens)

    def test_playlist_write_wrong_order_or_unrenamed_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_playlist_write, orders=("BAC", "ABC", "CAB"))

    def test_playlist_write_throttled_is_blocked(self):
        original = self.d

        def throttled(**kw):
            d = original(**kw)
            d["throttled"] = {"internal": True}
            return d

        self.d = throttled
        with self.assertRaises(drive.Blocked):
            self.run_with(drive.sc_playlist_write, error="boom")

    def test_playlist_write_error_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_playlist_write, error="boom")


class StaleDumpTest(unittest.TestCase):
    class Fake:
        """Answers only the `answer_on`-th request."""

        def __init__(self, answer_on):
            self.answer_on = answer_on
            self.sent = 0
            self.dump_path = "dump"
            self.captured = 0

        def send(self, _cmd):
            self.sent += 1

        def _await_dump(self, _wait):
            return {"seq": 1} if self.sent == self.answer_on else None

        def capture_stacks(self):
            self.captured += 1

    def test_an_answered_dump_is_not_resent(self):
        fake = self.Fake(1)
        self.assertEqual(drive.Instance.dump(fake), {"seq": 1})
        self.assertEqual((fake.sent, fake.captured), (1, 0))

    def test_a_lost_request_is_answered_by_the_resend(self):
        fake = self.Fake(2)
        self.assertEqual(drive.Instance.dump(fake), {"seq": 1})
        self.assertEqual((fake.sent, fake.captured), (2, 1))

    def test_two_unanswered_requests_fail(self):
        fake = self.Fake(3)
        with self.assertRaises(drive.Fail):
            drive.Instance.dump(fake)
        self.assertEqual(fake.captured, 1)

    def test_stacks_keep_names_only(self):
        out = drive.stack_lines(
            'Thread 2 (Thread 0x7f (LWP 9) "playlist-writer"):\n'
            "#0  0x00007f in futex_wait (...) at /some/path.c:1\n"
            "#1  ncspot::library::Library::run_job (...) at src/library.rs:2\n"
            "some other line\n"
        )
        self.assertEqual(
            out,
            [
                "  thread 2 playlist-writer",
                "    futex_wait",
                "    ncspot::library::Library::run_job",
            ],
        )


class ItemWriteTest(unittest.TestCase):
    def test_a_running_write_is_not_settled(self):
        d = dump([], quiet_ms=900)
        self.assertTrue(drive.settled(d))
        d["item_write"] = "running"
        self.assertFalse(drive.settled(d))

    def test_a_failed_write_reads_as_the_commands_error(self):
        d = drive.with_item_error({"item_write": "harness save: library unchanged", "error": None})
        self.assertEqual(d["error"], "harness save: library unchanged")
        for state in ("ok", "running", None):
            self.assertIsNone(drive.with_item_error({"item_write": state, "error": None})["error"])


class WaitWhileAnsweringTest(unittest.TestCase):
    """A timeout alone never fails a wait while ncspot keeps answering."""

    class Fake:
        def __init__(self, answers):
            self.answers = list(answers)

        def dump(self):
            return self.answers.pop(0)

    def setUp(self):
        self.ceiling = drive.ANSWERING_CEILING
        self.addCleanup(setattr, drive, "ANSWERING_CEILING", self.ceiling)
        self.busy = dump([], in_flight=1)
        self.throttled = {"internal": False}
        self.busy["throttled"] = self.throttled
        self.done = dump([], quiet_ms=900)
        self.done["library_done"] = True

    def test_wait_settled_outlasts_its_timeout(self):
        fake = self.Fake([self.busy, self.busy, self.done])
        self.assertIs(drive.Instance.wait_settled(fake, 0), self.done)

    def test_wait_library_outlasts_its_timeout(self):
        fake = self.Fake([self.busy, self.busy, self.done])
        self.assertIs(drive.Instance.wait_library(fake, 0), self.done)

    def test_a_rate_limit_past_the_timeout_is_still_blocked(self):
        limited = dict(self.busy, throttled={"internal": True})
        with self.assertRaises(drive.Blocked):
            drive.Instance.wait_library(self.Fake([limited]), 0, blocked_on=["internal"])

    def test_the_ceiling_ends_the_wait(self):
        drive.ANSWERING_CEILING = -1.0
        with self.assertRaises(drive.Fail):
            drive.Instance.wait_settled(self.Fake([self.busy]), 0)
        with self.assertRaises(drive.Fail):
            drive.Instance.wait_library(self.Fake([self.busy]), 0)




class FakeQueue:
    """A queue that follows ncspot's shuffle rules, driven by the scenario's commands."""

    def __init__(self, follow_order=True, reshuffle=True):
        self.len = 0
        self.current = None
        self.shuffle = False
        self.order = None
        self.error = None
        self.follow_order = follow_order
        self.reshuffle = reshuffle
        self.sent = []
        self.seed = 0

    def new_order(self):
        self.seed += 1 if self.reshuffle else 0
        rest = [i for i in range(self.len) if i != self.current]
        k = (self.seed * 7) % max(len(rest), 1)
        rest = rest[k:][::-1] + rest[:k]
        self.order = ([] if self.current is None else [self.current]) + rest

    def wait_library(self, timeout):
        return self.dump()

    def send(self, line):
        self.sent.append(line)
        w = line.split()
        if w[0] == "harness":
            w = w[1:]
        num = [int(x) for x in w[1:] if x.isdigit()]
        if w[0] == "shuffle":
            self.shuffle = w[1] == "on"
            if self.shuffle:
                self.new_order()
            else:
                self.order = None
        elif w[0] == "queue-liked":
            self.len, self.current = num[0], None
            self.order = [] if self.shuffle else None
        elif w[0] == "queue-play":
            self.current = num[0]
            if self.shuffle:
                self.new_order()
        elif w[0] in ("next", "previous"):
            step = 1 if w[0] == "next" else -1
            if self.order is not None and self.follow_order:
                self.current = self.order[self.order.index(self.current) + step]
            else:
                self.current += step
        elif w[0] == "queue-remove":
            self.len -= 1
            self.current = num[0] if num[0] < self.len else None
            if self.shuffle:
                self.new_order()
        elif w[0] == "queue-move":
            src, dst = num

            def remap(v):
                if v == src:
                    return dst
                if src < dst and src < v <= dst:
                    return v - 1
                if src > dst and dst <= v < src:
                    return v + 1
                return v

            self.current = remap(self.current)
            if self.order is not None:
                self.order = [remap(v) for v in self.order]

    def dump(self):
        return {
            "error": self.error,
            "player": {"status": "playing"},
            "queue": {
                "len": self.len,
                "distinct": self.len,
                "current": self.current,
                "shuffle": self.shuffle,
                "order": self.order,
            },
        }


class ShuffleScenarioTest(unittest.TestCase):
    @staticmethod
    def run_with(**kwargs):
        inst = FakeQueue(**kwargs)
        args = type("Args", (), {"settle_timeout": 0.0})()
        drive.sc_shuffle(inst, args)
        return inst.sent

    def test_a_queue_that_follows_the_rules_passes(self):
        sent = self.run_with()
        self.assertEqual(sent[2], f"harness queue-liked {drive.SHUFFLE_SONGS}")
        self.assertEqual(sent.count("next"), drive.SHUFFLE_STEPS + 1)
        self.assertEqual(sent[-1], "stop")

    def test_next_down_the_list_while_shuffled_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(follow_order=False)

    def test_the_same_order_from_every_shuffle_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(reshuffle=False)

    def test_a_harness_error_fails_with_its_text(self):
        inst = FakeQueue()
        inst.error = "harness queue-liked: 5 playable liked songs, need 30"
        args = type("Args", (), {"settle_timeout": 0.0})()
        with self.assertRaisesRegex(drive.Fail, "need 30"):
            drive.sc_shuffle(inst, args)

    def test_order_problem_names_each_broken_shape(self):
        ok = {"len": 3, "current": 1, "shuffle": True, "order": [1, 2, 0]}
        self.assertIsNone(drive.order_problem(ok))
        self.assertIsNone(drive.order_problem({**ok, "current": None}))
        for broken in (
            {**ok, "shuffle": False},
            {**ok, "order": None},
            {**ok, "order": [1, 2]},
            {**ok, "order": [1, 1, 0]},
            {**ok, "order": [0, 1, 2]},
        ):
            self.assertIsNotNone(drive.order_problem(broken), broken)


class SearchScenarioTest(unittest.TestCase):
    NAMES = drive.SEARCH_TABS

    @classmethod
    def d(cls, base=False, rows=None, tracks=20, internal_ok=3, fallback=0, web=0, title="Search", latched=False, tab="Tracks", throttled=None, top=False, top_rows=5, top_at=0):
        rows = rows or {}
        tabs = [{"name": n, "rows": rows.get(n, tracks if n == "Tracks" else 5)} for n in cls.NAMES]
        if top:
            tabs.insert(top_at, {"name": "Top", "rows": top_rows})
        return {
            "view": "search",
            "state": None,
            "title": title,
            "tab": tab,
            "tabs": tabs,
            "throttled": {} if base else (throttled or {}),
            "areas": {
                "search": {"internal_ok": 0 if base else internal_ok, "fallback": 0 if base else fallback, "latched": latched},
                "metadata": {"internal_ok": 0, "fallback": 0, "latched": False},
            },
            "web": {"shared": 0, "personal": 0 if base else web},
        }

    def run_with(self, func=None, grown=40, paged=None, selected="Episodes", episodes=5, last=None, first_tab=None, moved_tab="Tracks", **kw):
        """Dumps in order: after the search, after moving to Tracks, after paging Tracks, after
        selecting the last tab, after paging Episodes. `paged` and `last` override the counters
        of the later dumps. The Top tab is present (and selected first) except for the area-off
        scenario; pass `top` to override."""
        kw.setdefault("top", func is not drive.sc_search_area_off)
        if first_tab is None:
            first_tab = "Top" if kw["top"] else "Tracks"
        base = self.d(base=True)
        first = self.d(**kw, tab=first_tab)
        moved = self.d(**kw, tab=moved_tab)
        paged_kw = {**kw, "tracks": grown, **(paged or {})}
        second = self.d(**paged_kw)
        third = self.d(**paged_kw, tab=selected)
        last_kw = {**paged_kw, "rows": {"Episodes": episodes}, **(last or {})}
        fourth = self.d(**last_kw, tab=selected)
        settled = [first, moved, second, third, fourth]
        sent = []

        class Inst:
            base_dump = None

            def send(self, cmd):
                sent.append(cmd)

            def wait_library(self, timeout, blocked_on=()):
                return base

            def wait_settled(self, timeout):
                return settled.pop(0) if settled else fourth

        class Args:
            settle_timeout = 1

        (func or drive.sc_search)(Inst(), Args())
        return sent

    def test_a_filled_search_passes(self):
        sent = self.run_with()
        self.assertEqual(
            sent,
            [
                f"search {drive.SEARCH_TERM}",
                "move right",
                "move bottom",
                "move rightmost",
                "move bottom",
            ],
        )

    def test_a_top_tab_first_and_selected_passes(self):
        self.run_with()

    def test_a_missing_top_tab_fails_with_top(self):
        with self.assertRaises(drive.Fail):
            self.run_with(top=False, first_tab="Tracks")

    def test_a_top_tab_that_is_not_first_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(top_at=1)

    def test_a_top_tab_that_is_not_selected_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(first_tab="Tracks")

    def test_an_empty_top_tab_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(top_rows=0)

    def test_a_search_that_stays_on_top_after_move_right_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(moved_tab="Top")

    def test_area_off_with_a_top_tab_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_search_area_off, internal_ok=0, web=6, top=True, first_tab="Top")

    def test_a_web_call_after_paging_tracks_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(paged={"web": 1})

    def test_an_episodes_page_of_dropped_rows_passes(self):
        self.run_with(episodes=5)

    def test_an_episodes_tab_that_shrinks_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(episodes=4)

    def test_an_episodes_tab_that_is_not_selected_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(selected="Tracks")

    def test_a_web_call_after_paging_episodes_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(last={"web": 1})

    def test_a_fallback_after_paging_episodes_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(last={"fallback": 1})

    def test_a_search_latch_after_paging_episodes_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(last={"latched": True})

    def test_an_empty_tab_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(rows={"Episodes": 0})

    def test_a_fallback_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(fallback=1)

    def test_a_web_call_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(web=1)

    def test_the_term_in_the_title_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(title=f"Search: {drive.SEARCH_TERM}")

    def test_a_tracks_tab_that_does_not_grow_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_with(grown=20)

    def test_area_off_passes_without_internal_calls(self):
        self.run_with(drive.sc_search_area_off, internal_ok=0, web=6)

    def test_area_off_fails_when_internal_ok_grew(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_search_area_off, internal_ok=1, web=6)

    def test_area_off_fails_with_too_few_web_calls(self):
        with self.assertRaises(drive.Fail):
            self.run_with(drive.sc_search_area_off, internal_ok=0, web=5)

    def test_area_off_with_a_rate_limited_web_client_is_blocked(self):
        for client in ("shared", "personal"):
            with self.assertRaises(drive.Blocked):
                self.run_with(
                    drive.sc_search_area_off,
                    internal_ok=0,
                    web=3,
                    rows={"Playlists": 0},
                    throttled={client: True},
                )

    def test_a_rate_limited_web_client_does_not_block_the_internal_search(self):
        self.run_with(throttled={"shared": True})

    def test_a_rate_limited_internal_client_blocks_the_search(self):
        with self.assertRaises(drive.Blocked):
            self.run_with(throttled={"internal": True})


class RadioScenarioTest(unittest.TestCase):
    """The radio scenarios against fake dumps: no ncspot, no login."""

    @staticmethod
    def d(view="radio", state="playlist", title="Chill Mix", tab=None, rows=30, rec=0, plays=0, web=0, latched=False, throttled=None, fallback=0):
        # The shape a live run dumps for a radio view: no tab bar, so `tab` is null and the
        # one tab is unnamed.
        return {
            "view": view,
            "state": state,
            "title": title,
            "tab": tab,
            "tabs": [{"name": "", "rows": rows, "busy": False}],
            "throttled": throttled or {},
            "areas": {
                "recommendations": {"internal_ok": rec, "fallback": fallback, "latched": latched},
                "playlists": {"internal_ok": plays, "fallback": 0, "latched": False},
            },
            "web": {"shared": 0, "personal": web},
        }

    def fake(self, dumps, log):
        """An instance that answers wait_settled and wait_radio from `dumps`, in order."""
        base = self.d(view="search", state=None, title="Search", rec=0, plays=0)

        class Inst:
            base_dump = None

            def send(self, cmd):
                log.append(cmd)

            def wait_settled(self, timeout):
                return base_for(cmd_log=log)

            def wait_radio(self, timeout, blocked_on=()):
                log.append(("wait_radio", tuple(blocked_on)))
                return dumps.pop(0)

        def base_for(cmd_log):
            # The search view, on the tab the last `move right` count reached.
            return dict(base, tab=tabs[min(cmd_log.count("move right"), len(tabs) - 1)], tabs=[{"name": t, "rows": 5, "busy": False} for t in tabs], in_flight=0, pending_writes=0, quiet_ms=900)

        tabs = ["Top", "Tracks", "Albums", "Artists", "Playlists", "Shows", "Episodes"]
        return Inst()

    class Args:
        settle_timeout = 1

    def run_radio(self, first, second=None, searched=None):
        log = []
        pauses = []
        dumps = [first] + ([second] if second else [])
        search = self.d(view="search", state=None, title="Search", tab="Top")
        orig = (drive._search, drive.pause)
        drive._search = lambda inst, args, **kw: search
        drive.pause = lambda s: (pauses.append(s), log.append("pause"))
        try:
            drive.sc_radio(self.fake(dumps, log), self.Args())
        finally:
            drive._search, drive.pause = orig
        return log, pauses

    def good_track(self, **kw):
        kw = {"rec": 1, "plays": 2, **kw}
        return self.d(**kw)

    def good_playlist(self, **kw):
        return self.d(state="tracks", title='Similar to Tracks in "X"', rec=1, **kw)

    def test_the_explicit_only_scenarios_are_in_neither_default_list(self):
        self.assertEqual(
            drive.EXPLICIT_ONLY,
            {
                "radio",
                "radio_area_off",
                "browse",
                "browse_area_off",
                "related",
                "pitch",
                "spectrum",
            },
        )
        for play in (False, True):
            names = drive.default_names(play)
            for name in drive.EXPLICIT_ONLY:
                self.assertIn(name, drive.SCENARIOS)
                self.assertNotIn(name, names)
        self.assertIn("search", drive.default_names(False))
        self.assertIn("play", drive.default_names(True))

    def test_the_radio_config_leaves_the_area_on_and_the_area_off_one_turns_it_off(self):
        self.assertEqual(drive.SCENARIOS["radio"][0], {})
        self.assertEqual(
            drive.SCENARIOS["radio_area_off"][0], {"internal_api_areas": {"recommendations": False}}
        )

    def test_the_two_actions_run_in_order_with_a_pause_of_at_least_eight_seconds(self):
        log, pauses = self.run_radio(self.good_track(), self.good_playlist())
        sends = [c for c in log if isinstance(c, str)]
        self.assertEqual(sends.count("similar selected"), 2)
        self.assertEqual(pauses, [drive.RADIO_PAUSE])
        self.assertGreaterEqual(drive.RADIO_PAUSE, 8.0)
        first, second = [i for i, c in enumerate(sends) if c == "similar selected"]
        self.assertLess(first, sends.index("pause"))
        self.assertLess(sends.index("pause"), second)
        self.assertIn("back", sends[first:second])

    def test_a_radio_that_waits_for_the_internal_client_only(self):
        log, _ = self.run_radio(self.good_track(), self.good_playlist())
        self.assertIn(("wait_radio", ("internal",)), log)

    def test_a_track_radio_that_is_a_station_or_empty_fails(self):
        for state in ("tracks", "empty", "loading"):
            with self.assertRaises(drive.Fail):
                self.run_radio(self.good_track(state=state))

    def test_a_track_radio_with_a_similar_to_title_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_radio(self.good_track(title='Similar to "A - B"'))

    def test_a_track_radio_with_no_rows_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_radio(self.good_track(rows=0))

    def test_a_track_radio_with_wrong_counts_fails(self):
        for kw in ({"rec": 0}, {"rec": 2}, {"plays": 0}, {"web": 1}, {"fallback": 1}, {"latched": True}):
            with self.assertRaises(drive.Fail, msg=str(kw)):
                self.run_radio(self.good_track(**kw))

    def test_a_rate_limited_internal_client_is_blocked(self):
        with self.assertRaises(drive.Blocked):
            self.run_radio(self.good_track(throttled={"internal": True}))

    def test_a_playlist_radio_that_is_not_tracks_fails(self):
        for state in ("playlist", "empty"):
            with self.assertRaises(drive.Fail):
                self.run_radio(self.good_track(), self.d(state=state, title='Similar to "X"', rec=1))

    def test_a_playlist_radio_without_a_similar_to_title_fails(self):
        with self.assertRaises(drive.Fail):
            self.run_radio(self.good_track(), self.d(state="tracks", title="Chill Mix", rec=1))

    def test_a_playlist_radio_with_wrong_counts_fails(self):
        for kw in ({"rec": 0}, {"rec": 2}, {"web": 1}, {"fallback": 1}):
            second = self.d(state="tracks", title='Similar to "X"', **{"rec": 1, **kw})
            with self.assertRaises(drive.Fail, msg=str(kw)):
                self.run_radio(self.good_track(), second)

    def run_off(self, dump):
        log = []
        orig = drive._search
        drive._search = lambda inst, args, **kw: self.d(view="search", state=None, title="Search", tab="Top")
        try:
            drive.sc_radio_area_off(self.fake([dump], log), self.Args())
        finally:
            drive._search = orig
        return log

    def web_dump(self, **kw):
        return self.d(state="tracks", title='Similar to "A - B"', web=2, **kw)

    def test_area_off_passes_on_the_web_path(self):
        log = self.run_off(self.web_dump())
        self.assertEqual([c for c in log if isinstance(c, str)].count("similar selected"), 1)
        self.assertIn(("wait_radio", ("shared", "personal")), log)

    def test_area_off_fails_on_an_internal_call_no_web_call_or_a_wrong_title(self):
        for dump in (
            self.web_dump(rec=1),
            self.d(state="tracks", title='Similar to "A - B"', web=0),
            self.d(state="tracks", title="Chill Mix", web=2),
            self.d(state="playlist", title='Similar to "A - B"', web=2),
        ):
            with self.assertRaises(drive.Fail):
                self.run_off(dump)

    def test_area_off_is_blocked_on_an_empty_view_or_a_rate_limited_web_client(self):
        for dump in (
            self.d(state="empty", title="Radio", web=1),
            self.web_dump(throttled={"shared": True}),
            self.web_dump(throttled={"personal": True}),
        ):
            with self.assertRaises(drive.Blocked):
                self.run_off(dump)

    def test_radio_left_loading_needs_the_radio_view_past_loading(self):
        self.assertFalse(drive.radio_left_loading(self.d(state="loading")))
        self.assertFalse(drive.radio_left_loading(self.d(view="search", state=None)))
        for state in ("playlist", "tracks", "empty"):
            self.assertTrue(drive.radio_left_loading(self.d(state=state)))

    def test_lazy_state_reads_the_dump_or_the_named_tab(self):
        d = {"state": "list", "tabs": [{"name": "A", "state": "loading"}, {"name": "B"}]}
        self.assertEqual(drive.lazy_state(d), "list")
        self.assertEqual(drive.lazy_state(d, "A"), "loading")
        self.assertIsNone(drive.lazy_state(d, "B"))
        self.assertIsNone(drive.lazy_state(d, "C"))
        self.assertIsNone(drive.lazy_state({"tabs": []}))

    def test_left_loading_is_true_for_list_empty_and_failed(self):
        for state in ("list", "empty", "failed"):
            self.assertTrue(drive.left_loading(state))
        for state in ("loading", None, "tracks"):
            self.assertFalse(drive.left_loading(state))

    def test_the_new_scenarios_are_explicit_only(self):
        for name in ("browse", "browse_area_off", "related"):
            self.assertIn(name, drive.SCENARIOS)
            self.assertIn(name, drive.EXPLICIT_ONLY)
        self.assertEqual(
            drive.SCENARIOS["browse_area_off"][0], {"internal_api_areas": {"browse": False}}
        )

    def test_wait_radio_returns_past_loading_and_ends_at_its_timeout(self):
        loading = dict(self.d(state="loading"), in_flight=0, pending_writes=0, quiet_ms=900)
        ready = dict(self.d(state="tracks"), in_flight=0, pending_writes=0, quiet_ms=900)

        class Fake:
            def __init__(self, answers):
                self.answers = list(answers)

            def dump(self):
                return self.answers.pop(0) if len(self.answers) > 1 else self.answers[0]

        self.assertIs(drive.Instance.wait_radio(Fake([loading, loading, ready]), 5), ready)
        with self.assertRaises(drive.Fail):
            drive.Instance.wait_radio(Fake([loading]), 0)
        limited = dict(loading, throttled={"internal": True})
        with self.assertRaises(drive.Blocked):
            drive.Instance.wait_radio(Fake([limited]), 0, blocked_on=["internal"])


if __name__ == "__main__":
    unittest.main()

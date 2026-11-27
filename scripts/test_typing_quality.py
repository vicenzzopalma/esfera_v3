"""Verifica a migração e a guarda com SQLite local, sem compilação ou aparelho."""
from pathlib import Path
import re
import sqlite3
import unittest


ROOT = Path(__file__).resolve().parents[1]
RUST = ROOT / "src-tauri/src"
AGENT = ROOT / "src-agent/app/src/main/kotlin/com/esfera/agent/typing"
SCHEMA = (RUST / "typing_quality.sql").read_text(encoding="utf-8")
THRESHOLD = (RUST / "typing_quality_threshold.sql").read_text(encoding="utf-8")
IMPLEMENTATION = (RUST / "typing_quality.rs").read_text(encoding="utf-8")


def sql_at(prefix):
    return re.search(f'"({re.escape(prefix)}[^"]+)"', IMPLEMENTATION).group(1)


class TypingQualityTest(unittest.TestCase):
    def setUp(self):
        self.db = sqlite3.connect(":memory:")
        self.addCleanup(self.db.close)
        self.db.execute("CREATE TABLE ESF_Device (AdbDeviceId TEXT PRIMARY KEY)")
        self.db.execute("INSERT INTO ESF_Device VALUES ('registro-existente')")
        for _ in range(2):
            self.db.executescript(SCHEMA)
        self.db.execute("INSERT INTO ESF_TypingHealth (DeviceKey) VALUES ('a'), ('b')")

    def finish(self, number, outcome="OK", stage="compose", device="a", touches=15, invalidations=0):
        return self.db.execute(sql_at("INSERT INTO ESF_TypingEvent\n"),
                               (device, str(number), stage, outcome, "com.google.android.inputmethod.latin",
                                None, 10, touches, 2, 1, invalidations)).rowcount

    def reason(self, stage="compose", device="a"):
        return self.db.execute(THRESHOLD, (device, stage)).fetchone()[0]

    def test_migration_keeps_existing_device_and_finish_is_idempotent(self):
        self.assertEqual(self.db.execute("SELECT * FROM ESF_Device").fetchone(), ("registro-existente",))
        self.db.execute(sql_at("INSERT INTO ESF_TypingEvent (DeviceKey"), ("a", "1", "compose"))
        self.assertEqual(self.finish(1, "FAIL"), 1)
        self.assertEqual(self.finish(1, "OK"), 0)
        self.assertEqual(self.db.execute(
            "SELECT Outcome, Graphemes, Touches, Corrections, Fallbacks FROM ESF_TypingEvent"
        ).fetchone(), ("FAIL", 10, 15, 2, 1))

    def test_fail_streak_survives_search_and_is_isolated_per_device(self):
        self.finish(1, "FAIL")
        self.finish(2, stage="search")
        self.finish(3, "FAIL")
        self.assertIn("duas falhas", self.reason())
        self.assertIsNone(self.reason("search"))
        self.assertIsNone(self.reason(device="b"))
        self.finish(4)
        self.assertIsNone(self.reason())

    def test_ratio_requires_five_compositions_and_is_strictly_above_threshold(self):
        for n in range(4):
            self.finish(n, touches=16)
        self.assertIsNone(self.reason())
        self.finish(4, touches=11)
        self.assertIsNone(self.reason())
        self.finish(5, touches=17)
        self.assertIn("1,5", self.reason())

    def test_only_recent_invalidations_count(self):
        self.finish(1, invalidations=1)
        self.finish(2, stage="search", invalidations=1)
        self.finish(3, "FAIL", stage="calibrate", invalidations=1)
        self.assertIn("dez minutos", self.reason("calibrate"))
        self.db.execute("UPDATE ESF_TypingEvent SET RecordedAt = 0 WHERE OperationId = '1'")
        self.assertIsNone(self.reason("calibrate"))

    def test_calibration_clears_instability_without_erasing_capability_or_history(self):
        self.finish(1, "FAIL")
        self.finish(2, "FAIL")
        self.db.execute("UPDATE ESF_TypingHealth SET Instability = 'falhas' WHERE DeviceKey = 'a'")
        statement = sql_at("INSERT INTO ESF_TypingHealth (DeviceKey, CapabilityIssue)")
        self.assertEqual(self.db.execute(statement, ("a", "permissão ausente")).rowcount, 1)
        self.assertEqual(self.db.execute(statement, ("a", "permissão ausente")).rowcount, 0)
        self.db.execute(sql_at("UPDATE ESF_TypingHealth SET Instability = NULL"), ("a",))
        self.assertEqual(self.db.execute(
            "SELECT Instability, CapabilityIssue FROM ESF_TypingHealth WHERE DeviceKey = 'a'"
        ).fetchone(), (None, "permissão ausente"))
        self.assertEqual(self.db.execute("SELECT COUNT(*) FROM ESF_TypingEvent").fetchone(), (2,))
        self.finish(3, "FAIL")
        self.assertIsNone(self.reason())

    def test_gboard_digit_is_guarded_before_touch_and_read_back_after(self):
        agent = (AGENT / "NativeKeyboardTyper.kt").read_text(encoding="utf-8")
        digit_branch = agent.split("if (cal.family == KeyboardFamily.GBOARD && ch in", 1)[1]
        digit_branch = digit_branch.split("if (ch == '\\n')", 1)[0]
        self.assertIn("return \"camada numerica ou digito nao confirmado", digit_branch)
        self.assertNotIn("insertPointFallback", digit_branch)
        helper = agent.split("private fun typeVerifiedGboardDigit", 1)[1].split("private fun typeStandardChar", 1)[0]
        self.assertLess(helper.index("if (layer != KeyboardLayer.SYMBOLS_1) return null"),
                        helper.index("touchPointJittered(key)"))
        self.assertLess(helper.index("touchPointJittered(key)"), helper.index("awaitFieldEquals(targetId, before + digit)"))

    def test_host_persists_typing_before_send_and_uses_guard_in_all_dispatch_paths(self):
        host = (RUST / "adb_manager.rs").read_text(encoding="utf-8")
        fill = host.split("fn wa_fill_and_send(", 1)[1].split("fn confirm_sent(", 1)[0]
        self.assertLess(fill.index('type_text_observed(serial, text, true, empty, typing, "compose")?'),
                        fill.index("soft_tap(serial, button.cx, button.cy)"))
        wait = host.split("fn wait_agent_typing(", 1)[1].split("pub fn type_text_human_hpc", 1)[0]
        self.assertIn('persist_typing(typing, id, stage, "OK", details)?', wait)
        dispatcher = (RUST / "dispatcher.rs").read_text(encoding="utf-8")
        self.assertEqual(dispatcher.count("AdbManager::send_guarded_whatsapp_parts("), 4)
        self.assertNotIn("AdbManager::ensure_native_keyboard_restored(", dispatcher)


if __name__ == "__main__":
    unittest.main()

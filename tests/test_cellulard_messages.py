#!/usr/bin/env python3
"""People-facing service text: English, coded, and translated by both panels."""
import json
from pathlib import Path
import re
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480"))
import cellulard as h  # noqa: E402

HERE = Path(__file__).resolve().parent
CATALOGS = [HERE / "catalog"]


class MessageTest(unittest.TestCase):
    def test_messages_are_english(self):
        for code, text in h.MESSAGES.items():
            self.assertTrue(text.isascii(), code)

    def test_every_code_is_in_every_catalog(self):
        for directory in CATALOGS:
            for path in directory.glob("*.json"):
                catalog = json.loads(path.read_text())
                for code, text in h.MESSAGES.items():
                    if code == "unexpected":
                        continue
                    keys = {f"busy.{code}", f"error.{code}"} & set(catalog)
                    self.assertEqual(len(keys), 1, f"{path}: {code}")
                    value = catalog[keys.pop()]
                    for placeholder in re.findall(r"%\d", text):
                        self.assertIn(placeholder, value, f"{path}: {code}")

    def test_english_catalog_matches_service_text(self):
        for directory in CATALOGS:
            catalog = json.loads((directory / "en.json").read_text())
            for code, text in h.MESSAGES.items():
                if code != "unexpected":
                    self.assertIn(text, (catalog.get(f"busy.{code}"), catalog.get(f"error.{code}")))

    def test_set_publishes_code_and_parameters(self):
        s = h.Service.__new__(h.Service)
        s.state = {}
        with patch.object(h.Service, "publish"):
            s.set(error=h.Message("prepare_failed_retry", 3, 60), busy="")
        self.assertEqual(s.state["error"], "Modem preparation failed (exit 3); retrying in 60 s")
        self.assertEqual((s.state["error_code"], s.state["error_arg"]), ("prepare_failed_retry", ["3", "60"]))
        self.assertEqual((s.state["busy"], s.state["busy_code"]), ("", ""))

    def test_describe_keeps_code_through_exceptions(self):
        exc = RuntimeError(h.Message("no_modem"))
        self.assertEqual(h.describe(exc).code, "no_modem")
        self.assertEqual(h.describe(OSError("boom")).code, "unexpected")

    def test_public_docs_are_english(self):
        for path in HERE.parent.glob("*.md"):
            self.assertIsNone(re.search(r"[\u011f\u011e\u0130\u0131\u015f\u015e]", path.read_text()))


if __name__ == "__main__":
    unittest.main()

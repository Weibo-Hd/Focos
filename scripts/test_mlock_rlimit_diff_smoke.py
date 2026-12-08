import unittest

from mlock_rlimit_diff_smoke import DONE, EXPECTED, FAILED, parse_cases, validate_runs


def transcript(cases=EXPECTED):
    return "\n".join([*(f"CASE {name} = {value}" for name, value in cases.items()), DONE])


class ParseCasesTests(unittest.TestCase):
    def test_complete_transcript_preserves_order_and_values(self):
        log = "OpenSBI\n" + transcript() + "\nFocOS init exit=0\n"
        self.assertEqual(list(parse_cases(log.replace("\n", "\r\n")).items()),
                         list(EXPECTED.items()))

    def test_incomplete_unknown_reordered_duplicate_and_late_cases(self):
        first, second, *rest = transcript().splitlines()
        for lines in (
            [second, *rest],
            [first, second, "CASE unknown = 0", *rest],
            [second, first, *rest],
            [first, first, second, *rest],
            [first, second, *rest, first],
            [first, second, *rest[:-1]],
            [first, second, *rest, DONE],
        ):
            with self.subTest(lines=lines[:3]), self.assertRaises(ValueError):
                parse_cases("\n".join(lines))

    def test_malformed_integer_spacing_and_markers(self):
        _, *rest = transcript().splitlines()
        for value in ("+0", "-0", "00", "0.0", "０", " 0", "0 "):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, "malformed"):
                parse_cases("\n".join([f"CASE vmlck_initial_zero = {value}", *rest]))
        for log in (
            transcript() + "\n" + FAILED,
            transcript().replace(DONE, DONE + " extra"),
            transcript().replace("CASE vmlck", " CASE vmlck"),
            transcript().replace("CASE vmlck", "CASE\tvmlck"),
        ):
            with self.subTest(log=log[:60]), self.assertRaises(ValueError):
                parse_cases(log)


class ValidateRunsTests(unittest.TestCase):
    def report(self, **runs):
        return {"runs": runs, "differences_linux_vs_focos": None}

    def test_matching_reference_and_expected(self):
        report = self.report(focos={"cases": EXPECTED}, linux={"cases": EXPECTED})
        validate_runs(report, True)
        self.assertEqual(report["differences_linux_vs_focos"], {})

    def test_matching_wrong_values_fail(self):
        wrong = {**EXPECTED, "vmlck_initial_zero": 4}
        report = self.report(focos={"cases": wrong}, linux={"cases": wrong})
        with self.assertRaisesRegex(ValueError, "expected contract"):
            validate_runs(report, True)
        self.assertEqual(report["differences_linux_vs_focos"], {})
        self.assertEqual(report["runs"]["focos"]["differences_from_expected"],
                         {"vmlck_initial_zero": {"expected": 0, "actual": 4}})

    def test_different_values_are_reported(self):
        wrong = {**EXPECTED, "vmlck_initial_zero": 4}
        report = self.report(focos={"cases": wrong}, linux={"cases": EXPECTED})
        with self.assertRaises(ValueError):
            validate_runs(report, True)
        self.assertEqual(report["differences_linux_vs_focos"],
                         {"vmlck_initial_zero": {"expected": 0, "actual": 4}})

    def test_focos_only_does_not_claim_a_differential(self):
        report = self.report(focos={"cases": EXPECTED})
        validate_runs(report, False)
        self.assertIsNone(report["differences_linux_vs_focos"])

    def test_missing_reference_and_disk_errors_fail(self):
        for report in (
            self.report(focos={"cases": EXPECTED}),
            self.report(focos={"cases": EXPECTED, "errors": ["e2fsck failed"]},
                        linux={"cases": EXPECTED}),
            self.report(focos={"cases": EXPECTED}, linux={"errors": ["missing DONE"]}),
        ):
            with self.assertRaisesRegex(ValueError, "validation failed"):
                validate_runs(report, True)


if __name__ == "__main__":
    unittest.main()

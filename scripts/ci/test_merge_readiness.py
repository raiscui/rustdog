import importlib
import io
import json
import unittest
from contextlib import redirect_stdout
from unittest.mock import patch


gate = importlib.import_module("merge-readiness")
REPO = "raiscui/rustdog"
PR = 251
HEAD = "a" * 40
OLD_HEAD = "b" * 40
PR_PATH = f"repos/{REPO}/pulls/{PR}"
RUNS_PATH = f"repos/{REPO}/commits/{HEAD}/check-runs?per_page=100&filter=all"
CHECK_NAMES = (
    "build (ubuntu-latest)",
    "build (macos-latest)",
    "build (windows-latest)",
    "test (ubuntu-latest)",
    "test (macos-latest)",
    "test (windows-latest)",
    "knowledge carriers",
)


def pr_response(head=HEAD, base="main", repo=REPO, number=PR):
    return {"number": number, "head": {"sha": head}, "base": {"ref": base, "repo": {"full_name": repo}}}


def successful_runs(head=HEAD):
    return [
        {
            "id": check_id,
            "name": name,
            "head_sha": head,
            "app": {"slug": "github-actions"},
            "status": "completed",
            "conclusion": "success",
        }
        for check_id, name in enumerate(CHECK_NAMES, 1)
    ]


def page(runs, total=None):
    return {"total_count": len(runs) if total is None else total, "check_runs": runs}


class MergeReadinessTests(unittest.TestCase):
    def invoke(self, responses, head=HEAD, repo=REPO):
        stdout = io.StringIO()
        with patch.object(gate, "github_api", side_effect=responses) as api:
            with redirect_stdout(stdout):
                rc = gate.main([repo, str(PR), head])
        return rc, json.loads(stdout.getvalue()), api.call_args_list

    def read_runs(self, runs):
        return self.invoke([pr_response(), [page(runs)], pr_response()])[:2]

    def test_current_head_all_seven_pass(self):
        rc, result, calls = self.invoke(
            [pr_response(), [page(successful_runs())], pr_response()]
        )
        self.assertEqual((rc, result["verdict"]), (0, "green"))
        self.assertEqual(result["current_head_sha"], HEAD)
        self.assertEqual([check["name"] for check in result["checks"]], list(CHECK_NAMES))
        self.assertEqual(
            [(call.args, call.kwargs) for call in calls],
            [((PR_PATH,), {}), ((RUNS_PATH,), {"paginate": True}), ((PR_PATH,), {})],
        )

    def test_failed_check(self):
        runs = successful_runs()
        runs[3]["conclusion"] = "failure"
        rc, result = self.read_runs(runs)
        self.assertEqual((rc, result["verdict"]), (1, "failed"))
        self.assertEqual(result["checks"][3]["conclusion"], "failure")

    def test_pending_check(self):
        runs = successful_runs()
        for status in ("queued", "pending", "in_progress"):
            with self.subTest(status=status):
                runs[-1].update(status=status, conclusion=None)
                rc, result = self.read_runs(runs)
                self.assertEqual((rc, result["verdict"]), (1, "running"))
                self.assertEqual(result["checks"][-1]["status"], status)

    def test_missing_required_check(self):
        runs = successful_runs()[:-1]
        rc, result = self.read_runs(runs)
        self.assertEqual((rc, result["verdict"]), (1, "no_pass"))
        self.assertEqual(result["checks"][-1]["status"], "missing")

    def test_zero_check_runs(self):
        rc, result = self.read_runs([])
        self.assertEqual((rc, result["verdict"]), (1, "no_pass"))
        self.assertEqual([check["status"] for check in result["checks"]], ["missing"] * 7)

    def test_old_head_passes_but_current_head_changed(self):
        rc, result, calls = self.invoke(
            [pr_response(), [page(successful_runs(OLD_HEAD))]], head=OLD_HEAD
        )
        self.assertEqual((rc, result["verdict"]), (1, "no_pass"))
        self.assertEqual(result["current_head_sha"], HEAD)
        self.assertEqual(result["reason"], "head_mismatch")
        self.assertEqual(len(calls), 1)

    def test_pr_head_moves_during_check_run_read(self):
        rc, result, _ = self.invoke(
            [pr_response(), [page(successful_runs())], pr_response(OLD_HEAD)]
        )
        self.assertEqual((rc, result["verdict"]), (1, "no_pass"))
        self.assertEqual(result["current_head_sha"], OLD_HEAD)
        self.assertEqual(result["reason"], "head_mismatch")

    def test_stacked_pr_does_not_pass_main_gate(self):
        rc, result, calls = self.invoke([pr_response(base="feature")])
        self.assertEqual((rc, result["verdict"]), (1, "no_pass"))
        self.assertEqual(result["reason"], "base_mismatch")
        self.assertEqual(len(calls), 1)

    def test_wrong_repo_is_rejected_before_reading(self):
        rc, result, calls = self.invoke([], repo="raiscui/other")
        self.assertEqual((rc, result["verdict"]), (1, "no_pass"))
        self.assertEqual(result["reason"], "repo_mismatch")
        self.assertEqual(calls, [])

    def test_wrong_pr_object_cannot_supply_evidence(self):
        for pr in (pr_response(repo="raiscui/other"), pr_response(number=PR - 1)):
            with self.subTest(pr=pr):
                rc, result, calls = self.invoke([pr])
                self.assertEqual((rc, result["verdict"]), (1, "no_pass"))
                self.assertEqual(result["reason"], "github_read_error")
                self.assertEqual(len(calls), 1)

    def test_wrong_head_and_app_cannot_fill_required_check(self):
        runs = successful_runs()
        wrong_app = {**runs[-1], "id": 8, "app": {"slug": "other-app"}}
        runs[-1]["head_sha"] = OLD_HEAD
        rc, result = self.read_runs([*runs, wrong_app])
        self.assertEqual((rc, result["verdict"]), (1, "no_pass"))
        self.assertEqual(result["checks"][-1]["status"], "missing")

    def test_rerun_uses_newest_completed_check_across_pages(self):
        runs = successful_runs()
        runs[3]["conclusion"] = "failure"
        newer = {**runs[3], "id": 8, "conclusion": "success"}
        pages = [page([newer], 8), page(runs, 8)]
        rc, result, _ = self.invoke([pr_response(), pages, pr_response()])
        self.assertEqual((rc, result["verdict"]), (0, "green"))
        self.assertEqual(result["checks"][3]["id"], 8)

    def test_queued_duplicate_blocks_green(self):
        runs = successful_runs()
        for queued_id, success_id in ((7, 8), (8, 7)):
            with self.subTest(queued_id=queued_id):
                queued = {**runs[-1], "id": queued_id, "status": "queued", "conclusion": None}
                success = {**runs[-1], "id": success_id}
                rc, result = self.read_runs([queued, *runs[:-1], success])
                self.assertEqual((rc, result["verdict"]), (1, "running"))
                self.assertEqual(result["checks"][-1]["id"], queued_id)

    def test_skipped_and_cancelled_leave_no_pass_evidence(self):
        runs = successful_runs()
        for conclusion in ("skipped", "cancelled", "neutral"):
            with self.subTest(conclusion=conclusion):
                runs[5]["conclusion"] = conclusion
                rc, result = self.read_runs(runs)
                self.assertEqual((rc, result["verdict"]), (1, "no_pass"))
                self.assertEqual(result["checks"][5]["conclusion"], conclusion)

    def test_failed_build_with_skipped_test_reports_failure(self):
        runs = successful_runs()
        runs[2]["conclusion"] = "failure"
        runs[5]["conclusion"] = "skipped"
        rc, result = self.read_runs(runs)
        self.assertEqual((rc, result["verdict"]), (1, "failed"))
        self.assertEqual(result["checks"][5]["conclusion"], "skipped")

    def test_incomplete_check_run_response_is_not_green(self):
        rc, result, _ = self.invoke([pr_response(), [page(successful_runs(), 8)]])
        self.assertEqual((rc, result["verdict"]), (1, "no_pass"))
        self.assertEqual(result["reason"], "github_read_error")


if __name__ == "__main__":
    unittest.main()

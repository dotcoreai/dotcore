import copy
import importlib.util
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "dependabot_fix", Path(__file__).with_name("dependabot-fix.py")
)
fix = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fix)

HEAD = "a" * 40
BASE = "b" * 40
REF = "dependabot/npm_and_yarn/frontend/eslint-10"
REPOSITORY = {"id": fix.REPO_ID, "full_name": fix.REPO}
BOT = {"login": "dependabot[bot]", "id": 49699333}


class GuardTest(unittest.TestCase):
    def setUp(self):
        self.run_data = {
            "id": 200, "run_attempt": 2, "event": "pull_request", "status": "completed",
            "conclusion": "failure", "path": fix.CI, "head_branch": REF, "head_sha": HEAD,
            "actor": BOT, "repository": REPOSITORY, "head_repository": REPOSITORY,
            "pull_requests": [{
                "number": 7, "base": {"ref": "main", "repo": REPOSITORY},
                "head": {"sha": HEAD, "ref": REF, "repo": REPOSITORY},
            }],
        }
        self.event = {"workflow_run": copy.deepcopy(self.run_data)}
        self.pr = {
            "number": 7, "state": "open", "user": BOT, "labels": [],
            "base": {"ref": "main", "repo": REPOSITORY},
            "head": {"sha": HEAD, "ref": REF, "repo": REPOSITORY},
        }
        self.latest = [self.run_data]
        self.comments = []
        self.branches = []
        self.proposals = []
        self.commits = [{"sha": HEAD, "parents": [{"sha": BASE}]}]

    def api(self, endpoint, *, pages=False, **_):
        if endpoint.startswith("actions/runs/200"):
            return self.run_data
        if endpoint.startswith("actions/workflows/ci.yml/runs?"):
            return self.latest
        if endpoint == "pulls/7":
            return self.pr
        if endpoint == "pulls/7/commits?per_page=100":
            return self.commits
        if endpoint.startswith("pulls?"):
            return self.proposals
        if endpoint.startswith("git/matching-refs/"):
            return self.branches
        if endpoint == "issues/7/comments?per_page=100":
            return self.comments
        raise AssertionError(endpoint)

    def guard(self, mode="workflow_run"):
        inputs = {"ci_run_id": "200", "pr_number": "7", "attempt": "2"}
        with patch.object(fix, "api", side_effect=self.api):
            return fix.select(mode, self.event, inputs)

    def test_selects_exact_current_head(self):
        self.assertEqual(self.guard(), (7, 200, 2, HEAD, BASE))

    def test_rejects_rerunning_or_superseded_ci(self):
        for changes in ({"run_attempt": 3}, {"status": "in_progress"}, {"conclusion": "success"}):
            with self.subTest(changes=changes):
                original = self.run_data.copy()
                self.run_data.update(changes)
                with self.assertRaises(fix.Skip):
                    self.guard()
                self.run_data.update(original)
        self.latest.insert(0, {**self.run_data, "id": 201})
        with self.assertRaises(fix.Skip):
            self.guard()

    def test_rejects_non_current_or_non_dependabot_pull_request(self):
        for key, value in (
            ("state", "closed"), ("user", {"login": "someone"}),
            ("head", {**self.pr["head"], "sha": BASE}),
            ("head", {**self.pr["head"], "repo": {"id": 1}}),
            ("base", {**self.pr["base"], "ref": "release"}),
        ):
            with self.subTest(key=key, value=value), patch.dict(self.pr, {key: value}):
                with self.assertRaises(fix.Skip):
                    self.guard()

    def test_requires_second_attempt_and_exact_association(self):
        self.event["workflow_run"]["run_attempt"] = 1
        with self.assertRaises(fix.Skip):
            self.guard()
        self.event["workflow_run"]["run_attempt"] = 2
        self.event["workflow_run"]["pull_requests"] = []
        with self.assertRaises(fix.Skip):
            self.guard()

    def test_blocks_existing_proposal_and_blocks_only_matching_labeled_comment(self):
        self.proposals.append({"number": 8})
        with self.assertRaises(fix.Skip):
            self.guard()
        self.proposals.clear()
        branch = fix.branch_for(7, HEAD)
        self.branches.append({"ref": "refs/heads/" + branch})
        with self.assertRaisesRegex(ValueError, rf"{branch}.*Inspect.*rerun"):
            self.guard()
        self.branches.clear()
        self.pr["labels"] = [{"name": fix.LABEL}]
        self.comments.append({"user": {"login": fix.APP + "[bot]"}, "body": fix.marker(7, BASE)})
        self.assertEqual(self.guard(), (7, 200, 2, HEAD, BASE))
        self.comments[0]["body"] = fix.marker(7, HEAD)
        with self.assertRaises(fix.Skip):
            self.guard()
        self.pr["labels"] = []
        self.assertEqual(self.guard(), (7, 200, 2, HEAD, BASE))

    def test_replays_historical_head_only_when_in_the_pr(self):
        self.run_data["pull_requests"] = []
        self.pr.update(state="closed", head={**self.pr["head"], "sha": "c" * 40})
        self.assertEqual(self.guard("workflow_dispatch"), (7, 200, 2, HEAD, BASE))
        self.commits[0]["sha"] = self.pr["head"]["sha"]
        with self.assertRaises(fix.Skip):
            self.guard("workflow_dispatch")


class PublisherTest(unittest.TestCase):
    def test_blocked_comment_targets_one_pr_and_is_not_repeated(self):
        with patch.object(fix, "api", return_value={}) as api_call, patch.object(fix, "blocked_comment") as lookup:
            proposal = {"outcome": "blocked", "report": "eslint-plugin-jsx-a11y does not accept eslint 10"}
            file = unittest.mock.Mock()
            file.read_text.return_value = json.dumps(proposal)
            lookup.return_value = False
            fix.publish((335, 200, 1, HEAD, BASE), file, None)
            self.assertEqual([call.args[0] for call in api_call.call_args_list],
                             ["labels/dotbot-blocked", "issues/335/comments", "issues/335/labels"])
            body = api_call.call_args_list[1].kwargs["data"]["body"]
            self.assertTrue(body.startswith(fix.marker(335, HEAD)))
            self.assertIn(proposal["report"], body)
            lookup.return_value = True
            api_call.reset_mock()
            fix.publish((335, 200, 1, HEAD, BASE), file, None)
            self.assertEqual([call.args[0] for call in api_call.call_args_list],
                             ["labels/dotbot-blocked", "issues/335/labels"])

    def test_maintainer_is_checked_before_creating_branch(self):
        file = unittest.mock.Mock()
        file.read_text.return_value = json.dumps({"outcome": "fix", "report": "repair lint",
                                                  "patch": "diff --git a/file b/file\n"})
        with patch.object(fix, "api") as api_call, patch.object(fix, "git") as git_call:
            for name in ("", "@operator", "operator/team", "a--b", "a-", "a" * 40):
                with self.subTest(name=name), patch.dict(fix.os.environ, {"DOTBOT_MAINTAINER": name}):
                    with self.assertRaisesRegex(ValueError, "DOTBOT_MAINTAINER"):
                        fix.publish((360, 200, 1, HEAD, BASE), file, "candidate")
            git_call.assert_not_called()
            api_call.assert_not_called()

    def test_only_a_new_branch_can_open_a_pr(self):
        file = unittest.mock.Mock()
        file.read_text.return_value = json.dumps({"outcome": "fix", "report": "repair lint",
                                                  "patch": "diff --git a/file b/file\n"})
        branch = fix.branch_for(360, HEAD)
        with (patch.object(fix, "api", return_value={"html_url": "https://example.invalid/pr"}) as api_call,
              patch.object(fix, "git") as git_call,
              patch.dict(fix.os.environ, {"DOTBOT_MAINTAINER": "test-operator"})):
            commit_data = [(BASE + "\n").encode(), ("c" * 40 + "\n").encode()]
            git_call.side_effect = [*commit_data, b"=\talready present"]
            with self.assertRaisesRegex(ValueError, "did not create a new branch"):
                fix.publish((360, 200, 1, HEAD, BASE), file, "candidate")
            self.assertIn(f"--force-with-lease=refs/heads/{branch}:", git_call.call_args.args)
            api_call.assert_not_called()

            git_call.reset_mock(side_effect=True)
            git_call.side_effect = [*commit_data, b"*\tnew branch"]
            with patch("builtins.print"):
                fix.publish((360, 200, 1, HEAD, BASE), file, "candidate")
            self.assertIn("fix(dev): repair Dependabot update", git_call.call_args_list[1].args)
            self.assertEqual(api_call.call_args.args, ("pulls",))
            pr = api_call.call_args.kwargs["data"]
            self.assertEqual(pr["head"], branch)
            self.assertEqual(pr["base"], "main")
            self.assertTrue(pr["body"].startswith("@test-operator This proposes a fix for #360."))

            git_call.reset_mock(side_effect=True)
            git_call.side_effect = [*commit_data, b"*\tnew branch"]
            api_call.side_effect = fix.subprocess.CalledProcessError(1, "gh api pulls")
            with self.assertRaisesRegex(ValueError, rf"{branch}.*Inspect.*rerun"):
                fix.publish((360, 200, 1, HEAD, BASE), file, "candidate")
            self.assertEqual(git_call.call_count, 3)


class ProposalTest(unittest.TestCase):
    def test_exactly_one_outcome(self):
        for response in (
            {"outcome": "blocked", "report": "upstream peer constraint", "patch": "diff"},
            {"outcome": "fix", "report": "missing patch"},
            {"outcome": "fix", "report": "invalid patch", "patch": "not a diff"},
            {"outcome": "blocked", "report": "upstream peer constraint; nickname @other" + "!" * 4100},
        ):
            with self.subTest(response=response), self.assertRaises(ValueError):
                fix.parse_proposal(json.dumps(response))
        self.assertEqual(fix.parse_proposal('```json\n{"outcome":"blocked","report":"upstream"}\n```'),
                         {"outcome": "blocked", "report": "upstream"})

    def test_check_mapping_combines_failures_and_changed_areas(self):
        self.assertEqual(
            fix.recipes(["frontend lint (ubuntu-24.04)", "frontend test (ubuntu-24.04)"],
                        {b"frontend/test.ts", b"backend/tests/test.rs"}),
            ["backend::ci-check", "frontend::ci-check"],
        )
        with self.assertRaisesRegex(ValueError, "lockfile"):
            fix.recipes(["lockfile"], {b"frontend/test.ts"})
        for path in (b"README.md", b"engines/test.nix"):
            with self.subTest(path=path), self.assertRaisesRegex(ValueError, "no local check"):
                fix.recipes(["frontend lint (ubuntu-24.04)"], {path})

    def test_patch_policy_uses_actual_git_index(self):
        Path(".scratch").mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=".scratch") as directory:
            repo = Path(directory).resolve()
            fix.git(repo, "init", "--quiet")
            (repo / "fixture.txt").write_text("old\n")
            (repo / "external-link").symlink_to("/outside-source")
            fix.git(repo, "add", "fixture.txt", "external-link")
            fix.git(repo, "-c", "user.name=Fixture", "-c", "user.email=test@example.invalid",
                    "commit", "-qm", "original")

            evidence = repo / "evidence"
            fix.export_source(repo, "HEAD", evidence)
            self.assertEqual((evidence / "fixture.txt").read_text(), "old\n")
            self.assertFalse((evidence / "external-link").is_symlink())
            base = fix.git(repo, "rev-parse", "HEAD").decode().strip()
            dependency = repo / "dependency.lock"
            dependency.write_text("updated dependency\n")
            fix.git(repo, "add", "dependency.lock")
            fix.git(repo, "-c", "user.name=Fixture", "-c", "user.email=test@example.invalid",
                    "commit", "-qm", "bump dependency")
            patch_path = repo / "fix.patch"
            fix.git(repo, "rm", "--quiet", "dependency.lock")
            patch_path.write_bytes(fix.git(repo, "diff", "--cached"))
            fix.git(repo, "read-tree", "HEAD")
            with self.assertRaisesRegex(ValueError, "combined.*no changes"):
                fix.apply_patch(repo, patch_path, "HEAD", base)

            (repo / "fixture.txt").write_text("new\n")
            fix.git(repo, "read-tree", "HEAD")
            patch_path.write_bytes(fix.git(repo, "diff"))
            with self.assertRaisesRegex(ValueError, "original bump.*dependency.lock"):
                fix.apply_patch(repo, patch_path, "HEAD", base)

            dependency.write_text("updated dependency\n")
            fix.git(repo, "read-tree", "HEAD")
            patch_path.write_bytes(fix.git(repo, "diff"))
            self.assertEqual(fix.apply_patch(repo, patch_path, "HEAD", base), {b"fixture.txt"})
            self.assertEqual(fix.git(repo, "show", ":fixture.txt"), b"new\n")
            self.assertEqual(fix.git(repo, "show", ":dependency.lock"), b"updated dependency\n")

            (repo / ".github").mkdir()
            (repo / ".github" / "rules.yml").write_text("protected\n")
            for path in (".github/rules.yml", "AGENTS.md", "symlink"):
                with self.subTest(path=path):
                    target = repo / path
                    if path == "symlink":
                        target.symlink_to("fixture.txt")
                    elif not target.exists():
                        target.write_text("protected\n")
                    fix.git(repo, "add", path)
                    with self.assertRaises(ValueError):
                        fix.check_paths(repo, "HEAD")
                    fix.git(repo, "reset", "-q", "HEAD", "--", path)


if __name__ == "__main__":
    unittest.main()

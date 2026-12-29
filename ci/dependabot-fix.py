"""Select a failed Dependabot update and handle its staged proposal as data."""

import html
import json
import os
import re
import subprocess
import sys
import tarfile
from pathlib import Path
from urllib.parse import quote

REPO = "dotcoreai/dotcore"
REPO_ID = 1446002026
CI = ".github/workflows/ci.yml"
BOT = "dependabot[bot]"
APP = "dotcore-bot"
LABEL = "dotbot-blocked"
SHA = r"[a-f0-9]{40}"


class Skip(Exception):
    """The failure is not eligible for diagnosis or publication."""


def select(mode, event, inputs):
    """Resolve a live failure or an explicit, non-publishing historical replay."""
    replay = mode == "workflow_dispatch"
    if replay:
        pr_number, run_id, attempt = (number(inputs.get(key)) for key in ("pr_number", "ci_run_id", "attempt"))
        run = api(f"actions/runs/{run_id}/attempts/{attempt}")
    elif mode == "workflow_run":
        event_run = event["workflow_run"]
        run_id, attempt = event_run["id"], event_run["run_attempt"]
        pr_number = association(event_run)
        if attempt < 2 or not pr_number:
            raise Skip("not a second-or-later CI failure with exactly one associated pull request")
        run = api(f"actions/runs/{run_id}")
        if association(run) != pr_number or run["head_sha"] != event_run["head_sha"]:
            raise Skip("CI association changed")
    else:
        raise Skip("unknown trigger")

    head, ref = run["head_sha"], run["head_branch"]
    if not (run["id"] == run_id and run["run_attempt"] == attempt and run["path"] == CI
            and run["event"] == "pull_request" and run["status"] == "completed"
            and run["conclusion"] == "failure" and is_bot(run["actor"])
            and same_repo(run["repository"]) and same_repo(run["head_repository"])
            and re.fullmatch(SHA, head) and ref.startswith("dependabot/")):
        raise Skip("not the requested completed Dependabot CI failure from this repository")

    pr = api(f"pulls/{pr_number}")
    if not (pr["number"] == pr_number and is_bot(pr["user"]) and pr["base"]["ref"] == "main"
            and same_repo(pr["base"]["repo"]) and same_repo(pr["head"]["repo"])
            and pr["head"]["ref"] == ref):
        raise Skip("not a same-repository Dependabot pull request targeting main")

    if not replay:
        if pr["state"] != "open" or pr["head"]["sha"] != head:
            raise Skip("pull request closed or head changed")
        latest = api(f"actions/workflows/ci.yml/runs?event=pull_request&head_sha={head}", pages="workflow_runs")
        if not latest or (latest[0]["id"], latest[0]["run_attempt"]) != (run_id, attempt):
            raise Skip("a newer CI run or attempt exists for this head")
        branch = branch_for(pr_number, head)
        if api(f"pulls?state=all&head={quote('dotcoreai:' + branch, safe='')}&per_page=100"):
            raise Skip("a dotbot pull request already exists for this head")
        if any(x["ref"] == f"refs/heads/{branch}" for x in api(f"git/matching-refs/heads/{branch}")):
            raise orphan_branch(branch)
        if any(x["name"] == LABEL for x in pr["labels"]) and blocked_comment(pr_number, head):
            raise Skip("this head is already marked blocked")

    # The first PR commit's parent also works after the old bump has merged into main.
    commits = api(f"pulls/{pr_number}/commits?per_page=100", pages=True)
    if not commits or not any(x["sha"] == head for x in commits):
        raise Skip("CI head is not a commit of the specified pull request")
    base = commits[0]["parents"][0]["sha"]
    if not re.fullmatch(SHA, base):
        raise ValueError("invalid pull request base commit")
    return pr_number, run_id, attempt, head, base


def collect(selection, evidence):
    """Save the exact bump and failed CI logs without running code from the update."""
    _, run_id, attempt, head, base = selection
    evidence.mkdir()
    git(".", "fetch", "--no-tags", "--depth=1", "origin", head, base)
    diff = git(".", "diff", "--no-ext-diff", "--no-textconv", "--stat", base, head)
    diff += git(".", "diff", "--no-ext-diff", "--no-textconv", base, head)
    (evidence / "bump.diff").write_bytes(bounded(diff, 180_000))
    jobs = api(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100", pages="jobs")
    failed = [job for job in jobs if job["conclusion"] == "failure"]
    if not failed:
        raise Skip("CI did not report a failed job")
    for job in failed:
        raw = subprocess.check_output(["gh", "run", "view", "--repo", REPO,
                                       "--job", str(job["id"]), "--log-failed"])
        if not raw.strip():
            raise ValueError(f"failed CI job {job['id']} has no failed-step logs")
        (evidence / f"job-{job['id']}.txt").write_bytes(bounded(raw, 90_000))
    export_source(".", head, evidence / "source")
    return [job["name"] for job in failed]


def export_source(repo, head, destination):
    # Keep the exact historical source out of the agent's working directory and omit links.
    with subprocess.Popen(["git", "-C", repo, "archive", head], stdout=subprocess.PIPE) as archive:
        with tarfile.open(fileobj=archive.stdout, mode="r|") as source:
            members = (item for item in source if item.isfile() or item.isdir())
            source.extractall(destination, members=members, filter="data")
        archive.stdout.read()
        if archive.wait():
            raise ValueError("could not export the failing head as evidence")


def parse_proposal(response):
    """Accept a final JSON proposal; do not execute or interpolate model output."""
    response = response.strip()
    if response.endswith("\n```"):
        response = response.rsplit("```json\n", 1)[-1][:-4]
    proposal = json.loads(response)
    if not isinstance(proposal, dict) or proposal.get("outcome") not in ("fix", "blocked"):
        raise ValueError("expected a fix or blocked proposal")
    keys = {"outcome", "report"} | ({"patch"} if proposal["outcome"] == "fix" else set())
    if set(proposal) != keys or not all(isinstance(x, str) for x in proposal.values()):
        raise ValueError("unexpected proposal fields")
    if not 0 < len(proposal["report"].strip()) <= 4000:
        raise ValueError("expected a report of 1 to 4000 characters")
    if "patch" in proposal:
        diff = proposal["patch"].encode()
        if not diff.startswith(b"diff --git a/") or not diff.endswith(b"\n") or len(diff) > 48_000:
            raise ValueError("expected a Git diff of at most 48000 bytes ending with a newline")
    return proposal


def recipes(jobs, paths):
    """Select local checks for failed CI jobs and any code the fix changes."""
    checks = {
        b"frontend": "frontend::ci-check", b"backend": "backend::ci-check",
        b"proto": "proto::ci-check", b"installer": "installer::ci-check",
        b"dev": "dev::ci-check", b"catalog": "dev::catalog-check",
    }
    job_areas = {
        "frontend lint": b"frontend", "frontend test": b"frontend",
        "backend lint": b"backend", "backend test 1/2": b"backend", "backend test 2/2": b"backend",
        "proto": b"proto", "installer": b"installer", "dev": b"dev", "catalog": b"catalog",
    }
    names = [name.split(" (", 1)[0] for name in jobs]
    if not names or any(name not in job_areas for name in names):
        raise ValueError("cannot validate candidate for these CI failures: " + ", ".join(jobs))
    areas = {job_areas[name] for name in names}
    for path in sorted(paths):
        area, separator, _ = path.partition(b"/")
        if not separator or area not in checks:
            raise ValueError(f"no local check for changed path {path!r}")
        areas.add(area)
    return sorted(checks[area] for area in areas)


def prepare_repo(repo, head, patch_path, *, base):
    """Stage the patch against the diagnosed update or its current merge base."""
    git(".", "init", "--quiet", str(repo))
    git(repo, "remote", "add", "origin", f"https://github.com/{REPO}.git")
    if base is None:
        git(repo, "fetch", "--no-tags", "origin", "refs/heads/main:refs/remotes/origin/main", head)
        base = git(repo, "merge-base", head, "origin/main").decode().strip()
        if base == head:
            raise ValueError("the original bump is already in main")
    else:
        git(repo, "fetch", "--no-tags", "--depth=1", "origin", head, base)
    git(repo, "update-ref", "--no-deref", "HEAD", head)
    git(repo, "read-tree", head)
    return apply_patch(repo, patch_path, head, base)


def apply_patch(repo, patch_path, head, base):
    """Stage a bounded fix without modifying the original bump's files."""
    bump = set(git(repo, "diff", "--name-only", "-z", "--no-renames", base, head).split(b"\0")[:-1])
    if not bump:
        raise ValueError("the original bump has no changes from its base")
    git(repo, "apply", "--cached", "--whitespace=error", str(patch_path))
    paths = check_paths(repo, head)
    if not check_paths(repo, base):
        raise ValueError("the combined bump and fix has no changes from its base")
    overlap = sorted(paths & bump)
    if overlap:
        raise ValueError(f"fix changes files from the original bump: {overlap!r}")

    changes = git(repo, "diff", "--cached", "--numstat", "-z", "--no-renames", head).split(b"\0")[:-1]
    counts = [item.split(b"\t", 2)[:2] for item in changes]
    if (not 0 < len(changes) <= 12 or any(not value.isdigit() for pair in counts for value in pair)
            or sum(int(value) for pair in counts for value in pair) > 800):
        raise ValueError("fix must change 1 to 12 text files and at most 800 lines")
    return paths

def check_paths(repo, base):
    """Reject changes to CI or agent controls and non-regular files."""
    raw = git(repo, "diff", "--cached", "--raw", "-z", "--no-renames", base).split(b"\0")[:-1]
    for metadata, path in zip(raw[::2], raw[1::2], strict=True):
        parts = path.lower().split(b"/")
        modes = metadata[1:].split()[:2]
        if (parts[0] in (b".github", b".agents", b".claude", b"ci")
                or any(part in (b"agents.md", b"claude.md", b"codeowners", b".gitattributes", b".gitmodules",
                                b"justfile", b".envrc") for part in parts)
                or any(mode not in (b"000000", b"100644", b"100755") for mode in modes)):
            raise ValueError(f"protected path or non-regular file: {path!r}")
    return set(raw[1::2])


def publish(selection, proposal_file, repo):
    """Publish only the validated proposal, or a single blocked comment and label."""
    pr, run_id, attempt, head, _ = selection
    proposal = parse_proposal(proposal_file.read_text())
    report = f"<pre>{html.escape(proposal['report'])}</pre>"
    source = f"https://github.com/{REPO}/actions/runs/{run_id}/attempts/{attempt}"
    if proposal["outcome"] == "blocked":
        # Check label setup before commenting; a rerun can finish an interrupted comment/label pair.
        api(f"labels/{LABEL}")
        if not blocked_comment(pr, head):
            api(f"issues/{pr}/comments", data={"body": f"{marker(pr, head)}\n\nCI failure: {source}\n\n{report}"})
        api(f"issues/{pr}/labels", data={"labels": [LABEL]})
    else:
        maintainer = os.environ.get("DOTBOT_MAINTAINER", "")
        if not re.fullmatch(r"[a-zA-Z0-9](?:[a-zA-Z0-9]|-(?=[a-zA-Z0-9])){0,38}", maintainer):
            raise ValueError("DOTBOT_MAINTAINER must be a GitHub username without @")
        branch = branch_for(pr, head)
        tree = git(repo, "write-tree").decode().strip()
        commit = git(repo, "-c", "user.name=dotcore-bot[bot]", "-c", "user.email=dotcore-bot[bot]@users.noreply.github.com",
                     "commit-tree", tree, "-p", head, "-m", "fix(dev): repair Dependabot update").decode().strip()
        ref = f"refs/heads/{branch}"
        pushed = git(repo, "-c", "credential.helper=", "-c", "credential.helper=!gh auth git-credential",
                     "push", "--porcelain", f"--force-with-lease={ref}:", "origin", f"{commit}:{ref}")
        if not any(line.startswith(b"*\t") for line in pushed.splitlines()):
            raise ValueError("push did not create a new branch; refusing to open a pull request")
        try:
            result = api("pulls", data={"title": f"Fix Dependabot update #{pr}", "head": branch, "base": "main",
                "body": f"@{maintainer} This proposes a fix for #{pr}.\n\nCI failure: {source}\n\n{report}"})
        except (subprocess.CalledProcessError, ValueError) as error:
            raise orphan_branch(branch) from error
        print(result["html_url"])


def api(endpoint, *, pages=False, data=None):
    args = ["gh", "api", f"repos/{REPO}/{endpoint}"]
    if pages:
        args += ["--paginate", "--slurp"]
    if data is not None:
        args += ["--method", "POST", "--input", "-"]
    result = json.loads(subprocess.check_output(args, input=None if data is None else json.dumps(data).encode()))
    if pages:
        return [item for page in result for item in (page if pages is True else page[pages])]
    return result


def association(run):
    prs = run["pull_requests"]
    if len(prs) == 1:
        pr = prs[0]
        if (same_repo(pr["base"]["repo"]) and same_repo(pr["head"]["repo"]) and pr["base"]["ref"] == "main"
                and pr["head"]["sha"] == run["head_sha"] and pr["head"]["ref"] == run["head_branch"]):
            return pr["number"]
    return None


def is_bot(user):
    return bool(user and user.get("id") == 49699333 and user.get("login") == BOT)


def same_repo(repo):
    return bool(repo and repo["id"] == REPO_ID)


def number(value):
    if not re.fullmatch(r"[1-9][0-9]{0,14}", str(value)):
        raise ValueError("PR number, CI run ID and attempt must be positive integers")
    return int(value)


def branch_for(pr, head):
    return f"dotbot/dependabot-{pr}-{head}"


def orphan_branch(branch):
    return ValueError(
        f"Dotbot branch {branch} exists without a confirmed pull request. "
        "Inspect the branch and check for a pull request. If there is none, open one after review, "
        "or remove the branch manually if safe and rerun. Dotbot will not change the existing branch."
    )


def marker(pr, head):
    return f"<!-- dotbot-blocked:{pr}:{head} -->"


def blocked_comment(pr, head):
    return any(comment["user"]["login"] == APP + "[bot]" and comment["body"].startswith(marker(pr, head))
               for comment in api(f"issues/{pr}/comments?per_page=100", pages=True))


def bounded(data, limit):
    if len(data) <= limit:
        return data
    half = limit // 2
    return data[:half] + b"\n\n[truncated]\n\n" + data[-half:]


def git(repo, *args):
    return subprocess.check_output(["git", "-c", "core.hooksPath=/dev/null", "-C", repo, *args])


def outputs(**values):
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as f:
        for key, value in values.items():
            print(f"{key}={value}", file=f)


def current_selection():
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    return select(os.environ["GITHUB_EVENT_NAME"], event, event.get("inputs", {}))


def main(command, work):
    if command == "collect":
        pr, run_id, attempt, head, base = selection = current_selection()
        jobs = collect(selection, work)
        if os.environ["GITHUB_EVENT_NAME"] == "workflow_run" and current_selection() != selection:
            raise Skip("CI selection changed while collecting evidence")
        outputs(eligible="true", pr=pr, run_id=run_id, attempt=attempt, head=head, base=base, jobs=json.dumps(jobs))
    elif command == "stage":
        proposal = parse_proposal(os.environ["RESPONSE"])
        work.mkdir()
        (work / "proposal.json").write_text(json.dumps(proposal))
        print("Cost (USD):", os.environ["COST"], file=sys.stderr)
        with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a") as summary:
            print(f"### Dotbot proposal: {proposal['outcome']}\n\n<pre>{html.escape(proposal['report'])}</pre>", file=summary)
        outputs(outcome=proposal["outcome"])
    else:
        proposal_file = work / "proposal.json"
        proposal = parse_proposal(proposal_file.read_text())
        repo = work / "candidate"
        if command in ("validate", "prepare") and proposal["outcome"] == "fix":
            patch_path = work / "fix.patch"
            patch_path.write_text(proposal["patch"])
            head = os.environ["HEAD_SHA"]
            if not re.fullmatch(SHA, head):
                raise ValueError("invalid candidate head")
            base = os.environ.get("BASE_SHA", "") if command == "validate" else None
            if base is not None and not re.fullmatch(SHA, base):
                raise ValueError("invalid diagnosed base")
            paths = prepare_repo(repo, head, patch_path, base=base)
            if command == "validate":
                outputs(recipes=" ".join(recipes(json.loads(os.environ["FAILED_JOBS"]), paths)))
        elif command == "publish" and os.environ["GITHUB_EVENT_NAME"] == "workflow_run":
            selection = current_selection()
            if selection[3] != os.environ["HEAD_SHA"]:
                raise Skip("proposal head is no longer current")
            if os.environ["APP_SLUG"] != APP or not os.environ["APP_TOKEN"]:
                raise ValueError("expected a token from the dotcore-bot GitHub App")
            os.environ["GH_TOKEN"] = os.environ.pop("APP_TOKEN")
            publish(selection, proposal_file, repo)
        elif command != "prepare" or proposal["outcome"] != "blocked":
            raise ValueError("unknown or ineligible fixer operation")


if __name__ == "__main__":
    try:
        main(sys.argv[1], Path(sys.argv[2]))
    except Skip as error:
        print(f"Skipping dotbot: {error}")
    except (ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"Dotbot fixer failed: {error}")

#!/usr/bin/env python3
"""Builds site/data.json from bench-data/ and the git history of the commit stack.

    scripts/build-site.py [BASE [TIP]]      (defaults: master and HEAD)

The site (site/index.html) reads data.json. Raw result files are copied to site/raw/ so they
can be downloaded. Email addresses are removed from commit metadata.
"""
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

REPO = Path(subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True).strip())
PLAN = REPO / "pr-plan.json"
# Commits that only touch these are part of the fork's own pull request entry, without being listed
FORK_PATHS = ("site/", "scripts/build-site.py", "scripts/publish-site.sh", "pr-plan.json")
BENCH = REPO / "bench-data"
SITE = REPO / "site"
EMAIL = re.compile(r"\s*<[^<>@\s]+@[^<>\s]+>")


def git(*args):
    return subprocess.check_output(["git", "-C", str(REPO), *args], text=True)


def commit_info(commit):
    fields = git("log", "-1", "--format=%H%x00%h%x00%an%x00%aI%x00%s%x00%b", commit).split("\x00")
    full, short, author, date, subject, body = fields
    stat = git("show", "--shortstat", "--format=", commit).strip()
    numbers = {k: int(v) for v, k in re.findall(r"(\d+) (file|insertion|deletion)", stat)}
    files = [line for line in git("show", "--name-only", "--format=", commit).splitlines() if line]
    return {
        "commit": full,
        "short": short,
        "author": author,
        "date": date,
        "subject": subject,
        "body": EMAIL.sub("", body).strip(),
        "files": files,
        "files_changed": numbers.get("file", 0),
        "insertions": numbers.get("insertion", 0),
        "deletions": numbers.get("deletion", 0),
    }


def compact(result_file):
    """The parts of a result file the site needs"""
    data = json.loads(result_file.read_text())
    results = []
    for r in data["results"]:
        entry = {k: r[k] for k in ("input", "implementation", "operation", "level", "threads", "status")}
        for key in ("frame", "compressed_bytes", "mb_per_s_median", "mb_per_s_best",
                    "instructions_per_byte", "cycles_per_byte"):
            if key in r:
                entry[key] = r[key]
        results.append(entry)
    meta = {k: data[k] for k in ("kind", "profile", "timestamp", "commit", "dirty", "subject",
                                 "machine", "rustc", "threads", "counters", "inputs")}
    # The version of the ruzstd release measured next to the commit (older files don't have it)
    meta["release"] = data.get("release")
    return {**meta, "results": results}


def add_corpus_total(run, prefix, name):
    """Adds an input that combines all inputs starting with `prefix` (like the files of a corpus)"""
    parts = [i for i in run["inputs"] if i["name"].startswith(prefix)]
    if len(parts) < 2:
        return
    sizes = {i["name"]: i["bytes"] for i in parts}
    total = sum(sizes.values())
    groups = {}
    for r in run["results"]:
        if r["input"] in sizes:
            key = (r["implementation"], r["operation"], r["level"], r["threads"], r.get("frame"))
            groups.setdefault(key, []).append(r)
    for (implementation, operation, level, threads, frame), results in groups.items():
        entry = {"input": name, "implementation": implementation, "operation": operation,
                 "level": level, "threads": threads}
        if frame is not None:
            entry["frame"] = frame
        if len(results) != len(parts) or any(r["status"] != "ok" for r in results):
            entry["status"] = "incomplete"
            run["results"].append(entry)
            continue
        entry["status"] = "ok"
        if operation == "compress":
            entry["compressed_bytes"] = sum(r["compressed_bytes"] for r in results)
        # Total bytes over total time; counters weighted by size
        for key in ("mb_per_s_median", "mb_per_s_best"):
            seconds = sum(sizes[r["input"]] / 1e6 / r[key] for r in results)
            entry[key] = round(total / 1e6 / seconds, 2)
        for key in ("instructions_per_byte", "cycles_per_byte"):
            if all(key in r for r in results):
                entry[key] = round(sum(r[key] * sizes[r["input"]] for r in results) / total, 3)
        run["results"].append(entry)
    run["inputs"].append({"name": name, "bytes": total,
                          "source": f"all {len(parts)} files of {prefix.rstrip('/')} together"})


def is_fork_path(path):
    """The site, its scripts and the results of the machines (bench-data/<machine>/...) stay on the fork"""
    return path.startswith(FORK_PATHS) or (path.startswith("bench-data/") and path.count("/") >= 2)


def steadiness(run):
    """How far the median run is from the best one, over all cases (0 for a perfectly quiet machine)"""
    gaps = sorted(r["mb_per_s_best"] / r["mb_per_s_median"] - 1 for r in run["results"]
                  if r.get("status") == "ok" and r.get("mb_per_s_median"))
    return gaps[len(gaps) // 2] if gaps else float("inf")


def default_machine(machines):
    """The machine whose chosen full run was the steadiest, the one the site starts with"""
    full = {name: m["runs"][m["default_run"]] for name, m in machines.items()
            if m["default_run"] is not None and m["runs"][m["default_run"]]["profile"] == "full"}
    return min(full, key=lambda name: steadiness(full[name]), default=next(iter(machines), None))


def plan_for(stack):
    """The proposed pull requests (pr-plan.json), with the indices of their commits in the stack"""
    if not PLAN.exists():
        return None
    plan = json.loads(PLAN.read_text())
    index = {c["commit"]: i for i, c in enumerate(stack)}
    assigned = {}
    for pr in plan["prs"]:
        pr["commit_indices"] = []
        for short in pr.pop("commits"):
            full = git("rev-parse", short).strip()
            if full not in index:
                sys.exit(f"pr-plan.json: {short} ({pr['id']}) is not a commit of the stack")
            if full in assigned:
                sys.exit(f"pr-plan.json: {short} is in both {assigned[full]} and {pr['id']}")
            assigned[full] = pr["id"]
            pr["commit_indices"].append(index[full])
    fork = next((pr for pr in plan["prs"] if pr["track"] == "fork"), None)
    unassigned = []
    for i, c in enumerate(stack[1:], start=1):
        if c["commit"] in assigned:
            continue
        if fork is not None and all(is_fork_path(f) for f in c["files"]):
            fork["commit_indices"].append(i)
        else:
            unassigned.append(i)
    if unassigned:
        print("pr-plan.json doesn't place: " + ", ".join(stack[i]["short"] for i in unassigned), file=sys.stderr)
        plan["prs"].append({"id": "?", "track": None, "title": "Not in the plan yet", "status": "unassigned",
                            "summary": "Commits pr-plan.json doesn't place.", "commit_indices": unassigned})
    for pr in plan["prs"]:
        pr["commit_indices"].sort()
    return plan


def main():
    base = sys.argv[1] if len(sys.argv) > 1 else "master"
    tip = sys.argv[2] if len(sys.argv) > 2 else "HEAD"
    commits = [git("rev-parse", base).strip()] + git("rev-list", "--reverse", f"{base}..{tip}").split()
    stack = [commit_info(c) for c in commits]

    if (SITE / "raw").exists():
        shutil.rmtree(SITE / "raw")
    machines = {}
    for machine_dir in sorted(p for p in BENCH.iterdir() if p.is_dir() and p.name != "corpus"):
        runs, stack_runs = [], {}
        for kind in ("runs", "stack"):
            for f in sorted((machine_dir / kind).glob("*.json")):
                result = compact(f)
                add_corpus_total(result, "silesia/", "silesia (all files)")
                target = SITE / "raw" / machine_dir.name / kind / f.name
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy(f, target)
                result["file"] = str(target.relative_to(SITE))
                if kind == "runs":
                    runs.append(result)
                else:
                    stack_runs[result["commit"]] = result
        if not runs and not stack_runs:
            continue
        info = (runs or list(stack_runs.values()))[-1]["machine"]
        # Newest first; the site starts with the newest full run of a clean checkout
        runs.sort(key=lambda r: r["timestamp"], reverse=True)
        preferred = max(range(len(runs)), default=None,
                        key=lambda i: (runs[i]["profile"] == "full", not runs[i]["dirty"], runs[i]["timestamp"]))
        machines[machine_dir.name] = {
            "machine": info,
            "runs": runs,
            "default_run": preferred,
            "stack": [stack_runs.get(c["commit"]) for c in stack],
        }

    # The commit charts end at the last commit any machine measured
    measured = [i for i, c in enumerate(stack) if any(m["stack"][i] for m in machines.values())]

    data = {
        # Links commits to GitHub if set, e.g. SITE_REPO_URL=https://github.com/<owner>/zstd-rs
        "repo_url": os.environ.get("SITE_REPO_URL"),
        "base": base,
        "tip": git("rev-parse", "--abbrev-ref", tip).strip(),
        "commits": stack,
        "measured_until": measured[-1] if measured else len(stack) - 1,
        "plan": plan_for(stack),
        "machines": machines,
        "default_machine": default_machine(machines),
    }
    (SITE / "data.json").write_text(json.dumps(data, separators=(",", ":")))
    print(f"site/data.json: {len(stack)} commits, machines: {', '.join(machines) or 'none'}")


if __name__ == "__main__":
    main()

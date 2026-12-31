#!/usr/bin/env python3
"""Run a fixed set of tasks and print a table of where the time went.

    python3 scripts/measure-tasks.py            # three rounds, median of each
    python3 scripts/measure-tasks.py --runs 1

It uses your own provider and really controls the desktop, so leave the mouse and keyboard
alone while it runs. Model requests may cost money. Quit Wisp first: the script starts its own
daemon with WISP_PROFILE=1. Only timings and kinds of action are printed,
never replies, typed text or window titles.
"""

import argparse
import os
import re
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

# Keep these unchanged, or old and new results cannot be compared.
TASKS = {
    "answer": "Tell me which window is focused. Do not do anything else.",
    "pointer": "Move the mouse pointer to the middle of the screen, then say you are done.",
    "keyboard": "Open the calculator, work out 12 times 34 and tell me the result, then close the calculator.",
    "mixed": "Open Files, click the Documents folder, then close that window.",
}
COLUMNS = ("total", "first input", "requests", "actions", "failed", "screen", "model", "first token", "acting", "landing", "other", "early")
FIELD = re.compile(r"(\w+)=(\d+|-)(?= |$)")


def summarize(lines):
    """Turn the daemon's lines for one task into the table's columns, or None if it has no end."""
    steps, task = [], None
    for line in lines:
        kind, _, rest = line.partition(" ")
        fields = {k: None if v == "-" else int(v) for k, v in FIELD.findall(rest)}
        if kind == "drive":
            fields["steps"] = re.findall(r"\w+:\w+", rest)
            steps.append(fields)
        elif kind == "task":
            task = fields
    if task is None:
        return None

    def total(key):
        return sum(step[key] for step in steps)

    trail = [name for step in steps for name in step["steps"]]
    screen = total("observe_ms") + total("encode_ms")
    model, acting = total("infer_ms"), total("act_ms")
    first_token = [s["first_text_ms"] for s in steps if s["first_text_ms"] is not None]
    early = [s["infer_ms"] - s["first_action_ms"] for s in steps if s["first_action_ms"] is not None]
    return {
        "total": task["total_ms"],
        "first input": task["first_input_ms"],
        "requests": task["requests"],
        "actions": len(trail),
        "failed": sum(step.endswith((":no_effect", ":rejected")) for step in trail),
        "trail": trail,
        "screen": screen,
        "model": model,
        "first token": sum(first_token) if first_token else None,
        "acting": acting,
        "landing": total("arrive_ms"),
        "other": task["total_ms"] - screen - model - acting,
        "early": sum(early) if early else None,
    }


def table(results):
    out = ["| Task | Finished | " + " | ".join(COLUMNS) + " |", "|---" * (len(COLUMNS) + 2) + "|"]
    for name, runs in results.items():
        cells = []
        for column in COLUMNS:
            values = [r[column] for _, r in runs if r and r[column] is not None]
            cells.append(f"{statistics.median(values):.0f}" if values else "-")
        done = sum(ok for ok, _ in runs)
        out.append(f"| {name} | {done} of {len(runs)} | " + " | ".join(cells) + " |")
    return "\n".join(out)


def wait_for(ready, seconds):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if ready():
            return True
        time.sleep(0.1)
    return False


def round_of_tasks(wisp, log_path, results):
    def status():
        return subprocess.run([wisp, "status"], capture_output=True, text=True, timeout=20)

    def online():
        return status().returncode == 0

    # A daemon from another build refuses to answer, but it is still running.
    found = status()
    if found.returncode == 0 or "build mismatch" in found.stdout + found.stderr:
        sys.exit("Wisp is running. Quit it first, for example: systemctl --user stop wispd.service")
    with open(log_path, "wb") as log:
        env = dict(os.environ, WISP_PROFILE="1")
        daemon = subprocess.Popen([wisp, "daemon"], env=env, stdout=log, stderr=log)
        hud = None
        try:
            if not wait_for(online, 15):
                sys.exit("The daemon did not start")
            hud = subprocess.Popen([wisp, "hud"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            time.sleep(2)
            for name, goal in TASKS.items():
                start = log_path.stat().st_size
                print(f"  {name}...", file=sys.stderr, flush=True)
                done = subprocess.run([wisp, goal], capture_output=True, timeout=600)

                def lines():
                    with open(log_path, "rb") as f:
                        f.seek(start)
                        return f.read().decode(errors="replace").splitlines()

                wait_for(lambda: summarize(lines()) is not None, 3)
                results[name].append((done.returncode == 0, summarize(lines())))
        finally:
            for process in (hud, daemon):
                if process:
                    process.terminate()
                    process.wait(timeout=10)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--wisp", default="wisp", help="the wisp program to measure")
    args = parser.parse_args()
    state = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state") / "wisp"
    # A saved workflow would replace the model, so set the file aside and start each round without one.
    skills, saved = state / "skills.json", state / "skills.json.before-measure"
    if skills.exists() and not saved.exists():
        skills.rename(saved)
    results = {name: [] for name in TASKS}
    try:
        with tempfile.TemporaryDirectory() as temp:
            for number in range(1, args.runs + 1):
                print(f"Round {number} of {args.runs}", file=sys.stderr, flush=True)
                skills.unlink(missing_ok=True)
                round_of_tasks(args.wisp, Path(temp) / "daemon.log", results)
    finally:
        if saved.exists():
            saved.replace(skills)
    print(table(results))
    print("\nLongest run of each task, action by action:")
    for name, runs in results.items():
        longest = max((r["trail"] for _, r in runs if r), key=len, default=[])
        print(f"- {name}: {' '.join(longest) or 'no actions'}")
    print("\nTimes are medians in milliseconds. `landing` is part of `acting`. `first token` is the part\nof `model` before the reply starts. `early` is how much sooner")
    print("the first action was ready than the full reply, and is empty if the provider does not stream.")


if __name__ == "__main__":
    main()

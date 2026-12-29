#!/usr/bin/env python3
"""Check every case of the replication model and compare with what is expected.

    TLA2TOOLS_JAR=/path/to/tla2tools.jar python3 check.py [case ...]

Needs Java 11 or later. The checker stays outside the repository. Cases run
one worker each, JOBS at a time. A case that expects a violation passes only
when that very invariant is the one violated. TRACE=1 prints the checker's
output, with the trace of a violation.
"""

import concurrent.futures
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
JOBS = 4
HEAP = "700m"
CASE_SECONDS = 600

HISTORY = ["NoLostWrite", "OneHistory"]
SAFE = [*HISTORY, "OneServer", "FollowerIsPrefix", "LineageNamesHistory"]

# A leader, its sync standby from the start, and one unforced promotion.
BASE = {
    "Absent": '{"F"}',
    "MaxLsn": "2", "MaxAcks": "2", "MaxRestarts": "1", "MaxEpoch": "1",
    # Drift and margin are scaled up together, see "Time" in the ADR.
    "RateLo": "1", "RateHi": "2", "Lease": "2", "Wait": "4",
    "InitSync": '"S"', "InitLog": "0", "OldStandby": "FALSE",
    "Unforced": '{"S"}', "Forced": "{}", "ForcedGone": "{}",
    "MayDrop": "{}", "Rejoin": "{}", "MayGo": "{}", "Replace": "{}",
    "Weak": "{}",
}
# Clocks up to 25% apart against a margin of 25%.
FINE = {
    "MaxLsn": "1", "MaxAcks": "1",
    "RateLo": "4", "RateHi": "5", "Lease": "20", "Wait": "25",
}
# Either node may come back as the other's follower.
REJOIN = {"Rejoin": '{"A", "S"}', "MaxRestarts": "2", "MaxAcks": "1"}
# With the plain follower. Its cases are about history, so time is coarse: one
# tick lapses the lease, and clocks do not drift.
THREE = {
    "Absent": "{}", "MaxAcks": "1",
    "RateLo": "1", "RateHi": "1", "Lease": "1", "Wait": "1",
}


def replication(expect=None, invariants=SAFE, **changes):
    return ("Replication", {**BASE, **changes}, invariants, expect)


def weak(expect, *safeguards, **changes):
    off = "{" + ", ".join(f'"{safeguard}"' for safeguard in safeguards) + "}"
    return replication(expect, Weak=off, **changes)


def history(expect, *safeguards):
    """Several guards off at once, against what clients see alone."""
    return weak(expect, *safeguards, invariants=HISTORY, **REJOIN)


def fence(expect=None, weak="{}"):
    constants = {"MaxLsn": "4", "MaxEpoch": "3", "Weak": weak}
    return ("WalFence", constants, ["NoStaleAppend", "RecordsFollowTheirStart"], expect)


CASES = {
    # As shipped.
    "pair": replication(MaxLsn="3", MaxRestarts="2"),
    "pair-fine-clocks": replication(**FINE),
    "pair-old-standby": replication(OldStandby="TRUE", MaxLsn="1", MaxRestarts="2"),
    "three": replication(invariants=[*SAFE, "FollowersBehindStandby"], **THREE),
    "force-standby": replication(Unforced="{}", Forced='{"S"}'),
    "force-follower": replication(
        invariants=SAFE[2:], Unforced="{}", ForcedGone='{"F"}', MayGo='{"A", "S"}', **THREE),
    "standby-behind": replication(InitLog="2", MaxLsn="3", MaxRestarts="2"),
    "standby-replaced": replication(InitLog="1", MaxRestarts="2", Replace='{"S"}'),
    "rejoin": replication(**REJOIN),
    "three-rejoin": replication(Rejoin='{"A"}', **THREE),
    "wal": fence(),
    # As shipped, and violated.
    "late-acknowledgement": replication("NoLateAcknowledgement", ["NoLateAcknowledgement"]),
    "standby-dropped": replication("OneServer", MayDrop='{"A"}'),
    "force-alive": replication("OneServer", Unforced="{}", Forced='{"F"}', **THREE),
    "force-old-standby": replication(
        "OneServer", OldStandby="TRUE", Unforced="{}", Forced='{"S"}', MaxLsn="1"),
    # Each safeguard off.
    "no-await-standby": weak("NoLostWrite", "await-standby"),
    "no-stamp": weak("OneServer", "stamp"),
    "no-promotion-wait": weak("OneServer", "promotion-wait"),
    "no-margin": replication("OneServer", **{**FINE, "Wait": FINE["Lease"]}),
    "no-stop-acknowledging": weak("OneServer", "stop-acknowledging"),
    "no-restart-lapsed": weak("OneServer", "restart-lapsed"),
    "no-restart-wait": weak("OneServer", "restart-wait", Unforced="{}", Forced='{"S"}'),
    "no-stamped-first": weak(
        "OneServer", "stamped-first", OldStandby="TRUE", MaxLsn="1", MaxRestarts="2"),
    "no-session": weak("OneServer", "session", OldStandby="TRUE", MaxLsn="1", MaxRestarts="2"),
    "no-standby-only": weak("OneServer", "standby-only", Unforced='{"F"}', **THREE),
    "no-caught-up": weak("NoLostWrite", "caught-up", InitLog="2"),
    "no-caught-up-since-open": weak("NoLostWrite", "caught-up-since-open", Replace='{"S"}'),
    "no-ship-acknowledged": replication(
        "FollowersBehindStandby", [*SAFE, "FollowersBehindStandby"],
        Weak='{"ship-acknowledged"}', **THREE),
    "no-lineage-check": weak("FollowerIsPrefix", "lineage-check", **REJOIN),
    # Safeguards another one stands behind: off alone, nothing breaks.
    "no-refuse-unstamped": weak(
        None, "refuse-unstamped", OldStandby="TRUE", MaxLsn="1", MaxRestarts="2"),
    "no-last-record": weak(None, "last-record", **REJOIN),
    "no-epoch-back": weak(None, "epoch-back", **REJOIN),
    "no-ack-epoch": weak(None, "ack-epoch", **REJOIN),
    "only-last-record": history(None, "lineage-check", "epoch-back", "ack-epoch"),
    "only-epoch-back": history(None, "lineage-check", "last-record", "ack-epoch"),
    "only-ack-epoch": history(None, "lineage-check", "last-record", "epoch-back"),
    "no-history-guard": history(
        "OneHistory", "lineage-check", "last-record", "epoch-back", "ack-epoch"),
    "wal-no-epoch-check": fence("NoStaleAppend", '{"epoch-check"}'),
    "wal-no-append-lock": fence("NoStaleAppend", '{"append-lock"}'),
    "wal-no-lineage-first": fence("RecordsFollowTheirStart", '{"lineage-first"}'),
}


def run(name):
    module, constants, invariants, expect = CASES[name]
    with tempfile.TemporaryDirectory(prefix="ezu-model-") as scratch:
        shutil.copy(HERE / f"{module}.tla", scratch)
        (Path(scratch) / f"{module}.cfg").write_text(
            "SPECIFICATION Spec\nCHECK_DEADLOCK FALSE\nCONSTANTS\n"
            + "".join(f"  {key} = {value}\n" for key, value in constants.items())
            + "".join(f"INVARIANT {invariant}\n" for invariant in invariants)
        )
        started = time.monotonic()
        try:
            done = subprocess.run(
                ["java", f"-Xmx{HEAP}", "-XX:+UseSerialGC",
                 f"-Djava.io.tmpdir={scratch}", "-cp", os.environ["TLA2TOOLS_JAR"],
                 "tlc2.TLC", "-workers", "1", "-metadir", "states", module],
                capture_output=True, text=True, timeout=CASE_SECONDS, cwd=scratch,
            )
            output = done.stdout + done.stderr
        except subprocess.TimeoutExpired as stopped:
            output = (stopped.stdout or b"").decode()
    seconds = time.monotonic() - started
    violated = re.search(r"Invariant (\w+) is violated", output)
    found = violated[1] if violated else None
    finished = "Model checking completed. No error has been found." in output
    states = re.findall(r"([\d,]+) distinct states found", output)
    passed = found == expect and (finished or expect is not None)
    verdict = found or ("holds" if finished else "DID NOT FINISH")
    print(f"{'ok  ' if passed else 'FAIL'} {name:28} {verdict:24} "
          f"{states[-1] if states else '?':>12} states {seconds:6.0f}s", flush=True)
    if not passed or os.environ.get("TRACE"):
        print(output, flush=True)
    return passed


def main():
    if "TLA2TOOLS_JAR" not in os.environ:
        sys.exit("set TLA2TOOLS_JAR to the checker's jar, see ../0001-replication-model.md")
    names = sys.argv[1:] or list(CASES)
    unknown = [name for name in names if name not in CASES]
    if unknown:
        sys.exit(f"no such case: {', '.join(unknown)}")
    with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        results = list(pool.map(run, names))
    sys.exit(0 if all(results) else 1)


if __name__ == "__main__":
    main()

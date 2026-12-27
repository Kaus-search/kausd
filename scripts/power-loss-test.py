#!/usr/bin/env python3
"""Pull the power out from under a node and see whether it kept its word.

Every crash test in this repository kills wagond with SIGKILL. That proves
recovery from process death and nothing more: the process dies, the kernel
keeps the page cache, and anything written but not yet fsynced is still
handed to the next reader by the operating system. A power loss is the
case where that does not happen -- unsynced writes are simply gone -- and
no test on one laptop can produce it.

This one can, because the node is a virtual machine. `az vm stop
--skip-shutdown` cuts the virtual power: no ACPI signal, no chance to
flush, the guest just stops existing. Whatever is on the disk afterwards
is what a real power cut would have left.

The claim under test is the only durability claim worth making: **if the
server answered 201, the document is still there afterwards.** Writes that
were in flight when the power went may be lost -- that is allowed, nobody
was told they succeeded. A write that was acknowledged and is then missing
is a broken promise, and this script fails if it finds one.

    python3 scripts/power-loss-test.py --resource-group rg-wagon-test --vm wagon1

Needs: the Azure CLI, logged in, and a wagond already running on that VM
with --wal-sync always.
"""
import argparse
import json
import subprocess
import sys
import time
import urllib.error
import urllib.request

GREEN, RED, DIM, BOLD, OFF = "\033[32m", "\033[31m", "\033[2m", "\033[1m", "\033[0m"


def az(*args):
    r = subprocess.run(["az", *args], capture_output=True, text=True)
    if r.returncode != 0:
        sys.exit(f"{RED}az {' '.join(args)} failed:{OFF}\n{r.stderr[:500]}")
    return r.stdout.strip()


def call(base, method, path, body=None, timeout=15):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(base + path, data=data, method=method)
    if data:
        req.add_header("content-type", "application/json")
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read() or b"{}")


def wait_until_up(base, seconds=300):
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            call(base, "GET", "/healthz", timeout=5)
            return True
        except (urllib.error.URLError, OSError, TimeoutError):
            time.sleep(3)
    return False


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--resource-group", required=True)
    p.add_argument("--vm", required=True)
    p.add_argument("--index", default="durability")
    p.add_argument("--docs", type=int, default=2000)
    args = p.parse_args()

    ip = az("vm", "list-ip-addresses", "-g", args.resource_group, "-n", args.vm,
            "--query", "[0].virtualMachine.network.publicIpAddresses[0].ipAddress",
            "-o", "tsv")
    base = f"http://{ip}:8080"
    print(f"{BOLD}target{OFF} {args.vm} at {base}")

    if not wait_until_up(base, 60):
        sys.exit(f"{RED}no wagond answering at {base}{OFF}")

    try:
        call(base, "PUT", f"/v1/indices/{args.index}", {
            "name": args.index,
            "id_field": "id",
            "fields": [{"name": "id", "type": "keyword"},
                       {"name": "body", "type": "text"}],
        })
    except urllib.error.HTTPError as e:
        if e.code != 409:
            raise

    # Only what the server actually acknowledged. A write whose response we
    # never saw is not a promise and is not checked below.
    print(f"\n{BOLD}1. writing {args.docs} documents, recording the acknowledged ones{OFF}")
    acked = []
    for i in range(args.docs):
        doc_id = f"d{i}"
        try:
            call(base, "POST", f"/v1/indices/{args.index}/_doc",
                 {"id": doc_id, "body": f"document number {i}"}, timeout=10)
            acked.append(doc_id)
        except Exception as e:  # noqa: BLE001 - in-flight loss is allowed
            print(f"{DIM}   {doc_id} not acknowledged ({type(e).__name__}){OFF}")
    print(f"   {len(acked)} acknowledged")

    print(f"\n{BOLD}2. cutting the power{OFF}  {DIM}az vm stop --skip-shutdown{OFF}")
    t0 = time.time()
    az("vm", "stop", "-g", args.resource_group, "-n", args.vm, "--skip-shutdown", "-o", "none")
    print(f"   down after {time.time() - t0:.0f}s (no ACPI, no flush)")

    print(f"\n{BOLD}3. power back on{OFF}")
    t0 = time.time()
    az("vm", "start", "-g", args.resource_group, "-n", args.vm, "-o", "none")
    print(f"   booted after {time.time() - t0:.0f}s")

    if not wait_until_up(base, 300):
        sys.exit(f"{RED}wagond did not come back at {base} -- recovery failed{OFF}")
    print("   wagond answering again")

    print(f"\n{BOLD}4. is every acknowledged document still there?{OFF}")
    # A network timeout is not a missing document, and reporting it as one
    # would turn a flaky link into a false durability failure -- which is
    # the single most misleading thing this script could do. Each read is
    # retried, and anything still unanswered at the end is counted apart
    # from the documents the server actually said it does not have.
    missing, unverifiable = [], []
    for doc_id in acked:
        path = f"/v1/indices/{args.index}/_doc/{doc_id}"
        for attempt in range(5):
            try:
                call(base, "GET", path, timeout=20)
                break
            except urllib.error.HTTPError as e:
                if e.code == 404:
                    missing.append(doc_id)
                    break
                raise
            except (urllib.error.URLError, OSError, TimeoutError):
                if attempt == 4:
                    unverifiable.append(doc_id)
                else:
                    time.sleep(1 + attempt)

    checked = len(acked) - len(unverifiable)
    print(f"   acknowledged: {len(acked)}")
    print(f"   actually checked: {checked}")
    print(f"   present after the power cut: {checked - len(missing)}")
    if unverifiable:
        print(
            f"   {len(unverifiable)} could not be read back at all after 5 tries "
            f"-- network, not durability; they prove nothing either way"
        )

    if missing:
        shown = ", ".join(missing[:10]) + (" ..." if len(missing) > 10 else "")
        print(f"\n{RED}{len(missing)} acknowledged documents did not survive: {shown}{OFF}")
        sys.exit(f"{RED}DURABILITY CLAIM IS FALSE{OFF}")
    if checked == 0:
        sys.exit(f"{RED}nothing could be read back -- this run proves nothing{OFF}")
    print(f"\n{GREEN}   all {checked} acknowledged writes survived a real power cut{OFF}")


if __name__ == "__main__":
    main()

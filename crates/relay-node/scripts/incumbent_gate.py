"""Linux host operator interlock for paired relay-node registrations."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import tempfile


def transition(binding: Path, digest: str, expected: int, paused: bool):
    if not binding.is_absolute() or binding.name != "binding.json":
        raise ValueError("expected absolute binding.json path")
    state = binding.with_name("gate.json")
    # Serialize operators separately. A continuous stream of new readers
    # must not be able to starve the drain by replacing existing permits.
    with binding.with_name("operator.lock").open("ab") as operator, binding.open("rb") as lock:
        fcntl.flock(operator, fcntl.LOCK_EX)
        data = lock.read(8193)
        if len(data) > 8192 or hashlib.sha256(data).hexdigest() != digest:
            raise ValueError("binding changed")
        intent = encode(digest, expected, True, draining=True)
        if expected == 0:
            if not paused or (os.path.lexists(state) and state.read_bytes() != intent):
                raise ValueError("initialize once, paused")
        else:
            if not 0 < expected < 2**64 - 1:
                raise ValueError("invalid generation")
            old = state.read_bytes()
            # Compare canonical bytes so malformed or ambiguous state cannot reopen.
            if old != encode(digest, expected, not paused) and not (paused and old == intent):
                raise ValueError("unexpected binding, generation or state")
        if paused:
            replace(state, intent)
        # Both daemons must finish admitted operations before the receipt.
        fcntl.flock(lock, fcntl.LOCK_EX)
        payload = encode(digest, expected + 1, paused)
        replace(state, payload)
        return payload.decode().strip()


def replace(state, payload):
    with tempfile.NamedTemporaryFile(dir=state.parent, delete=False) as out:
        temp = Path(out.name)
        try:
            out.write(payload)
            out.flush()
            # Gate contains no agent or credential material.
            os.fchmod(out.fileno(), 0o644)
            os.fsync(out.fileno())
            os.replace(temp, state)
        finally:
            temp.unlink(missing_ok=True)
    directory = os.open(state.parent, os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def encode(digest, generation, paused, draining=False):
    fields = dict(binding_sha256=digest, generation=generation, paused=paused)
    if draining:
        fields["draining"] = True
    return (json.dumps(fields) + "\n").encode()


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("binding", type=Path)
    cli.add_argument("digest")
    cli.add_argument("expected_generation", type=int)
    cli.add_argument("action", choices=["pause", "resume"])
    args = cli.parse_args()
    print(transition(args.binding, args.digest, args.expected_generation, args.action == "pause"))

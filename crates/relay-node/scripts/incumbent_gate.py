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
    with binding.open("rb") as lock:
        # No success until both serving processes have released their permits.
        fcntl.flock(lock, fcntl.LOCK_EX)
        data = lock.read(8193)
        if len(data) > 8192 or hashlib.sha256(data).hexdigest() != digest:
            raise ValueError("binding changed")
        if expected == 0:
            if not paused or os.path.lexists(state):
                raise ValueError("initialize once, paused")
        else:
            if not 0 < expected < 2**64 - 1:
                raise ValueError("invalid generation")
            old = state.read_bytes()
            # Compare canonical bytes so malformed or ambiguous state cannot reopen.
            if old != encode(digest, expected, not paused):
                raise ValueError("unexpected binding, generation or state")
        payload = encode(digest, expected + 1, paused)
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
        return payload.decode().strip()


def encode(digest, generation, paused):
    return (json.dumps(dict(binding_sha256=digest, generation=generation, paused=paused))
            + "\n").encode()


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("binding", type=Path)
    cli.add_argument("digest")
    cli.add_argument("expected_generation", type=int)
    cli.add_argument("action", choices=["pause", "resume"])
    args = cli.parse_args()
    print(transition(args.binding, args.digest, args.expected_generation, args.action == "pause"))

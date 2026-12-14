"""Compare batched PyTorch with the causal Rust example, including all early prefixes."""
from hashlib import sha256
import json
from pathlib import Path
import subprocess
import sys

import numpy as np

from data import HELD_OUT, TASKS, check


def verify(example, directory):
    report = json.loads((directory / "report.json").read_text())
    digest = sha256((directory / "model.json").read_bytes()).hexdigest()
    check(report["model_sha256"] == digest == (directory / "model.sha256").read_text().strip(),
          "wrong attention model")
    steps = TASKS["T02"][1]
    comparisons = {}
    with np.load(directory / "reference.npz", allow_pickle=False) as saved:
        for prefix, seed in (("", report["training_seed"]), ("fresh_", report["fresh_seed"])):
            predictions = {s: [] for s in HELD_OUT}
            ids = {s: [] for s in HELD_OUT}
            for line in subprocess.check_output([example, str(seed)]).splitlines():
                row = json.loads(line)
                predictions[row["split"]].append(row["y"])
                ids[row["split"]].append(row["group"])
            for split in HELD_OUT:
                name = prefix + split
                y = np.asarray(predictions[split])
                expected = saved[name].reshape(-1, steps, 24)
                check(np.array_equal(np.asarray(ids[split], dtype=np.uint64), saved[name + "_groups"])
                      and y.shape == expected.shape, "world boundaries or order changed")
                error = float(np.abs(y - expected).max())
                check(error <= 1e-7, "streaming attention mismatch")
                comparisons[name] = dict(outputs=int(y.size), max_abs_error=error)
    return dict(model_sha256=digest, tolerance=1e-7, comparisons=comparisons)


if __name__ == "__main__":
    print(json.dumps(verify(Path(sys.argv[1]).resolve(), Path(sys.argv[2])),
                     indent=2, sort_keys=True, allow_nan=False))

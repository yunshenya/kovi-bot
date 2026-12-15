"""Data boundaries for the lab's unmarked stability/plasticity study."""
from pathlib import Path

ROOT = Path(__file__).resolve().parent / "balance"
FIT = {50101: 640, 50111: 320, 50123: 192}
TEST = (511019, 521021)
NAMES = ("balanced", "observer", "pricing", "selective", "greedy", "slow")
STREAMS = 192

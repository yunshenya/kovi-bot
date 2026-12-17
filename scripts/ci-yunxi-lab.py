#!/usr/bin/env python3
"""Run the synthetic producer and its independent readers in an empty directory."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
EVALUATION = ROOT / "training" / "evaluation"


def run(*args, cwd=ROOT):
    return subprocess.run(args, cwd=cwd, check=True, stdout=subprocess.PIPE, text=True).stdout


def main():
    run(sys.executable, "-B", EVALUATION / "t02.py", "--self-test")
    run("cargo", "build", "-p", "yunxi-agent", "--locked", "--bin", "yunxi-agent",
        "--example", "recall_data", "--example", "recall")
    run("cargo", "build", "-p", "yunxi-inquiry-lab", "--locked", "--bin", "yunxi-inquiry-lab")
    metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"))
    agent = Path(metadata["target_directory"]) / "debug" / "yunxi-agent"
    adapt = agent.parent / "yunxi-inquiry-lab"
    run(sys.executable, "-B", ROOT / "training/study/replay.py", agent)
    run(sys.executable, "-B", ROOT / "training/recall/replay.py", agent.parent / "examples")
    run(sys.executable, "-B", ROOT / "training/adapt/replay.py", adapt)
    run(sys.executable, "-B", ROOT / "training/diagnosis/replay.py", adapt)
    run(sys.executable, "-B", ROOT / "training/inquiry/replay.py", adapt)
    for replay in ("plan_replay", "guard_replay", "drift_replay", "return_replay", "blind_replay",
                   "balance_replay", "tempo_replay", "horizon_replay", "switch_replay", "revise_replay",
                   "trust_replay", "pivot_replay", "revert_replay", "joint_replay", "scarcity_replay",
                   "outlook_replay", "regret_replay", "realize_replay", "sequence_replay", "pathway_replay", "orient_replay", "launch_replay"):
        run(sys.executable, "-B", ROOT / f"training/inquiry/{replay}.py", adapt)
    run(sys.executable, "-B", ROOT / "training/inquiry/test_audit.py", "-v")
    run(sys.executable, "-B", ROOT / "training/inquiry/test_guard_train.py", "-v")
    run(sys.executable, "-B", ROOT / "training/inquiry/test_return_data.py", "-v")
    run(sys.executable, "-B", ROOT / "training/inquiry/test_blind_data.py", "-v")
    trainer = ROOT / ".venv-training/bin/python"
    if trainer.is_file():
        run(trainer, "-B", ROOT / "training/study/test_heads.py", "-v")
        run(trainer, "-B", ROOT / "training/study/test_temporal.py", "-v")
        run(trainer, "-B", ROOT / "training/recall/test_recall.py", "-v")
        run(trainer, "-B", ROOT / "training/adapt/test_state.py", "-v")
        run(trainer, "-B", ROOT / "training/adapt/test_metrics.py", "-v")
        run(trainer, "-B", ROOT / "training/diagnosis/test_metrics.py", "-v")
        run(trainer, "-B", ROOT / "training/diagnosis/test_training.py", "-v")
        run(trainer, "-B", ROOT / "training/inquiry/test_train.py", "-v")
        run(trainer, "-B", ROOT / "training/inquiry/test_metrics.py", "-v")
        run(trainer, "-B", ROOT / "training/inquiry/test_evaluate.py", "-v")
        for suite in ("test_plan_train", "test_calibration", "test_plan_evaluate",
                      "test_drift_filter", "test_drift_train", "test_drift_metrics",
                      "test_drift_review", "test_drift_recovery", "test_return_train",
                      "test_return_metrics", "test_confirm_train", "test_blind_train",
                      "test_blind_metrics", "test_blind_budget", "test_blind_evaluate",
                      "test_blind_repeat_train", "test_plastic", "test_balance_train", "test_balance_metrics",
                      "test_tempo_filter", "test_tempo_train", "test_tempo_metrics",
                      "test_lead_filter", "test_horizon_budget", "test_horizon_metrics",
                      "test_switch_train", "test_switch_metrics",
                      "test_revise_train", "test_revise_metrics",
                      "test_trust_train", "test_trust_metrics",
                      "test_pivot_train", "test_pivot_metrics", "test_pivot_review",
                      "test_revert_train", "test_revert_metrics", "test_joint_train", "test_joint_metrics",
                      "test_scarcity_train", "test_scarcity_metrics", "test_outlook_train",
                      "test_outlook_metrics", "test_regret_train", "test_regret_metrics",
                      "test_realize_train", "test_realize_metrics", "test_sequence_train", "test_sequence_metrics",
                      "test_pathway_train", "test_pathway_metrics", "test_orient_train", "test_orient_metrics",
                      "test_launch"):
            run(trainer, "-B", ROOT / f"training/inquiry/{suite}.py", "-v")
    with tempfile.TemporaryDirectory() as work:
        report = json.loads(run(agent, "lab", "--evaluate", "--seed", "42", "--trials", "4",
                                "--export", "study", cwd=work))
        audit = json.loads(run(sys.executable, "-B", EVALUATION / "yunxi_lab.py", "study", cwd=work))
        if any(row["expected_behavior"]["failures"] for row in report["scenario_checks"]):
            raise SystemExit("unexpected scenario behavior")
        paired = report["E4_E7"]
        if (audit["pairs"] != 4 or audit["T27_cost_only"]["net_one_reuse"] != paired["net_one_reuse"]
                or paired["both_pass_and_retained_cheaper"]["hits"] != 4
                or paired["revocation_matches_removal"]["hits"] != 4
                or paired["recover_after_wrong_reuse"]["hits"] != 4):
            raise SystemExit("inconsistent transfer, reversal or learning cost")
        print(json.dumps(audit, sort_keys=True))


if __name__ == "__main__":
    main()

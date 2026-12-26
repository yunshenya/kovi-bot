#!/usr/bin/env python3
"""独立读取当前五种离线实验结果，保留可运行的历史训练读者测试。"""
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
MODES = ("benchmark", "shadow", "train-habit", "train-jepa", "compare-workspace")


def require(condition, label):
    if not condition:
        raise ValueError(f"离线实验契约失效 {label}")


def verify(mode, r):
    if mode == "benchmark":
        rows = r["scenarios"]
        require(r["failed"] == 0 and len(rows) == r["passed"] == r["total"] >= 60
                and len({s["id"] for s in rows}) == len(rows)
                and all(s["passed"] is True for s in rows), "独立场景")
    elif mode == "shadow":
        require(r["estimate_only"] is True and r["total_events"] > 0, "估算口径")
        calls = r["continuous_llm_calls"]
        require(0 < calls <= r["legacy_estimated_llm_calls"] and
                math.isclose(1 - calls / r["legacy_estimated_llm_calls"], r["llm_call_reduction_ratio"]),
                "调用次数与节省率")
        require(r["audit_samples"] == 0 and r["audit_agreement_rate"] is None,
                "无独立复核时不能报告同意率")
    elif mode == "train-habit":
        require(r["evaluation_scope"] == "synthetic_grouped_temporal_comparison"
                and r["neural_promoted"] is False and r["verdict"] == "comparison_only",
                "合成候选不得晋升")
        require(r["group_counts"] == [4, 2, 2] and r["train_samples"] == 144
                and r["calibration_samples"] == 36 and
                r["val_samples"] == r["candidate_val"]["sample_count"] == r["baseline_val"]["sample_count"] == 60,
                "拟合、校准、留出样本")
    elif mode == "train-jepa":
        require(r["candidate_only"] is True and r["observation_schema"] == "host_v1", "宿主候选")
        require(r["goal_checks"] == r["val_transitions"] > 0
                and 0 <= r["val_direct_intent_accuracy"] <= 1
                and 0 <= r["val_goal_direct_accuracy"] <= 1, "逆推与事前目标")
        require(r["outcome_checks"] == r["avoided_bad_actions"] == 0
                and r["observed_success_rate"] is None, "无执行回执不能计为实际成功")
    elif mode == "compare-workspace":
        folds = r["fold_errors"]
        scores = [r["mean_mse"], r["nearest_mse"], r["ridge_mse"], *r["neural_mse"]]
        require(r["dataset"] == "synthetic_loo_not_independent_acceptance"
                and len(folds) == len(r["ridge_alphas"]) == r["scenes"] == 11
                and len(set(r["seeds"])) == len(r["neural_mse"]) == 5
                and all(len(row) == len(scores) for row in folds), "按场景留一与多种子")
        for i, score in enumerate(scores):
            require(math.isfinite(score) and score >= 0
                    and math.isclose(score, math.fsum(row[i] for row in folds) / len(folds), abs_tol=1e-12),
                    f"逐折重算列 {i}")
    else:
        raise ValueError(mode)


def training_tests(work):
    training = work / "training"
    # 在独立副本运行，训练读者不得改写仓库夹具，且同名模块在不同进程中隔离。
    shutil.copytree(ROOT / "training", training, ignore=shutil.ignore_patterns("__pycache__", ".venv"))
    subprocess.run([sys.executable, "-B", "evaluation/t02.py", "--self-test"], cwd=training, check=True)
    trainer = Path(os.getenv("KOVI_TRAINING_PYTHON", ROOT / ".venv-training/bin/python"))
    if trainer.is_file():
        suites = [(name, "test_*.py") for name in ("adapt", "diagnosis", "recall", "study", "inquiry")]
    else:
        # GitHub runner 无 PyTorch，始终执行既有的四个纯标准库套件。
        trainer = Path(sys.executable)
        suites = [("inquiry", f"test_{case}.py") for case in
                  ("audit", "guard_train", "return_data", "blind_data")]
    for directory, pattern in suites:
        run = subprocess.run([trainer.absolute(), "-B", "-m", "unittest", "discover", "-p", pattern],
                             cwd=training / directory, text=True, capture_output=True)
        result = re.search(r"^Ran ([1-9]\d*) tests? in ", run.stderr, re.M)
        if run.returncode or not result:
            raise RuntimeError(f"{directory}/{pattern} 无有效结果\n{run.stdout[-500:]}\n{run.stderr[-2500:]}")
        print(f"[OK] {directory}/{pattern} {result[1]} tests", flush=True)


def main():
    target = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"], cwd=ROOT))
    agent = Path(target["target_directory"]) / "release/yunxi-agent"
    if not agent.is_file():
        subprocess.run(["cargo", "build", "--release", "--locked", "-p", "yunxi-agent"], cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        training_tests(work)
        for mode in MODES:
            run_dir = work / mode
            run_dir.mkdir()
            raw = subprocess.check_output([agent, "loop", "--" + mode], cwd=run_dir, timeout=240,
                                          env={"PATH": os.environ["PATH"], "JARVIS_LLM_OFFLINE": "1"})
            verify(mode, json.loads(raw))
            print(f"[OK] loop --{mode}", flush=True)


if __name__ == "__main__":
    main()

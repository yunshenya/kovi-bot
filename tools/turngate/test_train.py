#!/usr/bin/env python3
"""TurnGate 训练管线的回归测试（标准库 unittest，不引入新依赖）。

跑法：
    python3 -m unittest discover -s tools/turngate -t . -p 'test_*.py'

守住的那一格是 `train.py` 里最容易静默出错的地方：**特征行与标签必须来自
同一条样本**。`train_positions` / `val_positions` 把「全局样本 id」映射成
「它在所属子集里的行号」，所以特征只能从已经切好的 `X_train` / `X_val` 里取；
早先的实现从全量 `X` 里取，等于把「第 j 条训练样本」当成「第 j 条样本」，
训练集与验证集同时错位——而脚本照常退出 0、照常导出 bundle、照常打印摘要。

注意这里的判据是**逐条对拍**，不是「训练准确率够高」：后者挡不住错位，
因为一个只在类内打乱的置换仍然能训出准确率很高的头。
"""

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import numpy as np

sys.path.insert(0, str(Path(__file__).parent))
import train  # noqa: E402

SAMPLE_COUNT = 40
VAL_FRAC = 0.2
SEED = 0


def _completion_of(index: int) -> str:
    return train.COMPLETION_LABELS[index % len(train.COMPLETION_LABELS)]


def _response_of(index: int) -> str:
    return train.RESPONSE_LABELS[index % len(train.RESPONSE_LABELS)]


def _text_of(index: int, completion: str) -> str:
    """两类各用一个互不相交的字母表，使标签在字符 n-gram 特征上线性可分。"""
    alphabet = "q" if completion == "flush_now" else "z"
    return alphabet * (4 + index % 3) + f"{alphabet}{index}"


def _context(current_text: str) -> dict:
    return {
        "scope": "private",
        "pending_user_fragments": [current_text],
        "recent_turns": [],
        "conversation_active": False,
        "bot_last_asked_question": None,
        "pending_outgoing": False,
        "pending_task": False,
        "addressed_to_agent": False,
        "replies_to_agent": False,
        "has_image": False,
        "has_sticker": False,
        "policy_override": "none",
    }


def _write_dataset(path: Path, count: int = SAMPLE_COUNT) -> None:
    rows = []
    for index in range(count):
        completion = _completion_of(index)
        text = _text_of(index, completion)
        rows.append(
            json.dumps(
                {
                    "schema_version": 2,
                    "current_text": text,
                    "context": _context(text),
                    "labels": {"completion": completion, "response": _response_of(index)},
                    "label_provenance": {
                        "source": "skeleton",
                        "annotator_count": 1,
                        "agreement": 1.0,
                    },
                },
                ensure_ascii=False,
            )
        )
    path.write_text("\n".join(rows) + "\n", encoding="utf-8")


def _feature_matrix(samples) -> np.ndarray:
    contexts = [{"current_text": text, **ctx} for text, ctx, _, _ in samples]
    return np.stack([train.feature_vector(ctx) for ctx in contexts])


def _split(count: int):
    """复现 `main()` 里的切分：`perm` 是该 rng 的第一次抽样。"""
    n_val = max(1, int(count * VAL_FRAC))
    perm = np.random.default_rng(SEED).permutation(count)
    return perm[n_val:], perm[:n_val]


def _read_completion_head(bundle_dir: Path):
    """按 `export_bundle` 的二进制布局读回 completion 头。"""
    raw = np.frombuffer((bundle_dir / "turn_gate.bin").read_bytes(), dtype="<f4")
    dim = train.FEATURE_DIM
    classes = len(train.COMPLETION_LABELS)
    weights = raw[: dim * classes].reshape(dim, classes).T
    bias = raw[dim * classes : dim * classes + classes]
    return weights, bias


class TrainAlignmentTest(unittest.TestCase):
    """特征行与标签必须逐条同源。"""

    def _run_recording(self, tmp: Path):
        """跑一遍真正的 `main()`，记下它实际交给训练/校准的矩阵。"""
        data = tmp / "dataset.jsonl"
        out = tmp / "bundle"
        _write_dataset(data)

        train_calls, calib_calls = [], []
        real_train_head = train.train_head
        real_calibrate = train.calibrate_thresholds

        def recording_train_head(X, y_onehot, *args, **kwargs):
            train_calls.append((np.array(X, copy=True), np.array(y_onehot, copy=True)))
            return real_train_head(X, y_onehot, *args, **kwargs)

        def recording_calibrate(W, X_val, y_val, labels):
            calib_calls.append((np.array(X_val, copy=True), np.array(y_val, copy=True), labels))
            return real_calibrate(W, X_val, y_val, labels)

        with mock.patch.object(train, "train_head", recording_train_head), mock.patch.object(
            train, "calibrate_thresholds", recording_calibrate
        ), contextlib.redirect_stdout(io.StringIO()):
            code = train.main(["--data", str(data), "--out", str(out), "--seed", str(SEED)])

        self.assertEqual(code, 0, "训练脚本应当正常退出")
        samples = train.load_dataset(data)
        return samples, train_calls, calib_calls

    def test_train_head_gets_each_samples_own_features(self):
        with tempfile.TemporaryDirectory() as raw_tmp:
            samples, train_calls, _ = self._run_recording(Path(raw_tmp))

        X = _feature_matrix(samples)
        train_all, _ = _split(len(samples))
        self.assertEqual(len(train_calls), 2, "completion / response 两个头各训练一次")

        for call_index, (label_pick, labels) in enumerate(
            ((lambda s: s[2], train.COMPLETION_LABELS), (lambda s: s[3], train.RESPONSE_LABELS))
        ):
            in_train = set(train_all.tolist())
            expected_idx = [i for i in range(len(samples)) if label_pick(samples[i]) and i in in_train]
            expected_X = X[expected_idx]
            expected_y = [labels.index(label_pick(samples[i])) for i in expected_idx]

            captured_X, captured_y = train_calls[call_index]
            self.assertTrue(
                np.array_equal(captured_X, expected_X),
                f"第 {call_index} 个头的特征行与标签错位："
                f"应当取 X{expected_idx} 这些行，实际取到别的行",
            )
            self.assertEqual(
                list(np.argmax(captured_y, axis=1)),
                expected_y,
                f"第 {call_index} 个头的标签顺序与特征行不对应",
            )

    def test_calibration_gets_each_validation_samples_own_features(self):
        with tempfile.TemporaryDirectory() as raw_tmp:
            samples, _, calib_calls = self._run_recording(Path(raw_tmp))

        X = _feature_matrix(samples)
        _, val_all = _split(len(samples))
        self.assertEqual(len(calib_calls), 2, "completion / response 两次阈值校准")

        for call_index, (label_pick, labels) in enumerate(
            ((lambda s: s[2], train.COMPLETION_LABELS), (lambda s: s[3], train.RESPONSE_LABELS))
        ):
            in_val = set(val_all.tolist())
            expected_idx = [i for i in range(len(samples)) if label_pick(samples[i]) and i in in_val]
            expected_X = X[expected_idx]
            expected_y = [labels.index(label_pick(samples[i])) for i in expected_idx]

            captured_X, captured_y, captured_labels = calib_calls[call_index]
            self.assertEqual(captured_labels, labels)
            self.assertTrue(
                np.array_equal(captured_X, expected_X),
                f"第 {call_index} 次校准的特征行与标签错位",
            )
            self.assertEqual(list(captured_y), expected_y)


class TrainPipelineTest(unittest.TestCase):
    """修好对齐之后，管线本身仍然要能真的学到东西。"""

    def test_pipeline_learns_class_separable_labels(self):
        with tempfile.TemporaryDirectory() as raw_tmp:
            tmp = Path(raw_tmp)
            data = tmp / "dataset.jsonl"
            out = tmp / "bundle"
            _write_dataset(data)
            with contextlib.redirect_stdout(io.StringIO()):
                code = train.main(["--data", str(data), "--out", str(out), "--seed", str(SEED)])
            self.assertEqual(code, 0)

            samples = train.load_dataset(data)
            X = _feature_matrix(samples)
            weights, bias = _read_completion_head(out)
            predicted = np.argmax(X @ weights.T + bias, axis=1)
            truth = np.array([train.COMPLETION_LABELS.index(s[2]) for s in samples])

            accuracy = float((predicted == truth).mean())
            self.assertGreaterEqual(
                accuracy, 0.95, f"可线性分离的合成数据只训到 {accuracy:.2%}，管线没有正常学习"
            )


if __name__ == "__main__":
    unittest.main()

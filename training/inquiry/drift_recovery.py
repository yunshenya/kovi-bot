"""Retrospective control only. The lab marks the recovery boundary after live actions."""
import numpy as np
import torch

from audit import check
from drift_data import QUOTES
from drift_evaluate import head
from drift_metrics import draws, group, interval, summarize
from drift_replay import choose, verify_choice
from plan_train import quoted
from replay import mask
from train import encode


def prior_scores(clusters, reset):
    # Include every encounter, even those with no subsequent inquiry.
    sizes = np.array(list(map(len, clusters)))
    losses = np.zeros((len(clusters), 3))
    for j, rows in enumerate(clusters):
        frozen = rows[0]["prior"]["trust"]
        for r in rows:
            p = np.array([r["prior"]["trust"], frozen, reset])
            losses[j] += (p-r["passed"])**2
    scores = losses.sum(0)/sizes.sum()
    weights = draws([s[0]["stream"] for s in clusters])
    samples = (weights @ losses)/(weights @ sizes)[:, None]
    names = ("dynamic", "frozen", "reset")
    paired = {name: interval(scores[0]-scores[i], samples[:, 0]-samples[:, i])
              for i, name in enumerate(names) if i}
    return dict(zip(names, scores.tolist(), strict=True), paired=paired)


@torch.no_grad()
def recovery(streams, model):
    """Keep the last drift-era prior fixed, irrespective of its learning flag."""
    clusters = []
    batch = []
    for stream in streams:
        segment = group(stream, "return")
        if not segment:
            continue
        snapshot = segment[0]["prior"]
        history = snapshot["belief"]+snapshot["local"]
        rows = []
        for i, r in enumerate(segment):
            if not r["passed"]:
                # Add counterfactual decisions only to private copies.
                r = dict(r, runs=[run.copy() for run in r["runs"]])
                batch.append((r, history, i == 0))
            rows.append(r)
        clusters.append(rows)
    check(batch, "no recovery failures")
    gain, option, cause = (head(model, name, n) for name, n in (("gain", 3), ("option", 3), ("cause", 15)))
    for offset in range(0, len(batch), 5000):
        part = batch[offset:offset+5000]
        x = encode([r for r, _, _ in part])
        h = torch.tensor([history for _, history, _ in part])
        inputs = torch.cat((x, h[:, None].expand(-1, 7, -1)), -1)
        gains = gain(inputs).tolist()
        peak, label = (cause(inputs)/model["temperature"]).softmax(-1).max(-1)
        peak, label = peak.tolist(), label.tolist()
        for index, prices in enumerate(QUOTES.values()):
            bonuses = option(quoted(inputs, torch.tensor(prices)/100)).tolist()
            for j, (r, _, first) in enumerate(part):
                run = r["runs"][index]
                check(run["prices"] == prices, "recovery quote mismatch")
                path = choose(gains[j], bonuses[j], prices, model["reserve"])
                k = mask(path)
                prediction, confidence = label[j][k]+1, peak[j][k]
                threshold = model["threshold"]
                if first:
                    verify_choice(run["dynamic"], path, prediction, confidence, threshold)
                claim = prediction if threshold < 1. and confidence >= threshold else None
                run["frozen"] = dict(path=path, prediction=prediction, confidence=confidence, cause=claim)
    names = ("dynamic", "frozen", "reset")
    schedules = {name: summarize(clusters, "return", i, names=names) for i, name in enumerate(QUOTES)}
    return dict(streams=len(clusters), events=sum(map(len, clusters)),
                prior=prior_scores(clusters, streams[0][0]["prior"]["trust"]), schedules=schedules)

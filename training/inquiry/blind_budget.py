"""Learn the future demand for paid observations on independent streams."""
import torch

from audit import PRICES
from blind_features import augment
from plan_train import buy, hits, quoted
from train import encode

# Opportunity cost in multiples of each quoted price, in hundredths.
PREMIUM = (0, 5, 10, 15, 20, 30, 40, 50, 65, 80, 100, 125, 150, 200, 300, 400,
           500, 600, 700, 850, 1000, 1250, 1800, 4000)


def curve(rows, gain, option, reserve, cents):
    x, outcomes = encode(rows), hits(rows)
    net = gain(x)
    costs = torch.tensor(cents)
    bonus = option(quoted(x, costs/100)).clamp_min(0.)-reserve
    bits = torch.tensor([1, 2, 4])
    available = x[:, bits, :3] == 0
    index = torch.arange(len(x))
    demand, rewards = [], []
    for premium in PREMIUM:
        price = costs*(100+premium)/10000
        first = buy(net[:, 0]+bonus-price)
        second = buy((net[:, bits]-price).masked_fill(~available, -torch.inf))
        mask = first | (second*(first[:, None] == bits)).sum(-1)
        spend = ((mask[:, None] & bits != 0)*costs).sum()
        demand.append(int(spend))
        rewards.append(int((outcomes[index, mask]-outcomes[:, 0]).sum())*100-int(spend))
    return demand, rewards


@torch.no_grad()
def fit(streams, observer, gain, option, reserve):
    # Count successes too: the pacing clock advances even on free devices.
    rows = augment(streams, observer, False)
    budget = dict(events=sum(map(len, streams)), premium=PREMIUM)
    rewards = {}
    for quote in ("standard", "costly"):
        budget[quote], rewards[quote] = curve(rows, gain, option, reserve, PRICES[quote])
    return budget, rewards

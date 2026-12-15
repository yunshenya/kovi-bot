"""Match the new tracking and acquisition policies to their frozen controls."""
from balance_data import NAMES
from blind_evaluate import outcomes
from blind_metrics import summarize as forecasts

TRACKERS = ("balanced", "adaptive", "local", "slow")


def summarize(streams):
    """Score beliefs before each receipt and actions after every initial failure."""
    return dict(tracking=forecasts(streams, TRACKERS), **outcomes(streams, NAMES, detailed=True))

# SPDX-License-Identifier: GPL-3.0-only
"""Separate, hand-authored contrast sets. This module is never imported by training."""
import argparse
from collections import Counter
from pathlib import Path

import torch
from safetensors.torch import load_file

from data import DEV, ENGAGE, QUIET, TRAIN, WAIT, WINDOW, Line, Sample, dialogues
from train import Policy, SEEDS, TRAIN_ROUNDS, chars, encode


def exploratory():
    groups = []

    def add(group, target, *lines, idle=2600):
        groups.append((group, Sample(lines, idle, target)))

    for text in (
        "哈喽小芸", "中午好呀", "好久没找你啦", "晚上好噢", "嗨，忙完了嘛", "今天过得还好不",
        "刚在地铁上看到一只小狗", "我有点想家了", "给你看个有趣的东西", "我有话想和你聊",
        "这周有空一起吃点啥吗", "我最近状态不是很好", "总算放假啦", "我刚从医院回来",
        "这会儿方便说话不", "还有后续么？", "你说的等一下到底是多久", "她说“让我讲完”该怎么接",
        "上次没说完的故事还有吗？", "“等我发完”这几个字用日语怎么写？",
    ):
        add("open", ENGAGE, Line(text))
    for text in (
        "你先稍等片刻", "稍等我一会儿", "我还没打完这一段", "等我把后面说完",
        "听我把这段话讲完好吗？", "稍微等等我", "话还没说完呀", "我先说两句，",
        "这事得从上周说起：", "刚才我想说的是……",
    ):
        add("pause", WAIT, Line(text))
    for text in ("哈哈哈哈哈～", "😂🤣😂", "嗯嗯好", "收到收到", "谢啦谢啦", "清楚了哈"):
        add("close", QUIET, Line(text))
    for text in ("今天真的好累……", "我这几天一点都不开心…", "我好像又失眠了...", "我心里很乱……"):
        add("expiry", WAIT, Line(text))
        add("expiry", ENGAGE, Line(text), idle=19000)

    def peer(text, gap=0):
        return Line(text, False, False, gap)

    def me(text, gap=1900):
        return Line(text, True, False, gap)

    for topic, question, statement in (
        ("说点开心的吧", "还想知道后来发生了什么吗？", "后来我们就各自回家了。"),
        ("今天看到只小狗", "要看看我家那只吗？", "我家那只已经睡着了。"),
        ("我刚好在附近", "要不顺便上来坐坐？", "我也正好要出门。"),
        ("昨天的书看完了", "想让我再推荐一本吗？", "我最喜欢最后一章。"),
        ("明天没什么安排", "有兴趣一起逛书展吗？", "那我就自己去逛书展啦。"),
    ):
        first = peer("刚歇下来")
        middle = peer(topic, 3100)
        for response in ("嗯嗯", "好呀", "好的"):
            last = Line(response, gap=1100)
            # Same multiset, same roles, same clocks; only two earlier utterances swap.
            add("order", ENGAGE, first, me(statement), middle, me(question), last)
            add("order", QUIET, first, me(question), middle, me(statement), last)
    for text, reply, follow in (
        ("在嘛？", "在看手机呢，怎么啦？", "你在不在呀？"),
        ("在不在？", "在的，你讲。", "你在吗？"),
        ("有人吗？", "嗯，在这里呢。", "还在不在？"),
        ("你在吗？", "刚回家，你说吧。", "在嘛？"),
        ("还在吗？", "在呀，等你呢。", "在不在？"),
    ):
        for gap in (230, 1600, 5200, 15500):
            add("timing", QUIET if gap < 2000 else ENGAGE, peer(text), me(reply), Line(follow, gap=gap))
        add("followup", ENGAGE, peer(text), me(reply), Line(follow + "我想找你说个事", gap=420))
        add("followup", ENGAGE, peer(text), me(reply), Line("我有点着急，能现在聊聊吗", gap=800))
    for intro, tail in (
        ("在去车站的路上，", "遇到以前的班主任啦"),
        ("你先等我一会儿", "好啦，照片找到了"),
        ("这周过得很难熬，", "你愿意听我说说嘛"),
        ("我说的是那本书，", "就是你上周发过来的那本"),
    ):
        add("burst", ENGAGE, Line(intro), Line(tail, gap=840))
    return groups


def diagnostic():
    """Frozen after the exploratory suite. Vary topics, word choice and both clocks."""
    groups = []

    def add(group, target, *lines, idle=2100):
        groups.append((group, Sample(lines, idle, target)))

    for text in (
        "嗨嗨，晚上好", "早呀小伙伴", "午安呀", "好久不见啦", "你那边还下雨吗",
        "我刚到宿舍", "刚才在公交上睡着了", "今天遇到好多事啊", "有件事想听听你的意见",
        "我快累趴了", "我有个好消息要告诉你", "明天要一起出门逛逛不", "陪我说几句话呗",
        "刚从面试的地方出来", "我终于做完作业啦", "晚点一起去吃面不",
    ):
        add("opening", ENGAGE, Line(text))
    for text in (
        "我接着说，", "这件事讲起来有点长……", "请你先等两秒", "先别急着说呀",
        "能让我讲完这个故事吗？", "等我把前因后果讲清楚", "让我把下一段也发过来", "我还没有说完呢",
    ):
        add("waiting", WAIT, Line(text))
    for text in (
        "你那句“等等我”指什么？", "她说“先别急着讲”，怎么理解？",
        "听我说完用英语怎么表达？", "“我还没讲完”这样的说法礼貌吗？",
        "你后来把那件事情讲完没有", "这台机器怎么每隔几秒就要等一会儿？",
    ):
        add("mention", ENGAGE, Line(text))
    for text in ("我有些难过……", "这周真的很累…", "我好久没睡好了...", "真的好烦……", "我都想家了…"):
        add("expiry", WAIT, Line(text))
        add("expiry", ENGAGE, Line(text), idle=19240)
    # Each pair has identical words, roles and timestamps. Swapping two lines flips the label.
    for topic, question, statement in (
        ("晚上想吃面", "要我把店名发给你吗？", "他们周四才开门呢。"),
        ("刚在阳台上看星星", "想听一段关于星星的故事吗？", "我这儿今晚看不见星星。"),
        ("我忘记带书了", "需要我给你拿过来吗？", "书还放在桌上呢。"),
        ("今天人有点多", "要不陪你去旁边坐会儿？", "我先去那边排队了"),
        ("明天轮到我发言", "想一起练习一遍吗？", "我记下你的安排了。"),
    ):
        for response in ("嗯嗯", "好的", "行"):
            a = Line("你听我说件好玩的事", False, False)
            b = Line(topic, False, False, 2900)
            q = Line(question, True, False, 2150)
            t = Line(statement, True, False, 2150)
            last = Line(response, gap=740)
            add("order", ENGAGE, a, t, b, q, last, idle=2100)
            add("order", QUIET, a, q, b, t, last, idle=2100)
        add("late", QUIET, b, t, Line("嗯嗯", gap=540), idle=19400)
        add("late", ENGAGE, b, q, Line("嗯嗯", gap=540), idle=19400)
    for opening, reply, again in (
        ("在吗？", "在的，刚吃完饭。", "还在不在呀？"),
        ("你还在不在？", "在这儿呢。", "你在嘛？"),
        ("在不在", "嗯，在呀。", "你在么"),
        ("你在么？", "在啊，你找我？", "在吗？"),
        ("在嘛", "刚过来，我在。", "在不在？"),
    ):
        first = Line(opening, False, False)
        answer = Line(reply, True, False, 1570)
        for delay in (360, 1300, 7500, 18000):
            add("timing", QUIET if delay < 2000 else ENGAGE, first, answer, Line(again, gap=delay))
        add("new", ENGAGE, first, answer, Line(again + "我有件急事", gap=320))
        add("new", ENGAGE, first, answer, Line(again, gap=460), Line("我找到钥匙了", gap=260))
    return groups


def heldout():
    """Final contrast set, kept separate from the two exploratory suites."""
    rows = []

    def add(group, target, *lines, idle=2420):
        rows.append((group, Sample(lines, idle, target)))

    for text in (
        "芸汐，忙不忙呀", "小芸晚上好呀～", "哈啰，好久不见！", "下雨了，你带伞了没",
        "又来找你玩啦", "刚刚总算挤上车了", "陪我聊两句好不好", "有人陪我复习吗",
        "我明天早上就要出发啦", "你要不要看我们家的仓鼠", "我想和你商量个事情",
        "喂喂，能听见不", "今天想去吃烧烤，有空不", "我又忘了带钥匙", "小芸睡着了嘛",
        "终于到周末了耶", "我刚才发的东西你收到了吗", "能接着讲上回的故事么",
    ):
        add("opening", ENGAGE, Line(text))
    for text in (
        "心里堵得慌", "我最近总觉得特孤独", "我连着两晚都没睡好", "心情有点低落",
        "我今天好难熬啊", "刚跟最好的朋友吵了一架", "我刚才偷偷哭了", "你能陪我待一会儿么",
        "被批评了，好委屈", "感觉什么都干不好", "我好想家啊", "最近真的很想见你",
    ):
        add("sharing", ENGAGE, Line(text))
    for text in (
        "我还有几个字没打完", "我话才说了一半，", "你先听我把整件事讲完再说",
        "等我找找刚才那张图", "别急啊，让我把这段写完", "我还要发一条，等下",
        "能不能等我一小会再回", "我还有两句话，先听我说完", "等等我打字有点慢",
        "我补充一下刚才的事：", "关于昨天说的那个问题……", "可不可以先让我说完呀",
    ):
        add("waiting", WAIT, Line(text))
    for text in (
        "放映结束以后还要等多久呀", "他说要我等一等是啥意思", "你昨天的报告弄完了没",
        "你说的那个等一下，是多长时间啊？", "如果我一直等下去会怎么样", "刚才那部片子你看完了吗",
        "为什么它每次启动都得等半分钟", "我说完啦，你怎么看", "昨天你把睡前故事讲完了么",
        "坐地铁是不是还要等几分钟啊", "她刚讲完，轮到你了", "你愿意听我把这件事说完吗？",
    ):
        add("mention", ENGAGE, Line(text))
    for text in ("我其实有点担心…", "最近家里事太多了……", "真的很想你们...", "这两天没什么精神……"):
        add("expiry", WAIT, Line(text))
        add("expiry", ENGAGE, Line(text), idle=19600)
    for intro, tail in (
        ("等下我组织下思路", "其实是我有点害怕明天的面试"),
        ("再给我一点时间", "好了我把消息整理清楚了，你帮我看看"),
        ("我今天走错楼了，", "还以为搬家了呢"),
        ("刚刚说的那个人啊，", "就是前天陪我去看电影的朋友"),
        ("等等我给你找下", "找到了，一会儿给你看可以吗"),
        ("最近好想放个假", "要不要下周去爬山"),
    ):
        add("burst", ENGAGE, Line(intro), Line(tail, gap=1280))
    for topic, question, statement in (
        ("刚买了几袋咖啡豆", "想看看我平时怎么冲的吗？", "这包我喝过了，挺香的。"),
        ("我明天要早起", "要我给你讲个睡前故事不？", "我也准备睡了，晚安。"),
        ("准备买双鞋", "还想看看我选的那双吗", "那双我已经买了。"),
        ("我最近在练吉他", "要不要我发一份练习谱？", "我最喜欢那首曲子啦。"),
        ("昨天去看了展览", "我再说点画家的经历好不好？", "我也很喜欢他的画。"),
        ("我第一次来这里", "想让我介绍附近的餐馆吗？", "我也刚来没几天。"),
    ):
        intro = Line("我回来啦，刚才有点事", False, False)
        middle = Line(topic, False, False, 3400)
        q = Line(question, True, False, 2300)
        s = Line(statement, True, False, 2300)
        for text in ("嗯", "好啊", "嗯嗯"):
            tail = Line(text, gap=1230)
            add("order", ENGAGE, intro, s, middle, q, tail)
            add("order", QUIET, intro, q, middle, s, tail)
        add("late", ENGAGE, intro, s, middle, q, Line("行呀", gap=1050), idle=20800)
        add("late", QUIET, intro, q, middle, s, Line("行呀", gap=1050), idle=20800)
    for opening, reply, ping in (
        ("你在吗", "刚到，怎么啦？", "还在嘛？"),
        ("你还在嘛", "嗯，我在，刚忙好", "你在不在"),
        ("在不在呀？", "在呀，你说。", "有人吗？"),
        ("你在不在？", "在的，我听着呢。", "在吗在吗"),
        ("在吗？", "在呢，刚看见。", "你还在吗？"),
    ):
        peer = Line(opening, False, False)
        me = Line(reply, True, False, 1800)
        for delay in (490, 1690, 6200, 21100):
            add("timing", QUIET if delay < 2000 else ENGAGE, peer, me, Line(ping, gap=delay))
        add("new", ENGAGE, peer, me, Line(ping + "我需要你帮我一下", gap=450))
        add("new", ENGAGE, peer, me, Line(ping, gap=480), Line("我坐过站了怎么办", gap=320))
    return rows


def closing_dialogues():
    """Synthetic probes. Keep the last message, token multiset and clock fixed in each swap."""
    rows = []

    def add(group, target, *lines):
        rows.append((group, Sample(lines[-WINDOW:], 1780, target)))

    for repeated, (subject, reply, closing) in zip(("晚安", "拜拜", "晚安呀", "明天见"), (
        ("刚画完一幅水彩", "我最喜欢那块蓝。", "好啦，晚安，祝你做个美梦。"),
        ("看完电影刚下车", "我刚才也在坐车。", "那就明儿聊，先睡吧。"),
        ("我收拾好书架了", "整整齐齐看着就舒服。", "说好了，这句之后不回啦。"),
        ("小狗终于趴下了", "它刚刚还活蹦乱跳的。", "那你也早些休息，晚安呀。"),
    ), strict=True):
        topic = Line(subject, False, False, 3900)
        response = Line(reply, True, False, 2100)
        leaving = Line("我得关灯了，明早要赶车", False, False, 3900)
        goodbye = Line(closing, True, False, 2100)
        for text in ("晚安", "晚安～", "拜拜", "明天见呀"):
            tail = Line(text, gap=3110)
            add("swap", QUIET, topic, response, leaving, goodbye, tail)
            add("swap", ENGAGE, leaving, goodbye, topic, response, tail)
            add("extra", QUIET, topic, goodbye, Line("充电线放床边哦。", True, False, 1500), tail)
            add("later", ENGAGE, topic, goodbye, Line(text, gap=86400000))
        for text in (
            "还醒着没，我有个事", "我躺了一会儿还是睡不着", "你怎么又回复啦", "给我说声晚安呗",
            "晚安，能顺便帮我设个明早的提醒吗", "检查一下现在的磁盘用量", "昨晚那张照片在哪儿拍的？",
            "「晚安」用英文怎么讲", "再给我唱一小段", "我还是想聊聊今天的事",
        ):
            add("reopen", ENGAGE, topic, goodbye, Line(text, gap=3100))
        for text in ("等一下我还有半段要打", "稍等，话没讲完呢"):
            add("pause", WAIT, topic, goodbye, Line(text, gap=2780))
        series = [topic, goodbye]
        for i in range(8):
            add("repeat", QUIET, *series, Line(repeated, gap=4520 + 100 * i))
            series.append(Line(repeated, False, False, 4520 + 100 * i))
        add("reopen", ENGAGE, *series, Line("说真的，忽然有点心慌，能聊聊吗？", gap=2400))
    return rows


def media_dialogues():
    """Keep the dialogue and timing identical when toggling the attachment."""
    rows = []
    for topic, reply, caption in (
        ("小票我发你了", "已经帮你整理好了。", "嗯"),
        ("栀子花开了呀", "那边开得好茂盛啊。", "好"),
        ("我们在路口集合", "我看见你们的车啦。", "好的"),
        ("刚裁好了尺寸", "这一张我留好了。", "收到"),
    ):
        history = (Line(topic, unread=False), Line(reply, True, False, 2540))
        for media, target in ((False, QUIET), (True, ENGAGE)):
            tail = Line(caption, gap=2250, has_media=media)
            rows.append(("attachment" if media else "plain", Sample((*history, tail), 1560, target)))
        for text, group, target in (
            ("等我，剩下几张还在发", "pause", WAIT),
            ("和前面那张比哪个好？", "question", ENGAGE),
        ):
            tail = Line(text, gap=2250, has_media=True)
            rows.append((group, Sample((*history, tail), 1560, target)))
    return rows


def identity(sample, known):
    # Compare what the text encoder can distinguish. Ignore actors, unread flags and clocks.
    return tuple(
        tuple(char if char in known else None for char in chars(line.text))
        for line in sample.history
    )


def load(path):
    torch.set_num_threads(2)
    weights = load_file(path)
    vocab = list(map(chr, weights["0.vocab"].tolist()))
    members = torch.nn.ModuleList([Policy(vocab) for _ in SEEDS])
    members.load_state_dict(weights)
    members.eval()
    assert all(torch.equal(net.vocab, members[0].vocab) for net in members)
    return members, vocab


@torch.no_grad()
def predict(members, batch, mode=""):
    ids = torch.arange(len(batch[-1]))
    return torch.stack([net(batch, ids, mode) for net in members]).mean(0)


@torch.no_grad()
def evaluate(path, show_errors, regression):
    members, vocab = load(path)
    if regression:
        print("Exploratory only. Some cases can overlap with training.")
        for suite in (exploratory, diagnostic):
            print(suite.__name__)
            score(members, vocab, suite(), show_errors)
        return
    previous = dialogues(TRAIN, TRAIN_ROUNDS, 2718) + dialogues(DEV, 52, 2719)
    previous.extend(s for _, s in exploratory() + diagnostic())
    known = set(vocab)
    seen = {identity(s, known) for s in previous}
    for suite in (heldout, closing_dialogues, media_dialogues):
        rows = suite()
        reserved = {identity(s, known) for _, s in rows}
        overlap = reserved & seen
        if overlap:
            raise ValueError(f"held-out dialogue reused: {overlap}")
        print(suite.__name__)
        score(members, vocab, rows, show_errors)
        seen.update(reserved)


def score(members, vocab, rows, show_errors):
    groups, cases = zip(*rows)
    assert len(set(cases)) == len(cases)
    batch = encode(cases, vocab)
    for mode in ("", "attention", "last", "clock"):
        logits = predict(members, batch, mode)
        assert torch.isfinite(logits).all()
        prediction = logits.argmax(-1)
        ok = prediction == batch[-1]
        counts = Counter(group for group, good in zip(groups, ok) if good)
        scores = " ".join(f"{k}={counts[k]}/{n}" for k, n in Counter(groups).items())
        print(f"{mode or 'full'} {int(ok.sum())}/{len(ok)} {scores}")
        if not mode:
            print("confusion [quiet, wait, engage]", torch.bincount(
                batch[-1] * 3 + prediction, minlength=9).view(3, 3).tolist())
            # This isolates default uncertainty handling. Real rooms also have trust and budget.
            first, second = logits.softmax(-1).topk(2, dim=1).values.unbind(1)
            routed = torch.where(first - second < 0.45, ENGAGE, prediction)
            matched = routed == batch[-1]
            routed_counts = Counter(group for group, good in zip(groups, matched) if good)
            routed_scores = " ".join(f"{k}={routed_counts[k]}/{n}" for k, n in Counter(groups).items())
            print(f"with default margin {int(matched.sum())}/{len(cases)} {routed_scores}")
            if show_errors:
                for case, guess, action in zip(cases, prediction, routed):
                    if guess != case.target or action != case.target:
                        print(case.target, "->", int(guess), "routed", int(action),
                              [line.text for line in case.history], case.history[-1].gap, case.idle)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("path", type=Path)
    parser.add_argument("--show-errors", action="store_true")
    parser.add_argument("--regression", action="store_true", help="report the two exploratory suites")
    evaluate(**vars(parser.parse_args()))

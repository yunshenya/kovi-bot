# SPDX-License-Identifier: GPL-3.0-only
"""Synthetic dialogues only. The split is by utterance, before any mixing or augmentation."""
from dataclasses import dataclass, replace
from random import Random

QUIET, WAIT, ENGAGE = range(3)
WINDOW = 8
CHARS = 32
DEADLINE = 18_000

# Counterfactuals share a final utterance and clock. Only the dialogue evidence changes.
# No lexical categories, example tags or labels are sent to the inference code.
TRAIN = {
    "open": (
        "哈喽 嗨呀 你好 早安 早啊 早上好 嘿 你好喔 你好哇 早哇 hi helloooo hello hey 👋 嗨嗨 "
        "晚上好 下午好 午好 好久不见 在干嘛呀 你睡了嘛 有空聊聊不 最近如何 有点想你 你忙不忙 你听我说件事 晚上好呀"
    ),
    "share": (
        "刚回到家 我下班啦 今天天气不错 我买了新衣服 窗台落了一只鸟 跟你分享个小秘密 我好累 我有点烦 我好难受 "
        "最近睡得不太好 我刚下课 又见面了 太难了 我回来啦 我在忙 我也一样 我不开心 我想回家 我有话想说 好无聊 想去玩 "
        "能看看不 你说说 你先讲 说说看 你先去吧 你说 我在路上了 你在等谁 我等到了 我想买一个 我想吃饭 我不说了 "
        "我们已经说完了 我等你好久了 我刚讲完 我想跟你聊聊 我还有个问题 我跟你讲个秘密 你看下这张图 好想你的声音 好想放假 "
        "刚才还在忙 你来讲 我应该怎么办 你呢 今天过得一般 我被老板说了 心里怪怪的 好想见你 想吃火锅 我们出去玩吧 "
        "下午有空没 看看这个 刚跑完步 我不想上班 啥时候出发呢 说吧 新买的书真好看 她说她不想等了 我赶上车了 我在学校门口 "
        "我到了 还行 不太好 刚才在洗澡 你继续 你猜猜 好巧啊 我也想去 我其实不太想去 我突然想起来了 这事挺重要的 "
        "可以打电话吗 今天过得好慢 想问个事 我明白你的意思了但是还有疑问"
    ),
    "question": (
        "再讲点什么？ 还有呢？ 然后怎么样了 要不要去看海？ 你到哪了？ 你在看什么呢？ 你还在忙吗 你在做啥？ 你还记得我吗？ "
        "我能问你件事吗 你觉得这样行不行 什么叫等一下？ 问你个事行吗？ 他让我等等是什么意思 怎么让程序等一下再运行？ "
        "“稍等”怎么读？ 他说等我发完是真的吗？ 怎么用英文说先等一会儿？ 为啥还没说完？ 你知道吗？ 你还在线吗，我有点着急 "
        "我可以问件事吗？ 那后来呢？ 怎么啦？ 之后呢？ 你再说说呢？ 你呢？ 啊？ 在吗，能帮个忙吗？ 这下呢？ "
        "还能继续说吗？ 可以问你一个问题不？ 我能问一下吗？ 你在吗？有空看个东西吗 你等等我说的那个人叫什么？"
    ),
    "ack": (
        "嗯 嗯哼 嗯嗯嗯 噢 哦 哦哦 好 好的 好呀 好呀好呀 好哒 好吖 嗯哒 了解啦 知道了呀 收到哦 行啦 好啊好啊 "
        "好哇 噢好 好哦 好吧 行 行吧 行呀 可以 OK ok 收到 明白啦 知道啦 知道了 好嘞 好喔 了解 了解了 好呢 "
        "对 是的 对对"
    ),
    "noise": (
        "哈哈 哈哈哈哈 嘻嘻 hhh 2333 666 笑死 。。。 ！！！ …… [表情] 🤭 👍 😂 😆 🤣 谢谢 "
        "谢啦 谢谢你 辛苦啦 多谢啦 感谢你 收到了哈 就这样吧 行吧晚安 感谢 非常感谢 已阅 明白咯 我懂啦 没事了 懂了"
        " 嘿嘿嘿嘿 哈哈哈哈哈 嗯哈哈 笑死啦 哈哈哈啊 走咯 溜了 先撤咯 我走咯"
    ),
    "pause": (
        "等等 等一下 等会儿 等一会 等会儿吧 等会儿再回我 等会 等下还没完 我需要一会儿 请等一等 等我一下 你等我一下 "
        "先等等 等下 先听我讲完 我没说完 让我说完 等我发完 先听我说完 我还没发完 还没打完 我还没说完啊 先别急 我还要说 "
        "别急着回 等我讲完再答 先等我写完 你先别急着回答 麻烦等一下 稍等一下 稍等 让我想想 请等一下好吗？ "
        "让我说完可以吗？ 等我一下行吗？ 我还没讲完呢 先听完好不好？ 先让我讲完 我还要补充一下 等我两分钟 我还没打好 "
        "等我说完再回复 先别打断我 等我打完字 还没说完呢 能听完再说吗？ 先等等我发下一条 看这个，等我说完"
    ),
    "fragment": (
        "我 你 因为 所以 然后 如果 我想说 我想问一下 但是 我想问 其实 还有 对了 你知道吗 我跟你说 我跟你讲 "
        "我想说的是 话说回来 那个 我觉得 我是说 我刚才， 事情是这样的： 还有一件事， 刚想起来， 我指的是... 就是…… "
        "你听我讲， 我在想， 等等我想想"
    ),
    "ping": "在吗 在嘛 在么 你在吗 你在嘛 你在么 在不在 你在不在 还在吗 还在不在 人在吗 有人吗",
    "asked": (
        "想听下去吗？ 我把照片给你看看？ 你还要听故事吗 你想去吗？ 要我说说看吗？ 我接着说好不好？ 想知道结果吗？ "
        "你要来一杯吗？ 一起玩吗？ 你在等我吗 你想听听么？ 我们再去一次？"
    ),
    "told": (
        "那我先去忙啦。 我已经到家啦 还是下次吧 好的，我知道了。 刚才下了一场大雨。 我今天在看书 那就这样说好啦。 "
        "它刚才跳到床上了。 没事，你放心吧 没关系的 我今天没时间了。 那我先不打扰你啦 我记下来啦。"
    ),
    "answered": "在呢，怎么了？ 我在呀 在，有事吗？ 刚好在看消息。 在哇你说 我来了，怎么啦？ 在的呢。 在，等你说呢。 我听着。",
}
DEV = {
    "open": "哈喽啊 早呀 嘿呀 晚上好哇 好久没聊啦 嗨朋友 👋🏻",
    "share": "我刚出门 小狗在睡觉 我不太舒服 刚才在开会 想去逛书店 今天压力有点大 你接着讲 我到楼下了 想和你分享件事",
    "question": "那你后来呢？ 一起吃个饭？ 你还在吗，我迷路了 “等一下”是几分钟？ 等我一下怎么翻译？ 你说的是哪个？",
    "ack": "嗯嗯 噢噢 好啊 好啦 收到啦 明白了 行的",
    "noise": "哈哈哈 嘿嘿嘿 😂😂 谢谢啦 先走咯",
    "pause": "你等会儿 我还没写完呢 听我说完再回 先让我发完 还有半句没说完 稍等一会儿 等等可以吗？",
    "fragment": "我还想 我是想说， 不过， 我想问你， 那个吧…… 说起来，",
    "ping": "你还在吗 你还在不在 还在嘛 在不在呀",
    "asked": "你想听我说完吗？ 需要我继续讲吗 要不要一起过来？",
    "told": "我会晚点出门。 它把花盆推倒了。 先去洗漱啦",
    "answered": "我在呢，你说吧。 来啦，咋啦？ 我还在呢",
}
assert set(" ".join(TRAIN.values()).split()).isdisjoint(" ".join(DEV.values()).split())


@dataclass(frozen=True)
class Line:
    text: str
    me: bool = False
    unread: bool = True
    gap: int = 0
    has_media: bool = False


@dataclass(frozen=True)
class Sample:
    history: tuple[Line, ...]
    idle: int
    target: int


def dialogues(bank, rounds, seed):
    r = Random(seed)
    paired = Random(seed + 1)
    pools = {k: v.split() for k, v in bank.items()}

    def pick(key):
        return r.choice(pools[key])

    def ping():
        phrase = pick("ping")
        return phrase + r.choice(["", "?", "？", "？", "呀？", "啊"][:4 if phrase.endswith("呀") else 6])

    def combine(*columns):
        return "".join(r.choice(group.split()) for group in columns)

    def reporting():
        intro, detail = r.choice([
            ("我刚才 我刚 今天 下午 她刚刚 我们昨天", "碰见老同学了 刚到家 看了场电影 看见一只猫 听了首老歌 发现一家小店 去图书馆了"),
            ("我想跟你说 我想问你 有空吗想问你 我还想跟你说 我有", "一个问题 个事 一件小事 一个小秘密 一件事情 一些事情"),
            ("我刚才在 你还在 我这会儿在 我正准备去 我刚去", "买菜 看电影 跑步 散心 吃晚饭 开会 上课 洗澡 取快递 接人"),
            ("今天的 刚买的 你分享的 你发的 上回的", "照片好漂亮 书到了 视频太可爱了 点心好好吃 故事真有意思"),
            ("我 我其实 我今天 最近我 我现在", "有点累 很想你 不太开心 不想出门 想聊天 不知道怎么说 需要你陪我 想找人说说话 不想等了 准备好了"),
        ])
        return combine(intro, detail) + r.choice(["", "", "", "。", "呢", "呀", "啊"])

    def invitation():
        return combine("我们 想不想 好想 要不要 要不要一块 要不要一起 你想 你想不想 要不 等下 陪我 一起 下次我们",
                       "吃饭 出门 散散心 走走 玩会儿 出去 吃点东西 去公园 坐会儿 出来玩 逛街 聊天 来杯茶 看电影 打个电话 跑两圈 下楼 喝两杯 散会儿步 遛狗")

    samples = []
    for _ in range(rounds):
        # Dialogue length, stale exchanges, typing delay and casing are nuisances.
        history = []
        for _ in range(r.choice([0, 0, 0, 1, 1, 2, 3])):
            prompt, response = r.choice([("share", "asked"), ("open", "asked"), ("question", "told"), ("ping", "answered"), ("ack", "told")])
            history.extend([
                Line(pick(prompt), False, False, r.randint(300, 80000)),
                Line(pick(response), True, False, r.randint(400, 7000)),
            ])
        before = r.choice([r.randint(0, 3500), r.randint(0, 3500), r.randint(3501, DEADLINE - 1)])
        # A delayed worker can see *any* type of utterance at the deadline.
        # Vary that clock independently from the user-to-user timing of each pair.
        idle = r.choice([before, before, before, DEADLINE])
        gap = r.choice([r.randint(0, 2000), r.randint(2001, 17000), r.randint(20000, 220000)])
        latency = r.randint(300, 16500)

        def add(target, *entries, wait=idle):
            rows = (history + list(entries))[-WINDOW:]
            first, *rest = rows
            samples.append(Sample((replace(first, gap=0), *rest), wait, target))

        def incoming(text, elapsed=gap):
            return Line(text, gap=elapsed)

        def read(text):
            return Line(text, False, False, gap)

        def sent(text):
            return Line(text, True, False, latency)

        for category in ("open", "share", "question"):
            text = pick(category)
            add(ENGAGE, incoming(text))
            add(ENGAGE, incoming(text + r.choice(["", "！", "~", "。", "呀", "～"])))
        add(ENGAGE, incoming(ping()))
        if bank is TRAIN:
            content = reporting()
            add(ENGAGE, incoming(content))
            add(ENGAGE, incoming(pick("fragment")), incoming(reporting(), 540))
            add(ENGAGE, incoming(combine("你还记得 你知道 你听说过 你想听听",
                                         "我们上次说的事吗？ 这件事吗？ 那个故事吗？ 刚刚的消息吗？")))
            quote = r.choice(["你说的", "对方发了", "她跟我说", "刚才他说", "朋友问"])
            add(ENGAGE, incoming(quote + "“" + pick("pause") + "”" + r.choice(["怎么回", "是啥意思？", "怎么翻译？", "怎么办呢", "是什么意思"])))
            add(WAIT, incoming(content + "，" + pick("pause") + r.choice(["", "。", "啊", "呀"])))
            request = combine("先 你先 麻烦 请 能不能 可以 你能不能 能否", "等我 稍等 等一下 听我说完 让我讲完 等等 等会儿 等一会儿 等我发完")
            add(WAIT, incoming(request + r.choice(["", "嘛", "好不好？", "呀", "。", "吧"])))
            add(ENGAGE, incoming(combine("你 那你 你先 要不你 要不然你", "接着说 讲讲 继续说 讲个故事 说说看 发一个 先回家 说说你的想法 回家吧")))
            add(QUIET, incoming(r.choice(["哈", "呵", "嘻", "嘿", "😂", "🤣", "。", "！", "6"]) * r.randint(2, 8) + r.choice(["", "。", "!", "~", "～"])))
            add(QUIET, incoming(combine("懂了 好的 辛苦了 谢谢啦 好 了解 明白 哈哈 嗯 收到",
                                        "啦 啊 呀 哈 ～ 。 ! ~")))
            moving = combine("我才 刚才我 我刚刚 我今天 他之前 我刚才 她刚 我刚",
                             "从 打从",
                             "公司 学校 超市 医务室 地铁站 图书馆 车站 诊所 楼下 小区 外地 办公室 教室 商场 食堂 公园")
            add(ENGAGE, incoming(moving + r.choice(["回来了", "出来", "回来", "回来啦", "回家啦"])))
            task = r.choice(["照片传完", "这段发完", "这句话讲完", "故事讲完", "东西传好", "这件事说清楚",
                             "最后几句说完", "事情讲明白", "这几张图发完", "剩下的字打完", "经过说完", "后半句打完"])
            hold = r.choice("等我 先等我 你等我 让我 麻烦等我 先让我".split()) + "把" + task
            add(WAIT, incoming(hold + r.choice(["", "", "呀", "好么？", "好吗", "再回答", "再回", "行吗？"])))
            add(ENGAGE, incoming("他说“" + hold + "”，这句话怎么理解？"))
            add(ENGAGE, incoming("我已经把" + task + r.choice(["啦", "了", "了。", "了，你说吧"])))
            add(ENGAGE, incoming(combine("我有件事 我有句话 我有个问题 我有个想法 我有个故事 有个消息 有个秘密",
                                         "想问你 想和你说 想告诉你 要和你分享 想跟你讲 想和你聊聊")))
        add(QUIET, incoming(pick("noise")))
        add(QUIET, incoming(pick("noise") + r.choice(["!", "。", "~"])))
        pause = incoming(pick("pause"))
        add(WAIT, pause)
        add(WAIT, pause, wait=DEADLINE)
        add(WAIT, incoming(pick("fragment")))
        add(WAIT, incoming(pick("share")), incoming(pick("pause"), 520))
        add(ENGAGE, pause, incoming(pick("share"), 3300))
        add(ENGAGE, incoming(pick("fragment")), incoming(pick("share"), 650))
        add(ENGAGE, incoming(pick("share")), incoming(pick("question"), 720))
        dangling = incoming(pick("share") + r.choice(["…", "……", "...", "，", "："]))
        add(WAIT, dangling, wait=before)
        add(ENGAGE, dangling, wait=DEADLINE)
        ack = incoming(pick("ack") + r.choice(["", "", "", "。", "!", "~", "！"]))
        if not history:
            add(QUIET, ack)
            if bank is TRAIN:
                add(QUIET, incoming(r.choice(["在", "好的呀", "成", "收到了", "记住了"])))
        start = read(pick(r.choice(["share", "open", "question", "ack", "ping"])))
        ask, told = sent(pick("asked")), sent(pick("told"))
        soon = r.randint(0, 9500)
        reply = incoming(ack.text, soon)
        if bank is TRAIN:
            stem = combine("我再讲 我接着讲 我告诉你 我明天讲 我可以讲",
                           "昨天的 那只小狗的 那个姑娘的 咱俩的 他们的 小时候的 小狐狸的",
                           "故事 经历 小秘密 奇遇 事")
            question = r.choice(["吗？", "吗", "么？", "好吗？", "？", "好不好？", "可以吗？"])
            add(ENGAGE, start, sent(stem + question), reply)
            add(QUIET, start, sent(stem + r.choice(["。", "啦", "呀。", "吧", "！"])), reply)
            # Speech from either side can be colloquial and lack sentence punctuation.
            statement = combine("我先去 我打算去 我先 我回家 我准备去 我这会儿去 那我就去",
                                "吃饭 睡觉 上课 开会 打球 做作业 休息 看书 忙 洗澡 工作 出门 买菜 赶车",
                                "了 啦 了啊 啦。 了哈 咯 了哦")
            add(QUIET, start, sent(statement), reply)
            add(QUIET, start, sent(reporting()), reply)
            add(ENGAGE, start, sent(combine("那你 你明天 你过会儿 你现在", "想去吗 想不想来？ 要不要来？ 需要我陪你吗？ 也去么？ 也一起吗")), reply)
            add(ENGAGE, start, sent(pick("question")), reply)
            topic = combine("我再 我接着 我明天 我下次 我现在 那我就",
                            "给你看 给你讲 帮你找 给你发 讲下去 继续 说下去 读给你听")
            add(ENGAGE, start, sent(topic + r.choice(["吗", "吗？", "么", "好不好", "行不行", "好嘛"])), reply)
            add(QUIET, start, sent(topic + r.choice(["啦", "啦。", "吧", "了", "咯", "哦"])), reply)
            offer = invitation()
            add(ENGAGE, incoming(offer))
            add(ENGAGE, incoming(pick("open")), incoming(offer, 490))
            add(ENGAGE, start, told, incoming(offer, 880))
            reversal = combine("不用说了 别急着回 别回 先不聊 你别说 先不要回答 先别回复我",
                               "，不过你现在可以说了 ，算了你先告诉我吧 ，还是回我吧 ，算了你说吧 ，算了还是告诉我好了 ，现在可以回了 ，还是回复一下吧 ，还是说一下 ，算了你回一下 ，还是答一下吧")
            add(ENGAGE, incoming(reversal))
            # 问候、请求和暂停可能共用同一个后缀。让模型同时看到相反的用途。
            request = combine("麻烦你 请你 你先 有空了 看到后 看到的话 现在能不能 麻烦 方便的话 等你有空就",
                              "看看 帮我看 叫我 回我 回答我 回个话 解释 联系我 帮我查 确认 说 讲 帮我想 说说 试",
                              "一下 一下吧 一下呗 一下好吗？ 一下啊 一下呀 下 下吧")
            add(ENGAGE, incoming(request))
            add(ENGAGE, read(ping()), sent(pick("answered")), incoming(request, soon))
            activity = combine("想聊 聊 想听你说 要不聊 一起玩 陪我聊 可以陪我 说 想玩 再坐 玩 想散步",
                               "会儿 一会儿 一会 一会儿吗？ 会儿？ 一下 下嘛 会儿呀")
            add(ENGAGE, incoming(activity))
            add(ENGAGE, incoming(combine("你 你们 你俩 大家 那你",
                                         "一会儿 等会 明天 现在 今晚 中午 晚上 上午 最近 待会儿",
                                         "要干嘛 在忙什么 想吃啥 去哪里 干什么呀 有什么打算 还忙吗 做啥呢")))
            add(ENGAGE, incoming(combine("昨天 今天 刚刚 这会儿 刚才 外面 这边",
                                         "风好大 雨下得很大 好热 有点凉 天气挺好的 太冷了 阳光真好 好舒服 下雪了")))
            add(WAIT, incoming(combine("我 你 我刚才 但是我 然后我 还有我 我本来 我其实",
                                       "想 还想 打算 觉得 还打算 正想 要说 想问 想说")))
            add(WAIT, incoming(combine("等等 稍等 我 这事我 等一下我 我其实",
                                       "有句话 还有句话 有个事 还有点事 还有一段话",
                                       "还没讲完 没打完呢 没发完 没说完呢 还没说完")))
            add(WAIT, incoming(combine("不过 说到这个 其实 我想起来了 还有啊 但是呢 后来 我跟你讲",
                                       "， … ， …… ： ...")))
            add(WAIT, incoming(combine("请稍等 再等 麻烦等 让我等 先等 等我 你能等 你再等",
                                       "一会儿 一会儿吧 会儿呀 一会儿吗？ 会儿？ 一下 下嘛 会儿哈")))
            # Difficult negatives: a new question after 'are you there?' must survive.
            add(ENGAGE, read(ping()), sent(pick("answered")), incoming(offer, soon))
            add(ENGAGE, read(ping()), sent(pick("answered")), incoming(reporting(), soon))
            add(ENGAGE, incoming(reporting()), reply)
        add(ENGAGE, start, ask, reply)
        add(QUIET, start, told, reply)
        add(QUIET, start, ask, incoming(ack.text, r.randint(190000, 360000)))
        add(ENGAGE, start, told, incoming(pick("share"), soon))
        add(ENGAGE, incoming(pick("question")), reply)
        add(QUIET, start, told, read(pick("ack")), reply)
        # Same messages, swapped order. There is no label feature for "last question".
        other = read(pick("share"))
        add(ENGAGE, other, told, start, ask, reply)
        add(QUIET, other, ask, start, told, reply)
        add(ENGAGE, other, told, start, ask, reply, wait=DEADLINE)
        add(QUIET, other, ask, start, told, reply, wait=DEADLINE)
        first, answer = read(ping()), sent(pick("answered"))
        repeated = ping()
        early = r.randint(0, 2700)
        add(QUIET, first, answer, incoming(repeated, early))
        add(ENGAGE, first, answer, incoming(repeated, r.randint(3700, 28000)))
        add(QUIET, first, answer, incoming(repeated, r.randint(2100, 2900)))
        add(ENGAGE, first, answer, incoming(repeated, r.randint(3600, 5200)))
        add(ENGAGE, first, answer, incoming(repeated.rstrip("?？") + "，" + pick("share"), early))
        if bank is TRAIN:
            add(ENGAGE, first, answer, incoming(ping() + reporting(), early))
            follow = combine("你在 还在 你还在 你现在在 你今天在",
                             "加班 工作 忙着 开会 学校 家里 做饭 公司 上班 外面 等我 生气 睡觉 上课",
                             "吗 么 嘛 么？ 吗？ 嘛？ 呀？")
            add(ENGAGE, first, answer, incoming(follow, early))
            add(ENGAGE, first, answer, incoming(combine("我 他 她 他们 小猫 我们 我家小狗",
                                                        "在等你 在看电影 在吃饭 在看书 在路上 在门口 在下楼 在上班 在家 在工作呢"), early))
            hello = r.choice(["嘿", "嘿！", "嗨", "早", "你好", "哈喽", "Hi", "早安", "嘿喂", "hello"])
            add(ENGAGE, incoming(hello + r.choice(["", "", "～", "呢", "呀~", "哦", "哇", "啊", "吖"])))
            add(ENGAGE, first, answer, incoming(repeated, early), incoming(invitation(), 700))
        add(ENGAGE, first, answer, incoming(pick("question"), early))
        add(ENGAGE, read(pick("share")), answer, incoming(repeated, early))
        add(ENGAGE, first, answer, incoming(repeated, early), incoming(pick("share"), 310))
        add(ENGAGE, incoming(ping()), incoming(repeated, early))
        add(ENGAGE, first, answer, incoming(pick("share"), early))
        if bank is TRAIN:
            for label, utterance in contrasts(paired):
                add(label, incoming(utterance))

            # A burst can shift earlier speakers out of the eight-line window.
            # The short answer still belongs to the most recent question or statement.
            def choice(category):
                return paired.choice(pools[category])

            burst = [
                read(choice("ping")), sent(choice("answered")),
                Line(choice("ping"), False, False, paired.randint(0, 1550)),
                Line(choice("question"), False, False, paired.randint(2400, 7500)),
                Line(choice("share"), False, False, paired.randint(120, 1100)),
            ]
            closer = paired.choice(["我听懂了。", "可以呀。", "知道啦。", "好哇", "好的呢。", "我知道啦。", "好，收到。", "我会准时去的。"])
            short = incoming(choice("ack"), paired.randint(100, 4200))
            add(QUIET, *burst, sent(closer), short)
            add(ENGAGE, *burst, sent(choice("asked")), short)
            add(QUIET, *burst, sent(choice("told")), short)
            more = paired.choice(["刚到哦", "有事嘛？", "诶，我在。", "我才看到呢。", "怎么啦，找我呀？", "嗯嗯，怎么啦", "来啦来啦", "听得到。"])
            repeat = choice("ping") + paired.choice(["", "？", "呀", "呢？", "？"])
            add(QUIET, read(choice("ping")), sent(more), incoming(repeat, paired.randint(0, 2550)))
            add(ENGAGE, read(choice("ping")), sent(more), incoming(repeat, paired.randint(4100, 17000)))
            add(ENGAGE, read(choice("ping")), sent(more), incoming(choice("question"), 580))
    samples.extend(partings(bank, rounds, Random(seed + 2)))
    samples.extend(attachments(bank, rounds, Random(seed + 3)))
    # Reserve windows of identical text for evaluation. In training, a repeated
    # closing must still have some different context visible in the window.
    return [
        s for s in dict.fromkeys(samples)
        if len(s.history) < WINDOW or len({line.text for line in s.history}) > 1
    ]


def attachments(bank, rounds, rng):
    """Observe the transport flag only. No payload, URL or platform identifier."""
    if bank is TRAIN:
        titles = (
            "这个 这个呢 照片 上面那张 你看 你看看 你看下 比较一下 两张图 这一个 文件 你猜 "
            "还有这张 看这里 早上拍的 差不多 同一个地方 之前那个 那个 这张呢 这个图案 有意思 这是啥 "
            "[图片] [语音] [表情] 同样的地方 看完告诉我 猫猫 美食 今天的晚霞 相册里找到的"
        )
        holds = "先等我发完 还有一张没发 这张先等等 等一下我还有几张 先别急我还有图 先等一下 这还没发完"
        questions = "刚才那张呢 是什么颜色 这两个有啥区别 看清楚了吗 你再看一眼 你看懂了嘛 哪张拍得好 好看不"
    else:
        titles = "上午拍到的 再给你看看这张 换个角度 你瞧瞧 上周的照片 这是第二份"
        holds = "稍等还有几张没发完 先让我把文件发完 再等等我还得发一份"
        questions = "刚才那张好看吗 里面都有谁 哪一个更清楚呀 这张看得清不"
    for _ in range(rounds):
        idle = rng.randint(0, 4800)
        gap = rng.randint(150, 8500)
        title = rng.choice(titles.split())
        image = Line(title, has_media=True)
        later = replace(image, gap=gap)
        previous = Line(rng.choice(bank["share"].split()), unread=False)
        reply = Line(rng.choice(bank["told"].split()), True, False, gap)
        short = Line(rng.choice(bank["ack"].split()), gap=gap)
        hold = Line(rng.choice(holds.split()), gap=gap, has_media=True)
        follow = Line(rng.choice(questions.split()), gap=gap)
        yield Sample((image,), idle, ENGAGE)
        yield Sample((image, later), idle, ENGAGE)
        yield Sample((image, follow), idle, ENGAGE)
        yield Sample((replace(image, unread=False), reply, follow), idle, ENGAGE)
        yield Sample((previous, reply, short), idle, QUIET)
        yield Sample((previous, reply, replace(short, has_media=True)), idle, ENGAGE)
        yield Sample((previous, reply, hold), idle, WAIT)
        yield Sample((image, hold), idle, WAIT)
        yield Sample((replace(hold, gap=0), later), idle, ENGAGE)


def partings(bank, rounds, rng):
    """Same ending, different prior obligations. Only synthetic training data."""
    def pick(pool):
        return rng.choice(pool.split())

    if bank is TRAIN:
        farewells = (
            "晚安 晚安 晚安 晚安啦 晚安呀 安安 好梦 晚安咯 晚安啊 早点睡 你也早点睡 早点休息 "
            "睡吧 我睡了 我要睡了 我先睡了 那我先睡啦 睡觉去了 我去睡觉啦 那我睡了哦 "
            "拜拜 拜拜啦 明天见 回头见 下次见 回见 再见 改天聊 我先走啦 明天聊 回头聊 先去忙咯"
        )
        leaving = "晚安 我去睡啦 我睡了 该睡觉啦 我先躺下啦 我困了 明天要早起 我先走啦 先去工作了 今天聊到这吧 拜拜"
        replies = (
            "晚安 晚安啦 晚安，好梦 早点休息吧 睡吧，好梦 好，晚安 我也要睡了，晚安 "
            "那就明天聊啦 今晚先聊到这儿吧 好的，快去睡吧 晚安，记得盖好被子 早点睡呀 "
            "拜拜啦 明天见 好呀，回见 好，你先忙 下次再聊 我就不打扰你啦 做个好梦 明天再聊"
        )
        commitments = (
            "我不回了 我就不再回啦 我先安静啦 这条之后不回了 说好了不再回 最后一条啦 "
            "不打扰你了 我不说了 好，这就闭嘴 我先不发了 我就说这最后一句"
        )
        details = "明天记得带伞 被子别踢掉了 记得把窗关好 手机放远一点 路上慢点 有空再联系 注意安全 别着凉啦"
        reopen = (
            "我睡不着 怎么还醒着 忘了跟你说一件事 又醒了 我有点难受 等等我突然想到一个问题 "
            "我不睡了 我睡不着了 刚刚做噩梦了 我又回来了 你怎么还在回 你怎么不回我 还没睡呢 "
            "还是聊一会儿吧 有点害怕 我还想再聊一会 现在有空没 能再陪我一会吗 你接着说吧 "
            "明天几点起 你会叫醒我吗 帮我定个闹钟 明早七点提醒我起床 给我看看机器状态 做一次体检 "
            "看看服务器 帮我记一下 查下天气 看看这张图 [图片] 继续 然后呢 再讲一个 给我发语音 唱首歌"
        )
        invitations = "再说一声试试？ 你想让我回什么？ 暗号是什么？ 你要我说什么？ 哪个词？ 我该怎么跟她打招呼？"
        statements = (
            "我今天去了海边 我刚才在看书 我到家了 我在听歌 我待会儿就来 它在窗边晒太阳 "
            "我看到了 我想想看 我去倒杯水 我今天挺开心的 我已经吃过啦 我晚点过来 我去洗个脸 "
            "好，知道了 没关系的 这个还真没试过 它好可爱 那我也选这个 挺好看的 有道理 我也喜欢 "
            "就是这样呀 记下了 这就给你看 我回来了 我在这里呢 我刚喝完水 好呀 我记住啦"
        )
    else:
        farewells = "晚安哟 晚安啦～ 明天见咯 我准备睡觉了 回头再聊呀 拜拜喽 好梦呀 早些休息啦"
        leaving = "我先去睡咯 准备关灯了 真的困了 明早得出门 先去忙了呀"
        replies = "嗯呐，晚安咯 那快去睡呀 好，早点睡啦 我们明天再聊 祝你做个好梦呀 回头再见咯"
        commitments = "说完这条我就不回了 不再打扰啦 我这就安静下来 到这里我就停下啦"
        details = "空调别开太低啦 水杯放在床头吧 对了，出门带上钥匙"
        reopen = "现在睡不着啦 忽然有点想你 再陪我几分钟好不好 看下这台机器的内存 明天六点叫我一下 我想接着听"
        invitations = "你想让我说哪句？ 用哪个词做暗号呢？ 我们的口令是什么？"
        statements = bank["told"]

    def other(text, gap=0, unread=False):
        return Line(text, False, unread, gap)

    def mine(text):
        punctuation = "" if text.endswith(("？", "。")) else rng.choice(["", "。", "～", "！", "~"])
        return Line(text + punctuation, True, False, rng.randint(350, 8200))

    def signoff():
        if bank is not TRAIN or rng.random() < .4:
            return pick(farewells)
        if rng.random() < .38:
            phrase = pick("我 那我 我准备 我打算 我先 那就 我要") + pick(
                "去睡觉 去睡 睡 睡觉 休息 去休息 上床睡觉 去忙 走 下线")
        else:
            phrase = pick("晚安 早点休息 早些睡觉 早些睡 早一点睡 早点睡觉 早点睡 好梦 拜拜 再见 明天见 明天聊 下次聊 下回见 改天再聊 回见")
        return phrase + rng.choice(["", "", "了", "啦", "哟", "咯", "喽", "呀", "啊", "啦啦", "噢", "哦"])

    def request():
        task = rng.choice([
            pick("对比 分析 比较 总结 讲讲 解释 说说 介绍一下 回顾一下") + pick(
                "这张图片 我发的图 这两张图 这个文件 这段话 那件事 这两段文字 这份代码 我们的对话 这次任务 这个故事 这幅画"),
            pick("看下 检查 看看 排查 确认 查一下 列出") + pick(
                "当前服务 日志 机器状态 数据库连接 闹钟 存储空间 CPU占用 磁盘情况 进程 内存占用 服务状态"),
            pick("记一下 记住 记录 保存 记下 提醒我看") + pick(
                "今天的事 这个昵称 这盆花的名字 这件事 笔记内容 我的喜好 我的名字 这次的时间 明天的安排 这个地址"),
        ])
        detail = pick("告诉我结果 给点建议 做完告诉我 记得提醒我 能做到吗 帮我记住就行 简单介绍一下 你觉得怎么样 只要一句话 给我个具体的例子")
        return rng.choice(["", "帮我", "有空的话", "现在", "麻烦你", "请"]) + task + rng.choice(
            ["", "。", "吧", "，" + detail + "。", "？" + detail + "。", "，" + detail + "，我一会儿还有别的事情要处理。"])

    def narration():
        return rng.choice([
            pick("我 我也 我正在 我今天在 我刚刚在 它在 他在 他们在") + pick(
                "看热闹 发呆 看风景 洗漱 等车 散步 晒太阳 看动画片 喝水 排队 买东西 上课 看书"),
            pick("我看 这个 我觉得 这样 听上去 看起来 我也觉得 今天") + pick(
                "真有意思 挺好的 很舒服 有点可惜 还不错 好可爱 挺开心 有点难 挺有趣的 太漂亮了"),
            pick("我 等会儿我 一会儿我 我待会儿 我准备 我打算") + pick(
                "早点出门 出去运动 去拿快递 回家 再看一遍 先换个地方 去洗个手 问问朋友 试一试 喝杯茶"),
            pick(statements),
        ])

    def new_activity():
        # A change of plan can be very short and may contain a goodbye verb.
        return rng.choice([
            pick("来一 再来一 给我来一 想听一 我想再听一") + pick("首 段 个故事 首歌 段语音 个笑话 段音乐"),
            pick("请 请你 你能不能 你再 给我 再给我 麻烦你 帮我") + pick(
                "唱 讲 读 说 哼 录 发") + pick("两句 几句 一小段 一句 一遍 一段"),
            pick("我 刚刚 我刚才 又 终于 我又 我刚") + rng.choice([
                pick("打完 玩完 看完") + pick("一把 一轮 一场 一局 比赛"),
                pick("写完作业了 忙完了 做完手头的事了 跑完一圈 回到家了 玩结束了"),
            ]),
            pick("没 我没 还是没 我又没 差点没 根本没") + pick("睡着 走掉 赶上 打完 说出来 去成 睡成 看成 出门 回去 成功 玩成"),
            pick("我 这回 我决定 现在 还是 我又") + pick(
                "不去了 不想走了 不走了 不睡觉了 先不睡了 不想睡了 后悔了 改主意了 回来了 醒过来了"),
        ])

    for _ in range(rounds):
        idle = rng.choice([rng.randint(130, 3500), rng.randint(400, DEADLINE)])
        prefix = []
        for _ in range(rng.randint(0, 3)):
            prefix.extend([other(pick(bank["share"]), rng.randint(150, 12000)), mine(pick(statements))])

        def case(target, *lines):
            first, *rest = (prefix + list(lines))[-WINDOW:]
            return Sample((replace(first, gap=0), *rest), idle, target)

        gap = rng.randint(220, 32000)
        phrase = signoff()
        tail = other(phrase + rng.choice(["", "", "", "～", "。", "！", "~"]), gap, True)
        start = other(pick(leaving), gap)
        goodbye = pick(replies)
        if bank is TRAIN:
            goodbye = rng.choice(["", "", "好，", "嗯，", "那", "好啦，", "好呀，"]) + rng.choice(
                [goodbye, goodbye, signoff(), pick("晚安 好梦 拜拜") + "，" + goodbye])
        close = mine(goodbye)
        promise = mine(rng.choice(["", "好，", "晚安，"]) + pick(commitments))
        topic = other(pick(bank["share"]), gap)
        response = mine(pick(statements))
        again = other(pick(reopen), gap, True)
        ack = other(pick(bank["ack"]), gap, True)
        # Pair every closing with the same last message used as a first goodbye.
        yield case(ENGAGE, tail)
        yield case(ENGAGE, topic, response, tail)
        yield case(QUIET, topic, close, tail)
        yield case(QUIET, start, close, tail)
        yield case(QUIET, start, promise, tail)
        yield case(QUIET, start, close, mine(pick(details)), tail)
        yield case(QUIET, start, close, ack)
        yield case(QUIET, start, promise, ack)
        yield case(ENGAGE, topic, mine(pick(invitations)), tail)
        # Swapping the two replies changes the label, even with the same bag of words.
        yield case(QUIET, topic, response, start, close, tail)
        yield case(ENGAGE, start, close, topic, response, tail)
        yield case(ENGAGE, start, close, other(phrase, rng.randint(1800000, 86400000), True))
        yield case(ENGAGE, start, close, again)
        yield case(ENGAGE, start, promise, again)
        yield case(ENGAGE, start, close, other(pick(bank["question"]), gap, True))
        yield case(ENGAGE, topic, close, other(phrase + "，" + pick(reopen), gap, True))
        yield case(ENGAGE, start, promise, other("你说的“" + phrase + "”是什么意思？", gap, True))
        yield case(ENGAGE, start, promise, tail, other(pick(reopen), 630, True))
        yield case(WAIT, start, close, other(pick(bank["pause"]), gap, True))
        yield case(ENGAGE, again)
        # Repeat after silence, an acknowledged response, or a whole chain of replies.
        # No count, keyword, role or intent hint is given to the network.
        echo = other(phrase, rng.randint(900, 9500))
        chain = [start, close]
        for _ in range(rng.randint(1, WINDOW)):
            chain.append(echo)
            if rng.random() < 0.42:
                chain.append(rng.choice([close, promise, mine(pick(replies))]))
        yield case(QUIET, *chain, tail)
        yield case(QUIET, *chain, ack)
        yield case(ENGAGE, *chain, again)
        yield case(ENGAGE, *chain, other(pick(bank["question"]), gap, True))
        yield case(QUIET, start, close, tail, other(phrase, 580, True))
        yield case(ENGAGE, topic, response, tail, other(phrase, 580, True))
        if bank is TRAIN:
            neutral = mine(narration())
            afterthought = mine(pick("记得 别忘了 你可以 记住要 有空就") + pick(
                "多喝水 把灯关好 盖好被子 早点吃饭 放下手机 带好东西 把门锁好 多穿件衣服 把伞带上"))
            # In a split answer the extra bubble is identical on both sides.
            # The evidence can be two or more positions away from the readout.
            yield case(QUIET, topic, close, afterthought, tail)
            yield case(ENGAGE, topic, neutral, afterthought, tail)
            yield case(QUIET, topic, promise, afterthought, tail)
            yield case(ENGAGE, topic, neutral, tail)
            yield case(QUIET, topic, neutral, start, close, tail)
            yield case(ENGAGE, start, close, topic, neutral, tail)
            # Even an explicit sign-off can be followed by a fresh exchange.
            # Swap whole exchanges, keeping each line with its speaker and preceding gap.
            yield case(ENGAGE, start, promise, topic, neutral, tail)
            yield case(QUIET, topic, neutral, start, promise, tail)
            yield case(ENGAGE, start, promise, topic, response, tail)
            yield case(QUIET, topic, response, start, promise, tail)
            yield case(QUIET, topic, neutral, ack)
            yield case(ENGAGE, topic, mine(pick(bank["asked"])), ack)
            name = pick("小芸 芸汐 芸芸 小汐 云朵 小夏 小夏同学 老师 小朋友 小林 阿泽 糖糖 姐姐 朋友 同桌 阿北 小橘 小雨 小月")
            call = other(name + rng.choice(["", "", "啊", "～", "！", "？", "在吗"]), gap, True)
            yield case(ENGAGE, call)
            yield case(ENGAGE, start, close, call)
            change = other(new_activity(), gap, True)
            yield case(ENGAGE, change)
            yield case(ENGAGE, start, close, change)
            yield case(ENGAGE, *chain, other(new_activity(), gap, True))
            yield case(ENGAGE, topic, promise, other(pick(bank["ping"]), gap, True))
            yield case(QUIET, start, close, other(pick("嗯 好 好哒 好啦 好呀 那行 好的呀") + rng.choice(
                ["", "，", "～"]) + phrase, gap, True))
            yield case(ENGAGE, start, close, other(pick("它说的 他说的 刚才的 你说的 你那句") + phrase + pick(
                "怎么翻译 怎么理解 是什么意思 这句话什么意思 用英语说一遍 翻译成日文"), gap, True))
            yield case(ENGAGE, start, close, other(pick("等下 等等 对了 话说 刚才那个事") + pick(
                "我还有个问题 我还有话问你 我有点睡不着 我忘记说了 帮我查一下天气 我想听你说话"), gap, True))
            task = other(request(), gap, True)
            yield case(ENGAGE, task)
            yield case(ENGAGE, *chain, task)
            yield case(ENGAGE, start, close, other(request(), gap, True))
            polite = pick("请 请你 帮我 麻烦 你先 你 麻烦你")
            instruction = polite + pick("记 记 查 讲 看 说 解释 分析 确认 记录") + "一下" + pick(
                "我的昵称 这个 时间 这张照片 这个消息 日期 系统状态 这个名字 刚才的事 这段故事")
            hold = polite + pick("等一下 稍等一下 等我一下 等我说完 等会儿 等等我 等我打完字 等我写完再回")
            yield case(WAIT, other(hold, gap, True))
            yield case(ENGAGE, other(instruction, gap, True))
            yield case(ENGAGE, start, promise, other(instruction, gap, True))
            yield case(ENGAGE, other(hold + pick("是什么意思 怎么翻译 怎么说 该怎么回呀 用英语怎么表达"), gap, True))

            # Quoting the farewell or asking for another one reopens the conversation.
            repeat_request = pick("再给我说句 还想听你说 你怎么又说 你能不能说一句 你忘了跟我说") + phrase
            yield case(ENGAGE, start, close, other(repeat_request, gap, True))
            translation = pick("你说的 他说的 你刚才说的 我说的") + phrase + pick("是什么梗 是什么意思呀 翻译一下 用日语怎么说")
            yield case(ENGAGE, topic, response, other(translation, gap, True))
            returning = pick("睡不着 我醒了 我又醒了 起来了 我还在 早安 早上好 我又来了 我到了 有件事问你 你没睡吗 继续聊 继续讲 再来一句 再说一遍")
            yield case(ENGAGE, start, close, other(returning, gap, True))
            invitation = pick("再帮我 换个方式 你能不能 你继续 给我") + pick("讲个故事 发张图 说句话 解释一下 唱首歌 讲个笑话 聊聊天")
            yield case(ENGAGE, *chain, other(invitation, gap, True))
            reference = pick("这 这个 那个 这张 那张 上面那张 下面这张 之前那个") + pick("图 图片 照片 文件 故事 视频 消息 表情 人")
            yield case(ENGAGE, topic, response, other(reference, gap, True))
            recall = (
                pick("昨天 刚才 之前 上次 刚刚") + "的"
                + pick("故事里 图里 对话里 聊天里")
                + pick("发生了什么？ 你在等谁？ 你还说了什么？ 那个人是谁？")
                + pick("说一遍就好。 简单点。 一句话回答。 你记得吗？")
            )
            yield case(ENGAGE, topic, response, other(recall, gap, True))
            pause = (
                pick("等等 我还没说完 先等一下 我打字慢 先别急着回") + "，"
                + pick("还有好多东西没发完 这个情况有点复杂 我在打下一段文字 故事还没有说完 让我先讲清楚")
            )
            yield case(WAIT, topic, response, other(pause, gap, True))
            # Independent variations prevent punctuation, suffix or a preceding sleep
            # topic from standing in for the current speaker's actual intent.
            repeat = other(signoff(), rng.randint(100, 12500), True)
            yield case(QUIET, start, close, repeat)
            yield case(ENGAGE, topic, response, repeat)
            yield case(QUIET, start, close, mine(pick(details)), repeat)
            yield case(QUIET, topic, promise, repeat)

            # Test the same history against reports, requests and objections.
            report = pick("他 她 小猫 我家猫 小狗 弟弟") + pick("睡着了 正在睡觉 起来了 还没睡 说晚安了 好像醒了")
            yield case(ENGAGE, start, close, other(report, gap, True))
            reminder = (
                pick("明早 明天 现在 等会儿 过会儿 下次")
                + pick("帮我看看 叫我一下 能聊天吗 我还想听 帮我记一下 你有时间吗 在哪儿 你来吗 还可以吗")
            )
            yield case(ENGAGE, start, close, other(reminder, gap, True))
            objection = pick("怎么 怎么还在 你怎么又 你干嘛一直 为啥还在 你不是说不") + pick("回 回我 说话 回复 发消息 重复 回答")
            yield case(ENGAGE, *chain, other(objection, gap, True))
            instruction = pick("看图 [图片] 检查一下 主机体检 再来一个 继续讲 重复一遍 再说一次 说晚安 给我说句晚安 你也说一句")
            yield case(ENGAGE, start, promise, other(instruction, gap, True))
            question = pick("[图片] [图片] 这是什么 帮我看下这个 还有别的吗 怎么了 哪个 咋了 在么呀 为什么 你说啥 你再说一次")
            yield case(ENGAGE, topic, response, other(question, gap, True))
            pause = pick("等下我打字慢 先等等字还没打完 稍等我打字很慢 你等等我在打字 稍等下我还在打字 我打字有些慢先等等")
            yield case(WAIT, other(pause, gap, True))


def contrasts(r):
    """Keep a shared span and change who acts, the intent or the next clause."""
    def pick(text):
        return r.choice(text.split())

    who = pick("你 她 他 他们 你们 老师 小朋友 大家")
    verb, subjects = r.choice([
        ("讲", "这件事 这个故事 那个笑话 这道题 晚上的事"),
        ("说", "这件事 这句话 这个故事 那句话 刚才的事"),
        ("发", "这条消息 那张图 照片 文件 截图 这段话"),
        ("写", "作业 报告 小说 这封信 这一段 这几句话"),
        ("看", "这本书 那条消息 这部电影 这段话 这些照片"),
        ("听", "这段录音 那个故事 老师的课 那首歌"),
    ])
    subject = pick(subjects)
    done = verb + "完"
    suffix = r.choice(["", "", "？", "呀", "啊？"])
    yield ENGAGE, (
        who + pick("到底 后来 今天 现在") + done + subject + pick("了吗 没 了没 没有 了吧") + suffix
    )
    yield ENGAGE, who + "把" + subject + done + pick("了吗 没有 了么 了没 了吗？ 了嘛 了吧")
    yield ENGAGE, (
        pick("我刚刚 我已经 她都 我昨天 我刚才 刚才 这就 我 终于") + "把" + subject + done
        + r.choice(["", "了", "了！", "了，轮到你了"])
    )
    yield ENGAGE, pick("都这么久了 都几点了 都快上课了 天都黑了 到现在了") + "，" + who + "怎么还没" + done + "呢？"
    action = pick("回我 接着说 讲你的 想办法 回答 回复我 提建议 发表看法 开口 解释")
    yield WAIT, pick("先等我 等我 让我先 请等我 你先让我 先让我") + "把" + subject + done + "再" + action
    yield WAIT, (
        pick("先听 先看 先等 听 等等") + "我" + pick("发完 讲完 说完 写完 打完字") + "再" + action
        + r.choice(["", "嘛", "好吗", "吧", "好不好呀"])
    )
    yield WAIT, (
        pick("我 这个我 后面我 上一句我 那一段我") + "还没" + pick("发完 讲完 说完 写完 打完字")
        + pick("呢 呐 呀 哦 啊")
    )
    duration = pick("一下 一下子 一会儿 一小会 五分钟 一阵子 一会 几秒钟 一分钟 两秒 半天 半个小时")
    wait = pick("等 等上 等待 再等 多等") + duration
    yield ENGAGE, (
        pick("凭什么 为什么 怎么 你知道为什么 怎么又 他说为什么")
        + pick("打开网页 交钱 传照片 你 到站之后 刷卡 坐车 买票 出门 发送消息") + "要" + wait + suffix
    )
    yield ENGAGE, (
        pick("你说 你看 你觉得 那你觉得 他说 那我 我") + pick("是不是得 要不要 还需要 还用 该不该 需要") + wait
        + suffix
    )
    yield ENGAGE, (
        pick("你让 你叫 是你要 你说 他说要 之前你让") + "我" + wait
        + pick("是什么意思 是为什么呢 是吗 对不对呀 吗？ 干啥呀")
    )
    yield WAIT, (
        pick("稍等 麻烦等 请先等 等我 你等 你再等 先等我") + duration + "再" + action
        + r.choice(["", "噢", "行吗？", "吧"])
    )
    yield WAIT, (
        pick("稍等 等等 你等一下 等下哈 等会 等一下呀 先别急 先等等我 先等会儿") + r.choice(["", "，"])
        + pick("我 我先 我去 我还得 我需要 我再 我得")
        + pick("找一找记录 看看照片 查下截图 找一下 想想怎么说 翻下手机 整理下思路 组织下语言 确认一下")
    )
    yield WAIT, (
        pick("我 我这会儿 我这里 后面的字我 我现在 别急我 等一下我") + pick("还在 正在")
        + pick("打字 输入 码字 发图 写下一段 想怎么说 编辑 输入文字 发消息 打下一行 写呢 写着呢")
    )
    mood = pick("疲惫 无聊 伤心 害怕 心烦 开心 委屈 失望 烦躁 忐忑 想哭 担心 焦虑 不舒服 头疼 难受 难过 沮丧 心累 兴奋 紧张 心酸 郁闷 激动 孤单 不开心 累 饿 无助")
    feeling = (
        pick("我 我今天 我现在 我最近 我有时候 我其实 今天 我刚才")
        + pick("有点 真的 有些 真的很 很 特别 超级 太 好像挺 蛮 真是 这么 好")
        + mood
    )
    yield ENGAGE, feeling + r.choice(["", "呀", "诶", "啊", "了", "。", "！"])
    yield ENGAGE, (
        pick("你 你今天 现在 你今晚 最近你 那你 你最近 你刚才")
        + pick("有空吗 有没有时间 有没有空 能聊聊吗 有时间吗 能陪陪我吗 忙不忙呀 还醒着吗 方便吗 能说句话么")
    )
    yield ENGAGE, (
        pick("就是 我指的是 我说的就是 我想说的是 我说的是 那是")
        + pick("刚才你发的 你昨天说的 昨天我看到的 他之前给我的 她让我看的 那天一起买的")
        + pick("那条消息 那本小说 那个故事 那个 那首歌 那封信 那本书 那件事")
    )
    yield ENGAGE, (
        pick("感觉 心里 突然 最近 现在 这几天 心情 我觉得 我") + pick("很 好 超 特别 挺 真的好 有些 有点 真 真的太")
        + mood
    )
    yield ENGAGE, (
        pick("打扰 说 回复我 帮我 查 看 听 陪我 聊 让你看 敲你")
        + pick("一下 一下子 一下下 一下嘛 一下行不行 一下好不好 一下好吗") + suffix
    )
    yield ENGAGE, (
        pick("刚见面 早上好 晚上好 你好啊 好久不见 你好呀 嗨哈喽 在吗 有空吗")
        + pick("，可以聊聊吗 ，打扰一下 ，打扰一下哈 ，我有件事 ，最近怎么样呀")
    )
    yield WAIT, (
        pick("等我 等下我 先等我 让我 你让我 先让我 你等我 麻烦等我")
        + pick("把这些 把图 把照片 把最后一段 把后面的内容 把截图 把原文 把后续 把剩下的")
        + pick("发出来 发给你 写好 想清楚 传给你 发一下 传上来 发出去 发过来 发上来")
    )
    yield WAIT, (
        pick("等我 让我 先等我 请让我 等我先 先让我") + pick("把这个事情 把这段 把事情 把刚才的事 把后面的话 把原因 把情况")
        + pick("解释清楚 解释完 讲明白 讲清楚 说清楚 说完整 说出来 交代完")
    )
    yield WAIT, (
        pick("我 这边我 我还有 还有 后面还有 我这里还有") + pick("两个字 半句话 几句 一句话 一条消息 一段话 一小段")
        + pick("还没打完 没说完 没发出来 没传完 没发出去 没讲完 没打完啊")
    )
    yield WAIT, (
        pick("稍等 请等 请再等 请你等 你等 你再等 再等 等我")
        + pick("一两秒 几秒 一下下 一小会 几分钟 两分钟 半分钟 十秒 两秒 五秒钟")
    )
    yield WAIT, (
        pick("你 你先 先 请 先不要急， 请你 现在") + pick("别打断我 不要插话 别插话 别急着答 别急 不要打岔 别说话")
        + r.choice(["", "哈", "呀", "啊", "哦", "好吗"])
    )

# SPDX-License-Identifier: GPL-3.0-only
"""Synthetic dialogues only. The split is by utterance, before any mixing or augmentation."""
from dataclasses import dataclass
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
        "晚上好 晚安 午好 好久不见 在干嘛呀 你睡了嘛 有空聊聊不 最近如何 有点想你 你忙不忙 你听我说件事 晚上好呀"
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
        "哈哈 哈哈哈哈 嘻嘻 hhh 2333 666 笑死 。。。 ！！！ …… [表情] [图片] 👍 😂 😆 🤣 谢谢 "
        "谢啦 谢谢你 辛苦啦 拜拜 回头见 下次见 就这样吧 行吧晚安 感谢 非常感谢 已阅 先走啦 先去忙咯 我先走了 回见"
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
            samples.append(Sample((Line(first.text, first.me, first.unread), *rest), wait, target))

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
    return list(dict.fromkeys(samples))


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

#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""逐目标汇总全工作区忽略用例，与工作流和有理由的例外逐一比对。"""
import sys
from ci_workflow import ROOT, document, listing, targets

EXEMPTIONS = ROOT / "scripts/ignored-test-exemptions.txt"


def ignored_tests():
    cmd = ["cargo", "test", "--workspace", "--all-targets", "--locked"]
    # 零条被忽略是合法结果，但必须有可识别、条数一致的测试清单作证。
    present = listing(cmd)
    ignored = listing(cmd, ignored=True)
    if not ignored <= present:
        raise ValueError("忽略名单与工作区清单不一致")
    return ignored


def wired_tests():
    return {name for rows in targets(document()).values() for name, ignored in rows if ignored}


def exemptions():
    """豁免清单：`名字<TAB>理由`，# 开头与空行跳过。返回 (名字 -> 理由, 问题列表)。"""
    entries = {}
    problems = []
    with open(EXEMPTIONS, encoding="utf-8") as handle:
        for number, raw in enumerate(handle, 1):
            line = raw.rstrip("\n")
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            if "\t" not in line:
                problems.append("{}:{} 缺少制表符分隔的理由".format(EXEMPTIONS, number))
                continue
            name, reason = line.split("\t", 1)
            name, reason = name.strip(), reason.strip()
            if not name or not reason:
                problems.append("{}:{} 名字或理由为空".format(EXEMPTIONS, number))
                continue
            entries[name] = reason
    return entries, problems


def main():
    ignored = ignored_tests()
    wired = wired_tests()
    exempt, problems = exemptions()

    unwired = sorted(name for name in ignored if name not in wired and name not in exempt)
    stale = sorted(name for name in exempt if name not in ignored or name in wired)

    for name in unwired:
        problems.append(
            "{}：既没在 ci.yml 里点名，也不在豁免清单里——加进 workflow，或写明为什么不跑".format(name)
        )
    for name in stale:
        problems.append(
            "{}：在豁免清单里，但它已经不是 #[ignore] 用例了（改名 / 删了 / 已接线）——请删掉这一行".format(name)
        )

    if problems:
        print("每条 #[ignore] 都必须有门禁或理由，下面这些没有：", file=sys.stderr)
        for problem in problems:
            print("  - {}".format(problem), file=sys.stderr)
        return 1

    print(
        "{} 条 #[ignore]：CI 点名 {} 条，豁免 {} 条（理由见 scripts/ignored-test-exemptions.txt）".format(
            len(ignored), len(ignored) - len(exempt), len(exempt)
        )
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())

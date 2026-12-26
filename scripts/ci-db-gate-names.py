#!/usr/bin/env python3
"""兼容旧工具查询。当前工作区没有逐项忽略的真库测试，SQL 夹具独立执行。"""
import sys
from ci_workflow import document, targets

if sys.argv[1:] not in ([], ["--coverage"]):
    raise SystemExit("usage: ci-db-gate-names.py [--coverage]")
for rows in targets(document()).values():
    for name, ignored in rows:
        if ignored or "--coverage" in sys.argv:
            print(name)

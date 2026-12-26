#!/usr/bin/env python3
"""检查桥接、大脑与运行时实际声明的配置，拒绝新增无生产读者的字段。"""
from ci_surface import main

if __name__ == "__main__":
    raise SystemExit(main("config"))

#!/usr/bin/env python3
"""当前 Rust 生产源码的保守静态门禁。按名字近似，不能替代真实的生产/消费回归。"""
import argparse
from collections import Counter
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
RUNTIME = "crates/yunxi-runtime/src"
CONTRACTS = "crates/yunxi-contracts/src"
AGENT = "apps/yunxi-agent/src"
BRIDGE = "plugins/model/src"
# 保留换行以免注释、原始 HTML、日志或测试里的“调用”伪造生产接线。
LITERALS = re.compile(
    r'//[^\n]*|/\*.*?\*/|(?:br|r)(?P<h>#{0,32})".*?"(?P=h)|'
    r'"(?:\\.|[^"\\])*"|\'(?:\\.|[^\\\'\n])\'', re.S)
TEST = re.compile(r'#\s*\[\s*(?:cfg\s*\(\s*test\s*\)|(?:tokio::)?test(?:\([^]]*\))?)\s*\]')
PUBLIC = re.compile(r'\bpub\s+(?:async\s+|const\s+)?(fn|struct|enum|trait|type)\s+(\w+)')
CONFIG = re.compile(r'\bstruct\s+(\w*(?:Config|Settings))\s*\{')
FIELD = re.compile(r'(?:^|,)\s*(?:#\[[^]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(\w+)\s*:', re.M)
BASELINES = {"wired": "wired-baseline.txt", "config": "config-reader-baseline.txt"}


def production(source):
    source = LITERALS.sub(lambda m: "\n" * m[0].count("\n") + " ", source)
    pieces, end = [], 0
    while match := TEST.search(source, end):
        pieces.append(source[end:match.start()])
        item = re.search(r"[{;]", source[match.end():])
        if item is None:
            raise ValueError("找不到测试项结束位置")
        end = match.end() + item.end()
        if item[0] == "{":
            depth = 1
            for token in re.finditer("[{}]", source[end:]):
                depth += 1 if token[0] == "{" else -1
                if depth == 0:
                    end += token.end()
                    break
            if depth:
                raise ValueError("测试块边界不完整")
    pieces.append(source[end:])
    return re.sub(r"(?m)^\s*(?:pub\s+)?use\s+[^;]+;", "", "".join(pieces))


def files(root):
    result = {}
    for relative in (RUNTIME, CONTRACTS, AGENT, BRIDGE, "src"):
        paths = sorted((root / relative).rglob("*.rs"))
        if not paths:
            raise ValueError(f"缺少生产源码 {relative}")
        for path in paths:
            rel = path.relative_to(root).as_posix()
            if any(part == "tests" or part.endswith("_tests") for part in Path(rel).with_suffix("").parts):
                continue
            result[rel] = production(path.read_text(encoding="utf-8"))
    return result


def configs(sources):
    # 排除字段声明、构造以及仅赋值。保守地承认方法链、借用和同文件消费。
    reads = set()
    fields = set()
    owners = set()
    for path, text in sources.items():
        reads.update(re.findall(r"\.\s*([A-Za-z_]\w*)\b(?!\s*=(?!=))", text))
        for struct in CONFIG.finditer(text):
            owner = struct[1]
            owners.add(owner)
            body = text[struct.end():text.index("}", struct.end())]
            for field in FIELD.findall(body):
                fields.add((field, owner, path))
    if not {"BridgeConfig", "JarvisConfig", "ContinuousConfig", "LlmConfig", "MultimodalConfig"} <= owners or not fields:
        raise ValueError("未能提取当前桥接、大脑和运行时配置")
    print(f"检查 {len(owners)} 个配置类型，{len(fields)} 个字段")
    return {f"{owner}.{field} @ {path}" for field, owner, path in fields if field not in reads}


def wired(sources):
    # 只检查可以导出的机制。调用者可在同一文件，定义、use 重导出和测试引用不算。
    definitions = []
    words = Counter()
    calls = set()
    now_count = 0
    for path, text in sources.items():
        if path.startswith((RUNTIME + "/", CONTRACTS + "/")):
            definitions.extend((kind, name, path) for kind, name in PUBLIC.findall(text))
            if path.startswith(RUNTIME + "/"):
                now_count += len(re.findall(r"\bUtc\s*::\s*now\s*\(", text))
        usages = PUBLIC.sub("", text)
        words.update(re.findall(r"\b\w+\b", usages))
        # 排除同名的字段、局部变量与私有函数定义。
        calls.update(re.findall(r"\b(\w+)\s*(?:::\s*<[^;()]*>)?\s*\(",
                                re.sub(r"\bfn\s+\w+", "", usages)))
    if not all(any(path.startswith(base + "/") for _, _, path in definitions) for base in (RUNTIME, CONTRACTS)):
        raise ValueError("未找到运行时或契约层公开接口")
    print(f"检查 {len(definitions)} 个公开定义，生产 Utc::now() {now_count} 处")
    items = {f"{kind} {name} @ {path}" for kind, name, path in definitions
             if len(name) >= 4 and (name not in calls if kind == "fn" else not words[name])}
    if now_count:
        items.add(f"Utc::now() in runtime production = {now_count}")
    return items


def compare(entries, baseline, update):
    lines = baseline.read_text().splitlines()
    if update:
        comments = [line for line in lines if line.startswith("#")]
        baseline.write_text("\n".join(comments + sorted(entries)) + "\n")
        return 0
    previous = {line.strip() for line in lines if line.strip() and not line.startswith("#")}
    for row in sorted(entries - previous):
        print("[NEW]", row, file=sys.stderr)
    for row in sorted(previous - entries):
        print("[FIXED] 需收紧基线", row, file=sys.stderr)
    if previous != entries:
        return 1
    print(f"[OK] {baseline.name} 存量 {len(entries)}，无新增")
    return 0


def main(kind):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--update", action="store_true", help="仅在核对新旧项后重建")
    args = parser.parse_args()
    entries = (wired if kind == "wired" else configs)(files(ROOT))
    return compare(entries, ROOT / "scripts" / BASELINES[kind], args.update)


if __name__ == "__main__":
    sys.exit(main("wired"))

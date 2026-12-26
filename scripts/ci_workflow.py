"""只从 GitHub Actions 的 run 块读取本机步骤和逐条测试目标。"""
import collections
import json
from pathlib import Path
import re
import shlex
import subprocess

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/ci.yml"


def document(path=WORKFLOW):
    # 同 check-workflow.rb 使用系统 Ruby 的 YAML，不依赖手工拆缩进或 PyYAML。
    return json.loads(subprocess.check_output(
        ["ruby", "-ryaml", "-rjson", "-e", "puts JSON.generate(YAML.load_file(ARGV[0]))", path],
        cwd=ROOT))


def steps(workflow):
    for job_id, job in workflow["jobs"].items():
        for step in job["steps"]:
            yield job_id, job, step


def targets(workflow):
    groups = collections.defaultdict(list)
    for _, _, step in steps(workflow):
        run = re.sub(r"\\\n\s*", " ", step.get("run", ""))
        for line in run.splitlines():
            line = line.strip()
            if line.startswith("#") or not re.search(r"(?:\bcargo\s+test\b|ci-assert-tests-ran\.sh)", line):
                continue
            words = shlex.split(line, comments=True)
            if words == ["cargo", "test", "--workspace", "--all-targets", "--locked"]:
                continue
            if not words or words[0] not in ("./scripts/ci-assert-tests-ran.sh", "scripts/ci-assert-tests-ran.sh"):
                raise ValueError(f"逐项测试缺少运行条数断言或无法解析 {line}")
            if len(words) < 11 or words[2:5] != ["cargo", "test", "-p"]:
                raise ValueError(f"逐项测试命令无效 {line}")
            name = words[1]
            if not re.fullmatch(r"\w+(?:::\w+)*", name) or words.count("--") != 1:
                raise ValueError(f"无法核对完整用例名 {line}")
            i = words.index("--")
            flags = words[i + 1:]
            if (words[i-2:i] != ["--locked", name] or
                    flags not in (["--exact"], ["--ignored", "--exact"])):
                raise ValueError(f"名称、--locked 或 --exact 不匹配 {line}")
            target = words[6:i - 2]
            if target != ["--lib"] and not (len(target) == 2 and target[0] in ("--bin", "--test")):
                raise ValueError(f"无法核对测试目标 {line}")
            key = tuple(words[2:i - 1])
            if any(n == name for n, _ in groups[key]):
                raise ValueError(f"重复门禁 {name}")
            groups[key].append((name, "--ignored" in flags))
    if not groups:
        raise ValueError("没有逐项测试，检查工作流是否被截断")
    return groups


def listing(cmd, ignored=False):
    args = [*cmd, "--", *(["--ignored"] if ignored else []), "--list", "--color", "never"]
    output = subprocess.check_output(args, cwd=ROOT, text=True)
    names = re.findall(r"^(.+): test$", output, re.M)
    counts = re.findall(r"^(\d+) tests?, \d+ benchmarks?$", output, re.M)
    if not counts or sum(map(int, counts)) != len(names) or (not ignored and not names):
        raise ValueError(f"无有效测试清单 {args}")
    return set(names)


def check_names(workflow):
    for cmd, rows in targets(workflow).items():
        present = listing(cmd)
        skipped = listing(cmd, ignored=True)
        for name, ignored in rows:
            if name not in present or ignored != (name in skipped):
                raise ValueError(f"缺失或忽略状态错误 {name} ({' '.join(cmd)})")
        print(f"[OK] {' '.join(cmd)} 核对 {len(rows)} 条")


if __name__ == "__main__":
    check_names(document())

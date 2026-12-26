#!/usr/bin/env bash
# 用假 cargo 的依赖树验证边界与失败传播，不编译或连接外部服务。
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
python3 - "$root/scripts/ci-check-dependency-weight.sh" <<'PY'
import os
from pathlib import Path
import subprocess
import sys
import tempfile

checker = Path(sys.argv[1])
packages = ("yunxi-contracts", "yunxi-runtime", "yunxi-agent", "model", "kovi-bot")

with tempfile.TemporaryDirectory(prefix="dependency-weight-test-") as directory:
    fixture = Path(directory)
    cargo = fixture / "cargo"
    cargo.write_text('''#!/usr/bin/env python3
import os
from pathlib import Path
import sys

args = sys.argv[1:]
expected = ["tree", "-p", "", "--locked", "--edges", "normal", "--prefix", "none", "--format", "{p}"]
if len(args) != len(expected):
    sys.exit("unexpected cargo arguments: " + repr(args))
package = args[2]
expected[2] = package
if args != expected or package not in ("yunxi-contracts", "yunxi-runtime", "yunxi-agent", "model", "kovi-bot"):
    sys.exit("unexpected cargo arguments: " + repr(args))
fixture = Path(os.environ["KOVI_WEIGHT_FIXTURE"])
with (fixture / "calls").open("a") as calls:
    calls.write(package + "\\n")
sys.stdout.write((fixture / (package + ".tree")).read_text())
sys.exit(int((fixture / (package + ".status")).read_text()))
''')
    cargo.chmod(0o755)
    environment = os.environ.copy()
    environment["PATH"] = str(fixture) + os.pathsep + environment["PATH"]
    environment["KOVI_WEIGHT_FIXTURE"] = str(fixture)
    calls = fixture / "calls"
    passed = 0

    def run_case(name, package=None, dependency=None, status=0, empty=False):
        global passed
        for current in packages:
            tree = f"{current} v0.1.0\nserde v1.0.0\n"
            if current in ("yunxi-agent", "yunxi-runtime"):
                tree += "tokenizers v1.0.0\n"
            if current == "yunxi-agent":
                tree += "image v0.25.0\n"
            if current == package:
                if dependency:
                    tree += f"{dependency} v1.0.0\n"
                if empty:
                    tree = ""
            (fixture / (current + ".tree")).write_text(tree)
            (fixture / (current + ".status")).write_text(str(status if current == package else 0))
        calls.write_text("")
        result = subprocess.run(
            ["bash", str(checker)], cwd=fixture, env=environment,
            capture_output=True, text=True, check=False,
        )
        output = result.stdout + result.stderr

        def require(condition, reason):
            if not condition:
                raise SystemExit(f"[FAIL] {name}: {reason}\n{output}")

        if package is None:
            require(result.returncode == 0, "合法默认依赖与大脑 image 应通过")
            expected_calls = list(packages)
            for current in packages:
                require(f"[OK] {current}" in output, f"未确认 {current} 的检查结果")
        else:
            require(result.returncode != 0, "门禁错误地通过")
            expected_calls = list(packages[:packages.index(package) + 1])
            if status:
                reason = f"[FAIL] 无法读取 {package} 的默认依赖树"
            elif empty:
                reason = f"[FAIL] {package} 的默认依赖树为空"
            else:
                reason = f"[FAIL] {package} 的默认依赖包含禁止的重依赖："
                require(f"{dependency} v1.0.0" in output, "未指出被拒绝的依赖")
            require(reason in output, "失败原因不符")
        require(calls.read_text().splitlines() == expected_calls, "未按默认 feature 参数检查预期包")
        passed += 1
        print(f"[OK] {name}")

    run_case("桥接轻量，大脑允许 image 与 tokenizers")
    for package in packages:
        run_case(f"{package} 拒绝 candle-core", package, "candle-core")
        if package not in ("yunxi-runtime", "yunxi-agent"):
            run_case(f"{package} 拒绝 tokenizers", package, "tokenizers")
        if package != "yunxi-agent":
            run_case(f"{package} 拒绝 image", package, "image")
        run_case(f"{package} 读取失败即拒绝（即使有部分输出）", package, status=42)
        run_case(f"{package} 空依赖树即拒绝", package, empty=True)
    print(f"通过 {passed} / 失败 0")
PY

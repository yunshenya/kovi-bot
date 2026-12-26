#!/usr/bin/env python3
"""维护状态例外只适用于已审查的版本、来源和传递路径。需要 Python 3.11+。"""
import copy
import json
from pathlib import Path
import subprocess
import sys
import time
import tomllib

ROOT = Path(__file__).resolve().parents[1]
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
ALLOWED = {"RUSTSEC-2026-0543": ("chrono", "0.4.45"),
           "RUSTSEC-2025-0057": ("fxhash", "0.2.1")}
FXHASH = "c31b6d751ae2c7f11320402d34e41349dd1016f8d5d45e48c4312bc8625af50c"
# 从锁文件检查所有引入者，覆盖当前编译目标、开发依赖及其他平台。
CHAIN = {
    "fxhash": ("0.2.1", {"ptr_hash"}),
    "ptr_hash": ("2.1.5", {"tk-encode"}),
    "tk-encode": ("0.1.0", {"tokenizers", "tk-serialize"}),
    "tk-serialize": ("0.1.0", {"tokenizers"}),
    "tokenizers": ("1.0.0", {"yunxi-runtime"}),
    "yunxi-runtime": ("0.1.0", {"yunxi-agent"}),
    "yunxi-agent": ("0.1.0", set()),
}


def verify_lock(packages):
    for name, (version, expected) in CHAIN.items():
        rows = [p for p in packages if p["name"] == name]
        if len(rows) != 1 or rows[0]["version"] != version:
            raise ValueError(f"{name} 版本或数量变化，请重新评估例外")
        registry = None if name.startswith("yunxi-") else REGISTRY
        if rows[0].get("source") != registry or rows[0].get("replace"):
            raise ValueError(f"{name} 来源变化")
        if name == "fxhash" and rows[0].get("checksum") != FXHASH:
            raise ValueError("fxhash 包摘要变化")
        parents = {p["name"] for p in packages
                   if any(dep.split()[0] == name for dep in p.get("dependencies", []))}
        if parents != expected:
            raise ValueError(f"{name} 引入链变化 {sorted(parents)}")


def verify_report(report):
    if report["vulnerabilities"]["count"] != 0 or report["vulnerabilities"]["list"]:
        raise ValueError("未过滤的报告含漏洞")
    seen = set()
    for kind, warnings in report["warnings"].items():
        for warning in warnings:
            package, advisory = warning["package"], warning["advisory"]
            code = advisory["id"]
            if (kind != "unmaintained" or advisory["informational"] != "unmaintained"
                    or package["source"] != REGISTRY or code in seen
                    or ALLOWED.get(code) != (package["name"], package["version"])):
                raise ValueError(f"拒绝额外告警或公告变化 {code} {package['name']}")
            seen.add(code)
    if seen != set(ALLOWED):
        raise ValueError("例外已失效，请移除或重新评估")


def self_test(packages):
    def rejects(label, check, obj):
        try:
            check(obj)
        except ValueError:
            print(f"[OK] 拦截 {label}")
            return
        raise AssertionError(f"未拦截 {label}")

    for field, value in [("version", "0.2.2"), ("source", "path+file:///altered"),
                         ("checksum", "0" * 64)]:
        changed = copy.deepcopy(packages)
        next(p for p in changed if p["name"] == "fxhash")[field] = value
        rejects(field, verify_lock, changed)
    rejects("额外版本", verify_lock, packages + [{"name": "fxhash", "version": "1.0.0"}])
    rejects("新增依赖来源", verify_lock, packages + [{"name": "new", "dependencies": ["fxhash"]}])
    rows = [{"package": dict(name=n, version=v, source=REGISTRY),
             "advisory": dict(id=code, informational="unmaintained")}
            for code, (n, v) in ALLOWED.items()]
    report = {"warnings": {"unmaintained": rows}, "vulnerabilities": {"count": 0, "list": []}}
    verify_report(report)
    rejects("漏洞", verify_report, dict(report, vulnerabilities={"count": 1, "list": [{}]}))
    changed = copy.deepcopy(report)
    changed["warnings"]["unmaintained"][-1]["advisory"]["informational"] = "unsound"
    rejects("公告类别变化", verify_report, changed)
    rows.append({"package": rows[0]["package"],
                 "advisory": dict(id="different", informational="unmaintained")})
    rejects("额外告警", verify_report, report)


def fetch_report():
    # 只重试下载公告库时的临时网络错误。报告已产生、命令异常或重试耗尽时直接失败。
    for delay in (0, 2, 5):
        if delay:
            print(f"{delay} 秒后重新获取 RustSec 公告库", file=sys.stderr)
            time.sleep(delay)
        result = subprocess.run(["cargo", "audit", "--json"], cwd=ROOT, capture_output=True, text=True)
        sys.stderr.write(result.stderr)
        if result.returncode == 0:
            return json.loads(result.stdout)
        transient = ("couldn't fetch advisory database" in result.stderr
                     and "error sending request for url" in result.stderr)
        if result.stdout.strip() or not transient:
            break
    result.check_returncode()


def main():
    packages = tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]
    verify_lock(packages)
    deny = tomllib.loads((ROOT / "deny.toml").read_text())["advisories"]
    if ({item["id"] for item in deny["ignore"]} != set(ALLOWED) or deny["yanked"] != "deny"
            or deny["unmaintained"] != "all"):
        raise ValueError("cargo-deny 例外或撤回包策略漂移")
    self_test(packages)
    if sys.argv[1:] == ["--self-test"]:
        return
    if len(sys.argv) != 1:
        raise SystemExit("usage: ci-check-advisories.py [--self-test]")
    # 先看未过滤结果，防止同一编号的公告转为漏洞后仍被 --ignore 隐藏。
    verify_report(fetch_report())
    args = ["cargo", "audit", "--deny", "warnings", "--no-fetch"]
    for advisory in ALLOWED:
        args.extend(["--ignore", advisory])
    subprocess.run(args, cwd=ROOT, check=True)
    print("[OK] 仅保留两条核验过的维护状态例外")


if __name__ == "__main__":
    main()

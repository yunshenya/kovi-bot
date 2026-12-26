"""执行 CI 真实 run 块。托管步骤在本机只检查已安装的版本。"""
import argparse
import getpass
import os
import shlex
import subprocess
from ci_workflow import ROOT, document, steps


def installed(command, want):
    output = subprocess.check_output([*command, "--version"], text=True)
    if want not in output.split():
        raise ValueError(f"{command} 需要 {want}，当前 {output.strip()}")
    print(f"[OK] {output.strip()}", flush=True)


def run_workflow(workflow, keep_db):
    if set(workflow["jobs"]) != {"rust", "integration", "supply-chain"}:
        raise ValueError("工作流任务发生变化，需核对本机执行环境")
    problems = []
    count = 0
    for job_id, job, step in steps(workflow):
        label = job_id + " / " + step["name"]
        if "uses" in step:
            action = step["uses"].split("@")[0]
            if action == "dtolnay/rust-toolchain":
                installed(["rustc"], str(step["with"]["toolchain"]))
            elif action not in ("actions/checkout", "Swatinem/rust-cache"):
                raise ValueError("需要处理新的托管步骤 " + label)
            continue
        if step.get("shell", "bash") != "bash" or "if" in step or step.get("continue-on-error"):
            raise ValueError("本机不支持该步骤的执行语义 " + label)
        run = step["run"]
        env = dict(os.environ)
        for source in (workflow, job, step):
            env.update({k: str(v) for k, v in source.get("env", {}).items()})
        if "DATABASE_URL" in step.get("env", {}):
            env["DATABASE_URL"] = os.environ.get("KOVI_LOCAL_CI_ADMIN_URL",
                                                 f"postgresql://{getpass.getuser()}@127.0.0.1:5432/postgres")
            env["KOVI_SELFTEST_DB"] = os.environ.get("KOVI_LOCAL_CI_DB", f"kovi_citation_selftest_{os.getpid()}")
            env["KOVI_KEEP_SELFTEST_DB"] = "1" if keep_db else "0"
        print(f"\n==> {label}", flush=True)
        count += 1
        if step["name"] == "Install security tools":
            for cmd in run.strip().splitlines():
                parts = shlex.split(cmd)
                if len(parts) != 6 or parts[:2] != ["cargo", "install"] or parts[3:5] != ["--locked", "--version"]:
                    raise ValueError("安全工具安装步骤变化 " + cmd)
                installed([parts[2]], parts[-1])
            continue
        if "$" + "{{" in run:
            raise ValueError("请先处理本机上下文表达式 " + label)
        rc = subprocess.run(["bash", "-e", "-o", "pipefail", "-c", run], cwd=ROOT, env=env).returncode
        if rc:
            problems.append(f"{label} (exit {rc})")
            print(f"[FAIL] {label}", flush=True)
        else:
            print(f"[OK] {label}", flush=True)
    if problems:
        raise SystemExit(f"{len(problems)} / {count} 项未通过\n" + "\n".join(problems))
    print(f"本机验证完成 {count} / {count} 项（含工具版本核对）")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--keep-db", action="store_true", help="保留 PostgreSQL 自检夹具")
    run_workflow(document(), parser.parse_args().keep_db)

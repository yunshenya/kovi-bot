#!/usr/bin/env python3
"""在临时目录中隔离本地打包和服务端激活，不连接服务器。"""
import fcntl
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile
import unittest


# 在当前 shell 内模拟服务。首个坏包重启成功但没有就绪标记。
SERVICE = r"""
sudo() {
  [[ "$*" == "-n /usr/bin/systemctl restart kovi-bot.service" ]] || exit 91
  readlink "$app_dir/current" >> "$app_dir/restarts"
  if ! grep -q broken "$app_dir/current/kovi-bot"; then
    cat "$app_dir/current/REVISION" > "$ready_file"
  fi
}
systemctl() { [[ "$*" == "is-active --quiet kovi-bot.service" ]]; }
sleep() { :; }
file() { echo 'ELF 64-bit LSB pie executable, x86-64'; }
uname() { echo x86_64; }

# 开发机是 macOS，生产和 CI 使用 GNU 工具与较新的 bash。
if [[ "$OSTYPE" == darwin* ]]; then
  sha256sum() { shasum -a 256 "$@"; }
  flock() { python3 -c 'import fcntl; fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)'; }
  sed() { shift; command sed -i '' "$@"; }
  mv() { shift; python3 -c 'import os,sys; os.replace(*sys.argv[1:])' "$@"; }
  # 夹具没有五个旧版本需要清理。
  find() { if [[ "$*" != *-printf* ]]; then command find "$@"; fi; }
  mapfile() { cat >/dev/null; old_releases=("skip"); }
fi
"""


def activation_script():
    source = Path(__file__).with_name("deploy-local.sh").read_text()
    (body,) = re.findall(
        r"""<<'REMOTE'\n(set -euo pipefail\napp_dir="\$1"\nrevision="\$2"\n.*?)\nREMOTE\n""",
        source, re.S
    )
    guard = 'test "$app_dir" = "/home/ubuntu/kovi-bot"'
    if body.count(guard) != 1:
        raise AssertionError("激活片段的路径检查已改变")
    return SERVICE + body.replace(guard, 'test "$app_dir" = "$FIXTURE"')


class DeployRetry(unittest.TestCase):
    revision = "a" * 40

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.app = Path(directory.name).resolve()
        self.current = self.app / "current"
        self.previous = self.app / "releases" / "base"
        self.previous.mkdir(parents=True)
        for name in ("incoming", "runtime", "models", "build"):
            (self.app / name).mkdir()
        for name in (".env", "kovi.conf.toml", "kovi.plugin.toml", "bot.conf.toml"):
            (self.previous / name).write_text("initial=1\n")
        (self.previous / "REVISION").write_text("base\n")
        (self.previous / "kovi-bot").write_text("base\n")
        self.current.symlink_to(self.previous)

    def activate(self, attempt, contents, expected, corrupt=False):
        build = self.app / "build"
        (build / "REVISION").write_text(self.revision + "\n")
        (build / "kovi-bot").write_text(contents)
        (build / "kovi-bot").chmod(0o755)
        archive = self.app / "incoming" / f"{self.revision}.{attempt}.tar.gz"
        with tarfile.open(archive, "w:gz") as package:
            package.add(build, arcname=".")
        checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
        if corrupt:
            checksum = "0" * 64
        user = subprocess.check_output(["id", "-un"], text=True).strip()
        result = subprocess.run(
            ["bash", "-s", "--", self.app, self.revision, user, attempt, checksum],
            input=activation_script(), text=True, capture_output=True, timeout=15,
            env={"PATH": os.environ["PATH"], "FIXTURE": str(self.app)}, cwd=self.app,
        )
        self.assertEqual(result.returncode, expected, result)
        self.assertFalse(archive.exists())
        self.assertFalse(list((self.app / "releases").glob("*.tmp")))

    def test_retry_inherits_current_and_uses_new_archive(self):
        self.activate("first0000000", "broken", 1)
        self.assertEqual(self.current.resolve(), self.previous)
        restarts = self.app / "restarts"
        failed, restored = map(Path, restarts.read_text().splitlines())
        self.assertEqual(restored, self.previous)
        (self.current / "bot.conf.toml").write_text("fixed=1\n")
        self.activate("second000000", "replacement", 0)
        self.assertNotEqual(self.current.resolve(), failed)
        self.assertEqual((failed / "kovi-bot").read_text(), "broken")
        self.assertEqual((self.current / "kovi-bot").read_text(), "replacement")
        self.assertEqual((self.current / "bot.conf.toml").read_text(), "fixed=1\n")
        self.assertEqual((self.current / "REVISION").read_text().strip(), self.revision)
        self.assertIn(f"KOVI_DEPLOY_REVISION={self.revision}\n", (self.current / ".env").read_text())
        for name, mode in ((".", 0o750), ("kovi-bot", 0o550), (".env", 0o600), ("bot.conf.toml", 0o640)):
            self.assertEqual((self.current / name).stat().st_mode & 0o777, mode, name)
        # 同一 revision 已在运行时再发失败，回滚必须回到这次成功的目录。
        success = self.current.resolve()
        self.activate("third0000000", "broken again", 1)
        self.assertEqual(self.current.resolve(), success)
        self.assertEqual(Path(restarts.read_text().splitlines()[-1]), success)

    def test_wrong_checksum_rejected_before_restart(self):
        self.activate("wrong0000000", "replacement", 1, corrupt=True)
        self.assertEqual(self.current.resolve(), self.previous)
        self.assertFalse((self.app / "restarts").exists())

    def test_busy_switch_does_not_restart_or_remove_other_uploads(self):
        other = self.app / "incoming" / "other.tar.gz"
        other.write_text("other")
        with (self.app / "runtime" / "deploy.lock").open("w") as lock:
            fcntl.flock(lock.fileno(), fcntl.LOCK_EX)
            self.activate("busy00000000", "replacement", 1)
        self.assertEqual(other.read_text(), "other")
        self.assertEqual(self.current.resolve(), self.previous)
        self.assertFalse((self.app / "restarts").exists())

    def test_no_build_repackages_locally_and_cleans_failed_upload(self):
        # 只复制脚本，隔离仓库的 server-login、二进制和打包目录。所有联网命令均为桩。
        scripts = self.app / "scripts"
        scripts.mkdir()
        for name in ("deploy-local.sh", "log-problem-pattern.sh"):
            shutil.copyfile(Path(__file__).with_name(name), scripts / name)
        (self.app / "bot.conf.example.toml").write_text("example=1\n")
        target = self.app / "target"
        binary = target / "x86_64-unknown-linux-gnu" / "release" / "kovi-bot"
        binary.parent.mkdir(parents=True)
        archive = target / f"kovi-release-{self.revision}.tar.gz"
        for name, body in {
            "git": 'case "$1" in rev-parse) echo "$REVISION";; status) :;; log) echo 1;; *) exit 80;; esac',
            "cargo": "exit 81",
            "file": "echo 'ELF 64-bit LSB pie executable, x86-64'",
            "ssh": "exit 0",
            "scp": r'''
                src="${@: -2:1}"
                dst="${@: -1}"
                [[ -s "$src" && "$src" == "$PWD"/target/.kovi-deploy.*/kovi-release-"$REVISION".tar.gz ]] || exit 82
                [[ "$dst" == *"/incoming/$REVISION."????????????.tar.gz ]] || exit 83
                exit 84
            ''',
        }.items():
            stub = scripts / name
            stub.write_text("#!/bin/bash\n" + body + "\n")
            stub.chmod(0o755)

        for flag, expected in [("", 84), ("--keep-archive", 84), ("--dry-run", 0)]:
            binary.write_text("binary " + flag)
            result = subprocess.run(
                ["bash", scripts / "deploy-local.sh", "--no-build", "--host", "ubuntu@stub.invalid"]
                + ([flag] if flag else []),
                cwd=self.app, capture_output=True, text=True, timeout=15,
                env={"PATH": f"{scripts}:{os.environ['PATH']}", "REVISION": self.revision},
            )
            self.assertEqual(result.returncode, expected, result)
            self.assertFalse(list(target.glob(".kovi-deploy.*")))
            self.assertEqual(list(target.glob("*.tar.gz")), [archive] if flag else [])
            if flag:
                with tarfile.open(archive) as package:
                    self.assertEqual(package.extractfile("./kovi-bot").read(), binary.read_bytes())


if __name__ == "__main__":
    unittest.main()

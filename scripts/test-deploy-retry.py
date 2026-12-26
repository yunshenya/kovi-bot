#!/usr/bin/env python3
"""在临时目录中隔离本地打包和服务端激活，不连接服务器。"""
import fcntl
import hashlib
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import unittest


# 在当前 shell 内模拟服务。首个坏包重启成功但没有就绪标记。
SERVICE = r"""
sudo() {
  [[ "$*" == "-n /usr/bin/systemctl restart yunxi-jarvis.service kovi-bot.service" ]] || exit 91
  readlink "$app_dir/current" >> "$app_dir/restarts"
  if ! grep -q broken "$app_dir/current/kovi-bot"; then
    cat "$app_dir/current/REVISION" > "$ready_file"
  fi
}
systemctl() {
  case "$*" in
    "show -p ExecStart --value kovi-bot.service") echo "$app_dir/current/kovi-bot" ;;
    "show -p ExecStart --value yunxi-jarvis.service") echo "$app_dir/current/yunxi-agent jarvis --state-dir $app_dir/shared/runtime/jarvis" ;;
    "show -p MainPID --value kovi-bot.service") echo 10 ;;
    "show -p MainPID --value yunxi-jarvis.service") echo 11 ;;
    "is-active --quiet kovi-bot.service") return 0 ;;
    "is-active --quiet yunxi-jarvis.service") ! grep -q stopped "$app_dir/current/yunxi-agent" ;;
    *) exit 94 ;;
  esac
}
readlink() {
  if [[ "$*" == "-f /proc/10/exe" ]]; then echo "$(command readlink "$app_dir/current")/kovi-bot"
  elif [[ "$*" == "-f /proc/11/exe" ]]; then
    if grep -q stale "$app_dir/current/yunxi-agent"; then echo "$app_dir/releases/base/yunxi-agent"
    else echo "$(command readlink "$app_dir/current")/yunxi-agent"; fi
  else command readlink "$@"
  fi
}
curl() {
  [[ "$*" == *"127.0.0.1:6098/healthz" ]] || exit 95
  online=true
  if grep -q offline "$app_dir/current/yunxi-agent"; then online=false; fi
  echo '{"protocol":2,"revision":"'"$(cat "$app_dir/current/REVISION")"'","mode":"qq","ok":true,"listening":true,"authenticated_sse":true,"compatible":true,"downlink":true,"onebot_online":'"$online"'}'
}
seq() { echo 1; }
sleep() { :; }
file() { echo 'ELF 64-bit LSB pie executable, x86-64'; }
uname() { echo x86_64; }

# 开发机是 macOS，生产和 CI 使用 GNU 工具与较新的 bash。
if [[ "$OSTYPE" == darwin* ]]; then
  sha256sum() { shasum -a 256 "$@"; }
  flock() { python3 -c 'import fcntl; fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)'; }
  sed() { if [[ "$1" = -i ]]; then shift; command sed -i '' "$@"; else command sed "$@"; fi; }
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
        (self.previous / "yunxi-agent").write_text("base\n")
        (self.previous / "kovi-bot").chmod(0o755)
        (self.previous / "yunxi-agent").chmod(0o755)
        self.state_dir = self.app / "shared/runtime/jarvis"
        self.state_dir.mkdir(parents=True)
        self.manifest(self.previous, self.state_dir, "base")
        self.current.symlink_to(self.previous)

    def manifest(self, root, state_dir, revision):
        rows = [f"revision={revision}", "protocol=2", f"state_dir={state_dir}"]
        for name in ["kovi-bot", "yunxi-agent"]:
            rows.append(f"{name}=" + hashlib.sha256((root / name).read_bytes()).hexdigest())
        (root / "PAIR").write_text("\n".join(rows) + "\n")

    def activate(self, attempt, contents, expected, corrupt=False, brain="agent", tamper=False):
        build = self.app / "build"
        (build / "REVISION").write_text(self.revision + "\n")
        (build / "kovi-bot").write_text(contents)
        (build / "kovi-bot").chmod(0o755)
        (build / "yunxi-agent").write_text(brain)
        (build / "yunxi-agent").chmod(0o755)
        self.manifest(build, self.state_dir, self.revision)
        if tamper:
            (build / "yunxi-agent").write_text("different")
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
        return result

    def test_pair_integrity_and_rollback_prerequisites(self):
        self.activate("mixed0000000", "valid", 1, tamper=True)
        self.assertEqual(self.current.resolve(), self.previous)
        self.assertFalse((self.app / "restarts").exists(), "mixed pair was activated")
        (self.previous / "yunxi-agent").unlink()
        self.activate("prior0000000", "valid", 1)
        self.assertEqual(self.current.resolve(), self.previous)
        self.assertFalse((self.app / "restarts").exists(), "missing rollback binary ignored")

    def test_shadow_process_or_incomplete_health_rolls_back_both(self):
        for idx, fault in enumerate(["stale", "stopped", "offline"]):
            with self.subTest(fault=fault):
                result = self.activate(f"badbrain{idx:04}", "valid", 1, brain=fault)
                self.assertEqual(self.current.resolve(), self.previous)
                self.assertIn("已回滚并验证双服务", result.stderr)
                self.assertEqual((self.app / "restarts").read_text().splitlines()[-1], str(self.previous))

    def test_rollback_is_not_successful_until_previous_pair_is_ready(self):
        (self.previous / "yunxi-agent").write_text("offline")
        result = self.activate("back00000000", "broken", 1)
        self.assertIn("回滚未通过就绪验证", result.stderr)
        self.assertNotIn("已回滚并验证双服务", result.stderr)
        self.assertEqual(self.current.resolve(), self.previous)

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
        for name, mode in ((".", 0o750), ("kovi-bot", 0o550), ("yunxi-agent", 0o550), (".env", 0o600), ("bot.conf.toml", 0o640)):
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

    def test_unit_install_keeps_standard_input_for_terminal(self):
        # 仅读取脚本的安装分支。隔离传输和提权，不执行任何服务或安装命令。
        source = Path(__file__).with_name("deploy-local.sh").read_text()
        part = source.split('if [ "$install_service_flag" = 1 ]; then\n', 1)[1].split("\nelse\n", 1)[0]
        stub = r"""
set -euo pipefail
ssh_opts=(-o BatchMode=yes)
host=ubuntu@stub.invalid
port=22
step() { :; }
die() { echo "$1" >&2; exit 1; }
scp() { printf '%s\n' "$@" > sent; }
ssh() {
  case "${!#}" in
    mktemp*) printf '%s\n' "$REMOTE_DIR" ;;
    sudo*)
      [[ "$1" == -t ]] || exit 86
      read -r line
      [[ "$line" == local-terminal ]] || exit 87
      printf '%s' "${!#}" > command ;;
    cd*) : ;;
    *) exit 88 ;;
  esac
}
"""
        directory = "/tmp/kovi-bot-deploy.0123456789ab"

        def capture(path):
            return subprocess.run(["bash", "-c", stub + part], cwd=self.app, text=True,
                                  input="local-terminal\n", capture_output=True, timeout=10,
                                  env={"PATH": os.environ["PATH"], "REMOTE_DIR": path})

        self.assertNotEqual(capture("/unexpected").returncode, 0)
        self.assertFalse((self.app / "sent").exists())
        result = capture(directory)
        self.assertEqual(result.returncode, 0, result)
        self.assertEqual((self.app / "sent").read_text().splitlines()[-4:], [
            ".github/deploy/kovi-bot.service", "deploy/yunxi-jarvis.service",
            ".github/deploy/kovi-bot.sudoers", "ubuntu@stub.invalid:" + directory + "/"])
        args = shlex.split((self.app / "command").read_text())
        self.assertEqual(args[:3], ["sudo", "bash", "-c"])
        self.assertEqual(args[4:], ["install-units", directory])
        subprocess.run(["bash", "-n", "-c", args[3]], check=True)
        self.assertIn('visudo -cf "$src/kovi-bot.sudoers"', args[3])
        self.assertIn("systemctl enable yunxi-jarvis.service kovi-bot.service", args[3])

    def local_packaging_fixture(self):
        # 只复制脚本，隔离仓库的 server-login、二进制和打包目录。所有联网命令均为桩。
        scripts = self.app / "scripts"
        scripts.mkdir()
        for name in ("deploy-local.sh", "log-problem-pattern.sh"):
            shutil.copyfile(Path(__file__).with_name(name), scripts / name)
        (self.app / "bot.conf.example.toml").write_text("example=1\n")
        target = self.app / "target"
        binary = target / "x86_64-unknown-linux-gnu" / "release" / "kovi-bot"
        binary.parent.mkdir(parents=True)
        protocol = self.app / "crates/yunxi-contracts/src/delivery.rs"
        protocol.parent.mkdir(parents=True)
        protocol.write_text("pub const DELIVERY_PROTOCOL: u16 = 2;\n")
        (binary.parent / "yunxi-agent").write_text("brain")
        archive = target / f"kovi-release-{self.revision}.tar.gz"
        for name, body in {
            "git": 'case "$1" in rev-parse) echo "$REVISION";; status) :;; log) echo 1;; *) exit 80;; esac',
            "cargo": "exit 81",
            "file": "echo 'ELF 64-bit LSB pie executable, x86-64'",
            "ssh": 'echo login >> "$PWD/ssh-attempt"; exit 0',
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

        return scripts, target, binary, archive

    def test_pair_archive_is_reproducible_without_host_metadata(self):
        scripts, _, binary, archive = self.local_packaging_fixture()
        binary.write_bytes(b"fixed bridge")
        self.manifest(binary.parent, "/home/ubuntu/kovi-bot/shared/runtime/jarvis", self.revision)
        # 未列入发布清单的文件即使出现在暂存目录里也不应离开本机。
        install = scripts / "install"
        install.write_text(
            "#!/bin/bash\nset -e\n"
            + shlex.quote(shutil.which("install")) + ' "$@"\n'
            + 'if [[ "$1" == -d ]]; then echo "local only" > "${!#}/.DS_Store"; fi\n'
        )
        install.chmod(0o755)
        programs = {"kovi-bot", "yunxi-agent"}
        expected = programs | {"PAIR", "REVISION", "bot.conf.example.toml"}
        outputs = []
        for mask in (0o022, 0o077):
            result = subprocess.run(
                ["bash", scripts / "deploy-local.sh", "--no-build", "--dry-run"],
                cwd=self.app, capture_output=True, text=True, timeout=15, umask=mask,
                env={"PATH": f"{scripts}:{os.environ['PATH']}", "REVISION": self.revision},
            )
            self.assertEqual(result.returncode, 0, result)
            data = archive.read_bytes()
            outputs.append(data)
            self.assertEqual(data[:8], b"\x1f\x8b\x08" + bytes(5), "gzip 含本机时间或文件名")
            with tarfile.open(archive) as package:
                members = package.getmembers()
                self.assertCountEqual([entry.name for entry in members], ["./" + name for name in expected])
                for entry in members:
                    self.assertTrue(entry.isfile())
                    self.assertEqual(entry.mode, 0o755 if entry.name[2:] in programs else 0o644)
                    self.assertEqual((entry.uid, entry.gid, entry.uname, entry.gname), (0, 0, "", ""))
                    self.assertEqual(entry.mtime, 0)
                    self.assertFalse(entry.pax_headers)
                self.assertEqual(package.extractfile("./REVISION").read(), (self.revision + "\n").encode())
                self.assertEqual(package.extractfile("./bot.conf.example.toml").read(), b"example=1\n")
        self.assertEqual(outputs[0], outputs[1], "相同内容的归档不一致")
        self.assertFalse((self.app / "ssh-attempt").exists())

    def test_no_build_repackages_locally_and_cleans_failed_upload(self):
        scripts, target, binary, archive = self.local_packaging_fixture()
        for flag, expected in [("", 84), ("--keep-archive", 84), ("--dry-run", 0)]:
            binary.write_text("binary " + flag)
            self.manifest(binary.parent, "/home/ubuntu/kovi-bot/shared/runtime/jarvis", self.revision)
            if flag == "--dry-run":
                (self.app / "ssh-attempt").unlink()
                (self.app / "server-login").write_text("exit 89\n")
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
                    self.assertEqual(package.extractfile("./yunxi-agent").read(), b"brain")
                    self.assertEqual(package.extractfile("./PAIR").read(), (binary.parent / "PAIR").read_bytes())
            if flag == "--dry-run":
                self.assertFalse((self.app / "ssh-attempt").exists(), "dry run attempted SSH")
                (binary.parent / "yunxi-agent").write_text("stale contents")
                stale = subprocess.run(["bash", scripts / "deploy-local.sh", "--no-build", "--dry-run"],
                                       cwd=self.app, capture_output=True, text=True, timeout=15,
                                       env={"PATH": f"{scripts}:{os.environ['PATH']}", "REVISION": self.revision})
                self.assertEqual(stale.returncode, 1, stale)
                self.assertIn("双进程清单", stale.stderr)


if __name__ == "__main__":
    unittest.main()

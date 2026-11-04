#!/usr/bin/env bash
# 从 chat 工作区跑全量门禁、提交、同步到 GitHub、main 快进、supervisor 自部署。
# 参数：<self-workspace> <instruction>
#
# 顺序上先提交、再 rebase 到 GitHub 最新 main，然后才跑门禁与构建——门禁和产物
# 必须对应真正会被推上去、也会被部署的那棵树。
set -euo pipefail
WS="$1"
INSTRUCTION="$2"
[ "$(realpath "$WS")" = "/home/ubuntu/kovi-bot/workshop/chat/self" ] || {
  echo "chat-deploy 只允许 self 工作区" >&2
  exit 2
}
cd "$WS"
git remote get-url origin | grep -q 'source.git' || {
  echo "origin 不是 source.git" >&2
  exit 2
}
if [ -z "$(git status --porcelain)" ]; then
  echo "[chat] 没有未提交改动，不部署"
  exit 0
fi

export PATH="$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
export HOME="/home/ubuntu"
export CARGO_HOME="$HOME/.cargo"
export RUSTUP_HOME="$HOME/.rustup"
export RUSTUP_TOOLCHAIN=1.97.1
export CARGO_BUILD_JOBS=2
export CARGO_TARGET_DIR="/home/ubuntu/kovi-bot/workshop/target"
mkdir -p "$CARGO_TARGET_DIR"

git add -A
git commit -q -m "chat: ${INSTRUCTION:0:120}"

# 她的提交要接到 GitHub 最新 main 上，两个仓库才不会分叉。
if ! git remote get-url github >/dev/null 2>&1; then
  git remote add github github-kovi:yunshenya/kovi-bot
fi
git fetch --quiet github "+refs/heads/main:refs/remotes/github/main"
if ! git merge-base --is-ancestor github/main HEAD; then
  if ! git rebase github/main; then
    git rebase --abort || true
    echo "[chat] 与 GitHub main 冲突，已中止 rebase；提交仍留在本地，请人工处理后重跑" >&2
    exit 4
  fi
  echo "[chat] 已 rebase 到 GitHub main"
fi

cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-targets --locked
cargo build --release --locked

revision="$(git rev-parse HEAD)"
git push --quiet github "HEAD:refs/heads/main"
git push --quiet origin "HEAD:refs/heads/main"
echo "[chat] main=$revision（github + source.git 已同步）"

binary="$CARGO_TARGET_DIR/release/kovi-bot"
[ -x "$binary" ] || { echo "缺少 $binary" >&2; exit 1; }
sha="$(sha256sum "$binary" | awk '{print $1}')"
staged="/home/ubuntu/kovi-bot/incoming/chat-$revision-$sha"
cp "$binary" "$staged"
chmod 0644 "$staged"
sudo -n /usr/local/sbin/kovi-self-deploy --binary "$staged" --sha256 "$sha" --revision "$revision"
rm -f "$staged"
echo "[chat] 自部署成功 revision=$revision"

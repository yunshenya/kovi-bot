#!/usr/bin/env bash
# 把她机器上的源码镜像 source.git 跟上 GitHub，并在工作区干净时快进她的 self 工作区。
#
# 只做快进：分叉、有未提交改动、有本地提交时一律跳过并打印原因，绝不 --force、
# 绝不 reset 掉别人的工作。可以安全地每 10 分钟跑一次（cron）或手动跑。
#
# 一次性 bootstrap（服务器上，先确认只读部署密钥已在 GitHub 授权）：
#   git --git-dir=/home/ubuntu/kovi-bot/source.git remote add github \
#     github-kovi:yunshenya/kovi-bot
#   scripts/sync-source.sh --bootstrap   # 首次把 main 指到 GitHub（旧 main 需已备份到分支）
set -euo pipefail

SOURCE="${KOVI_SOURCE_REPO:-/home/ubuntu/kovi-bot/source.git}"
WORKSPACE="${KOVI_SELF_WORKSPACE:-/home/ubuntu/kovi-bot/workshop/chat/self}"
REMOTE="${KOVI_GITHUB_REMOTE:-github}"
BRANCH="${KOVI_GITHUB_BRANCH:-main}"
BOOTSTRAP=0
[ "${1:-}" = "--bootstrap" ] && BOOTSTRAP=1

log() { printf '[sync-source] %s\n' "$*"; }

if ! git --git-dir="$SOURCE" remote get-url "$REMOTE" >/dev/null 2>&1; then
    log "source.git 没有 $REMOTE remote；先按脚本头部注释做一次 bootstrap"
    exit 2
fi

git --git-dir="$SOURCE" fetch --quiet --prune "$REMOTE" "+refs/heads/$BRANCH:refs/remotes/$REMOTE/$BRANCH"
target="$(git --git-dir="$SOURCE" rev-parse "refs/remotes/$REMOTE/$BRANCH")"
current="$(git --git-dir="$SOURCE" rev-parse "refs/heads/main")"

if [ "$target" = "$current" ]; then
    log "source.git 已是最新 ${target:0:9}"
elif git --git-dir="$SOURCE" merge-base --is-ancestor "$current" "$target"; then
    git --git-dir="$SOURCE" update-ref refs/heads/main "$target" "$current"
    log "source.git main: ${current:0:9} -> ${target:0:9}"
elif [ "$BOOTSTRAP" = 1 ]; then
    # 只在首次对齐时用：旧 main 必须已经备份到某个分支，否则拒绝丢历史。
    if ! git --git-dir="$SOURCE" for-each-ref --contains "$current" --format='%(refname:short)' refs/heads |
        grep -qv '^main$'; then
        log "拒绝覆盖：旧 main ${current:0:9} 没有备份分支，先 git branch workshop/local-<sha> $current"
        exit 3
    fi
    git --git-dir="$SOURCE" update-ref refs/heads/main "$target" "$current"
    log "source.git main 已对齐 GitHub: ${current:0:9} -> ${target:0:9}（旧 main 已留在备份分支）"
else
    log "source.git main 与 $REMOTE/$BRANCH 分叉（${current:0:9} vs ${target:0:9}），不做覆盖"
    exit 3
fi

# 她的工作区：先 fetch 再判祖先关系（新 main 的对象要先到工作区仓库里），
# 脏或带本地提交时保持现场，只在能快进（或已备份）时动它。
if [ -d "$WORKSPACE/.git" ]; then
    if [ -n "$(git -C "$WORKSPACE" status --porcelain)" ]; then
        log "self 工作区有未提交改动，跳过快进"
        exit 0
    fi
    git -C "$WORKSPACE" fetch --quiet origin
    head="$(git -C "$WORKSPACE" rev-parse HEAD)"
    if ! git -C "$WORKSPACE" merge-base --is-ancestor "$head" "$target"; then
        if [ "$BOOTSTRAP" = 1 ] && git --git-dir="$SOURCE" for-each-ref --contains "$head" \
            --format='%(refname:short)' refs/heads | grep -qv '^main$'; then
            log "bootstrap：工作区 HEAD ${head:0:9} 已备份在 source.git 分支，允许移动"
        else
            log "self 工作区有本地提交，跳过快进（现场保留）"
            exit 0
        fi
    fi
    git -C "$WORKSPACE" reset --hard --quiet "origin/main"
    log "self 工作区快进到 $(git -C "$WORKSPACE" rev-parse --short HEAD)"
fi

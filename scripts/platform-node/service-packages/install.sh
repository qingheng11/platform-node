#!/usr/bin/env bash
set -euo pipefail
umask 077

if [[ $EUID -eq 0 ]]; then
    printf '%s\n' '请用运行服务的普通 Linux 账号安装。' >&2
    exit 1
fi

upgrade=false
case ${1-} in
    --upgrade) upgrade=true ;;
    "") ;;
    *) printf '%s\n' '用法：bash ./install.sh [--upgrade]' >&2; exit 2 ;;
esac
(( $# <= 1 )) || exit 2

source_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
if [[ -f "$source_dir/compute-scheduler" ]]; then
    role=compute-scheduler
    units=(compute-scheduler.service compute-experience-gateway.service)
elif [[ -f "$source_dir/compute-node" ]]; then
    role=compute-node
    units=(compute-node.service compute-node-connect.service)
else
    printf '%s\n' '安装目录里找不到程序。' >&2
    exit 1
fi

command -v python3 >/dev/null || {
    printf '%s\n' '请安装 Python 3 后重试。' >&2
    exit 1
}

existing=$(python3 "$source_dir/cli.py" --installed-binary "$role")
binary="${existing:-$HOME/.local/lib/$role/$role}"
binary_dir=$(dirname -- "$binary")
unit_dir="$HOME/.config/systemd/user"
sources=("$source_dir/$role")
targets=("$binary")
modes=(755)
for unit in "${units[@]}"; do
    sources+=("$source_dir/systemd/$unit")
    targets+=("$unit_dir/$unit")
    modes+=(644)
done

for index in "${!targets[@]}"; do
    source_file=${sources[index]}
    target=${targets[index]}
    if [[ ! -f "$source_file" || -L "$source_file" ]]; then
        printf '包内文件缺失或无效 %s\n' "$source_file" >&2
        exit 1
    fi
    if [[ -L "$target" ]] || { [[ -e "$target" ]] && [[ ! -f "$target" || ! -O "$target" ]]; }; then
        printf '无法使用安装路径 %s。\n' "$target" >&2
        exit 1
    fi
    if [[ $index == 0 && -f "$target" ]] && ! cmp -s -- "$source_file" "$target" && ! $upgrade; then
        printf '已存在其他版本 %s。请按 README 暂停服务后使用 --upgrade。\n' "$target" >&2
        exit 1
    fi
done

mkdir -p -- "$binary_dir" "$unit_dir"
for index in "${!targets[@]}"; do
    target=${targets[index]}
    if [[ -e "$target" ]]; then
        if (( index != 0 )) || cmp -s -- "${sources[index]}" "$target"; then
            continue
        fi
        backup=$(mktemp "$target.backup.XXXXXXXX")
        cp -p -- "$target" "$backup"
        printf '原程序已备份 %s\n' "$backup"
    fi
    staged=$(mktemp "$target.new.XXXXXXXX")
    trap 'rm -f -- "$staged"' EXIT
    install -m "${modes[index]}" -- "${sources[index]}" "$staged"
    mv -T -- "$staged" "$target"
    trap - EXIT
done
python3 "$source_dir/cli.py" --register "$role" "$binary"
printf '已安装 %s。配置及启动步骤见包内 README.txt。\n' "$role"

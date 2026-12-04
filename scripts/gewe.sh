#!/usr/bin/env bash
# SSH-only local entry point. Credentials remain in the existing remote env file.
set -euo pipefail

# 连接信息放本机配置，不进仓库：GEWE_SSH_TARGET（user@host）与 GEWE_SSH_KEY（私钥路径）。
gewe_config="${GEWE_CONFIG:-$HOME/.config/gewe/env}"
if [[ -f "$gewe_config" ]]; then set -a; . "$gewe_config"; set +a; fi
target="${GEWE_SSH_TARGET:-}"
key="${GEWE_SSH_KEY:-$HOME/.ssh/id_ed25519}"
[[ -n "$target" ]] || { printf 'gewe: 未配置 GEWE_SSH_TARGET，请写入 %s 或设环境变量。\n' "$gewe_config" >&2; exit 2; }
remote_env="${GEWE_REMOTE_ENV:-/opt/gewe-skill-memory/config/gewe-skill-memory.env}"
remote_cli="${GEWE_REMOTE_CLI:-/usr/local/bin/gewe-skill}"
# 远端是普通用户自己的部署（如 Mac mini 上的 ~/srv）时设 GEWE_REMOTE_SUDO=0，直接以登录用户执行。
remote_sudo="${GEWE_REMOTE_SUDO:-1}"
args=("$@")

# POSIX single-quote encoding, including embedded quotes and newlines. Never eval input.
quote() {
  local rest="$1" encoded=""
  while [[ "$rest" == *"'"* ]]; do
    encoded+="${rest%%\'*}'\"'\"'"
    rest="${rest#*\'}"
  done
  REPLY="'$encoded$rest'"
}

fail() { printf 'gewe: %s\n' "$*" >&2; exit 2; }
[[ "$target" != -* ]] || fail "GEWE_SSH_TARGET 不能以 - 开头。"
command -v ssh >/dev/null || fail "未找到 ssh，请安装或启用 OpenSSH。"

text_format=false
json_requested=false
for ((i=0; i<${#args[@]}; i++)); do
  if [[ "${args[i]}" == --json ]]; then json_requested=true; fi
  if [[ "${args[i]}" == --format=text ]] || { [[ "${args[i]}" == --format ]] && [[ "${args[i+1]:-}" == text ]]; }; then text_format=true; fi
done

# Find the command after the CLI's optional global arguments.
command_index=0
while ((command_index < ${#args[@]})); do
  case "${args[command_index]}" in
    --json) command_index=$((command_index + 1)) ;;
    --base-url|--read-token|--write-token) command_index=$((command_index + 2)) ;;
    --base-url=*|--read-token=*|--write-token=*) command_index=$((command_index + 1)) ;;
    *) break ;;
  esac
done
local_output=""
file_command=false
# Binary/file commands: the remote CLI writes to stdout ('-') and this script saves locally.
# attachments download [--repair] / voice download [--format wav|mp3] [--repair] / sns export.
if [[ "${args[command_index]:-}" == attachments && "${args[command_index+1]:-}" == download ]] ||
   [[ "${args[command_index]:-}" == voice && "${args[command_index+1]:-}" == download ]] ||
   [[ "${args[command_index]:-}" == sns && "${args[command_index+1]:-}" == export ]]; then
  file_command=true
  for ((i=command_index+2; i<${#args[@]}; i++)); do
    case "${args[i]}" in
      -o|--output)
        [[ -z "$local_output" ]] || fail "只能指定一个输出路径。"
        ((i + 1 < ${#args[@]})) || fail "--output/-o 缺少路径。"
        local_output="${args[i+1]}"
        [[ -n "$local_output" ]] || fail "输出路径不能为空。"
        args[i+1]='-'
        i=$((i+1))
        ;;
      --output=*|-o?*)
        [[ -z "$local_output" ]] || fail "只能指定一个输出路径。"
        if [[ "${args[i]}" == --output=* ]]; then local_output="${args[i]#--output=}"; else local_output="${args[i]#-o}"; fi
        [[ -n "$local_output" ]] || fail "输出路径不能为空。"
        args[i]='--output=-'
        ;;
    esac
  done
fi

# send file|image|voice|video|appmsg：输入是本机文件时改成 '-'，文件经 SSH stdin 传到远端。
# 每条命令只有这一个本机文件；--thumb/--cover 只接受 http(s) URL，video 可省略 --thumb 让远端截图。
send_input=""
is_url() { [[ "$1" =~ ^[Hh][Tt][Tt][Pp][Ss]?:// ]]; }
if [[ "${args[command_index]:-}" == send ]]; then
  # Send options may come before the kind (send --dry-run file ...), so the kind is the first positional.
  send_kind=""
  kind_index=-1
  positional=0
  input_index=-1
  name_given=false
  options_done=false
  for ((i=command_index+1; i<${#args[@]}; i++)); do
    arg="${args[i]}"
    if ! $options_done; then
      case "$arg" in
        --) options_done=true; continue ;;
        --thumb|--cover)
          is_url "${args[i+1]:-}" || fail "$arg 只接受 http(s) URL；本机图片不能和主文件一起经 stdin 上传。"
          i=$((i+1)); continue ;;
        --thumb=*|--cover=*)
          is_url "${arg#*=}" || fail "${arg%%=*} 只接受 http(s) URL；本机图片不能和主文件一起经 stdin 上传。"
          continue ;;
        --name|--name=*) name_given=true ;;
      esac
      case "$arg" in
        --name|--duration-ms|--format|--at|--url|--title|--desc|--md5|--size|--from-message|--message-key|\
        --mini-app-id|--user-name|--page-path|--display-name|--nickname|--msg-id|--new-msg-id|--create-time|--to|\
        --message-keys|--quoted-text|--lat|--lng|--label|--poi|--scale|--singer|--audio-url|--topic|\
        --app|--appid|--appname|\
        --base-url|--read-token|--write-token)
          i=$((i+1)); continue ;;
        -?*) continue ;;
      esac
    fi
    if [[ -z "$send_kind" ]]; then send_kind="$arg"; kind_index=$i; continue; fi
    positional=$((positional + 1))
    if ((positional == 2)); then input_index=$i; fi
  done
  case "$send_kind" in
    file|image|voice|video|appmsg)
      if ((input_index >= 0)); then
        value="${args[input_index]}"
        if [[ "$value" != - ]] && ! is_url "$value" && [[ -f "$value" ]]; then
          [[ -r "$value" ]] || fail "无法读取本机文件：$value"
          send_input="$value"
          args[input_index]='-'
          if [[ "$send_kind" == file ]] && ! $name_given; then
            # Insert right after the kind so a later '--' cannot turn it into a positional.
            args=("${args[@]:0:kind_index+1}" --name "${value##*/}" "${args[@]:kind_index+1}")
          fi
        fi
      fi
      ;;
  esac
fi

quote "$remote_env"; remote_script="set -a; . $REPLY; set +a; "
if [[ -n "${TZ:-}" ]]; then quote "$TZ"; remote_script+="export TZ=$REPLY; "; fi
if $file_command; then
  # 旧 CLI 会把 '-' 当服务器文件名，或根本没有该子命令：先只读检查能力，避免写错位置。
  quote "$remote_cli"; capability_cli="$REPLY"
  quote "${args[command_index]}"; capability_cli+=" $REPLY"
  quote "${args[command_index+1]}"; capability_cli+=" $REPLY"
  remote_script+="case \$( $capability_cli --help 2>/dev/null ) in *--output*) ;; *) printf '%s\\n' '远端 CLI 尚不支持该命令的 stdout 下载/导出，请先升级；没有写入服务器输出文件。' >&2; exit 2 ;; esac; "
fi
quote "$remote_cli"; remote_script+="exec $REPLY"
if ! $text_format && ! $json_requested; then remote_script+=' --json'; fi
for arg in "${args[@]}"; do quote "$arg"; remote_script+=" $REPLY"; done
quote "$remote_script"
if [[ "$remote_sudo" == 0 ]]; then remote_command="bash -c $REPLY"; else remote_command="sudo -n bash -c $REPLY"; fi

scratch="$(mktemp -d "${TMPDIR:-/tmp}/gewe.XXXXXXXX")"
output_tmp=""
cleanup() {
  rm -rf "$scratch"
  if [[ -n "$output_tmp" ]]; then rm -f "$output_tmp"; fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# 手机热点下到 OCI 往返常有 0.3 至 1 秒、握手要 6 到 10 秒：超时放宽，并复用连接（GEWE_SSH_MUX=0 关闭复用）。
ssh_args=(-T -o BatchMode=yes -o "ConnectTimeout=${GEWE_SSH_CONNECT_TIMEOUT:-25}" -o ServerAliveInterval=15 -o ServerAliveCountMax=2 -i "$key")
if [[ "${GEWE_SSH_MUX:-1}" != 0 ]]; then
  control_dir="${GEWE_SSH_CONTROL_DIR:-$HOME/.ssh/cm}"
  if mkdir -p "$control_dir" 2>/dev/null && chmod 700 "$control_dir" 2>/dev/null; then
    # Agent 会话里命令间隔常超过 10 分钟，默认保持 30 分钟；主连接失效时 ssh 会自动直连。
    ssh_args+=(-o ControlMaster=auto -o "ControlPath=$control_dir/gewe-%C" -o "ControlPersist=${GEWE_SSH_PERSIST:-30m}")
  fi
fi
if $file_command && [[ -n "$local_output" && "$local_output" != - ]]; then
  # Prefix relative paths so leading hyphens cannot become options to filesystem commands.
  [[ "$local_output" == /* ]] || local_output="./$local_output"
  parent="$(dirname "$local_output")"
  mkdir -p "$parent"
  output_tmp="$(mktemp "$parent/.gewe-output.XXXXXXXX")"
fi
run_ssh() {
  if [[ -n "$output_tmp" ]]; then
    ssh "${ssh_args[@]}" "$target" "$remote_command" >"$output_tmp" 2>"$scratch/stderr"
  elif [[ -n "$send_input" ]]; then
    ssh "${ssh_args[@]}" "$target" "$remote_command" <"$send_input" 2>"$scratch/stderr"
  else
    ssh "${ssh_args[@]}" "$target" "$remote_command" 2>"$scratch/stderr"
  fi
}
# 只在连上之前失败时重试一次：远端命令还没开始，发送类命令不会重复发出。
connect_failure='^ssh: connect to host |^ssh: Could not resolve hostname |during banner exchange|^kex_exchange_identification: '
status=0
run_ssh || status=$?
if ((status == 255)) && grep -Eq "$connect_failure" "$scratch/stderr"; then
  status=0
  run_ssh || status=$?
fi

if ((status == 255)); then
  printf 'gewe: 无法连接记忆服务器，请检查 Tailscale、SSH 密钥和 GEWE_SSH_TARGET。\n' >&2
  if [[ "${GEWE_SSH_VERBOSE:-0}" == 1 ]]; then cat "$scratch/stderr" >&2; fi
  exit "$status"
fi
cat "$scratch/stderr" >&2
if ((status != 0)); then
  printf 'gewe: 远端命令失败（退出码 %s），请查看上方具体原因。\n' "$status" >&2
  exit "$status"
fi
if [[ -n "$output_tmp" ]]; then
  mv -f "$output_tmp" "$local_output"
  output_tmp=""
  printf 'gewe: 已保存到 %s\n' "$local_output" >&2
fi

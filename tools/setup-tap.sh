#!/bin/sh
# 阶段 7 host 网络准备脚本。
#
# setup（默认）：创建由当前用户拥有的 persistent TAP，配置 172.20.0.1/24 并拉起。
# cleanup：删除 TAP。只建立 host ↔ guest 的隔离二层网络，不修改默认路由、NAT 或防火墙。
set -eu

TAP_NAME=${TOYVMM_TAP_NAME:-toyvmm-tap0}
HOST_CIDR=${TOYVMM_HOST_CIDR:-172.20.0.1/24}
ACTION=${1:-setup}

case "$ACTION" in
  setup)
    if ! ip link show "$TAP_NAME" >/dev/null 2>&1; then
      # ip tuntap add 底层使用 TUNSETIFF，并把 owner 设为当前用户；之后 toyvmm
      # 无需 root 就能把 /dev/net/tun fd attach 到这个 persistent TAP。
      sudo ip tuntap add dev "$TAP_NAME" mode tap user "$(id -un)"
    fi
    sudo ip address replace "$HOST_CIDR" dev "$TAP_NAME"
    sudo ip link set "$TAP_NAME" up
    echo "[toyvmm] TAP ready: $TAP_NAME ($HOST_CIDR)"
    echo "[toyvmm] guest: ip addr add 172.20.0.2/24 dev eth0; ip link set eth0 up"
    ;;
  cleanup)
    if ip link show "$TAP_NAME" >/dev/null 2>&1; then
      sudo ip tuntap del dev "$TAP_NAME" mode tap
    fi
    echo "[toyvmm] TAP removed: $TAP_NAME"
    ;;
  *)
    echo "usage: $0 [setup|cleanup]" >&2
    exit 2
    ;;
esac

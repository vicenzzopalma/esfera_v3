#!/usr/bin/env bash
# Instalador de Gateway Transparente em caixa Linux/OpenWrt dedicada na LAN.
# Não usar em máquinas Windows; para Windows usar setup-lan-windows.ps1.
set -euo pipefail

APP_DIR="/opt/esfera-gateway"
STATE_DIR="/var/lib/esfera-gateway"
ENV_FILE="/etc/esfera-gateway.env"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

mkdir -p "$APP_DIR" "$STATE_DIR"

if ! command -v nft >/dev/null 2>&1 || ! command -v conntrack >/dev/null 2>&1; then
  apt-get update -qq
  apt-get install -y -qq nftables conntrack iproute2 curl ca-certificates python3
fi

sysctl -w net.ipv4.ip_forward=1 >/dev/null
echo "net.ipv4.ip_forward=1" > /etc/sysctl.d/99-esfera-gateway.conf

ip rule show | grep -q "fwmark 0x1 lookup 100" || ip rule add fwmark 1 lookup 100
ip route show table 100 | grep -q "local default" || ip route add local 0.0.0.0/0 dev lo table 100

if [ "$SCRIPT_DIR" != "$APP_DIR" ]; then
  install -m 0755 "$SCRIPT_DIR/esfera_gateway.py" "$APP_DIR/esfera_gateway.py"
  install -m 0644 "$SCRIPT_DIR/nftables-tproxy.nft" "$APP_DIR/nftables-tproxy.nft"
  install -m 0644 "$SCRIPT_DIR/esfera-gateway.service" /etc/systemd/system/esfera-gateway.service
fi

nft -f "$APP_DIR/nftables-tproxy.nft"

if [ ! -f "$ENV_FILE" ]; then
  TOKEN="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"
  cat > "$ENV_FILE" <<EOF
ESFERA_GATEWAY_HOST=0.0.0.0
ESFERA_GATEWAY_PORT=8787
ESFERA_GATEWAY_MODE=lan-tproxy
ESFERA_GATEWAY_TOKEN=${TOKEN}
ESFERA_GATEWAY_STATE=${STATE_DIR}/routes.json
ESFERA_SINGBOX_CONFIG=${STATE_DIR}/sing-box.json
ESFERA_SINGBOX_BIN=/usr/local/bin/sing-box
ESFERA_GATEWAY_TPROXY_PORT=7895
ESFERA_GATEWAY_SOCKS_PORT=1081
ESFERA_SINGBOX_MANAGED=1
EOF
  chmod 0600 "$ENV_FILE"
fi

systemctl daemon-reload
systemctl enable esfera-gateway.service
systemctl restart esfera-gateway.service
echo "esfera-gateway LAN (TPROXY) ativo."

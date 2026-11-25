#!/usr/bin/env bash
set -euo pipefail

APP_DIR="/opt/esfera-gateway"
STATE_DIR="/var/lib/esfera-gateway"
ENV_FILE="/etc/esfera-gateway.env"
SERVICE_DEST="/etc/systemd/system/esfera-gateway.service"
WG_IFACE="wg0"
WG_PORT="51820"
WG_CONF="/etc/wireguard/${WG_IFACE}.conf"
VPS_PUBLIC_IP="${VPS_PUBLIC_IP:-187.77.243.224}"

mkdir -p "$APP_DIR" "$STATE_DIR" /etc/wireguard

if ! command -v conntrack >/dev/null 2>&1 || ! command -v wg >/dev/null 2>&1 || ! command -v nft >/dev/null 2>&1; then
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq conntrack wireguard-tools nftables iproute2 curl ca-certificates python3 tar gzip
fi

if ! command -v sing-box >/dev/null 2>&1; then
  ARCH="$(uname -m)"
  case "$ARCH" in
    x86_64|amd64) SB_ARCH="amd64" ;;
    aarch64|arm64) SB_ARCH="arm64" ;;
    *) echo "Arquitetura não suportada: $ARCH" >&2; exit 1 ;;
  esac
  TAG="$(curl -fsSL https://api.github.com/repos/SagerNet/sing-box/releases/latest | python3 -c 'import sys,json; print(json.load(sys.stdin)["tag_name"])' || echo "v1.11.4")"
  VER="${TAG#v}"
  TMP_DIR="$(mktemp -d)"
  trap 'rm -rf "$TMP_DIR"' EXIT
  curl -fsSL "https://github.com/SagerNet/sing-box/releases/download/${TAG}/sing-box-${VER}-linux-${SB_ARCH}.tar.gz" -o "$TMP_DIR/sb.tar.gz"
  tar -xzf "$TMP_DIR/sb.tar.gz" -C "$TMP_DIR"
  install -m 0755 "$TMP_DIR"/sing-box-*/sing-box /usr/local/bin/sing-box
fi

sing-box version

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ "$SCRIPT_DIR" != "$APP_DIR" ]; then
  install -m 0755 "$SCRIPT_DIR/esfera_gateway.py" "$APP_DIR/esfera_gateway.py"
  install -m 0644 "$SCRIPT_DIR/nftables-tproxy.nft" "$APP_DIR/nftables-tproxy.nft"
  install -m 0644 "$SCRIPT_DIR/esfera-gateway.service" "$SERVICE_DEST"
else
  install -m 0644 "$APP_DIR/esfera-gateway.service" "$SERVICE_DEST"
fi

# 1. WireGuard kernel nativo (wg0 em 10.88.0.1/24, UDP 51820)
if [ ! -f "$WG_CONF" ]; then
  WG_PRIV="$(wg genkey)"
  cat > "$WG_CONF" <<EOF
[Interface]
Address = 10.88.0.1/24
ListenPort = ${WG_PORT}
PrivateKey = ${WG_PRIV}
SaveConfig = false
EOF
  chmod 0600 "$WG_CONF"
fi

sysctl -w net.ipv4.ip_forward=1 >/dev/null
echo "net.ipv4.ip_forward=1" > /etc/sysctl.d/99-esfera-gateway.conf

if ! ip link show "$WG_IFACE" >/dev/null 2>&1; then
  wg-quick up "$WG_IFACE"
fi
systemctl enable "wg-quick@${WG_IFACE}.service" >/dev/null 2>&1 || true

# 2. Tabela TPROXY (fwmark 1 -> lo) + nftables restrito EXCLUSIVAMENTE a iifname "wg0"
ip rule show | grep -q "fwmark 0x1 lookup 100" || ip rule add fwmark 1 lookup 100
ip route show table 100 | grep -q "local default" || ip route add local 0.0.0.0/0 dev lo table 100
nft -f "$APP_DIR/nftables-tproxy.nft"

# 3. Variáveis de ambiente (preserva ESFERA_GATEWAY_TOKEN existente)
if [ ! -f "$ENV_FILE" ]; then
  TOKEN="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"
  TLS_CERT=""
  TLS_KEY=""
  if [ -f "/opt/esfera-ia/tls/cert.pem" ] && [ -f "/opt/esfera-ia/tls/key.pem" ]; then
    TLS_CERT="/opt/esfera-ia/tls/cert.pem"
    TLS_KEY="/opt/esfera-ia/tls/key.pem"
  elif [ -f "/opt/esfera-hub/tls/cert.pem" ] && [ -f "/opt/esfera-hub/tls/key.pem" ]; then
    TLS_CERT="/opt/esfera-hub/tls/cert.pem"
    TLS_KEY="/opt/esfera-hub/tls/key.pem"
  fi
  cat > "$ENV_FILE" <<EOF
ESFERA_GATEWAY_HOST=0.0.0.0
ESFERA_GATEWAY_PORT=8787
ESFERA_GATEWAY_MODE=vps-wg
ESFERA_GATEWAY_TOKEN=${TOKEN}
ESFERA_GATEWAY_STATE=${STATE_DIR}/routes.json
ESFERA_SINGBOX_CONFIG=${STATE_DIR}/sing-box.json
ESFERA_SINGBOX_BIN=/usr/local/bin/sing-box
ESFERA_GATEWAY_TPROXY_PORT=7895
ESFERA_GATEWAY_SOCKS_PORT=1081
ESFERA_CLASH_PORT=9090
ESFERA_WG_INTERFACE=${WG_IFACE}
ESFERA_WG_ENDPOINT=${VPS_PUBLIC_IP}:${WG_PORT}
ESFERA_SINGBOX_MANAGED=1
ESFERA_GATEWAY_TLS_CERT=${TLS_CERT}
ESFERA_GATEWAY_TLS_KEY=${TLS_KEY}
EOF
  chmod 0600 "$ENV_FILE"
else
  grep -q '^ESFERA_CLASH_PORT=' "$ENV_FILE" || echo "ESFERA_CLASH_PORT=9090" >> "$ENV_FILE"
  grep -q '^ESFERA_WG_INTERFACE=' "$ENV_FILE" || echo "ESFERA_WG_INTERFACE=${WG_IFACE}" >> "$ENV_FILE"
  grep -q '^ESFERA_WG_ENDPOINT=' "$ENV_FILE" || echo "ESFERA_WG_ENDPOINT=${VPS_PUBLIC_IP}:${WG_PORT}" >> "$ENV_FILE"
fi

if command -v ufw >/dev/null 2>&1 && ufw status | grep -q "Status: active"; then
  ufw allow 8787/tcp >/dev/null 2>&1 || true
  ufw allow "${WG_PORT}/udp" >/dev/null 2>&1 || true
fi

systemctl daemon-reload
systemctl enable esfera-gateway.service
systemctl restart esfera-gateway.service
sleep 1
systemctl is-active --quiet esfera-gateway.service
echo "esfera-gateway v2 ativo na VPS (wg0 + TPROXY isolado + clash_api 127.0.0.1:9090)"

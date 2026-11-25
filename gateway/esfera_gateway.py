#!/usr/bin/env python3
"""Serviço HTTP leve do Gateway Transparente do Esfera v3 (`esfera-gateway` v2).

Recursos:
- Hot-swap zero-downtime por aparelho via `sing-box` `clash_api` (sem reiniciar `sing-box` na troca de 5 em 5).
- Flush seletivo de conexões externas via `clash_api` (Windows + Linux) e `conntrack` (Linux), preservando RFC1918 / ADB Wi-Fi.
- Sonda paralela de pool SOCKS5 (RFC 1928) e HTTP CONNECT (`POST /pool/probe`).
- Sincronização dinâmica do set `nftables` `@esfera_devices` (Linux).
- Auto-provisionamento de peers WireGuard (`POST /peers/<device_key>`) com `AllowedIPs` excluindo 100% da LAN/RFC1918.
"""

from __future__ import annotations

import base64
import concurrent.futures
import hmac
import ipaddress
import json
import os
import platform
import re
import secrets
import shutil
import signal
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PRIVATE_CIDRS = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "127.0.0.0/8",
    "169.254.0.0/16",
]
PRIVATE_NETS = [ipaddress.ip_network(cidr) for cidr in PRIVATE_CIDRS]
DEVICE_KEY_RE = re.compile(r"^[A-Za-z0-9_.-]{1,64}$")


def load_env_file(path: str) -> None:
    if not path or not os.path.isfile(path):
        return
    with open(path, "r", encoding="utf-8") as fh:
        for raw in fh:
            line = raw.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            key, val = line.split("=", 1)
            key = key.strip()
            val = val.strip().strip('"').strip("'")
            if key and key not in os.environ:
                os.environ[key] = val


def is_authorized(expected_token: str, supplied_token: str) -> bool:
    if not expected_token or not supplied_token:
        return False
    return hmac.compare_digest(expected_token.encode("utf-8"), supplied_token.encode("utf-8"))


def redact_proxy_url(raw: str) -> str:
    s = (raw or "").strip()
    if not s:
        return "direct"
    if "://" in s:
        scheme_end = s.find("://")
        prefix = s[: scheme_end + 3]
        rest = s[scheme_end + 3 :]
        host_part = rest.split("/", 1)[0]
        tail = rest[len(host_part) :]
        if "@" in host_part:
            return f"{prefix}{host_part.rsplit('@', 1)[1]}{tail}"
        return s
    if "@" in s:
        return s.rsplit("@", 1)[1]
    return s


def is_private_ipv4(ip_str: str) -> bool:
    try:
        addr = ipaddress.IPv4Address(ip_str.strip())
    except ValueError:
        return False
    return any(addr in net for net in PRIVATE_NETS)


def validate_ipv4(raw: str) -> str:
    addr = ipaddress.IPv4Address((raw or "").strip())
    return str(addr)


def is_matching_orphan_singbox(exe_path: str, cmdline: str, expected_bin: str, expected_cfg: str) -> bool:
    norm_exe = os.path.normcase(os.path.abspath(exe_path.strip())) if (exe_path or "").strip() else ""
    norm_bin = os.path.normcase(os.path.abspath(expected_bin.strip())) if (expected_bin or "").strip() else ""
    norm_cfg = os.path.normcase(os.path.abspath(expected_cfg.strip())) if (expected_cfg or "").strip() else ""
    norm_cmd = os.path.normcase((cmdline or "").strip())
    if not norm_bin and not norm_cfg:
        return False
    if norm_bin and norm_exe and norm_exe == norm_bin:
        return True
    if norm_cfg and norm_cmd and norm_cfg in norm_cmd:
        return True
    return False


def compute_public_allowed_ips() -> list[str]:
    """Calcula a lista mínima de CIDRs IPv4 públicos excluindo todas as faixas RFC1918/LAN."""
    remaining = [ipaddress.IPv4Network("0.0.0.0/0")]
    for excl in PRIVATE_NETS:
        next_rem = []
        for net in remaining:
            if net.overlaps(excl):
                if excl.subnet_of(net):
                    next_rem.extend(net.address_exclude(excl))
            else:
                next_rem.append(net)
        remaining = next_rem
    return [str(n) for n in ipaddress.collapse_addresses(remaining)]


def parse_upstream_outbound(tag: str, raw: str) -> dict:
    s = (raw or "").strip()
    if not s or s.lower() == "direct":
        return {"type": "direct", "tag": tag}
    parsed = urllib.parse.urlsplit(s)
    scheme = (parsed.scheme or "").lower()
    if scheme in ("socks5", "socks5h", "socks"):
        out_type = "socks"
    elif scheme in ("http", "https"):
        out_type = "http"
    else:
        raise ValueError(f"esquema de upstream não suportado: {scheme or 'vazio'}")
    host = parsed.hostname
    port = parsed.port
    if not host or not port or port < 1 or port > 65535:
        raise ValueError("upstream sem host ou porta válidos")
    outbound = {
        "type": out_type,
        "tag": tag,
        "server": host,
        "server_port": int(port),
    }
    if parsed.username is not None:
        outbound["username"] = urllib.parse.unquote(parsed.username)
    if parsed.password is not None:
        outbound["password"] = urllib.parse.unquote(parsed.password)
    return outbound


def device_tag(device_ip: str) -> str:
    return f"dev-{device_ip.replace('.', '-')}"


def selector_tag(device_ip: str) -> str:
    return f"sel-{device_tag(device_ip)}"


def pool_outbound_tag(device_ip: str, index: int) -> str:
    return f"pool-{device_tag(device_ip)}-{index}"


def normalize_route_entry(entry: dict) -> tuple[list[str], int]:
    raw_list = entry.get("upstreams")
    if isinstance(raw_list, list) and len(raw_list) > 0:
        upstreams = [str(u or "").strip() for u in raw_list]
    else:
        upstreams = [str(entry.get("upstream", "") or "").strip()]
    idx = int(entry.get("activeIndex", 0) or 0)
    idx = max(0, min(idx, len(upstreams) - 1))
    return upstreams, idx


def build_singbox_config(
    routes: dict,
    mode: str = "vps-wg",
    tproxy_port: int = 7895,
    mixed_port: int = 1081,
    listen_host: str = "127.0.0.1",
    clash_port: int = 9090,
    clash_secret: str = "",
) -> dict:
    inbounds = []
    if mode in ("vps-wg", "lan-tproxy"):
        inbounds.append(
            {
                "type": "tproxy",
                "tag": "tproxy-in",
                "listen": "0.0.0.0",
                "listen_port": int(tproxy_port),
            }
        )
    inbounds.append(
        {
            "type": "mixed",
            "tag": "mixed-in",
            "listen": listen_host,
            "listen_port": int(mixed_port),
        }
    )

    outbounds = [{"type": "direct", "tag": "direct"}]
    rules = [{"ip_cidr": list(PRIVATE_CIDRS), "outbound": "direct"}]

    for ip in sorted(routes.keys()):
        upstreams, active_idx = normalize_route_entry(routes[ip] or {})
        pool_tags: list[str] = []
        for idx, up in enumerate(upstreams):
            ptag = pool_outbound_tag(ip, idx)
            outbounds.append(parse_upstream_outbound(ptag, up))
            pool_tags.append(ptag)
        stag = selector_tag(ip)
        outbounds.append(
            {
                "type": "selector",
                "tag": stag,
                "outbounds": pool_tags,
                "default": pool_tags[active_idx],
            }
        )
        rules.append({"source_ip_cidr": [f"{ip}/32"], "outbound": stag})

    clash_cfg: dict = {"external_controller": f"127.0.0.1:{int(clash_port)}"}
    if clash_secret:
        clash_cfg["secret"] = clash_secret

    return {
        "log": {"level": "warn", "timestamp": True},
        "experimental": {"clash_api": clash_cfg},
        "inbounds": inbounds,
        "outbounds": outbounds,
        "route": {
            "rules": rules,
            "final": "direct",
            "auto_detect_interface": platform.system().lower() == "linux",
        },
    }


def parse_conntrack_external_dsts(output: str, device_ip: str) -> list[str]:
    target_src = f"src={device_ip}"
    seen: list[str] = []
    for line in (output or "").splitlines():
        tokens = line.split()
        if target_src not in tokens:
            continue
        for tok in tokens:
            if tok.startswith("dst="):
                dst = tok[4:].strip()
                try:
                    ipaddress.IPv4Address(dst)
                except ValueError:
                    continue
                if not is_private_ipv4(dst) and dst not in seen:
                    seen.append(dst)
                break
    return seen


def select_external_clash_connection_ids(connections: list[dict], device_ip: str) -> list[str]:
    ids: list[str] = []
    for conn in connections or []:
        meta = conn.get("metadata") or {}
        src = str(meta.get("sourceIP") or "").strip()
        dst = str(meta.get("destinationIP") or "").strip()
        cid = str(conn.get("id") or "").strip()
        if not cid or src != device_ip:
            continue
        if dst and is_private_ipv4(dst):
            continue
        ids.append(cid)
    return ids


def flush_external_conntrack(device_ip: str) -> int:
    if platform.system().lower() != "linux":
        return 0
    conntrack_bin = shutil.which("conntrack")
    if not conntrack_bin:
        return 0
    try:
        listed = subprocess.run(
            [conntrack_bin, "-L", "-s", device_ip],
            capture_output=True,
            text=True,
            timeout=5,
        )
    except Exception:
        return 0
    dsts = parse_conntrack_external_dsts(listed.stdout, device_ip)
    flushed = 0
    for dst in dsts:
        try:
            res = subprocess.run(
                [conntrack_bin, "-D", "-s", device_ip, "-d", dst],
                capture_output=True,
                text=True,
                timeout=3,
            )
            if res.returncode == 0:
                flushed += 1
        except Exception:
            pass
    return flushed


def nft_sync_device(device_ip: str, add: bool) -> None:
    if platform.system().lower() != "linux":
        return
    nft_bin = shutil.which("nft")
    if not nft_bin:
        return
    op = "add" if add else "delete"
    try:
        subprocess.run(
            [nft_bin, op, "element", "inet", "esfera_gateway", "esfera_devices", "{", device_ip, "}"],
            capture_output=True,
            text=True,
            timeout=4,
        )
    except Exception:
        pass


def _clash_request(port: int, secret: str, method: str, path: str, body: dict | None = None, timeout: float = 2.0) -> tuple[int, dict]:
    url = f"http://127.0.0.1:{int(port)}{path}"
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Content-Type": "application/json"}
    if secret:
        headers["Authorization"] = f"Bearer {secret}"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="ignore").strip()
            return resp.status, (json.loads(raw) if raw else {})
    except urllib.error.HTTPError as exc:
        return exc.code, {}


def clash_api_ready(port: int, secret: str) -> bool:
    try:
        status, _ = _clash_request(port, secret, "GET", "/version", timeout=1.5)
        return 200 <= status < 300
    except Exception:
        return False


def clash_select_outbound(port: int, secret: str, sel_tag: str, target_tag: str) -> bool:
    try:
        status, _ = _clash_request(port, secret, "PUT", f"/proxies/{urllib.parse.quote(sel_tag)}", {"name": target_tag}, timeout=2.5)
        return 200 <= status < 300
    except Exception:
        return False


def clash_flush_device_external_connections(port: int, secret: str, device_ip: str) -> int:
    try:
        status, data = _clash_request(port, secret, "GET", "/connections", timeout=2.0)
        if not (200 <= status < 300):
            return 0
        ids = select_external_clash_connection_ids(data.get("connections") or [], device_ip)
        closed = 0
        for cid in ids:
            try:
                st, _ = _clash_request(port, secret, "DELETE", f"/connections/{urllib.parse.quote(cid)}", timeout=1.5)
                if 200 <= st < 300:
                    closed += 1
            except Exception:
                pass
        return closed
    except Exception:
        return 0


def _read_http_ip_from_socket(sock: socket.socket, host: str = "api.ipify.org") -> str:
    req = f"GET / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: esfera-probe/1.0\r\nConnection: close\r\n\r\n".encode("ascii")
    sock.sendall(req)
    chunks = []
    while True:
        buf = sock.recv(4096)
        if not buf:
            break
        chunks.append(buf)
        if sum(len(c) for c in chunks) > 16384:
            break
    raw = b"".join(chunks).decode("utf-8", errors="ignore")
    body = raw.split("\r\n\r\n", 1)[1] if "\r\n\r\n" in raw else raw
    for line in body.splitlines():
        cand = line.strip()
        try:
            ipaddress.ip_address(cand)
            return cand
        except ValueError:
            continue
    raise ValueError("resposta sem IP válido")


def probe_single_upstream(upstream: str, timeout: float = 5.0) -> tuple[str, int]:
    """Testa conectividade real de um proxy SOCKS5/HTTP (ou direct) e retorna (egress_ip, latency_ms)."""
    started = time.monotonic()
    s = (upstream or "").strip()
    if not s or s.lower() == "direct":
        with socket.create_connection(("api.ipify.org", 80), timeout=timeout) as sock:
            sock.settimeout(timeout)
            ip = _read_http_ip_from_socket(sock)
        return ip, int((time.monotonic() - started) * 1000)

    parsed = urllib.parse.urlsplit(s)
    scheme = (parsed.scheme or "").lower()
    host = parsed.hostname
    port = parsed.port
    if not host or not port:
        raise ValueError("host ou porta inválidos")

    with socket.create_connection((host, int(port)), timeout=timeout) as sock:
        sock.settimeout(timeout)
        if scheme in ("socks5", "socks5h", "socks"):
            if parsed.username is not None:
                sock.sendall(b"\x05\x02\x00\x02")
            else:
                sock.sendall(b"\x05\x01\x00")
            ver_meth = sock.recv(2)
            if len(ver_meth) < 2 or ver_meth[0] != 5:
                raise ValueError("handshake SOCKS5 inválido")
            if ver_meth[1] == 2:
                user_b = urllib.parse.unquote(parsed.username or "").encode("utf-8")
                pass_b = urllib.parse.unquote(parsed.password or "").encode("utf-8")
                sock.sendall(bytes([1, len(user_b)]) + user_b + bytes([len(pass_b)]) + pass_b)
                auth_resp = sock.recv(2)
                if len(auth_resp) < 2 or auth_resp[1] != 0:
                    raise ValueError("autenticação SOCKS5 recusada")
            elif ver_meth[1] != 0:
                raise ValueError("método SOCKS5 não suportado")
            target_b = b"api.ipify.org"
            sock.sendall(b"\x05\x01\x00\x03" + bytes([len(target_b)]) + target_b + struct.pack("!H", 80))
            rep = sock.recv(4)
            if len(rep) < 4 or rep[1] != 0:
                raise ValueError("CONNECT SOCKS5 recusado")
            atyp = rep[3]
            if atyp == 1:
                sock.recv(6)
            elif atyp == 3:
                dlen = sock.recv(1)[0]
                sock.recv(dlen + 2)
            elif atyp == 4:
                sock.recv(18)
            ip = _read_http_ip_from_socket(sock)
            return ip, int((time.monotonic() - started) * 1000)

        if scheme in ("http", "https"):
            headers = [
                "CONNECT api.ipify.org:80 HTTP/1.1",
                "Host: api.ipify.org:80",
            ]
            if parsed.username is not None:
                creds = f"{urllib.parse.unquote(parsed.username)}:{urllib.parse.unquote(parsed.password or '')}"
                b64 = base64.b64encode(creds.encode("utf-8")).decode("ascii")
                headers.append(f"Proxy-Authorization: Basic {b64}")
            sock.sendall(("\r\n".join(headers) + "\r\n\r\n").encode("ascii"))
            resp = b""
            while b"\r\n\r\n" not in resp and len(resp) < 4096:
                chunk = sock.recv(1024)
                if not chunk:
                    break
                resp += chunk
            first_line = resp.split(b"\r\n", 1)[0].decode("ascii", errors="ignore")
            if " 200 " not in first_line:
                raise ValueError(f"proxy HTTP recusou CONNECT ({first_line.strip()})")
            ip = _read_http_ip_from_socket(sock)
            return ip, int((time.monotonic() - started) * 1000)

        raise ValueError(f"esquema não suportado: {scheme}")


def probe_pool(upstreams: list[str], forbidden_ips: list[str] | None = None, timeout: float = 5.0) -> list[dict]:
    forbidden_set = {ip.strip() for ip in (forbidden_ips or []) if ip.strip()}

    def _one(idx_up: tuple[int, str]) -> dict:
        idx, up = idx_up
        label = redact_proxy_url(up)
        try:
            ip, ms = probe_single_upstream(up, timeout=timeout)
            is_forb = ip in forbidden_set
            return {
                "index": idx,
                "upstreamLabel": label,
                "ok": not is_forb,
                "egressIp": ip,
                "latencyMs": ms,
                "forbidden": is_forb,
                "error": "IP bloqueado (rede do escritório)" if is_forb else "",
            }
        except Exception as exc:
            return {
                "index": idx,
                "upstreamLabel": label,
                "ok": False,
                "egressIp": "",
                "latencyMs": 0,
                "forbidden": False,
                "error": redact_proxy_url(str(exc)),
            }

    if not upstreams:
        return []
    workers = min(8, len(upstreams))
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        return list(ex.map(_one, enumerate(upstreams)))


class GatewayState:
    def __init__(
        self,
        state_path: str,
        singbox_config_path: str,
        singbox_bin: str,
        mode: str,
        tproxy_port: int,
        mixed_port: int,
        listen_host: str,
        managed_singbox: bool = True,
        clash_port: int = 9090,
        clash_secret: str = "",
        wg_interface: str = "",
        wg_endpoint: str = "",
        peers_path: str = "",
    ) -> None:
        self.lock = threading.RLock()
        self.state_path = state_path
        self.singbox_config_path = singbox_config_path
        self.singbox_bin = singbox_bin
        self.mode = mode
        self.tproxy_port = tproxy_port
        self.mixed_port = mixed_port
        self.listen_host = listen_host
        self.managed_singbox = managed_singbox
        self.clash_port = clash_port
        self.clash_secret = clash_secret or secrets.token_hex(16)
        self.wg_interface = wg_interface.strip()
        self.wg_endpoint = wg_endpoint.strip()
        self.peers_path = peers_path or os.path.join(os.path.dirname(os.path.abspath(state_path)), "peers.json")
        self.singbox_proc: subprocess.Popen | None = None
        self.routes: dict[str, dict] = self._load_json_dict(self.state_path)
        self.peers: dict[str, dict] = self._load_json_dict(self.peers_path)
        self._apply_singbox(start_if_empty=True)
        for ip in self.routes:
            nft_sync_device(ip, add=True)

    def _load_json_dict(self, path: str) -> dict:
        if not path or not os.path.isfile(path):
            return {}
        try:
            with open(path, "r", encoding="utf-8") as fh:
                data = json.load(fh)
            if isinstance(data, dict):
                return data
        except Exception:
            pass
        return {}

    def _atomic_write_json(self, path: str, payload: dict) -> None:
        parent = os.path.dirname(os.path.abspath(path))
        if parent:
            os.makedirs(parent, exist_ok=True)
        tmp = f"{path}.tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump(payload, fh, indent=2, ensure_ascii=False)
        os.replace(tmp, path)

    def _find_singbox_bin(self) -> str | None:
        if self.singbox_bin and os.path.isfile(self.singbox_bin):
            return self.singbox_bin
        return shutil.which(self.singbox_bin or "sing-box")

    def singbox_running(self) -> bool:
        return self.singbox_proc is not None and self.singbox_proc.poll() is None

    def wg_ready(self) -> bool:
        if not self.wg_interface or platform.system().lower() != "linux":
            return False
        wg_bin = shutil.which("wg")
        if not wg_bin:
            return False
        try:
            r = subprocess.run([wg_bin, "show", self.wg_interface, "public-key"], capture_output=True, text=True, timeout=3)
            return r.returncode == 0 and bool(r.stdout.strip())
        except Exception:
            return False

    def _kill_orphan_windows_singbox(self) -> int:
        if not self.managed_singbox or platform.system().lower() != "windows":
            return 0
        bin_path = self._find_singbox_bin() or ""
        cfg_path = self.singbox_config_path or ""
        if not bin_path and not cfg_path:
            return 0
        norm_bin = os.path.abspath(bin_path) if bin_path else ""
        norm_cfg = os.path.abspath(cfg_path) if cfg_path else ""
        env = os.environ.copy()
        env["ESFERA_MATCH_BIN"] = norm_bin
        env["ESFERA_MATCH_CFG"] = norm_cfg
        ps_script = (
            "$ProgressPreference = 'SilentlyContinue'; "
            "$b = $env:ESFERA_MATCH_BIN; $c = $env:ESFERA_MATCH_CFG; $k = 0; "
            "Get-CimInstance Win32_Process -Filter \"Name='sing-box.exe'\" -ErrorAction SilentlyContinue | ForEach-Object { "
            "$p = $_; $e = [string]$p.ExecutablePath; $l = [string]$p.CommandLine; "
            "$m = ($b -and $e -and [string]::Equals($e, $b, [System.StringComparison]::OrdinalIgnoreCase)) "
            "-or ($c -and $l -and ($l.IndexOf($c, [System.StringComparison]::OrdinalIgnoreCase) -ge 0)); "
            "if ($m) { try { Stop-Process -Id $p.ProcessId -Force -ErrorAction Stop; $k++ } catch {} } "
            "}; Write-Output $k"
        )
        killed = 0
        try:
            kwargs: dict = {"creationflags": getattr(subprocess, "CREATE_NO_WINDOW", 0)}
            res = subprocess.run(
                ["powershell", "-NoProfile", "-Command", ps_script],
                capture_output=True,
                text=True,
                timeout=8,
                env=env,
                **kwargs,
            )
            lines = [ln.strip() for ln in (res.stdout or "").splitlines() if ln.strip()]
            if res.returncode == 0 and lines and lines[-1].isdigit():
                killed = int(lines[-1])
        except Exception:
            killed = 0
        if killed > 0:
            time.sleep(0.3)
        return killed

    def stop_singbox(self) -> None:
        proc = self.singbox_proc
        self.singbox_proc = None
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
        self._kill_orphan_windows_singbox()

    def _apply_singbox(self, start_if_empty: bool = False) -> None:
        cfg = build_singbox_config(
            self.routes,
            mode=self.mode,
            tproxy_port=self.tproxy_port,
            mixed_port=self.mixed_port,
            listen_host=self.listen_host,
            clash_port=self.clash_port,
            clash_secret=self.clash_secret,
        )
        bin_path = self._find_singbox_bin()
        if bin_path:
            tmp_cfg = f"{self.singbox_config_path}.check.tmp"
            self._atomic_write_json(tmp_cfg, cfg)
            chk = subprocess.run([bin_path, "check", "-c", tmp_cfg], capture_output=True, text=True, timeout=10)
            if chk.returncode != 0:
                try:
                    os.remove(tmp_cfg)
                except OSError:
                    pass
                raise ValueError(f"config sing-box inválida: {(chk.stderr or chk.stdout).strip()}")
            os.replace(tmp_cfg, self.singbox_config_path)
            if self.managed_singbox and (self.routes or start_if_empty):
                self.stop_singbox()
                kwargs: dict = {}
                if platform.system().lower() == "windows":
                    kwargs["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0)
                log_dir = os.path.dirname(os.path.abspath(self.singbox_config_path))
                log_path = os.path.join(log_dir, "sing-box.log")
                stderr_fh = None
                try:
                    if log_dir:
                        os.makedirs(log_dir, exist_ok=True)
                    stderr_fh = open(log_path, "ab")
                except OSError:
                    stderr_fh = None
                try:
                    self.singbox_proc = subprocess.Popen(
                        [bin_path, "run", "-c", self.singbox_config_path],
                        stdout=subprocess.DEVNULL,
                        stderr=stderr_fh if stderr_fh is not None else subprocess.DEVNULL,
                        **kwargs,
                    )
                finally:
                    if stderr_fh is not None:
                        try:
                            stderr_fh.close()
                        except OSError:
                            pass
                deadline = time.monotonic() + 2.5
                while time.monotonic() < deadline:
                    if self.singbox_proc.poll() is not None:
                        break
                    if clash_api_ready(self.clash_port, self.clash_secret):
                        break
                    time.sleep(0.15)
                if self.singbox_proc.poll() is not None:
                    print(
                        f"[esfera-gateway] aviso: sing-box encerrou logo após iniciar (rc={self.singbox_proc.returncode})",
                        file=sys.stderr,
                        flush=True,
                    )
        else:
            self._atomic_write_json(self.singbox_config_path, cfg)

    def _flush_device(self, device_ip: str) -> int:
        closed = clash_flush_device_external_connections(self.clash_port, self.clash_secret, device_ip)
        closed += flush_external_conntrack(device_ip)
        return closed

    def health_payload(self) -> dict:
        with self.lock:
            return {
                "ok": True,
                "mode": self.mode,
                "routes": len(self.routes),
                "singboxBinFound": self._find_singbox_bin() is not None,
                "singboxRunning": self.singbox_running(),
                "clashApiReady": clash_api_ready(self.clash_port, self.clash_secret),
                "wgReady": self.wg_ready(),
            }

    def list_routes(self) -> list[dict]:
        with self.lock:
            out = []
            for ip, entry in sorted(self.routes.items()):
                ups, idx = normalize_route_entry(entry)
                out.append(
                    {
                        "active": True,
                        "deviceIp": ip,
                        "activeIndex": idx,
                        "poolSize": len(ups),
                        "upstreamLabel": redact_proxy_url(ups[idx]),
                        "updatedAt": entry.get("updatedAt", 0),
                    }
                )
            return out

    def get_route(self, device_ip: str) -> dict | None:
        with self.lock:
            entry = self.routes.get(device_ip)
            if entry is None:
                return None
            ups, idx = normalize_route_entry(entry)
            return {
                "active": True,
                "deviceIp": device_ip,
                "activeIndex": idx,
                "poolSize": len(ups),
                "upstreamLabel": redact_proxy_url(ups[idx]),
                "updatedAt": entry.get("updatedAt", 0),
            }

    def set_route(
        self,
        device_ip: str,
        upstream: str = "",
        flush_external: bool = True,
        upstreams: list[str] | None = None,
        active_index: int = 0,
    ) -> dict:
        with self.lock:
            if upstreams is not None and len(upstreams) > 0:
                clean_list = [str(u or "").strip() for u in upstreams]
            else:
                clean_list = [(upstream or "").strip()]
            for i, u in enumerate(clean_list):
                parse_upstream_outbound(pool_outbound_tag(device_ip, i), u)
            idx = max(0, min(int(active_index or 0), len(clean_list) - 1))

            prev_entry = self.routes.get(device_ip)
            prev_list = normalize_route_entry(prev_entry)[0] if prev_entry else None
            hot_swapped = False

            if (
                prev_list == clean_list
                and self.singbox_running()
                and clash_api_ready(self.clash_port, self.clash_secret)
                and clash_select_outbound(self.clash_port, self.clash_secret, selector_tag(device_ip), pool_outbound_tag(device_ip, idx))
            ):
                self.routes[device_ip] = {
                    "upstreams": clean_list,
                    "activeIndex": idx,
                    "upstream": clean_list[idx],
                    "updatedAt": int(time.time()),
                }
                self._atomic_write_json(self.state_path, self.routes)
                hot_swapped = True
            else:
                previous = dict(self.routes)
                self.routes[device_ip] = {
                    "upstreams": clean_list,
                    "activeIndex": idx,
                    "upstream": clean_list[idx],
                    "updatedAt": int(time.time()),
                }
                try:
                    self._apply_singbox()
                except Exception:
                    self.routes = previous
                    raise
                self._atomic_write_json(self.state_path, self.routes)
                nft_sync_device(device_ip, add=True)

            if flush_external:
                self._flush_device(device_ip)
            return {
                "active": True,
                "deviceIp": device_ip,
                "activeIndex": idx,
                "poolSize": len(clean_list),
                "upstreamLabel": redact_proxy_url(clean_list[idx]),
                "hotSwapped": hot_swapped,
            }

    def switch_route(
        self,
        device_ip: str,
        target_index: int | None = None,
        auto_next: bool = False,
        forbidden_ips: list[str] | None = None,
        previous_ip: str = "",
    ) -> dict:
        with self.lock:
            entry = self.routes.get(device_ip)
            if entry is None:
                raise KeyError("rota não encontrada")
            ups, cur_idx = normalize_route_entry(entry)
            probed_ip = ""
            latency_ms = 0

            if target_index is not None:
                chosen = int(target_index) % len(ups)
            elif auto_next:
                order = [((cur_idx + 1 + step) % len(ups)) for step in range(len(ups))]
                forb_set = {x.strip() for x in (forbidden_ips or []) if x.strip()}
                chosen = -1
                for cand in order:
                    try:
                        ip_obs, ms = probe_single_upstream(ups[cand], timeout=4.0)
                        if ip_obs in forb_set:
                            continue
                        if len(ups) > 1 and previous_ip and ip_obs == previous_ip:
                            continue
                        chosen = cand
                        probed_ip = ip_obs
                        latency_ms = ms
                        break
                    except Exception:
                        continue
                if chosen < 0:
                    raise RuntimeError("nenhum proxy saudável disponível no pool")
            else:
                chosen = (cur_idx + 1) % len(ups)

            res = self.set_route(device_ip, upstreams=ups, active_index=chosen, flush_external=True)
            res["ok"] = True
            res["probedIp"] = probed_ip
            res["latencyMs"] = latency_ms
            return res

    def delete_route(self, device_ip: str) -> bool:
        with self.lock:
            if device_ip not in self.routes:
                return False
            del self.routes[device_ip]
            self._apply_singbox()
            self._atomic_write_json(self.state_path, self.routes)
            nft_sync_device(device_ip, add=False)
            self._flush_device(device_ip)
            return True

    def rotate_route(self, device_ip: str, webhook_url: str = "") -> dict:
        webhook = (webhook_url or "").strip()
        webhook_status = None
        if webhook:
            parsed = urllib.parse.urlsplit(webhook)
            if parsed.scheme not in ("http", "https") or not parsed.netloc:
                raise ValueError("webhookUrl inválida")
            req = urllib.request.Request(webhook, method="GET")
            try:
                with urllib.request.urlopen(req, timeout=15) as resp:
                    webhook_status = resp.status
            except urllib.error.HTTPError as exc:
                if exc.code == 405:
                    req_post = urllib.request.Request(
                        webhook, data=b"{}", method="POST", headers={"Content-Type": "application/json"}
                    )
                    with urllib.request.urlopen(req_post, timeout=15) as resp2:
                        webhook_status = resp2.status
                else:
                    raise ValueError(f"webhook retornou HTTP {exc.code}") from exc
        flushed = self._flush_device(device_ip)
        return {
            "ok": True,
            "deviceIp": device_ip,
            "flushedExternal": flushed,
            "webhookStatus": webhook_status,
        }

    def provision_wireguard_peer(self, device_key: str) -> dict:
        if not DEVICE_KEY_RE.match(device_key):
            raise ValueError("device_key inválido")
        if not self.wg_ready():
            raise RuntimeError("interface WireGuard não está ativa neste Gateway")
        wg_bin = shutil.which("wg") or "wg"
        with self.lock:
            server_pub = subprocess.check_output([wg_bin, "show", self.wg_interface, "public-key"], text=True, timeout=3).strip()
            existing = self.peers.get(device_key)
            if existing:
                peer_ip = existing["peerIp"]
                old_pub = existing.get("publicKey", "")
                if old_pub:
                    subprocess.run([wg_bin, "set", self.wg_interface, "peer", old_pub, "remove"], capture_output=True, timeout=4)
            else:
                used = {p["peerIp"] for p in self.peers.values()}
                peer_ip = ""
                for octet in range(2, 251):
                    cand = f"10.88.0.{octet}"
                    if cand not in used:
                        peer_ip = cand
                        break
                if not peer_ip:
                    raise RuntimeError("pool de IPs WireGuard esgotado (10.88.0.2-250)")

            client_priv = subprocess.check_output([wg_bin, "genkey"], text=True, timeout=3).strip()
            client_pub = subprocess.check_output([wg_bin, "pubkey"], input=client_priv + "\n", text=True, timeout=3).strip()
            subprocess.run(
                [wg_bin, "set", self.wg_interface, "peer", client_pub, "allowed-ips", f"{peer_ip}/32"],
                check=True,
                capture_output=True,
                text=True,
                timeout=4,
            )
            wg_quick = shutil.which("wg-quick")
            if wg_quick:
                subprocess.run([wg_quick, "save", self.wg_interface], capture_output=True, text=True, timeout=5)

            self.peers[device_key] = {
                "peerIp": peer_ip,
                "publicKey": client_pub,
                "updatedAt": int(time.time()),
            }
            self._atomic_write_json(self.peers_path, self.peers)

            allowed_cidrs = ", ".join(compute_public_allowed_ips())
            endpoint = self.wg_endpoint or "187.77.243.224:51820"
            client_conf = (
                "[Interface]\n"
                f"PrivateKey = {client_priv}\n"
                f"Address = {peer_ip}/32\n"
                "DNS = 1.1.1.1, 8.8.8.8\n\n"
                "[Peer]\n"
                f"PublicKey = {server_pub}\n"
                f"Endpoint = {endpoint}\n"
                f"AllowedIPs = {allowed_cidrs}\n"
                "PersistentKeepalive = 25\n"
            )
            return {
                "deviceKey": device_key,
                "peerIp": peer_ip,
                "serverEndpoint": endpoint,
                "clientConfig": client_conf,
            }

    def delete_wireguard_peer(self, device_key: str) -> bool:
        if not DEVICE_KEY_RE.match(device_key):
            raise ValueError("device_key inválido")
        with self.lock:
            existing = self.peers.pop(device_key, None)
            if not existing:
                return False
            wg_bin = shutil.which("wg")
            if wg_bin and self.wg_interface and existing.get("publicKey"):
                subprocess.run([wg_bin, "set", self.wg_interface, "peer", existing["publicKey"], "remove"], capture_output=True, timeout=4)
                wg_quick = shutil.which("wg-quick")
                if wg_quick:
                    subprocess.run([wg_quick, "save", self.wg_interface], capture_output=True, text=True, timeout=5)
            self._atomic_write_json(self.peers_path, self.peers)
            return True


def make_handler(state: GatewayState, expected_token: str):
    class GatewayHandler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args) -> None:  # noqa: A002
            return

        def _send_json(self, code: int, payload: dict) -> None:
            raw = json.dumps(payload, ensure_ascii=False).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def _require_auth(self) -> bool:
            supplied = self.headers.get("X-Gateway-Token", "")
            if not is_authorized(expected_token, supplied):
                self._send_json(401, {"error": "token inválido ou ausente"})
                return False
            return True

        def _read_json(self) -> dict:
            length = int(self.headers.get("Content-Length", "0") or "0")
            if length <= 0:
                return {}
            if length > 262144:
                raise ValueError("corpo muito grande")
            body = self.rfile.read(length).decode("utf-8-sig")
            data = json.loads(body)
            if not isinstance(data, dict):
                raise ValueError("JSON deve ser um objeto")
            return data

        def do_GET(self) -> None:  # noqa: N802
            if not self._require_auth():
                return
            path = urllib.parse.urlsplit(self.path).path.rstrip("/") or "/"
            if path == "/health":
                self._send_json(200, state.health_payload())
                return
            if path == "/routes":
                self._send_json(200, {"routes": state.list_routes()})
                return
            if path == "/peers":
                with state.lock:
                    peers = [{"deviceKey": k, **v} for k, v in sorted(state.peers.items())]
                self._send_json(200, {"peers": peers})
                return
            if path.startswith("/routes/"):
                raw_ip = path[len("/routes/") :]
                try:
                    ip = validate_ipv4(raw_ip)
                except ValueError:
                    self._send_json(400, {"error": "IPv4 inválido"})
                    return
                route = state.get_route(ip)
                if route is None:
                    self._send_json(404, {"error": "rota não encontrada", "active": False, "deviceIp": ip})
                    return
                self._send_json(200, route)
                return
            self._send_json(404, {"error": "endpoint não encontrado"})

        def do_PUT(self) -> None:  # noqa: N802
            if not self._require_auth():
                return
            path = urllib.parse.urlsplit(self.path).path.rstrip("/")
            if not path.startswith("/routes/"):
                self._send_json(404, {"error": "endpoint não encontrado"})
                return
            raw_ip = path[len("/routes/") :]
            try:
                ip = validate_ipv4(raw_ip)
                data = self._read_json()
                upstream = str(data.get("upstream", ""))
                upstreams = data.get("upstreams") if isinstance(data.get("upstreams"), list) else None
                active_idx = int(data.get("activeIndex", 0) or 0)
                flush_ext = bool(data.get("flushExternal", True))
                res = state.set_route(
                    ip,
                    upstream=upstream,
                    flush_external=flush_ext,
                    upstreams=upstreams,
                    active_index=active_idx,
                )
                self._send_json(200, res)
            except ValueError as exc:
                self._send_json(400, {"error": str(exc)})
            except Exception as exc:
                self._send_json(500, {"error": redact_proxy_url(str(exc))})

        def do_POST(self) -> None:  # noqa: N802
            if not self._require_auth():
                return
            path = urllib.parse.urlsplit(self.path).path.rstrip("/")
            if path == "/pool/probe":
                try:
                    data = self._read_json()
                    ups = data.get("upstreams") or []
                    forb = data.get("forbiddenIps") or []
                    if not isinstance(ups, list):
                        raise ValueError("upstreams deve ser uma lista")
                    results = probe_pool([str(u) for u in ups], [str(x) for x in forb], timeout=5.0)
                    self._send_json(200, {"results": results})
                except ValueError as exc:
                    self._send_json(400, {"error": str(exc)})
                return
            if path.startswith("/peers/"):
                key = path[len("/peers/") :].strip("/")
                try:
                    res = state.provision_wireguard_peer(key)
                    self._send_json(200, res)
                except ValueError as exc:
                    self._send_json(400, {"error": str(exc)})
                except Exception as exc:
                    self._send_json(503, {"error": str(exc)})
                return
            if path.startswith("/routes/") and path.endswith("/switch"):
                raw_ip = path[len("/routes/") : -len("/switch")].strip("/")
                try:
                    ip = validate_ipv4(raw_ip)
                    data = self._read_json()
                    target_idx = data.get("targetIndex")
                    res = state.switch_route(
                        ip,
                        target_index=int(target_idx) if target_idx is not None else None,
                        auto_next=bool(data.get("autoNext", False)),
                        forbidden_ips=data.get("forbiddenIps") or [],
                        previous_ip=str(data.get("previousIp", "") or ""),
                    )
                    self._send_json(200, res)
                except KeyError as exc:
                    self._send_json(404, {"error": str(exc)})
                except ValueError as exc:
                    self._send_json(400, {"error": str(exc)})
                except Exception as exc:
                    self._send_json(502, {"error": redact_proxy_url(str(exc))})
                return
            if path.startswith("/routes/") and path.endswith("/rotate"):
                raw_ip = path[len("/routes/") : -len("/rotate")].strip("/")
                try:
                    ip = validate_ipv4(raw_ip)
                    data = self._read_json()
                    webhook = str(data.get("webhookUrl", ""))
                    res = state.rotate_route(ip, webhook_url=webhook)
                    self._send_json(200, res)
                except ValueError as exc:
                    self._send_json(400, {"error": str(exc)})
                except Exception as exc:
                    self._send_json(502, {"error": str(exc)})
                return
            self._send_json(404, {"error": "endpoint não encontrado"})

        def do_DELETE(self) -> None:  # noqa: N802
            if not self._require_auth():
                return
            path = urllib.parse.urlsplit(self.path).path.rstrip("/")
            if path.startswith("/peers/"):
                key = path[len("/peers/") :].strip("/")
                try:
                    removed = state.delete_wireguard_peer(key)
                    self._send_json(200, {"ok": True, "removed": removed, "deviceKey": key})
                except ValueError as exc:
                    self._send_json(400, {"error": str(exc)})
                return
            if not path.startswith("/routes/"):
                self._send_json(404, {"error": "endpoint não encontrado"})
                return
            raw_ip = path[len("/routes/") :]
            try:
                ip = validate_ipv4(raw_ip)
                removed = state.delete_route(ip)
                self._send_json(200, {"ok": True, "removed": removed, "deviceIp": ip})
            except ValueError:
                self._send_json(400, {"error": "IPv4 inválido"})

    return GatewayHandler


def main() -> int:
    env_file = os.environ.get("ESFERA_GATEWAY_ENV_FILE", "")
    if env_file:
        load_env_file(env_file)

    host = os.environ.get("ESFERA_GATEWAY_HOST", "127.0.0.1").strip()
    port = int(os.environ.get("ESFERA_GATEWAY_PORT", "8787"))
    token = os.environ.get("ESFERA_GATEWAY_TOKEN", "").strip()
    if not token:
        print("ERRO: defina ESFERA_GATEWAY_TOKEN antes de iniciar esfera_gateway.", file=sys.stderr)
        return 2

    mode = os.environ.get("ESFERA_GATEWAY_MODE", "vps-wg").strip()
    base_dir = os.path.dirname(os.path.abspath(__file__))
    state_path = os.environ.get("ESFERA_GATEWAY_STATE", os.path.join(base_dir, "routes.json"))
    sb_cfg = os.environ.get("ESFERA_SINGBOX_CONFIG", os.path.join(base_dir, "sing-box.json"))
    sb_bin = os.environ.get("ESFERA_SINGBOX_BIN", "sing-box")
    tproxy_port = int(os.environ.get("ESFERA_GATEWAY_TPROXY_PORT", "7895"))
    mixed_port = int(os.environ.get("ESFERA_GATEWAY_SOCKS_PORT", "1081"))
    clash_port = int(os.environ.get("ESFERA_CLASH_PORT", "9090"))
    clash_secret = os.environ.get("ESFERA_CLASH_SECRET", "").strip()
    wg_iface = os.environ.get("ESFERA_WG_INTERFACE", "").strip()
    wg_endpoint = os.environ.get("ESFERA_WG_ENDPOINT", "").strip()
    managed = os.environ.get("ESFERA_SINGBOX_MANAGED", "1") == "1"

    listen_host = host if mode == "lan-windows" else "127.0.0.1"
    state = GatewayState(
        state_path=state_path,
        singbox_config_path=sb_cfg,
        singbox_bin=sb_bin,
        mode=mode,
        tproxy_port=tproxy_port,
        mixed_port=mixed_port,
        listen_host=listen_host,
        managed_singbox=managed,
        clash_port=clash_port,
        clash_secret=clash_secret,
        wg_interface=wg_iface,
        wg_endpoint=wg_endpoint,
    )

    server = ThreadingHTTPServer((host, port), make_handler(state, token))
    cert_path = os.environ.get("ESFERA_GATEWAY_TLS_CERT", "").strip()
    key_path = os.environ.get("ESFERA_GATEWAY_TLS_KEY", "").strip()
    scheme = "http"
    if cert_path and key_path and os.path.isfile(cert_path) and os.path.isfile(key_path):
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(certfile=cert_path, keyfile=key_path)
        server.socket = ctx.wrap_socket(server.socket, server_side=True)
        scheme = "https"

    def shutdown_handler(_signum, _frame):
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGINT, shutdown_handler)
    if hasattr(signal, "SIGTERM"):
        signal.signal(signal.SIGTERM, shutdown_handler)

    print(f"[esfera-gateway] ouvindo em {scheme}://{host}:{port} (modo={mode}, clash=127.0.0.1:{clash_port})", flush=True)
    try:
        server.serve_forever()
    finally:
        state.stop_singbox()
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

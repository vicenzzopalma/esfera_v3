import http.client
import ipaddress
import json
import os
import socket
import tempfile
import threading
import unittest
from http.server import ThreadingHTTPServer

import esfera_gateway as gw


class EsferaGatewayTests(unittest.TestCase):
    def test_redige_credenciais_sem_perder_host_porta(self):
        self.assertEqual(
            gw.redact_proxy_url("socks5://user:s3nha@198.51.100.10:1080"),
            "socks5://198.51.100.10:1080",
        )
        self.assertEqual(
            gw.redact_proxy_url("http://usr:p@ss@203.0.113.5:8080"),
            "http://203.0.113.5:8080",
        )
        self.assertEqual(
            gw.redact_proxy_url("socks5://203.0.113.5:1080"),
            "socks5://203.0.113.5:1080",
        )
        self.assertEqual(gw.redact_proxy_url(""), "direct")

    def test_parse_upstream_outbound_socks_http_e_direct(self):
        socks = gw.parse_upstream_outbound("dev-1", "socks5://u1:p1@10.20.30.40:1080")
        self.assertEqual(socks["type"], "socks")
        self.assertEqual(socks["server"], "10.20.30.40")
        self.assertEqual(socks["server_port"], 1080)
        self.assertEqual(socks["username"], "u1")
        self.assertEqual(socks["password"], "p1")

        http_out = gw.parse_upstream_outbound("dev-2", "http://10.20.30.41:8080")
        self.assertEqual(http_out["type"], "http")
        self.assertEqual(http_out["server_port"], 8080)
        self.assertNotIn("username", http_out)

        direct = gw.parse_upstream_outbound("dev-3", "")
        self.assertEqual(direct, {"type": "direct", "tag": "dev-3"})

        with self.assertRaises(ValueError):
            gw.parse_upstream_outbound("dev-bad", "ftp://1.2.3.4:21")

    def test_config_singbox_usa_selector_clash_api_e_bypass_rfc1918(self):
        routes = {
            "192.168.1.105": {
                "upstreams": ["socks5://u:p@1.1.1.1:1080", "socks5://u:p@3.3.3.3:1080"],
                "activeIndex": 1,
            },
            "10.88.0.2": {"upstream": "http://u:p@2.2.2.2:8080"},
        }
        cfg = gw.build_singbox_config(
            routes,
            mode="vps-wg",
            tproxy_port=7895,
            mixed_port=1081,
            listen_host="127.0.0.1",
            clash_port=9090,
            clash_secret="segredo-loopback",
        )
        self.assertEqual(cfg["experimental"]["clash_api"]["external_controller"], "127.0.0.1:9090")
        self.assertEqual(cfg["experimental"]["clash_api"]["secret"], "segredo-loopback")

        rules = cfg["route"]["rules"]
        self.assertGreaterEqual(len(rules), 3)
        self.assertEqual(rules[0]["outbound"], "direct")
        self.assertIn("192.168.0.0/16", rules[0]["ip_cidr"])
        self.assertIn("10.0.0.0/8", rules[0]["ip_cidr"])
        self.assertIn("172.16.0.0/12", rules[0]["ip_cidr"])

        device_rules = rules[1:]
        self.assertEqual(device_rules[0]["source_ip_cidr"], ["10.88.0.2/32"])
        self.assertEqual(device_rules[0]["outbound"], "sel-dev-10-88-0-2")
        self.assertEqual(device_rules[1]["source_ip_cidr"], ["192.168.1.105/32"])
        self.assertEqual(device_rules[1]["outbound"], "sel-dev-192-168-1-105")

        sel_105 = next(o for o in cfg["outbounds"] if o["tag"] == "sel-dev-192-168-1-105")
        self.assertEqual(sel_105["type"], "selector")
        self.assertEqual(sel_105["outbounds"], ["pool-dev-192-168-1-105-0", "pool-dev-192-168-1-105-1"])
        self.assertEqual(sel_105["default"], "pool-dev-192-168-1-105-1")

    def test_flush_conntrack_nunca_inclui_destinos_rfc1918_ou_adb(self):
        sample = "\n".join([
            "tcp 6 431990 ESTABLISHED src=192.168.1.105 dst=192.168.1.50 sport=44112 dport=5555",
            "tcp 6 120 ESTABLISHED src=192.168.1.105 dst=157.240.222.60 sport=50000 dport=443",
            "udp 17 30 src=192.168.1.105 dst=10.8.0.1 sport=51111 dport=51820",
            "tcp 6 90 ESTABLISHED src=192.168.1.105 dst=18.231.5.10 sport=52222 dport=5222",
            "tcp 6 90 ESTABLISHED src=192.168.1.200 dst=8.8.8.8 sport=53333 dport=443",
        ])
        dsts = gw.parse_conntrack_external_dsts(sample, "192.168.1.105")
        self.assertEqual(dsts, ["157.240.222.60", "18.231.5.10"])

    def test_clash_flush_filtra_somente_aparelho_e_destinos_publicos(self):
        connections = [
            {"id": "adb-lan", "metadata": {"sourceIP": "192.168.1.105", "destinationIP": "192.168.1.146"}},
            {"id": "wg-gw", "metadata": {"sourceIP": "192.168.1.105", "destinationIP": "10.88.0.1"}},
            {"id": "wa-ext", "metadata": {"sourceIP": "192.168.1.105", "destinationIP": "157.240.222.60"}},
            {"id": "outro-dev", "metadata": {"sourceIP": "192.168.1.106", "destinationIP": "157.240.222.60"}},
        ]
        ids = gw.select_external_clash_connection_ids(connections, "192.168.1.105")
        self.assertEqual(ids, ["wa-ext"])

    def test_wireguard_allowed_ips_exclui_rfc1918_e_mantem_internet_publica(self):
        cidrs = gw.compute_public_allowed_ips()
        nets = [ipaddress.IPv4Network(c) for c in cidrs]
        for priv in ("192.168.1.105", "192.168.0.1", "10.0.0.1", "172.16.5.4", "127.0.0.1"):
            addr = ipaddress.IPv4Address(priv)
            self.assertFalse(any(addr in n for n in nets), f"{priv} não deveria estar em AllowedIPs")
        for pub in ("8.8.8.8", "157.240.222.60", "187.77.243.224", "179.99.88.77"):
            addr = ipaddress.IPv4Address(pub)
            self.assertTrue(any(addr in n for n in nets), f"{pub} deveria estar em AllowedIPs")

    def test_auth_token_compara_em_tempo_constante_e_rejeita_vazio(self):
        self.assertFalse(gw.is_authorized("", ""))
        self.assertFalse(gw.is_authorized("segredo", ""))
        self.assertFalse(gw.is_authorized("segredo", "errado"))
        self.assertTrue(gw.is_authorized("segredo", "segredo"))

    def test_api_http_exige_token_suporta_pool_bom_e_redige_credenciais(self):
        with tempfile.TemporaryDirectory() as tmp:
            state = gw.GatewayState(
                state_path=os.path.join(tmp, "routes.json"),
                singbox_config_path=os.path.join(tmp, "sing-box.json"),
                singbox_bin="sing-box-inexistente",
                mode="lan-windows",
                tproxy_port=7895,
                mixed_port=1081,
                listen_host="127.0.0.1",
                managed_singbox=False,
            )
            srv = ThreadingHTTPServer(("127.0.0.1", 0), gw.make_handler(state, "tok-teste"))
            t = threading.Thread(target=srv.serve_forever, daemon=True)
            t.start()
            try:
                port = srv.server_address[1]
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request("GET", "/health")
                self.assertEqual(conn.getresponse().status, 401)

                headers = {"X-Gateway-Token": "tok-teste", "Content-Type": "application/json"}
                conn.request("GET", "/health", headers=headers)
                r_health = conn.getresponse()
                self.assertEqual(r_health.status, 200)
                hdata = json.loads(r_health.read())
                self.assertTrue(hdata["ok"])
                self.assertIn("clashApiReady", hdata)

                raw_json = json.dumps({
                    "upstreams": [
                        "socks5://usr:senha_secreta@45.45.45.45:1080",
                        "socks5://usr:outra_senha@46.46.46.46:1080",
                    ],
                    "activeIndex": 0,
                    "flushExternal": False,
                })
                body_bom = ("\ufeff" + raw_json).encode("utf-8")
                conn.request("PUT", "/routes/192.168.1.105", body=body_bom, headers=headers)
                r_put = conn.getresponse()
                self.assertEqual(r_put.status, 200)
                put_data = json.loads(r_put.read())
                self.assertEqual(put_data["upstreamLabel"], "socks5://45.45.45.45:1080")
                self.assertNotIn("senha_secreta", json.dumps(put_data))

                switch_body = json.dumps({"targetIndex": 1})
                conn.request("POST", "/routes/192.168.1.105/switch", body=switch_body, headers=headers)
                r_sw = conn.getresponse()
                self.assertEqual(r_sw.status, 200)
                sw_data = json.loads(r_sw.read())
                self.assertEqual(sw_data["activeIndex"], 1)
                self.assertEqual(sw_data["upstreamLabel"], "socks5://46.46.46.46:1080")

                conn.request("GET", "/routes/192.168.1.105", headers=headers)
                r_get = conn.getresponse()
                self.assertEqual(r_get.status, 200)
                get_data = json.loads(r_get.read())
                self.assertTrue(get_data["active"])
                self.assertEqual(get_data["activeIndex"], 1)
                self.assertNotIn("outra_senha", json.dumps(get_data))
                conn.close()
            finally:
                srv.shutdown()
                srv.server_close()

    def test_pool_probe_detecta_proxy_morto_sem_travar(self):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.bind(("127.0.0.1", 0))
        closed_port = sock.getsockname()[1]
        sock.close()

        results = gw.probe_pool([f"socks5://u:segredo@127.0.0.1:{closed_port}"], forbidden_ips=["177.10.20.30"], timeout=1.0)
        self.assertEqual(len(results), 1)
        self.assertFalse(results[0]["ok"])
        self.assertNotIn("segredo", results[0]["upstreamLabel"])

    def test_identificacao_de_singbox_orfao_somente_do_gateway(self):
        expected_bin = os.path.join(tempfile.gettempdir(), "esfera-gw", "sing-box.exe")
        expected_cfg = os.path.join(tempfile.gettempdir(), "esfera-gw", "sing-box.json")
        other_bin = os.path.join(tempfile.gettempdir(), "outro-app", "sing-box.exe")
        other_cfg = os.path.join(tempfile.gettempdir(), "outro-app", "config.json")

        self.assertTrue(gw.is_matching_orphan_singbox(expected_bin, "", expected_bin, expected_cfg))
        self.assertTrue(
            gw.is_matching_orphan_singbox(
                other_bin,
                f'"{other_bin}" run -c "{expected_cfg}"',
                expected_bin,
                expected_cfg,
            )
        )
        self.assertFalse(
            gw.is_matching_orphan_singbox(
                other_bin,
                f'"{other_bin}" run -c "{other_cfg}"',
                expected_bin,
                expected_cfg,
            )
        )
        self.assertFalse(gw.is_matching_orphan_singbox("", "", "", ""))
        self.assertFalse(gw.is_matching_orphan_singbox(expected_bin, expected_cfg, "", ""))


if __name__ == "__main__":
    unittest.main()

"""Testes do esfera-ctl e do MCP fino contra um Esfera FAKE (servidor HTTP local de mentira).

Rodar: python -m unittest scripts/test_esfera_ctl.py   (não abre o Esfera nem toca em aparelho)
"""
import io
import json
import os
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stdout
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import esfera_ctl  # noqa: E402
import esfera_ctl_mcp  # noqa: E402

LEITURA, ESCRITA = "l" * 64, "e" * 64


class EsferaFake(BaseHTTPRequestHandler):
    pedidos = []

    def log_message(self, *a):
        pass

    def _responder(self, status, corpo, tipo="application/json"):
        dados = corpo if isinstance(corpo, bytes) else json.dumps(corpo).encode()
        self.send_response(status)
        self.send_header("Content-Type", tipo)
        self.send_header("Content-Length", str(len(dados)))
        self.end_headers()
        self.wfile.write(dados)

    def _tratar(self, metodo):
        url = urlparse(self.path)
        q = {k: v[0] for k, v in parse_qs(url.query).items()}
        tam = int(self.headers.get("Content-Length") or 0)
        corpo = json.loads(self.rfile.read(tam)) if tam else None
        token = (self.headers.get("Authorization") or "").removeprefix("Bearer ")
        EsferaFake.pedidos.append({"metodo": metodo, "caminho": url.path, "q": q, "corpo": corpo,
                                   "ator": self.headers.get("X-Esfera-Ator"), "token": token})
        if token not in (LEITURA, ESCRITA):
            return self._responder(401, {"ok": False, "erro": "token"})
        if metodo != "GET" and token != ESCRITA:
            return self._responder(403, {"ok": False, "erro": "só leitura"})
        if metodo == "DELETE" and q.get("confirmar") != "true":
            return self._responder(409, {"ok": False, "erro": "Ação perigosa"})
        if url.path.endswith("/tela") and q.get("formato") == "png":
            return self._responder(200, b"\x89PNG-fake", "image/png")
        if url.path.endswith("/tela"):
            return self._responder(200, {"ok": True, "pngBase64": "iVBORw0KGgo="})
        self._responder(200, {"ok": True, "eco": url.path})

    def do_GET(self):
        self._tratar("GET")

    def do_POST(self):
        self._tratar("POST")

    def do_PATCH(self):
        self._tratar("PATCH")

    def do_DELETE(self):
        self._tratar("DELETE")


class Base(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.srv = ThreadingHTTPServer(("127.0.0.1", 0), EsferaFake)
        threading.Thread(target=cls.srv.serve_forever, daemon=True).start()
        cls.dir = tempfile.mkdtemp()
        cls.token = Path(cls.dir) / "control.token"
        cls.token.write_text(json.dumps({"url": f"http://127.0.0.1:{cls.srv.server_port}", "leitura": LEITURA, "escrita": ESCRITA}))
        os.environ["ESFERA_CONTROL_TOKEN_FILE"] = str(cls.token)

    @classmethod
    def tearDownClass(cls):
        cls.srv.shutdown()

    def setUp(self):
        EsferaFake.pedidos.clear()

    def rodar(self, *args):
        out = io.StringIO()
        with redirect_stdout(out):
            codigo = esfera_ctl.main(list(args))
        return codigo, out.getvalue()


class TestCli(Base):
    def test_pausar_campanha_usa_token_de_escrita_e_ator(self):
        codigo, _ = self.rodar("--ator", "coord", "campanha", "pausar", "22")
        self.assertEqual(codigo, 0)
        p = EsferaFake.pedidos[-1]
        self.assertEqual((p["metodo"], p["caminho"], p["token"], p["ator"]), ("POST", "/v1/campanhas/22/pausar", ESCRITA, "coord"))

    def test_leitura_nao_escreve(self):
        codigo, _ = self.rodar("--leitura", "campanha", "pausar", "22")
        self.assertEqual(codigo, 1)
        self.assertEqual(EsferaFake.pedidos[-1]["token"], LEITURA)

    def test_apagar_sem_confirmar_falha_com_codigo_2(self):
        self.assertEqual(self.rodar("campanha", "apagar", "30")[0], 2)
        self.assertEqual(self.rodar("campanha", "apagar", "30", "--confirmar")[0], 0)
        self.assertEqual(EsferaFake.pedidos[-1]["q"], {"confirmar": "true"})

    def test_editar_manda_so_campos_informados(self):
        self.rodar("campanha", "editar", "22", "--intervalo-min", "40", "--aparelhos", "a, b")
        self.assertEqual(EsferaFake.pedidos[-1]["corpo"], {"intervaloMin": 40, "aparelhos": ["a", "b"]})
        self.rodar("campanha", "editar", "22", "--so-enviar-com-ia", "nao")
        self.assertEqual(EsferaFake.pedidos[-1]["corpo"], {"soEnviarComIa": False})
        self.assertEqual(EsferaFake.pedidos[-1]["metodo"], "PATCH")

    def test_regua_config_e_tela(self):
        self.rodar("regua", "config", "--simulacao", "nao", "--confirmar")
        p = EsferaFake.pedidos[-1]
        self.assertEqual((p["caminho"], p["corpo"], p["q"]), ("/v1/regua/config", {"simulacao": False}, {"confirmar": "true"}))
        self.rodar("regua", "config", "--max-atraso30d", "0")
        self.assertEqual(EsferaFake.pedidos[-1]["corpo"], {"maxAtraso30d": 0})
        saida = Path(self.dir) / "t.png"
        codigo, _ = self.rodar("aparelho", "tela", "12", "--saida", str(saida))
        self.assertEqual(codigo, 0)
        self.assertEqual(saida.read_bytes(), b"\x89PNG-fake")

    def test_recusa_url_fora_do_pc(self):
        with self.assertRaises(SystemExit):
            esfera_ctl.Cliente(url="http://192.168.1.181:47792", token="x")


class TestMcp(Base):
    def servidor(self, leitura=False):
        return esfera_ctl_mcp.Servidor(esfera_ctl.Cliente(escrita=not leitura, ator="mcp-teste"), leitura)

    def test_initialize_e_lista(self):
        s = self.servidor()
        r = s.tratar({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
        self.assertEqual(r["result"]["serverInfo"]["name"], "esfera-controle")
        self.assertIsNone(s.tratar({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        nomes = [t["name"] for t in s.tratar({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})["result"]["tools"]]
        self.assertIn("esfera_campanha_acao", nomes)
        self.assertFalse(any("enviar" in n for n in nomes))

    def test_modo_leitura_esconde_e_bloqueia_escrita(self):
        s = self.servidor(leitura=True)
        nomes = [t["name"] for t in s.ferramentas()]
        self.assertNotIn("esfera_campanha_acao", nomes)
        r = s.chamar("esfera_campanha_acao", {"id": 22, "acao": "pausar"})
        self.assertTrue(r["isError"])
        self.assertEqual(EsferaFake.pedidos, [])

    def test_chamada_vira_http(self):
        s = self.servidor()
        r = s.tratar({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                      "params": {"name": "esfera_campanha_acao", "arguments": {"id": 22, "acao": "pausar"}}})
        self.assertNotIn("isError", r["result"])
        self.assertEqual(EsferaFake.pedidos[-1]["caminho"], "/v1/campanhas/22/pausar")
        self.assertEqual(EsferaFake.pedidos[-1]["ator"], "mcp-teste")
        r = s.chamar("esfera_campanha_apagar", {"id": 30})
        self.assertTrue(r["isError"])
        img = s.chamar("esfera_aparelho_tela", {"id": "12"})
        self.assertEqual(img["content"][0]["type"], "image")


if __name__ == "__main__":
    unittest.main()

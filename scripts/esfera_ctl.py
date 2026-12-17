#!/usr/bin/env python3
"""esfera-ctl: linha de comando da API de controle do Esfera v3 (Item 118).

Fala só com http://127.0.0.1 usando o token de %LOCALAPPDATA%\\esfera_v3\\control.token.
Sem dependências: só a biblioteca padrão do Python 3.8+. Veja docs/controle-api.md.

Exemplos:
  python scripts/esfera_ctl.py resumo
  python scripts/esfera_ctl.py campanha pausar 22
  python scripts/esfera_ctl.py campanha editar 22 --intervalo-min 40 --intervalo-max 90
  python scripts/esfera_ctl.py regua pausar
  python scripts/esfera_ctl.py aparelho tela 12 --saida tela12.png
  python scripts/esfera_ctl.py eventos --empresa 1
  python scripts/esfera_ctl.py campanha apagar 30 --confirmar
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path


class ErroApi(Exception):
    def __init__(self, status: int, mensagem: str):
        super().__init__(f"HTTP {status}: {mensagem}")
        self.status = status
        self.mensagem = mensagem


def caminho_token() -> Path:
    base = os.environ.get("LOCALAPPDATA") or os.environ.get("APPDATA") or os.path.expanduser("~")
    return Path(base) / "esfera_v3" / "control.token"


class Cliente:
    """Cliente HTTP mínimo. `escrita=False` usa o token de leitura (não consegue mudar nada)."""

    def __init__(self, url: str | None = None, token: str | None = None, escrita: bool = True,
                 ator: str | None = None, arquivo_token: Path | None = None, timeout: float = 30.0):
        dados = {}
        arquivo = arquivo_token or Path(os.environ.get("ESFERA_CONTROL_TOKEN_FILE") or caminho_token())
        if not (url and token):
            try:
                dados = json.loads(arquivo.read_text(encoding="utf-8"))
            except FileNotFoundError:
                raise SystemExit(f"Token não encontrado em {arquivo}: o Esfera está aberto neste PC?")
        self.url = (url or os.environ.get("ESFERA_CONTROL_URL") or dados.get("url") or "http://127.0.0.1:47792").rstrip("/")
        host = urllib.parse.urlparse(self.url).hostname
        if host not in ("127.0.0.1", "localhost", "::1"):
            raise SystemExit("esfera-ctl só fala com o Esfera deste PC (127.0.0.1).")
        self.token = token or os.environ.get("ESFERA_CONTROL_TOKEN") or dados.get("escrita" if escrita else "leitura") or ""
        self.ator = ator or os.environ.get("ESFERA_CTL_ATOR") or f"esfera-ctl:{os.environ.get('USERNAME', 'local')}"
        self.timeout = timeout

    def _pedido(self, metodo: str, caminho: str, query: dict | None = None, corpo: dict | None = None):
        q = {k: v for k, v in (query or {}).items() if v is not None}
        url = self.url + caminho + (("?" + urllib.parse.urlencode(q)) if q else "")
        dados = json.dumps(corpo).encode("utf-8") if corpo is not None else None
        req = urllib.request.Request(url, data=dados, method=metodo)
        req.add_header("Authorization", f"Bearer {self.token}")
        req.add_header("X-Esfera-Ator", self.ator)
        if dados is not None:
            req.add_header("Content-Type", "application/json")
        return req

    def chamar(self, metodo: str, caminho: str, query: dict | None = None, corpo: dict | None = None, bruto: bool = False):
        req = self._pedido(metodo, caminho, query, corpo)
        try:
            # Com "Só enviar com texto gerado pela IA", iniciar espera a IA gerar o primeiro texto (até 240 s).
            espera = max(self.timeout, 270) if caminho.endswith(("/iniciar", "/retomar")) else self.timeout
            with urllib.request.urlopen(req, timeout=espera) as r:
                conteudo = r.read()
                if bruto:
                    return conteudo
                return json.loads(conteudo.decode("utf-8") or "{}")
        except urllib.error.HTTPError as e:
            texto = e.read().decode("utf-8", "replace")
            try:
                msg = json.loads(texto).get("erro", texto)
            except ValueError:
                msg = texto
            raise ErroApi(e.code, msg) from None
        except urllib.error.URLError as e:
            raise ErroApi(0, f"Esfera fora do ar ou API desligada ({e.reason}).") from None

    def eventos(self, query: dict | None = None):
        """Gera (evento, dados) do log ao vivo (SSE) até Ctrl+C."""
        req = self._pedido("GET", "/v1/eventos", query)
        with urllib.request.urlopen(req, timeout=None) as r:
            evento, dados = "message", []
            for linha in r:
                linha = linha.decode("utf-8", "replace").rstrip("\r\n")
                if not linha:
                    if dados:
                        yield evento, "\n".join(dados)
                    evento, dados = "message", []
                elif linha.startswith("event:"):
                    evento = linha[6:].strip()
                elif linha.startswith("data:"):
                    dados.append(linha[5:].lstrip())


def _conf(a) -> dict:
    return {"confirmar": "true"} if getattr(a, "confirmar", False) else {}


def montar_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(prog="esfera-ctl", description="Controle local do Esfera v3 (só 127.0.0.1).")
    p.add_argument("--url", help="padrão: o do control.token")
    p.add_argument("--leitura", action="store_true", help="usa o token só de leitura")
    p.add_argument("--ator", help="nome que vai para a auditoria (padrão esfera-ctl:<usuário>)")
    sub = p.add_subparsers(dest="grupo", required=True)

    sub.add_parser("saude", help="confere se a API responde")
    sub.add_parser("resumo", help="campanhas ativas, aparelhos e régua")
    sub.add_parser("proximos", help="próximos envios das campanhas em execução").add_argument("--limite", type=int)

    c = sub.add_parser("campanha", help="campanhas").add_subparsers(dest="acao", required=True)
    c.add_parser("listar").add_argument("--status", help="running, paused, draft...")
    for nome in ("ver", "iniciar", "pausar", "retomar"):
        c.add_parser(nome).add_argument("id", type=int)
    for nome in ("parar", "apagar", "reprocessar-falhas"):
        x = c.add_parser(nome)
        x.add_argument("id", type=int)
        x.add_argument("--confirmar", action="store_true", help="obrigatório: ação perigosa")
    f = c.add_parser("fila")
    f.add_argument("id", type=int)
    f.add_argument("--limite", type=int)
    e = c.add_parser("editar")
    e.add_argument("id", type=int)
    e.add_argument("--nome")
    e.add_argument("--saudacao")
    e.add_argument("--mensagem")
    e.add_argument("--mensagem-arquivo", help="lê o corpo de um arquivo UTF-8")
    e.add_argument("--encerramento")
    e.add_argument("--intervalo-min", type=int)
    e.add_argument("--intervalo-max", type=int)
    e.add_argument("--aparelhos", help="ids separados por vírgula (substitui a lista)")
    e.add_argument("--numero-retorno")
    e.add_argument("--so-enviar-com-ia", choices=["sim", "nao"], help="sem texto da IA nada sai e a campanha pausa")

    r = sub.add_parser("regua", help="Régua Ao Vivo").add_subparsers(dest="acao", required=True)
    r.add_parser("ver")
    rf = r.add_parser("fila")
    rf.add_argument("--status")
    rf.add_argument("--limite", type=int)
    r.add_parser("log").add_argument("--limite", type=int)
    r.add_parser("pausar")
    r.add_parser("retomar").add_argument("--confirmar", action="store_true", help="exigido se ligar o envio real")
    r.add_parser("pular").add_argument("item", type=int)
    r.add_parser("limpar-fila").add_argument("--confirmar", action="store_true")
    rc = r.add_parser("config")
    rc.add_argument("--ativa", choices=["sim", "nao"])
    rc.add_argument("--simulacao", choices=["sim", "nao"])
    rc.add_argument("--modo30d", choices=["confirm", "auto"])
    rc.add_argument("--aparelhos", help="ids separados por vírgula")
    rc.add_argument("--modelo15d")
    rc.add_argument("--modelo30d")
    rc.add_argument("--max-atraso30d", type=int, help="maior atraso em dias que recebe o aviso de 30 dias (0 = sem limite)")
    rc.add_argument("--confirmar", action="store_true", help="exigido para ligar o envio real")

    a = sub.add_parser("aparelho", help="aparelhos").add_subparsers(dest="acao", required=True)
    a.add_parser("listar")
    a.add_parser("ver").add_argument("id", help="id, serial ou id Esfera")
    ap = a.add_parser("pausar")
    ap.add_argument("id")
    ap.add_argument("--motivo")
    ar = a.add_parser("retomar")
    ar.add_argument("id")
    ar.add_argument("--confirmar", action="store_true", help="exigido se a trava foi do sistema")
    at = a.add_parser("tela")
    at.add_argument("id")
    at.add_argument("--saida", default=None, help="arquivo .png (padrão tela_<id>.png)")
    al = a.add_parser("logcat")
    al.add_argument("id")
    al.add_argument("--tags", default="EsferaTyping")
    al.add_argument("--linhas", type=int, default=200)
    al.add_argument("--filtro")

    lg = sub.add_parser("logs", help="log do app")
    lg.add_argument("--depois", type=int)
    lg.add_argument("--limite", type=int)
    ev = sub.add_parser("eventos", help="log ao vivo (SSE) até Ctrl+C")
    ev.add_argument("--empresa", type=int)
    ev.add_argument("--fonte")
    ev.add_argument("--depois", type=int)
    sub.add_parser("auditoria", help="escritas feitas pela API").add_argument("--limite", type=int)
    return p


def _lista(txt):
    return [x.strip() for x in txt.split(",") if x.strip()] if txt is not None else None


def executar(a, cli: Cliente):
    """Traduz os argumentos em uma chamada da API e devolve o JSON (ou None quando já gravou arquivo)."""
    g, acao = a.grupo, getattr(a, "acao", None)
    if g == "saude":
        return cli.chamar("GET", "/v1/saude")
    if g == "resumo":
        return cli.chamar("GET", "/v1/resumo")
    if g == "proximos":
        return cli.chamar("GET", "/v1/proximos", {"limite": a.limite})
    if g == "logs":
        return cli.chamar("GET", "/v1/logs", {"depois": a.depois, "limite": a.limite})
    if g == "auditoria":
        return cli.chamar("GET", "/v1/auditoria", {"limite": a.limite})
    if g == "campanha":
        if acao == "listar":
            return cli.chamar("GET", "/v1/campanhas", {"status": a.status})
        if acao == "ver":
            return cli.chamar("GET", f"/v1/campanhas/{a.id}")
        if acao == "fila":
            return cli.chamar("GET", f"/v1/campanhas/{a.id}/fila", {"limite": a.limite})
        if acao in ("iniciar", "pausar", "retomar", "parar", "reprocessar-falhas"):
            return cli.chamar("POST", f"/v1/campanhas/{a.id}/{acao}", _conf(a))
        if acao == "apagar":
            return cli.chamar("DELETE", f"/v1/campanhas/{a.id}", _conf(a))
        if acao == "editar":
            mensagem = a.mensagem
            if a.mensagem_arquivo:
                mensagem = Path(a.mensagem_arquivo).read_text(encoding="utf-8")
            corpo = {"nome": a.nome, "saudacao": a.saudacao, "mensagem": mensagem, "encerramento": a.encerramento,
                     "intervaloMin": a.intervalo_min, "intervaloMax": a.intervalo_max,
                     "aparelhos": _lista(a.aparelhos), "numeroRetorno": a.numero_retorno,
                     "soEnviarComIa": None if a.so_enviar_com_ia is None else a.so_enviar_com_ia == "sim"}
            corpo = {k: v for k, v in corpo.items() if v is not None}
            if not corpo:
                raise SystemExit("Nada para editar: passe ao menos um campo.")
            return cli.chamar("PATCH", f"/v1/campanhas/{a.id}", corpo=corpo)
    if g == "regua":
        if acao == "ver":
            return cli.chamar("GET", "/v1/regua")
        if acao == "fila":
            return cli.chamar("GET", "/v1/regua/fila", {"status": a.status, "limite": a.limite})
        if acao == "log":
            return cli.chamar("GET", "/v1/regua/log", {"limite": a.limite})
        if acao in ("pausar", "retomar"):
            return cli.chamar("POST", f"/v1/regua/{acao}", _conf(a))
        if acao == "pular":
            return cli.chamar("POST", f"/v1/regua/itens/{a.item}/pular")
        if acao == "limpar-fila":
            return cli.chamar("POST", "/v1/regua/fila/limpar", _conf(a))
        if acao == "config":
            sim = {"sim": True, "nao": False, None: None}
            corpo = {"ativa": sim[a.ativa], "simulacao": sim[a.simulacao], "modo30d": a.modo30d,
                     "aparelhos": _lista(a.aparelhos), "modelo15d": a.modelo15d, "modelo30d": a.modelo30d,
                     "maxAtraso30d": a.max_atraso30d}
            corpo = {k: v for k, v in corpo.items() if v is not None}
            if not corpo:
                raise SystemExit("Nada para mudar na régua.")
            return cli.chamar("PATCH", "/v1/regua/config", _conf(a), corpo)
    if g == "aparelho":
        if acao == "listar":
            return cli.chamar("GET", "/v1/aparelhos")
        ident = urllib.parse.quote(str(a.id), safe="")
        if acao == "ver":
            return cli.chamar("GET", f"/v1/aparelhos/{ident}")
        if acao == "pausar":
            return cli.chamar("POST", f"/v1/aparelhos/{ident}/pausar", corpo={"motivo": a.motivo} if a.motivo else {})
        if acao == "retomar":
            return cli.chamar("POST", f"/v1/aparelhos/{ident}/retomar", _conf(a))
        if acao == "logcat":
            return cli.chamar("GET", f"/v1/aparelhos/{ident}/logcat", {"tags": a.tags, "linhas": a.linhas, "filtro": a.filtro})
        if acao == "tela":
            png = cli.chamar("GET", f"/v1/aparelhos/{ident}/tela", {"formato": "png"}, bruto=True)
            saida = Path(a.saida or f"tela_{a.id}.png")
            saida.write_bytes(png)
            return {"ok": True, "arquivo": str(saida.resolve()), "bytes": len(png)}
    raise SystemExit("Comando não reconhecido.")


def main(argv=None) -> int:
    for fluxo in (sys.stdout, sys.stderr):
        try:
            fluxo.reconfigure(encoding="utf-8")
        except (AttributeError, ValueError):
            pass
    a = montar_parser().parse_args(argv)
    cli = Cliente(url=a.url, escrita=not a.leitura, ator=a.ator)
    try:
        if a.grupo == "eventos":
            q = {"empresa": a.empresa, "fonte": a.fonte, "depois": a.depois}
            for evento, dados in cli.eventos(q):
                print(f"[{evento}] {dados}", flush=True)
            return 0
        print(json.dumps(executar(a, cli), ensure_ascii=False, indent=2))
        return 0
    except ErroApi as e:
        print(json.dumps({"ok": False, "status": e.status, "erro": e.mensagem}, ensure_ascii=False), file=sys.stderr)
        return 2 if e.status in (409,) else 1
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    sys.exit(main())

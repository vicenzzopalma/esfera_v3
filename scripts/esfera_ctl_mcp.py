#!/usr/bin/env python3
"""Servidor MCP fino (stdio, JSON-RPC 2.0) sobre a API de controle do Esfera v3 (Item 118).

Cada ferramenta é só uma chamada HTTP para http://127.0.0.1 via esfera_ctl.Cliente; nenhuma
envia mensagem a cliente. Ações perigosas exigem `confirmar: true` no argumento.

Registro no Claude Code:
  claude mcp add esfera-controle -- python "D:\\Novo\\Esfera v3\\scripts\\esfera_ctl_mcp.py"
Só leitura (para uma LLM que só deve olhar):
  ... esfera_ctl_mcp.py --leitura
"""
from __future__ import annotations

import json
import os
import sys
import urllib.parse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from esfera_ctl import Cliente, ErroApi  # noqa: E402

PROTOCOLO = "2024-11-05"


def _id(v):
    return urllib.parse.quote(str(v), safe="")


def _obj(props: dict, obrig: list | None = None) -> dict:
    return {"type": "object", "properties": props, "required": obrig or [], "additionalProperties": False}


INT = {"type": "integer"}
STR = {"type": "string"}
BOOL = {"type": "boolean"}
CONF = {"type": "boolean", "description": "obrigatório true: ação perigosa"}
LISTA = {"type": "array", "items": {"type": "string"}}


def _q(conf):
    return {"confirmar": "true"} if conf else {}


# nome -> (descrição, esquema, escrita?, função(cli, args))
FERRAMENTAS = {
    "esfera_resumo": ("Visão geral: campanhas ativas, aparelhos online e Régua.", _obj({}), False,
                      lambda c, a: c.chamar("GET", "/v1/resumo")),
    "esfera_campanhas": ("Lista campanhas (filtro opcional por status: running, paused, draft...).", _obj({"status": STR}), False,
                         lambda c, a: c.chamar("GET", "/v1/campanhas", {"status": a.get("status")})),
    "esfera_campanha": ("Detalhe de uma campanha.", _obj({"id": INT}, ["id"]), False,
                        lambda c, a: c.chamar("GET", f"/v1/campanhas/{int(a['id'])}")),
    "esfera_campanha_fila": ("Contatos pendentes de uma campanha (próximos da fila).", _obj({"id": INT, "limite": INT}, ["id"]), False,
                             lambda c, a: c.chamar("GET", f"/v1/campanhas/{int(a['id'])}/fila", {"limite": a.get("limite")})),
    "esfera_proximos": ("Próximos envios de cada campanha em execução.", _obj({"limite": INT}), False,
                        lambda c, a: c.chamar("GET", "/v1/proximos", {"limite": a.get("limite")})),
    "esfera_campanha_acao": ("Inicia, pausa, retoma, para (confirmar) ou reprocessa falhas (confirmar) de uma campanha.",
                             _obj({"id": INT, "acao": {"type": "string", "enum": ["iniciar", "pausar", "retomar", "parar", "reprocessar-falhas"]}, "confirmar": CONF}, ["id", "acao"]), True,
                             lambda c, a: c.chamar("POST", f"/v1/campanhas/{int(a['id'])}/{a['acao']}", _q(a.get("confirmar")))),
    "esfera_campanha_editar": ("Edita mensagem, intervalos, aparelhos, nome, número de retorno ou o botão 'Só enviar com texto gerado pela IA' (mesma validação da tela).",
                               _obj({"id": INT, "nome": STR, "saudacao": STR, "mensagem": STR, "encerramento": STR,
                                     "intervaloMin": INT, "intervaloMax": INT, "aparelhos": LISTA, "numeroRetorno": STR, "soEnviarComIa": {"type": "boolean"}}, ["id"]), True,
                               lambda c, a: c.chamar("PATCH", f"/v1/campanhas/{int(a['id'])}", corpo={k: v for k, v in a.items() if k != "id"})),
    "esfera_campanha_apagar": ("Apaga (exclusão lógica) uma campanha fora de execução. Exige confirmar.", _obj({"id": INT, "confirmar": CONF}, ["id"]), True,
                               lambda c, a: c.chamar("DELETE", f"/v1/campanhas/{int(a['id'])}", _q(a.get("confirmar")))),
    "esfera_regua": ("Configuração, contagem da fila e último ciclo da Régua Ao Vivo.", _obj({}), False,
                     lambda c, a: c.chamar("GET", "/v1/regua")),
    "esfera_regua_fila": ("Itens da fila da Régua (filtro por status).", _obj({"status": STR, "limite": INT}), False,
                          lambda c, a: c.chamar("GET", "/v1/regua/fila", {"status": a.get("status"), "limite": a.get("limite")})),
    "esfera_regua_log": ("Registro da Régua.", _obj({"limite": INT}), False,
                         lambda c, a: c.chamar("GET", "/v1/regua/log", {"limite": a.get("limite")})),
    "esfera_regua_pausar": ("Pausa a Régua (desliga).", _obj({}), True, lambda c, a: c.chamar("POST", "/v1/regua/pausar")),
    "esfera_regua_retomar": ("Religa a Régua; se ficar em envio real exige confirmar.", _obj({"confirmar": CONF}), True,
                             lambda c, a: c.chamar("POST", "/v1/regua/retomar", _q(a.get("confirmar")))),
    "esfera_regua_config": ("Muda a configuração da Régua (ligar envio real exige confirmar).",
                            _obj({"ativa": BOOL, "simulacao": BOOL, "modo30d": {"type": "string", "enum": ["confirm", "auto"]},
                                  "aparelhos": LISTA, "modelo15d": STR, "modelo30d": STR, "maxAtraso30d": INT, "confirmar": CONF}), True,
                            lambda c, a: c.chamar("PATCH", "/v1/regua/config", _q(a.get("confirmar")), {k: v for k, v in a.items() if k != "confirmar"})),
    "esfera_regua_pular": ("Pula um item da fila da Régua.", _obj({"item": INT}, ["item"]), True,
                           lambda c, a: c.chamar("POST", f"/v1/regua/itens/{int(a['item'])}/pular")),
    "esfera_regua_limpar_fila": ("Pula todos os itens pendentes da Régua. Exige confirmar.", _obj({"confirmar": CONF}), True,
                                 lambda c, a: c.chamar("POST", "/v1/regua/fila/limpar", _q(a.get("confirmar")))),
    "esfera_aparelhos": ("Aparelhos com situação: rede, bloqueio de envio, digitação, chips e saúde do agente.", _obj({}), False,
                         lambda c, a: c.chamar("GET", "/v1/aparelhos")),
    "esfera_aparelho": ("Um aparelho (id, serial ou id Esfera).", _obj({"id": STR}, ["id"]), False,
                        lambda c, a: c.chamar("GET", f"/v1/aparelhos/{_id(a['id'])}")),
    "esfera_aparelho_pausar": ("Pausa o envio por um aparelho.", _obj({"id": STR, "motivo": STR}, ["id"]), True,
                               lambda c, a: c.chamar("POST", f"/v1/aparelhos/{_id(a['id'])}/pausar", corpo={"motivo": a["motivo"]} if a.get("motivo") else {})),
    "esfera_aparelho_retomar": ("Retoma um aparelho; trava do sistema exige confirmar.", _obj({"id": STR, "confirmar": CONF}, ["id"]), True,
                                lambda c, a: c.chamar("POST", f"/v1/aparelhos/{_id(a['id'])}/retomar", _q(a.get("confirmar")))),
    "esfera_aparelho_tela": ("Captura a tela do aparelho (PNG).", _obj({"id": STR}, ["id"]), False, None),
    "esfera_aparelho_logcat": ("Últimas linhas do logcat filtrado por etiquetas (padrão EsferaTyping).",
                               _obj({"id": STR, "tags": STR, "linhas": INT, "filtro": STR}, ["id"]), False,
                               lambda c, a: c.chamar("GET", f"/v1/aparelhos/{_id(a['id'])}/logcat", {"tags": a.get("tags"), "linhas": a.get("linhas"), "filtro": a.get("filtro")})),
    "esfera_logs": ("Log do app (todas as empresas) depois de um LogId.", _obj({"depois": INT, "limite": INT}), False,
                    lambda c, a: c.chamar("GET", "/v1/logs", {"depois": a.get("depois"), "limite": a.get("limite")})),
    "esfera_auditoria": ("Escritas feitas pela API (quem, quando, antes, depois).", _obj({"limite": INT}), False,
                         lambda c, a: c.chamar("GET", "/v1/auditoria", {"limite": a.get("limite")})),
}


class Servidor:
    def __init__(self, cli: Cliente, so_leitura: bool):
        self.cli = cli
        self.so_leitura = so_leitura

    def ferramentas(self):
        return [{"name": n, "description": d, "inputSchema": s}
                for n, (d, s, escrita, _) in FERRAMENTAS.items() if not (escrita and self.so_leitura)]

    def chamar(self, nome: str, args: dict) -> dict:
        if nome not in FERRAMENTAS:
            return {"content": [{"type": "text", "text": f"Ferramenta desconhecida: {nome}"}], "isError": True}
        _, _, escrita, func = FERRAMENTAS[nome]
        if escrita and self.so_leitura:
            return {"content": [{"type": "text", "text": "Servidor MCP em modo só leitura."}], "isError": True}
        try:
            if nome == "esfera_aparelho_tela":
                v = self.cli.chamar("GET", f"/v1/aparelhos/{_id(args['id'])}/tela")
                return {"content": [{"type": "image", "data": v.get("pngBase64", ""), "mimeType": "image/png"}]}
            resultado = func(self.cli, args or {})
            return {"content": [{"type": "text", "text": json.dumps(resultado, ensure_ascii=False)}]}
        except ErroApi as e:
            return {"content": [{"type": "text", "text": f"HTTP {e.status}: {e.mensagem}"}], "isError": True}

    def tratar(self, msg: dict):
        metodo, mid = msg.get("method"), msg.get("id")
        if metodo == "initialize":
            res = {"protocolVersion": PROTOCOLO, "capabilities": {"tools": {}},
                   "serverInfo": {"name": "esfera-controle", "version": "1.0"}}
        elif metodo == "tools/list":
            res = {"tools": self.ferramentas()}
        elif metodo == "tools/call":
            p = msg.get("params") or {}
            res = self.chamar(p.get("name", ""), p.get("arguments") or {})
        elif metodo == "ping":
            res = {}
        elif mid is None:
            return None  # notificação (ex.: notifications/initialized)
        else:
            return {"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": f"Método não suportado: {metodo}"}}
        return None if mid is None else {"jsonrpc": "2.0", "id": mid, "result": res}


def main(argv=None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    for fluxo in (sys.stdin, sys.stdout):
        try:
            fluxo.reconfigure(encoding="utf-8")
        except (AttributeError, ValueError):
            pass
    so_leitura = "--leitura" in argv
    srv = Servidor(Cliente(escrita=not so_leitura, ator=os.environ.get("ESFERA_CTL_ATOR") or "mcp-llm"), so_leitura)
    for linha in sys.stdin:
        linha = linha.strip()
        if not linha:
            continue
        try:
            resposta = srv.tratar(json.loads(linha))
        except Exception as e:  # nunca derrubar o canal por um pedido ruim
            resposta = {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": str(e)}}
        if resposta is not None:
            sys.stdout.write(json.dumps(resposta, ensure_ascii=False) + "\n")
            sys.stdout.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())

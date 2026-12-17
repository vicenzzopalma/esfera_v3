# API de controle do Esfera v3 (Item 118)

Um coordenador (pessoa, CLI ou LLM) vê, pausa, retoma, edita e investiga em tempo real o que roda
dentro do Esfera: campanhas em curso, Régua Ao Vivo e aparelhos. A API mora **dentro do processo do
Esfera** (`src-tauri/src/control_api.rs`) e usa as **mesmas funções dos comandos IPC** da tela
(`*_core` em `commands.rs`): mesma validação, mesmo motor, nada de escrever direto no banco.

## Segurança

- Escuta só em `127.0.0.1` (porta padrão `47792`; se ocupada, outra livre). A porta real fica no arquivo do token.
- Recusa conexão que não seja loopback, `Host` que não seja `127.0.0.1`/`localhost` e qualquer pedido com
  `Origin` (navegador): sem DNS rebinding nem CSRF.
- Token em `%LOCALAPPDATA%\esfera_v3\control.token` (JSON): `url`, `porta`, `leitura`, `escrita`.
  Os tokens se mantêm entre aberturas; para trocar, apague o arquivo e reabra o Esfera.
  - `leitura`: só GET.
  - `escrita`: tudo.
- Cabeçalhos: `Authorization: Bearer <token>` e, opcional, `X-Esfera-Ator: <quem>` (vai para a auditoria).
- **Nenhuma rota envia mensagem a cliente.** É só controle. Não há shell livre: o logcat aceita só etiquetas.
- Ações perigosas exigem `?confirmar=true` (sem isso: HTTP 409):
  apagar campanha, parar campanha (apaga contatos temporários), reprocessar falhas, limpar fila da Régua,
  ligar o envio real da Régua, retomar aparelho travado pelo sistema (ex.: vazamento de rede).
- Desligar a API: variável de ambiente `ESFERA_CONTROL_API=0` antes de abrir o Esfera. Porta: `ESFERA_CONTROL_PORT`.

## Escrita = auditoria + log ao vivo

Toda escrita (aceita ou recusada) grava uma linha em `ESF_ControlAudit` (quem, escopo, ação, alvo,
antes, depois, erro), vai para o log do app (fonte `API Controle`, aparece na aba Logs) e sai como
evento `controle` no SSE.

## Rotas (`/v1`)

| Método | Rota | Escopo | O que faz |
|---|---|---|---|
| GET | `/saude` | leitura | responde se a API está viva |
| GET | `/resumo` | leitura | campanhas ativas, aparelhos online, Régua |
| GET | `/campanhas?status=running` | leitura | lista |
| GET | `/campanhas/{id}` | leitura | detalhe |
| GET | `/campanhas/{id}/fila?limite=50` | leitura | contatos pendentes |
| GET | `/proximos?limite=5` | leitura | próximos envios de cada campanha rodando |
| POST | `/campanhas/{id}/iniciar` | escrita | mesmas travas do botão Iniciar; com `soEnviarComIa` espera a IA gerar o primeiro texto (até 240 s) e recusa se ela falhar |
| POST | `/campanhas/{id}/pausar` | escrita | pausa |
| POST | `/campanhas/{id}/retomar` | escrita | só se estiver pausada (mesmas travas de iniciar) |
| POST | `/campanhas/{id}/parar?confirmar=true` | escrita | para e apaga contatos temporários |
| POST | `/campanhas/{id}/reprocessar-falhas?confirmar=true` | escrita | falhas de volta à fila (campanha parada/pausada) |
| PATCH | `/campanhas/{id}` | escrita | `nome, saudacao, mensagem, encerramento, intervaloMin, intervaloMax, aparelhos, numeroRetorno, soEnviarComIa` |
| DELETE | `/campanhas/{id}?confirmar=true` | escrita | exclusão lógica (fora de execução) |
| GET | `/regua` | leitura | config, contagem da fila, último ciclo |
| GET | `/regua/fila?status=&limite=` | leitura | itens |
| GET | `/regua/log?limite=` | leitura | registro |
| PATCH | `/regua/config` | escrita | `ativa, simulacao, modo30d, aparelhos, modelo15d, modelo30d, maxAtraso30d` (0 = sem limite, ou de 30 para cima) |
| POST | `/regua/pausar` | escrita | desliga |
| POST | `/regua/retomar` | escrita | religa (envio real pede confirmar) |
| POST | `/regua/itens/{id}/pular` | escrita | pula um item |
| POST | `/regua/fila/limpar?confirmar=true` | escrita | pula todos os pendentes |
| GET | `/aparelhos` | leitura | aparelhos + situação (rede, bloqueio, digitação, chips, saúde do agente) |
| GET | `/aparelhos/{id}` | leitura | `id` = número, serial ou id Esfera |
| POST | `/aparelhos/{id}/pausar` | escrita | corpo opcional `{"motivo": "..."}`; o motor não envia por ele |
| POST | `/aparelhos/{id}/retomar` | escrita | trava do sistema pede confirmar |
| GET | `/aparelhos/{id}/tela[?formato=png]` | leitura | screencap (JSON base64 ou PNG) |
| GET | `/aparelhos/{id}/logcat?tags=EsferaTyping&linhas=200&filtro=` | leitura | `logcat -d` só das etiquetas |
| GET | `/logs?depois=<LogId>&limite=` | leitura | log do app, todas as empresas |
| GET | `/eventos?empresa=&fonte=&depois=` | leitura | **SSE**: `pronto`, `controle`, `log`, `perdidos` |
| GET | `/auditoria?limite=` | leitura | escritas da API |

Validação da edição de campanha (igual à tela): mudar saudação/mensagem/encerramento/intervalo
confere a mensagem inteira (`campaign_message_error_with_columns`) e o intervalo mínimo; mudar só os
aparelhos não confere a mensagem (como o "Salvar aparelhos"). Aparelho tem que ser da empresa.
Campo desconhecido no corpo = 400 (ex.: não dá para mudar `status` por PATCH).

Pausar aparelho usa a pausa de rede `pausado_manual` (`pause_device_network`), que o motor já respeita.

## CLI `esfera-ctl`

`scripts/esfera_ctl.py`, só biblioteca padrão. Lê o token sozinho.

```
python scripts/esfera_ctl.py resumo
python scripts/esfera_ctl.py campanha pausar 22
python scripts/esfera_ctl.py campanha retomar 22
python scripts/esfera_ctl.py campanha editar 22 --intervalo-min 40 --intervalo-max 90
python scripts/esfera_ctl.py campanha fila 22 --limite 10
python scripts/esfera_ctl.py regua pausar
python scripts/esfera_ctl.py regua config --simulacao nao --confirmar
python scripts/esfera_ctl.py aparelho pausar 12 --motivo "conferir chip"
python scripts/esfera_ctl.py aparelho tela 12 --saida tela12.png
python scripts/esfera_ctl.py aparelho logcat 12 --tags EsferaTyping --filtro FAIL
python scripts/esfera_ctl.py eventos --empresa 1
python scripts/esfera_ctl.py --leitura auditoria
```

Saída JSON no stdout. Código de saída: 0 ok, 1 erro, 2 faltou `--confirmar`.
Variáveis: `ESFERA_CONTROL_URL`, `ESFERA_CONTROL_TOKEN`, `ESFERA_CONTROL_TOKEN_FILE`, `ESFERA_CTL_ATOR`.

## MCP para LLM

`scripts/esfera_ctl_mcp.py`: servidor MCP stdio fino; cada ferramenta é uma rota acima.

```
claude mcp add esfera-controle -- python "D:\Novo\Esfera v3\scripts\esfera_ctl_mcp.py"
claude mcp add esfera-controle-leitura -- python "D:\Novo\Esfera v3\scripts\esfera_ctl_mcp.py" --leitura
```

`--leitura` esconde e bloqueia as ferramentas de escrita. Ferramentas perigosas pedem `confirmar: true`.
O ator na auditoria é `mcp-llm` (ou `ESFERA_CTL_ATOR`).

## Testes

- Rust (`control_api.rs`, `mod testes`): rotas com motor fake (token, escopo, Host/Origin, confirmar,
  auditoria, SSE, logcat seguro) e integração com o **motor real** (mesmas funções do IPC) sobre banco
  temporário. `cargo test --lib control_api -j 1` em `src-tauri` (não gera o exe).
- Python: `python -m unittest scripts/test_esfera_ctl.py` (CLI e MCP contra um Esfera fake).

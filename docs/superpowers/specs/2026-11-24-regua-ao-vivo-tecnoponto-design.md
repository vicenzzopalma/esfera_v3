# Design: Identificador Universal de Corpo e Régua Ao Vivo 15d/30d (Tecnoponto / Carteira da Marcela)

> **Substituído em 17/12/2026 (ordem do dono):** o Esfera não grava mais nada no Konfiansa e não usa mais a ponte (`KonfiansaBridge`). A leitura é só por `SELECT` com o usuário `Konfiansa_BI` (`src-tauri/src/konfiansa_sql.rs`) e o histórico é registrado por uma pessoa. O que este documento diz sobre ponte, sessão e gravação de histórico não vale mais.

**Data:** 24/11/2026  
**Status:** Pronto para aprovação final do dono (pós Builder Check)  
**Repositórios envolvidos:** Esfera v3 (`D:\Novo\Esfera v3`) e PAFIXA-ATENDIMENTO (`E:\PAFIXA-ATENDIMENTO` / VPS)  

---

## 1. Contexto, Intenção e Porquê

Este projeto resolve dois problemas operacionais ligados aos disparos do Esfera v3 e à cobrança da carteira da Marcela (credor Tecnoponto, código `598` no Konfiansa):

1. **Incidentes de variável crua no corpo de mensagens (Identificador de Corpo):** em disparo recente da Biomedical, uma mensagem saiu para clientes contendo texto entre colchetes (`[...]`) sem preenchimento. Hoje o validador backend (`src-tauri/src/commands.rs:4248-4268`) verifica apenas chaves (`{...}`) e só preenche `{nome}`, deixando passar `[...]` e colunas customizadas da planilha sem bloqueio. É necessário garantir estruturalmente que nenhuma campanha (manual ou automática) dispare qualquer marcador não preenchido.
2. **Cadência progressiva pós-vencimento na carteira da Marcela (Régua Ao Vivo 15d e 30d):** hoje existem apenas disparos manuais por campanha no Esfera v3 e lembretes do próprio dia do vencimento de PIX na Marcela (`bot/marcela_lembrete.py`). Falta um fluxo contínuo ("Ao vivo") que acompanhe **toda a carteira da Marcela no Konfiansa**, disparando automaticamente lembretes de 15 dias para faturas vencidas (15 a 29 dias) e Avisos de Negativação e Protesto para faturas com 30+ dias de vencido, respeitando todas as travas de pagamento, acordo vigente, atendimento humano/IA, conversas arquivadas, opt-out e proteção anti-ban dos chips.

---

## 2. Objetivos (Goals), Não-Objetivos (Non-Goals) e Anti-Objetivos (Anti-Goals)

### Goals
- **Identificador Universal de Corpo no Esfera v3:** escanear saudação, mensagem/corpo e encerramento em toda campanha (manual ou Régua Ao Vivo), identificar todos os marcadores de variável (`[VAR]` e `{VAR}`), exibir na interface a origem de cada um (**Konfiansa** ou **Planilha**) e bloquear qualquer envio se houver marcador sem origem ou valor vazio para o contato.
- **Régua Ao Vivo da Carteira da Marcela (Tecnoponto, credor `598`):** motor contínuo nativo no Esfera v3 que, ligado no botão **Ao vivo**, varre a carteira da Marcela no Konfiansa (via `konfiansa_bridge.cs`), cruza travas em tempo real com a VPS (somente leitura via `hub-standalone`) e executa envios nos celulares selecionados via fluxo HCI.
- **Regra de estágio por idade real do vencimento original no Konfiansa:**
  - Título vencido há **15 a 29 dias** -> estágio `15d` (lembrete de fatura vencida).
  - Título vencido há **30 dias ou mais** -> estágio `30d` (**pula** o `15d`; quem já atingiu 30 dias não recebe a mensagem de 15 dias).
- **Variação leve por IA com bloco jurídico travado:** proteger os chips contra banimento por texto idêntico em massa variando apenas abertura e fechamento, mantendo os dados do Konfiansa e o núcleo jurídico de protesto/negativação e prazo de `48h` **100% intocados** por validação determinística pós-IA.
- **Gravação no histórico do Konfiansa (interno + externo):** registrar os envios realizados diretamente no processo em tipo `63` (ou `100` fora das situações de cobrança), sempre no padrão `'ENVIO REALESS'` (sem mencionar "robô" ou "IA").
- **Governança operacional na UI:** modo `Simulação (Dry-run)` sem envio real e seletor para o estágio `30d` entre **`Confirmar lote`** (padrão inicial seguro, exige confirmação visual antes de enviar) e **`Automático`**.

### Non-Goals
- Não efetivar inclusão real em SPC/Serasa nem protesto em cartório (apenas envio da notificação preventiva ao devedor).
- Não gerar nem anexar PDFs de boleto ou PIX nos avisos de `15d` e `30d` (os avisos são somente texto; se o devedor responder, segue pelos fluxos de atendimento existentes).
- Não estender a Régua Ao Vivo para outros credores além da carteira da Marcela (Tecnoponto `598`) nesta entrega (já o **Identificador Universal de Corpo** vale para todos os credores e campanhas).
- Não alterar o protocolo HCI de interação no WhatsApp (continua salvando contato temporário, buscando manualmente no `+` e apagando depois).

### Anti-Goals
- **Nunca** enviar marcador cru (`[...]`, `{...}`, `{{...}}`, `<...>`) ou valor vazio ao cliente (nem gerar falso positivo bloqueando parênteses comuns da língua portuguesa como `Prezado(a)` ou `(SPC/Serasa)`).
- **Nunca** disparar para devedor que já quitou, possui pagamento aguardando baixa (`DtaRecebido`), possui parcelamento/acordo vigente ou PIX/boleto emitido ainda dentro do vencimento no Konfiansa.
- **Nunca** disparar para devedor em atendimento ou conversa recente (Marcela, `retorno_ia` ou negociador humano) ou em **conversa arquivada** (`chats_arquivados`), nem para telefone em **opt-out / SAIR** (local ou VPS).
- **Nunca** enviar aviso de `15d` para título já com 30+ dias, nem repetir o mesmo estágio para o mesmo conjunto de títulos vencidos em aberto.
- **Nunca** deixar a IA alterar razão social, CNPJ, número do processo, lista/espécie/vencimento dos títulos, prazo de `48h`, nem inserir valores em dinheiro onde proibido ou mencionar **taxa de emissão de boleto ou PIX**.
- **Nunca** disparar no escuro se o Konfiansa ou a rota da VPS estiverem inacessíveis (**fail-closed** obrigatório).
- **Nunca** gravar histórico com tipo `41` (`AUTOMÁTICO`, que muda a situação do processo para `36 AÇÃO ESPECIAL`) nem usar as palavras `"robô"` ou `"IA"`.
- **Nunca** publicar em produção ou enviar mensagens a clientes reais sem testes isolados e autorização explícita do dono.

---

## 3. Restrições Operacionais e Técnicas (Constraints)

- **Envio HCI obrigatório:** todo disparo no WhatsApp pelo Esfera v3 deve usar estritamente o fluxo HCI sem links (`wa.me`, `api.whatsapp.com`, `ACTION_VIEW` proibidos).
- **Build oficial:** qualquer nova versão do executável do Esfera v3 só pode ser compilada via `npm run tauri build` (nunca `cargo build --release`).
- **Limites de envio e janela:** respeitar janela comercial (`within_send_window()`), intervalos entre envios, tetos horários/diários por chip, rotação/proxy WireGuard e freio por resposta (`ESF_ReplyBrake`).
- **Privacidade da IA (ZDR) e fallback:** respeitar a cadeia ZDR configurada em `ai_engine.rs` e usar Temporary Chat quando houver fallback para Gemini Web.
- **Regra absoluta de comunicação:** nunca mencionar ou insinuar taxa de emissão de boleto ou PIX em nenhum fluxo ou variação de IA.
- **Ambiente de testes:** número exclusivo de teste em WhatsApp `75988052539`; zero PII e zero segredos em código, logs, specs ou commits.

---

## 4. Abordagens Consideradas (Approaches)

- **Abordagem A — Régua "Ao vivo" nativa no Esfera v3 + consulta de travas na VPS *(ESCOLHIDA pelo dono)*:**
  O Esfera v3 concentra o botão **Ao vivo**, lê a carteira da Marcela direto no Konfiansa (`konfiansa_bridge.cs`), consulta a rota autenticada somente leitura na VPS via `hub-standalone` (`8443`), aplica o Identificador de Corpo e a variação leve por IA, envia em bolha única preservando quebras de linha pelos celulares HCI e grava histórico no Konfiansa.
  *Vantagens:* menor latência, aproveita ponte Konfiansa + HCI + proxy + IA + histórico + TLS já existentes, permite aprovação de lote para 30d e unifica a arquitetura com o Identificador Universal de Corpo.
- **Abordagem B — Gerador de lotes diários como campanhas comuns *(descartada)*:**
  Geraria duas campanhas manuais por dia; menos reativo a pagamentos/respostas em tempo real e polui o histórico de campanhas.
- **Abordagem C — Cérebro na VPS e Esfera como executor *(descartada)*:**
  Exigiria ida e volta constante de SQL do PC para VPS e fila da VPS de volta para o mesmo PC, multiplicando pontos de falha sem ganho operacional.

---

## 5. Especificação Funcional e Arquitetural

### Módulo 1 — Identificador e Trava Universal de Corpo (Esfera v3)

Afeta criação, validação e envio em `commands.rs`, `dispatcher.rs`, `ai_engine.rs`, `adb_manager.rs`, `db.rs` e `src/pages/CampaignsTab.tsx`:

1. **Gramática de reconhecimento sem falso positivo:**
   - Captura marcadores com delimitadores explícitos de template: `[IDENTIFICADOR]` (letras/números/underscore/espaço/hífen, comprimento >= 2 e sem pontuações avulsas; ex.: `[EMPRESA]`, `[CNPJ]`, `[PROCESSO]`, `[TITULOS]`, `[VENCIMENTO]`, `[NOME]`) e `{IDENTIFICADOR}` (excluindo blocos spintax `{op1|op2}` quando `use_spintax = true`), além de `{{IDENTIFICADOR}}` e `<IDENTIFICADOR>` na checagem residual final.
   - Parênteses comuns de português como `Prezado(a)` ou `(SPC/Serasa)` **nunca** são tratados como variável.
2. **Origens suportadas e faseamento *(Decisão técnica do arquiteto)*:**
   - **Fase 1 (campanhas manuais normais):** suporte completo e imediato a variáveis vindas da **planilha** (`ExtraFieldsJson` em `ESF_Contact`), mapeadas por comparação normalizada (case-insensitive e sem acentos), mais `{nome}`/`[NOME]` do contato. Se uma campanha manual usar variáveis exclusivas do Konfiansa (`[PROCESSO]`, `[TITULOS]`, `[VENCIMENTO]`, `[CNPJ]` fora da planilha), o Identificador bloqueia na Fase 1 até a Fase 3 habilitar vínculo Konfiansa opcional em campanhas manuais.
   - **Fase 3 (Régua Ao Vivo + vínculo Konfiansa):** origem **Konfiansa** nativa preenchendo `[EMPRESA]`, `[CNPJ]`, `[PROCESSO]`, `[TITULOS]`, `[VENCIMENTO]`, `[NOME]`.
3. **Barreira 1 — Tela e Início da Campanha (`CampaignsTab.tsx` + `commands.rs:campaign_message_error`):**
   - Ao editar saudação, corpo ou encerramento, o parser lista em tempo real todos os marcadores encontrados e exibe um selo por marcador:
     - Verde: `Konfiansa` ou `Planilha: <coluna>` (sinalizando se alguma linha importada veio com aquela célula vazia).
     - Vermelho (bloqueante): `Sem origem configurada` ou `Coluna ausente na planilha`.
   - `start_campaign` (e o acionamento da Régua Ao Vivo) executa a mesma validação **fail-closed** no backend Rust.
   - **Campanhas manuais vs. Régua Ao Vivo:** campanhas manuais mantêm todas as travas existentes em `commands.rs:4248-4279` (3 partes, sem links, sem valores em dinheiro em texto livre, `SAIR` no encerramento). Os modelos `15d` e `30d` da Régua Ao Vivo usam perfil próprio que aceita o texto de mensagem única formal sem `SAIR` *(Decisão do dono)* e exige todos os marcadores preenchíveis pelo Konfiansa.
4. **Barreira 2 — Portão final pré-envio por contato (`dispatcher.rs`):**
   - Imediatamente antes do envio HCI de cada contato (após substituir variáveis e após eventual variação por IA), o validador garante:
     - Nenhum marcador obrigatório veio vazio/nulo para aquele contato;
     - Nenhum resquício de `[...]`, `{...}`, `{{...}}` ou `<...>` sobrou no texto final montado.
   - Falha bloqueia apenas aquele contato com status terminal `blocked_missing_var` (+ nome da variável), sem digitar no WhatsApp e sem consumir cota do chip.
5. **Entrega em mensagem única preservando quebras de linha (`adb_manager.rs`) *(Decisão técnica do arquiteto)*:**
   - Hoje `split_human_parts` (`adb_manager.rs:4951-4963`) divide blocos `\n\n` em bolhas separadas e colapsa `\n` simples com `split_whitespace().join(" ")`.
   - Para a Régua Ao Vivo (`15d` e `30d`), o envio sai em **mensagem única (bolha única) preservando integralmente `\n` e `\n\n`** (para que o Aviso de Negativação e Protesto e a lista `[TITULOS]` apareçam formatados em uma carta formal limpa, e cada envio conte como `1` mensagem no teto horário/diário da rede).
   - O teclado/agente Android em `adb_manager.rs` / `TypeTextReceiver` insere quebras de linha no campo de texto sem acionar o botão Enviar prematuramente (com fallback seguro caso Enter=Enviar esteja ativo no WhatsApp).

---

### Módulo 2 — Motor da Régua Ao Vivo da Carteira da Marcela (Esfera v3)

1. **Critério de entrada e carteira *(Decisão do dono)*:**
   - Credor Tecnoponto (`CodCliente = 598`), carteira atribuída à cobradora **Marcela** (`CodCobrador` apurado no SQL Server do Konfiansa).
   - Situações de processo aceitas *(Decisão técnica do arquiteto)*: `{1, 3, 9, 25, 48}` (mesmo conjunto ativo de `KonfiansaAcordo.cs:2945`; exclui `5` Quitado, `12`/`46` Aguardando Retorno do Credor, `36` Ação Especial e `2` Proposta).
   - Inclui **qualquer devedor da carteira da Marcela** com processo aberto nessas situações e título vencido há **15 dias ou mais**, mesmo que nunca tenha recebido disparo anterior.
2. **Cálculo da idade do atraso, estágios e múltiplos processos *(Decisão do dono + refinamentos técnicos)*:**
   - Calculado pela **data de vencimento original (`DtaVencimento`)** do título vencido em aberto mais antigo do processo (em relação à data do servidor Konfiansa):
     - `15 <= dias_atraso <= 29` -> estágio **`15d`**.
     - `dias_atraso >= 30` -> estágio **`30d`** (**pula `15d`**, nunca envia 15d se já atingiu 30 dias).
   - **Composição de `[TITULOS]` em `30d` *(Decisão do dono)*:** lista **todos os títulos vencidos em aberto do processo** (`>= 1 dia` de atraso, excluindo títulos pagos em `DtaRecebido`, em `JaQuitadoEmOutro` ou com pagamento parcial fora do gabarito).
   - **Múltiplos processos no mesmo CNPJ *(Decisão técnica do arquiteto)*:** disparar no máximo **1 processo por vez por CNPJ** (priorizando o processo mais grave/antigo: `30d` antes de `15d`), respeitando janela mínima de **7 dias** antes de acionar outro processo aberto do mesmo CNPJ.
3. **Modelos e Política de Variação com Bloco Jurídico Travado *(Decisão do dono)*:**
   - **Sem `SAIR` em nenhum dos dois avisos (`15d` e `30d`) *(Decisão do dono)*.**
   - **Estágio `15d` (Lembrete de fatura vencida):**
     - Mantém o modelo base sem obrigatoriedade de `[NOME]`/`[EMPRESA]` *(Decisão técnica do arquiteto)*, com variação leve anti-ban preservando obrigatoriamente os três fatos essenciais (fatura vencida, liberação do sistema da TECNOPONTO após quitação e baixa dos valores, e pedido de envio do comprovante caso já esteja regularizado), sem citar valores financeiros e sem jamais mencionar taxa de emissão:
       ```text
       Gostaríamos de informar que sua fatura está VENCIDA. Aproveite para efetuar o pagamento agora mesmo.
       Após a quitação da pendencia e baixa dos valores, será liberado o sistema da TECNOPONTO.
       Caso o débito esteja regularizado, pedimos que nos envie o comprovante de pagamento para devidas baixas.
       ```
   - **Estágio `30d` (Aviso de Negativação e Protesto):**
     - Apenas abertura curta inicial (e opcionalmente o agradecimento final) pode sofrer variação leve anti-ban pela IA.
     - **Núcleo jurídico e dados do Konfiansa 100% travados** (validados caractere a caractere pós-IA; se a IA alterar qualquer letra, CNPJ, processo, título, espécie, data ou o prazo de `48h`, descarta a saída da IA e usa variação determinística pré-aprovada):
       ```text
       Aviso de Negativação e Protesto

       Prezado(a) [EMPRESA] - [CNPJ]

       Processo: [PROCESSO]

       Informamos que, diante da inércia quanto às notificações anteriores, será iniciado o processo de inclusão do seu nome nos cadastros restritivos de crédito (SPC/Serasa) e protesto em cartório referente aos seguintes títulos:

       [TITULOS]

       O prazo final para evitar as medidas será em até 48h do envio desta notificação. Após este prazo, as providências serão tomadas sem nova comunicação.

       Caso o débito já esteja quitado, por gentileza desconsiderar.

       Agradecemos sua compreensão.
       ```
     - Cada linha de `[TITULOS]` segue exatamente o padrão pedido pelo dono: `<ESPECIE> - <TITULO> - <VENCIMENTO>` (ex.: `DP  Q.C - <TITULO> - <VENCIMENTO>` em `DD/MM/AAAA`).
4. **Travas de exclusão e escopo por telefone vs. CNPJ (antes de enfileirar E revalidadas just-in-time no disparo):**
   1. **Quitado / Em baixa / Pago em outro processo:** nenhum título vencido elegível restando após excluir `DtaRecebido IS NOT NULL` e `JaQuitadoEmOutro`.
   2. **Acordo / Parcelamento vigente ou cobrança ainda no prazo *(Decisão técnica do arquiteto)*:**
      - Parcelamentos vivos (`QtdParcelas > 1` com parcela sem baixa), boletos/PIX ainda dentro do vencimento (`DtaVencimento >= hoje` e não cancelados) ou qualquer pagamento recebido (`DtaRecebido IS NOT NULL`) **bloqueiam** o processo;
      - PIX ou boleto à vista **já vencido e sem pagamento** (`QtdParcelas = 1`, `DtaVencimento < hoje`, `DtaRecebido IS NULL`) **não bloqueia** a Régua (caso contrário quase toda a base que já recebeu PIX expirado ficaria travada).
   3. **Conversa ativa recente ou pendente (via VPS) — bloqueia o CNPJ inteiro *(Decisão técnica do arquiteto)*:** interação do devedor ou da equipe nos últimos **7 dias** nos canais da Marcela (`marcela.sqlite`), nos chips do `retorno_ia` (`retorno_ia_turnos` / `atendimentos.sqlite` / `whaticket.sqlite`), ou presença de comprovante/repasse/caso em aberto aguardando humano.
   4. **Conversa arquivada (via VPS) — bloqueia o CNPJ inteiro *(Decisão técnica do arquiteto)*:** qualquer telefone/PN/LID do CNPJ marcado em `chats_arquivados` (`arquivado = 1`). *(Limitação conhecida: o número `1722` / `disparo-9627` ainda não possui fonte de `chats_arquivados` na VPS.)*
   5. **Opt-out / `SAIR` — descarta apenas o telefone específico *(Decisão do dono)*:** se um telefone do CNPJ estiver em `ESF_OptOut` (conferido em todas as empresas do Esfera), `optout_marcela` ou `retorno_ia_supressao`/`optout`, descarta **apenas aquele telefone** e seleciona o próximo celular válido/qualificado do mesmo CNPJ no Konfiansa; só bloqueia o processo se não restar nenhum celular elegível.
   6. **Falha técnica `sem_whatsapp` *(Decisão técnica do arquiteto)*:** também descarta apenas o telefone inválido e escala para o próximo celular qualificado do cadastro em janela seguinte; no modo `Confirmar lote` (`30d`), troca de telefone após `sem_whatsapp` exige nova confirmação humana do lote antes de disparar.
   7. **Idempotência `(CodProcesso, Estagio, AssinaturaTitulos)`:** `AssinaturaTitulos` é o hash ordenado dos títulos vencidos elegíveis do processo. Máximo 1 envio por estágio para aquela assinatura:
      - Recebeu `15d` para `X` e o título atinge 30 dias -> elegível para `30d` uma única vez;
      - Recebeu `30d` para `X` -> encerrado para `X`;
      - Surgiu título novo vencido mudando a assinatura para `Y` -> reavalia conforme o estágio atual (15–29d ou 30+d).
   8. **Fail-closed:** erro ou timeout em `KonfiansaBridge` ou na VPS pausa a Régua imediatamente sem enviar nada.
5. **Histórico no Konfiansa e vínculo com Retornos *(Decisão do dono + decisões técnicas)*:**
   - **Histórico no Konfiansa (`konfiansa_history.rs`):** gravado **imediatamente após a confirmação do envio pelo HCI** diretamente pelo `CodProcesso` (sem depender da Evolution ou da janela de 1h de silêncio), registrando **interno (`HisExterno = 0`) + externo (`HisExterno = 1`)** *(Decisão do dono)* no padrão `'ENVIO REALESS'` (sem `"robô"` nem `"IA"`), usando **`CodProcessoHistoricoTipo = 63`** (`COBRANÇA EM ANDAMENTO`, deixa em `48 EM COBRANÇA`) nas situações `{1, 3, 9, 25, 48}` e **`100`** fora delas (nunca `41`, evitando alterar a situação para `36 AÇÃO ESPECIAL`).
   - **Integração com Retornos (`ESF_Campaign` + `retorno_negociador` + `devedores.json`):** os envios da Régua gravam em campanha(s) de sistema dedicada(s) (`KonfiansaCredor = 598`, `ReturnNumber = "*"`) gerando `ESF_Contact`, `ESF_ChipAttempt`, `ESF_ReplyBrake` e sincronização `publish_dispatched` para a VPS; em `db.rs:7356-7373`, refinar a regra `campanhas != 1` para que retornos em mais de um disparo do mesmo credor/carteira (ex.: `15d` seguido de `30d` ou campanha Tecnoponto + Régua) roteiem pela tentativa enviada mais recente em vez de serem descartados.

---

### Módulo 3 — Rota Somente Leitura de Supressões e Ajuste de Reconhecimento na VPS (`PAFIXA-ATENDIMENTO`)

Base obrigatória: branch/código de produção atual da VPS (`05a3d5e` / `d5569e4`, **nunca** o `master` desatualizado).

1. **Roteamento e autenticação via `hub-standalone` (`8443`) *(Decisão técnica do arquiteto)*:**
   - O Esfera v3 desktop chama `POST https://187.77.243.224:8443/api/desktop/regua-supressoes` usando `hub_client::client_vps` (TLS já pinado) + `hub_token`.
   - O `hub-standalone` autentica e encaminha internamente para `http://marcela:8791/internal/esfera/supressoes` com header `x-marcela-token`, sem abrir nova porta na VPS nem exigir novo certificado no cliente.
2. **Acesso somente leitura e resposta por telefone:**
   - No `docker-compose.yml` da VPS, montar `/veritas/whaticket.sqlite` e `atendimentos.sqlite` em modo `:ro` no serviço `marcela` (além de `marcela.sqlite` e `retorno_ia.sqlite`).
   - Entrada em lote: lista de `{ "documento": "...", "telefones": ["55..."] }` + `"janela_dias": 7`.
   - Saída devolve **detalhe por documento E por telefone individual** (sem textos de conversas):
     - Por CNPJ/documento: `{ "cnpj_suprimido": bool, "motivos_cnpj": ["arquivada" | "conversa_ativa" | "aguardando_humano"], "ultimo_evento_em": ISO8601 | null }`;
     - Por telefone: `{ "55...": { "optout": bool, "arquivada": bool, "conversa_ativa": bool } }` (permitindo aplicar a regra do dono: `optout` descarta só o telefone; `conversa_ativa` e `arquivada` travam o CNPJ).
3. **Reconhecimento de envios da Régua sem `SAIR` no `retorno_ia.py` *(Decisão técnica derivada do dono)*:**
   - Como os textos de `15d` e `30d` vão **sem `SAIR`** por decisão do dono, atualizar `_MARCADOR` / detecção de origem em `bot/retorno_ia.py` (atualmente dependente de `_MARCADOR = \bsair\b` em `retorno_ia.py:70, 725`) para reconhecer conversas cuja saída registrada no chip veio de `devedores.json` com origem da Régua Ao Vivo (`regua_15d` / `regua_30d`), garantindo que o retorno do cliente seja tratado pelo `retorno_ia` sem ser confundido com conversa manual de negociador.

---

### Módulo 4 — Interface e Governança no Esfera v3 (`CampaignsTab.tsx`)

- Nova seção **Régua Ao Vivo (Tecnoponto — Carteira Marcela)** dentro de Campanhas:
  - Controles restritos a **`master` e `gestor`** (`colaborador` apenas visualiza status/contadores, sem alterar modelos ou ativar disparos):
    - Interruptor **`Ao vivo`** (desligado por padrão) + **`Simulação (Dry-run)`**.
    - Seletor de celulares autorizados.
    - Seletor do modo de `30+ dias`: **`Confirmar lote`** (padrão inicial seguro, mostra prévia completa dos avisos renderizados antes de liberar o lote) vs. **`Automático`**.
  - Editor dos 2 textos (`15d` e `30d`) com selos em tempo real do **Identificador de Corpo** (`Konfiansa`) e proteção para não remover os marcadores do bloco jurídico.
  - Contadores ao vivo e tabela auditável de bloqueios por motivo (`acordo_ativo`, `ja_pago`, `conversa_ativa`, `arquivada`, `optout_telefone`, `sem_whatsapp`, `campo_vazio`, `ja_enviado`, `sem_telefone_valido`).

---

## 6. Ordem de Entrega em 3 Fases

1. **Fase 1 (Esfera v3):** Identificador e Trava Universal de Corpo (`commands.rs`, `dispatcher.rs`, `ai_engine.rs`, `db.rs`, `CampaignsTab.tsx`) com preenchimento por **planilha (`ExtraFieldsJson`)**, blindando imediatamente todas as campanhas manuais + testes unitários offline.
2. **Fase 2 (`PAFIXA-ATENDIMENTO` + `hub-standalone` na VPS):** Endpoint somente leitura `regua-supressoes` via `hub-standalone` -> `marcela:8791` + volumes `:ro` + reconhecimento de envios sem `SAIR` no `retorno_ia.py` + testes `pytest` em rede bloqueada.
3. **Fase 3 (Esfera v3):** Suporte a bolha única com quebras de linha em `adb_manager.rs`, query Konfiansa da carteira da Marcela, histórico imediato tipo `63`/`100` interno+externo em `konfiansa_history.rs`, refinamento `db.rs` para retornos multicampanha, motor Ao Vivo + UI + Dry-run + suporte opcional de Konfiansa em campanhas manuais + testes offline e teste controlado em `75988052539`.

---

## 7. O que fica a cargo do engenheiro implementador (What's Left to the Builder)

- Consultar o schema real do SQL Server do Konfiansa (somente leitura via `KonfiansaBridge.exe`) para confirmar o(s) `CodCobrador` exatos da carteira da Marcela, a tabela/coluna da espécie do título que produz siglas como `DP  Q.C` e a ordenação/qualificação ideal em `ClienteTelefone`.
- Definir o schema exato das novas tabelas e índices SQLite locais no Esfera v3 (`db.rs`) para estado da Régua Ao Vivo, assinaturas enviadas e fila de confirmação de lote `30d`.
- Implementar a arbitragem de concorrência (`device_operation_lock`) quando uma campanha manual e a Régua Ao Vivo compartilharem aparelhos.
- Estruturar suítes de testes determinísticas offline (`cargo test` no Esfera v3 e `pytest` com rede bloqueada no `PAFIXA-ATENDIMENTO`) antes de compilar via `npm run tauri build` ou pedir autorização de publicação na VPS.
